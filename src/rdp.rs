//! RDP 远程桌面连接：
//! - 连通性测试：发标准 TPKT + X.224 Connection Request 探测目标端口是否为真实 RDP 服务，支持立即取消；
//! - 唤起原生客户端：Windows 调系统自带 `mstsc.exe`（已保存密码用本机 DPAPI `CryptProtectData` 加密写入临时 `.rdp`），
//!   macOS 调 Microsoft Windows App（绝不往 `.rdp` 或命令行写入明文密码）；
//! - 安全临时文件：Windows 放本机 `%LOCALAPPDATA%`（不漫游），Unix 强制 `0700` 目录 + `0600` `O_NOFOLLOW` 文件，
//!   退出软件与启动后定时自动清理。

use crate::{
    copy,
    i18n::{self, Lang},
    ssh::runtime,
    store::{Host, RdpConfig, RdpDisplay, data_dir, is_bad_rdp_user_char, is_valid_host_addr, normalize_addr},
};
use futures::channel::oneshot;
use std::{
    fs::{self, OpenOptions},
    io::{ErrorKind, Write as _},
    net::Ipv6Addr,
    path::{Path, PathBuf},
    sync::{
        Mutex,
        atomic::{AtomicU64, Ordering},
    },
    time::{Duration, SystemTime, UNIX_EPOCH},
};
use tokio::{
    io::{AsyncReadExt as _, AsyncWriteExt as _},
    net::TcpStream,
    task::AbortHandle,
};

const CONNECT_TIMEOUT: Duration = Duration::from_secs(8);
const PROBE_READ_TIMEOUT: Duration = Duration::from_secs(4);
const CLEANUP_DELAY: Duration = Duration::from_secs(30);
const STALE_FILE_AGE: Duration = Duration::from_secs(60);

/// MS-RDPBCGR 2.2.1.1：标准 19 字节 TPKT + X.224 Connection Request（请求 TLS/NLA 协商）。
const X224_CONNECTION_REQUEST: [u8; 19] = [
    0x03, 0x00, 0x00, 0x13, // TPKT v3, total length = 19
    0x0e,                   // X.224 length indicator = 14
    0xe0,                   // X.224 CR (Connection Request)
    0x00, 0x00,             // dst-ref
    0x00, 0x00,             // src-ref
    0x00,                   // class 0
    0x01, 0x00, 0x08, 0x00, // RDP_NEG_REQ (type=1, flags=0, length=8)
    0x03, 0x00, 0x00, 0x00, // PROTOCOL_SSL (1) | PROTOCOL_HYBRID (2)
];

static LAUNCH_SEQ: AtomicU64 = AtomicU64::new(1);
static ACTIVE_RDP_FILES: Mutex<Vec<PathBuf>> = Mutex::new(Vec::new());

#[cfg(feature = "selftest")]
static SELFTEST_RECORD: Mutex<Option<PathBuf>> = Mutex::new(None);

#[cfg(feature = "selftest")]
pub fn set_selftest_record(path: Option<PathBuf>) {
    *SELFTEST_RECORD.lock().unwrap_or_else(|e| e.into_inner()) = path;
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ClientInfo {
    pub name: &'static str,
    pub path: PathBuf,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LaunchOutcome {
    pub client_name: &'static str,
    /// Windows 上存在已保存密码但本机 DPAPI 加密失败，已回退为让远程桌面窗口自行询问密码。
    pub dpapi_fallback: bool,
}

/// 校验 RDP 目标地址、端口和可选用户名，防止 `.rdp` 换行（含 Unicode 段落/行分隔符）与控制字符注入。
pub fn validate_rdp_fields(addr: &str, port: u16, user: &str) -> Result<(String, String), String> {
    let addr = normalize_addr(addr);
    if addr.len() > 255 || !is_valid_host_addr(&addr) {
        return Err(i18n::tr(
            "服务器地址没填对，请填写合法 IP 或域名",
            "Invalid server address. Enter a valid IP address or domain name.",
        )
        .into());
    }
    if port == 0 {
        return Err(i18n::tr(
            "端口要填 1 到 65535 的数字",
            "Port must be a number between 1 and 65535",
        )
        .into());
    }
    let user = user.trim().to_string();
    if user.chars().any(is_bad_rdp_user_char) {
        return Err(i18n::tr(
            "Windows 用户名不能包含换行、制表符或控制字符",
            "Windows username cannot contain line breaks, tabs, or control characters",
        )
        .into());
    }
    if user.len() > 256 {
        return Err(i18n::tr("Windows 用户名太长了", "Windows username is too long").into());
    }
    Ok((addr, user))
}

/// 生成 `.rdp` 文件里的 `full address:s:` 值（IPv6 自动加方括号，默认 3389 端口可省写）。
pub fn format_full_address(addr: &str, port: u16) -> String {
    let addr = normalize_addr(addr);
    if addr.parse::<Ipv6Addr>().is_ok() {
        format!("[{addr}]:{port}")
    } else if port == 3389 {
        addr
    } else {
        format!("{addr}:{port}")
    }
}

/// 拼装 `.rdp` 文本内容（CRLF 换行）。`protected_pw_hex` 只能来自 Windows 本机 DPAPI，绝不接受明文密码。
pub fn build_rdp_content(
    addr: &str,
    port: u16,
    user: &str,
    cfg: &RdpConfig,
    protected_pw_hex: Option<&str>,
) -> Result<String, String> {
    let (addr, user) = validate_rdp_fields(addr, port, user)?;
    if let Some(hex) = protected_pw_hex {
        if hex.is_empty()
            || hex.len() % 2 != 0
            || !hex.bytes().all(|b| b.is_ascii_hexdigit())
        {
            return Err(i18n::tr(
                "本机加密凭据格式异常",
                "Invalid locally encrypted credential format",
            )
            .into());
        }
    }
    let full_addr = format_full_address(&addr, port);
    let mut lines = Vec::with_capacity(14);
    lines.push(format!("full address:s:{full_addr}"));
    // 2 = 服务器身份验证失败时警告用户，绝不静默放行未知证书。
    lines.push("authentication level:i:2".into());
    lines.push("negotiate security layer:i:1".into());
    lines.push("promptcredentialonce:i:1".into());
    match cfg.display.dimensions() {
        None => {
            lines.push("screen mode id:i:2".into());
        }
        Some((w, h)) => {
            lines.push("screen mode id:i:1".into());
            lines.push(format!("desktopwidth:i:{w}"));
            lines.push(format!("desktopheight:i:{h}"));
            lines.push("smart sizing:i:1".into());
            lines.push("dynamic resolution:i:1".into());
        }
    }
    lines.push(format!("redirectclipboard:i:{}", u8::from(cfg.clipboard)));
    if cfg.admin_session {
        lines.push("administrative session:i:1".into());
    }
    if !user.is_empty() {
        lines.push(format!("username:s:{user}"));
    }
    if let Some(hex) = protected_pw_hex {
        lines.push(format!("password 51:b:{hex}"));
        lines.push("prompt for credentials:i:0".into());
    } else {
        lines.push("prompt for credentials:i:1".into());
    }
    let mut out = lines.join("\r\n");
    out.push_str("\r\n");
    Ok(out)
}

/// 在后台 Tokio 运行时异步探测 RDP 握手，返回可随时取消的 `AbortHandle` 和结果通道，绝不阻塞 GPUI 线程池。
pub fn test_spawn(addr: String, port: u16) -> (AbortHandle, oneshot::Receiver<Result<(), String>>) {
    let (tx, rx) = oneshot::channel();
    let handle = runtime().spawn(async move {
        let res = match validate_rdp_fields(&addr, port, "") {
            Ok((addr, _)) => test_async(addr, port).await,
            Err(err) => Err(err),
        };
        let _ = tx.send(res);
    });
    (handle.abort_handle(), rx)
}

async fn test_async(addr: String, port: u16) -> Result<(), String> {
    let connect_target = if addr.parse::<Ipv6Addr>().is_ok() {
        format!("[{addr}]:{port}")
    } else {
        format!("{addr}:{port}")
    };
    let mut stream = tokio::time::timeout(CONNECT_TIMEOUT, TcpStream::connect(&connect_target))
        .await
        .map_err(|_| match i18n::live() {
            Lang::ZhCn => format!("连接 {connect_target} 超时，请检查网络、防火墙和端口 {port}"),
            Lang::En => format!(
                "Connection to {connect_target} timed out. Check your network, firewall, and port {port}."
            ),
        })?
        .map_err(|err| match i18n::live() {
            Lang::ZhCn => format!("连不上 {connect_target}：{err}"),
            Lang::En => format!("Cannot connect to {connect_target}: {err}"),
        })?;
    let _ = stream.set_nodelay(true);

    tokio::time::timeout(PROBE_READ_TIMEOUT, stream.write_all(&X224_CONNECTION_REQUEST))
        .await
        .map_err(|_| {
            i18n::tr("发送 RDP 握手请求超时", "Timed out sending RDP handshake request").to_string()
        })?
        .map_err(|err| match i18n::live() {
            Lang::ZhCn => format!("发送 RDP 握手请求失败：{err}"),
            Lang::En => format!("Failed to send RDP handshake request: {err}"),
        })?;

    let mut reply = Vec::with_capacity(64);
    let mut chunk = [0u8; 64];
    let deadline = tokio::time::Instant::now() + PROBE_READ_TIMEOUT;
    let mut peer_reset = false;
    while reply.len() < 64 {
        let left = deadline.saturating_duration_since(tokio::time::Instant::now());
        if left.is_zero() {
            break;
        }
        match tokio::time::timeout(left, stream.read(&mut chunk)).await {
            Ok(Ok(0)) => break,
            Ok(Ok(n)) => {
                let take = n.min(64 - reply.len());
                reply.extend_from_slice(&chunk[..take]);
                if is_clearly_non_rdp(&reply) {
                    let _ = stream.shutdown().await;
                    return Err(i18n::tr(
                        "这个端口回应的不是远程桌面（RDP）服务，请检查端口号",
                        "This port did not respond as an RDP service. Check the port number.",
                    )
                    .into());
                }
                if reply.len() >= 4 && reply[0] == 0x03 && reply[1] == 0x00 {
                    let tpkt_len = u16::from_be_bytes([reply[2], reply[3]]) as usize;
                    if tpkt_len < 11 {
                        break;
                    }
                    if reply.len() >= tpkt_len.min(64) {
                        break;
                    }
                }
            }
            Ok(Err(err))
                if matches!(
                    err.kind(),
                    ErrorKind::ConnectionReset | ErrorKind::ConnectionAborted | ErrorKind::BrokenPipe
                ) =>
            {
                peer_reset = true;
                break;
            }
            Ok(Err(err)) => {
                return Err(match i18n::live() {
                    Lang::ZhCn => format!("读取 RDP 握手回应失败：{err}"),
                    Lang::En => format!("Failed to read RDP handshake response: {err}"),
                });
            }
            Err(_) => break,
        }
    }
    let _ = stream.shutdown().await;

    if is_clearly_non_rdp(&reply) {
        return Err(i18n::tr(
            "这个端口回应的不是远程桌面（RDP）服务，请检查端口号",
            "This port did not respond as an RDP service. Check the port number.",
        )
        .into());
    }
    if is_valid_x224_cc(&reply) {
        return Ok(());
    }
    if is_valid_x224_dr(&reply) {
        return Err(i18n::tr(
            "目标 RDP 服务拒绝了本次握手（可能需要特定认证策略），请直接连接查看详情",
            "The target RDP server refused the handshake (it may require a specific authentication policy). Connect directly to see details.",
        )
        .into());
    }
    if reply.is_empty() {
        if peer_reset {
            Err(i18n::tr(
                "端口已连通，但连接被对端关闭，未收到 RDP 握手回应，请确认目标已开启远程桌面",
                "Port is reachable, but the remote host closed the connection without an RDP handshake. Verify Remote Desktop is enabled.",
            )
            .into())
        } else {
            Err(i18n::tr(
                "端口已连通，但未收到 RDP 握手回应，请确认目标已开启远程桌面",
                "Port is reachable, but no RDP handshake response was received. Verify Remote Desktop is enabled.",
            )
            .into())
        }
    } else {
        Err(i18n::tr(
            "收到的握手数据不是标准 RDP 协议，请确认目标端口是否为远程桌面",
            "Received non-RDP handshake data. Verify that the target port runs Remote Desktop.",
        )
        .into())
    }
}

fn is_clearly_non_rdp(bytes: &[u8]) -> bool {
    bytes.starts_with(b"SSH-")
        || bytes.starts_with(b"HTTP/")
        || bytes.starts_with(b"220 ")
        || bytes.starts_with(b"RFB ")
        || bytes.starts_with(b"\xff\xfb")
        || bytes.starts_with(b"\xff\xfd")
}

fn is_valid_x224_cc(reply: &[u8]) -> bool {
    if reply.len() < 11 || reply[0] != 0x03 || reply[1] != 0x00 {
        return false;
    }
    let tpkt_len = u16::from_be_bytes([reply[2], reply[3]]) as usize;
    let x224_len = reply[4] as usize;
    let pdu_type = reply[5] & 0xf0;
    tpkt_len >= 11 && x224_len >= 6 && tpkt_len >= 5 + x224_len && pdu_type == 0xd0
}

fn is_valid_x224_dr(reply: &[u8]) -> bool {
    if reply.len() < 11 || reply[0] != 0x03 || reply[1] != 0x00 {
        return false;
    }
    let tpkt_len = u16::from_be_bytes([reply[2], reply[3]]) as usize;
    let x224_len = reply[4] as usize;
    let pdu_type = reply[5] & 0xf0;
    tpkt_len >= 11 && x224_len >= 6 && tpkt_len >= 5 + x224_len && pdu_type == 0x80
}

/// 检测本机是否装有原生 RDP 客户端（macOS: Microsoft Windows App；Windows: mstsc.exe）。
pub fn detect_client() -> Option<ClientInfo> {
    platform::detect_client()
}

/// 清理超过 60 秒的历史临时 `.rdp` 文件（绝不跟随符号链接，只清理本软件 `rdp-*.rdp`）。
pub fn sweep_stale_rdp_files() {
    let dir = launch_dir();
    if !is_safe_existing_launch_dir(&dir) {
        return;
    }
    let Ok(entries) = fs::read_dir(&dir) else {
        return;
    };
    let now = SystemTime::now();
    for entry in entries.flatten() {
        let Ok(ft) = entry.file_type() else {
            continue;
        };
        if !ft.is_file() {
            continue;
        }
        let name = entry.file_name();
        let Some(name_str) = name.to_str() else {
            continue;
        };
        if !name_str.starts_with("rdp-") || !name_str.ends_with(".rdp") {
            continue;
        }
        let stale = entry
            .metadata()
            .ok()
            .and_then(|m| m.modified().ok())
            .and_then(|t| now.duration_since(t).ok())
            .is_some_and(|age| age >= STALE_FILE_AGE);
        if stale {
            let _ = fs::remove_file(entry.path());
        }
    }
}

/// 进程退出时立即清掉本次会话遗留的临时 `.rdp` 文件。
pub fn cleanup_all_temp_files() {
    let paths: Vec<PathBuf> = {
        let mut guard = ACTIVE_RDP_FILES.lock().unwrap_or_else(|e| e.into_inner());
        std::mem::take(&mut *guard)
    };
    for path in paths {
        let _ = fs::remove_file(path);
    }
}

/// 临时 `.rdp` 目录：Windows 走 `%LOCALAPPDATA%`（绝不进漫游目录），测试时遵循 `VIOLETTERM_DATA_DIR` / `SSH_TOOL_DATA_DIR`。
fn launch_dir() -> PathBuf {
    if let Some(dir) = std::env::var_os("VIOLETTERM_DATA_DIR")
        .or_else(|| std::env::var_os("SSH_TOOL_DATA_DIR"))
    {
        return PathBuf::from(dir).join("rdp-launch");
    }
    #[cfg(windows)]
    {
        dirs::data_local_dir()
            .unwrap_or_else(data_dir)
            .join("violetterm")
            .join("rdp-launch")
    }
    #[cfg(not(windows))]
    {
        data_dir().join("rdp-launch")
    }
}

fn is_safe_existing_launch_dir(dir: &Path) -> bool {
    let Ok(meta) = fs::symlink_metadata(dir) else {
        return false;
    };
    if !meta.file_type().is_dir() {
        return false;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt as _;
        if meta.uid() != unsafe { libc::geteuid() } {
            return false;
        }
    }
    true
}

fn ensure_launch_dir() -> Result<PathBuf, String> {
    let dir = launch_dir();
    match fs::symlink_metadata(&dir) {
        Ok(meta) if !meta.file_type().is_dir() => {
            return Err(i18n::tr(
                "临时 RDP 目录不是普通文件夹，已拒绝写入",
                "Temporary RDP path is not a regular directory; refusing to write",
            )
            .into());
        }
        Ok(_) => {}
        Err(err) if err.kind() == ErrorKind::NotFound => {
            #[cfg(unix)]
            {
                use std::os::unix::fs::DirBuilderExt as _;
                match fs::DirBuilder::new().recursive(true).mode(0o700).create(&dir) {
                    Ok(()) => {}
                    Err(create_err) if create_err.kind() == ErrorKind::AlreadyExists => {}
                    Err(create_err) => {
                        return Err(match i18n::live() {
                            Lang::ZhCn => format!("创建临时目录失败：{create_err}"),
                            Lang::En => format!("Failed to create temporary directory: {create_err}"),
                        });
                    }
                }
            }
            #[cfg(not(unix))]
            {
                fs::create_dir_all(&dir).map_err(|err| match i18n::live() {
                    Lang::ZhCn => format!("创建临时目录失败：{err}"),
                    Lang::En => format!("Failed to create temporary directory: {err}"),
                })?;
            }
        }
        Err(err) => {
            return Err(match i18n::live() {
                Lang::ZhCn => format!("检查临时目录失败：{err}"),
                Lang::En => format!("Failed to inspect temporary directory: {err}"),
            });
        }
    }
    #[cfg(unix)]
    {
        use std::os::{
            fd::AsRawFd as _,
            unix::fs::{MetadataExt as _, OpenOptionsExt as _},
        };
        let dir_file = OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_DIRECTORY | libc::O_NOFOLLOW)
            .open(&dir)
            .map_err(|err| match i18n::live() {
                Lang::ZhCn => format!("打开临时 RDP 目录失败：{err}"),
                Lang::En => format!("Failed to open temporary RDP directory: {err}"),
            })?;
        let meta = dir_file.metadata().map_err(|err| match i18n::live() {
            Lang::ZhCn => format!("检查临时 RDP 目录失败：{err}"),
            Lang::En => format!("Failed to inspect temporary RDP directory: {err}"),
        })?;
        if !meta.file_type().is_dir() {
            return Err(i18n::tr(
                "临时 RDP 目录不是普通文件夹，已拒绝写入",
                "Temporary RDP path is not a regular directory; refusing to write",
            )
            .into());
        }
        if meta.uid() != unsafe { libc::geteuid() } {
            return Err(i18n::tr(
                "临时 RDP 目录不属于当前用户，已拒绝写入",
                "Temporary RDP directory is not owned by the current user; refusing to write",
            )
            .into());
        }
        if unsafe { libc::fchmod(dir_file.as_raw_fd(), 0o700) } != 0 {
            let err = std::io::Error::last_os_error();
            return Err(match i18n::live() {
                Lang::ZhCn => format!("设置临时 RDP 目录权限失败：{err}"),
                Lang::En => format!("Failed to set temporary RDP directory permissions: {err}"),
            });
        }
    }
    Ok(dir)
}

fn write_temp_rdp_file(content: &str) -> Result<PathBuf, String> {
    let dir = ensure_launch_dir()?;
    let pid = std::process::id();
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos();

    #[cfg(windows)]
    let bytes: Vec<u8> = {
        // Windows mstsc.exe 原生读取带 BOM 的 UTF-16LE，中文用户名绝不乱码。
        let mut out = Vec::with_capacity(2 + content.len() * 2);
        out.extend_from_slice(&[0xFF, 0xFE]);
        for unit in content.encode_utf16() {
            out.extend_from_slice(&unit.to_le_bytes());
        }
        out
    };
    #[cfg(not(windows))]
    let bytes: &[u8] = content.as_bytes();

    for attempt in 0..8u32 {
        let seq = LAUNCH_SEQ.fetch_add(1, Ordering::Relaxed);
        let path = dir.join(format!("rdp-{pid}-{nanos}-{seq}-{attempt}.rdp"));
        let mut opts = OpenOptions::new();
        opts.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt as _;
            opts.mode(0o600).custom_flags(libc::O_NOFOLLOW);
        }
        match opts.open(&path) {
            Ok(mut file) => {
                file.write_all(&bytes)
                    .and_then(|_| file.sync_all())
                    .map_err(|err| {
                        let _ = fs::remove_file(&path);
                        match i18n::live() {
                            Lang::ZhCn => format!("写入临时 RDP 文件失败：{err}"),
                            Lang::En => format!("Failed to write temporary RDP file: {err}"),
                        }
                    })?;
                return Ok(path);
            }
            Err(err) if err.kind() == ErrorKind::AlreadyExists => continue,
            Err(err) => {
                return Err(match i18n::live() {
                    Lang::ZhCn => format!("写入临时 RDP 文件失败：{err}"),
                    Lang::En => format!("Failed to write temporary RDP file: {err}"),
                });
            }
        }
    }
    Err(i18n::tr(
        "创建临时 RDP 文件重试次数耗尽",
        "Failed to create temporary RDP file after multiple retries",
    )
    .into())
}

fn track_and_schedule_delete(path: PathBuf) {
    {
        let mut guard = ACTIVE_RDP_FILES.lock().unwrap_or_else(|e| e.into_inner());
        guard.push(path.clone());
    }
    let _ = std::thread::Builder::new()
        .name("rdp-cleanup".into())
        .spawn(move || {
            std::thread::sleep(CLEANUP_DELAY);
            let _ = fs::remove_file(&path);
            let mut guard = ACTIVE_RDP_FILES.lock().unwrap_or_else(|e| e.into_inner());
            guard.retain(|p| p != &path);
        });
}

/// 生成临时 `.rdp` 并唤起系统原生远程桌面客户端。
/// `password` 仅在 Windows 上用本机 DPAPI 加密写入 `password 51:b:`；macOS 绝不写入任何密码。
pub fn launch(host: &Host, password: Option<&str>) -> Result<LaunchOutcome, String> {
    sweep_stale_rdp_files();
    let cfg = host.rdp.clone().unwrap_or_default();

    #[cfg(windows)]
    let (protected_hex, dpapi_fallback): (Option<String>, bool) =
        match password.filter(|p| !p.is_empty()) {
            Some(pw) => match platform::protect_password_dpapi(pw) {
                Ok(hex) => (Some(hex), false),
                Err(_) => (None, true),
            },
            None => (None, false),
        };
    #[cfg(not(windows))]
    let (protected_hex, dpapi_fallback): (Option<String>, bool) = {
        let _ = password;
        (None, false)
    };

    let content = build_rdp_content(
        &host.addr,
        host.port,
        &host.user,
        &cfg,
        protected_hex.as_deref(),
    )?;

    #[cfg(feature = "selftest")]
    if let Some(record_path) = SELFTEST_RECORD
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .clone()
    {
        let rdp_file = write_temp_rdp_file(&content)?;
        let client_name = if cfg!(target_os = "macos") {
            "Microsoft Windows App"
        } else if cfg!(target_os = "linux") {
            "Remmina"
        } else {
            i18n::tr("远程桌面连接（mstsc.exe）", "Remote Desktop Connection (mstsc.exe)")
        };
        let report = format!(
            "CLIENT={client_name}\nFILE={}\n---\n{content}",
            rdp_file.display()
        );
        // 原子写入报告文件，避免轮询读到半截内容。
        let tmp = record_path.with_extension("tmp");
        fs::write(&tmp, report).map_err(|err| match i18n::live() {
            Lang::ZhCn => format!("写入验收记录失败：{err}"),
            Lang::En => format!("Failed to write selftest record: {err}"),
        })?;
        fs::rename(&tmp, &record_path).map_err(|err| {
            let _ = fs::remove_file(&tmp);
            match i18n::live() {
                Lang::ZhCn => format!("落盘验收记录失败：{err}"),
                Lang::En => format!("Failed to commit selftest record: {err}"),
            }
        })?;
        return Ok(LaunchOutcome {
            client_name,
            dpapi_fallback,
        });
    }

    let client = detect_client().ok_or_else(|| {
        if cfg!(target_os = "macos") {
            copy::get().rdp_mac_missing.to_string()
        } else if cfg!(target_os = "linux") {
            copy::get().rdp_linux_missing.to_string()
        } else {
            copy::get().rdp_win_missing.to_string()
        }
    })?;

    let rdp_file = write_temp_rdp_file(&content)?;
    if let Err(err) = platform::spawn_client(&client, &rdp_file) {
        let _ = fs::remove_file(&rdp_file);
        return Err(err);
    }
    track_and_schedule_delete(rdp_file);
    Ok(LaunchOutcome {
        client_name: client.name,
        dpapi_fallback,
    })
}

/// 供表单里做「快速检查本机是否装好客户端」，只查常见固定路径，绝不阻塞界面线程。
pub fn detect_client_fast() -> Option<ClientInfo> {
    platform::detect_client_fast()
}

/// 仅用于展示给用户的分辨率列表。
pub const DISPLAY_OPTIONS: [RdpDisplay; 5] = [
    RdpDisplay::FullScreen,
    RdpDisplay::Fit1920x1080,
    RdpDisplay::Fit1600x900,
    RdpDisplay::Fit1440x900,
    RdpDisplay::Fit1280x800,
];

#[cfg(target_os = "macos")]
mod platform {
    use super::*;
    use std::{
        ffi::OsStr,
        process::{Command, Stdio},
        time::Instant,
    };

    const MDFIND_TIMEOUT: Duration = Duration::from_secs(2);

    fn trusted_app_roots() -> Vec<PathBuf> {
        let mut roots = vec![PathBuf::from("/Applications")];
        if let Some(home) = std::env::home_dir() {
            let user_apps = home.join("Applications");
            if user_apps.is_dir() {
                roots.push(user_apps);
            }
        }
        roots
            .into_iter()
            .filter_map(|r| fs::canonicalize(&r).ok().or(Some(r)))
            .collect()
    }

    pub fn detect_client_fast() -> Option<ClientInfo> {
        let mut candidates: Vec<(&'static str, PathBuf)> = vec![
            ("Microsoft Windows App", PathBuf::from("/Applications/Windows App.app")),
            (
                "Microsoft Remote Desktop",
                PathBuf::from("/Applications/Microsoft Remote Desktop.app"),
            ),
        ];
        if let Some(home) = std::env::home_dir() {
            candidates.push((
                "Microsoft Windows App",
                home.join("Applications/Windows App.app"),
            ));
            candidates.push((
                "Microsoft Remote Desktop",
                home.join("Applications/Microsoft Remote Desktop.app"),
            ));
        }
        candidates
            .into_iter()
            .find(|(_, path)| path.is_dir())
            .map(|(name, path)| ClientInfo { name, path })
    }

    fn run_mdfind_bounded(root: &Path, bid: &str) -> Vec<PathBuf> {
        let mut cmd = Command::new("/usr/bin/mdfind");
        cmd.arg("-onlyin")
            .arg(root)
            .arg(format!("kMDItemCFBundleIdentifier == '{bid}'"))
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::null());
        let Ok(mut child) = cmd.spawn() else {
            return Vec::new();
        };
        let deadline = Instant::now() + MDFIND_TIMEOUT;
        loop {
            match child.try_wait() {
                Ok(Some(status)) => {
                    if !status.success() {
                        return Vec::new();
                    }
                    let mut out = String::new();
                    if let Some(mut stdout) = child.stdout.take() {
                        use std::io::Read as _;
                        let _ = stdout.read_to_string(&mut out);
                    }
                    return out
                        .lines()
                        .map(str::trim)
                        .filter(|l| !l.is_empty())
                        .map(PathBuf::from)
                        .collect();
                }
                Ok(None) => {
                    if Instant::now() >= deadline {
                        let _ = child.kill();
                        let _ = child.wait();
                        return Vec::new();
                    }
                    std::thread::sleep(Duration::from_millis(25));
                }
                Err(_) => {
                    let _ = child.kill();
                    let _ = child.wait();
                    return Vec::new();
                }
            }
        }
    }

    pub fn detect_client() -> Option<ClientInfo> {
        if let Some(found) = detect_client_fast() {
            return Some(found);
        }
        // 只在 /Applications 和 ~/Applications 中查找官方 Bundle ID，且校验规范化路径与 .app 后缀。
        let roots = trusted_app_roots();
        for root in &roots {
            for bid in ["com.microsoft.rdc.macos", "com.microsoft.rdc.osx.beta"] {
                for candidate in run_mdfind_bounded(root, bid) {
                    let Ok(canon) = fs::canonicalize(&candidate) else {
                        continue;
                    };
                    if canon.is_dir()
                        && canon.extension() == Some(OsStr::new("app"))
                        && canon.starts_with(root)
                    {
                        let name = if canon
                            .file_name()
                            .and_then(|n| n.to_str())
                            .is_some_and(|n| n.contains("Remote Desktop"))
                        {
                            "Microsoft Remote Desktop"
                        } else {
                            "Microsoft Windows App"
                        };
                        return Some(ClientInfo { name, path: canon });
                    }
                }
            }
        }
        None
    }

    pub fn spawn_client(client: &ClientInfo, rdp_file: &Path) -> Result<(), String> {
        // 规范化为绝对路径（必然以 `/` 开头），防止被 `open` 当成 `-` 开关参数。
        let abs_rdp = fs::canonicalize(rdp_file).map_err(|err| match i18n::live() {
            Lang::ZhCn => format!("定位临时 RDP 文件失败：{err}"),
            Lang::En => format!("Failed to locate temporary RDP file: {err}"),
        })?;
        let out = Command::new("/usr/bin/open")
            .arg("-a")
            .arg(&client.path)
            .arg(&abs_rdp)
            .output()
            .map_err(|err| match i18n::live() {
                Lang::ZhCn => format!("无法启动 {}：{err}", client.name),
                Lang::En => format!("Failed to launch {}: {err}", client.name),
            })?;
        if !out.status.success() {
            let stderr = String::from_utf8_lossy(&out.stderr).trim().to_string();
            return Err(if stderr.is_empty() {
                match i18n::live() {
                    Lang::ZhCn => {
                        format!("启动 {} 失败（退出码 {:?}）", client.name, out.status.code())
                    }
                    Lang::En => {
                        format!("Failed to launch {} (exit code {:?})", client.name, out.status.code())
                    }
                }
            } else {
                match i18n::live() {
                    Lang::ZhCn => format!("启动 {} 失败：{stderr}", client.name),
                    Lang::En => format!("Failed to launch {}: {stderr}", client.name),
                }
            });
        }
        Ok(())
    }
}

#[cfg(windows)]
mod platform {
    use super::*;
    use std::process::Command;
    use windows_sys::Win32::{
        Foundation::LocalFree,
        Security::Cryptography::{
            CRYPT_INTEGER_BLOB, CRYPTPROTECT_UI_FORBIDDEN, CryptProtectData,
        },
    };

    pub fn detect_client_fast() -> Option<ClientInfo> {
        let sys_root = std::env::var_os("SystemRoot")
            .map(PathBuf::from)
            .unwrap_or_else(|| PathBuf::from(r"C:\Windows"));
        let path = sys_root.join("System32").join("mstsc.exe");
        let name = i18n::tr("远程桌面连接（mstsc.exe）", "Remote Desktop Connection (mstsc.exe)");
        if path.is_file() {
            return Some(ClientInfo { name, path });
        }
        let fallback = PathBuf::from(r"C:\Windows\System32\mstsc.exe");
        fallback.is_file().then_some(ClientInfo {
            name,
            path: fallback,
        })
    }

    pub fn detect_client() -> Option<ClientInfo> {
        detect_client_fast()
    }

    pub fn spawn_client(client: &ClientInfo, rdp_file: &Path) -> Result<(), String> {
        // 转为绝对路径并去掉 \\?\ 前缀（mstsc.exe 不认 verbatim 路径），避免 `/` 或 `-` 前缀被当参数。
        let abs = fs::canonicalize(rdp_file).map_err(|err| match i18n::live() {
            Lang::ZhCn => format!("定位临时 RDP 文件失败：{err}"),
            Lang::En => format!("Failed to locate temporary RDP file: {err}"),
        })?;
        let clean = abs
            .to_str()
            .and_then(|s| s.strip_prefix(r"\\?\"))
            .map(PathBuf::from)
            .unwrap_or(abs);
        Command::new(&client.path)
            .arg(&clean)
            .spawn()
            .map_err(|err| match i18n::live() {
                Lang::ZhCn => format!("无法启动 {}：{err}", client.name),
                Lang::En => format!("Failed to launch {}: {err}", client.name),
            })?;
        Ok(())
    }

    struct LocalMemGuard(*mut u8);
    impl Drop for LocalMemGuard {
        fn drop(&mut self) {
            if !self.0.is_null() {
                unsafe {
                    LocalFree(self.0.cast());
                }
            }
        }
    }

    /// 用 Windows 当前用户 DPAPI 加密 UTF-16LE 密码并转十六进制，供 mstsc.exe 读取 `password 51:b:`。
    pub fn protect_password_dpapi(password: &str) -> Result<String, String> {
        let mut utf16_bytes: Vec<u8> = Vec::with_capacity(password.len() * 2);
        for unit in password.encode_utf16() {
            utf16_bytes.extend_from_slice(&unit.to_le_bytes());
        }
        let in_blob = CRYPT_INTEGER_BLOB {
            cbData: u32::try_from(utf16_bytes.len())
                .map_err(|_| i18n::tr("密码过长，无法加密", "Password is too long to encrypt").to_string())?,
            pbData: utf16_bytes.as_mut_ptr(),
        };
        let mut out_blob = CRYPT_INTEGER_BLOB {
            cbData: 0,
            pbData: std::ptr::null_mut(),
        };
        let ok = unsafe {
            CryptProtectData(
                &in_blob,
                std::ptr::null(),
                std::ptr::null(),
                std::ptr::null(),
                std::ptr::null(),
                CRYPTPROTECT_UI_FORBIDDEN,
                &mut out_blob,
            )
        };
        // 先绑定释放守卫，避免 ok!=0 且 cbData==0 时泄漏堆块。
        let _guard = LocalMemGuard(out_blob.pbData);
        // 立刻清零明文 UTF-16LE 缓冲，防止留在堆里。
        for b in &mut utf16_bytes {
            unsafe { std::ptr::write_volatile(b, 0) };
        }
        std::sync::atomic::compiler_fence(Ordering::SeqCst);

        if ok == 0 || out_blob.pbData.is_null() || out_blob.cbData == 0 {
            return Err(i18n::tr(
                "系统凭据加密（DPAPI）失败",
                "Windows credential encryption (DPAPI) failed",
            )
            .into());
        }
        let cipher = unsafe {
            std::slice::from_raw_parts(out_blob.pbData, out_blob.cbData as usize)
        };
        let mut hex = String::with_capacity(cipher.len() * 2);
        for byte in cipher {
            use std::fmt::Write as _;
            let _ = write!(&mut hex, "{byte:02X}");
        }
        Ok(hex)
    }
}

#[cfg(target_os = "linux")]
mod platform {
    use super::*;
    use std::{
        ffi::{CString, OsString},
        os::unix::ffi::OsStrExt as _,
        process::{Command, Stdio},
    };

    const CANDIDATES: &[(&str, &str)] = &[
        ("Remmina", "remmina"),
        ("FreeRDP 3", "xfreerdp3"),
        ("FreeRDP", "xfreerdp"),
        ("FreeRDP 3 (SDL)", "sdl-freerdp3"),
        ("FreeRDP (SDL)", "sdl-freerdp"),
    ];

    const FIXED_DIRS: &[&str] = &["/usr/bin", "/usr/local/bin", "/snap/bin"];

    fn is_executable_file(path: &Path) -> bool {
        let Ok(meta) = fs::metadata(path) else {
            return false;
        };
        if !meta.is_file() {
            return false;
        }
        let Ok(c_path) = CString::new(path.as_os_str().as_bytes()) else {
            return false;
        };
        unsafe { libc::access(c_path.as_ptr(), libc::X_OK) == 0 }
    }

    fn search_dirs() -> Vec<PathBuf> {
        let mut dirs: Vec<PathBuf> = FIXED_DIRS.iter().map(PathBuf::from).collect();
        if let Some(path_env) = std::env::var_os("PATH") {
            for entry in std::env::split_paths(&path_env) {
                if entry.is_absolute() && !dirs.iter().any(|d| d == &entry) {
                    dirs.push(entry);
                }
            }
        }
        dirs
    }

    pub(super) fn detect_in_dirs(dirs: &[PathBuf]) -> Option<ClientInfo> {
        for &(name, bin) in CANDIDATES {
            for dir in dirs {
                let candidate = dir.join(bin);
                if is_executable_file(&candidate) {
                    return Some(ClientInfo {
                        name,
                        path: candidate,
                    });
                }
            }
        }
        None
    }

    pub(super) fn client_args(client_name: &str, canon_rdp: &Path) -> Vec<OsString> {
        if client_name == "Remmina" {
            vec![OsString::from("-c"), canon_rdp.as_os_str().to_owned()]
        } else {
            vec![canon_rdp.as_os_str().to_owned()]
        }
    }

    pub fn detect_client_fast() -> Option<ClientInfo> {
        detect_in_dirs(&search_dirs())
    }

    pub fn detect_client() -> Option<ClientInfo> {
        detect_client_fast()
    }

    pub fn spawn_client(client: &ClientInfo, rdp_file: &Path) -> Result<(), String> {
        let abs_rdp = fs::canonicalize(rdp_file).map_err(|err| match i18n::live() {
            Lang::ZhCn => format!("定位临时 RDP 文件失败：{err}"),
            Lang::En => format!("Failed to locate temporary RDP file: {err}"),
        })?;
        let args = client_args(client.name, &abs_rdp);
        Command::new(&client.path)
            .args(&args)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .map_err(|err| match i18n::live() {
                Lang::ZhCn => format!("无法启动 {}：{err}", client.name),
                Lang::En => format!("Failed to launch {}: {err}", client.name),
            })?;
        Ok(())
    }
}

#[cfg(not(any(target_os = "macos", windows, target_os = "linux")))]
mod platform {
    use super::*;

    pub fn detect_client_fast() -> Option<ClientInfo> {
        None
    }

    pub fn detect_client() -> Option<ClientInfo> {
        None
    }

    pub fn spawn_client(_client: &ClientInfo, _rdp_file: &Path) -> Result<(), String> {
        Err(i18n::tr(
            "当前系统暂不支持唤起原生 RDP 客户端",
            "Launching a native RDP client is not supported on this platform",
        )
        .into())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::net::TcpListener;

    #[test]
    fn rdp_builder_formats_ipv4_ipv6_options_and_blocks_injection() {
        assert_eq!(format_full_address("192.168.1.10", 3389), "192.168.1.10");
        assert_eq!(format_full_address("192.168.1.10", 3390), "192.168.1.10:3390");
        assert_eq!(format_full_address("[::1]", 3389), "[::1]:3389");
        assert_eq!(format_full_address("2001:db8::1", 3390), "[2001:db8::1]:3390");

        let cfg = RdpConfig {
            display: RdpDisplay::Fit1920x1080,
            clipboard: true,
            admin_session: true,
        };
        let rdp = build_rdp_content("win.example.com", 3390, r"CORP\Alice", &cfg, None).unwrap();
        assert!(rdp.contains("full address:s:win.example.com:3390\r\n"));
        assert!(rdp.contains("authentication level:i:2\r\n"));
        assert!(rdp.contains("screen mode id:i:1\r\n"));
        assert!(rdp.contains("desktopwidth:i:1920\r\n"));
        assert!(rdp.contains("desktopheight:i:1080\r\n"));
        assert!(rdp.contains("redirectclipboard:i:1\r\n"));
        assert!(rdp.contains("administrative session:i:1\r\n"));
        assert!(rdp.contains("username:s:CORP\\Alice\r\n"));
        assert!(rdp.contains("prompt for credentials:i:1\r\n"));
        assert!(!rdp.contains("password 51:b:"));

        // 全屏模式不写 desktopwidth/desktopheight
        let full = build_rdp_content("10.0.0.5", 3389, "", &RdpConfig::default(), None).unwrap();
        assert!(full.contains("screen mode id:i:2\r\n"));
        assert!(!full.contains("desktopwidth:i:"));
        assert!(!full.contains("username:s:"));

        // 拦截换行 / Unicode 行分隔符 / 超长地址 / 奇数十六进制凭据注入
        assert!(build_rdp_content("10.0.0.1\nredirectdrives:i:1", 3389, "", &cfg, None).is_err());
        assert!(build_rdp_content("10.0.0.1", 3389, "admin\r\nredirectdrives:i:1", &cfg, None).is_err());
        assert!(build_rdp_content("10.0.0.1", 3389, "Alice\u{2028}drivestoredirect:s:*", &cfg, None).is_err());
        assert!(build_rdp_content("10.0.0.1", 3389, "Alice\u{2029}authentication level:i:0", &cfg, None).is_err());
        assert!(build_rdp_content("10.0.0.1", 3389, "Alice\tBob", &cfg, None).is_err());
        assert!(build_rdp_content(&"a".repeat(256), 3389, "admin", &cfg, None).is_err());
        assert!(build_rdp_content("10.0.0.1", 0, "admin", &cfg, None).is_err());
        assert!(build_rdp_content("10.0.0.1", 3389, "admin", &cfg, Some("not-hex!")).is_err());
        assert!(build_rdp_content("10.0.0.1", 3389, "admin", &cfg, Some("ABC")).is_err());

        // 严格 TPKT / X.224 帧长一致性检查
        assert!(!is_valid_x224_cc(&[0x03, 0x00, 0x00, 0x0b, 0xff, 0xd0, 0, 0, 0, 0, 0]));
        assert!(is_valid_x224_cc(&[0x03, 0x00, 0x00, 0x0b, 0x06, 0xd0, 0, 0, 0, 0, 0]));
        assert!(is_valid_x224_dr(&[0x03, 0x00, 0x00, 0x0b, 0x06, 0x80, 0, 0, 0, 0, 0]));
    }

    #[tokio::test]
    async fn x224_probe_accepts_rdp_and_rejects_ssh_or_silent() {
        // 1. 模拟标准 RDP X.224 Connection Confirm 响应
        let rdp_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let rdp_port = rdp_listener.local_addr().unwrap().port();
        let rdp_task = tokio::spawn(async move {
            let (mut sock, _) = rdp_listener.accept().await.unwrap();
            let mut req = [0u8; 32];
            let n = sock.read(&mut req).await.unwrap();
            assert!(n >= 11 && req[0] == 0x03 && req[5] == 0xe0);
            let resp: [u8; 19] = [
                0x03, 0x00, 0x00, 0x13, // TPKT v3, len=19
                0x0e, 0xd0,             // X.224 CC
                0x00, 0x00, 0x12, 0x34, 0x00,
                0x02, 0x00, 0x08, 0x00, // RDP_NEG_RSP
                0x02, 0x00, 0x00, 0x00, // PROTOCOL_HYBRID
            ];
            let _ = sock.write_all(&resp).await;
        });
        test_async("127.0.0.1".into(), rdp_port).await.unwrap();
        rdp_task.await.unwrap();

        // 2. 模拟 SSH 横幅：应明确拒绝并说明不是 RDP
        let ssh_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let ssh_port = ssh_listener.local_addr().unwrap().port();
        let ssh_task = tokio::spawn(async move {
            let (mut sock, _) = ssh_listener.accept().await.unwrap();
            let _ = sock.write_all(b"SSH-2.0-OpenSSH_9.6\r\n").await;
            let _ = sock.flush().await;
            // 读走客户端发来的 X.224 请求再关闭，避免 Windows Winsock 因未读缓冲直接发 RST 冲掉横幅。
            let mut drain = [0u8; 64];
            let _ = sock.read(&mut drain).await;
            let _ = sock.shutdown().await;
        });
        let err = test_async("127.0.0.1".into(), ssh_port).await.unwrap_err();
        assert!(err.contains("不是远程桌面"), "unexpected err: {err}");
        ssh_task.await.unwrap();

        // 3. 立即断开（含 RST）且无响应：应返回友好提示
        let drop_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let drop_port = drop_listener.local_addr().unwrap().port();
        let drop_task = tokio::spawn(async move {
            let (sock, _) = drop_listener.accept().await.unwrap();
            drop(sock);
        });
        let err = test_async("127.0.0.1".into(), drop_port).await.unwrap_err();
        assert!(err.contains("未收到 RDP 握手回应"), "unexpected err: {err}");
        drop_task.await.unwrap();
    }

    #[cfg(windows)]
    #[test]
    fn windows_dpapi_roundtrip_matches_utf16le_password() {
        use windows_sys::Win32::{
            Foundation::LocalFree,
            Security::Cryptography::{CRYPT_INTEGER_BLOB, CryptUnprotectData},
        };
        let secret = "P@ssw0rd!测试🔐";
        let hex = platform::protect_password_dpapi(secret).unwrap();
        assert!(!hex.is_empty() && hex.len() % 2 == 0);
        assert!(!hex.contains("P@ss"));

        let mut cipher: Vec<u8> = (0..hex.len())
            .step_by(2)
            .map(|i| u8::from_str_radix(&hex[i..i + 2], 16).unwrap())
            .collect();
        let in_blob = CRYPT_INTEGER_BLOB {
            cbData: cipher.len() as u32,
            pbData: cipher.as_mut_ptr(),
        };
        let mut out_blob = CRYPT_INTEGER_BLOB {
            cbData: 0,
            pbData: std::ptr::null_mut(),
        };
        let ok = unsafe {
            CryptUnprotectData(
                &in_blob,
                std::ptr::null_mut(),
                std::ptr::null(),
                std::ptr::null(),
                std::ptr::null(),
                0,
                &mut out_blob,
            )
        };
        assert_ne!(ok, 0);
        let plain = unsafe {
            std::slice::from_raw_parts(out_blob.pbData, out_blob.cbData as usize)
        };
        let units: Vec<u16> = plain
            .chunks_exact(2)
            .map(|c| u16::from_le_bytes([c[0], c[1]]))
            .collect();
        unsafe { LocalFree(out_blob.pbData.cast()) };
        assert_eq!(String::from_utf16(&units).unwrap(), secret);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn linux_rdp_detection_priority_and_safe_args() {
        use std::os::unix::fs::PermissionsExt as _;
        let dir = std::env::temp_dir().join(format!(
            "vt-rdp-linux-{}-{}",
            std::process::id(),
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap_or_default()
                .as_nanos()
        ));
        fs::create_dir_all(&dir).unwrap();

        // 不可执行文件必须忽略。
        let non_exec = dir.join("remmina");
        fs::write(&non_exec, b"#!/bin/sh\n").unwrap();
        fs::set_permissions(&non_exec, fs::Permissions::from_mode(0o644)).unwrap();
        assert!(platform::detect_in_dirs(&[dir.clone()]).is_none());

        // 有 xfreerdp3 时应被检测到，参数不含密码。
        let xfree = dir.join("xfreerdp3");
        fs::write(&xfree, b"#!/bin/sh\n").unwrap();
        fs::set_permissions(&xfree, fs::Permissions::from_mode(0o755)).unwrap();
        let found = platform::detect_in_dirs(&[dir.clone()]).unwrap();
        assert_eq!(found.name, "FreeRDP 3");
        let rdp_path = Path::new("/tmp/rdp-sample.rdp");
        let args = platform::client_args(found.name, rdp_path);
        assert_eq!(args, vec![std::ffi::OsString::from("/tmp/rdp-sample.rdp")]);

        // remmina 可执行时优先级高于 xfreerdp3，且使用 -c <path>。
        fs::set_permissions(&non_exec, fs::Permissions::from_mode(0o755)).unwrap();
        let found = platform::detect_in_dirs(&[dir.clone()]).unwrap();
        assert_eq!(found.name, "Remmina");
        let args = platform::client_args(found.name, rdp_path);
        assert_eq!(
            args,
            vec![
                std::ffi::OsString::from("-c"),
                std::ffi::OsString::from("/tmp/rdp-sample.rdp")
            ]
        );

        let _ = fs::remove_dir_all(&dir);
    }
}
