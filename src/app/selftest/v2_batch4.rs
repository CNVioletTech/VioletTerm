//! 第二版第四批自动验收：AI 助手抽屉（离线本地指南、自定义模型流式回复、钥匙串隔离、隐私边界与命令防自动运行）。

use super::*;
use crate::{
    ai::ReplyBlock,
    app::ai::{AiSettingsTab, AiTestState},
    store::{AiConfig, AiMode},
    theme::ThemeId,
};
use alacritty_terminal::term::TermMode;
use std::sync::{Arc, Mutex};
use tokio::{
    io::{AsyncReadExt as _, AsyncWriteExt as _},
    net::TcpListener,
    sync::oneshot,
};

#[derive(Clone, Debug)]
struct CapturedReq {
    headers: String,
    body: String,
}

struct MockAiServer {
    base_url: String,
    captured: Arc<Mutex<Vec<CapturedReq>>>,
    stop: Option<oneshot::Sender<()>>,
    thread: Option<std::thread::JoinHandle<()>>,
}

impl Drop for MockAiServer {
    fn drop(&mut self) {
        if let Some(tx) = self.stop.take() {
            let _ = tx.send(());
        }
        if let Some(handle) = self.thread.take() {
            let _ = handle.join();
        }
    }
}

fn spawn_mock_ai(stream_chunks: Vec<String>) -> anyhow::Result<MockAiServer> {
    let captured: Arc<Mutex<Vec<CapturedReq>>> = Arc::new(Mutex::new(Vec::new()));
    let cap_clone = captured.clone();
    let (ready_tx, ready_rx) = std::sync::mpsc::sync_channel::<anyhow::Result<u16>>(1);
    let (stop_tx, mut stop_rx) = oneshot::channel::<()>();

    let thread = std::thread::Builder::new()
        .name("selftest-mock-ai".into())
        .spawn(move || {
            let rt = match tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
            {
                Ok(rt) => rt,
                Err(err) => {
                    let _ = ready_tx.send(Err(err.into()));
                    return;
                }
            };
            rt.block_on(async move {
                let listener = match TcpListener::bind("127.0.0.1:0").await {
                    Ok(l) => l,
                    Err(err) => {
                        let _ = ready_tx.send(Err(err.into()));
                        return;
                    }
                };
                let port = listener.local_addr().map(|a| a.port()).unwrap_or(0);
                let _ = ready_tx.send(Ok(port));
                loop {
                    tokio::select! {
                        _ = &mut stop_rx => break,
                        accepted = listener.accept() => {
                            let Ok((mut sock, _)) = accepted else { break };
                            let cap = cap_clone.clone();
                            let chunks = stream_chunks.clone();
                            tokio::spawn(async move {
                                let mut buf = Vec::new();
                                let mut tmp = [0u8; 4096];
                                let mut header_end = None;
                                let mut content_len = 0usize;
                                while buf.len() < 65536 {
                                    let Ok(n) = sock.read(&mut tmp).await else { return };
                                    if n == 0 {
                                        break;
                                    }
                                    buf.extend_from_slice(&tmp[..n]);
                                    if header_end.is_none()
                                        && let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n")
                                    {
                                        header_end = Some(pos + 4);
                                        let head_str = String::from_utf8_lossy(&buf[..pos]);
                                        for line in head_str.lines() {
                                            if let Some((k, v)) = line.split_once(':')
                                                && k.eq_ignore_ascii_case("content-length")
                                            {
                                                content_len = v.trim().parse().unwrap_or(0);
                                            }
                                        }
                                    }
                                    if let Some(end) = header_end
                                        && buf.len() >= end + content_len
                                    {
                                        break;
                                    }
                                }
                                let end = header_end.unwrap_or(buf.len());
                                let headers = String::from_utf8_lossy(&buf[..end]).to_string();
                                let body = String::from_utf8_lossy(&buf[end..]).to_string();
                                cap.lock().unwrap().push(CapturedReq {
                                    headers: headers.clone(),
                                    body: body.clone(),
                                });

                                let is_stream = body.contains("\"stream\":true")
                                    || body.contains("\"stream\": true");
                                if !is_stream {
                                    let resp_body = r#"{"choices":[{"message":{"content":"ok"}}]}"#;
                                    let resp = format!(
                                        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                                        resp_body.len(),
                                        resp_body
                                    );
                                    let _ = sock.write_all(resp.as_bytes()).await;
                                    let _ = sock.shutdown().await;
                                    return;
                                }

                                let head = "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nTransfer-Encoding: chunked\r\nConnection: close\r\n\r\n";
                                let _ = sock.write_all(head.as_bytes()).await;
                                for piece in chunks {
                                    let payload = serde_json::json!({
                                        "choices": [{ "delta": { "content": piece } }]
                                    });
                                    let sse = format!("data: {payload}\n\n");
                                    let frame = format!("{:x}\r\n{}\r\n", sse.len(), sse);
                                    let _ = sock.write_all(frame.as_bytes()).await;
                                    let _ = sock.flush().await;
                                    tokio::time::sleep(Duration::from_millis(25)).await;
                                }
                                let done = "data: [DONE]\n\n";
                                let frame = format!("{:x}\r\n{}\r\n0\r\n\r\n", done.len(), done);
                                let _ = sock.write_all(frame.as_bytes()).await;
                                let _ = sock.shutdown().await;
                            });
                        }
                    }
                }
            });
        })?;

    let port = ready_rx.recv()??;
    Ok(MockAiServer {
        base_url: format!("http://127.0.0.1:{port}/v1"),
        captured,
        stop: Some(stop_tx),
        thread: Some(thread),
    })
}

fn find_ssh_session(app: &App_, cx: &mut Cx, fallback_id: usize, host: &Host) -> anyhow::Result<usize> {
    app.update(cx, |app, _| {
        app.sessions
            .iter()
            .rev()
            .find(|s| s.host().is_some_and(|h| h.id == host.id) && matches!(s.status, Status::Connected))
            .map(|s| s.id)
            .unwrap_or(fallback_id)
    })
}

fn data_dir_contains_secret(secret: &str) -> anyhow::Result<bool> {
    fn walk(dir: &std::path::Path, secret: &str) -> anyhow::Result<bool> {
        let Ok(entries) = std::fs::read_dir(dir) else {
            return Ok(false);
        };
        for entry in entries {
            let path = entry?.path();
            if path.is_dir() {
                if walk(&path, secret)? {
                    return Ok(true);
                }
            } else if let Ok(bytes) = std::fs::read(&path)
                && String::from_utf8_lossy(&bytes).contains(secret)
            {
                return Ok(true);
            }
        }
        Ok(false)
    }
    walk(&store::data_dir(), secret)
}

pub async fn check(app: &App_, cx: &mut Cx, id: usize, host: &Host) -> anyhow::Result<()> {
    let sid = find_ssh_session(app, cx, id, host)?;
    let (_view, shared) = app.update_in(cx, |app, window, cx| {
        app.switch(sid, Tab::Terminal, window, cx);
        let s = app.session(sid).unwrap();
        (s.view.clone(), s.view.read(cx).shared().clone())
    })?;
    pause(cx, 300).await;

    // 1. 离线本地指南 + 默认隐私开关关闭 + 复制与填入终端绝不自动回车
    app.update_in(cx, |app, window, cx| {
        app.toggle_ai(sid, window, cx);
        let s = app.session(sid).unwrap();
        anyhow::ensure!(s.ai.open, "AI 助手抽屉没打开");
        anyhow::ensure!(!s.ai.include_context, "附带主机概况默认必须是关闭的");
        app.ask_ai_topic(sid, "disk", window, cx);
        Ok(())
    })??;

    let has_df = app.update(cx, |app, _| {
        let s = app.session(sid).unwrap();
        s.ai.messages.iter().any(|m| {
            m.offline
                && m.blocks
                    .iter()
                    .any(|b| matches!(b, ReplyBlock::Command { cmd, .. } if cmd.contains("df -hT")))
        })
    })?;
    anyhow::ensure!(has_df, "本地指南没有返回磁盘排查命令");

    // 关键词搜索离线匹配
    app.update_in(cx, |app, window, cx| {
        app.send_ai_prompt(sid, "502 端口占用".into(), None, window, cx);
    })?;
    let has_ss = app.update(cx, |app, _| {
        let s = app.session(sid).unwrap();
        s.ai.messages.last().is_some_and(|m| {
            m.blocks
                .iter()
                .any(|b| matches!(b, ReplyBlock::Command { cmd, .. } if cmd.contains("ss -tlnp")))
        })
    })?;
    anyhow::ensure!(has_ss, "本地指南关键词搜索没有匹配到端口排查命令");

    // 复制到剪贴板
    app.update(cx, |app, cx| {
        app.copy_ai_text(sid, "ss -tlnp".into(), cx);
        let clip = cx.read_from_clipboard().and_then(|c| c.text());
        anyhow::ensure!(clip.as_deref() == Some("ss -tlnp"), "复制命令不对：{clip:?}");
        Ok(())
    })??;

    // 填入终端：只填不运行（故意夹带换行也必须被清洗，绝不触发执行）
    press(cx, "ctrl-l")?;
    pause(cx, 300).await;
    app.update_in(cx, |app, window, cx| {
        app.fill_ai_command(sid, "echo AI_NEVER_AUTORUN\r\n", window, cx);
    })?;
    wait(cx, "AI 命令填进终端", 5, |_| {
        (count(&shared, "AI_NEVER_AUTORUN") > 0).then_some(())
    })
    .await?;
    pause(cx, 700).await;
    // 如果自动执行了，屏幕上会出现两处（命令行一处、输出一处）；只填入应该只有一处。
    let seen = count(&shared, "AI_NEVER_AUTORUN");
    anyhow::ensure!(seen == 1, "AI 填入终端疑似自动执行了，屏幕出现 {seen} 次");
    press(cx, "ctrl-c")?;
    pause(cx, 250).await;
    pass("ai-local", "离线本地指南、关键词搜索、复制、只填入不自动回车全通过");

    // 2. 全屏程序（vi）开着时点「填入终端」必须拦截
    type_line(cx, "vi /tmp/ai_alt_check.txt")?;
    wait(cx, "进入 vi 全屏模式", 8, |_| {
        shared.term.lock().mode().contains(TermMode::ALT_SCREEN).then_some(())
    })
    .await?;
    app.update_in(cx, |app, window, cx| {
        app.fill_ai_command(sid, "dd if=/dev/zero of=/tmp/ai_blocked_cmd", window, cx);
    })?;
    pause(cx, 300).await;
    press(cx, "escape")?;
    pause(cx, 150).await;
    type_line(cx, ":q!")?;
    wait(cx, "退出 vi", 8, |_| {
        (!shared.term.lock().mode().contains(TermMode::ALT_SCREEN)).then_some(())
    })
    .await?;
    type_line(cx, "test ! -e /tmp/ai_blocked_cmd && echo ALT_SAFE_OK")?;
    wait(cx, "全屏拦截确认", 8, |_| (count(&shared, "ALT_SAFE_OK") > 0).then_some(())).await?;
    pass("ai-alt-screen", "全屏程序（vi）开着时安全拦下了 AI 填入终端");

    // 3. 自定义模型：本地模拟 OpenAI SSE 流式接口 + API Key 只存钥匙串不落盘 + 隐私边界开关验证
    let mock = spawn_mock_ai(vec![
        "先查 Nginx 错误日志：\n\n".into(),
        "```bash\n".into(),
        "echo AI_STREAM_FILL_OK\n".into(),
        "```\n".into(),
    ])?;
    let test_key = "sk-selftest-ai-keychain-only-778899";

    app.update_in(cx, |app, window, cx| {
        app.open_ai_settings(Some(AiSettingsTab::Custom), window, cx);
        let Some(Dialog::AiSettings(modal)) = &app.dialog else {
            anyhow::bail!("AI 模型设置弹窗没打开");
        };
        modal.base_url.update(cx, |s, cx| s.set_value(&mock.base_url, window, cx));
        modal.model.update(cx, |s, cx| s.set_value("mock-deepseek", window, cx));
        modal.api_key.update(cx, |s, cx| s.set_value(test_key, window, cx));
        app.run_ai_test(window, cx);
        Ok(())
    })??;

    wait(cx, "AI 模型测试连接成功", 10, |cx| {
        app.update(cx, |app, _| match &app.dialog {
            Some(Dialog::AiSettings(m)) => match &m.test {
                Some(AiTestState::Passed(_)) => Some(Ok(())),
                Some(AiTestState::Failed(e)) => Some(Err(anyhow::anyhow!("AI 测试连接失败：{e}"))),
                _ => None,
            },
            _ => None,
        })
        .ok()?
    })
    .await??;

    app.update_in(cx, |app, window, cx| app.save_ai_settings(window, cx))?;
    wait(cx, "AI 模型设置保存并关闭", 10, |cx| {
        app.update(cx, |app, _| {
            (app.dialog.is_none()
                && app.settings.ai.mode == AiMode::Custom
                && app.settings.ai.has_api_key)
                .then_some(())
        })
        .ok()?
    })
    .await?;

    // 确认 API Key 绝不落盘，只进系统钥匙串
    anyhow::ensure!(
        !data_dir_contains_secret(test_key)?,
        "严重问题：AI 的 API Key 明文写进数据目录了！"
    );
    let ai_slot = Slot::of_ai(&mock.base_url);
    let stored_key = stored(cx, &ai_slot).await?;
    anyhow::ensure!(
        stored_key.as_deref() == Some(test_key),
        "系统钥匙串里没有存到 AI 的 API Key"
    );

    // 默认关闭「附带主机概况」发起流式对话
    app.update_in(cx, |app, window, cx| {
        app.clear_ai_chat(sid, cx);
        app.send_ai_prompt(sid, "nginx 报 502 怎么查？".into(), None, window, cx);
    })?;
    wait(cx, "AI 流式回复完成", 12, |cx| {
        app.update(cx, |app, _| {
            let s = app.session(sid)?;
            (!s.ai.is_streaming() && s.ai.messages.len() == 2).then_some(())
        })
        .ok()?
    })
    .await?;

    let (parsed_cmd, no_err) = app.update(cx, |app, _| {
        let last = app.session(sid).unwrap().ai.messages.last().unwrap();
        let cmd = last.blocks.iter().find_map(|b| match b {
            ReplyBlock::Command { cmd, .. } => Some(cmd.clone()),
            _ => None,
        });
        (cmd, last.error.is_none())
    })?;
    anyhow::ensure!(
        no_err && parsed_cmd.as_deref() == Some("echo AI_STREAM_FILL_OK"),
        "流式解析出的命令不对：{parsed_cmd:?}, no_err={no_err}"
    );

    {
        let reqs = mock.captured.lock().unwrap();
        let stream_req = reqs.last().ok_or_else(|| anyhow::anyhow!("模拟服务没收到请求"))?;
        anyhow::ensure!(
            stream_req
                .headers
                .to_ascii_lowercase()
                .contains(&format!("authorization: bearer {}", test_key.to_ascii_lowercase())),
            "请求头里没带系统钥匙串中的 Bearer Key"
        );
        anyhow::ensure!(
            !stream_req.body.contains("环境概况"),
            "隐私开关关闭时居然发出了主机概况！"
        );
    }

    // 手动打开「附带主机概况」后再发一次，验证仅附带环境类型
    app.update_in(cx, |app, window, cx| {
        app.toggle_ai_context(sid, true, cx);
        app.send_ai_prompt(sid, "继续排查".into(), None, window, cx);
    })?;
    wait(cx, "带主机概况的流式回复完成", 12, |cx| {
        app.update(cx, |app, _| {
            let s = app.session(sid)?;
            (!s.ai.is_streaming() && s.ai.messages.len() == 4).then_some(())
        })
        .ok()?
    })
    .await?;
    {
        let reqs = mock.captured.lock().unwrap();
        let ctx_req = reqs.last().unwrap();
        anyhow::ensure!(
            ctx_req.body.contains("环境概况") && ctx_req.body.contains("SSH 远程服务器"),
            "开启附带主机概况后没附带系统类型"
        );
        anyhow::ensure!(
            !ctx_req.body.contains(test_key),
            "请求体里意外出现了 API Key"
        );
    }

    // 清理测试钥匙串和设置，恢复默认本地指南与关闭状态
    {
        let slot = ai_slot.clone();
        let _ = cx.background_executor().spawn(async move { slot.delete() }).await;
    }
    app.update_in(cx, |app, window, cx| {
        app.settings.ai = AiConfig::default();
        let _ = app.settings.save(&store::data_dir());
        app.toggle_ai_context(sid, false, cx);
        app.clear_ai_chat(sid, cx);
        if app.session(sid).is_some_and(|s| s.ai.open) {
            app.toggle_ai(sid, window, cx);
        }
    })?;
    pass(
        "ai-custom-stream-keychain",
        "自定义接口测试、SSE 流式回复、API Key 仅存钥匙串不落盘、隐私边界开关全通过",
    );
    Ok(())
}

/// 摆拍第二版第四批实物图。
pub async fn pose(
    app: &App_,
    cx: &mut Cx,
    hold: &str,
    id: usize,
    host: &Host,
) -> anyhow::Result<()> {
    let sid = find_ssh_session(app, cx, id, host)?;
    let shared = app.update_in(cx, |app, window, cx| {
        for (name, addr, group) in [
            ("生产 Web", "web.example.com", "生产环境"),
            ("跳板机", "jump.example.com", "生产环境"),
            ("测试机", "192.0.2.40", "测试环境"),
        ] {
            let _ = app.hosts.put(Host {
                id: 0,
                name: name.into(),
                addr: addr.into(),
                port: 22,
                user: "ops".into(),
                group: group.into(),
                last: None,
                ..host.clone()
            });
        }
        app.switch(sid, Tab::Terminal, window, cx);
        app.session(sid).unwrap().view.read(cx).shared().clone()
    })?;
    pause(cx, 300).await;

    match hold {
        "v2-ai-local" => {
            press(cx, "ctrl-l")?;
            pause(cx, 250).await;
            type_line(cx, "uname -srm && uptime")?;
            pause(cx, 500).await;
            app.update_in(cx, |app, window, cx| {
                app.toggle_ai(sid, window, cx);
            })?;
        }
        "v2-ai-chat" => {
            let mock = spawn_mock_ai(vec![
                "502 通常是 Nginx 连不上后端服务，建议先查这两步：\n\n".into(),
                "1. 先看 Nginx 错误日志，确认是拒绝连接还是超时：\n```bash\n".into(),
                "tail -n 50 /var/log/nginx/error.log\n```\n\n".into(),
                "2. 检查后端监听端口是否存活：\n```bash\n".into(),
                "ss -tlnp | grep 8080\n```\n".into(),
            ])?;
            press(cx, "ctrl-l")?;
            pause(cx, 250).await;
            type_line(cx, "echo 'HTTP/1.1 502 Bad Gateway'")?;
            pause(cx, 350).await;
            app.update_in(cx, |app, window, cx| {
                app.settings.ai = AiConfig {
                    mode: AiMode::Custom,
                    provider: "DeepSeek".into(),
                    base_url: mock.base_url.clone(),
                    model: "deepseek-chat".into(),
                    cloud_model: String::new(),
                    has_api_key: false,
                    include_context: false,
                };
                app.toggle_ai(sid, window, cx);
                app.send_ai_prompt(sid, "nginx 报 502 Bad Gateway，先查哪几项？".into(), None, window, cx);
            })?;
            wait(cx, "摆拍流式回复完成", 10, |cx| {
                app.update(cx, |app, _| {
                    let s = app.session(sid)?;
                    (!s.ai.is_streaming() && s.ai.messages.len() >= 2).then_some(())
                })
                .ok()?
            })
            .await?;
            app.update_in(cx, |app, window, cx| {
                app.fill_ai_command(sid, "tail -n 50 /var/log/nginx/error.log", window, cx);
            })?;
            wait(cx, "命令填进终端", 5, |_| {
                (count(&shared, "error.log") > 0).then_some(())
            })
            .await?;
            drop(mock);
        }
        "v2-ai-settings" => {
            let mock = spawn_mock_ai(vec!["ok".into()])?;
            app.update_in(cx, |app, window, cx| {
                app.toggle_ai(sid, window, cx);
                app.open_ai_settings(Some(AiSettingsTab::Custom), window, cx);
                if let Some(Dialog::AiSettings(modal)) = &app.dialog {
                    modal.base_url.update(cx, |s, cx| s.set_value(&mock.base_url, window, cx));
                    modal.model.update(cx, |s, cx| s.set_value("deepseek-chat", window, cx));
                }
                app.run_ai_test(window, cx);
            })?;
            wait(cx, "摆拍测试连接完成", 10, |cx| {
                app.update(cx, |app, _| match &app.dialog {
                    Some(Dialog::AiSettings(m)) => matches!(m.test, Some(AiTestState::Passed(_))).then_some(()),
                    _ => None,
                })
                .ok()?
            })
            .await?;
            // 摆拍展示 DeepSeek 地址与成功绿标（避免把本地临时端口拍进示意图）
            app.update_in(cx, |app, window, cx| {
                if let Some(Dialog::AiSettings(modal)) = &mut app.dialog {
                    let prev_test = modal.test.take();
                    modal.base_url.update(cx, |s, cx| {
                        s.set_value("https://api.deepseek.com/v1", window, cx)
                    });
                    modal.test = prev_test;
                    cx.notify();
                }
            })?;
            drop(mock);
        }
        "v2-ai-deepsea" => {
            press(cx, "ctrl-l")?;
            pause(cx, 250).await;
            type_line(cx, "df -h /")?;
            pause(cx, 400).await;
            app.update_in(cx, |app, window, cx| {
                app.quick_theme(ThemeId::Deepsea, window, cx);
                app.toggle_ai(sid, window, cx);
                app.ask_ai_topic(sid, "disk", window, cx);
                app.fill_ai_command(
                    sid,
                    "du -xh --max-depth=1 /var | sort -hr | head -n 10",
                    window,
                    cx,
                );
            })?;
            wait(cx, "命令填进终端", 5, |_| {
                (count(&shared, "max-depth=1") > 0).then_some(())
            })
            .await?;
        }
        "v2-ai-home" => {
            app.update_in(cx, |app, window, cx| {
                app.show(None, window, cx);
            })?;
        }
        _ => {}
    }
    pause(cx, 400).await;
    Ok(())
}
