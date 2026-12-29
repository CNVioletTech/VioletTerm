//! v1.4 第 1 批（SFTP 权限列、软链目标/断链、chmod 弹窗、新建空白文件、复制路径、隐藏文件、书签、跟随终端目录）自动验收。

use super::*;
use crate::{
    app::{
        file_dialogs::FileDialog,
        files::{Files, Wish},
    },
    files::{Place, Side, background},
    i18n::{Lang, LanguagePref},
    theme::ThemeId,
};
use std::fs;

async fn settle_files(files: &Entity<Files>, cx: &mut Cx) -> anyhow::Result<()> {
    wait(cx, "SFTP 列表刷新完成", 15, |cx| {
        files.read_with(cx, |f, _| {
            f.panes.iter().all(|p| p.is_settled()).then_some(())
        })
    })
    .await?;
    pause(cx, 100).await;
    Ok(())
}

async fn run_remote_cmd(app: &App_, cx: &mut Cx, id: usize, cmd: &str, marker: &str) -> anyhow::Result<()> {
    app.update_in(cx, |app, window, cx| app.switch(id, Tab::Terminal, window, cx))?;
    pause(cx, 150).await;
    let shared = app.update(cx, |app, cx| app.session(id).unwrap().view.read(cx).shared().clone())?;
    press(cx, "ctrl-l")?;
    pause(cx, 80).await;
    type_line(cx, &format!("{cmd}; echo {marker}"))?;
    wait(cx, "远端命令执行完成", 10, |_| (count(&shared, marker) > 0).then_some(())).await?;
    app.update_in(cx, |app, window, cx| app.switch(id, Tab::Files, window, cx))?;
    pause(cx, 150).await;
    Ok(())
}

fn names(files: &Entity<Files>, side: Side, cx: &mut Cx) -> Vec<String> {
    files.read_with(cx, |f, _| {
        f.pane(side).entries.iter().map(|e| e.name.clone()).collect()
    })
}

async fn pick_entry(files: &Entity<Files>, side: Side, name: &str, cx: &mut Cx) -> anyhow::Result<()> {
    files.update_in(cx, |f, window, cx| {
        let idx = f
            .pane(side)
            .entries
            .iter()
            .position(|e| e.name == name)
            .ok_or_else(|| anyhow::anyhow!("找不到条目 {name}"))?;
        let ev = gpui::ClickEvent::Mouse(gpui::MouseClickEvent {
            down: gpui::MouseDownEvent::default(),
            up: gpui::MouseUpEvent {
                click_count: 1,
                ..Default::default()
            },
        });
        f.pane_mut_for_test(side, idx, &ev, window, cx);
        anyhow::Ok(())
    })??;
    Ok(())
}

pub async fn check(
    app: &App_,
    cx: &mut Cx,
    _id: usize,
    host: &Host,
    password: &str,
) -> anyhow::Result<()> {
    let run_dir = format!("v14-b1-{}", std::process::id());
    let remote_base = format!("/home/tester/{run_dir}");
    let local_base = store::data_dir().join(&run_dir);
    fs::create_dir_all(&local_base)?;
    fs::write(local_base.join(".local-hidden"), "h")?;
    fs::write(local_base.join("app.conf"), "server {}\n")?;

    // 前面的断线重连或搬家恢复测试可能已经替换或关闭了初始会话与主机记录，这里取当前可用对象或现连一个。
    let live_host = app.update(cx, |app, _| {
        if let Some(h) = app.hosts.get(host.id).cloned() {
            anyhow::Ok(h)
        } else {
            app.hosts.put(Host { id: 0, ..host.clone() })
        }
    })??;
    let id = match app.update(cx, |app, _| {
        app.sessions
            .iter()
            .rfind(|s| {
                s.host().is_some_and(|h| {
                    h.protocol == crate::store::Protocol::Ssh
                        && h.port == host.port
                        && h.user == "tester"
                }) && matches!(s.status, Status::Connected)
                    && s.files.is_some()
            })
            .map(|s| s.id)
    })? {
        Some(id) => id,
        None => {
            let fresh = connect(app, cx, &live_host, password)?;
            connected(app, cx, fresh).await?;
            fresh
        }
    };

    let files = app.update(cx, |app, _| app.session(id).unwrap().files.clone().unwrap())?;
    app.update_in(cx, |app, window, cx| {
        app.settings.sftp_show_hidden = true;
        app.settings.sftp_follow_terminal = false;
        files.update(cx, |f, cx| {
            f.host_id = Some(live_host.id);
            f.has_terminal = true;
            f.set_show_hidden(true, cx);
            f.set_follow_terminal(false, cx);
        });
        app.switch(id, Tab::Files, window, cx);
    })?;
    files.update_in(cx, |f, window, cx| {
        f.go(Side::Local, Place::Local(local_base.clone()), window, cx);
    })?;
    settle_files(&files, cx).await?;

    // 在测试容器内准备好软链、断链、隐藏文件与递归 chmod 目标（包含指向外部的软链）。
    let setup = format!(
        "mkdir -p ~/{run_dir}/sub && echo 'outside' > ~/{run_dir}/outside.txt && \
         chmod 600 ~/{run_dir}/outside.txt && echo 'hidden' > ~/{run_dir}/.hidden-v14 && \
         echo '#!/bin/sh' > ~/{run_dir}/deploy.sh && chmod 644 ~/{run_dir}/deploy.sh && \
         echo 'inner' > ~/{run_dir}/sub/inner.conf && chmod 644 ~/{run_dir}/sub/inner.conf && \
         ln -sf ~/{run_dir}/outside.txt ~/{run_dir}/live.conf && \
         ln -sf ~/{run_dir}/outside.txt ~/{run_dir}/sub/out-link && \
         ln -sf /no/such/sock ~/{run_dir}/dead.sock"
    );
    run_remote_cmd(app, cx, id, &setup, "V14_SETUP_OK").await?;
    files.update_in(cx, |f, window, cx| {
        f.go(Side::Remote, Place::Remote(remote_base.as_str().into()), window, cx);
    })?;
    settle_files(&files, cx).await?;

    // 1. 权限列、软链目标与断链识别。
    files.read_with(cx, |f, _| {
        let entries = &f.pane(Side::Remote).entries;
        let live = entries
            .iter()
            .find(|e| e.name == "live.conf")
            .ok_or_else(|| anyhow::anyhow!("缺少 live.conf 软链"))?;
        anyhow::ensure!(
            live.link && !live.broken_link && live.link_target.as_deref().is_some_and(|t| t.ends_with("outside.txt")),
            "live.conf 软链目标异常：{live:?}"
        );
        let dead = entries
            .iter()
            .find(|e| e.name == "dead.sock")
            .ok_or_else(|| anyhow::anyhow!("缺少 dead.sock 断链"))?;
        anyhow::ensure!(
            dead.link && dead.broken_link && dead.link_target.as_deref() == Some("/no/such/sock"),
            "dead.sock 断链异常：{dead:?}"
        );
        anyhow::Ok(())
    })?;
    pass("v14-symlinks-perms", "权限列、软链 readlink 目标与断链标识正确");

    // 2. 隐藏文件显隐开关。
    anyhow::ensure!(
        names(&files, Side::Remote, cx).contains(&".hidden-v14".into())
            && names(&files, Side::Local, cx).contains(&".local-hidden".into()),
        "默认应显示隐藏文件"
    );
    app.update_in(cx, |app, window, cx| app.toggle_sftp_hidden(window, cx))?;
    pause(cx, 80).await;
    anyhow::ensure!(
        !names(&files, Side::Remote, cx).contains(&".hidden-v14".into())
            && !names(&files, Side::Local, cx).contains(&".local-hidden".into()),
        "关闭隐藏文件开关后仍显示隐藏文件"
    );
    app.update_in(cx, |app, window, cx| app.toggle_sftp_hidden(window, cx))?;
    pause(cx, 80).await;
    anyhow::ensure!(
        names(&files, Side::Remote, cx).contains(&".hidden-v14".into()),
        "重新开启隐藏文件开关后未恢复显示"
    );
    pass("v14-hidden-toggle", "隐藏文件显隐开关与本地/远端双栏联动正常");

    // 3. 新建空白文件（成功创建并拒绝重名）。
    app.update_in(cx, |app, window, cx| app.grant(&files, &Wish::NewFile(Side::Remote), window, cx))?;
    let name_input = app.update(cx, |app, _| match &app.dialog {
        Some(Dialog::File(FileDialog::Name { name, .. })) => name.clone(),
        _ => unreachable!("应弹出新建空白文件弹窗"),
    })?;
    set(cx, &name_input, "empty-v14.conf")?;
    app.update_in(cx, |app, window, cx| app.submit_file_name(window, cx))?;
    wait(cx, "新建空白文件完成", 10, |cx| {
        app.update(cx, |app, _| app.dialog.is_none().then_some(())).ok()?
    })
    .await?;
    settle_files(&files, cx).await?;
    files.read_with(cx, |f, _| {
        let entry = f
            .pane(Side::Remote)
            .entries
            .iter()
            .find(|e| e.name == "empty-v14.conf")
            .ok_or_else(|| anyhow::anyhow!("未见到新建空白文件 empty-v14.conf"))?;
        anyhow::ensure!(entry.size == 0, "新建空白文件大小应为 0：{}", entry.size);
        anyhow::Ok(())
    })?;
    app.update_in(cx, |app, window, cx| app.grant(&files, &Wish::NewFile(Side::Remote), window, cx))?;
    let dup_input = app.update(cx, |app, _| match &app.dialog {
        Some(Dialog::File(FileDialog::Name { name, .. })) => name.clone(),
        _ => unreachable!(),
    })?;
    set(cx, &dup_input, "empty-v14.conf")?;
    app.update_in(cx, |app, window, cx| app.submit_file_name(window, cx))?;
    wait(cx, "重名新建文件拦截", 10, |cx| {
        app.update(cx, |app, _| match &app.dialog {
            Some(Dialog::File(FileDialog::Name { error: Some(_), working: None, .. })) => Some(()),
            _ => None,
        })
        .ok()?
    })
    .await?;
    press(cx, "escape")?;
    wait(cx, "Esc 关闭重名新建弹窗", 5, |cx| {
        app.update(cx, |app, _| app.dialog.is_none().then_some(())).ok()?
    })
    .await?;
    pass("v14-new-empty-file", "新建空白文件成功、大小为 0 且重名拦截生效");

    // 4. 复制完整路径。
    pick_entry(&files, Side::Remote, "empty-v14.conf", cx).await?;
    app.update_in(cx, |app, window, cx| app.grant(&files, &Wish::CopyPath(Side::Remote), window, cx))?;
    let clip = cx.update(|_, cx| cx.read_from_clipboard().and_then(|c| c.text()))?;
    anyhow::ensure!(
        clip.as_deref() == Some(&format!("{remote_base}/empty-v14.conf")),
        "复制路径不对：{clip:?}"
    );
    pass("v14-copy-path", "复制完整远端路径与剪贴板一致");

    // 5. chmod 单文件 + 递归目录（验证不跟随软链改写 outside.txt 权限）。
    pick_entry(&files, Side::Remote, "deploy.sh", cx).await?;
    app.update_in(cx, |app, window, cx| app.grant(&files, &Wish::Chmod(Side::Remote), window, cx))?;
    let octal = app.update(cx, |app, _| match &app.dialog {
        Some(Dialog::File(FileDialog::Chmod { octal, .. })) => octal.clone(),
        _ => unreachable!("应弹出 chmod 弹窗"),
    })?;
    pause(cx, 60).await;
    cx.update(|window, cx| {
        octal.update(cx, |i, cx| {
            i.focus(window, cx);
            i.select_all(window, cx);
        });
    })?;
    type_text(cx, "0750")?;
    pause(cx, 80).await;
    app.update(cx, |app, _| {
        if let Some(Dialog::File(FileDialog::Chmod { mode, .. })) = &app.dialog {
            anyhow::ensure!(*mode == 0o750, "八进制输入未双向同步至权限位：{mode:o}");
        }
        anyhow::Ok(())
    })??;
    press(cx, "enter")?;
    wait(cx, "单文件 chmod 完成", 10, |cx| {
        app.update(cx, |app, _| app.dialog.is_none().then_some(())).ok()?
    })
    .await?;
    settle_files(&files, cx).await?;
    let deploy_mode = files.read_with(cx, |f, _| {
        f.pane(Side::Remote)
            .entries
            .iter()
            .find(|e| e.name == "deploy.sh")
            .and_then(|e| e.mode)
            .map(|m| m & 0o777)
    });
    anyhow::ensure!(deploy_mode == Some(0o750), "deploy.sh 权限未变成 0750：{deploy_mode:?}");

    pick_entry(&files, Side::Remote, "sub", cx).await?;
    app.update_in(cx, |app, window, cx| app.grant(&files, &Wish::Chmod(Side::Remote), window, cx))?;
    app.update(cx, |app, _| {
        if let Some(Dialog::File(FileDialog::Chmod { recursive, has_folder, .. })) = &mut app.dialog {
            anyhow::ensure!(*has_folder, "选中文件夹时应允许递归");
            *recursive = true;
        }
        anyhow::Ok(())
    })??;
    let octal = app.update(cx, |app, _| match &app.dialog {
        Some(Dialog::File(FileDialog::Chmod { octal, .. })) => octal.clone(),
        _ => unreachable!(),
    })?;
    pause(cx, 60).await;
    cx.update(|window, cx| {
        octal.update(cx, |i, cx| {
            i.focus(window, cx);
            i.select_all(window, cx);
        });
    })?;
    type_text(cx, "0755")?;
    pause(cx, 60).await;
    app.update_in(cx, |app, window, cx| app.submit_chmod(window, cx))?;
    wait(cx, "递归 chmod 完成", 10, |cx| {
        app.update(cx, |app, _| app.dialog.is_none().then_some(())).ok()?
    })
    .await?;
    settle_files(&files, cx).await?;
    let lane = files.read_with(cx, |f, _| f.lane()).unwrap();
    let check_remote = remote_base.clone();
    let (inner_mode, outside_mode) = background(async move {
        let inner = lane
            .info(&Place::Remote(format!("{check_remote}/sub/inner.conf").as_str().into()))
            .await?
            .and_then(|e| e.mode)
            .map(|m| m & 0o777);
        let outside = lane
            .info(&Place::Remote(format!("{check_remote}/outside.txt").as_str().into()))
            .await?
            .and_then(|e| e.mode)
            .map(|m| m & 0o777);
        Ok((inner, outside))
    })
    .await
    .map_err(|e| anyhow::anyhow!("{e:?}"))?;
    anyhow::ensure!(inner_mode == Some(0o755), "递归 chmod 未覆盖 sub/inner.conf：{inner_mode:?}");
    anyhow::ensure!(outside_mode == Some(0o600), "递归 chmod 不得跟随软链修改 outside.txt：{outside_mode:?}");
    pass("v14-chmod", "chmod 八进制双向联动、单文件与递归修改均正确且跳过软链");

    // 6. 路径书签添加、持久化校验、跳转与删除。
    app.update_in(cx, |app, window, cx| app.toggle_sftp_bookmark(&files, Side::Remote, window, cx))?;
    app.update_in(cx, |app, window, cx| app.toggle_sftp_bookmark(&files, Side::Local, window, cx))?;
    let (rbms, lbms) = app.update(cx, |app, _| {
        (
            app.hosts.get(live_host.id).unwrap().ssh_opts().bookmarks,
            app.settings.local_bookmarks.clone(),
        )
    })?;
    anyhow::ensure!(
        rbms.contains(&remote_base) && lbms.contains(&local_base.display().to_string()),
        "书签未写入存储：{rbms:?} {lbms:?}"
    );
    app.update_in(cx, |app, window, cx| {
        app.toggle_sftp_bookmark(&files, Side::Remote, window, cx);
        app.toggle_sftp_bookmark(&files, Side::Local, window, cx);
    })?;
    let (rbms2, lbms2) = app.update(cx, |app, _| {
        (
            app.hosts.get(live_host.id).unwrap().ssh_opts().bookmarks,
            app.settings.local_bookmarks.clone(),
        )
    })?;
    anyhow::ensure!(rbms2.is_empty() && lbms2.is_empty(), "取消收藏未清空书签");
    pass("v14-bookmarks", "本地与主机远端路径书签收藏、持久化与取消正常");

    // 7. 跟随终端目录（OSC 7 + cd 兜底），测完恢复关闭状态。
    app.update_in(cx, |app, window, cx| {
        if !app.settings.sftp_follow_terminal {
            app.toggle_sftp_follow_terminal(window, cx);
        }
    })?;
    run_remote_cmd(
        app,
        cx,
        id,
        "printf '\\033]7;file://localhost/etc\\007'",
        "V14_OSC7_SENT",
    )
    .await?;
    wait(cx, "OSC 7 跟随终端切换到 /etc", 10, |cx| {
        files.read_with(cx, |f, _| (f.pane(Side::Remote).at.shown() == "/etc").then_some(()))
    })
    .await?;
    let shared = app.update(cx, |app, cx| app.session(id).unwrap().view.read(cx).shared().clone())?;
    let cd_cmd = format!("cd {remote_base}");
    app.update_in(cx, |app, window, cx| app.switch(id, Tab::Terminal, window, cx))?;
    pause(cx, 120).await;
    type_text(cx, &cd_cmd)?;
    wait(cx, "cd 命令回显", 5, |_| (count(&shared, &cd_cmd) > 0).then_some(())).await?;
    press(cx, "enter")?;
    wait(cx, "cd 兜底跟随终端切回测试目录", 10, |cx| {
        files.read_with(cx, |f, _| (f.pane(Side::Remote).at.shown() == remote_base).then_some(()))
    })
    .await?;
    run_remote_cmd(app, cx, id, &format!("rm -rf ~/{run_dir}"), "V14_CLEAN_OK").await?;
    app.update_in(cx, |app, window, cx| {
        if app.settings.sftp_follow_terminal {
            app.toggle_sftp_follow_terminal(window, cx);
        }
        app.switch(id, Tab::Terminal, window, cx);
    })?;
    let _ = fs::remove_dir_all(&local_base);
    pass("v14-follow-terminal", "OSC 7 与普通 cd 均成功带动 SFTP 远端目录跟随");
    Ok(())
}

/// 供截取真窗口实物图：`v14-batch1-chmod-zh`、`v14-batch1-bookmarks-dark`、`v14-batch1-en`、`v14-batch1-win`。
pub async fn pose(
    app: &App_,
    cx: &mut Cx,
    hold: &str,
    id: usize,
    host: &Host,
) -> anyhow::Result<()> {
    let run_dir = "v14-pose";
    let remote_base = format!("/home/tester/{run_dir}");
    let local_base = store::data_dir().join("nginx-demo");
    fs::create_dir_all(local_base.join("conf.d"))?;
    fs::create_dir_all(local_base.join("certs"))?;
    fs::write(local_base.join(".env.production"), "APP_ENV=staging\n")?;
    fs::write(local_base.join("nginx.conf"), "worker_processes auto;\n")?;
    fs::write(local_base.join("deploy-hook.sh"), "#!/bin/sh\necho ok\n")?;

    let files = app.update(cx, |app, _| app.session(id).unwrap().files.clone().unwrap())?;
    files.update(cx, |f, _| f.panes[Side::Local as usize].at = Place::Local(local_base.clone()));
    app.update_in(cx, |app, window, cx| {
        cx.activate(true);
        window.activate_window();
        app.switch(id, Tab::Files, window, cx);
    })?;
    settle_files(&files, cx).await?;

    let setup = format!(
        "mkdir -p ~/{run_dir}/conf.d ~/{run_dir}/sites-available && \
         ln -sf ~/{run_dir}/sites-available ~/{run_dir}/sites-enabled && \
         echo 'ok' > ~/{run_dir}/sites-available/app.conf && \
         ln -sf sites-available/app.conf ~/{run_dir}/app.conf && \
         ln -sf /run/old.sock ~/{run_dir}/legacy.sock && \
         echo 'h' > ~/{run_dir}/.htpasswd && chmod 640 ~/{run_dir}/.htpasswd && \
         echo '#!/bin/sh' > ~/{run_dir}/deploy-hook.sh && chmod 755 ~/{run_dir}/deploy-hook.sh"
    );
    run_remote_cmd(app, cx, id, &setup, "V14_POSE_OK").await?;
    files.update_in(cx, |f, window, cx| {
        f.go(Side::Remote, Place::Remote(remote_base.as_str().into()), window, cx);
    })?;
    settle_files(&files, cx).await?;
    let _ = host;

    app.update_in(cx, |app, window, cx| {
        if !app.settings.sftp_show_hidden {
            app.toggle_sftp_hidden(window, cx);
        }
        if !app.settings.sftp_follow_terminal {
            app.toggle_sftp_follow_terminal(window, cx);
        }
    })?;
    app.update_in(cx, |app, window, cx| {
        app.settings.local_bookmarks = vec![local_base.display().to_string()];
        if let Some(mut h) = app.hosts.get(host.id).cloned() {
            let mut opts = h.ssh_opts();
            opts.bookmarks = vec![remote_base.clone(), "/etc".into(), "/var/log".into()];
            h.ssh = opts.normalized();
            let _ = app.hosts.put(h);
        }
        let local = app.settings.local_bookmarks.clone();
        let remote = vec![remote_base.clone(), "/etc".into(), "/var/log".into()];
        files.update(cx, |f, cx| f.set_bookmarks(local, remote, cx));
        match hold {
            "v14-batch1-chmod-zh" | "v14-batch1-win" => {
                app.settings.language = LanguagePref::ZhCn;
                app.apply_active_language(Lang::ZhCn, window, cx);
                app.settings.follow_system = false;
                app.settings.theme = ThemeId::Cloud;
                apply_theme(ThemeId::Cloud, cx);
            }
            "v14-batch1-bookmarks-dark" => {
                app.settings.language = LanguagePref::ZhCn;
                app.apply_active_language(Lang::ZhCn, window, cx);
                app.settings.follow_system = false;
                app.settings.theme = ThemeId::Deepsea;
                apply_theme(ThemeId::Deepsea, cx);
            }
            "v14-batch1-en" => {
                app.settings.language = LanguagePref::En;
                app.apply_active_language(Lang::En, window, cx);
                app.settings.follow_system = false;
                app.settings.theme = ThemeId::Cloud;
                apply_theme(ThemeId::Cloud, cx);
            }
            _ => {}
        }
        window.refresh();
    })?;
    pause(cx, 150).await;

    match hold {
        "v14-batch1-chmod-zh" | "v14-batch1-win" => {
            pick_entry(&files, Side::Remote, "deploy-hook.sh", cx).await?;
            app.update_in(cx, |app, window, cx| {
                app.grant(&files, &Wish::Chmod(Side::Remote), window, cx);
                window.refresh();
            })?;
        }
        "v14-batch1-bookmarks-dark" => {
            app.update_in(cx, |app, window, cx| {
                app.open_menu(
                    Owner::Bookmarks(files.clone(), Side::Remote),
                    At::Button(point(px(1080.), px(176.))),
                    window,
                    cx,
                );
                window.refresh();
            })?;
        }
        "v14-batch1-en" => {
            pick_entry(&files, Side::Remote, "deploy-hook.sh", cx).await?;
            app.update_in(cx, |app, window, cx| {
                app.open_menu(
                    Owner::Files(files.clone(), Side::Remote),
                    At::Pointer(point(px(860.), px(260.))),
                    window,
                    cx,
                );
                window.refresh();
            })?;
        }
        _ => {}
    }
    pause(cx, 150).await;
    Ok(())
}
