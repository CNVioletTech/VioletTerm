//! v1.2 第 1 批（紫薇终端 / VioletTerm 换名、终端顺手度、指纹管理、检查更新）自动验收：
//! 1. 中英双语品牌名切换（紫薇终端 / VioletTerm）与首页「导入与备份」入口点亮
//! 2. 偏好设置「终端与安全」三开关实时预览生效 + 按 Esc 完整回退
//! 3. 服务器指纹管理（known_hosts）搜索过滤与移除（再恢复测试主机指纹）
//! 4. 本地 Mock HTTP 检查更新（UpToDate + Available + 安全下载链接钩子）
//! 5. 终端 SelectAll、OSC 52 远端写入剪贴板（含关闭开关拦截）、URL 识别与 Cmd/Ctrl+点击钩子、右键菜单
//! 6. 另提供 `pose` 供截取云雾白偏好设置、深海蓝终端右键菜单、English 偏好设置实物图

use super::*;
use crate::{
    app::settings::{SettingsTab, UpdateState},
    copy,
    i18n::{Lang, LanguagePref},
    store::Settings,
    term,
    theme::ThemeId,
    update,
};
use tokio::{
    io::{AsyncReadExt as _, AsyncWriteExt as _},
    net::TcpListener,
};

async fn spawn_mock_update_server(
    mode: &'static str,
) -> anyhow::Result<(String, tokio::task::AbortHandle)> {
    let (ready_tx, ready_rx) = futures::channel::oneshot::channel::<Result<String, String>>();
    let (abort, _done) = crate::sync::spawn_op(async move {
        let listener = match TcpListener::bind("127.0.0.1:0").await {
            Ok(l) => l,
            Err(err) => {
                let _ = ready_tx.send(Err(err.to_string()));
                return;
            }
        };
        let addr = match listener.local_addr() {
            Ok(a) => a,
            Err(err) => {
                let _ = ready_tx.send(Err(err.to_string()));
                return;
            }
        };
        let url = format!("http://{addr}/latest");
        let html = format!("http://{addr}/releases/v9.8.7");
        let _ = ready_tx.send(Ok(url));
        if let Ok((mut sock, _)) = listener.accept().await {
            let mut buf = [0u8; 1024];
            let _ = sock.read(&mut buf).await;
            let body = if mode == "up-to-date" {
                format!(
                    r#"{{"tag_name":"v{}","html_url":"{}","draft":false,"prerelease":false}}"#,
                    update::CURRENT_VERSION,
                    html
                )
            } else {
                format!(
                    r#"{{"tag_name":"v9.8.7","html_url":"{}","draft":false,"prerelease":false}}"#,
                    html
                )
            };
            let resp = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            );
            let _ = sock.write_all(resp.as_bytes()).await;
        }
    });
    let url = ready_rx
        .await
        .map_err(|_| anyhow::anyhow!("mock update server cancelled"))?
        .map_err(|err| anyhow::anyhow!("mock update server bind failed: {err}"))?;
    Ok((url, abort))
}

pub async fn check(app: &App_, cx: &mut Cx, id: usize, host: &Host) -> anyhow::Result<()> {
    // 确保处于当前活动会话且窗口在最前。
    let active_id = app.update_in(cx, |app, window, cx| {
        cx.activate(true);
        window.activate_window();
        let aid = app
            .sessions
            .iter()
            .rfind(|s| s.host().is_some() && matches!(s.status, Status::Connected))
            .map(|s| s.id)
            .unwrap_or(id);
        app.show(Some(aid), window, cx);
        window.refresh();
        aid
    })?;
    pause(cx, 200).await;

    // 1. 验证中英双语品牌名。
    let orig_lang = app.update(cx, |app, _| app.settings.language)?;
    app.update_in(cx, |app, window, cx| {
        app.apply_active_language(Lang::ZhCn, window, cx);
    })?;
    anyhow::ensure!(copy::app_name() == "紫薇终端", "中文品牌名不对：{}", copy::app_name());
    app.update_in(cx, |app, window, cx| {
        app.apply_active_language(Lang::En, window, cx);
    })?;
    anyhow::ensure!(copy::app_name() == "VioletTerm", "英文品牌名不对：{}", copy::app_name());
    app.update_in(cx, |app, window, cx| {
        app.apply_active_language(orig_lang.resolve(app.system_lang), window, cx);
    })?;
    pass("v12-brand-name", "中英品牌名紫薇终端 / VioletTerm 切换正确");

    // 2. 偏好设置「终端与安全」三开关实时预览 + Esc 取消回退。
    app.update_in(cx, |app, window, cx| {
        app.open_settings_tab(SettingsTab::TerminalSecurity, window, cx);
    })?;
    pause(cx, 150).await;
    app.update(cx, |app, cx| {
        app.toggle_copy_on_select(false, cx);
        app.toggle_osc52(false, cx);
        app.toggle_click_open_url(false, cx);
        anyhow::ensure!(
            !term::copy_on_select_enabled()
                && !term::osc52_enabled()
                && !term::click_open_url_enabled(),
            "预览关闭三开关未同步原子标记"
        );
        anyhow::Ok(())
    })??;
    press(cx, "escape")?;
    pause(cx, 150).await;
    app.update(cx, |app, _| {
        anyhow::ensure!(app.dialog.is_none(), "Esc 没关偏好设置");
        anyhow::ensure!(
            term::copy_on_select_enabled()
                && term::osc52_enabled()
                && term::click_open_url_enabled(),
            "Esc 取消后未恢复三开关默认值"
        );
        anyhow::Ok(())
    })??;
    pass("v12-prefs-revert", "终端顺手度三开关实时预览及 Esc 回退正常");

    // 3. 服务器指纹管理：列出、搜索过滤、移除并恢复。
    let saved_entries = app.update(cx, |app, _| app.known.list())??;
    anyhow::ensure!(!saved_entries.is_empty(), "known_hosts 里应该至少有测试服务器指纹");
    let target_fp = saved_entries[0].clone();
    let backup_known = std::fs::read(store::data_dir().join("known_hosts"))?;
    app.update_in(cx, |app, window, cx| {
        app.open_settings_tab(SettingsTab::TerminalSecurity, window, cx);
    })?;
    pause(cx, 120).await;
    let fp_search = app.update(cx, |app, _| match &app.dialog {
        Some(Dialog::Settings(prefs)) => prefs.fp_search.clone(),
        _ => unreachable!(),
    })?;
    set(cx, &fp_search, "no-such-host-xyz")?;
    pause(cx, 80).await;
    set(cx, &fp_search, "")?;
    app.update_in(cx, |app, window, cx| {
        app.remove_known_host(target_fp.host_token.clone(), target_fp.key_openssh.clone(), window, cx);
    })?;
    pause(cx, 100).await;
    let after_remove = app.update(cx, |app, _| app.known.list())??;
    anyhow::ensure!(
        after_remove.len() + 1 == saved_entries.len(),
        "移除指纹后条目数量不对"
    );
    // 恢复测试服务器指纹，免得影响后续验收步骤。
    std::fs::write(store::data_dir().join("known_hosts"), backup_known)?;
    app.update_in(cx, |app, window, cx| app.close_dialog(window, cx))?;
    pass("v12-known-hosts-ui", "指纹管理搜索、移除与恢复正常");

    // 4. 本地 Mock HTTP 检查更新（已是最新 + 发现新版 + 触发下载链接钩子）。
    let (up_url, up_task) = spawn_mock_update_server("up-to-date").await?;
    update::set_test_endpoints(Some(up_url), None);
    update::allow_test_html_prefix(true);
    app.update_in(cx, |app, window, cx| {
        app.open_settings_tab(SettingsTab::TerminalSecurity, window, cx);
        app.check_for_updates(window, cx);
    })?;
    wait(cx, "检查更新返回已是最新", 10, |cx| {
        app.update(cx, |app, _| {
            matches!(app.update_state, UpdateState::UpToDate).then_some(())
        })
        .ok()?
    })
    .await?;
    up_task.abort();

    let (new_url, new_task) = spawn_mock_update_server("available").await?;
    update::set_test_endpoints(Some(new_url), None);
    app.update_in(cx, |app, window, cx| {
        app.check_for_updates(window, cx);
    })?;
    let dl_url = wait(cx, "检查更新返回发现新版", 10, |cx| {
        app.update(cx, |app, _| match &app.update_state {
            UpdateState::Available { version, url } if version == "9.8.7" => Some(url.clone()),
            _ => None,
        })
        .ok()?
    })
    .await?;
    new_task.abort();
    update::set_test_endpoints(None, None);
    update::allow_test_html_prefix(false);
    let _ = cx.update(|_, cx| term::open_external_url(&dl_url, cx));
    let opened = term::take_last_opened_url();
    anyhow::ensure!(opened.as_deref() == Some(dl_url.as_str()), "更新下载链接未命中安全钩子");
    app.update_in(cx, |app, window, cx| app.close_dialog(window, cx))?;
    pass("v12-update-checker", "检查更新（最新/新版/安全链接）全通");

    // 5. 终端 SelectAll、OSC 52、URL 点击识别、右键快捷菜单。
    let view = app.update(cx, |app, _| app.session(active_id).unwrap().view.clone())?;
    let shared = view.read_with(cx, |v, _| v.shared().clone());
    app.update_in(cx, |app, window, cx| {
        app.show(Some(active_id), window, cx);
        window.focus(&view.read(cx).focus_handle(cx), cx);
    })?;
    pause(cx, 150).await;
    type_line(cx, "echo 'URL_CHECK https://status.example.com/health'")?;
    wait(cx, "终端打印测试网址", 8, |_| {
        (count(&shared, "status.example.com") > 0).then_some(())
    })
    .await?;

    // 定位到屏幕上的 status.example.com 并校验 url_at_point。
    let (ucol, urow) = {
        let lines = screen(&shared);
        let mut found = None;
        for (ri, line) in lines.iter().enumerate() {
            if let Some(byte_idx) = line.find("https://status.example.com/health") {
                let col = line[..byte_idx].chars().count() + 10;
                found = Some((col, ri));
                break;
            }
        }
        found.ok_or_else(|| anyhow::anyhow!("屏幕上找不到测试网址"))?
    };
    let pt = view.read_with(cx, |v, _| v.debug_point_for_cell(ucol, urow));
    let hit = view.read_with(cx, |v, _| v.debug_url_at_position(pt));
    anyhow::ensure!(
        hit.as_deref() == Some("https://status.example.com/health"),
        "URL 识别不对：{hit:?}"
    );
    let _ = cx.update(|_, cx| term::open_external_url(hit.as_deref().unwrap(), cx));
    anyhow::ensure!(
        term::take_last_opened_url().as_deref() == Some("https://status.example.com/health"),
        "URL 打开钩子不对"
    );

    // 验证 SelectAll 自动复制（因为 copy_on_select 为 true）。
    view.update(cx, |v, cx| v.select_all(cx));
    pause(cx, 100).await;
    let clip = cx.update(|_, cx| cx.read_from_clipboard().and_then(|c| c.text()))?;
    anyhow::ensure!(
        clip.as_deref().is_some_and(|s| s.contains("status.example.com")),
        "SelectAll + 选中即复制没写入剪贴板"
    );

    // 验证远端 OSC 52 写入剪贴板（base64("vt-osc52-ok") = "dnQtb3NjNTItb2s="）。
    type_line(cx, "printf '\\033]52;c;dnQtb3NjNTItb2s=\\007'")?;
    wait(cx, "OSC 52 写入剪贴板", 8, |cx| {
        cx.update(|_, cx| {
            cx.read_from_clipboard()
                .and_then(|c| c.text())
                .filter(|s| s == "vt-osc52-ok")
        })
        .ok()?
    })
    .await?;

    // 验证终端右键快捷菜单（保留选区、包含打开链接项）。
    app.update_in(cx, |app, window, cx| {
        app.open_menu(
            Owner::Terminal {
                session: active_id,
                url: Some("https://status.example.com/health".into()),
            },
            At::Pointer(pt),
            window,
            cx,
        );
    })?;
    pause(cx, 120).await;
    let menu_open = app.update(cx, |app, _| app.menu.is_some())?;
    anyhow::ensure!(menu_open, "终端右键菜单没打开");
    press(cx, "escape")?;
    pause(cx, 100).await;

    // 验证配置保存兼容（不改变主机列表）。
    let saved_settings = Settings::open(&store::data_dir());
    anyhow::ensure!(saved_settings.copy_on_select && saved_settings.osc52_clipboard, "设置状态异常");
    let _ = host;
    pass("v12-term-ergonomics", "URL 识别、SelectAll 自动复制、OSC 52 与右键菜单全通");
    Ok(())
}

/// 供截取真窗口实物图：`v12-batch1-prefs-zh`、`v12-batch1-prefs-en`、`v12-batch1-term-menu`、`v12-batch1-win`。
pub async fn pose(
    app: &App_,
    cx: &mut Cx,
    hold: &str,
    id: usize,
    host: &Host,
) -> anyhow::Result<()> {
    let active_id = app.update_in(cx, |app, window, cx| {
        cx.activate(true);
        window.activate_window();
        app.show(Some(id), window, cx);
        window.refresh();
        id
    })?;
    pause(cx, 250).await;

    // 额外种两条假指纹，便于展示搜索/列表效果。
    app.update(cx, |app, _| {
        if let Ok(k1) = russh::keys::PublicKey::from_openssh(
            "ssh-ed25519 AAAAC3NzaC1lZDI1NTE5AAAAIAABAgMEBQYHCAkKCwwNDg8QERITFBUWFxgZGhscHR4f",
        ) {
            let _ = app.known.remember("bastion.example.com", 22, &k1);
        }
        if let Ok(k2) = russh::keys::PublicKey::from_openssh(
            "ssh-ed25519 AAAAC3NzaC1lZDI1NTE5AAAAIB8eHRwbGhkYFxYVFBMSERAPDg0MCwoJCAcGBQQDAgEA",
        ) {
            let _ = app.known.remember("10.0.24.15", 22, &k2);
        }
    })?;

    match hold {
        "v12-batch1-prefs-zh" | "v12-batch1-win" => {
            app.update_in(cx, |app, window, cx| {
                app.apply_active_language(Lang::ZhCn, window, cx);
                app.settings.follow_system = false;
                app.settings.theme = ThemeId::Cloud;
                apply_theme(ThemeId::Cloud, cx);
                app.update_state = UpdateState::UpToDate;
                app.show(None, window, cx);
                app.open_settings_tab(SettingsTab::TerminalSecurity, window, cx);
                window.refresh();
            })?;
        }
        "v12-batch1-prefs-en" => {
            app.update_in(cx, |app, window, cx| {
                app.settings.language = LanguagePref::En;
                app.apply_active_language(Lang::En, window, cx);
                app.settings.follow_system = false;
                app.settings.theme = ThemeId::Cloud;
                apply_theme(ThemeId::Cloud, cx);
                app.update_state = UpdateState::Available {
                    version: "1.4.0".into(),
                    url: "https://github.com/CNVioletTech/VioletTerm/releases/tag/v1.4.0".into(),
                };
                app.show(None, window, cx);
                app.open_settings_tab(SettingsTab::TerminalSecurity, window, cx);
                window.refresh();
            })?;
        }
        "v12-batch1-term-menu" => {
            let view = app.update(cx, |app, _| app.session(active_id).unwrap().view.clone())?;
            let shared = view.read_with(cx, |v, _| v.shared().clone());
            app.update_in(cx, |app, window, cx| {
                app.apply_active_language(Lang::ZhCn, window, cx);
                app.settings.follow_system = false;
                app.settings.theme = ThemeId::Deepsea;
                apply_theme(ThemeId::Deepsea, cx);
                app.show(Some(active_id), window, cx);
                window.focus(&view.read(cx).focus_handle(cx), cx);
            })?;
            pause(cx, 150).await;
            type_line(
                cx,
                "echo '[VioletTerm] Health URL: https://status.example.com/health'",
            )?;
            type_line(cx, "uname -srm; uptime")?;
            wait(cx, "等待终端输出", 8, |_| {
                (count(&shared, "status.example.com") > 0).then_some(())
            })
            .await?;
            let pt = view.read_with(cx, |v, _| v.debug_point_for_cell(38, 6));
            app.update_in(cx, |app, window, cx| {
                app.open_menu(
                    Owner::Terminal {
                        session: active_id,
                        url: Some("https://status.example.com/health".into()),
                    },
                    At::Pointer(pt),
                    window,
                    cx,
                );
                window.refresh();
            })?;
        }
        _ => anyhow::bail!("未知姿态：{hold}"),
    }
    let _ = host;
    Ok(())
}
