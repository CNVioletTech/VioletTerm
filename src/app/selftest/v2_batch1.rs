//! 第二版第一批自动验收：本地终端、导入 OpenSSH 配置、管理分组。

use super::*;
use crate::store::{Auth, DEFAULT_GROUP, HostStore};
use std::fs;

pub async fn check(app: &App_, cx: &mut Cx, host: &Host) -> anyhow::Result<()> {
    local_terminal(app, cx).await?;
    import_config(app, cx, host).await?;
    manage_groups(app, cx, host).await
}

async fn local_terminal(app: &App_, cx: &mut Cx) -> anyhow::Result<()> {
    let id = app.update_in(cx, |app, window, cx| {
        app.open_local(window, cx);
        app.active.unwrap()
    })?;
    wait(cx, "本地终端启动", 12, |cx| {
        app.update(cx, |app, _| {
            let s = app.session(id)?;
            match &s.status {
                Status::Connected => Some(Ok(())),
                Status::Failed(why) => Some(Err(anyhow::anyhow!("本地终端打不开：{why:?}"))),
                _ => None,
            }
        })
        .ok()?
    })
    .await??;

    // 文件管理和监控页签对本地终端不可切换。
    app.update_in(cx, |app, window, cx| {
        app.switch(id, Tab::Files, window, cx);
        app.switch(id, Tab::Monitor, window, cx);
        anyhow::ensure!(
            app.session(id).unwrap().tab == Tab::Terminal,
            "本地终端不应该能切到文件管理或监控"
        );
        anyhow::ensure!(
            app.session(id).unwrap().subtitle().starts_with("localhost"),
            "本地终端状态栏地址不对"
        );
        anyhow::Ok(())
    })??;

    let view = app.update(cx, |app, _| app.session(id).unwrap().view.clone())?;
    let shared = view.read_with(cx, |view, _| view.shared().clone());
    pause(cx, 500).await;

    let (cmd, expect) = if cfg!(windows) {
        ("echo v2-local-ok", "v2-local-ok")
    } else {
        ("echo v2-local-$((19+23))", "v2-local-42")
    };
    type_line(cx, cmd)?;
    wait(cx, "本地终端命令输出", 12, |_| (count(&shared, expect) > 0).then_some(())).await?;

    // 输入 exit 后进入已结束状态，点重新打开能新开一个可用的本地终端。
    type_line(cx, "exit")?;
    wait(cx, "本地终端结束", 12, |cx| {
        app.update(cx, |app, _| {
            matches!(app.session(id)?.status, Status::Closed).then_some(())
        })
        .ok()?
    })
    .await?;

    let reopened = app.update_in(cx, |app, window, cx| {
        app.retry(id, window, cx);
        app.active.unwrap()
    })?;
    anyhow::ensure!(reopened == id, "重新打开应保留原标签与分屏位置原地重开");
    wait(cx, "重新打开本地终端", 12, |cx| {
        app.update(cx, |app, _| {
            matches!(app.session(reopened)?.status, Status::Connected).then_some(())
        })
        .ok()?
    })
    .await?;

    // 直接关掉运行中的本地终端标签，不弹确认也不卡。
    app.update_in(cx, |app, window, cx| app.ask_close(reopened, window, cx))?;
    anyhow::ensure!(
        app.update(cx, |app, _| app.session(reopened).is_none() && app.dialog.is_none())?,
        "关掉本地终端标签不该弹窗"
    );
    pass("local-term", "本地终端启动、执行命令、exit 结束、重新打开和直接关标签都对");
    Ok(())
}

async fn import_config(app: &App_, cx: &mut Cx, host: &Host) -> anyhow::Result<()> {
    let dir = store::data_dir().join("import-test");
    fs::create_dir_all(&dir)?;
    let cfg_path = dir.join("ssh_config");
    let cfg = format!(
        "# 验收临时配置\n\
         Host dup-existing\n\
           HostName {}\n\
           Port {}\n\
           User {}\n\
         Host web-prod\n\
           HostName 192.0.2.11\n\
           Port 2222\n\
           User deploy\n\
           IdentityFile ~/.ssh/id_prod\n\
         Host db-prod\n\
           HostName 192.0.2.12\n\
         Host *\n\
           User ops\n",
        host.addr, host.port, host.user
    );
    fs::write(&cfg_path, cfg)?;

    let before_ids: Vec<u64> =
        app.update(cx, |app, _| app.hosts.hosts().iter().map(|h| h.id).collect())?;

    app.update_in(cx, |app, window, cx| {
        app.open_import(window, cx);
        app.load_import_path(cfg_path.clone(), window, cx);
    })?;
    wait(cx, "解析 SSH 配置", 10, |cx| {
        app.update(cx, |app, _| match &app.dialog {
            Some(Dialog::Import(state)) if !state.loading && !state.items.is_empty() => Some(()),
            _ => None,
        })
        .ok()?
    })
    .await?;

    app.update(cx, |app, _| {
        let Some(Dialog::Import(state)) = &app.dialog else {
            anyhow::bail!("导入弹窗没开");
        };
        anyhow::ensure!(state.items.len() == 3, "解析数量不对：{}", state.items.len());
        anyhow::ensure!(state.skipped_wildcards == 1, "通配符统计不对");
        // 已存在主机默认不勾选，新增两台默认勾选。
        anyhow::ensure!(state.items[0].host.duplicate && !state.items[0].selected, "重复主机应默认不勾选");
        anyhow::ensure!(!state.items[1].host.duplicate && state.items[1].selected, "新主机应默认勾选");
        anyhow::ensure!(state.items[1].host.auth == Auth::Key("~/.ssh/id_prod".into()), "密钥位置没读对");
        anyhow::ensure!(state.items[2].host.user == "ops", "Host * 默认用户名没继承");
        anyhow::Ok(())
    })??;

    app.update_in(cx, |app, window, cx| app.submit_import(window, cx))?;
    anyhow::ensure!(app.update(cx, |app, _| app.dialog.is_none())?, "导入完弹窗没关");

    let reloaded = HostStore::open(&store::data_dir())?;
    let added: Vec<_> = reloaded
        .hosts()
        .iter()
        .filter(|h| !before_ids.contains(&h.id))
        .collect();
    anyhow::ensure!(added.len() == 2, "实际导入数量不对：{}", added.len());
    anyhow::ensure!(
        added.iter().any(|h| h.name == "web-prod" && h.port == 2222)
            && added.iter().any(|h| h.name == "db-prod" && h.user == "ops"),
        "导入的主机字段不对：{added:?}"
    );

    // 清理测试导入的两台主机。
    let remove_ids: Vec<u64> = added.iter().map(|h| h.id).collect();
    app.update(cx, |app, _| {
        for id in remove_ids {
            app.hosts.remove(id)?;
        }
        anyhow::Ok(())
    })??;
    let _ = fs::remove_dir_all(&dir);
    pass("import-config", "解析、去重默认不选、通配符继承与批量导入落盘都对");
    Ok(())
}

async fn manage_groups(app: &App_, cx: &mut Cx, host: &Host) -> anyhow::Result<()> {
    app.update_in(cx, |app, window, cx| app.open_manage_groups(window, cx))?;
    pause(cx, 150).await;

    // 1. 新建分组 + 重名拦截
    let input = app.update(cx, |app, _| match &app.dialog {
        Some(Dialog::ManageGroups(mg)) => mg.new_name.clone(),
        _ => unreachable!(),
    })?;
    set(cx, &input, "运维组")?;
    press(cx, "enter")?;
    pause(cx, 150).await;
    anyhow::ensure!(
        app.update(cx, |app, _| app.hosts.groups().iter().any(|(g, _)| g == "运维组"))?,
        "管理分组里没新建成功"
    );
    set(cx, &input, "运维组")?;
    press(cx, "enter")?;
    anyhow::ensure!(
        app.update(cx, |app, _| matches!(&app.dialog, Some(Dialog::ManageGroups(mg)) if mg.error.is_some()))?,
        "重名分组没有提示错误"
    );

    // 2. 原地改名：先按 Esc 只退改名不关弹窗，再真正改名。
    app.update_in(cx, |app, window, cx| app.start_edit_group("运维组".into(), window, cx))?;
    pause(cx, 150).await;
    press(cx, "escape")?;
    pause(cx, 150).await;
    anyhow::ensure!(
        app.update(cx, |app, _| matches!(&app.dialog, Some(Dialog::ManageGroups(mg)) if mg.editing.is_none()))?,
        "改名时按 Esc 应该只退出编辑，不该关掉整个弹窗"
    );
    app.update_in(cx, |app, window, cx| app.start_edit_group("运维组".into(), window, cx))?;
    let edit_input = app.update(cx, |app, _| match &app.dialog {
        Some(Dialog::ManageGroups(mg)) => mg.editing.as_ref().unwrap().input.clone(),
        _ => unreachable!(),
    })?;
    set(cx, &edit_input, "线上组")?;
    press(cx, "enter")?;
    pause(cx, 150).await;
    anyhow::ensure!(
        app.update(cx, |app, _| app.hosts.groups().iter().any(|(g, _)| g == "线上组"))?,
        "原地改名没生效"
    );

    // 3. 非空分组删除先出弹窗内二次确认（即使正处于别的分组改名中，Esc 也要正常取消）；再确认删除后主机回默认分组。
    let temp = app.update(cx, |app, _| {
        app.hosts.put(Host { id: 0, name: "分组测试机".into(), group: "线上组".into(), ..host.clone() })
    })??;
    app.update_in(cx, |app, window, cx| {
        app.start_edit_group("线上组".into(), window, cx);
        app.request_delete_group_in_manager("线上组".into(), window, cx);
    })?;
    anyhow::ensure!(
        app.update(cx, |app, _| matches!(&app.dialog, Some(Dialog::ManageGroups(mg)) if mg.confirming_delete.as_deref() == Some("线上组")))?,
        "删除非空分组前没有二次确认"
    );
    press(cx, "escape")?;
    anyhow::ensure!(
        app.update(cx, |app, _| matches!(&app.dialog, Some(Dialog::ManageGroups(mg)) if mg.confirming_delete.is_none()))?,
        "按 Esc 应该取消删除确认但留着管理分组弹窗"
    );
    app.update_in(cx, |app, window, cx| {
        app.request_delete_group_in_manager("线上组".into(), window, cx);
        app.confirm_delete_group_in_manager(window, cx);
    })?;
    app.update(cx, |app, _| {
        anyhow::ensure!(!app.hosts.groups().iter().any(|(g, _)| g == "线上组"), "分组没删掉");
        anyhow::ensure!(app.hosts.get(temp.id).unwrap().group == DEFAULT_GROUP, "主机没回默认分组");
        app.hosts.remove(temp.id)
    })??;

    // 4. 点“完成”或叉号（close_dialog）即使处于编辑态也能一次关掉弹窗。
    app.update_in(cx, |app, window, cx| {
        app.hosts.add_group("临时组")?;
        app.start_edit_group("临时组".into(), window, cx);
        app.close_dialog(window, cx);
        anyhow::ensure!(app.dialog.is_none(), "编辑态点关闭按钮没能一次关掉弹窗");
        app.hosts.remove_group("临时组")
    })??;
    pass("manage-groups", "新建、重名拦截、原地改名、非空分组二次确认删除都对");
    Ok(())
}

/// 停在第二版第一批的指定画面给人看图。
pub async fn pose(app: &App_, cx: &mut Cx, hold: &str, host: &Host) -> anyhow::Result<()> {
    let add_samples = |cx: &mut Cx| -> anyhow::Result<()> {
        app.update(cx, |app, _| {
            for (name, addr, group) in [
                ("Web 服务器", "web.example.com", "生产环境"),
                ("数据库", "192.0.2.21", "生产环境"),
                ("跳板机", "jump.example.com", "测试环境"),
            ] {
                app.hosts.put(Host {
                    id: 0,
                    name: name.into(),
                    addr: addr.into(),
                    port: 22,
                    user: "ops".into(),
                    group: group.into(),
                    last: None,
                    ..host.clone()
                })?;
            }
            app.hosts.add_group("数据库集群")?;
            anyhow::Ok(())
        })?
    };

    match hold {
        "v2-home" => {
            add_samples(cx)?;
            app.update_in(cx, |app, window, cx| app.filter(Filter::All, window, cx))?;
        }
        "v2-local" => {
            let local_id = app.update_in(cx, |app, window, cx| {
                app.open_local(window, cx);
                app.active.unwrap()
            })?;
            wait(cx, "本地终端启动", 12, |cx| {
                app.update(cx, |app, _| {
                    matches!(app.session(local_id)?.status, Status::Connected).then_some(())
                })
                .ok()?
            })
            .await?;
            let view = app.update(cx, |app, _| app.session(local_id).unwrap().view.clone())?;
            let shared = view.read_with(cx, |view, _| view.shared().clone());
            pause(cx, 600).await;
            let cmd = if cfg!(windows) {
                "echo 'SSH Tool 本地终端 · PowerShell 已就绪'; $PSVersionTable.PSVersion"
            } else {
                "echo 'SSH Tool 本地终端 · 本机 Shell 已就绪'; uname -srm; printf '\\033[32mOK\\033[0m \\033[34mUTF-8 中文正常\\033[0m\\n'"
            };
            type_line(cx, cmd)?;
            wait(cx, "本地终端输出", 10, |_| {
                (count(&shared, "已就绪") > 0).then_some(())
            })
            .await?;
        }
        "v2-import" => {
            add_samples(cx)?;
            app.update_in(cx, |app, window, cx| app.filter(Filter::All, window, cx))?;
            let dir = store::data_dir().join("import-pose");
            fs::create_dir_all(&dir)?;
            let path = dir.join("config");
            fs::write(
                &path,
                "# 示例 OpenSSH 配置\n\
                 Host web-prod\n\
                   HostName web.example.com\n\
                   Port 22\n\
                   User ops\n\
                   IdentityFile ~/.ssh/id_prod\n\
                 Host api-gateway\n\
                   HostName 203.0.113.10\n\
                   Port 2222\n\
                   User deploy\n\
                   IdentityFile ~/.ssh/id_ed25519\n\
                 Host worker-01\n\
                   HostName 203.0.113.11\n\
                   User worker\n\
                 Host cache-redis\n\
                   HostName 198.51.100.8\n\
                 Host *\n\
                   User ops\n",
            )?;
            app.update_in(cx, |app, window, cx| {
                app.open_import(window, cx);
                app.load_import_path(path, window, cx);
            })?;
            wait(cx, "导入列表出来", 10, |cx| {
                app.update(cx, |app, _| match &app.dialog {
                    Some(Dialog::Import(state)) if !state.loading && !state.items.is_empty() => Some(()),
                    _ => None,
                })
                .ok()?
            })
            .await?;
        }
        "v2-groups" => {
            add_samples(cx)?;
            app.update_in(cx, |app, window, cx| {
                app.filter(Filter::All, window, cx);
                app.open_manage_groups(window, cx);
            })?;
        }
        _ => {}
    }
    pause(cx, 500).await;
    Ok(())
}
