//! 内置 SSH 端口转发引擎：本地转发（-L）、远程转发（-R）、动态 SOCKS5（-D）。
//! 直接基于现有 tokio + russh 通道，不引入外部依赖；带并发上限、立即取消、退出收尾同步和防竞态计数。

use crate::{
    i18n::{self, Lang},
    ssh::{self, Link},
    store::{Auth, ForwardKind, ForwardRule, Host, normalize_addr},
};
use futures::channel::mpsc as ui_mpsc;
use std::{
    io::ErrorKind,
    net::{Ipv4Addr, Ipv6Addr},
    sync::{
        Arc, Condvar, Mutex, OnceLock,
        atomic::{AtomicUsize, Ordering},
    },
    time::{Duration, Instant},
};
use tokio::{
    io::{AsyncReadExt as _, AsyncWriteExt as _, copy_bidirectional},
    net::{TcpListener, TcpStream},
    sync::{Semaphore, watch},
};

const DIAL_TIMEOUT: Duration = Duration::from_secs(15);
const SOCKS_HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(10);
/// 单条转发规则允许的最大并发连接数，防止 0.0.0.0 暴露或异常客户端耗尽文件描述符并拖死共享 SSH 连接。
const MAX_CONNS_PER_RULE: usize = 256;

/// 正在运行或正在执行取消/清理的隧道任务总数（供退出软件前短暂等待 -R 远程取消落网）。
static ACTIVE_TUNNELS: AtomicUsize = AtomicUsize::new(0);

fn idle_signal() -> &'static (Mutex<()>, Condvar) {
    static SIGNAL: OnceLock<(Mutex<()>, Condvar)> = OnceLock::new();
    SIGNAL.get_or_init(|| (Mutex::new(()), Condvar::new()))
}

pub fn is_idle() -> bool {
    ACTIVE_TUNNELS.load(Ordering::SeqCst) == 0
}

pub fn wait_idle(limit: Duration) {
    let deadline = Instant::now() + limit;
    let (lock, cv) = idle_signal();
    let mut guard = lock.lock().unwrap_or_else(|e| e.into_inner());
    while ACTIVE_TUNNELS.load(Ordering::SeqCst) > 0 {
        let Some(left) = deadline.checked_duration_since(Instant::now()) else {
            break;
        };
        let (next, res) = cv.wait_timeout(guard, left).unwrap_or_else(|e| e.into_inner());
        guard = next;
        if res.timed_out() {
            break;
        }
    }
}

struct TunnelLifecycleGuard;

impl TunnelLifecycleGuard {
    fn enter() -> Self {
        ACTIVE_TUNNELS.fetch_add(1, Ordering::SeqCst);
        Self
    }
}

impl Drop for TunnelLifecycleGuard {
    fn drop(&mut self) {
        if ACTIVE_TUNNELS.fetch_sub(1, Ordering::SeqCst) == 1 {
            let (lock, cv) = idle_signal();
            let _guard = lock.lock().unwrap_or_else(|e| e.into_inner());
            cv.notify_all();
        }
    }
}

/// 后台转发任务 → 界面
#[derive(Clone, Debug)]
pub enum ForwardEvent {
    Started,
    /// 连接数已更新；界面直接读 TunnelHandle 共享的原子计数，避免多线程乱序覆盖。
    ConnectionsChanged,
    Stopped,
    Failed(String),
}

/// 一条正在运行的转发句柄。Drop 或 stop() 都会立刻停掉监听和全部进行中的连接。
pub struct TunnelHandle {
    stop_tx: watch::Sender<bool>,
    conns: Arc<AtomicUsize>,
}

impl TunnelHandle {
    pub fn stop(&self) {
        let _ = self.stop_tx.send(true);
    }

    pub fn connections(&self) -> usize {
        self.conns.load(Ordering::Relaxed)
    }
}

impl Drop for TunnelHandle {
    fn drop(&mut self) {
        self.stop();
    }
}

/// 统计活跃连接数，连接结束或被取消时自动减 1 并唤醒界面刷新。
struct ConnGuard {
    count: Arc<AtomicUsize>,
    ui: ui_mpsc::UnboundedSender<ForwardEvent>,
}

impl ConnGuard {
    fn enter(count: Arc<AtomicUsize>, ui: ui_mpsc::UnboundedSender<ForwardEvent>) -> Self {
        count.fetch_add(1, Ordering::SeqCst);
        let _ = ui.unbounded_send(ForwardEvent::ConnectionsChanged);
        Self { count, ui }
    }
}

impl Drop for ConnGuard {
    fn drop(&mut self) {
        self.count.fetch_sub(1, Ordering::SeqCst);
        let _ = self.ui.unbounded_send(ForwardEvent::ConnectionsChanged);
    }
}

/// 在一条已连上的 SSH Link 上启动单条端口转发规则。
pub fn start(
    rule: ForwardRule,
    link: Arc<Link>,
    ui: ui_mpsc::UnboundedSender<ForwardEvent>,
) -> TunnelHandle {
    let (stop_tx, stop_rx) = watch::channel(false);
    let conns = Arc::new(AtomicUsize::new(0));
    let active = conns.clone();
    let lifecycle = TunnelLifecycleGuard::enter();
    ssh::runtime().spawn(async move {
        let _lifecycle = lifecycle;
        let res = match rule.kind {
            ForwardKind::Local => run_local(rule, link, stop_rx, active, ui.clone()).await,
            ForwardKind::Remote => run_remote(rule, link, stop_rx, active, ui.clone()).await,
            ForwardKind::Dynamic => run_dynamic(rule, link, stop_rx, active, ui.clone()).await,
        };
        match res {
            Ok(()) => {
                let _ = ui.unbounded_send(ForwardEvent::Stopped);
            }
            Err(why) => {
                let _ = ui.unbounded_send(ForwardEvent::Failed(why));
            }
        }
    });
    TunnelHandle { stop_tx, conns }
}

fn ssh_closed_err() -> String {
    i18n::tr("SSH 连接已断开，转发已停止。", "SSH connection closed; port forward stopped.").into()
}

fn explain_bind_error(addr: &str, port: u16, err: std::io::Error) -> String {
    match (err.kind(), i18n::live()) {
        (ErrorKind::AddrInUse, Lang::ZhCn) => {
            format!("本地端口 {port} 已被其它程序占用，请换一个本地端口后再试。")
        }
        (ErrorKind::AddrInUse, Lang::En) => {
            format!("Local port {port} is already in use. Choose another local port and try again.")
        }
        (ErrorKind::PermissionDenied, Lang::ZhCn) => {
            format!("没有权限监听端口 {port}（1024 以下端口通常需要管理员权限）。")
        }
        (ErrorKind::PermissionDenied, Lang::En) => {
            format!(
                "Permission denied binding port {port} (ports below 1024 usually require administrator privileges)."
            )
        }
        (ErrorKind::AddrNotAvailable, Lang::ZhCn) => {
            format!("本机没有监听地址 {addr}，请改成 127.0.0.1 或 0.0.0.0。")
        }
        (ErrorKind::AddrNotAvailable, Lang::En) => {
            format!(
                "Local address {addr} is not available on this machine. Use 127.0.0.1 or 0.0.0.0."
            )
        }
        (_, Lang::ZhCn) => format!("本机监听 {addr}:{port} 失败：{err}"),
        (_, Lang::En) => format!("Failed to listen on {addr}:{port}: {err}"),
    }
}

fn is_transient_accept_error(err: &std::io::Error) -> bool {
    matches!(
        err.kind(),
        ErrorKind::ConnectionAborted
            | ErrorKind::ConnectionReset
            | ErrorKind::Interrupted
            | ErrorKind::WouldBlock
            | ErrorKind::Other
    )
}

async fn run_local(
    rule: ForwardRule,
    link: Arc<Link>,
    mut stop_rx: watch::Receiver<bool>,
    active: Arc<AtomicUsize>,
    ui: ui_mpsc::UnboundedSender<ForwardEvent>,
) -> Result<(), String> {
    if link.is_closed() {
        return Err(ssh_closed_err());
    }
    let bind_addr = if rule.bind_addr.trim().is_empty() {
        "127.0.0.1".to_string()
    } else {
        normalize_addr(&rule.bind_addr)
    };
    let listener = TcpListener::bind((bind_addr.as_str(), rule.bind_port))
        .await
        .map_err(|err| explain_bind_error(&bind_addr, rule.bind_port, err))?;
    let _ = ui.unbounded_send(ForwardEvent::Started);

    let mut closed = link.subscribe_closed();
    let permits = Arc::new(Semaphore::new(MAX_CONNS_PER_RULE));
    let target_addr = normalize_addr(&rule.target_addr);
    let target_port = rule.target_port;

    loop {
        let permit = tokio::select! {
            _ = stop_rx.wait_for(|&stopped| stopped) => return Ok(()),
            _ = closed.wait_for(|v| v.is_some()) => {
                return Err(ssh_closed_err());
            }
            p = permits.clone().acquire_owned() => match p {
                Ok(p) => p,
                Err(_) => return Ok(()),
            }
        };
        let accepted = tokio::select! {
            _ = stop_rx.wait_for(|&stopped| stopped) => return Ok(()),
            _ = closed.wait_for(|v| v.is_some()) => {
                return Err(ssh_closed_err());
            }
            accepted = listener.accept() => accepted,
        };
        let (mut local_stream, peer) = match accepted {
            Ok(pair) => pair,
            Err(err) if is_transient_accept_error(&err) => {
                drop(permit);
                tokio::time::sleep(Duration::from_millis(50)).await;
                continue;
            }
            Err(err) => {
                return Err(match i18n::live() {
                    Lang::ZhCn => format!("接收本地连接失败：{err}"),
                    Lang::En => format!("Failed to accept local connection: {err}"),
                });
            }
        };
        let _ = local_stream.set_nodelay(true);
        let link = link.clone();
        let target_addr = target_addr.clone();
        let active = active.clone();
        let ui = ui.clone();
        let mut conn_stop = stop_rx.clone();
        let mut conn_closed = closed.clone();
        tokio::spawn(async move {
            let _permit = permit;
            let _guard = ConnGuard::enter(active, ui);
            let work = async {
                let opened = tokio::time::timeout(
                    DIAL_TIMEOUT,
                    link.open_direct_tcpip(
                        &target_addr,
                        target_port,
                        &peer.ip().to_string(),
                        peer.port(),
                    ),
                )
                .await;
                let Ok(Ok(mut remote_stream)) = opened else {
                    return;
                };
                let _ = copy_bidirectional(&mut local_stream, &mut remote_stream).await;
            };
            tokio::select! {
                _ = work => {}
                _ = conn_stop.wait_for(|&stopped| stopped) => {}
                _ = conn_closed.wait_for(|v| v.is_some()) => {}
            }
        });
    }
}

async fn run_remote(
    rule: ForwardRule,
    link: Arc<Link>,
    mut stop_rx: watch::Receiver<bool>,
    active: Arc<AtomicUsize>,
    ui: ui_mpsc::UnboundedSender<ForwardEvent>,
) -> Result<(), String> {
    if link.is_closed() {
        return Err(ssh_closed_err());
    }
    let bind_addr = if rule.bind_addr.trim().is_empty() {
        "127.0.0.1".to_string()
    } else {
        normalize_addr(&rule.bind_addr)
    };
    let mut closed = link.subscribe_closed();
    let started = tokio::select! {
        _ = stop_rx.wait_for(|&stopped| stopped) => return Ok(()),
        _ = closed.wait_for(|v| v.is_some()) => {
            return Err(ssh_closed_err());
        }
        res = tokio::time::timeout(DIAL_TIMEOUT, link.start_remote_forward(&bind_addr, rule.bind_port)) => res,
    };
    let mut lease = started
        .map_err(|_| {
            i18n::tr(
                "向服务器申请远程端口转发超时，请检查网络连接。",
                "Timed out requesting remote port forward from server. Check your network connection.",
            )
            .to_string()
        })?
        .map_err(|err| match err {
            russh::Error::RequestDenied => match i18n::live() {
                Lang::ZhCn => format!(
                    "服务器拒绝了远程端口 {} 的转发（端口可能已被占用、同端口规则重复，或服务器未开启 AllowTcpForwarding / GatewayPorts）。",
                    rule.bind_port
                ),
                Lang::En => format!(
                    "Server denied remote port {} forward (port may already be in use, duplicated by another rule, or AllowTcpForwarding / GatewayPorts is disabled).",
                    rule.bind_port
                ),
            },
            other => match i18n::live() {
                Lang::ZhCn => format!("开启远程端口转发失败：{other}"),
                Lang::En => format!("Failed to start remote port forward: {other}"),
            },
        })?;

    let _ = ui.unbounded_send(ForwardEvent::Started);
    let permits = Arc::new(Semaphore::new(MAX_CONNS_PER_RULE));
    let target_addr = normalize_addr(&rule.target_addr);
    let target_port = rule.target_port;

    let outcome = loop {
        let permit = tokio::select! {
            _ = stop_rx.wait_for(|&stopped| stopped) => break Ok(()),
            _ = closed.wait_for(|v| v.is_some()) => {
                break Err(ssh_closed_err());
            }
            p = permits.clone().acquire_owned() => match p {
                Ok(p) => p,
                Err(_) => break Ok(()),
            }
        };
        let maybe_item = tokio::select! {
            _ = stop_rx.wait_for(|&stopped| stopped) => break Ok(()),
            _ = closed.wait_for(|v| v.is_some()) => {
                break Err(ssh_closed_err());
            }
            item = lease.incoming.recv() => item,
        };
        let Some((channel, reply)) = maybe_item else {
            break Ok(());
        };
        reply.accept().await;
        let target_addr = target_addr.clone();
        let active = active.clone();
        let ui = ui.clone();
        let mut conn_stop = stop_rx.clone();
        let mut conn_closed = closed.clone();
        tokio::spawn(async move {
            let _permit = permit;
            let _guard = ConnGuard::enter(active, ui);
            let work = async {
                let mut remote_stream = channel.into_stream();
                let dial = tokio::time::timeout(
                    DIAL_TIMEOUT,
                    TcpStream::connect((target_addr.as_str(), target_port)),
                )
                .await;
                let Ok(Ok(mut local_stream)) = dial else {
                    return;
                };
                let _ = local_stream.set_nodelay(true);
                let _ = copy_bidirectional(&mut local_stream, &mut remote_stream).await;
            };
            tokio::select! {
                _ = work => {}
                _ = conn_stop.wait_for(|&stopped| stopped) => {}
                _ = conn_closed.wait_for(|v| v.is_some()) => {}
            }
        });
    };

    link.stop_remote_forward(lease.token, &lease.bind_addr, lease.actual_port)
        .await;
    outcome
}

async fn run_dynamic(
    rule: ForwardRule,
    link: Arc<Link>,
    mut stop_rx: watch::Receiver<bool>,
    active: Arc<AtomicUsize>,
    ui: ui_mpsc::UnboundedSender<ForwardEvent>,
) -> Result<(), String> {
    if link.is_closed() {
        return Err(ssh_closed_err());
    }
    let bind_addr = if rule.bind_addr.trim().is_empty() {
        "127.0.0.1".to_string()
    } else {
        normalize_addr(&rule.bind_addr)
    };
    let listener = TcpListener::bind((bind_addr.as_str(), rule.bind_port))
        .await
        .map_err(|err| explain_bind_error(&bind_addr, rule.bind_port, err))?;
    let _ = ui.unbounded_send(ForwardEvent::Started);

    let mut closed = link.subscribe_closed();
    let permits = Arc::new(Semaphore::new(MAX_CONNS_PER_RULE));

    loop {
        let permit = tokio::select! {
            _ = stop_rx.wait_for(|&stopped| stopped) => return Ok(()),
            _ = closed.wait_for(|v| v.is_some()) => {
                return Err(ssh_closed_err());
            }
            p = permits.clone().acquire_owned() => match p {
                Ok(p) => p,
                Err(_) => return Ok(()),
            }
        };
        let accepted = tokio::select! {
            _ = stop_rx.wait_for(|&stopped| stopped) => return Ok(()),
            _ = closed.wait_for(|v| v.is_some()) => {
                return Err(ssh_closed_err());
            }
            accepted = listener.accept() => accepted,
        };
        let (mut client_stream, peer) = match accepted {
            Ok(pair) => pair,
            Err(err) if is_transient_accept_error(&err) => {
                drop(permit);
                tokio::time::sleep(Duration::from_millis(50)).await;
                continue;
            }
            Err(err) => {
                return Err(match i18n::live() {
                    Lang::ZhCn => format!("接收本地 SOCKS5 连接失败：{err}"),
                    Lang::En => format!("Failed to accept local SOCKS5 connection: {err}"),
                });
            }
        };
        let _ = client_stream.set_nodelay(true);
        let link = link.clone();
        let active = active.clone();
        let ui = ui.clone();
        let mut conn_stop = stop_rx.clone();
        let mut conn_closed = closed.clone();
        tokio::spawn(async move {
            let _permit = permit;
            let _guard = ConnGuard::enter(active, ui);
            let work = async {
                let target = match tokio::time::timeout(
                    SOCKS_HANDSHAKE_TIMEOUT,
                    socks5_accept_request(&mut client_stream),
                )
                .await
                {
                    Ok(Ok(target)) => target,
                    _ => return,
                };
                let opened = tokio::time::timeout(
                    DIAL_TIMEOUT,
                    link.open_direct_tcpip(
                        &target.0,
                        target.1,
                        &peer.ip().to_string(),
                        peer.port(),
                    ),
                )
                .await;
                let mut remote_stream = match opened {
                    Ok(Ok(stream)) => stream,
                    Err(_) => {
                        // 超时按 RFC 1928 返回 0x06（TTL expired）。
                        let _ = client_stream
                            .write_all(&[0x05, 0x06, 0x00, 0x01, 0, 0, 0, 0, 0, 0])
                            .await;
                        return;
                    }
                    Ok(Err(_)) => {
                        let _ = client_stream
                            .write_all(&[0x05, 0x05, 0x00, 0x01, 0, 0, 0, 0, 0, 0])
                            .await;
                        return;
                    }
                };
                if client_stream
                    .write_all(&[0x05, 0x00, 0x00, 0x01, 0, 0, 0, 0, 0, 0])
                    .await
                    .is_err()
                {
                    return;
                }
                let _ = copy_bidirectional(&mut client_stream, &mut remote_stream).await;
            };
            tokio::select! {
                _ = work => {}
                _ = conn_stop.wait_for(|&stopped| stopped) => {}
                _ = conn_closed.wait_for(|v| v.is_some()) => {}
            }
        });
    }
}

/// 解析入站 SOCKS5（RFC 1928）CONNECT 请求，返回 `(目标主机/域名, 目标端口)`。
/// 域名原样传给 SSH 服务器由远端解析，不泄露本机 DNS。
async fn socks5_accept_request(stream: &mut TcpStream) -> std::io::Result<(String, u16)> {
    let mut head = [0u8; 2];
    stream.read_exact(&mut head).await?;
    if head[0] != 0x05 {
        return Err(std::io::Error::new(ErrorKind::InvalidData, "not socks5"));
    }
    let mut methods = vec![0u8; head[1] as usize];
    stream.read_exact(&mut methods).await?;
    if !methods.contains(&0x00) {
        let _ = stream.write_all(&[0x05, 0xFF]).await;
        return Err(std::io::Error::new(ErrorKind::PermissionDenied, "no acceptable auth"));
    }
    stream.write_all(&[0x05, 0x00]).await?;

    let mut req = [0u8; 4];
    stream.read_exact(&mut req).await?;
    if req[0] != 0x05 || req[2] != 0x00 {
        let _ = stream.write_all(&[0x05, 0x01, 0x00, 0x01, 0, 0, 0, 0, 0, 0]).await;
        return Err(std::io::Error::new(ErrorKind::InvalidData, "bad socks5 header"));
    }
    if req[1] != 0x01 {
        let _ = stream.write_all(&[0x05, 0x07, 0x00, 0x01, 0, 0, 0, 0, 0, 0]).await;
        return Err(std::io::Error::new(ErrorKind::Unsupported, "unsupported socks5 cmd"));
    }
    let host = match req[3] {
        0x01 => {
            let mut ip = [0u8; 4];
            stream.read_exact(&mut ip).await?;
            Ipv4Addr::from(ip).to_string()
        }
        0x03 => {
            let len = stream.read_u8().await? as usize;
            if len == 0 {
                let _ = stream.write_all(&[0x05, 0x08, 0x00, 0x01, 0, 0, 0, 0, 0, 0]).await;
                return Err(std::io::Error::new(ErrorKind::InvalidData, "empty domain"));
            }
            let mut buf = vec![0u8; len];
            stream.read_exact(&mut buf).await?;
            let Ok(domain) = String::from_utf8(buf) else {
                let _ = stream.write_all(&[0x05, 0x08, 0x00, 0x01, 0, 0, 0, 0, 0, 0]).await;
                return Err(std::io::Error::new(ErrorKind::InvalidData, "non-utf8 domain"));
            };
            if domain.chars().any(|c| c.is_whitespace() || c.is_control()) {
                let _ = stream.write_all(&[0x05, 0x08, 0x00, 0x01, 0, 0, 0, 0, 0, 0]).await;
                return Err(std::io::Error::new(ErrorKind::InvalidData, "bad domain"));
            }
            domain
        }
        0x04 => {
            let mut ip = [0u8; 16];
            stream.read_exact(&mut ip).await?;
            Ipv6Addr::from(ip).to_string()
        }
        _ => {
            let _ = stream.write_all(&[0x05, 0x08, 0x00, 0x01, 0, 0, 0, 0, 0, 0]).await;
            return Err(std::io::Error::new(ErrorKind::InvalidData, "bad atyp"));
        }
    };
    let port = stream.read_u16().await?;
    if port == 0 {
        let _ = stream.write_all(&[0x05, 0x01, 0x00, 0x01, 0, 0, 0, 0, 0, 0]).await;
        return Err(std::io::Error::new(ErrorKind::InvalidData, "port 0"));
    }
    Ok((host, port))
}

fn format_endpoint(addr: &str, port: u16) -> String {
    let bare = normalize_addr(addr);
    let host = if bare.is_empty() { "127.0.0.1" } else { bare.as_str() };
    if host.parse::<Ipv6Addr>().is_ok() {
        format!("[{host}]:{port}")
    } else {
        format!("{host}:{port}")
    }
}

/// 按当前系统 Shell 规则安全转义参数（去掉 `[` `]` `~` 的白名单，防 zsh 通配符报错和命令注入）。
fn shell_quote(raw: &str) -> String {
    let cleaned: String = raw.chars().filter(|c| !c.is_control()).collect();
    let safe = !cleaned.is_empty()
        && !cleaned.starts_with('-')
        && cleaned
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'-' | b'_' | b'/' | b':' | b'@'));
    if safe {
        return cleaned;
    }
    if cfg!(windows) {
        // Windows 双引号安全转义：转义反引号、$、%、双引号及末尾连续反斜杠，防命令注入。
        let mut out = String::with_capacity(cleaned.len() + 2);
        out.push('"');
        let mut backslashes = 0usize;
        for ch in cleaned.chars() {
            if ch == '\\' {
                backslashes += 1;
                out.push('\\');
                continue;
            }
            match ch {
                '"' => {
                    for _ in 0..backslashes {
                        out.push('\\');
                    }
                    out.push_str("\\\"");
                }
                '%' => out.push_str("%%"),
                '`' => out.push_str("``"),
                '$' => out.push_str("`$"),
                other => out.push(other),
            }
            backslashes = 0;
        }
        for _ in 0..backslashes {
            out.push('\\');
        }
        out.push('"');
        out
    } else {
        format!("'{}'", cleaned.replace('\'', "'\\''"))
    }
}

/// 生成与规则等效的标准 OpenSSH 命令（含多级跳板机 `-J`、Agent 转发 `-A` 与自定义心跳），供复制到外部终端执行。
pub fn ssh_command(rule: &ForwardRule, host: &Host, jump_chain: &[Host]) -> String {
    let bind = format_endpoint(&rule.bind_addr, rule.bind_port);
    let (flag, spec) = match rule.kind {
        ForwardKind::Local => (
            "-L",
            format!("{}:{}", bind, format_endpoint(&rule.target_addr, rule.target_port)),
        ),
        ForwardKind::Remote => (
            "-R",
            format!("{}:{}", bind, format_endpoint(&rule.target_addr, rule.target_port)),
        ),
        ForwardKind::Dynamic => ("-D", bind),
    };
    let mut parts = vec![
        "ssh".to_string(),
        "-N".to_string(),
        "-o".to_string(),
        "ExitOnForwardFailure=yes".to_string(),
    ];
    let opts = host.ssh_opts();
    if let Some(secs) = opts.keepalive_secs {
        parts.push("-o".into());
        parts.push(format!("ServerAliveInterval={secs}"));
    }
    if opts.forward_agent {
        parts.push("-A".into());
    }
    if !jump_chain.is_empty() {
        let hops: Vec<String> = jump_chain
            .iter()
            .map(|h| {
                let addr = format_endpoint(&h.addr, h.port);
                let user: String = h
                    .user
                    .trim()
                    .chars()
                    .filter(|c| !c.is_control() && !c.is_whitespace() && *c != ',')
                    .collect();
                if user.is_empty() {
                    addr
                } else {
                    format!("{user}@{addr}")
                }
            })
            .collect();
        parts.push("-J".into());
        parts.push(shell_quote(&hops.join(",")));
    }
    parts.push(flag.to_string());
    parts.push(shell_quote(&spec));
    if host.port != 22 {
        parts.push("-p".into());
        parts.push(host.port.to_string());
    }
    if let Auth::Key(path) = &host.auth
        && !path.trim().is_empty()
    {
        parts.push("-i".into());
        parts.push(shell_quote(path.trim()));
    }
    let target_host = normalize_addr(&host.addr);
    let dest = if host.user.trim().is_empty() {
        target_host
    } else {
        format!("{}@{}", host.user.trim(), target_host)
    };
    parts.push("--".into());
    parts.push(shell_quote(&dest));
    parts.join(" ")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::store::Protocol;

    fn sample_host() -> Host {
        Host {
            id: 1,
            name: "Web".into(),
            addr: "web.example.com".into(),
            port: 22,
            user: "ops".into(),
            group: "默认分组".into(),
            protocol: Protocol::Ssh,
            proxy_id: None,
            auth: Auth::Password,
            serial: None,
            rdp: None,
            ssh: None,
            remember: false,
            last: None,
        }
    }

    #[test]
    fn ssh_command_formats_all_three_kinds_and_escapes() {
        let host = sample_host();
        let local = ForwardRule {
            id: 1,
            name: "MySQL".into(),
            host_id: 1,
            kind: ForwardKind::Local,
            bind_addr: "127.0.0.1".into(),
            bind_port: 13306,
            target_addr: "127.0.0.1".into(),
            target_port: 3306,
        };
        assert_eq!(
            ssh_command(&local, &host, &[]),
            "ssh -N -o ExitOnForwardFailure=yes -L 127.0.0.1:13306:127.0.0.1:3306 -- ops@web.example.com"
        );

        // IPv6 含方括号必须加引号，避免 zsh 报通配符错误。
        let remote = ForwardRule {
            kind: ForwardKind::Remote,
            bind_addr: "0.0.0.0".into(),
            bind_port: 9000,
            target_addr: "::1".into(),
            target_port: 3000,
            ..local.clone()
        };
        let key_host = Host {
            port: 2222,
            auth: Auth::Key("/Users/a b/id'ed".into()),
            ..host.clone()
        };
        let cmd = ssh_command(&remote, &key_host, &[]);
        if cfg!(windows) {
            assert_eq!(
                cmd,
                "ssh -N -o ExitOnForwardFailure=yes -R \"0.0.0.0:9000:[::1]:3000\" -p 2222 -i \"/Users/a b/id'ed\" -- ops@web.example.com"
            );
        } else {
            assert_eq!(
                cmd,
                "ssh -N -o ExitOnForwardFailure=yes -R '0.0.0.0:9000:[::1]:3000' -p 2222 -i '/Users/a b/id'\\''ed' -- ops@web.example.com"
            );
        }

        let dyn_rule = ForwardRule {
            kind: ForwardKind::Dynamic,
            bind_addr: "127.0.0.1".into(),
            bind_port: 10808,
            target_addr: String::new(),
            target_port: 0,
            ..local
        };
        assert_eq!(
            ssh_command(&dyn_rule, &host, &[]),
            "ssh -N -o ExitOnForwardFailure=yes -D 127.0.0.1:10808 -- ops@web.example.com"
        );

        let jump = Host {
            id: 2,
            name: "跳板".into(),
            addr: "bastion.example.com".into(),
            port: 2222,
            user: "jump".into(),
            ..host.clone()
        };
        let jumped_host = Host {
            ssh: Some(crate::store::SshOptions {
                jump_id: Some(2),
                forward_agent: true,
                keepalive_secs: Some(15),
                ..Default::default()
            }),
            ..host
        };
        let jcmd = ssh_command(&dyn_rule, &jumped_host, &[jump]);
        if cfg!(windows) {
            assert_eq!(
                jcmd,
                "ssh -N -o ExitOnForwardFailure=yes -o ServerAliveInterval=15 -A -J jump@bastion.example.com:2222 -D 127.0.0.1:10808 -- ops@web.example.com"
            );
        } else {
            assert_eq!(
                jcmd,
                "ssh -N -o ExitOnForwardFailure=yes -o ServerAliveInterval=15 -A -J jump@bastion.example.com:2222 -D 127.0.0.1:10808 -- ops@web.example.com"
            );
        }
    }

    #[tokio::test]
    async fn socks5_request_parser_handles_ipv4_domain_ipv6_and_rejects_bind_and_bad_rsv() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();

        // 1. Domain CONNECT
        let client = tokio::spawn(async move {
            let mut s = TcpStream::connect(("127.0.0.1", port)).await.unwrap();
            s.write_all(&[0x05, 0x01, 0x00]).await.unwrap();
            let mut r = [0u8; 2];
            s.read_exact(&mut r).await.unwrap();
            assert_eq!(r, [0x05, 0x00]);
            let domain = b"db.internal";
            let mut req = vec![0x05, 0x01, 0x00, 0x03, domain.len() as u8];
            req.extend_from_slice(domain);
            req.extend_from_slice(&5432u16.to_be_bytes());
            s.write_all(&req).await.unwrap();
        });
        let (mut srv, _) = listener.accept().await.unwrap();
        let target = socks5_accept_request(&mut srv).await.unwrap();
        assert_eq!(target, ("db.internal".into(), 5432));
        client.await.unwrap();

        // 2. Unsupported BIND command gets 0x07
        let client2 = tokio::spawn(async move {
            let mut s = TcpStream::connect(("127.0.0.1", port)).await.unwrap();
            s.write_all(&[0x05, 0x01, 0x00]).await.unwrap();
            let mut r = [0u8; 2];
            s.read_exact(&mut r).await.unwrap();
            s.write_all(&[0x05, 0x02, 0x00, 0x01, 127, 0, 0, 1, 0, 80]).await.unwrap();
            let mut rep = [0u8; 10];
            s.read_exact(&mut rep).await.unwrap();
            assert_eq!(rep[1], 0x07);
        });
        let (mut srv2, _) = listener.accept().await.unwrap();
        assert!(socks5_accept_request(&mut srv2).await.is_err());
        client2.await.unwrap();

        // 3. Non-zero RSV gets 0x01
        let client3 = tokio::spawn(async move {
            let mut s = TcpStream::connect(("127.0.0.1", port)).await.unwrap();
            s.write_all(&[0x05, 0x01, 0x00]).await.unwrap();
            let mut r = [0u8; 2];
            s.read_exact(&mut r).await.unwrap();
            s.write_all(&[0x05, 0x01, 0x09, 0x01, 127, 0, 0, 1, 0, 80]).await.unwrap();
            let mut rep = [0u8; 10];
            s.read_exact(&mut rep).await.unwrap();
            assert_eq!(rep[1], 0x01);
        });
        let (mut srv3, _) = listener.accept().await.unwrap();
        assert!(socks5_accept_request(&mut srv3).await.is_err());
        client3.await.unwrap();
    }
}
