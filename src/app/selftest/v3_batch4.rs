//! 第三版第四批自动验收：云端 AI 额度中转（未登录引导、登录联动额度读取、模型切换、
//! 真实 SSE 流式回复 + 实时扣减剩余次数 + 只填入终端绝不自动回车、额度耗尽 402 拦截、
//! 退出账号自动回落本地指南并清零钥匙串）。

use super::*;
use crate::{
    ai::ReplyBlock,
    app::{
        account::{AccountModal, AccountView, SyncSession},
        ai::AiSettingsTab,
    },
    store::{AiConfig, AiMode, Protocol},
    sync::{CloudAiQuota, CloudAiUsageItem, VaultMeta},
    sync_crypto::{self, KdfParams, PAYLOAD_SCHEMA, SyncPayload, SyncedSettings},
    theme::ThemeId,
};
use std::sync::{Arc, Mutex};
use tokio::{
    io::{AsyncReadExt as _, AsyncWriteExt as _},
    net::TcpListener,
    sync::oneshot,
};
use zeroize::Zeroizing;

#[derive(Default)]
struct MockCloudAiState {
    email: Option<String>,
    token: Option<String>,
    quota_limit: u64,
    quota_used: u64,
    tokens_used: u64,
    recent: Vec<serde_json::Value>,
    captured_models: Vec<String>,
    reply_chunks: Vec<String>,
    tokens_per_req: u64,
}

struct MockCloudAiServer {
    port: u16,
    state: Arc<Mutex<MockCloudAiState>>,
    stop: Option<oneshot::Sender<()>>,
    thread: Option<std::thread::JoinHandle<()>>,
}

impl Drop for MockCloudAiServer {
    fn drop(&mut self) {
        if let Some(tx) = self.stop.take() {
            let _ = tx.send(());
        }
        if let Some(h) = self.thread.take() {
            let _ = h.join();
        }
    }
}

fn spawn_mock_cloud_ai(
    quota_limit: u64,
    quota_used: u64,
    tokens_used: u64,
    tokens_per_req: u64,
    reply_chunks: Vec<String>,
) -> anyhow::Result<MockCloudAiServer> {
    let state = Arc::new(Mutex::new(MockCloudAiState {
        quota_limit,
        quota_used,
        tokens_used,
        tokens_per_req,
        reply_chunks,
        ..Default::default()
    }));
    let state_bg = state.clone();
    let (ready_tx, ready_rx) = std::sync::mpsc::sync_channel::<anyhow::Result<u16>>(1);
    let (stop_tx, mut stop_rx) = oneshot::channel::<()>();

    let thread = std::thread::Builder::new()
        .name("selftest-cloud-ai".into())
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
                            let st = state_bg.clone();
                            tokio::spawn(async move {
                                let mut raw = Vec::new();
                                let mut buf = [0u8; 4096];
                                let mut header_end = None;
                                let mut content_len = 0usize;
                                while raw.len() < 131_072 {
                                    let Ok(n) = sock.read(&mut buf).await else { return };
                                    if n == 0 {
                                        break;
                                    }
                                    raw.extend_from_slice(&buf[..n]);
                                    if header_end.is_none()
                                        && let Some(pos) = raw.windows(4).position(|w| w == b"\r\n\r\n")
                                    {
                                        header_end = Some(pos + 4);
                                        let hdr = String::from_utf8_lossy(&raw[..pos]);
                                        for line in hdr.lines() {
                                            if let Some((k, v)) = line.split_once(':')
                                                && k.eq_ignore_ascii_case("content-length")
                                            {
                                                content_len = v.trim().parse().unwrap_or(0);
                                            }
                                        }
                                    }
                                    if let Some(end) = header_end
                                        && raw.len() >= end + content_len
                                    {
                                        break;
                                    }
                                }
                                let Some(end) = header_end else { return };
                                let hdr_str = String::from_utf8_lossy(&raw[..end - 4]).to_string();
                                let body_bytes = &raw[end..(end + content_len).min(raw.len())];
                                let mut lines = hdr_str.lines();
                                let first = lines.next().unwrap_or("");
                                let mut parts = first.split_whitespace();
                                let method = parts.next().unwrap_or("");
                                let path = parts.next().unwrap_or("");
                                let auth_tok = lines.find_map(|l| {
                                    let (k, v) = l.split_once(':')?;
                                    if k.eq_ignore_ascii_case("authorization") {
                                        v.trim().strip_prefix("Bearer ").map(str::to_string)
                                    } else {
                                        None
                                    }
                                });

                                if method == "POST" && path == "/v1/ai/chat" {
                                    handle_mock_chat(&st, auth_tok.as_deref(), body_bytes, &mut sock).await;
                                    return;
                                }

                                let (status, resp_json) =
                                    handle_mock_json(&st, method, path, auth_tok.as_deref(), body_bytes);
                                let body = resp_json.to_string();
                                let reason = match status {
                                    200 => "OK",
                                    201 => "Created",
                                    400 => "Bad Request",
                                    401 => "Unauthorized",
                                    402 => "Payment Required",
                                    _ => "Not Found",
                                };
                                let resp = format!(
                                    "HTTP/1.1 {status} {reason}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                                    body.len()
                                );
                                let _ = sock.write_all(resp.as_bytes()).await;
                                let _ = sock.shutdown().await;
                            });
                        }
                    }
                }
            });
        })?;
    let port = ready_rx.recv()??;
    Ok(MockCloudAiServer {
        port,
        state,
        stop: Some(stop_tx),
        thread: Some(thread),
    })
}

fn quota_json(st: &MockCloudAiState) -> serde_json::Value {
    let remaining = st.quota_limit.saturating_sub(st.quota_used);
    serde_json::json!({
        "enabled": true,
        "quota_limit": st.quota_limit,
        "quota_used": st.quota_used,
        "quota_remaining": remaining,
        "tokens_used": st.tokens_used,
        "models": ["deepseek-chat", "deepseek-reasoner", "qwen-max"],
        "default_model": "deepseek-chat",
        "recent": st.recent,
    })
}

fn handle_mock_json(
    state: &Arc<Mutex<MockCloudAiState>>,
    method: &str,
    path: &str,
    auth: Option<&str>,
    body: &[u8],
) -> (u16, serde_json::Value) {
    let mut st = state.lock().unwrap();
    let now = SyncPayload::now_secs() as i64;
    let authed = st.token.is_some() && st.token.as_deref() == auth;

    match (method, path) {
        ("GET", "/v1/health") => (
            200,
            serde_json::json!({
                "ok": true,
                "version": "1.0.0",
                "allow_register": true,
                "invite_required": false,
                "ai_enabled": true,
            }),
        ),
        ("POST", "/v1/auth/register") => {
            let Ok(v) = serde_json::from_slice::<serde_json::Value>(body) else {
                return (400, serde_json::json!({"error": "bad json"}));
            };
            let email = v["email"].as_str().unwrap_or("").to_ascii_lowercase();
            let tok = "c".repeat(64);
            st.email = Some(email.clone());
            st.token = Some(tok.clone());
            (201, serde_json::json!({"token": tok, "email": email, "expires_at": now + 3600}))
        }
        ("POST", "/v1/auth/logout") => {
            st.token = None;
            (200, serde_json::json!({"ok": true}))
        }
        ("GET", "/v1/me") => {
            if !authed {
                return (401, serde_json::json!({"error": "登录已失效，请重新登录"}));
            }
            (
                200,
                serde_json::json!({
                    "email": st.email.clone().unwrap_or_default(),
                    "vault": null,
                    "ai": quota_json(&st),
                }),
            )
        }
        ("GET", "/v1/ai/quota") => {
            if !authed {
                return (401, serde_json::json!({"error": "登录已失效，请重新登录"}));
            }
            (200, quota_json(&st))
        }
        _ => (404, serde_json::json!({"error": "not found"})),
    }
}

async fn handle_mock_chat(
    state: &Arc<Mutex<MockCloudAiState>>,
    auth: Option<&str>,
    body: &[u8],
    sock: &mut tokio::net::TcpStream,
) {
    enum MockChatResp {
        Immediate(String),
        Stream(Vec<String>, String),
    }
    let action = {
        let mut st = state.lock().unwrap();
        let authed = st.token.is_some() && st.token.as_deref() == auth;
        if !authed {
            let resp_body = serde_json::json!({"error": "登录已失效，请重新登录"}).to_string();
            MockChatResp::Immediate(format!(
                "HTTP/1.1 401 Unauthorized\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{resp_body}",
                resp_body.len()
            ))
        } else {
            let parsed: serde_json::Value = serde_json::from_slice(body).unwrap_or_default();
            let model = parsed["model"]
                .as_str()
                .filter(|s| !s.trim().is_empty())
                .unwrap_or("deepseek-chat")
                .to_string();
            if st.quota_used >= st.quota_limit {
                let resp_body = serde_json::json!({
                    "error": format!("云端 AI 额度已用完（{} / {} 次），请联系管理员调整额度或切换自定义模型", st.quota_used, st.quota_limit),
                    "code": "quota_exceeded",
                    "quota": {
                        "quota_limit": st.quota_limit,
                        "quota_used": st.quota_used,
                        "quota_remaining": 0,
                        "tokens_used": st.tokens_used,
                    },
                })
                .to_string();
                MockChatResp::Immediate(format!(
                    "HTTP/1.1 402 Payment Required\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{resp_body}",
                    resp_body.len()
                ))
            } else {
                st.captured_models.push(model.clone());
                st.quota_used += 1;
                let req_tokens = st.tokens_per_req;
                st.tokens_used += req_tokens;
                let now = SyncPayload::now_secs() as i64;
                let id = st.recent.len() as i64 + 1;
                st.recent.insert(
                    0,
                    serde_json::json!({
                        "id": id,
                        "model": model,
                        "prompt_tokens": req_tokens / 3,
                        "completion_tokens": req_tokens - req_tokens / 3,
                        "total_tokens": req_tokens,
                        "quota_cost": 1,
                        "created_at": now,
                    }),
                );
                let remaining = st.quota_limit.saturating_sub(st.quota_used);
                let qev = serde_json::json!({
                    "model": model,
                    "quota_limit": st.quota_limit,
                    "quota_used": st.quota_used,
                    "quota_remaining": remaining,
                    "tokens_used": st.tokens_used,
                    "request_tokens": req_tokens,
                })
                .to_string();
                MockChatResp::Stream(st.reply_chunks.clone(), qev)
            }
        }
    };
    let (chunks, quota_event_json) = match action {
        MockChatResp::Immediate(resp) => {
            let _ = sock.write_all(resp.as_bytes()).await;
            let _ = sock.shutdown().await;
            return;
        }
        MockChatResp::Stream(c, q) => (c, q),
    };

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
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    let q_sse = format!("event: quota\ndata: {quota_event_json}\n\n");
    let q_frame = format!("{:x}\r\n{}\r\n", q_sse.len(), q_sse);
    let _ = sock.write_all(q_frame.as_bytes()).await;
    let done = "data: [DONE]\n\n";
    let done_frame = format!("{:x}\r\n{}\r\n0\r\n\r\n", done.len(), done);
    let _ = sock.write_all(done_frame.as_bytes()).await;
    let _ = sock.shutdown().await;
}

struct CloudAiCleanupGuard {
    token_slot: Slot,
}

impl Drop for CloudAiCleanupGuard {
    fn drop(&mut self) {
        let _ = self.token_slot.delete();
    }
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

pub async fn check(app: &App_, cx: &mut Cx, id: usize, host: &Host) -> anyhow::Result<()> {
    let sid = find_ssh_session(app, cx, id, host)?;
    let shared = app.update_in(cx, |app, window, cx| {
        app.switch(sid, Tab::Terminal, window, cx);
        app.session(sid).unwrap().view.read(cx).shared().clone()
    })?;

    let srv = spawn_mock_cloud_ai(
        2,
        0,
        0,
        320,
        vec![
            "先检查一下磁盘空间：\n\n".into(),
            "```bash\n".into(),
            "echo CLOUD_AI_NO_AUTORUN\n".into(),
            "```\n".into(),
        ],
    )?;
    let url = format!("http://127.0.0.1:{}", srv.port);
    let email = "cloud-ai-test@example.com";
    let login_pw = "CloudAiPass-2026!";
    let token_slot = Slot::of_sync_token(&url, email);
    let _guard = CloudAiCleanupGuard {
        token_slot: token_slot.clone(),
    };

    // 1. 未登录时打开云端额度页，点保存必须拦下并引导登录
    app.update_in(cx, |app, window, cx| {
        app.open_ai_settings(Some(AiSettingsTab::Cloud), window, cx);
        app.save_ai_settings(window, cx);
        let err = match &app.dialog {
            Some(Dialog::AiSettings(m)) => m.error.clone(),
            _ => None,
        };
        anyhow::ensure!(
            err.as_deref().is_some_and(|s| s.contains("登录")),
            "未登录时应拦截启用云端 AI：{err:?}"
        );
        app.close_dialog(window, cx);
        Ok(())
    })??;

    // 2. 通过个人中心注册并登录到模拟云端服务
    app.update_in(cx, |app, window, cx| {
        app.open_account(window, cx);
        app.toggle_auth_mode(window, cx);
        let Some(Dialog::Account(modal)) = &app.dialog else {
            anyhow::bail!("个人中心弹窗没打开");
        };
        let AccountView::Auth(ref form) = modal.view else {
            anyhow::bail!("应处于注册页");
        };
        form.server_url.update(cx, |s, cx| s.set_value(&url, window, cx));
        form.email.update(cx, |s, cx| s.set_value(email, window, cx));
        form.password.update(cx, |s, cx| s.set_value(login_pw, window, cx));
        form.confirm_password
            .update(cx, |s, cx| s.set_value(login_pw, window, cx));
        app.submit_auth(window, cx);
        Ok(())
    })??;

    wait(cx, "云端 AI 账号登录并加载额度", 10, |cx| {
        app.update(cx, |app, _| {
            let ok_modal = matches!(
                &app.dialog,
                Some(Dialog::Account(m)) if matches!(m.view, AccountView::Overview) && !m.is_busy()
            );
            let has_q = app
                .sync_session
                .as_ref()
                .and_then(|s| s.ai_quota.as_ref())
                .is_some_and(|q| q.enabled && q.quota_remaining == 2);
            (ok_modal && has_q).then_some(())
        })
        .ok()?
    })
    .await?;

    // 3. 打开 AI 模型设置 -> 云端额度页，选中 deepseek-reasoner 并启用云端 AI
    app.update_in(cx, |app, window, cx| {
        app.close_dialog(window, cx);
        app.open_ai_settings(Some(AiSettingsTab::Cloud), window, cx);
    })?;
    wait(cx, "AI 设置弹窗加载云端额度完成", 10, |cx| {
        app.update(cx, |app, _| match &app.dialog {
            Some(Dialog::AiSettings(m)) if !m.cloud_loading && m.cloud_error.is_none() => Some(()),
            _ => None,
        })
        .ok()?
    })
    .await?;

    app.update_in(cx, |app, window, cx| {
        app.select_cloud_model("deepseek-reasoner".into(), cx);
        app.save_ai_settings(window, cx);
        anyhow::ensure!(app.dialog.is_none(), "保存云端 AI 设置后弹窗应关闭");
        anyhow::ensure!(app.settings.ai.mode == AiMode::Cloud, "AI 模式未切到 Cloud");
        anyhow::ensure!(
            app.settings.ai.cloud_model == "deepseek-reasoner",
            "云端模型未保存为 deepseek-reasoner"
        );
        let lbl = app.ai_home_label();
        anyhow::ensure!(lbl.contains("剩 2 次"), "首页云端额度文案不对：{lbl}");
        Ok(())
    })??;

    // 4. 在 AI 抽屉发第一条提问 -> SSE 流式回复 + 实时扣减额度到 1 + header 显示 token + 填入终端绝不自动回车
    app.update_in(cx, |app, window, cx| {
        if app.session(sid).is_some_and(|s| !s.ai.open) {
            app.toggle_ai(sid, window, cx);
        }
        app.clear_ai_chat(sid, cx);
        app.send_ai_prompt(sid, "查一下磁盘空间".into(), None, window, cx);
    })?;

    wait(cx, "第 1 次云端 AI 流式回复完成", 12, |cx| {
        app.update(cx, |app, _| {
            let s = app.session(sid)?;
            (!s.ai.is_streaming() && s.ai.messages.len() == 2).then_some(())
        })
        .ok()?
    })
    .await?;

    app.update(cx, |app, _| {
        let last = app.session(sid).unwrap().ai.messages.last().unwrap();
        anyhow::ensure!(last.error.is_none(), "第 1 次云端回复报错：{:?}", last.error);
        anyhow::ensure!(
            last.header.contains("deepseek-reasoner") && last.header.contains("320 tokens"),
            "回复头未更新模型或 token 消耗：{}",
            last.header
        );
        let cmd = last.blocks.iter().find_map(|b| match b {
            ReplyBlock::Command { cmd, .. } => Some(cmd.clone()),
            _ => None,
        });
        anyhow::ensure!(
            cmd.as_deref() == Some("echo CLOUD_AI_NO_AUTORUN"),
            "未解析出预期命令：{cmd:?}"
        );
        let rem = app
            .sync_session
            .as_ref()
            .and_then(|s| s.ai_quota.as_ref())
            .map(|q| q.quota_remaining);
        anyhow::ensure!(rem == Some(1), "发送 1 次后剩余额度应实时变为 1，实际：{rem:?}");
        Ok(())
    })??;

    {
        let st = srv.state.lock().unwrap();
        anyhow::ensure!(
            st.captured_models.last().map(String::as_str) == Some("deepseek-reasoner"),
            "服务端未收到选中的云端模型：{:?}",
            st.captured_models
        );
    }

    // 填入终端：只填不自动执行
    press(cx, "ctrl-l")?;
    pause(cx, 250).await;
    app.update_in(cx, |app, window, cx| {
        app.fill_ai_command(sid, "echo CLOUD_AI_NO_AUTORUN", window, cx);
    })?;
    wait(cx, "云端 AI 命令填进终端", 5, |_| {
        (count(&shared, "CLOUD_AI_NO_AUTORUN") > 0).then_some(())
    })
    .await?;
    pause(cx, 500).await;
    anyhow::ensure!(
        count(&shared, "CLOUD_AI_NO_AUTORUN") == 1,
        "云端 AI 填入终端疑似自动执行了"
    );
    press(cx, "ctrl-c")?;
    pause(cx, 200).await;

    // 5. 第 2 次提问耗尽额度（剩 0），第 3 次提问触发 HTTP 402 quota_exceeded
    app.update_in(cx, |app, window, cx| {
        app.send_ai_prompt(sid, "再看下内存".into(), None, window, cx);
    })?;
    wait(cx, "第 2 次云端 AI 流式回复完成", 12, |cx| {
        app.update(cx, |app, _| {
            let s = app.session(sid)?;
            (!s.ai.is_streaming() && s.ai.messages.len() == 4).then_some(())
        })
        .ok()?
    })
    .await?;
    let rem_after_2 = app.update(cx, |app, _| {
        app.sync_session
            .as_ref()
            .and_then(|s| s.ai_quota.as_ref())
            .map(|q| q.quota_remaining)
    })?;
    anyhow::ensure!(rem_after_2 == Some(0), "第 2 次后剩余额度应为 0：{rem_after_2:?}");

    app.update_in(cx, |app, window, cx| {
        app.send_ai_prompt(sid, "第 3 次超额提问".into(), None, window, cx);
    })?;
    wait(cx, "第 3 次超额提问返回 402 错误", 12, |cx| {
        app.update(cx, |app, _| {
            let s = app.session(sid)?;
            (!s.ai.is_streaming() && s.ai.messages.len() == 6).then_some(())
        })
        .ok()?
    })
    .await?;
    app.update(cx, |app, _| {
        let last = app.session(sid).unwrap().ai.messages.last().unwrap();
        let err = last.error.as_deref().unwrap_or("");
        anyhow::ensure!(err.contains("已用完"), "第 3 次超额提问未收到 402 额度耗尽提示：{err}");
        Ok(())
    })??;

    // 6. 退出账号 -> 云端 AI 模式自动回落本地指南并清除钥匙串令牌
    app.update_in(cx, |app, window, cx| {
        app.logout_account(window, cx);
        anyhow::ensure!(
            app.settings.ai.mode == AiMode::Local,
            "退出账号后 AI 模式应自动回落为 Local，实际：{:?}",
            app.settings.ai.mode
        );
        anyhow::ensure!(app.sync_session.is_none(), "退出账号后 sync_session 应清空");
        app.clear_ai_chat(sid, cx);
        if app.session(sid).is_some_and(|s| s.ai.open) {
            app.toggle_ai(sid, window, cx);
        }
        app.settings.ai = AiConfig::default();
        app.settings.sync.server_url.clear();
        let _ = app.settings.save(&store::data_dir());
        app.close_dialog(window, cx);
        Ok(())
    })??;

    for _ in 0..40 {
        if stored(cx, &token_slot).await?.is_none() {
            break;
        }
        pause(cx, 50).await;
    }
    anyhow::ensure!(
        stored(cx, &token_slot).await?.is_none(),
        "退出账号后钥匙串中仍残留令牌"
    );

    pass(
        "cloud-ai-quota-relay",
        "未登录拦截、云端额度联动、模型切换、SSE 流式回复与实时扣次、只填不回车、402 超额提示与退出自动回落全通过",
    );
    Ok(())
}

/// 摆拍第三版第四批（云端 AI 额度）5 张实物图。
pub async fn pose(
    app: &App_,
    cx: &mut Cx,
    hold: &str,
    id: usize,
    host: &Host,
) -> anyhow::Result<()> {
    let sid = find_ssh_session(app, cx, id, host)?;
    let now = SyncPayload::now_secs() as i64;

    let sample_quota = |used: u64, limit: u64, tokens: u64| CloudAiQuota {
        enabled: true,
        quota_limit: limit,
        quota_used: used,
        quota_remaining: limit.saturating_sub(used),
        tokens_used: tokens,
        models: vec![
            "deepseek-chat".into(),
            "deepseek-reasoner".into(),
            "qwen-max".into(),
        ],
        default_model: "deepseek-chat".into(),
        recent: vec![
            CloudAiUsageItem {
                id: 3,
                model: "deepseek-chat".into(),
                prompt_tokens: 180,
                completion_tokens: 302,
                total_tokens: 482,
                quota_cost: 1,
                created_at: now - 420,
            },
            CloudAiUsageItem {
                id: 2,
                model: "deepseek-reasoner".into(),
                prompt_tokens: 340,
                completion_tokens: 780,
                total_tokens: 1_120,
                quota_cost: 1,
                created_at: now - 3_600,
            },
            CloudAiUsageItem {
                id: 1,
                model: "deepseek-chat".into(),
                prompt_tokens: 140,
                completion_tokens: 215,
                total_tokens: 355,
                quota_cost: 1,
                created_at: now - 86_400,
            },
        ],
    };

    let seed_hosts_and_account = |cx: &mut Cx, quota: CloudAiQuota, dark: bool| -> anyhow::Result<()> {
        app.update_in(cx, |app, window, cx| {
            if dark {
                app.settings.theme = ThemeId::Deepsea;
                app.settings.follow_system = false;
                crate::ui::apply_theme(ThemeId::Deepsea, cx);
            }
            for (name, addr, group) in [
                ("生产 Web", "web.example.com", "生产环境"),
                ("数据库主库", "db.example.com", "生产环境"),
                ("测试节点", "192.0.2.40", "测试环境"),
            ] {
                let _ = app.hosts.put(Host {
                    id: 0,
                    name: name.into(),
                    addr: addr.into(),
                    port: 22,
                    user: "ops".into(),
                    group: group.into(),
                    protocol: Protocol::Ssh,
                    proxy_id: None,
                    auth: Auth::Password,
                    serial: None,
                    rdp: None,
                    ssh: None,
                    remember: false,
                    last: None,
                });
            }
            app.settings.sync.server_url = "https://sync.example.com".into();
            app.settings.sync.email = "ops@example.com".into();
            app.settings.sync.base_version = 12;
            app.settings.sync.last_sync_at = Some((now as u64).saturating_sub(120));
            app.settings.sync.last_cipher_bytes = 14_540;
            app.settings.ai.mode = AiMode::Cloud;
            app.settings.ai.cloud_model = "deepseek-chat".into();

            let salt = sync_crypto::generate_salt_b64().unwrap();
            let kdf = KdfParams {
                alg: "argon2id".into(),
                m_kib: 16_384,
                t_cost: 2,
                p_cost: 1,
            };
            let key = sync_crypto::derive_key("demo-passphrase-2026!", &salt, &kdf).unwrap();
            let (groups, hosts, proxies, forwards) = app.hosts.export_sync();
            let p = SyncPayload {
                schema: PAYLOAD_SCHEMA,
                exported_at: now as u64,
                groups,
                hosts,
                proxies,
                forwards,
                shortcuts: app.shortcuts.list().to_vec(),
                settings: SyncedSettings::from_settings(&app.settings),
                secrets: None,
            };
            app.settings.sync.last_local_hash = sync_crypto::payload_fingerprint(&p);
            app.sync_session = Some(SyncSession {
                server_url: "https://sync.example.com".into(),
                email: "ops@example.com".into(),
                token: Zeroizing::new("demo-token".into()),
                unlocked: Some(key),
                remote_meta: Some(VaultMeta {
                    version: 12,
                    updated_at: now - 120,
                    size_bytes: 14_540,
                }),
                attention: false,
                ai_quota: Some(quota),
            });
            app.show(None, window, cx);
        })
    };

    match hold {
        "v3-ai-cloud-settings" => {
            seed_hosts_and_account(cx, sample_quota(38, 200, 48_200), false)?;
            app.update_in(cx, |app, window, cx| {
                // 先以 Local 打开避开外网请求，再切到 Cloud 渲染静态演示额度
                app.open_ai_settings(Some(AiSettingsTab::Local), window, cx);
                if let Some(Dialog::AiSettings(modal)) = &mut app.dialog {
                    modal.tab = AiSettingsTab::Cloud;
                    modal.cloud_model = "deepseek-chat".into();
                    modal.cloud_loading = false;
                    modal.cloud_error = None;
                }
                cx.notify();
            })?;
        }
        "v3-ai-cloud-exhausted" => {
            seed_hosts_and_account(cx, sample_quota(200, 200, 184_200), false)?;
            app.update_in(cx, |app, window, cx| {
                app.open_ai_settings(Some(AiSettingsTab::Local), window, cx);
                if let Some(Dialog::AiSettings(modal)) = &mut app.dialog {
                    modal.tab = AiSettingsTab::Cloud;
                    modal.cloud_model = "deepseek-chat".into();
                    modal.cloud_loading = false;
                    modal.cloud_error = None;
                }
                cx.notify();
            })?;
        }
        "v3-ai-cloud-account" => {
            seed_hosts_and_account(cx, sample_quota(38, 200, 48_200), false)?;
            app.update_in(cx, |app, _window, cx| {
                app.dialog = Some(Dialog::Account(AccountModal {
                    view: AccountView::Overview,
                    busy: None,
                    error: None,
                    info: None,
                    op_gen: 0,
                    abort: None,
                    _task: None,
                }));
                cx.notify();
            })?;
        }
        "v3-ai-cloud-drawer" | "v3-ai-cloud-dark" => {
            let dark = hold == "v3-ai-cloud-dark";
            let mock = spawn_mock_cloud_ai(
                200,
                37,
                47_718,
                482,
                vec![
                    "Nginx 502 常见原因是上游服务未监听或重启超时，建议按这两步排查：\n\n".into(),
                    "1. 查看最近 50 行 Nginx 错误日志：\n```bash\n".into(),
                    "tail -n 50 /var/log/nginx/error.log\n```\n\n".into(),
                    "2. 确认后端 8080 端口进程是否存活：\n```bash\n".into(),
                    "ss -tlnp | grep 8080\n```\n".into(),
                ],
            )?;
            let url = format!("http://127.0.0.1:{}", mock.port);
            {
                let mut st = mock.state.lock().unwrap();
                st.email = Some("ops@example.com".into());
                st.token = Some("demo-cloud-token".into());
            }
            let shared = app.update_in(cx, |app, window, cx| {
                if dark {
                    app.settings.theme = ThemeId::Deepsea;
                    app.settings.follow_system = false;
                    crate::ui::apply_theme(ThemeId::Deepsea, cx);
                }
                app.settings.sync.server_url = url.clone();
                app.settings.sync.email = "ops@example.com".into();
                app.settings.ai.mode = AiMode::Cloud;
                app.settings.ai.cloud_model = "deepseek-chat".into();
                app.sync_session = Some(SyncSession {
                    server_url: url.clone(),
                    email: "ops@example.com".into(),
                    token: Zeroizing::new("demo-cloud-token".into()),
                    unlocked: None,
                    remote_meta: None,
                    attention: false,
                    ai_quota: Some(sample_quota(37, 200, 47_718)),
                });
                app.switch(sid, Tab::Terminal, window, cx);
                app.session(sid).unwrap().view.read(cx).shared().clone()
            })?;
            pause(cx, 250).await;
            press(cx, "ctrl-l")?;
            pause(cx, 200).await;
            type_line(cx, "echo 'HTTP/1.1 502 Bad Gateway'")?;
            pause(cx, 350).await;
            app.update_in(cx, |app, window, cx| {
                app.toggle_ai(sid, window, cx);
                app.send_ai_prompt(
                    sid,
                    "nginx 报 502 Bad Gateway，先查哪几项？".into(),
                    None,
                    window,
                    cx,
                );
            })?;
            wait(cx, "摆拍云端 AI 流式回复完成", 10, |cx| {
                app.update(cx, |app, _| {
                    let s = app.session(sid)?;
                    (!s.ai.is_streaming() && s.ai.messages.len() >= 2).then_some(())
                })
                .ok()?
            })
            .await?;
            app.update_in(cx, |app, window, cx| {
                app.fill_ai_command(sid, "tail -n 50 /var/log/nginx/error.log", window, cx);
                if !dark {
                    // 浅色抽屉图同时展开右上角的模式切换菜单，和草稿图 2 一一对应
                    app.open_menu(
                        Owner::AiMode(sid),
                        At::Pointer(point(px(910.), px(108.))),
                        window,
                        cx,
                    );
                }
            })?;
            wait(cx, "摆拍命令填进终端", 5, |_| {
                (count(&shared, "error.log") > 0).then_some(())
            })
            .await?;
            drop(mock);
        }
        _ => {}
    }

    pause(cx, 400).await;
    Ok(())
}
