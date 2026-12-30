//! 多执行（方案 C）自动验收：
//! 1. 默认仅勾选当前标签页且同步键盘关闭
//! 2. 按分组快选 + 群发“同时执行”只作用于已选标签页
//! 3. 群发“填入”不自动回车
//! 4. 目标进入全屏程序（ALT_SCREEN）时自动跳过且给出提示
//! 5. 开启“同步键盘”后按键与快捷命令实时分发至勾选目标、不串到未勾选标签页
//! 6. 切到文件管理页签自动收起多执行并解除同步，切回终端恢复单标签输入
//! 7. 英文态占位符和按钮文案正常，不截断

use super::*;
use crate::{
    app::broadcast::{BroadcastGroupKey, broadcast_placeholder},
    i18n::{self, Lang},
    store::{Protocol, Shortcut},
    theme::ThemeId,
};

fn send_raw(app: &App_, cx: &mut Cx, id: usize, bytes: &[u8]) -> anyhow::Result<()> {
    let data = bytes.to_vec();
    app.update(cx, |app, _| {
        if let Some(s) = app.session(id) {
            let _ = s.commands.send(Command::Input(data));
        }
    })
}

fn shared_of(app: &App_, cx: &mut Cx, id: usize) -> anyhow::Result<Arc<Shared>> {
    let view = app.update(cx, |app, _| {
        app.session(id)
            .map(|s| s.view.clone())
            .ok_or_else(|| anyhow::anyhow!("会话 {id} 不存在"))
    })??;
    Ok(view.read_with(cx, |v, _| v.shared().clone()))
}

async fn open_extra_ssh(
    app: &App_,
    cx: &mut Cx,
    base: &Host,
    password: &str,
    name: &str,
    group: &str,
) -> anyhow::Result<(Host, usize)> {
    let h = app.update(cx, |app, _| {
        app.hosts.put(Host {
            id: 0,
            name: name.into(),
            group: group.into(),
            protocol: Protocol::Ssh,
            remember: false,
            last: None,
            ..base.clone()
        })
    })??;
    let sid = connect(app, cx, &h, password)?;
    connected(app, cx, sid).await?;
    Ok((h, sid))
}

pub async fn check(
    app: &App_,
    cx: &mut Cx,
    _id: usize,
    host: &Host,
    password: &str,
) -> anyhow::Result<()> {
    app.update_in(cx, |_, window, cx| {
        cx.activate(true);
        window.activate_window();
    })?;
    let initial_lang = app.update(cx, |_, cx| i18n::current(cx))?;
    // 前面的断线重连测试会换掉最初的会话编号，这里取当前连着的终端会话（没有就现连一个）。
    let orig_id = match app.update(cx, |app, _| {
        app.sessions
            .iter()
            .rfind(|s| s.supports_terminal() && matches!(s.status, Status::Connected))
            .map(|s| s.id)
    })? {
        Some(existing) => existing,
        None => {
            let fresh = connect(app, cx, host, password)?;
            connected(app, cx, fresh).await?;
            fresh
        }
    };

    let (h1, s1) = open_extra_ssh(app, cx, host, password, "生产 Web-1", "生产环境").await?;
    let (h2, s2) = open_extra_ssh(app, cx, host, password, "生产 Web-2", "生产环境").await?;
    let (h3, s3) = open_extra_ssh(app, cx, host, password, "网关节点", "网络设备").await?;
    let sh_orig = shared_of(app, cx, orig_id)?;
    let sh1 = shared_of(app, cx, s1)?;
    let sh2 = shared_of(app, cx, s2)?;
    let sh3 = shared_of(app, cx, s3)?;
    pause(cx, 400).await;

    // 1. 首次打开多执行：默认只勾当前活跃标签页且同步键盘关闭。
    app.update_in(cx, |app, window, cx| {
        app.show(Some(s1), window, cx);
        app.toggle_broadcast(window, cx);
        anyhow::ensure!(app.broadcast.open, "多执行栏没打开");
        anyhow::ensure!(!app.broadcast.sync_keys, "首次打开不该默认开启同步键盘");
        anyhow::ensure!(
            app.broadcast.targets.len() == 1 && app.broadcast.targets.contains(&s1),
            "首次打开应只勾当前标签页：{:?}",
            app.broadcast.targets
        );
        anyhow::Ok(())
    })??;

    // 2. 按分组快选“生产环境”：应选中 s1 + s2，不包含 s3 或原始标签 id。
    app.update_in(cx, |app, window, cx| {
        app.select_broadcast_group(BroadcastGroupKey::HostGroup("生产环境".into()), window, cx);
        anyhow::ensure!(
            app.broadcast.targets.contains(&s1)
                && app.broadcast.targets.contains(&s2)
                && !app.broadcast.targets.contains(&s3)
                && !app.broadcast.targets.contains(&orig_id),
            "按分组快选结果不对：{:?}",
            app.broadcast.targets
        );
        anyhow::Ok(())
    })??;

    // 3. 群发“同时执行”：s1 与 s2 都要跑出结果，s3 不受影响。
    let input = app.update(cx, |app, _| {
        app.broadcast
            .input
            .clone()
            .ok_or_else(|| anyhow::anyhow!("多执行输入框未初始化"))
    })??;
    set(cx, &input, "echo mexec-grp-$((20+7))")?;
    app.update_in(cx, |app, window, cx| app.send_broadcast_command(true, window, cx))?;
    wait(cx, "s1 群发输出", 10, |_| (count(&sh1, "mexec-grp-27") > 0).then_some(())).await?;
    wait(cx, "s2 群发输出", 10, |_| (count(&sh2, "mexec-grp-27") > 0).then_some(())).await?;
    pause(cx, 250).await;
    anyhow::ensure!(count(&sh3, "mexec-grp-27") == 0, "未勾选的网关节点不应收到群发命令");
    anyhow::ensure!(
        input.read_with(cx, |s, _| s.value().is_empty()),
        "发送后输入框应清空"
    );

    // 4. 群发“填入”：只填进终端，不自动回车。
    set(cx, &input, "echo mexec-fill-only")?;
    app.update_in(cx, |app, window, cx| app.send_broadcast_command(false, window, cx))?;
    wait(cx, "s1 填入内容", 8, |_| (count(&sh1, "echo mexec-fill-only") > 0).then_some(())).await?;
    wait(cx, "s2 填入内容", 8, |_| (count(&sh2, "echo mexec-fill-only") > 0).then_some(())).await?;
    pause(cx, 300).await;
    let ran_only = |sh: &Shared| {
        screen(sh)
            .into_iter()
            .any(|line| line.trim() == "mexec-fill-only")
    };
    anyhow::ensure!(!ran_only(&sh1) && !ran_only(&sh2), "“填入”不该自动执行命令");
    send_raw(app, cx, s1, &[3])?;
    send_raw(app, cx, s2, &[3])?;
    pause(cx, 250).await;

    // 5. 全屏程序（ALT_SCREEN）自动跳过保护。
    send_raw(app, cx, s2, b"printf '\\033[?1049h'\r")?;
    wait(cx, "s2 进入全屏模式", 8, |cx| {
        app.update(cx, |app, cx| {
            app.session(s2)?.view.read(cx).is_fullscreen_or_mouse().then_some(())
        })
        .ok()?
    })
    .await?;
    app.update(cx, |app, cx| {
        anyhow::ensure!(
            app.broadcast_skipped_fullscreen_count(cx) == 1,
            "应检测到 1 个全屏跳过标签页"
        );
        anyhow::Ok(())
    })??;
    set(cx, &input, "echo mexec-skip-$((30+3))")?;
    app.update_in(cx, |app, window, cx| app.send_broadcast_command(true, window, cx))?;
    wait(cx, "s1 正常执行", 10, |_| (count(&sh1, "mexec-skip-33") > 0).then_some(())).await?;
    send_raw(app, cx, s2, b"printf '\\033[?1049l'\r")?;
    wait(cx, "s2 退出全屏模式", 8, |cx| {
        app.update(cx, |app, cx| {
            (!app.session(s2)?.view.read(cx).is_fullscreen_or_mouse()).then_some(())
        })
        .ok()?
    })
    .await?;
    send_raw(app, cx, s2, b"echo s2-after-alt\r")?;
    wait(cx, "s2 恢复回显", 8, |_| (count(&sh2, "s2-after-alt") > 0).then_some(())).await?;
    anyhow::ensure!(count(&sh2, "mexec-skip-33") == 0, "全屏程序标签页被误发了命令");

    // 6. 实时同步键盘：选中 s1、s2、s3，未选 id；在 s1 敲命令与快捷命令应同步发往 3 台。
    app.update_in(cx, |app, window, cx| {
        app.toggle_broadcast_target(s3, window, cx);
        app.set_broadcast_sync_keys(true, window, cx);
        anyhow::ensure!(app.is_tab_live_synced(s1, cx), "s1 应显示同步中");
        anyhow::ensure!(app.is_tab_live_synced(s2, cx), "s2 应显示同步中");
        anyhow::ensure!(app.is_tab_live_synced(s3, cx), "s3 应显示同步中");
        anyhow::ensure!(!app.is_tab_live_synced(orig_id, cx), "未选的 orig_id 不应显示同步中");
        anyhow::Ok(())
    })??;
    pause(cx, 250).await;
    type_line(cx, "echo mexec-live-$((40+5))")?;
    wait(cx, "s1 同步输出", 10, |_| (count(&sh1, "mexec-live-45") > 0).then_some(())).await?;
    wait(cx, "s2 同步输出", 10, |_| (count(&sh2, "mexec-live-45") > 0).then_some(())).await?;
    wait(cx, "s3 同步输出", 10, |_| (count(&sh3, "mexec-live-45") > 0).then_some(())).await?;
    anyhow::ensure!(count(&sh_orig, "mexec-live-45") == 0, "未勾选的标签页不应收到同步按键");

    // 同步开启时点底部快捷命令，应同步填入 3 个目标（仍不回车）。
    let snip_id = app.update(cx, |app, _| {
        app.shortcuts.put(Shortcut {
            id: 0,
            name: "mexec-snip".into(),
            command: "echo mexec-snip-ok".into(),
            group: String::new(),
        })?;
        app.shortcuts
            .list()
            .last()
            .map(|s| s.id)
            .ok_or_else(|| anyhow::anyhow!("快捷命令未保存"))
    })??;
    app.update_in(cx, |app, window, cx| app.fill(s1, snip_id, window, cx))?;
    wait(cx, "s1 快捷命令填入", 8, |_| (count(&sh1, "echo mexec-snip-ok") > 0).then_some(())).await?;
    wait(cx, "s2 快捷命令填入", 8, |_| (count(&sh2, "echo mexec-snip-ok") > 0).then_some(())).await?;
    wait(cx, "s3 快捷命令填入", 8, |_| (count(&sh3, "echo mexec-snip-ok") > 0).then_some(())).await?;
    pause(cx, 250).await;
    let snip_ran = |sh: &Shared| screen(sh).into_iter().any(|l| l.trim() == "mexec-snip-ok");
    anyhow::ensure!(
        !snip_ran(&sh1) && !snip_ran(&sh2) && !snip_ran(&sh3),
        "同步填入快捷命令不应自动回车"
    );
    for sid in [s1, s2, s3] {
        send_raw(app, cx, sid, &[3])?;
    }
    app.update(cx, |app, _| app.shortcuts.remove(snip_id))??;

    // 7. 验证同步开启时源标签进入全屏会阻止同步快捷命令误发后台，并自动解除同步；
    //    以及切离终端页签自动收起多执行。
    send_raw(app, cx, s1, b"printf '\\033[?1049h'\r")?;
    wait(cx, "s1 进入全屏模式", 8, |cx| {
        app.update(cx, |app, cx| {
            app.session(s1)?.view.read(cx).is_fullscreen_or_mouse().then_some(())
        })
        .ok()?
    })
    .await?;
    let snip_block_id = app.update(cx, |app, _| {
        app.shortcuts.put(Shortcut {
            id: 0,
            name: "mexec-block".into(),
            command: "echo mexec-src-fs-blocked".into(),
            group: String::new(),
        })?;
        app.shortcuts
            .list()
            .last()
            .map(|s| s.id)
            .ok_or_else(|| anyhow::anyhow!("快捷命令未保存"))
    })??;
    app.update_in(cx, |app, window, cx| app.fill(s1, snip_block_id, window, cx))?;
    pause(cx, 250).await;
    anyhow::ensure!(
        count(&sh2, "mexec-src-fs-blocked") == 0 && count(&sh3, "mexec-src-fs-blocked") == 0,
        "源标签在全屏程序内时不应向后台标签同步快捷命令"
    );
    app.update(cx, |app, _| app.shortcuts.remove(snip_block_id))??;
    send_raw(app, cx, s1, b"printf '\\033[?1049l'\r")?;
    wait(cx, "s1 退出全屏模式", 8, |cx| {
        app.update(cx, |app, cx| {
            (!app.session(s1)?.view.read(cx).is_fullscreen_or_mouse()).then_some(())
        })
        .ok()?
    })
    .await?;

    // 取消勾选当前活跃标签页必须立即解除同步键盘，防止分脑。
    app.update_in(cx, |app, window, cx| {
        app.toggle_broadcast_target(s1, window, cx);
        anyhow::ensure!(!app.broadcast.sync_keys, "取消勾选当前活跃标签页必须解除同步键盘");
        app.toggle_broadcast_target(s1, window, cx);
        app.set_broadcast_sync_keys(true, window, cx);
        app.switch(s1, Tab::Files, window, cx);
        anyhow::ensure!(
            !app.broadcast.open && !app.broadcast.sync_keys,
            "切到文件管理页签后必须自动收起并解除同步键盘"
        );
        app.switch(s1, Tab::Terminal, window, cx);
        anyhow::Ok(())
    })??;
    pause(cx, 250).await;
    type_line(cx, "echo mexec-solo-$((50+1))")?;
    wait(cx, "s1 单标签输出", 10, |_| (count(&sh1, "mexec-solo-51") > 0).then_some(())).await?;
    pause(cx, 250).await;
    anyhow::ensure!(
        count(&sh2, "mexec-solo-51") == 0 && count(&sh3, "mexec-solo-51") == 0,
        "解除同步后不该继续广播到其他标签页"
    );

    // 8. 切到另一标签页后重新打开多执行，应默认只勾当前活跃标签页；并验证英文态占位符。
    app.update_in(cx, |app, window, cx| {
        app.show(Some(s3), window, cx);
        app.toggle_broadcast(window, cx);
        anyhow::ensure!(
            app.broadcast.targets.len() == 1 && app.broadcast.targets.contains(&s3),
            "重新打开多执行后应默认只勾当前标签页 s3：{:?}",
            app.broadcast.targets
        );
        app.apply_active_language(Lang::En, window, cx);
        let ph = broadcast_placeholder(app.broadcast.sync_keys);
        anyhow::ensure!(
            ph.contains("single-line command") && app.broadcast.input.is_some(),
            "英文态多执行占位符未刷新：{ph}"
        );
        app.apply_active_language(initial_lang, window, cx);
        app.close_broadcast(window, cx);
        anyhow::Ok(())
    })??;

    // 清理测试会话与临时主机。
    close(app, cx, s3)?;
    close(app, cx, s2)?;
    close(app, cx, s1)?;
    app.update_in(cx, |app, window, cx| {
        for hid in [h1.id, h2.id, h3.id] {
            let _ = app.hosts.remove(hid);
        }
        app.show(Some(orig_id), window, cx);
    })?;
    pass(
        "multi-exec",
        "默认单选、按分组快选、群发执行/填入、全屏自动跳过、同步键盘/快捷命令及自动解除全过",
    );
    Ok(())
}

/// 停在指定的多执行展示画面供双端实物截图。
pub async fn pose(
    app: &App_,
    cx: &mut Cx,
    hold: &str,
    id: usize,
    host: &Host,
    password: &str,
) -> anyhow::Result<()> {
    app.update_in(cx, |_, window, cx| {
        cx.activate(true);
        window.activate_window();
    })?;
    let en = hold == "multi-exec-en";
    let (h1_name, h2_name, h3_name, g_prod, g_net) = if en {
        ("Prod Web-1", "Prod Web-2", "Gateway", "Production", "Network")
    } else {
        ("生产 Web-1", "生产 Web-2", "网关节点", "生产环境", "网络设备")
    };
    let (_, s1) = open_extra_ssh(app, cx, host, password, h1_name, g_prod).await?;
    let (_, _s2) = open_extra_ssh(app, cx, host, password, h2_name, g_prod).await?;
    let (_, s3) = open_extra_ssh(app, cx, host, password, h3_name, g_net).await?;
    let sh1 = shared_of(app, cx, s1)?;

    // 塞入简洁的示例输出，方便截图观感。
    send_raw(app, cx, s1, b"clear && echo 'ops@web1.example.com: status ok' && uname -sr\r")?;
    wait(cx, "截图示例回显", 8, |_| (count(&sh1, "status ok") > 0).then_some(())).await?;

    match hold {
        "multi-exec-bar" => {
            app.update_in(cx, |app, window, cx| {
                app.quick_theme(ThemeId::Cloud, window, cx);
                app.show(Some(s1), window, cx);
                app.toggle_broadcast(window, cx);
                app.select_broadcast_group(BroadcastGroupKey::HostGroup(g_prod.into()), window, cx);
                app.toggle_broadcast_target(s3, window, cx);
                if let Some(input) = &app.broadcast.input {
                    input.update(cx, |st, cx| {
                        st.set_value("systemctl reload nginx && systemctl is-active nginx", window, cx)
                    });
                }
            })?;
        }
        "multi-exec-group" => {
            let (_, s4) = open_extra_ssh(app, cx, host, password, "数据库主库", g_prod).await?;
            // 再加一个已断开会话展示置灰态
            let h_off = app.update(cx, |app, _| {
                app.hosts.put(Host {
                    id: 0,
                    name: "备份节点".into(),
                    group: g_net.into(),
                    protocol: Protocol::Ssh,
                    remember: false,
                    last: None,
                    ..host.clone()
                })
            })??;
            let s_off = connect(app, cx, &h_off, password)?;
            connected(app, cx, s_off).await?;
            send_raw(app, cx, s_off, b"exit\r")?;
            wait(cx, "备份节点断开", 8, |cx| {
                app.update(cx, |app, _| {
                    matches!(app.session(s_off)?.status, Status::Closed).then_some(())
                })
                .ok()?
            })
            .await?;

            // 数据库主库进入 ALT_SCREEN 展示全屏自动跳过保护。
            send_raw(app, cx, s4, b"printf '\\033[?1049h'\r")?;
            wait(cx, "数据库主库进入全屏", 8, |cx| {
                app.update(cx, |app, cx| {
                    app.session(s4)?.view.read(cx).is_fullscreen_or_mouse().then_some(())
                })
                .ok()?
            })
            .await?;

            app.update_in(cx, |app, window, cx| {
                app.quick_theme(ThemeId::Cloud, window, cx);
                app.show(Some(s1), window, cx);
                app.toggle_broadcast(window, cx);
                app.select_broadcast_group(BroadcastGroupKey::HostGroup(g_prod.into()), window, cx);
                if let Some(input) = &app.broadcast.input {
                    input.update(cx, |st, cx| {
                        st.set_value("df -h /var/lib/postgresql", window, cx)
                    });
                }
                let at = At::AboveRight(point(px(1055.), px(636.)));
                app.open_menu(Owner::BroadcastGroups, at, window, cx);
            })?;
        }
        "multi-exec-sync-dark" => {
            app.update_in(cx, |app, window, cx| {
                app.quick_theme(ThemeId::Deepsea, window, cx);
                app.show(Some(s1), window, cx);
                app.toggle_broadcast(window, cx);
                app.select_broadcast_group(BroadcastGroupKey::HostGroup(g_prod.into()), window, cx);
                app.toggle_broadcast_target(s3, window, cx);
                app.set_broadcast_sync_keys(true, window, cx);
            })?;
            pause(cx, 250).await;
            type_text(cx, "tail -n 20 /var/log/nginx/error.log")?;
        }
        "multi-exec-en" => {
            app.update_in(cx, |app, window, cx| {
                app.quick_theme(ThemeId::Cloud, window, cx);
                app.apply_active_language(Lang::En, window, cx);
                app.show(Some(s1), window, cx);
                app.toggle_broadcast(window, cx);
                app.select_broadcast_group(BroadcastGroupKey::HostGroup(g_prod.into()), window, cx);
                app.toggle_broadcast_target(s3, window, cx);
                if let Some(input) = &app.broadcast.input {
                    input.update(cx, |st, cx| st.set_value("uptime && free -h", window, cx));
                }
            })?;
        }
        _ => {}
    }
    let _ = id;
    Ok(())
}
