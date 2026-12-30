//! v1.5 第 1 批（自由分屏窗格、SSH 复用通道、跨机分屏联动多执行、标签改色/锁定/拖拽重排/右键菜单）自动验收。

use super::*;
use crate::{
    app::tabs::{FocusDir, MAX_SPLIT_PANES, SplitAxis, TabColor},
    i18n::{Lang, LanguagePref},
    theme::ThemeId,
};
use std::sync::atomic::{AtomicU64, Ordering};

static CMD_SEQ: AtomicU64 = AtomicU64::new(1);

async fn run_marker(
    app: &App_,
    sid: usize,
    cx: &mut Cx,
    cmd: &str,
    prefix: &str,
) -> anyhow::Result<String> {
    let seq = CMD_SEQ.fetch_add(1, Ordering::Relaxed);
    let token = format!("{prefix}_{seq}_42");
    let view = app.update(cx, |app, _| app.session(sid).unwrap().view.clone())?;
    let shared = view.read_with(cx, |v, _| v.shared().clone());
    let before_frames = view.read_with(cx, |v, _| v.frames);
    app.update_in(cx, |app, window, cx| {
        app.focus_pane(sid, window, cx);
        window.focus(&view.focus_handle(cx), cx);
        view.update(cx, |_, cx| cx.notify());
    })?;
    wait(cx, "分屏窗格绘制就绪", 5, |cx| {
        let frames = view.read_with(cx, |v, _| v.frames);
        let rows = view.read_with(cx, |v, _| v.size().rows);
        (frames > before_frames && rows >= 4).then_some(())
    })
    .await?;
    pause(cx, 60).await;
    type_line(cx, &format!("{cmd}; echo {prefix}_{seq}_$((20+22))"))?;
    wait(cx, prefix, 15, |_| (count(&shared, &token) > 0).then_some(())).await?;
    Ok(token)
}

async fn wait_connected(app: &App_, sid: usize, cx: &mut Cx, what: &str) -> anyhow::Result<()> {
    wait(cx, what, 15, |cx| {
        app.update(cx, |app, _| {
            matches!(app.session(sid)?.status, Status::Connected).then_some(())
        })
        .ok()
        .flatten()
    })
    .await
}

pub async fn check(
    app: &App_,
    cx: &mut Cx,
    _id: usize,
    host: &Host,
    password: &str,
) -> anyhow::Result<()> {
    let live_host = app.update(cx, |app, _| {
        if let Some(h) = app.hosts.get(host.id).cloned() {
            anyhow::Ok(h)
        } else {
            app.hosts.put(Host { id: 0, ..host.clone() })
        }
    })??;
    // 确保有一个干净的已连接 SSH 主会话。
    let p1 = match app.update(cx, |app, _| {
        app.sessions
            .iter()
            .rfind(|s| {
                s.host().is_some_and(|h| {
                    h.protocol == crate::store::Protocol::Ssh
                        && h.port == live_host.port
                        && h.user == "tester"
                }) && matches!(s.status, Status::Connected)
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
    app.update_in(cx, |app, window, cx| {
        app.switch(p1, Tab::Terminal, window, cx);
        app.close_broadcast(window, cx);
    })?;
    let tab_id = app.update(cx, |app, _| app.tab_id_of_session(p1).unwrap())?;

    // 1. 同机 SSH 向右分屏 -> 复用同一个 Arc<Link> 通道秒开。
    app.update_in(cx, |app, window, cx| {
        app.split_pane_same(p1, SplitAxis::Horizontal, window, cx);
    })?;
    let leaves_after_h = app.update(cx, |app, _| app.tab(tab_id).unwrap().tree.leaves())?;
    anyhow::ensure!(leaves_after_h.len() == 2, "向右分屏后应有 2 个窗格，实际 {}", leaves_after_h.len());
    let p2 = leaves_after_h[1];
    wait_connected(app, p2, cx, "分屏窗格 2 SSH 通道就绪").await?;
    let reused = app.update(cx, |app, _| {
        let l1 = app.session(p1)?.link.as_ref()?;
        let l2 = app.session(p2)?.link.as_ref()?;
        Some(Arc::ptr_eq(l1, l2))
    })?;
    anyhow::ensure!(reused == Some(true), "同机分屏应复用同一条 SSH 连接（Arc::ptr_eq）");
    let shared_files = app.update(cx, |app, _| {
        let f1 = app.session(p1)?.files.as_ref()?.entity_id();
        let f2 = app.session(p2)?.files.as_ref()?.entity_id();
        Some(f1 == f2)
    })?;
    anyhow::ensure!(shared_files == Some(true), "同机分屏应共享 Files 实体");
    let tok1 = run_marker(app, p1, cx, ":", "V15_P1").await?;
    let tok2 = run_marker(app, p2, cx, ":", "V15_P2").await?;
    let s1 = app.update(cx, |app, cx| app.session(p1).unwrap().view.read(cx).shared().clone())?;
    let s2 = app.update(cx, |app, cx| app.session(p2).unwrap().view.read(cx).shared().clone())?;
    anyhow::ensure!(
        count(&s1, &tok2) == 0 && count(&s2, &tok1) == 0,
        "两个分屏窗格输出互不串台"
    );
    pass("v15b1-mux-split", "同机 SSH 向右分屏秒开并复用同一 Arc<Link> 与共享 Files");

    // 2. 混合 3/4 窗格分屏（本地终端 + 跨主机独立 SSH）、4 窗格上限、比例钳制与方向键切焦点。
    app.update_in(cx, |app, window, cx| {
        app.split_with_target(tab_id, p2, SplitAxis::Vertical, None, window, cx);
    })?;
    let leaves_3 = app.update(cx, |app, _| app.tab(tab_id).unwrap().tree.leaves())?;
    anyhow::ensure!(leaves_3.len() == 3, "加入本地终端后应有 3 个窗格");
    let p3 = leaves_3.iter().copied().find(|&id| id != p1 && id != p2).unwrap();
    wait_connected(app, p3, cx, "本地终端分屏窗格就绪").await?;

    // 第 4 个窗格：跨主机（新建一个独立 Host 条目，测试独立 Link 与聚焦跟随 SFTP）。
    // 使用临时密码提交，避免依赖钥匙串且同步覆盖 AskSecret 续连分屏占位窗格的路径。
    let host2 = app.update(cx, |app, _| {
        app.hosts.put(Host {
            id: 0,
            name: "V15-Node2".into(),
            group: "测试环境".into(),
            remember: false,
            ..live_host.clone()
        })
    })??;
    app.update_in(cx, |app, window, cx| {
        app.split_with_target(tab_id, p1, SplitAxis::Vertical, Some(host2.clone()), window, cx);
    })?;
    let leaves_4 = app.update(cx, |app, _| app.tab(tab_id).unwrap().tree.leaves())?;
    anyhow::ensure!(leaves_4.len() == MAX_SPLIT_PANES, "应有 4 个窗格");
    let p4 = leaves_4
        .iter()
        .copied()
        .find(|&id| id != p1 && id != p2 && id != p3)
        .unwrap();
    let ask_input = wait(cx, "第 4 窗格密码框", 10, |cx| {
        app.update(cx, |app, _| match &app.dialog {
            Some(Dialog::Secret(ask)) => Some(ask.secret.clone()),
            _ => None,
        })
        .ok()?
    })
    .await?;
    set(cx, &ask_input, password)?;
    app.update_in(cx, |app, window, cx| app.submit_secret(window, cx))?;
    wait_connected(app, p4, cx, "第 4 窗格独立 SSH 就绪").await?;

    // 试图再分第 5 个窗格 -> 应被拦在 4 个。
    app.update_in(cx, |app, window, cx| {
        app.split_pane_same(p4, SplitAxis::Horizontal, window, cx);
    })?;
    let still_4 = app.update(cx, |app, _| app.tab(tab_id).unwrap().tree.leaf_count())?;
    anyhow::ensure!(still_4 == MAX_SPLIT_PANES, "第 5 窗格必须被上限拦截");

    // 验证比例钳制与方向键导航。
    app.update(cx, |app, cx| {
        let root_branch = match &app.tab(tab_id).unwrap().tree {
            crate::app::tabs::SplitNode::Branch { id, .. } => *id,
            _ => unreachable!(),
        };
        app.tab_mut(tab_id).unwrap().tree.set_branch_ratio(root_branch, 0.01);
        let ratio = match &app.tab(tab_id).unwrap().tree {
            crate::app::tabs::SplitNode::Branch { ratio, .. } => *ratio,
            _ => unreachable!(),
        };
        assert!((ratio - 0.15).abs() < 1e-4, "比例应被钳制到 0.15，实际 {ratio}");
        app.reset_split_ratio(tab_id, root_branch, cx);
    })?;
    pause(cx, 120).await;
    app.update_in(cx, |app, window, cx| {
        app.focus_pane(p1, window, cx);
        app.focus_pane_dir(FocusDir::Right, window, cx);
    })?;
    let moved_right = app.update(cx, |app, _| app.active)?;
    anyhow::ensure!(moved_right == Some(p2) || moved_right == Some(p3), "方向键应切到右侧窗格：{moved_right:?}");

    // 验证文件管理页签跟随焦点 SSH 窗格（且聚焦本地终端时自动切到同标签 SSH 窗格）。
    app.update_in(cx, |app, window, cx| {
        app.focus_pane(p4, window, cx);
        app.switch(p4, Tab::Files, window, cx);
    })?;
    let files_title = app.update(cx, |app, cx| {
        let sid = app.active?;
        Some(app.session(sid)?.files.as_ref()?.read(cx).title.to_string())
    })?;
    anyhow::ensure!(files_title.as_deref() == Some("V15-Node2"), "文件管理应跟随 V15-Node2，实际 {files_title:?}");
    app.update_in(cx, |app, window, cx| {
        app.switch(p4, Tab::Terminal, window, cx);
        app.focus_pane(p3, window, cx);
        app.switch(p3, Tab::Files, window, cx);
    })?;
    let auto_ssh = app.update(cx, |app, _| app.active.map(|sid| !app.session(sid).unwrap().is_local()))?;
    anyhow::ensure!(auto_ssh == Some(true), "从本地终端窗格点文件管理应自动切换到兄弟 SSH 窗格");
    app.update_in(cx, |app, window, cx| {
        app.switch(p1, Tab::Terminal, window, cx);
    })?;
    pass("v15b1-4pane-nav", "4 窗格混合分屏、上限拦截、比例钳制、方向键切焦点与 SFTP 跟随焦点 SSH 通过");

    // 3. 多执行按窗格联动：只勾选 p1 + p2，不勾选 p3（本地）和 p4。
    let s4 = app.update(cx, |app, cx| app.session(p4).unwrap().view.read(cx).shared().clone())?;
    app.update_in(cx, |app, window, cx| {
        app.focus_pane(p1, window, cx);
        app.toggle_broadcast(window, cx);
        app.broadcast.targets.clear();
        app.broadcast.targets.insert(p1);
        app.broadcast.targets.insert(p2);
        app.broadcast.input.as_ref().unwrap().update(cx, |st, cx| {
            st.set_value("echo V15_BATCH_OK_99", window, cx);
        });
        app.send_broadcast_command(true, window, cx);
    })?;
    wait(cx, "群发命令命中窗格 1", 10, |_| (count(&s1, "V15_BATCH_OK_99") > 0).then_some(())).await?;
    wait(cx, "群发命令命中窗格 2", 10, |_| (count(&s2, "V15_BATCH_OK_99") > 0).then_some(())).await?;
    pause(cx, 250).await;
    anyhow::ensure!(count(&s4, "V15_BATCH_OK_99") == 0, "未勾选的窗格 4 不应收到群发命令");
    app.update_in(cx, |app, window, cx| {
        app.set_broadcast_sync_keys(true, window, cx);
        app.focus_pane(p1, window, cx);
    })?;
    let p1_view = app.update(cx, |app, _| app.session(p1).unwrap().view.clone())?;
    app.update_in(cx, |_, window, cx| window.focus(&p1_view.focus_handle(cx), cx))?;
    type_line(cx, "echo V15_SYNC_KEY_77")?;
    wait(cx, "同步键盘命中窗格 1", 10, |_| (count(&s1, "V15_SYNC_KEY_77") > 0).then_some(())).await?;
    wait(cx, "同步键盘命中窗格 2", 10, |_| (count(&s2, "V15_SYNC_KEY_77") > 0).then_some(())).await?;
    pause(cx, 200).await;
    anyhow::ensure!(count(&s4, "V15_SYNC_KEY_77") == 0, "未勾选的窗格 4 不应收到同步键盘");
    app.update_in(cx, |app, window, cx| app.close_broadcast(window, cx))?;
    pass("v15b1-multi-exec-pane", "多执行群发与实时同步键盘按窗格精确隔离");

    // 4. 关闭原始主窗格 p1，验证复用兄弟窗格 p2 的 Link 和共享 Files（含 Wish 订阅）仍活着；再收起 p3/p4 回到单窗格。
    let shared_files_ent = app.update(cx, |app, _| app.session(p2).unwrap().files.clone().unwrap())?;
    app.update_in(cx, |app, window, cx| {
        app.ask_close_pane(p1, window, cx);
    })?;
    let p2_still_alive = app.update(cx, |app, _| {
        app.session(p2).is_some_and(|s| {
            matches!(s.status, Status::Connected)
                && s.link.as_ref().is_some_and(|l| !l.is_closed())
        })
    })?;
    anyhow::ensure!(p2_still_alive, "关闭原始窗格 1 后，复用窗格 2 的 SSH 连接必须保持存活");
    let _ = run_marker(app, p2, cx, ":", "V15_SURVIVE").await?;
    shared_files_ent.update(cx, |_, cx| {
        cx.emit(crate::app::files::Wish::NewFolder(crate::files::Side::Remote));
    });
    // GPUI 的 cx.emit 会在外层 update_in 结束刷新效应队列后派发给订阅者。
    wait(cx, "共享 Files Wish 订阅打开新建文件夹弹窗", 5, |cx| {
        app.update(cx, |app, _| matches!(app.dialog, Some(Dialog::File(_))).then_some(()))
            .ok()
            .flatten()
    })
    .await?;
    app.update_in(cx, |app, window, cx| {
        app.escape_dialog(window, cx);
        app.ask_close_pane(p3, window, cx);
        app.ask_close_pane(p4, window, cx);
    })?;
    anyhow::ensure!(
        app.update(cx, |app, _| app.tab(tab_id).unwrap().tree.leaf_count())? == 1,
        "关闭其余分屏窗格后应恢复为单窗格"
    );
    pass("v15b1-safe-close", "关闭原始窗格不影响复用兄弟窗格连接与共享 Files Wish 订阅");

    // 5. 标签增强：克隆、颜色标记、锁定防误关、拖拽排序、关闭右侧 / 关闭其他（跳过已锁）。
    app.update_in(cx, |app, window, cx| {
        app.set_tab_color(tab_id, Some(TabColor::Red), cx);
        app.toggle_tab_lock(tab_id, window, cx);
        app.ask_close_tab(tab_id, window, cx);
    })?;
    anyhow::ensure!(
        app.update(cx, |app, _| app.tab(tab_id).is_some_and(|t| t.locked && t.color == Some(TabColor::Red)))?,
        "已锁定标签页不能被关闭按钮关掉"
    );
    // 克隆当前标签 + 开 1 个本地标签用于测试排序和批量关闭。
    app.update_in(cx, |app, window, cx| {
        app.duplicate_tab(tab_id, window, cx);
    })?;
    let t2 = app.update(cx, |app, _| app.active_tab_id().unwrap())?;
    anyhow::ensure!(t2 != tab_id, "克隆标签应产生新的 tab_id");
    let dup_ask = wait(cx, "克隆标签密码框", 10, |cx| {
        app.update(cx, |app, _| match &app.dialog {
            Some(Dialog::Secret(ask)) => Some(ask.secret.clone()),
            _ => None,
        })
        .ok()?
    })
    .await?;
    set(cx, &dup_ask, password)?;
    app.update_in(cx, |app, window, cx| app.submit_secret(window, cx))?;
    app.update_in(cx, |app, window, cx| {
        app.open_local(window, cx);
    })?;
    let t3 = app.update(cx, |app, _| app.active_tab_id().unwrap())?;

    // 拖拽排序：把 t3 移到 tab_id 前面，再把 tab_id 移到最后。
    app.update(cx, |app, cx| {
        app.move_tab_before(t3, tab_id, cx);
        assert_eq!(app.tabs.first().map(|t| t.tab_id), Some(t3));
        app.move_tab_to_end(tab_id, cx);
        assert_eq!(app.tabs.last().map(|t| t.tab_id), Some(tab_id));
    })?;
    // 从 t3 关闭右侧标签：t2 未锁被关掉，tab_id 已锁必须保留！
    app.update_in(cx, |app, window, cx| {
        app.ask_close_tabs_to_right(t3, window, cx);
    })?;
    let alive_ids: Vec<usize> = app.update(cx, |app, _| app.tabs.iter().map(|t| t.tab_id).collect())?;
    anyhow::ensure!(
        alive_ids.contains(&t3) && alive_ids.contains(&tab_id) && !alive_ids.contains(&t2),
        "关闭右侧标签应关掉 t2 并保留已锁定的 tab_id：{alive_ids:?}"
    );
    // 从 t3 关闭其他标签：仍保留已锁定的 tab_id！
    app.update_in(cx, |app, window, cx| {
        app.ask_close_other_tabs(t3, window, cx);
    })?;
    anyhow::ensure!(
        app.update(cx, |app, _| app.tab(tab_id).is_some())?,
        "关闭其他标签必须跳过已锁定的 tab_id"
    );
    // 清理测试创建的临时状态，留给后续回归测试。
    app.update_in(cx, |app, window, cx| {
        app.toggle_tab_lock(tab_id, window, cx);
        app.set_tab_color(tab_id, None, cx);
        app.close_tabs_now(&[t3], window, cx);
        let _ = app.hosts.remove(host2.id);
        app.show(Some(p2), window, cx);
    })?;
    pass("v15b1-tab-actions", "标签克隆、改色、锁定防误关、拖拽排序与批量关闭跳过已锁全通过");
    Ok(())
}

pub async fn pose(
    app: &App_,
    cx: &mut Cx,
    hold: &str,
    _id: usize,
    host: &Host,
    password: &str,
) -> anyhow::Result<()> {
    let english = hold == "v15-batch1-en";
    let cloud = hold == "v15-batch1-menu-cloud";
    app.update_in(cx, |app, window, cx| {
        app.settings.language = if english { LanguagePref::En } else { LanguagePref::ZhCn };
        app.apply_active_language(if english { Lang::En } else { Lang::ZhCn }, window, cx);
        let t = if cloud { ThemeId::Cloud } else { ThemeId::Deepsea };
        app.settings.theme = t;
        app.settings.follow_system = false;
        apply_theme(t, cx);
        app.sidebar = true;
        window.refresh();
    })?;

    // 准备示例主机列表（全部用 example.com 假域名）。
    let (h1, h2) = app.update(cx, |app, _| {
        let g_prod = "生产环境";
        let g_test = "测试环境";
        let h1 = app.hosts.put(Host {
            id: 0,
            name: if english { "Prod Web-01".into() } else { "生产 Web-01".into() },
            group: g_prod.into(),
            ..host.clone()
        })?;
        let h2 = app.hosts.put(Host {
            id: 0,
            name: if english { "Prod Web-02".into() } else { "生产 Web-02".into() },
            group: g_prod.into(),
            ..host.clone()
        })?;
        let _ = app.hosts.put(Host {
            id: 0,
            name: if english { "Staging DB".into() } else { "测试数据库".into() },
            addr: "db.example.com".into(),
            group: g_test.into(),
            ..host.clone()
        })?;
        anyhow::Ok((h1, h2))
    })??;
    app.update(cx, |app, cx| app.fold("生产环境", cx))?;

    // 用 h1 建主会话。
    let p1 = connect(app, cx, &h1, password)?;
    connected(app, cx, p1).await?;
    let tab_id = app.update(cx, |app, _| app.tab_id_of_session(p1).unwrap())?;
    app.update_in(cx, |app, window, cx| {
        app.set_tab_color(tab_id, Some(TabColor::Red), cx);
        app.toggle_tab_lock(tab_id, window, cx);
        app.split_with_target(tab_id, p1, SplitAxis::Horizontal, Some(h2.clone()), window, cx);
    })?;
    let leaves2 = app.update(cx, |app, _| app.tab(tab_id).unwrap().tree.leaves())?;
    let p2 = leaves2[1];
    let p2_ask = wait(cx, "pose 窗格 2 密码框", 10, |cx| {
        app.update(cx, |app, _| match &app.dialog {
            Some(Dialog::Secret(ask)) => Some(ask.secret.clone()),
            _ => None,
        })
        .ok()?
    })
    .await?;
    set(cx, &p2_ask, password)?;
    app.update_in(cx, |app, window, cx| app.submit_secret(window, cx))?;
    wait_connected(app, p2, cx, "pose 窗格 2 就绪").await?;

    // 再开一个已连接标签展示顶栏颜色标记与多标签。
    let extra = app.update(cx, |app, _| {
        app.hosts.put(Host {
            id: 0,
            name: if english { "Staging GW".into() } else { "预发网关".into() },
            group: "测试环境".into(),
            ..host.clone()
        })
    })??;
    let extra_sid = connect(app, cx, &extra, password)?;
    connected(app, cx, extra_sid).await?;
    let extra_tab = app.update(cx, |app, _| app.tab_id_of_session(extra_sid).unwrap())?;
    app.update(cx, |app, cx| {
        app.set_tab_color(extra_tab, Some(TabColor::Amber), cx);
    })?;
    app.update_in(cx, |app, window, cx| {
        app.show(Some(p1), window, cx);
    })?;

    if !cloud {
        app.update_in(cx, |app, window, cx| {
            app.split_with_target(tab_id, p2, SplitAxis::Vertical, None, window, cx);
        })?;
        let leaves3 = app.update(cx, |app, _| app.tab(tab_id).unwrap().tree.leaves())?;
        let p3 = leaves3.iter().copied().find(|&id| id != p1 && id != p2).unwrap();
        wait_connected(app, p3, cx, "pose 本地窗格 3 就绪").await?;

        // 喂入干净逼真的示例输出。
        let local_cmd = if cfg!(windows) {
            "Write-Output 'deploy (main) # VioletTerm v1.5 split OK' 'nginx.conf   3.8K   upstream.conf   1.2K'"
        } else {
            "printf 'deploy (main) # VioletTerm v1.5 split OK\\nnginx.conf   3.8K   upstream.conf   1.2K\\n'"
        };
        for (sid, cmd) in [
            (p1, "printf '\\033[32m● nginx.service - active (running)\\033[0m\\nMain PID: 1142  Mem: 24.8M\\nHTTP/2 200  x-node: web1.example.com\\n'"),
            (p2, "printf '\\033[32m● nginx.service - active (running)\\033[0m\\nMain PID: 2048  Mem: 26.1M\\nHTTP/2 200  x-node: web2.example.com\\n'"),
            (p3, local_cmd),
        ] {
            let v = app.update(cx, |app, _| app.session(sid).unwrap().view.clone())?;
            let before_frames = v.read_with(cx, |v, _| v.frames);
            app.update_in(cx, |app, window, cx| {
                app.focus_pane(sid, window, cx);
                window.focus(&v.focus_handle(cx), cx);
                v.update(cx, |_, cx| cx.notify());
            })?;
            wait(cx, "分屏窗格绘制就绪", 5, |cx| {
                let frames = v.read_with(cx, |v, _| v.frames);
                let rows = v.read_with(cx, |v, _| v.size().rows);
                (frames > before_frames && rows >= 4).then_some(())
            })
            .await?;
            pause(cx, 60).await;
            type_line(cx, cmd)?;
            pause(cx, 120).await;
        }
        app.update_in(cx, |app, window, cx| {
            app.focus_pane(p1, window, cx);
            app.toggle_broadcast(window, cx);
            app.broadcast.targets.clear();
            app.broadcast.targets.insert(p1);
            app.broadcast.targets.insert(p2);
            app.broadcast.targets.insert(extra_sid);
            app.broadcast.input.as_ref().unwrap().update(cx, |st, cx| {
                st.set_value("nginx -t && systemctl reload nginx", window, cx);
            });
            cx.notify();
        })?;
    } else {
        for (sid, cmd) in [
            (p1, "printf '\\033[32m[OK] web1.example.com ready\\033[0m\\nuptime: 18d 06:12\\n'"),
            (p2, "printf '\\033[32m[OK] web2.example.com ready\\033[0m\\nuptime: 18d 06:12\\n'"),
        ] {
            let v = app.update(cx, |app, _| app.session(sid).unwrap().view.clone())?;
            let before_frames = v.read_with(cx, |v, _| v.frames);
            app.update_in(cx, |app, window, cx| {
                app.focus_pane(sid, window, cx);
                window.focus(&v.focus_handle(cx), cx);
                v.update(cx, |_, cx| cx.notify());
            })?;
            wait(cx, "分屏窗格绘制就绪", 5, |cx| {
                let frames = v.read_with(cx, |v, _| v.frames);
                let rows = v.read_with(cx, |v, _| v.size().rows);
                (frames > before_frames && rows >= 4).then_some(())
            })
            .await?;
            pause(cx, 60).await;
            type_line(cx, cmd)?;
            pause(cx, 120).await;
        }
        app.update_in(cx, |app, window, cx| {
            app.focus_pane(p1, window, cx);
            app.toggle_broadcast(window, cx);
            app.broadcast.targets.clear();
            app.broadcast.targets.insert(p1);
            app.broadcast.targets.insert(p2);
            app.set_broadcast_sync_keys(true, window, cx);
            app.open_menu(
                Owner::Tab(tab_id),
                At::Pointer(point(px(330.), px(52.))),
                window,
                cx,
            );
        })?;
    }
    pause(cx, 250).await;
    Ok(())
}
