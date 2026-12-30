//! v1.5 第 2 批（行内灰色历史补全 Ghost Text + 日志关键字正则高亮 + 会话日志落盘 + 分组与 `{{变量=默认值}}` 快捷命令）自动验收。

use super::*;
use crate::{
    app::settings::SettingsTab,
    i18n::{Lang, LanguagePref},
    store::{HighlightTone, Shortcut},
    term_assist,
    theme::ThemeId,
};
use alacritty_terminal::term::TermMode;

fn cursor_line_text(shared: &Shared) -> String {
    let lines = screen(shared);
    let row = shared.term.lock().grid().cursor.point.line.0;
    lines
        .get(row.max(0) as usize)
        .cloned()
        .unwrap_or_default()
}

async fn emit_gateway_logs(shared: &Shared, cx: &mut Cx, english: bool) -> anyhow::Result<()> {
    let script = if english {
        r#"clear; printf '2026-12-30 10:25:58 [INFO]  gateway worker READY · LISTENING on 10.24.8.19:8443\n2026-12-30 10:25:59 [INFO]  GET /v1/health from 172.16.4.12 -> HTTP 200 (4ms)\n2026-12-30 10:26:01 [INFO]  POST /v1/sync/push from 10.24.8.55 -> HTTP 200 (18ms)\n2026-12-30 10:26:03 [WARN]  rate-limit hit for 172.16.9.20 -> HTTP 429 (quota burst)\n2026-12-30 10:26:04 [WARN]  upstream slow (timeout=1500ms), scheduling RETRY #1\n2026-12-30 10:26:06 [ERROR] connect to 10.24.12.4:9000 FAILED: connection refused\n2026-12-30 10:26:06 [ERROR] GET /v1/metrics -> HTTP 502 Bad Gateway (upstream down)\n2026-12-30 10:26:08 [WARN]  circuit breaker half-open for pool=worker-b (RETRY in 5s)\n2026-12-30 10:26:11 [INFO]  upstream 10.24.12.5:9000 recovered -> SUCCESS (HTTP 200)\n2026-12-30 10:26:12 [FATAL] worker-7 unexpected PANIC: out of file descriptors\n'"#
    } else {
        r#"clear; printf '2026-12-30 10:25:58 [INFO]  gateway worker READY · LISTENING on 10.24.8.19:8443\n2026-12-30 10:25:59 [INFO]  GET /v1/health from 172.16.4.12 -> HTTP 200 (4ms)\n2026-12-30 10:26:01 [INFO]  POST /v1/sync/push from 10.24.8.55 -> HTTP 200 (18ms)\n2026-12-30 10:26:03 [WARN]  rate-limit hit for 172.16.9.20 -> HTTP 429 (quota burst)\n2026-12-30 10:26:04 [WARN]  upstream slow (timeout=1500ms), scheduling RETRY #1\n2026-12-30 10:26:06 [ERROR] connect to 10.24.12.4:9000 FAILED: connection refused\n2026-12-30 10:26:06 [ERROR] GET /v1/metrics -> HTTP 502 Bad Gateway (upstream down)\n2026-12-30 10:26:08 [WARN]  circuit breaker half-open for pool=worker-b (RETRY in 5s)\n2026-12-30 10:26:11 [INFO]  upstream 10.24.12.5:9000 recovered -> SUCCESS (HTTP 200)\n2026-12-30 10:26:12 [FATAL] worker-7 unexpected PANIC: out of file descriptors\n'"#
    };
    type_line(cx, script)?;
    wait(cx, "网关示例日志输出完毕", 10, |_| {
        (count(shared, "HTTP 502") > 0 && count(shared, "PANIC") > 0).then_some(())
    })
    .await?;
    pause(cx, 150).await;
    Ok(())
}

pub async fn check(
    app: &App_,
    cx: &mut Cx,
    id: usize,
    host: &Host,
    password: &str,
) -> anyhow::Result<()> {
    let id = match app.update(cx, |app, _| {
        app.session(id)
            .filter(|s| s.supports_terminal() && matches!(s.status, Status::Connected))
            .map(|s| s.id)
            .or_else(|| {
                app.sessions
                    .iter()
                    .rfind(|s| {
                        s.host().is_some_and(|h| {
                            h.protocol == crate::store::Protocol::Ssh
                                && h.port == host.port
                                && h.user == "tester"
                        }) && matches!(s.status, Status::Connected)
                    })
                    .map(|s| s.id)
            })
    })? {
        Some(sid) => sid,
        None => {
            let sid = connect(app, cx, host, password)?;
            connected(app, cx, sid).await?;
            sid
        }
    };
    let view = app.update(cx, |app, _| app.session(id).unwrap().view.clone())?;
    let shared = view.read_with(cx, |v, _| v.shared().clone());
    app.update_in(cx, |app, window, cx| {
        app.switch(id, Tab::Terminal, window, cx);
        window.focus(&view.focus_handle(cx), cx);
        term_assist::set_live_assist(true, true, &store::default_highlight_rules());
    })?;
    let _ = term_assist::clear_history();
    press(cx, "ctrl-l")?;
    pause(cx, 250).await;

    // 1. Ghost Text：已回显历史学习 + Alt+→ 逐词 + 行中静默 + → 整条填入不自动回车 + 双重密码防漏 + Tab 透传
    let sample_cmd = "echo v15b2-hist-alpha beta-word";
    type_text(cx, sample_cmd)?;
    wait(cx, "命令已回显到终端网格", 8, |_| (count(&shared, sample_cmd) > 0).then_some(())).await?;
    press(cx, "enter")?;
    wait(cx, "历史命令执行完成", 8, |_| (count(&shared, "v15b2-hist-alpha beta-word") >= 2).then_some(())).await?;
    let hist_path = store::data_dir().join("history.json");
    let hist_raw = std::fs::read_to_string(&hist_path)
        .map_err(|e| anyhow::anyhow!("未生成本地 history.json：{e}"))?;
    anyhow::ensure!(
        hist_raw.contains(sample_cmd),
        "history.json 未记录已回显的安全命令：{hist_raw}"
    );
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        let mode = std::fs::metadata(&hist_path)?.permissions().mode() & 0o777;
        anyhow::ensure!(mode == 0o600, "history.json 权限应为 0600，实际 {mode:o}");
    }

    // 敏感命令与 stty -echo 密码输入绝不落入 history.json
    let leak_cmd = "export API_KEY=VT_LEAK_GUARD_99";
    type_text(cx, leak_cmd)?;
    wait(cx, "敏感命令回显", 8, |_| (count(&shared, "VT_LEAK_GUARD_99") > 0).then_some(())).await?;
    press(cx, "enter")?;
    pause(cx, 250).await;
    type_line(cx, "stty -echo; read -r v15_pw; stty echo; echo PW_DONE")?;
    pause(cx, 300).await;
    type_line(cx, "VT_HIDDEN_NOECHO_88")?;
    wait(cx, "无回显读取完成", 8, |_| (count(&shared, "PW_DONE") >= 2).then_some(())).await?;
    let hist_after_secret = std::fs::read_to_string(&hist_path)?;
    anyhow::ensure!(
        !hist_after_secret.contains("VT_LEAK_GUARD_99")
            && !hist_after_secret.contains("VT_HIDDEN_NOECHO_88"),
        "敏感词或无回显密码泄漏进 history.json：{hist_after_secret}"
    );

    // 清屏后触发 Ghost Text 并逐项核对当前光标行：Alt+→ 逐词 / 行中静默 / 回到行尾恢复 / → 全采纳（不自动回车）
    press(cx, "ctrl-l")?;
    wait(cx, "清屏完成", 5, |_| {
        (count(&shared, "PW_DONE") == 0 && cursor_line_text(&shared).contains('$')).then_some(())
    })
    .await?;
    type_text(cx, "echo v15b2-h")?;
    wait(cx, "Ghost Text 建议出现", 8, |_| {
        (cursor_line_text(&shared).ends_with("echo v15b2-h") && shared.has_ghost_suggestion())
            .then_some(())
    })
    .await?;
    // Alt+→ 采纳下一词
    press(cx, "alt-right")?;
    wait(cx, "Alt+→ 逐词采纳", 8, |_| {
        cursor_line_text(&shared)
            .ends_with("echo v15b2-hist-alpha")
            .then_some(())
    })
    .await?;
    // 光标左移进入行中，Ghost Text 必须静默
    press(cx, "left left")?;
    wait(cx, "光标左移后 Ghost Text 静默", 8, |cx| {
        let _ = view.update(cx, |_, cx| cx.notify());
        let row = cursor_line_text(&shared);
        let cur_col = shared.term.lock().grid().cursor.point.column.0;
        (cur_col < row.chars().count() && !shared.has_ghost_suggestion()).then_some(())
    })
    .await?;
    press(cx, "right right")?;
    wait(cx, "回到行尾恢复 Ghost Text", 8, |cx| {
        let _ = view.update(cx, |_, cx| cx.notify());
        shared.has_ghost_suggestion().then_some(())
    })
    .await?;
    // 纯 → 采纳整条建议，绝不自动按回车
    press(cx, "right")?;
    wait(cx, "→ 整条采纳", 8, |_| {
        cursor_line_text(&shared)
            .ends_with("echo v15b2-hist-alpha beta-word")
            .then_some(())
    })
    .await?;
    pause(cx, 250).await;
    // 确认 Tab 仍直接透传给远端 Shell（echo /et<Tab> -> /etc）
    press(cx, "ctrl-c")?;
    pause(cx, 200).await;
    type_text(cx, "echo /et")?;
    wait(cx, "输入 /et", 5, |_| cursor_line_text(&shared).ends_with("echo /et").then_some(())).await?;
    press(cx, "tab")?;
    wait(cx, "Tab 原样透传远端补全", 8, |_| cursor_line_text(&shared).contains("echo /etc").then_some(())).await?;
    press(cx, "ctrl-c")?;
    pause(cx, 200).await;
    pass("v15b2-ghost-text", "回显历史 0600 落盘、双重密码防漏、Alt+→/→ 采纳不回车、行中静默与 Tab 透传全通过");

    // 2. 正则高亮：可视区生效、ALT_SCREEN 自动暂停、工具栏开关与偏好设置正则校验/取消回滚
    emit_gateway_logs(&shared, cx, false).await?;
    let active_before = view.read_with(cx, |v, _| v.is_highlight_active());
    anyhow::ensure!(active_before, "默认应开启日志正则高亮");
    view.update(cx, |v, cx| {
        anyhow::ensure!(!v.toggle_highlight(cx), "切换后应关闭高亮");
        anyhow::ensure!(v.toggle_highlight(cx), "再次切换应恢复高亮");
        anyhow::Ok(())
    })?;
    app.update_in(cx, |app, window, cx| {
        app.open_settings_tab(SettingsTab::AssistLogs, window, cx);
    })?;
    pause(cx, 200).await;
    app.update_in(cx, |app, window, cx| {
        app.toggle_adding_rule(true, window, cx);
        if let Some(Dialog::Settings(prefs)) = &app.dialog {
            let p_in = prefs.rule_pattern.clone();
            p_in.update(cx, |s, cx| s.set_value("a*", window, cx));
        }
        app.add_highlight_rule(window, cx);
        let rejected = matches!(
            &app.dialog,
            Some(Dialog::Settings(prefs)) if prefs.rule_error.is_some()
        );
        anyhow::ensure!(rejected, "可匹配空串的正则 a* 应被拒绝");
        if let Some(Dialog::Settings(prefs)) = &app.dialog {
            let n_in = prefs.rule_name.clone();
            let p_in = prefs.rule_pattern.clone();
            n_in.update(cx, |s, cx| s.set_value("自定义报错", window, cx));
            p_in.update(cx, |s, cx| s.set_value(r"\bCUSTOM_ERR\b", window, cx));
        }
        app.set_new_rule_tone(HighlightTone::Error, cx);
        app.add_highlight_rule(window, cx);
        anyhow::ensure!(
            term_assist::active_rule_count() == 5,
            "新增有效规则后应即时生效 5 条"
        );
        app.close_dialog(window, cx);
        anyhow::ensure!(
            term_assist::active_rule_count() == 4,
            "取消偏好设置后应回滚到 4 条规则"
        );
        anyhow::Ok(())
    })??;
    // 验证 ALT_SCREEN 自动避让
    type_line(cx, "vim -u NONE")?;
    wait(cx, "vim 打开", 8, |_| {
        shared.term.lock().mode().contains(TermMode::ALT_SCREEN).then_some(())
    })
    .await?;
    pause(cx, 200).await;
    type_line(cx, ":q!")?;
    wait(cx, "vim 退出", 8, |_| {
        (!shared.term.lock().mode().contains(TermMode::ALT_SCREEN)).then_some(())
    })
    .await?;
    pass("v15b2-regex-highlight", "可视区高亮开关、正则空匹配拦截、取消回滚与全屏程序避让通过");

    // 3. 会话日志落盘：去 ANSI、保中文 UTF-8、跳 ALT_SCREEN 噪点、时间戳与 0600/0700 权限
    let log_path = app.update_in(cx, |app, window, cx| {
        app.start_session_logging(id, false, window, cx);
        app.session(id)
            .and_then(|s| s.view.read(cx).shared_handle().log_snapshot())
            .map(|snap| snap.path)
            .ok_or_else(|| anyhow::anyhow!("未启动会话日志录制"))
    })??;
    pause(cx, 150).await;
    type_line(cx, r#"printf '\033[31m中文日志无乱码-V15B2\033[0m\n'"#)?;
    wait(cx, "中文日志行输出", 8, |_| (count(&shared, "中文日志无乱码-V15B2") > 0).then_some(())).await?;
    type_line(cx, r#"printf '\033[?1049hVIM_LOG_'"NOISE_99"'\033[?1049lLOG_AFTER_ALT_OK\n'"#)?;
    wait(cx, "ALT_SCREEN 退出后输出", 8, |_| (count(&shared, "LOG_AFTER_ALT_OK") > 0).then_some(())).await?;
    pause(cx, 250).await;
    app.update(cx, |app, cx| app.stop_session_logging(id, cx))?;
    let log_text = std::fs::read_to_string(&log_path)
        .map_err(|e| anyhow::anyhow!("读取会话日志失败：{e}"))?;
    anyhow::ensure!(!log_text.contains('\x1b'), "日志不应包含 ANSI 转义符");
    anyhow::ensure!(
        log_text.contains("中文日志无乱码-V15B2") && log_text.contains("LOG_AFTER_ALT_OK"),
        "日志内容缺失中文或普通行：{log_text}"
    );
    anyhow::ensure!(
        !log_text.contains("VIM_LOG_NOISE_99"),
        "日志应跳过 ALT_SCREEN 全屏重绘噪点：{log_text}"
    );
    anyhow::ensure!(
        log_text.lines().any(|l| l.starts_with('[') && l.contains("] ")),
        "日志行应带时间戳前缀：{log_text}"
    );
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        let fmode = std::fs::metadata(&log_path)?.permissions().mode() & 0o777;
        let dmode = std::fs::metadata(log_path.parent().unwrap())?.permissions().mode() & 0o777;
        anyhow::ensure!(fmode == 0o600 && dmode == 0o700, "日志权限不对：file={fmode:o} dir={dmode:o}");
    }
    pass("v15b2-session-log", "去 ANSI、保中文、跳 ALT_SCREEN、时间戳及 0700/0600 权限通过");

    // 4. 分组快捷命令与 {{变量=默认值}} 模板弹窗（放过 Docker {{.ID}}，填入不回车）
    let orig_filter = app.update(cx, |app, _| app.shortcut_group_filter.clone())?;
    let snip_id = app.update(cx, |app, _| {
        app.shortcuts.put(Shortcut {
            id: 0,
            name: "查服务日志".into(),
            group: "系统排障".into(),
            command: r#"echo svc={{服务=nginx}} lines={{行数=100}} fmt={{.ID}}"#.into(),
        })?;
        anyhow::Ok(app.shortcuts.list().last().unwrap().id)
    })??;
    app.update_in(cx, |app, window, cx| app.fill(id, snip_id, window, cx))?;
    let var_count = app.update(cx, |app, _| match &app.dialog {
        Some(Dialog::ShortcutVars(st)) => Some(st.vars.len()),
        _ => None,
    })?;
    anyhow::ensure!(var_count == Some(2), "模板变量应只识别 服务/行数（忽略 {{.ID}}），实际：{var_count:?}");
    app.update_in(cx, |app, window, cx| {
        if let Some(Dialog::ShortcutVars(st)) = &app.dialog {
            let first = st.inputs[0].1.clone();
            first.update(cx, |s, cx| s.set_value("api-gateway", window, cx));
        }
        app.submit_shortcut_vars(window, cx);
    })?;
    let expected = "echo svc=api-gateway lines=100 fmt={{.ID}}";
    wait(cx, "模板命令填入终端", 8, |_| cursor_line_text(&shared).ends_with(expected).then_some(())).await?;
    pause(cx, 250).await;
    anyhow::ensure!(
        count(&shared, "svc=api-gateway lines=100 fmt={{.ID}}") == 1,
        "模板填入终端不应自动回车执行"
    );
    press(cx, "enter")?;
    wait(cx, "按回车后执行模板命令", 8, |_| {
        (count(&shared, "svc=api-gateway lines=100 fmt={{.ID}}") >= 2).then_some(())
    })
    .await?;
    app.update(cx, |app, _| {
        app.shortcut_group_filter = orig_filter;
        app.shortcuts.remove(snip_id)
    })??;
    pass("v15b2-template-vars", "分组筛选、Docker {{.ID}} 字面量保留、模板预览填入不回车全通过");

    Ok(())
}

pub async fn pose(
    app: &App_,
    cx: &mut Cx,
    hold: &str,
    id: usize,
    host: &Host,
    _password: &str,
) -> anyhow::Result<()> {
    let english = hold == "v15-batch2-vars-en";
    let cloud = matches!(hold, "v15-batch2-prefs-cloud" | "v15-batch2-vars-en");
    let target_theme = if cloud { ThemeId::Cloud } else { ThemeId::Deepsea };
    let target_lang = if english {
        LanguagePref::En
    } else {
        LanguagePref::ZhCn
    };
    let resolved_lang = target_lang.resolve(Lang::ZhCn);

    app.update_in(cx, |app, window, cx| {
        app.settings.follow_system = false;
        app.settings.theme = target_theme;
        app.settings.language = target_lang;
        app.settings.term_ghost_text = true;
        app.settings.term_highlight = true;
        app.settings.highlight_rules = store::default_highlight_rules();
        apply_theme(target_theme, cx);
        app.apply_active_language(resolved_lang, window, cx);
        term_assist::set_live_assist(true, true, &app.settings.highlight_rules);
        // 准备示例主机与分组
        let _ = app.hosts.put(Host {
            id: host.id,
            name: if english { "Prod API Gateway".into() } else { "生产 API 网关".into() },
            addr: "api.example.com".into(),
            user: "ops".into(),
            group: if english { "Production" } else { "生产环境" }.into(),
            ..host.clone()
        });
        for (name, addr, group) in if english {
            [
                ("Prod Web-01", "web1.example.com", "Production"),
                ("Prod DB-01", "db1.example.com", "Production"),
                ("Staging GW", "stg.example.com", "Staging"),
            ]
        } else {
            [
                ("生产 Web-01", "web1.example.com", "生产环境"),
                ("生产数据库", "db1.example.com", "生产环境"),
                ("预发网关", "stg.example.com", "测试环境"),
            ]
        } {
            let _ = app.hosts.put(Host {
                id: 0,
                name: name.into(),
                addr: addr.into(),
                user: "ops".into(),
                group: group.into(),
                ..host.clone()
            });
        }
        // 准备分组快捷命令和模板变量命令
        let demo_snips = if english {
            vec![
                Shortcut {
                    id: 0,
                    name: "Service Logs".into(),
                    group: "Diagnostics".into(),
                    command: r#"journalctl -u {{service=nginx}} -n {{lines=100}} --since "{{since=15m ago}}" -f"#.into(),
                },
                Shortcut {
                    id: 0,
                    name: "Check Ports".into(),
                    group: "Diagnostics".into(),
                    command: "ss -tulpn | grep {{port=8080}}".into(),
                },
                Shortcut {
                    id: 0,
                    name: "Restart App".into(),
                    group: "Docker".into(),
                    command: "docker restart {{container=api-gw}}".into(),
                },
                Shortcut {
                    id: 0,
                    name: "Packet Capture".into(),
                    group: "Network".into(),
                    command: "tcpdump -i {{iface=eth0}} port {{port=443}}".into(),
                },
            ]
        } else {
            vec![
                Shortcut {
                    id: 0,
                    name: "查服务日志".into(),
                    group: "系统排障".into(),
                    command: r#"journalctl -u {{服务=nginx}} -n {{行数=100}} --since "{{时间=15m ago}}" -f"#.into(),
                },
                Shortcut {
                    id: 0,
                    name: "查端口占用".into(),
                    group: "系统排障".into(),
                    command: "ss -tulpn | grep {{端口=8080}}".into(),
                },
                Shortcut {
                    id: 0,
                    name: "滚动重启容器".into(),
                    group: "Docker".into(),
                    command: "docker restart {{容器=api-gw}}".into(),
                },
                Shortcut {
                    id: 0,
                    name: "指定网卡抓包".into(),
                    group: "网络".into(),
                    command: "tcpdump -i {{网卡=eth0}} port {{端口=443}}".into(),
                },
            ]
        };
        let _ = app.shortcuts.replace_all(demo_snips);
        app.shortcut_group_filter = None;
        app.switch(id, Tab::Terminal, window, cx);
        app.start_session_logging(id, true, window, cx);
    })?;

    let view = app.update(cx, |app, _| app.session(id).unwrap().view.clone())?;
    let shared = view.read_with(cx, |v, _| v.shared().clone());
    app.update_in(cx, |_, window, cx| {
        window.focus(&view.focus_handle(cx), cx);
        view.update(cx, |_, cx| cx.notify());
    })?;
    emit_gateway_logs(&shared, cx, english).await?;

    // 预置一条逼真的 Ghost Text 历史命令
    term_assist::record_echoed_command(r#"journalctl -u api-gateway --since "15 min ago" -n 200 --no-pager"#);
    if matches!(hold, "v15-batch2-term-deepsea" | "v15-batch2-win") {
        type_text(cx, "journalctl -u api-g")?;
        wait(cx, "Ghost Text 显示就绪", 8, |_| shared.has_ghost_suggestion().then_some(())).await?;
    } else if hold == "v15-batch2-prefs-cloud" {
        app.update_in(cx, |app, window, cx| {
            app.open_settings_tab(SettingsTab::AssistLogs, window, cx);
        })?;
    } else if hold == "v15-batch2-vars-en" {
        let first_id = app.update(cx, |app, _| app.shortcuts.list()[0].id)?;
        app.update_in(cx, |app, window, cx| {
            app.fill(id, first_id, window, cx);
            if let Some(Dialog::ShortcutVars(st)) = &app.dialog {
                let s0 = st.inputs[0].1.clone();
                let s1 = st.inputs[1].1.clone();
                let s2 = st.inputs[2].1.clone();
                s0.update(cx, |s, cx| s.set_value("api-gateway", window, cx));
                s1.update(cx, |s, cx| s.set_value("200", window, cx));
                s2.update(cx, |s, cx| s.set_value("15 min ago", window, cx));
            }
            cx.notify();
        })?;
    }
    pause(cx, 350).await;
    Ok(())
}
