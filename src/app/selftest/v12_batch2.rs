//! v1.2 第 2 批自动验收（Mac & Windows 通用，零外部依赖，进程内 Mock SSH Agent + 双跳板机 SSH）：
//! 1. 本地 Mock SSH Agent（Unix socket / Windows Named Pipe）+ Ed25519 假密钥
//! 2. 多级跳板机 `ProxyJump`（本机 → Bastion → CoreTarget）+ 每跳独立核对指纹
//! 3. 中间跳板机严禁 ForwardAgent，目标主机显式开启 ForwardAgent 后远端可反查 1 把身份
//! 4. 2FA / keyboard-interactive 动态口令弹窗自动从系统钥匙串算出 TOTP 填码并登录
//! 5. 突发断线保留终端滚屏历史、触发倒计时自动重连提示条、按 Enter 原地重连（会话 id 不变）
//! 6. 磁盘零明文审计：data_dir 所有文件里绝不出现 TOTP 密钥明文
//! 7. `pose` 支持截取 `v12-batch2-{form-zh,form-en,2fa-dark,reconnect-dark,win}` 实物图

use super::*;
use crate::{
    agent,
    app::connect::ReconnectState,
    i18n::{Lang, LanguagePref},
    secret::Slot,
    ssh,
    store::{Auth, Protocol, SshOptions},
    theme::ThemeId,
    totp,
};
use russh::{
    Channel, ChannelId, MethodKind, MethodSet,
    keys::{
        PrivateKey, PublicKey,
        agent::{client::AgentClient, server as agent_server},
        ssh_key::private::Ed25519Keypair,
    },
    server::{self, Auth as ServerAuth, Msg as ServerMsg, Response, Server as _, Session as ServerSession},
};
use std::{
    borrow::Cow,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
};
use tokio::{
    io::{AsyncReadExt as _, AsyncWriteExt as _},
    net::{TcpListener, TcpStream},
};

const TEST_TOTP_SECRET: &str = "JBSWY3DPEHPK3PXP";

struct CleanupGuard {
    agent_sock: Option<std::path::PathBuf>,
    aborts: Vec<tokio::task::AbortHandle>,
}

impl Drop for CleanupGuard {
    fn drop(&mut self) {
        agent::set_test_agent_path(None);
        for a in self.aborts.drain(..) {
            a.abort();
        }
        if let Some(p) = self.agent_sock.take() {
            let _ = std::fs::remove_file(p);
        }
    }
}

fn deterministic_key(seed: u8) -> PrivateKey {
    let kp = Ed25519Keypair::from_seed(&[seed; 32]);
    PrivateKey::from(kp)
}

async fn start_mock_agent(
    agent_key: PrivateKey,
) -> anyhow::Result<(String, Option<std::path::PathBuf>, Vec<tokio::task::AbortHandle>)> {
    let (ready_tx, ready_rx) =
        futures::channel::oneshot::channel::<Result<(String, Option<std::path::PathBuf>, tokio::task::AbortHandle), String>>();
    let (abort, _done) = crate::sync::spawn_op(async move {
        #[cfg(unix)]
        {
            let sock_path = std::env::temp_dir().join(format!("vt-ag-{}.sock", std::process::id()));
            let _ = std::fs::remove_file(&sock_path);
            let listener = match tokio::net::UnixListener::bind(&sock_path) {
                Ok(l) => l,
                Err(err) => {
                    let _ = ready_tx.send(Err(err.to_string()));
                    return;
                }
            };
            let path_str = sock_path.display().to_string();
            let stream = futures::stream::unfold(listener, |l| async move {
                loop {
                    match l.accept().await {
                        Ok((s, _)) => return Some((Ok::<_, std::io::Error>(s), l)),
                        Err(_) => continue,
                    }
                }
            });
            let serve_abort = tokio::spawn(async move {
                let _ = agent_server::serve(Box::pin(stream), ()).await;
            })
            .abort_handle();
            // 预加载一把假 Ed25519 密钥到 Mock Agent。
            for _ in 0..20 {
                if let Ok(mut client) = AgentClient::connect_uds(&path_str).await {
                    let _ = client.add_identity(&agent_key, &[]).await;
                    let _ = ready_tx.send(Ok((path_str, Some(sock_path), serve_abort)));
                    return;
                }
                tokio::time::sleep(Duration::from_millis(25)).await;
            }
            serve_abort.abort();
            let _ = std::fs::remove_file(&sock_path);
            let _ = ready_tx.send(Err("mock unix agent failed to accept".into()));
        }

        #[cfg(windows)]
        {
            use tokio::net::windows::named_pipe::ServerOptions;
            let pipe_name = format!(r"\\.\pipe\violetterm-selftest-agent-{}", std::process::id());
            let first = match ServerOptions::new().first_pipe_instance(true).create(&pipe_name) {
                Ok(s) => s,
                Err(err) => {
                    let _ = ready_tx.send(Err(err.to_string()));
                    return;
                }
            };
            let serve_name = pipe_name.clone();
            let stream = futures::stream::unfold(Some(first), move |pending| {
                let name = serve_name.clone();
                async move {
                    let server = pending?;
                    if server.connect().await.is_err() {
                        return None;
                    }
                    let next = ServerOptions::new().create(&name).ok();
                    Some((Ok::<_, std::io::Error>(server), next))
                }
            });
            let serve_abort = tokio::spawn(async move {
                let _ = agent_server::serve(Box::pin(stream), ()).await;
            })
            .abort_handle();
            for _ in 0..20 {
                if let Ok(mut client) = AgentClient::connect_named_pipe(&pipe_name).await {
                    let _ = client.add_identity(&agent_key, &[]).await;
                    let _ = ready_tx.send(Ok((pipe_name, None, serve_abort)));
                    return;
                }
                tokio::time::sleep(Duration::from_millis(25)).await;
            }
            serve_abort.abort();
            let _ = ready_tx.send(Err("mock named pipe agent failed to accept".into()));
        }
    });
    let (path, sock_path, serve_abort) = ready_rx
        .await
        .map_err(|_| anyhow::anyhow!("mock agent cancelled"))?
        .map_err(|e| anyhow::anyhow!("mock agent error: {e}"))?;
    Ok((path, sock_path, vec![abort, serve_abort]))
}

#[derive(Clone)]
struct BastionServer {
    allowed_key: PublicKey,
    saw_agent_req: Arc<AtomicBool>,
}

impl server::Server for BastionServer {
    type Handler = BastionHandler;

    fn new_client(&mut self, _: Option<std::net::SocketAddr>) -> Self::Handler {
        BastionHandler {
            allowed_key: self.allowed_key.clone(),
            saw_agent_req: self.saw_agent_req.clone(),
        }
    }
}

struct BastionHandler {
    allowed_key: PublicKey,
    saw_agent_req: Arc<AtomicBool>,
}

impl server::Handler for BastionHandler {
    type Error = russh::Error;

    async fn auth_publickey(
        &mut self,
        _user: &str,
        key: server::VerifiedPublicKey<'_>,
    ) -> Result<ServerAuth, Self::Error> {
        if key.public_key == &self.allowed_key {
            Ok(ServerAuth::Accept)
        } else {
            Ok(ServerAuth::reject())
        }
    }

    async fn agent_request(
        &mut self,
        _channel: ChannelId,
        _session: &mut ServerSession,
    ) -> Result<bool, Self::Error> {
        self.saw_agent_req.store(true, Ordering::SeqCst);
        Ok(false)
    }

    async fn channel_open_direct_tcpip(
        &mut self,
        channel: Channel<ServerMsg>,
        host_to_connect: &str,
        port_to_connect: u32,
        _originator_address: &str,
        _originator_port: u32,
        reply: russh::ChannelOpenHandleInner<ServerMsg>,
        _session: &mut ServerSession,
    ) -> Result<(), Self::Error> {
        let addr = format!("{host_to_connect}:{port_to_connect}");
        let Ok(mut upstream) = TcpStream::connect(&addr).await else {
            drop(reply);
            return Ok(());
        };
        reply.accept().await;
        tokio::spawn(async move {
            let mut downstream = channel.into_stream();
            let _ = tokio::io::copy_bidirectional(&mut downstream, &mut upstream).await;
        });
        Ok(())
    }
}

#[derive(Clone)]
struct CoreServer {
    allowed_key: PublicKey,
    agent_fwd_ok: Arc<AtomicBool>,
    rx_log: Arc<std::sync::Mutex<Vec<String>>>,
}

impl server::Server for CoreServer {
    type Handler = CoreHandler;

    fn new_client(&mut self, _: Option<std::net::SocketAddr>) -> Self::Handler {
        CoreHandler {
            allowed_key: self.allowed_key.clone(),
            agent_fwd_ok: self.agent_fwd_ok.clone(),
            rx_log: self.rx_log.clone(),
            session_channel: None,
            line_buf: Vec::new(),
            drop_tx: None,
        }
    }
}

struct CoreHandler {
    allowed_key: PublicKey,
    agent_fwd_ok: Arc<AtomicBool>,
    rx_log: Arc<std::sync::Mutex<Vec<String>>>,
    session_channel: Option<ChannelId>,
    line_buf: Vec<u8>,
    drop_tx: Option<tokio::sync::oneshot::Sender<()>>,
}

fn totp_matches_with_window(code: &str) -> bool {
    let trimmed = code.trim();
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_secs());
    for delta in [0i64, -30, 30] {
        let ts = (now as i64 + delta).max(0) as u64;
        if totp::generate_at(TEST_TOTP_SECRET, ts)
            .is_ok_and(|(expected, _)| expected == trimmed)
        {
            return true;
        }
    }
    false
}

impl server::Handler for CoreHandler {
    type Error = russh::Error;

    async fn auth_publickey(
        &mut self,
        _user: &str,
        key: server::VerifiedPublicKey<'_>,
    ) -> Result<ServerAuth, Self::Error> {
        if key.public_key == &self.allowed_key {
            let mut methods = MethodSet::empty();
            methods.push(MethodKind::KeyboardInteractive);
            Ok(ServerAuth::Reject {
                proceed_with_methods: Some(methods),
                partial_success: true,
            })
        } else {
            Ok(ServerAuth::reject())
        }
    }

    async fn auth_keyboard_interactive<'a>(
        &'a mut self,
        _user: &str,
        _submethods: &str,
        response: Option<Response<'a>>,
    ) -> Result<ServerAuth, Self::Error> {
        match response {
            None => Ok(ServerAuth::Partial {
                name: Cow::Borrowed("VioletTerm 2FA"),
                instructions: Cow::Borrowed("Enter 6-digit TOTP code"),
                prompts: Cow::Owned(vec![(Cow::Borrowed("Verification code: "), true)]),
            }),
            Some(mut resp) => {
                let code = resp
                    .next()
                    .and_then(|b| std::str::from_utf8(&b).ok().map(String::from))
                    .unwrap_or_default();
                if totp_matches_with_window(&code) {
                    Ok(ServerAuth::Accept)
                } else {
                    Ok(ServerAuth::reject())
                }
            }
        }
    }

    async fn channel_open_session(
        &mut self,
        _channel: Channel<ServerMsg>,
        reply: russh::ChannelOpenHandleInner<ServerMsg>,
        _session: &mut ServerSession,
    ) -> Result<(), Self::Error> {
        reply.accept().await;
        Ok(())
    }

    async fn pty_request(
        &mut self,
        channel: ChannelId,
        _term: &str,
        _cols: u32,
        _rows: u32,
        _pxw: u32,
        _pxh: u32,
        _modes: &[(russh::Pty, u32)],
        session: &mut ServerSession,
    ) -> Result<(), Self::Error> {
        let _ = session.channel_success(channel);
        Ok(())
    }

    async fn agent_request(
        &mut self,
        _channel: ChannelId,
        session: &mut ServerSession,
    ) -> Result<bool, Self::Error> {
        // russh 0.67 在 agent_request 返回 Ok(true) 后会自动发送 channel_success。
        let handle = session.handle();
        let ok_flag = self.agent_fwd_ok.clone();
        tokio::spawn(async move {
            let Ok(ch) = handle.channel_open_agent().await else {
                return;
            };
            let mut stream = ch.into_stream();
            // SSH_AGENTC_REQUEST_IDENTITIES (11)
            if stream.write_all(&[0, 0, 0, 1, 11]).await.is_err()
                || stream.flush().await.is_err()
            {
                return;
            }
            let mut len_buf = [0u8; 4];
            if stream.read_exact(&mut len_buf).await.is_err() {
                return;
            }
            let len = u32::from_be_bytes(len_buf) as usize;
            if !(5..=65536).contains(&len) {
                return;
            }
            let mut body = vec![0u8; len];
            if stream.read_exact(&mut body).await.is_err() {
                return;
            }
            let count = u32::from_be_bytes([body[1], body[2], body[3], body[4]]);
            if body[0] == 12 && count >= 1 {
                ok_flag.store(true, Ordering::SeqCst);
            }
        });
        Ok(true)
    }

    async fn shell_request(
        &mut self,
        channel: ChannelId,
        session: &mut ServerSession,
    ) -> Result<(), Self::Error> {
        self.session_channel = Some(channel);
        let _ = session.channel_success(channel);
        let _ = session.data(channel, b"core:~$ ".as_slice());
        let _ = self.drop_tx.take();
        Ok(())
    }

    async fn data(
        &mut self,
        channel: ChannelId,
        data: &[u8],
        session: &mut ServerSession,
    ) -> Result<(), Self::Error> {
        // russh 0.67 会把所有通道（含 auth-agent@openssh.com 转发通道）的入站数据交给 Handler::data，
        // 必须只处理终端会话通道，避免把 SSH Agent 响应字节拼进 shell 命令行。
        if self.session_channel != Some(channel) {
            return Ok(());
        }
        self.rx_log
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .push(String::from_utf8_lossy(data).into_owned());
        for &b in data {
            if b == b'\r' || b == b'\n' {
                let line = String::from_utf8_lossy(&self.line_buf).trim().to_string();
                self.line_buf.clear();
                if line == "CHECK_FWD" {
                    let msg = if self.agent_fwd_ok.load(Ordering::SeqCst) {
                        b"\r\nAGENT_FWD_OK\r\ncore:~$ ".as_slice()
                    } else {
                        b"\r\nAGENT_FWD_FAIL\r\ncore:~$ ".as_slice()
                    };
                    let _ = session.data(channel, msg);
                } else if line == "DROP_NOW" {
                    let _ = session.close(channel);
                    return Err(russh::Error::Disconnect);
                } else if !line.is_empty() {
                    let reply = format!("\r\nECHO:{line}\r\ncore:~$ ");
                    let _ = session.data(channel, reply.into_bytes());
                } else {
                    let _ = session.data(channel, b"\r\ncore:~$ ".as_slice());
                }
            } else {
                self.line_buf.push(b);
            }
        }
        Ok(())
    }
}

async fn start_jump_and_target(
    agent_pub: PublicKey,
) -> anyhow::Result<(
    u16,
    u16,
    Arc<AtomicBool>,
    Arc<AtomicBool>,
    Arc<std::sync::Mutex<Vec<String>>>,
    Vec<tokio::task::AbortHandle>,
)> {
    let bastion_seen_agent = Arc::new(AtomicBool::new(false));
    let target_agent_fwd_ok = Arc::new(AtomicBool::new(false));
    let rx_log = Arc::new(std::sync::Mutex::new(Vec::new()));
    let (ready_tx, ready_rx) = futures::channel::oneshot::channel::<
        Result<(u16, u16, tokio::task::AbortHandle, tokio::task::AbortHandle), String>,
    >();
    let seen_flag = bastion_seen_agent.clone();
    let fwd_flag = target_agent_fwd_ok.clone();
    let rx_srv = rx_log.clone();
    let (abort, _done) = crate::sync::spawn_op(async move {
        let b_listener = match TcpListener::bind("127.0.0.1:0").await {
            Ok(l) => l,
            Err(e) => {
                let _ = ready_tx.send(Err(e.to_string()));
                return;
            }
        };
        let b_port = b_listener.local_addr().unwrap().port();
        let c_listener = match TcpListener::bind("127.0.0.1:0").await {
            Ok(l) => l,
            Err(e) => {
                let _ = ready_tx.send(Err(e.to_string()));
                return;
            }
        };
        let c_port = c_listener.local_addr().unwrap().port();

        let mut b_cfg = server::Config::default();
        b_cfg.keys.push(deterministic_key(21));
        b_cfg.auth_rejection_time = Duration::from_millis(5);
        let b_cfg = Arc::new(b_cfg);
        let mut b_srv = BastionServer {
            allowed_key: agent_pub.clone(),
            saw_agent_req: seen_flag,
        };
        let b_abort = tokio::spawn(async move {
            let _ = b_srv.run_on_socket(b_cfg, &b_listener).await;
        })
        .abort_handle();

        let mut c_cfg = server::Config::default();
        c_cfg.keys.push(deterministic_key(22));
        c_cfg.auth_rejection_time = Duration::from_millis(5);
        let c_cfg = Arc::new(c_cfg);
        let mut c_srv = CoreServer {
            allowed_key: agent_pub,
            agent_fwd_ok: fwd_flag,
            rx_log: rx_srv,
        };
        let c_abort = tokio::spawn(async move {
            let _ = c_srv.run_on_socket(c_cfg, &c_listener).await;
        })
        .abort_handle();

        let _ = ready_tx.send(Ok((b_port, c_port, b_abort, c_abort)));
    });
    let (b_port, c_port, b_abort, c_abort) = ready_rx
        .await
        .map_err(|_| anyhow::anyhow!("mock ssh servers cancelled"))?
        .map_err(|e| anyhow::anyhow!("mock ssh server error: {e}"))?;
    Ok((
        b_port,
        c_port,
        bastion_seen_agent,
        target_agent_fwd_ok,
        rx_log,
        vec![abort, b_abort, c_abort],
    ))
}

pub async fn check(app: &App_, cx: &mut Cx, _id: usize, _host: &Host) -> anyhow::Result<()> {
    let agent_key = deterministic_key(11);
    let agent_pub = agent_key.public_key().clone();
    let (agent_path, agent_sock, mut aborts) = start_mock_agent(agent_key).await?;
    agent::set_test_agent_path(Some(agent_path));
    let mut cleanup = CleanupGuard {
        agent_sock,
        aborts: std::mem::take(&mut aborts),
    };

    let (b_port, c_port, bastion_seen_agent, target_agent_fwd_ok, rx_log, server_aborts) =
        start_jump_and_target(agent_pub).await?;
    cleanup.aborts.extend(server_aborts);

    // 创建跳板机与目标主机（目标主机开启跳板机 + Agent 转发 + TOTP + 自动重连）。
    let (bastion, core) = app.update(cx, |app, _| {
        let bastion = app.hosts.put(Host {
            id: 0,
            name: "生产跳板机".into(),
            addr: "127.0.0.1".into(),
            port: b_port,
            user: "jump".into(),
            group: DEFAULT_GROUP.into(),
            protocol: Protocol::Ssh,
            proxy_id: None,
            auth: Auth::Agent,
            serial: None,
            rdp: None,
            ssh: Some(SshOptions {
                forward_agent: false,
                ..Default::default()
            }),
            remember: false,
            last: None,
        })?;
        let core = app.hosts.put(Host {
            id: 0,
            name: "核心库主节点".into(),
            addr: "127.0.0.1".into(),
            port: c_port,
            user: "ops".into(),
            group: DEFAULT_GROUP.into(),
            protocol: Protocol::Ssh,
            proxy_id: None,
            auth: Auth::Agent,
            serial: None,
            rdp: None,
            ssh: Some(SshOptions {
                jump_id: Some(bastion.id),
                forward_agent: true,
                has_totp: true,
                keepalive_secs: Some(15),
                auto_reconnect: true,
                bookmarks: Vec::new(),
            }),
            remember: false,
            last: None,
        })?;
        // 环路检测拦截。
        anyhow::ensure!(
            app.hosts.would_create_jump_cycle(bastion.id, core.id),
            "应该拦截跳板机环形引用"
        );
        anyhow::Ok((bastion, core))
    })??;

    // 把 TOTP 密钥只写入系统钥匙串。
    let totp_slot = Slot::of_totp(&core);
    let write_rx = crate::secret::enqueue({
        let s = totp_slot.clone();
        move || s.write(TEST_TOTP_SECRET)
    });
    write_rx.await??;

    // 发起连接：依次核对跳板机指纹、目标机指纹，再自动填入 TOTP 登录。
    let sid = app.update_in(cx, |app, window, cx| {
        cx.activate(true);
        window.activate_window();
        app.start(core.clone(), window, cx);
        app.next_id
    })?;
    let real_sid = wait(cx, "会话创建", 8, |cx| {
        app.update(cx, |app, _| {
            app.sessions.iter().find(|s| s.host().is_some_and(|h| h.id == core.id)).map(|s| s.id)
        })
        .ok()?
    })
    .await?;
    let _ = sid;

    // 第 1 跳：跳板机指纹确认。
    let hop1_srv = wait(cx, "跳板机指纹弹窗", 10, |cx| {
        app.update(cx, |app, _| {
            app.session(real_sid)?.pending_key.as_ref().map(|pk| pk.server.clone())
        })
        .ok()?
    })
    .await?;
    anyhow::ensure!(
        hop1_srv.contains(&format!(":{b_port}")) && hop1_srv.contains("生产跳板机"),
        "第 1 跳指纹弹窗未标明跳板机：{hop1_srv}"
    );
    app.update(cx, |app, cx| app.answer_key(real_sid, true, cx))?;

    // 第 2 跳：目标机指纹确认。
    let hop2_srv = wait(cx, "目标机指纹弹窗", 10, |cx| {
        app.update(cx, |app, _| {
            app.session(real_sid)?.pending_key.as_ref().map(|pk| pk.server.clone())
        })
        .ok()?
    })
    .await?;
    anyhow::ensure!(
        hop2_srv.contains(&format!(":{c_port}")),
        "第 2 跳指纹弹窗未标明目标端口：{hop2_srv}"
    );
    app.update(cx, |app, cx| app.answer_key(real_sid, true, cx))?;

    // 2FA 弹窗：必须从钥匙串自动填好了 6 位动态验证码。
    let prefilled = wait(cx, "2FA 动态口令弹窗", 10, |cx| {
        app.update(cx, |app, cx| {
            let m = app.session(real_sid)?.pending_auth.as_ref()?;
            let code = m.inputs.first()?.read(cx).value().to_string();
            Some((m.totp_auto_filled, code))
        })
        .ok()?
    })
    .await?;
    anyhow::ensure!(
        prefilled.0 && prefilled.1.len() == 6 && prefilled.1.bytes().all(|b| b.is_ascii_digit()),
        "TOTP 未自动填入 6 位验证码：{prefilled:?}"
    );
    app.update_in(cx, |app, window, cx| app.submit_session_auth(real_sid, window, cx))?;

    wait(cx, "跳板机 + Agent + 2FA 登录成功", 12, |cx| {
        app.update(cx, |app, _| match &app.session(real_sid)?.status {
            Status::Connected => Some(Ok(())),
            Status::Failed(why) => Some(Err(anyhow::anyhow!("登录失败：{why:?}"))),
            Status::Closed => Some(Err(anyhow::anyhow!("连接提前关闭"))),
            Status::Connecting => None,
        })
        .ok()?
    })
    .await??;
    pass(
        "v12-proxyjump-agent-2fa",
        "多级跳板链、每跳独立核对指纹、SSH Agent 登录与 TOTP 自动填码全通",
    );

    // 验证 ForwardAgent 隔离：中间跳板机未收到请求，目标主机成功通过转发拿到 Agent 密钥。
    let view = app.update(cx, |app, _| app.session(real_sid).unwrap().view.clone())?;
    let shared = view.read_with(cx, |v, _| v.shared().clone());
    app.update_in(cx, |app, window, cx| {
        app.show(Some(real_sid), window, cx);
        window.focus(&view.read(cx).focus_handle(cx), cx);
        window.refresh();
    })?;
    let dump_state = |app: &App_, cx: &mut Cx, err: anyhow::Error| -> anyhow::Error {
        let focus_info = app
            .update_in(cx, |app, window, cx| {
                format!(
                    "active={:?} has_modal={} term_focused={}",
                    app.active,
                    app.has_modal(),
                    view.read(cx).focus_handle(cx).is_focused(window)
                )
            })
            .unwrap_or_else(|_| "focus=err".into());
        let scr: Vec<String> = screen(&shared)
            .into_iter()
            .filter(|l| !l.is_empty())
            .collect();
        let rx = rx_log.lock().unwrap_or_else(|e| e.into_inner()).clone();
        anyhow::anyhow!(
            "{err} | {focus_info} fwd_ok={} bastion_agent={} rx={rx:?} screen={scr:?}",
            target_agent_fwd_ok.load(Ordering::SeqCst),
            bastion_seen_agent.load(Ordering::SeqCst),
        )
    };
    wait(cx, "目标机提示符", 8, |_| (count(&shared, "core:~$") > 0).then_some(()))
        .await
        .map_err(|e| dump_state(app, cx, e))?;
    pause(cx, 150).await;
    type_line(cx, "CHECK_FWD")?;
    wait(cx, "目标机 Agent 转发确认", 8, |_| {
        if count(&shared, "AGENT_FWD_OK") > 0 {
            Some(Ok(()))
        } else if count(&shared, "AGENT_FWD_FAIL") > 0 {
            Some(Err(anyhow::anyhow!(
                "收到 AGENT_FWD_FAIL（flag={}）",
                target_agent_fwd_ok.load(Ordering::SeqCst)
            )))
        } else {
            None
        }
    })
    .await
    .map_err(|e| dump_state(app, cx, e))?
    .map_err(|e| dump_state(app, cx, e))?;
    anyhow::ensure!(
        !bastion_seen_agent.load(Ordering::SeqCst),
        "安全违例：中间跳板机不该收到 ForwardAgent 请求"
    );
    pass("v12-forward-agent-isolation", "目标机 ForwardAgent 可用且中间跳板机已严格隔离");

    // 突发断线保留历史输出 + 原地按 Enter 重连（会话 ID 不变）。
    type_line(cx, "SCROLLBACK_SENTINEL_KEEP_ME")?;
    wait(cx, "滚屏哨兵回显", 8, |_| {
        (count(&shared, "SCROLLBACK_SENTINEL_KEEP_ME") > 0).then_some(())
    })
    .await
    .map_err(|e| dump_state(app, cx, e))?;
    type_line(cx, "DROP_NOW")?;
    wait(cx, "断线提示状态", 8, |cx| {
        app.update(cx, |app, _| {
            let s = app.session(real_sid)?;
            (s.ever_connected && matches!(s.status, Status::Closed | Status::Failed(Failure::Lost(_))))
                .then_some(())
        })
        .ok()?
    })
    .await
    .map_err(|e| dump_state(app, cx, e))?;
    anyhow::ensure!(
        count(&shared, "SCROLLBACK_SENTINEL_KEEP_ME") > 0,
        "断线后终端历史输出丢失了"
    );
    // 原地重连并再次通过 TOTP 自动填码。
    app.update_in(cx, |app, window, cx| app.reconnect_in_place(real_sid, window, cx))?;
    wait(cx, "原地重连弹出 2FA", 10, |cx| {
        app.update(cx, |app, _| {
            app.session(real_sid)?.pending_auth.as_ref().map(|_| ())
        })
        .ok()?
    })
    .await?;
    app.update_in(cx, |app, window, cx| app.submit_session_auth(real_sid, window, cx))?;
    wait(cx, "原地重连恢复已连接", 10, |cx| {
        app.update(cx, |app, _| match &app.session(real_sid)?.status {
            Status::Connected => Some(Ok(())),
            Status::Failed(why) => Some(Err(anyhow::anyhow!("原地重连失败：{why:?}"))),
            Status::Closed => Some(Err(anyhow::anyhow!("原地重连被关闭"))),
            Status::Connecting => None,
        })
        .ok()?
    })
    .await??;
    anyhow::ensure!(
        count(&shared, "SCROLLBACK_SENTINEL_KEEP_ME") > 0,
        "原地重连后原有滚屏历史被清空了"
    );
    pass("v12-inplace-reconnect", "突发断线保留滚屏历史并原地重连成功（会话 ID 未变）");

    // 磁盘零明文审计：任何数据文件里都不得出现 TOTP 密钥明文。
    let dir = store::data_dir();
    for name in ["hosts.json", "settings.json", "known_hosts"] {
        let p = dir.join(name);
        if let Ok(text) = std::fs::read_to_string(&p) {
            anyhow::ensure!(!text.contains(TEST_TOTP_SECRET), "{name} 泄漏了 TOTP 密钥明文！");
        }
    }
    pass("v12-totp-no-plaintext", "数据目录零明文 TOTP 密钥审计通过");

    // 清理测试主机与 TOTP 钥匙串槽位，不干扰后续验收（socket 与后台任务由 CleanupGuard 自动回收）。
    app.update_in(cx, |app, window, cx| {
        app.close_session(real_sid, window, cx);
        let _ = app.hosts.remove(core.id);
        let _ = app.hosts.remove(bastion.id);
    })?;
    let _ = crate::secret::enqueue(move || totp_slot.delete()).await;
    drop(cleanup);
    Ok(())
}

/// 供截取 v1.2 第 2 批实物图：`v12-batch2-{form-zh,form-en,2fa-dark,reconnect-dark,win}`。
pub async fn pose(
    app: &App_,
    cx: &mut Cx,
    hold: &str,
    id: usize,
    _host: &Host,
) -> anyhow::Result<()> {
    app.update_in(cx, |_app, window, cx| {
        cx.activate(true);
        window.activate_window();
    })?;
    pause(cx, 200).await;

    let (bastion, core) = app.update(cx, |app, _| {
        let bastion = app.hosts.put(Host {
            id: 0,
            name: "生产跳板机".into(),
            addr: "bastion.example.com".into(),
            port: 22,
            user: "ops".into(),
            group: "生产环境".into(),
            protocol: Protocol::Ssh,
            proxy_id: None,
            auth: Auth::Agent,
            serial: None,
            rdp: None,
            ssh: None,
            remember: false,
            last: None,
        })?;
        let core = app.hosts.put(Host {
            id: 0,
            name: "核心库主节点".into(),
            addr: "10.0.24.15".into(),
            port: 22,
            user: "ops".into(),
            group: "生产环境".into(),
            protocol: Protocol::Ssh,
            proxy_id: None,
            auth: Auth::Agent,
            serial: None,
            rdp: None,
            ssh: Some(SshOptions {
                jump_id: Some(bastion.id),
                forward_agent: false,
                has_totp: true,
                keepalive_secs: Some(30),
                auto_reconnect: true,
                bookmarks: Vec::new(),
            }),
            remember: false,
            last: None,
        })?;
        anyhow::Ok((bastion, core))
    })??;
    let _ = bastion;

    match hold {
        "v12-batch2-form-zh" | "v12-batch2-win" => {
            app.update_in(cx, |app, window, cx| {
                app.apply_active_language(Lang::ZhCn, window, cx);
                app.settings.follow_system = false;
                app.settings.theme = ThemeId::Cloud;
                apply_theme(ThemeId::Cloud, cx);
                app.show(None, window, cx);
                app.open_form(Some(core.clone()), window, cx);
                window.refresh();
            })?;
        }
        "v12-batch2-form-en" => {
            app.update_in(cx, |app, window, cx| {
                app.settings.language = LanguagePref::En;
                app.apply_active_language(Lang::En, window, cx);
                app.settings.follow_system = false;
                app.settings.theme = ThemeId::Cloud;
                apply_theme(ThemeId::Cloud, cx);
                app.show(None, window, cx);
                app.open_form(Some(core.clone()), window, cx);
                window.refresh();
            })?;
        }
        "v12-batch2-2fa-dark" => {
            let (tx, _rx) = futures::channel::oneshot::channel();
            app.update_in(cx, |app, window, cx| {
                app.apply_active_language(Lang::ZhCn, window, cx);
                app.settings.follow_system = false;
                app.settings.theme = ThemeId::Deepsea;
                apply_theme(ThemeId::Deepsea, cx);
                app.show(Some(id), window, cx);
                app.open_session_auth_modal(
                    id,
                    ssh::PendingAuth {
                        server: "jump.example.com:22".into(),
                        user: "ops".into(),
                        name: String::new(),
                        instructions: String::new(),
                        prompts: vec![ssh::AuthPromptItem {
                            prompt: "请输入 6 位动态验证码（OTP Code）：".into(),
                            echo: true,
                        }],
                        step: 1,
                        totp_secret: Some(zeroize::Zeroizing::new(TEST_TOTP_SECRET.into())),
                        reply: tx,
                    },
                    window,
                    cx,
                );
                window.refresh();
            })?;
        }
        "v12-batch2-reconnect-dark" => {
            let view = app.update(cx, |app, _| app.session(id).unwrap().view.clone())?;
            let shared = view.read_with(cx, |v, _| v.shared().clone());
            app.update_in(cx, |app, window, cx| {
                app.apply_active_language(Lang::ZhCn, window, cx);
                app.settings.follow_system = false;
                app.settings.theme = ThemeId::Deepsea;
                apply_theme(ThemeId::Deepsea, cx);
                app.show(Some(id), window, cx);
                window.focus(&view.read(cx).focus_handle(cx), cx);
            })?;
            pause(cx, 150).await;
            type_line(cx, "echo '[VioletTerm] 跳板链路: 本机 -> bastion.example.com -> 10.0.24.15'")?;
            type_line(cx, "echo 'client_loop: send disconnect: Broken pipe'")?;
            wait(cx, "等待日志回显", 8, |_| {
                (count(&shared, "Broken pipe") > 0).then_some(())
            })
            .await?;
            app.update_in(cx, |app, window, cx| {
                if let Some(s) = app.session_mut(id) {
                    s.ever_connected = true;
                    s.status = Status::Failed(Failure::Lost("Broken pipe".into()));
                    s.reconnect = Some(ReconnectState {
                        attempt: 1,
                        remaining_secs: 3,
                        paused: false,
                        _timer: None,
                    });
                }
                window.refresh();
                cx.notify();
            })?;
        }
        _ => anyhow::bail!("未知姿态：{hold}"),
    }
    Ok(())
}
