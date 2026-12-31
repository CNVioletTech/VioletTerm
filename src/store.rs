//! 本机保存的东西：主机、分组和服务器指纹。密码不在这里，在系统钥匙串里（见 secret.rs）。

use crate::{
    i18n::{self, Lang, LanguagePref},
    theme::ThemeId,
};
use anyhow::{Context as _, Result};
use russh::keys::{HashAlg, PublicKey};
use serde::{Deserialize, Serialize};
use std::{
    fs,
    io::Write as _,
    path::{Path, PathBuf},
    sync::{
        Mutex,
        atomic::{AtomicU64, Ordering},
    },
};

/// 数据目录。测试时用环境变量指到临时目录，免得动到真数据。
/// 正式版首次切换到 `violetterm` 时，若旧 `ssh-tool` 目录存在且新目录不存在，会自动复制迁移并保留旧目录备份。
pub fn data_dir() -> PathBuf {
    if let Some(dir) = std::env::var_os("VIOLETTERM_DATA_DIR")
        .or_else(|| std::env::var_os("SSH_TOOL_DATA_DIR"))
    {
        return PathBuf::from(dir);
    }
    let base = dirs::data_dir().unwrap_or_else(|| PathBuf::from("."));
    let new_dir = base.join("violetterm");
    let old_dir = base.join("ssh-tool");
    static MIGRATED: std::sync::OnceLock<()> = std::sync::OnceLock::new();
    MIGRATED.get_or_init(|| {
        if let Err(err) = migrate_legacy_dir(&old_dir, &new_dir) {
            eprintln!("legacy data migration warning: {err:#}");
        }
    });
    new_dir
}

/// 将旧版 `ssh-tool` 数据目录无损复制到新版 `violetterm` 目录（原子就位，保留旧目录不删除，跳过符号链接与临时 `.rdp`）。
pub fn migrate_legacy_dir(old_dir: &Path, new_dir: &Path) -> Result<bool> {
    if fs::symlink_metadata(new_dir).is_ok() {
        return Ok(false);
    }
    let Ok(meta) = fs::symlink_metadata(old_dir) else {
        return Ok(false);
    };
    if !meta.file_type().is_dir() {
        return Ok(false);
    }
    let Some(parent) = new_dir.parent() else {
        return Ok(false);
    };
    fs::create_dir_all(parent)?;
    static MIGRATE_SEQ: AtomicU64 = AtomicU64::new(1);
    let seq = MIGRATE_SEQ.fetch_add(1, Ordering::Relaxed);
    let staging = parent.join(format!("violetterm.migrating-{}-{seq}", std::process::id()));
    create_private_dir_new(&staging)?;
    let mut copied_files = 0usize;
    let copy_res = copy_legacy_tree(old_dir, &staging, 0, &mut copied_files);
    if let Err(err) = copy_res {
        let _ = fs::remove_dir_all(&staging);
        return Err(err);
    }
    match fs::rename(&staging, new_dir) {
        Ok(()) => Ok(true),
        Err(err) => {
            let _ = fs::remove_dir_all(&staging);
            if new_dir.exists() {
                Ok(false)
            } else {
                Err(err.into())
            }
        }
    }
}

fn create_private_dir_new(dir: &Path) -> Result<()> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::{DirBuilderExt as _, PermissionsExt as _};
        fs::DirBuilder::new().mode(0o700).create(dir)?;
        fs::set_permissions(dir, fs::Permissions::from_mode(0o700))?;
    }
    #[cfg(not(unix))]
    {
        fs::create_dir(dir)?;
    }
    Ok(())
}

pub(crate) fn create_private_dir(dir: &Path) -> Result<()> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::{DirBuilderExt as _, PermissionsExt as _};
        fs::DirBuilder::new().recursive(true).mode(0o700).create(dir)?;
        fs::set_permissions(dir, fs::Permissions::from_mode(0o700))?;
    }
    #[cfg(not(unix))]
    {
        fs::create_dir_all(dir)?;
    }
    Ok(())
}

fn copy_legacy_tree(
    src: &Path,
    dst: &Path,
    depth: usize,
    copied_files: &mut usize,
) -> Result<()> {
    const MAX_DEPTH: usize = 4;
    const MAX_FILE_BYTES: u64 = 32 * 1024 * 1024;
    const MAX_FILES: usize = 512;
    if depth > MAX_DEPTH || *copied_files >= MAX_FILES {
        return Ok(());
    }
    let mut files = Vec::new();
    let mut dirs = Vec::new();
    for entry in fs::read_dir(src)? {
        let entry = entry?;
        let name = entry.file_name();
        let src_path = entry.path();
        let meta = fs::symlink_metadata(&src_path)?;
        let ft = meta.file_type();
        if ft.is_symlink() {
            continue;
        }
        if ft.is_dir() {
            dirs.push((name, src_path));
        } else if ft.is_file() {
            files.push((name, src_path, meta.len()));
        }
    }
    // 优先排序并先复制当前层的核心配置文件（如 hosts.json / settings.json / known_hosts），再递归子目录。
    files.sort_by(|a, b| a.0.cmp(&b.0));
    dirs.sort_by(|a, b| a.0.cmp(&b.0));
    for (name, src_path, len) in files {
        if *copied_files >= MAX_FILES {
            eprintln!("legacy data migration hit {MAX_FILES}-file cap at {}", src.display());
            return Ok(());
        }
        if len > MAX_FILE_BYTES {
            continue;
        }
        if src_path
            .extension()
            .and_then(|e| e.to_str())
            .is_some_and(|e| e.eq_ignore_ascii_case("rdp"))
        {
            continue;
        }
        let bytes = fs::read(&src_path)?;
        write_private_file(&dst.join(&name), &bytes)?;
        *copied_files += 1;
    }
    for (name, src_path) in dirs {
        if *copied_files >= MAX_FILES {
            eprintln!("legacy data migration hit {MAX_FILES}-file cap at {}", src.display());
            return Ok(());
        }
        let dst_path = dst.join(&name);
        create_private_dir(&dst_path)?;
        copy_legacy_tree(&src_path, &dst_path, depth + 1, copied_files)?;
    }
    Ok(())
}

fn write_private_file(path: &Path, bytes: &[u8]) -> Result<()> {
    let mut opts = fs::OpenOptions::new();
    opts.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt as _;
        opts.mode(0o600);
    }
    let mut file = opts.open(path)?;
    file.write_all(bytes)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        file.set_permissions(fs::Permissions::from_mode(0o600))?;
    }
    Ok(())
}

pub const DEFAULT_GROUP: &str = "默认分组";

/// 连接协议。第一版 SSH，第二版 SFTP，第三版新增 Telnet、串口（Serial）与 RDP 远程桌面。
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Protocol {
    #[default]
    Ssh,
    Sftp,
    Telnet,
    Serial,
    Rdp,
}

impl Protocol {
    pub fn label(self) -> &'static str {
        match self {
            Self::Ssh => "SSH",
            Self::Sftp => "SFTP",
            Self::Telnet => "Telnet",
            Self::Serial => i18n::tr("串口", "Serial"),
            Self::Rdp => "RDP",
        }
    }

    pub const fn default_port(self) -> u16 {
        match self {
            Self::Ssh | Self::Sftp => 22,
            Self::Telnet => 23,
            Self::Serial => 0,
            Self::Rdp => 3389,
        }
    }
}

/// RDP 显示尺寸。
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RdpDisplay {
    #[default]
    FullScreen,
    Fit1920x1080,
    Fit1600x900,
    Fit1440x900,
    Fit1280x800,
}

impl RdpDisplay {
    pub fn label(self) -> &'static str {
        match self {
            Self::FullScreen => i18n::tr("全屏", "Full Screen"),
            Self::Fit1920x1080 => "1920 × 1080",
            Self::Fit1600x900 => "1600 × 900",
            Self::Fit1440x900 => "1440 × 900",
            Self::Fit1280x800 => "1280 × 800",
        }
    }

    pub fn summary(self) -> &'static str {
        match self {
            Self::FullScreen => i18n::tr("全屏", "Full Screen"),
            Self::Fit1920x1080 => "1920×1080",
            Self::Fit1600x900 => "1600×900",
            Self::Fit1440x900 => "1440×900",
            Self::Fit1280x800 => "1280×800",
        }
    }

    pub const fn dimensions(self) -> Option<(u16, u16)> {
        match self {
            Self::FullScreen => None,
            Self::Fit1920x1080 => Some((1920, 1080)),
            Self::Fit1600x900 => Some((1600, 900)),
            Self::Fit1440x900 => Some((1440, 900)),
            Self::Fit1280x800 => Some((1280, 800)),
        }
    }
}

/// 仅 `Protocol::Rdp` 使用的远程桌面参数。
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct RdpConfig {
    pub display: RdpDisplay,
    pub clipboard: bool,
    pub admin_session: bool,
}

impl Default for RdpConfig {
    fn default() -> Self {
        Self {
            display: RdpDisplay::FullScreen,
            clipboard: true,
            admin_session: false,
        }
    }
}

/// 串口校验位。
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SerialParity {
    #[default]
    None,
    Odd,
    Even,
}

impl SerialParity {
    pub const fn short(self) -> char {
        match self {
            Self::None => 'N',
            Self::Odd => 'O',
            Self::Even => 'E',
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::None => i18n::tr("无校验（None）", "None"),
            Self::Odd => i18n::tr("奇校验（Odd）", "Odd"),
            Self::Even => i18n::tr("偶校验（Even）", "Even"),
        }
    }
}

/// 串口流控方式。
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SerialFlow {
    #[default]
    None,
    RtsCts,
    XonXoff,
}

impl SerialFlow {
    pub fn label(self) -> &'static str {
        match self {
            Self::None => i18n::tr("无流控", "None"),
            Self::RtsCts => i18n::tr("硬件流控（RTS/CTS）", "Hardware (RTS/CTS)"),
            Self::XonXoff => i18n::tr("软件流控（XON/XOFF）", "Software (XON/XOFF)"),
        }
    }
}

/// 串口参数，默认 9600 8N1 无流控（交换机/路由器 Console 标准参数）。
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct SerialConfig {
    pub baud: u32,
    pub data_bits: u8,
    pub parity: SerialParity,
    pub stop_bits: u8,
    pub flow: SerialFlow,
}

impl Default for SerialConfig {
    fn default() -> Self {
        Self {
            baud: 9600,
            data_bits: 8,
            parity: SerialParity::None,
            stop_bits: 1,
            flow: SerialFlow::None,
        }
    }
}

impl SerialConfig {
    pub fn sanitize(&mut self) {
        if self.baud == 0 || self.baud > 4_000_000 {
            self.baud = 9600;
        }
        if !matches!(self.data_bits, 7 | 8) {
            self.data_bits = 8;
        }
        if !matches!(self.stop_bits, 1 | 2) {
            self.stop_bits = 1;
        }
    }

    /// 简短参数标签，例如 `9600 8N1`。
    pub fn summary(&self) -> String {
        format!("{} {}{}{}", self.baud, self.data_bits, self.parity.short(), self.stop_bits)
    }
}

/// 代理协议类型。
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ProxyKind {
    #[default]
    Socks5,
    Http,
}

impl ProxyKind {
    pub fn label(self) -> &'static str {
        match self {
            Self::Socks5 => "SOCKS5",
            Self::Http => "HTTP",
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Socks5 => "socks5",
            Self::Http => "http",
        }
    }
}

/// 一条保存好的代理配置。密码不在配置文件里，在系统钥匙串里（见 secret.rs）。
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Proxy {
    /// 保存时由 HostStore 编号，0 表示还没保存过。
    pub id: u64,
    pub name: String,
    #[serde(default)]
    pub kind: ProxyKind,
    pub addr: String,
    pub port: u16,
    #[serde(default)]
    pub user: String,
    /// 是否在系统钥匙串里存了这条代理的密码。
    #[serde(default)]
    pub has_password: bool,
}

pub const DEFAULT_KEEPALIVE_SECS: u16 = 30;
pub const MAX_KEEPALIVE_SECS: u16 = 3600;
pub const MAX_JUMP_HOPS: usize = 8;

pub const MAX_BOOKMARKS: usize = 32;

/// 清洗并去重 SFTP 路径书签（最多保留 32 条，拦截空串、超长与控制字符）。
pub(crate) fn sanitize_bookmarks(list: &mut Vec<String>) {
    let mut seen = std::collections::HashSet::new();
    let mut clean = Vec::new();
    for raw in list.drain(..) {
        let trimmed = raw.trim();
        if trimmed.is_empty()
            || trimmed.len() > 1024
            || trimmed.chars().any(|c| c.is_control())
        {
            continue;
        }
        if seen.insert(trimmed.to_string()) {
            clean.push(trimmed.to_string());
            if clean.len() >= MAX_BOOKMARKS {
                break;
            }
        }
    }
    *list = clean;
}

/// 仅 `Protocol::Ssh` / `Protocol::Sftp` 使用的进阶连接选项（跳板机、Agent 转发、2FA TOTP 标记、心跳、自动重连与常用路径书签）。
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct SshOptions {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub jump_id: Option<u64>,
    #[serde(default)]
    pub forward_agent: bool,
    #[serde(default)]
    pub has_totp: bool,
    /// `None` 表示默认 30 秒；`Some(0)` 表示关闭心跳；`Some(1..=3600)` 表示自定义秒数。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub keepalive_secs: Option<u16>,
    #[serde(default)]
    pub auto_reconnect: bool,
    /// 该主机的远端 SFTP 路径书签。
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub bookmarks: Vec<String>,
}

impl SshOptions {
    pub fn is_default(&self) -> bool {
        self.jump_id.is_none()
            && !self.forward_agent
            && !self.has_totp
            && self.keepalive_secs.is_none()
            && !self.auto_reconnect
            && self.bookmarks.is_empty()
    }

    pub fn normalized(mut self) -> Option<Self> {
        self.keepalive_secs = match self.keepalive_secs {
            Some(DEFAULT_KEEPALIVE_SECS) | None => None,
            Some(secs) => Some(secs.min(MAX_KEEPALIVE_SECS)),
        };
        if self.jump_id == Some(0) {
            self.jump_id = None;
        }
        sanitize_bookmarks(&mut self.bookmarks);
        (!self.is_default()).then_some(self)
    }

    pub fn effective_keepalive_secs(&self) -> u16 {
        self.keepalive_secs
            .unwrap_or(DEFAULT_KEEPALIVE_SECS)
            .min(MAX_KEEPALIVE_SECS)
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum JumpChainError {
    Cycle,
    Missing(u64),
    InvalidProtocol(String),
    TooDeep,
}

impl JumpChainError {
    pub fn message(&self) -> String {
        match self {
            Self::Cycle => i18n::tr(
                "跳板机链路存在环形引用，请调整跳板主机",
                "Jump host chain contains a cycle. Please choose another jump host.",
            )
            .into(),
            Self::Missing(id) => match i18n::live() {
                Lang::ZhCn => format!("找不到指定的跳板主机（#{id}）"),
                Lang::En => format!("Jump host not found (#{id})"),
            },
            Self::InvalidProtocol(name) => match i18n::live() {
                Lang::ZhCn => format!("跳板主机「{name}」必须是 SSH 协议"),
                Lang::En => format!("Jump host \"{name}\" must use the SSH protocol"),
            },
            Self::TooDeep => match i18n::live() {
                Lang::ZhCn => format!("跳板机级数超过上限（最多 {MAX_JUMP_HOPS} 跳）"),
                Lang::En => format!("Jump host chain exceeds maximum depth ({MAX_JUMP_HOPS} hops)"),
            },
        }
    }
}

/// 用什么登录。密码、密钥口令与 TOTP 密钥都不在这里，只在系统钥匙串里（见 secret.rs）。
#[derive(Clone, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Auth {
    #[default]
    Password,
    /// 密钥文件的位置。只记位置，不抄内容。
    Key(String),
    /// 本机 SSH Agent（Mac/Unix 读 SSH_AUTH_SOCK，Windows 读 openssh-ssh-agent 命名管道 / Pageant）。
    Agent,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ForwardKind {
    #[default]
    Local,
    Remote,
    Dynamic,
}

impl ForwardKind {
    pub fn label(self) -> &'static str {
        match self {
            Self::Local => i18n::tr("本地 -L", "Local -L"),
            Self::Remote => i18n::tr("远程 -R", "Remote -R"),
            Self::Dynamic => i18n::tr("动态 -D", "Dynamic -D"),
        }
    }
}

/// 一条可保存的 SSH 端口转发规则。
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ForwardRule {
    /// 保存时由 HostStore 编号，0 表示还没保存过。
    pub id: u64,
    pub name: String,
    pub host_id: u64,
    #[serde(default)]
    pub kind: ForwardKind,
    /// Local / Dynamic 是本机监听地址；Remote 是服务器监听地址。默认 127.0.0.1。
    #[serde(default)]
    pub bind_addr: String,
    /// Local / Dynamic 是本地端口；Remote 是服务器监听端口。
    pub bind_port: u16,
    /// Local 是远程目标地址；Remote 是本机目标地址；Dynamic 留空。
    #[serde(default)]
    pub target_addr: String,
    /// Local 是远程目标端口；Remote 是本机目标端口；Dynamic 为 0。
    #[serde(default)]
    pub target_port: u16,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Host {
    /// 保存时由 HostStore 编号，0 表示还没保存过。
    pub id: u64,
    pub name: String,
    pub addr: String,
    pub port: u16,
    pub user: String,
    pub group: String,
    #[serde(default)]
    pub protocol: Protocol,
    #[serde(default)]
    pub proxy_id: Option<u64>,
    #[serde(default)]
    pub auth: Auth,
    /// 仅 `Protocol::Serial` 使用的串口参数。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub serial: Option<SerialConfig>,
    /// 仅 `Protocol::Rdp` 使用的远程桌面参数。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rdp: Option<RdpConfig>,
    /// 仅 `Protocol::Ssh` / `Protocol::Sftp` 使用的跳板机、Agent 转发、2FA、心跳与自动重连参数。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ssh: Option<SshOptions>,
    /// 密码或口令要不要存进系统钥匙串。
    #[serde(default)]
    pub remember: bool,
    /// 上次连上的时间，从 1970 年起的秒数。
    #[serde(default)]
    pub last: Option<u64>,
}

impl Host {
    pub fn ssh_opts(&self) -> SshOptions {
        self.ssh.clone().unwrap_or_default()
    }
}

/// 先写到旁边的唯一临时文件再改名，写到一半断电也不会弄坏原文件，并发写也不互撞。
pub(crate) fn write_atomic(path: &Path, bytes: &[u8]) -> Result<()> {
    static NEXT_TMP: AtomicU64 = AtomicU64::new(1);
    if let Some(dir) = path.parent()
        && !dir.as_os_str().is_empty()
        && !dir.exists()
    {
        create_private_dir(dir)?;
    }
    let seq = NEXT_TMP.fetch_add(1, Ordering::Relaxed);
    let pid = std::process::id();
    let base = path.file_name().and_then(|n| n.to_str()).unwrap_or("data");
    let tmp = path.with_file_name(format!("{base}.{pid}.{seq}.tmp"));
    let mut opts = fs::OpenOptions::new();
    opts.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt as _;
        opts.mode(0o600);
    }
    let mut file = opts.open(&tmp)?;
    file.write_all(bytes)?;
    file.sync_all()?;
    drop(file);
    if let Err(err) = fs::rename(&tmp, path) {
        let _ = fs::remove_file(&tmp);
        return Err(err.into());
    }
    Ok(())
}

#[derive(Clone, Default, Serialize, Deserialize)]
struct Saved {
    next_id: u64,
    /// 除了“默认分组”以外的分组，空的也留着。
    groups: Vec<String>,
    hosts: Vec<Host>,
    #[serde(default)]
    next_proxy_id: u64,
    #[serde(default)]
    proxies: Vec<Proxy>,
    #[serde(default)]
    next_forward_id: u64,
    #[serde(default)]
    forwards: Vec<ForwardRule>,
}

/// 把 `[::1]` 这样的方括号 IPv6 规范成裸地址 `::1`，其它地址只去首尾空白。
pub fn normalize_addr(raw: &str) -> String {
    let s = raw.trim();
    if let Some(inner) = s.strip_prefix('[').and_then(|rest| rest.strip_suffix(']'))
        && inner.parse::<std::net::Ipv6Addr>().is_ok()
    {
        return inner.to_string();
    }
    s.to_string()
}

/// RDP 用户名里禁止出现的字符：任何控制字符、Unicode 行/段分隔符、BOM 以及除普通空格外的空白符。
pub fn is_bad_rdp_user_char(c: char) -> bool {
    c.is_control()
        || matches!(c, '\u{2028}' | '\u{2029}' | '\u{FEFF}')
        || (c.is_whitespace() && c != ' ')
}

/// 校验监听/目标主机地址（接受合法 IPv4/IPv6 或干净域名，拒绝带端口、空格、控制字符或 Shell 特殊符号）。
pub fn is_valid_host_addr(raw: &str) -> bool {
    let s = normalize_addr(raw);
    if s.is_empty() || s.chars().any(|c| c.is_whitespace() || c.is_control()) {
        return false;
    }
    if s.parse::<std::net::IpAddr>().is_ok() {
        return true;
    }
    !s.chars().any(|c| {
        matches!(
            c,
            ':' | '/' | '[' | ']' | '\\' | '\'' | '"' | ';' | '|' | '&' | '$' | '`' | '<' | '>' | '*'
        )
    })
}

/// 防手改文件或云端旧数据造成编号倒退、重复/零编号、坏代理字段或悬空引用。
fn sanitize_saved(saved: &mut Saved) {
    let mut clean_groups = Vec::new();
    let mut seen_groups = std::collections::HashSet::new();
    for g in saved.groups.drain(..) {
        let g = g.trim().to_string();
        if !g.is_empty() && g != DEFAULT_GROUP && seen_groups.insert(g.clone()) {
            clean_groups.push(g);
        }
    }
    saved.groups = clean_groups;

    let max_host = saved.hosts.iter().map(|h| h.id).max().unwrap_or(0);
    saved.next_id = saved.next_id.max(max_host);

    saved.proxies.retain(|p| {
        let addr = normalize_addr(&p.addr);
        p.port > 0
            && !addr.is_empty()
            && !addr.chars().any(|c| c.is_whitespace() || c.is_control())
    });
    let max_proxy = saved.proxies.iter().map(|p| p.id).max().unwrap_or(0);
    saved.next_proxy_id = saved.next_proxy_id.max(max_proxy);
    let mut seen_proxies = std::collections::HashSet::new();
    for proxy in &mut saved.proxies {
        proxy.addr = normalize_addr(&proxy.addr);
        if proxy.name.trim().is_empty() {
            proxy.name = format!("{}:{}", proxy.addr, proxy.port);
        }
        if proxy.user.is_empty() {
            proxy.has_password = false;
        }
        if proxy.id == 0 || !seen_proxies.insert(proxy.id) {
            saved.next_proxy_id += 1;
            proxy.id = saved.next_proxy_id;
            seen_proxies.insert(proxy.id);
        }
    }
    let mut seen_hosts = std::collections::HashSet::new();
    for host in &mut saved.hosts {
        if host.id == 0 || !seen_hosts.insert(host.id) {
            saved.next_id += 1;
            host.id = saved.next_id;
            seen_hosts.insert(host.id);
        }
        host.group = host.group.trim().to_string();
        if host.group.is_empty() {
            host.group = DEFAULT_GROUP.into();
        } else if host.group != DEFAULT_GROUP && seen_groups.insert(host.group.clone()) {
            saved.groups.push(host.group.clone());
        }
        if let Some(pid) = host.proxy_id
            && !seen_proxies.contains(&pid)
        {
            host.proxy_id = None;
        }
        match host.protocol {
            Protocol::Serial => {
                host.addr = host
                    .addr
                    .trim()
                    .chars()
                    .filter(|c| !c.is_control())
                    .collect();
                host.port = 0;
                host.user.clear();
                host.proxy_id = None;
                host.auth = Auth::Password;
                host.remember = false;
                let mut cfg = host.serial.take().unwrap_or_default();
                cfg.sanitize();
                host.serial = Some(cfg);
                host.rdp = None;
                host.ssh = None;
            }
            Protocol::Telnet => {
                host.addr = normalize_addr(&host.addr);
                if host.port == 0 {
                    host.port = Protocol::Telnet.default_port();
                }
                host.user.clear();
                host.auth = Auth::Password;
                host.remember = false;
                host.serial = None;
                host.rdp = None;
                host.ssh = None;
            }
            Protocol::Rdp => {
                host.addr = normalize_addr(&host.addr);
                if host.port == 0 {
                    host.port = Protocol::Rdp.default_port();
                }
                let cleaned: String = host
                    .user
                    .trim()
                    .chars()
                    .filter(|&c| !is_bad_rdp_user_char(c))
                    .collect();
                let mut end = cleaned.len().min(256);
                while !cleaned.is_char_boundary(end) {
                    end -= 1;
                }
                host.user = cleaned[..end].to_string();
                host.proxy_id = None;
                host.auth = Auth::Password;
                host.serial = None;
                host.rdp = Some(host.rdp.take().unwrap_or_default());
                host.ssh = None;
            }
            Protocol::Ssh | Protocol::Sftp => {
                host.addr = normalize_addr(&host.addr);
                if host.port == 0 {
                    host.port = host.protocol.default_port();
                }
                if host.auth == Auth::Agent {
                    host.remember = false;
                }
                host.serial = None;
                host.rdp = None;
                if let Some(mut opts) = host.ssh.take() {
                    if host.protocol == Protocol::Sftp {
                        opts.forward_agent = false;
                    }
                    host.ssh = opts.normalized();
                }
            }
        }
    }
    // 第二遍校验跳板机引用：必须指向存在且为 SSH 协议的其它主机，无环且级数 <= MAX_JUMP_HOPS。
    sanitize_jump_chains(&mut saved.hosts);
    let valid_hosts: std::collections::HashSet<u64> =
        saved.hosts.iter().map(|h| h.id).collect();
    saved.forwards.retain(|f| {
        let bind_ok = f.bind_addr.trim().is_empty() || is_valid_host_addr(&f.bind_addr);
        let target_ok = match f.kind {
            ForwardKind::Dynamic => true,
            ForwardKind::Local | ForwardKind::Remote => {
                f.target_port > 0 && is_valid_host_addr(&f.target_addr)
            }
        };
        valid_hosts.contains(&f.host_id) && f.bind_port > 0 && bind_ok && target_ok
    });
    let max_forward = saved.forwards.iter().map(|f| f.id).max().unwrap_or(0);
    saved.next_forward_id = saved.next_forward_id.max(max_forward);
    let mut seen_forwards = std::collections::HashSet::new();
    for rule in &mut saved.forwards {
        let bind = normalize_addr(&rule.bind_addr);
        rule.bind_addr = if bind.is_empty() { "127.0.0.1".into() } else { bind };
        if rule.kind == ForwardKind::Dynamic {
            rule.target_addr.clear();
            rule.target_port = 0;
        } else {
            rule.target_addr = normalize_addr(&rule.target_addr);
        }
        if rule.name.trim().is_empty() {
            rule.name = match rule.kind {
                ForwardKind::Dynamic => format!("SOCKS5 :{}", rule.bind_port),
                _ => format!(":{} → :{}", rule.bind_port, rule.target_port),
            };
        }
        if rule.id == 0 || !seen_forwards.insert(rule.id) {
            saved.next_forward_id += 1;
            rule.id = saved.next_forward_id;
            seen_forwards.insert(rule.id);
        }
    }
}

fn sanitize_single_host(host: &mut Host, valid_proxies: &std::collections::HashSet<u64>) {
    host.group = host.group.trim().to_string();
    if host.group.is_empty() {
        host.group = DEFAULT_GROUP.into();
    }
    if let Some(pid) = host.proxy_id
        && !valid_proxies.contains(&pid)
    {
        host.proxy_id = None;
    }
    match host.protocol {
        Protocol::Serial => {
            host.addr = host
                .addr
                .trim()
                .chars()
                .filter(|c| !c.is_control())
                .collect();
            host.port = 0;
            host.user.clear();
            host.proxy_id = None;
            host.auth = Auth::Password;
            host.remember = false;
            let mut cfg = host.serial.take().unwrap_or_default();
            cfg.sanitize();
            host.serial = Some(cfg);
            host.rdp = None;
            host.ssh = None;
        }
        Protocol::Telnet => {
            host.addr = normalize_addr(&host.addr);
            if host.port == 0 {
                host.port = Protocol::Telnet.default_port();
            }
            host.user.clear();
            host.auth = Auth::Password;
            host.remember = false;
            host.serial = None;
            host.rdp = None;
            host.ssh = None;
        }
        Protocol::Rdp => {
            host.addr = normalize_addr(&host.addr);
            if host.port == 0 {
                host.port = Protocol::Rdp.default_port();
            }
            let cleaned: String = host
                .user
                .trim()
                .chars()
                .filter(|&c| !is_bad_rdp_user_char(c))
                .collect();
            let mut end = cleaned.len().min(256);
            while !cleaned.is_char_boundary(end) {
                end -= 1;
            }
            host.user = cleaned[..end].to_string();
            host.proxy_id = None;
            host.auth = Auth::Password;
            host.serial = None;
            host.rdp = Some(host.rdp.take().unwrap_or_default());
            host.ssh = None;
        }
        Protocol::Ssh | Protocol::Sftp => {
            host.addr = normalize_addr(&host.addr);
            if host.port == 0 {
                host.port = host.protocol.default_port();
            }
            if host.auth == Auth::Agent {
                host.remember = false;
            }
            host.serial = None;
            host.rdp = None;
            if let Some(mut opts) = host.ssh.take() {
                if host.protocol == Protocol::Sftp {
                    opts.forward_agent = false;
                }
                host.ssh = opts.normalized();
            }
        }
    }
}

/// 校验并清理所有无效的跳板机引用（目标不存在、非 SSH、成环或超出级数上限）。
pub(crate) fn sanitize_jump_chains(hosts: &mut [Host]) {
    let bad_jump_ids: Vec<u64> = hosts
        .iter()
        .filter_map(|h| {
            let jid = h.ssh.as_ref()?.jump_id?;
            if resolve_jump_chain_slice(hosts, Some(jid), h.id).is_err() {
                Some(h.id)
            } else {
                None
            }
        })
        .collect();
    if !bad_jump_ids.is_empty() {
        for host in hosts {
            if bad_jump_ids.contains(&host.id)
                && let Some(mut opts) = host.ssh.take()
            {
                opts.jump_id = None;
                host.ssh = opts.normalized();
            }
        }
    }
}

fn resolve_jump_chain_slice(
    hosts: &[Host],
    jump_id: Option<u64>,
    self_id: u64,
) -> std::result::Result<Vec<Host>, JumpChainError> {
    let mut visited = std::collections::HashSet::new();
    if self_id != 0 {
        visited.insert(self_id);
    }
    let mut cur = jump_id;
    let mut rev_chain = Vec::new();
    while let Some(id) = cur {
        if !visited.insert(id) {
            return Err(JumpChainError::Cycle);
        }
        if rev_chain.len() >= MAX_JUMP_HOPS {
            return Err(JumpChainError::TooDeep);
        }
        let Some(hop) = hosts.iter().find(|h| h.id == id) else {
            return Err(JumpChainError::Missing(id));
        };
        if hop.protocol != Protocol::Ssh {
            return Err(JumpChainError::InvalidProtocol(hop.name.clone()));
        }
        rev_chain.push(hop.clone());
        cur = hop.ssh.as_ref().and_then(|s| s.jump_id);
    }
    rev_chain.reverse();
    Ok(rev_chain)
}

/// 主机、分组和代理。每次改动都先写进文件，写成了才算数。
pub struct HostStore {
    path: PathBuf,
    saved: Saved,
}

impl HostStore {
    pub fn open(dir: &Path) -> Result<Self> {
        let path = dir.join("hosts.json");
        let mut saved: Saved = match fs::read(&path) {
            Ok(bytes) => serde_json::from_slice(&bytes).with_context(|| match i18n::live() {
                Lang::ZhCn => format!("主机列表读不懂：{}", path.display()),
                Lang::En => format!("Cannot parse host list: {}", path.display()),
            })?,
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => Saved::default(),
            Err(err) => return Err(err.into()),
        };
        sanitize_saved(&mut saved);
        Ok(Self { path, saved })
    }

    /// 供端到端加密云同步导出当前全部主机、分组、代理与端口转发规则。
    pub fn export_sync(&self) -> (Vec<String>, Vec<Host>, Vec<Proxy>, Vec<ForwardRule>) {
        (
            self.saved.groups.clone(),
            self.saved.hosts.clone(),
            self.saved.proxies.clone(),
            self.saved.forwards.clone(),
        )
    }

    /// 用云端或合并后的全量配置原子替换本机主机库，并执行与打开文件相同的合法性清洗。
    pub fn replace_all(
        &mut self,
        groups: Vec<String>,
        hosts: Vec<Host>,
        proxies: Vec<Proxy>,
        forwards: Vec<ForwardRule>,
    ) -> Result<()> {
        let mut next = Saved {
            next_id: 0,
            groups,
            hosts,
            next_proxy_id: 0,
            proxies,
            next_forward_id: 0,
            forwards,
        };
        sanitize_saved(&mut next);
        write_atomic(&self.path, &serde_json::to_vec_pretty(&next)?)?;
        self.saved = next;
        Ok(())
    }

    pub fn empty(dir: &Path) -> Self {
        Self {
            path: dir.join("hosts.json"),
            saved: Saved::default(),
        }
    }

    fn change<T>(&mut self, edit: impl FnOnce(&mut Saved) -> T) -> Result<T> {
        let mut next = self.saved.clone();
        let out = edit(&mut next);
        write_atomic(&self.path, &serde_json::to_vec_pretty(&next)?)?;
        self.saved = next;
        Ok(out)
    }

    pub fn hosts(&self) -> &[Host] {
        &self.saved.hosts
    }

    pub fn get(&self, id: u64) -> Option<&Host> {
        self.saved.hosts.iter().find(|host| host.id == id)
    }

    /// 按“本机 → 第一跳 → ... → 直接上级跳板”顺序解析跳板机链，拦截环路、不存在、非 SSH 或超深链路。
    pub fn resolve_jump_chain(
        &self,
        jump_id: Option<u64>,
        self_id: u64,
    ) -> std::result::Result<Vec<Host>, JumpChainError> {
        resolve_jump_chain_slice(&self.saved.hosts, jump_id, self_id)
    }

    pub fn would_create_jump_cycle(&self, self_id: u64, candidate_jump_id: u64) -> bool {
        self.resolve_jump_chain(Some(candidate_jump_id), self_id)
            .is_err()
    }

    pub fn hosts_jumping_via(&self, jump_id: u64) -> usize {
        self.saved
            .hosts
            .iter()
            .filter(|h| h.ssh.as_ref().and_then(|s| s.jump_id) == Some(jump_id))
            .count()
    }

    /// 所有分组和各有几台，默认分组排第一。
    pub fn groups(&self) -> Vec<(String, usize)> {
        let count = |name: &str| self.saved.hosts.iter().filter(|h| h.group == name).count();
        std::iter::once(DEFAULT_GROUP)
            .chain(self.saved.groups.iter().map(String::as_str))
            .map(|name| (name.to_string(), count(name)))
            .collect()
    }

    /// 连上过的主机，最近的在前。
    pub fn recent(&self) -> Vec<&Host> {
        let mut recent: Vec<_> = self.saved.hosts.iter().filter(|h| h.last.is_some()).collect();
        recent.sort_by_key(|host| std::cmp::Reverse(host.last));
        recent
    }

    /// 新主机（编号 0）加到最后，老主机原地替换。返回带编号的主机。
    pub fn put(&mut self, mut host: Host) -> Result<Host> {
        self.change(|saved| {
            if host.group != DEFAULT_GROUP && !saved.groups.contains(&host.group) {
                saved.groups.push(host.group.clone());
            }
            match saved.hosts.iter_mut().find(|h| h.id == host.id) {
                Some(old) => *old = host.clone(),
                None => {
                    saved.next_id += 1;
                    host.id = saved.next_id;
                    saved.hosts.push(host.clone());
                }
            }
            sanitize_jump_chains(&mut saved.hosts);
            host
        })
    }

    /// 批量新增主机（导入配置用），逐台清洗校验且只原子写盘一次。
    pub fn put_many(&mut self, hosts: Vec<Host>) -> Result<Vec<Host>> {
        if hosts.is_empty() {
            return Ok(Vec::new());
        }
        self.change(|saved| {
            let valid_proxies: std::collections::HashSet<u64> =
                saved.proxies.iter().map(|p| p.id).collect();
            let mut added_ids = Vec::with_capacity(hosts.len());
            for mut host in hosts {
                let addr_ok = match host.protocol {
                    Protocol::Serial => {
                        let trimmed = host.addr.trim();
                        !trimmed.is_empty()
                            && trimmed.len() <= 128
                            && !trimmed.chars().any(|c| c.is_whitespace() || c.is_control())
                    }
                    _ => is_valid_host_addr(&normalize_addr(&host.addr)),
                };
                if !addr_ok {
                    continue;
                }
                sanitize_single_host(&mut host, &valid_proxies);
                if host.group != DEFAULT_GROUP && !saved.groups.contains(&host.group) {
                    saved.groups.push(host.group.clone());
                }
                saved.next_id += 1;
                host.id = saved.next_id;
                added_ids.push(host.id);
                saved.hosts.push(host);
            }
            sanitize_jump_chains(&mut saved.hosts);
            added_ids
                .into_iter()
                .filter_map(|id| saved.hosts.iter().find(|h| h.id == id).cloned())
                .collect()
        })
    }

    /// 批量绑定导入主机的跳板关系（(目标主机编号, 跳板主机编号)），统一校验协议、环与跳数上限。
    pub fn bind_imported_jumps(&mut self, links: &[(u64, u64)]) -> Result<()> {
        if links.is_empty() {
            return Ok(());
        }
        self.change(|saved| {
            for &(host_id, jump_id) in links {
                if host_id == jump_id {
                    continue;
                }
                let valid_jump = saved
                    .hosts
                    .iter()
                    .any(|h| h.id == jump_id && matches!(h.protocol, Protocol::Ssh));
                if !valid_jump {
                    continue;
                }
                if let Some(host) = saved.hosts.iter_mut().find(|h| h.id == host_id) {
                    if !matches!(host.protocol, Protocol::Ssh | Protocol::Sftp) {
                        continue;
                    }
                    let mut opts = host.ssh.take().unwrap_or_default();
                    opts.jump_id = Some(jump_id);
                    host.ssh = opts.normalized();
                }
            }
            sanitize_jump_chains(&mut saved.hosts);
        })
    }

    /// 照着一台再加一台，紧挨着放在它下面。没有这台就什么都不做。
    pub fn duplicate(&mut self, id: u64) -> Result<Option<Host>> {
        let Some(at) = self.saved.hosts.iter().position(|host| host.id == id) else {
            return Ok(None);
        };
        let base = match i18n::live() {
            Lang::ZhCn => format!("{} 副本", self.saved.hosts[at].name),
            Lang::En => format!("{} Copy", self.saved.hosts[at].name),
        };
        let name = std::iter::once(base.clone())
            .chain((2..).map(|n| format!("{base} {n}")))
            .find(|name| self.saved.hosts.iter().all(|host| host.name != *name));
        self.change(|saved| {
            saved.next_id += 1;
            let copy = Host {
                id: saved.next_id,
                name: name.unwrap_or(base),
                last: None,
                ..saved.hosts[at].clone()
            };
            saved.hosts.insert(at + 1, copy.clone());
            Some(copy)
        })
    }

    pub fn remove(&mut self, id: u64) -> Result<()> {
        self.change(|saved| {
            saved.hosts.retain(|host| host.id != id);
            for host in &mut saved.hosts {
                if let Some(mut opts) = host.ssh.take() {
                    if opts.jump_id == Some(id) {
                        opts.jump_id = None;
                    }
                    host.ssh = opts.normalized();
                }
            }
            saved.forwards.retain(|rule| rule.host_id != id);
        })
    }

    pub fn touch(&mut self, id: u64, now: u64) -> Result<()> {
        self.change(|saved| {
            if let Some(host) = saved.hosts.iter_mut().find(|h| h.id == id) {
                host.last = Some(now);
            }
        })
    }

    /// 名字空着或已经有了就不加，返回 false。
    pub fn add_group(&mut self, name: &str) -> Result<bool> {
        if name.is_empty() || self.groups().iter().any(|(have, _)| have == name) {
            return Ok(false);
        }
        self.change(|saved| saved.groups.push(name.to_string()))?;
        Ok(true)
    }

    /// 默认分组不能改名；新名字空着或和别的分组重名也不行，返回 false。
    pub fn rename_group(&mut self, old: &str, new: &str) -> Result<bool> {
        let taken = self.groups().iter().any(|(have, _)| have == new);
        if old == DEFAULT_GROUP || new.is_empty() || taken {
            return Ok(false);
        }
        self.change(|saved| {
            saved.groups.iter_mut().filter(|g| *g == old).for_each(|g| *g = new.to_string());
            for host in saved.hosts.iter_mut().filter(|h| h.group == old) {
                host.group = new.to_string();
            }
        })?;
        Ok(true)
    }

    /// 删分组不删主机，里面的主机挪到默认分组。
    pub fn remove_group(&mut self, name: &str) -> Result<()> {
        self.change(|saved| {
            saved.groups.retain(|group| group != name);
            for host in saved.hosts.iter_mut().filter(|h| h.group == name) {
                host.group = DEFAULT_GROUP.to_string();
            }
        })
    }

    pub fn proxies(&self) -> &[Proxy] {
        &self.saved.proxies
    }

    pub fn proxy(&self, id: u64) -> Option<&Proxy> {
        self.saved.proxies.iter().find(|proxy| proxy.id == id)
    }

    pub fn hosts_using_proxy(&self, id: u64) -> usize {
        self.saved.hosts.iter().filter(|host| host.proxy_id == Some(id)).count()
    }

    /// 新代理（编号 0）加到最后，老代理原地替换。返回带编号的代理。
    pub fn put_proxy(&mut self, mut proxy: Proxy) -> Result<Proxy> {
        self.change(|saved| {
            match saved.proxies.iter_mut().find(|p| p.id == proxy.id && proxy.id != 0) {
                Some(old) => *old = proxy.clone(),
                None => {
                    saved.next_proxy_id += 1;
                    proxy.id = saved.next_proxy_id;
                    saved.proxies.push(proxy.clone());
                }
            }
            proxy
        })
    }

    /// 删掉一条代理，同时把引用它的主机改成“不使用代理”，同一次原子落盘。
    pub fn remove_proxy(&mut self, id: u64) -> Result<()> {
        self.change(|saved| {
            saved.proxies.retain(|proxy| proxy.id != id);
            for host in saved.hosts.iter_mut().filter(|h| h.proxy_id == Some(id)) {
                host.proxy_id = None;
            }
        })
    }

    pub fn forwards(&self) -> &[ForwardRule] {
        &self.saved.forwards
    }

    pub fn forward(&self, id: u64) -> Option<&ForwardRule> {
        self.saved.forwards.iter().find(|rule| rule.id == id)
    }

    pub fn forwards_using_host(&self, host_id: u64) -> usize {
        self.saved.forwards.iter().filter(|rule| rule.host_id == host_id).count()
    }

    pub fn put_forward(&mut self, mut rule: ForwardRule) -> Result<ForwardRule> {
        self.change(|saved| {
            if rule.id != 0
                && let Some(slot) = saved.forwards.iter_mut().find(|r| r.id == rule.id)
            {
                *slot = rule.clone();
                return rule;
            }
            saved.next_forward_id += 1;
            rule.id = saved.next_forward_id;
            saved.forwards.push(rule.clone());
            rule
        })
    }

    pub fn remove_forward(&mut self, id: u64) -> Result<()> {
        self.change(|saved| saved.forwards.retain(|rule| rule.id != id))
    }
}

pub fn sanitize_shortcut_group(raw: &str) -> String {
    let cleaned: String = raw
        .trim()
        .chars()
        .filter(|c| !c.is_control() && !crate::ai::is_hidden_spoof_char(*c))
        .take(36)
        .collect();
    cleaned.trim().to_string()
}

/// 一条快捷命令。不加密，弹窗里说清楚了别写密码。
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct Shortcut {
    /// 保存时由 ShortcutStore 编号，0 表示还没保存过。
    pub id: u64,
    /// 可以空着，那就显示命令本身。
    pub name: String,
    pub command: String,
    /// 可选分组标签（为空表示未分组；向下兼容旧版 shortcuts.json）。
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub group: String,
}

impl Shortcut {
    pub fn label(&self) -> &str {
        if self.name.is_empty() { &self.command } else { &self.name }
    }

    /// 填进终端的样子。文件可能被人手改过，换行一定要去掉，不然填进去就等于按了回车。
    pub fn line(&self) -> String {
        self.command.replace(char::is_control, " ")
    }
}

#[derive(Clone, Serialize, Deserialize)]
struct Shortcuts {
    next_id: u64,
    list: Vec<Shortcut>,
}

impl Default for Shortcuts {
    fn default() -> Self {
        let list = ["df -h", "free -h", "uptime", "ls -lah"].into_iter().zip(1..);
        let list = list.map(|(command, id)| Shortcut {
            id,
            name: String::new(),
            command: command.into(),
            group: String::new(),
        });
        Self { next_id: 4, list: list.collect() }
    }
}

/// 快捷命令，所有主机共用。每次改动都先写进文件，写成了才算数。
pub struct ShortcutStore {
    path: PathBuf,
    saved: Shortcuts,
    /// 读不出来的原因。这时先用自带的几条，但不许保存，免得盖掉原文件。
    broken: Option<String>,
}

impl ShortcutStore {
    pub fn open(dir: &Path) -> Self {
        let path = dir.join("shortcuts.json");
        let (saved, broken) = match fs::read(&path) {
            Ok(bytes) => match serde_json::from_slice::<Shortcuts>(&bytes) {
                Ok(mut saved) => {
                    // 编号只在软件开着时有用，每次重新编：文件可能被人手改过，
                    // 编号重了的话，点这条会填出那条，删一条会少两条。
                    for (shortcut, id) in saved.list.iter_mut().zip(1..) {
                        shortcut.id = id;
                        shortcut.group = sanitize_shortcut_group(&shortcut.group);
                    }
                    saved.next_id = saved.list.len() as u64;
                    (saved, None)
                }
                Err(err) => (
                    Shortcuts::default(),
                    Some(match i18n::live() {
                        Lang::ZhCn => format!("快捷命令的文件读不懂：{err}"),
                        Lang::En => format!("Cannot parse shortcuts file: {err}"),
                    }),
                ),
            },
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => (Shortcuts::default(), None),
            Err(err) => (Shortcuts::default(), Some(err.to_string())),
        };
        Self { path, saved, broken }
    }

    pub fn list(&self) -> &[Shortcut] {
        &self.saved.list
    }

    pub fn groups(&self) -> Vec<String> {
        let mut out = Vec::new();
        for s in &self.saved.list {
            let g = s.group.trim();
            if !g.is_empty() && !out.iter().any(|existing| existing == g) {
                out.push(g.to_string());
            }
        }
        out
    }

    pub fn get(&self, id: u64) -> Option<&Shortcut> {
        self.saved.list.iter().find(|shortcut| shortcut.id == id)
    }

    fn change(&mut self, edit: impl FnOnce(&mut Shortcuts)) -> Result<()> {
        if let Some(why) = &self.broken {
            anyhow::bail!("{why}");
        }
        let mut next = self.saved.clone();
        edit(&mut next);
        write_atomic(&self.path, &serde_json::to_vec_pretty(&next)?)?;
        self.saved = next;
        Ok(())
    }

    /// 新的（编号 0）加到最后，老的原地替换。
    pub fn put(&mut self, mut shortcut: Shortcut) -> Result<()> {
        shortcut.name = shortcut.name.trim().to_string();
        shortcut.group = sanitize_shortcut_group(&shortcut.group);
        self.change(|saved| {
            match saved.list.iter_mut().find(|old| old.id == shortcut.id) {
                Some(old) => *old = shortcut,
                None => {
                    saved.next_id += 1;
                    shortcut.id = saved.next_id;
                    saved.list.push(shortcut);
                }
            }
        })
    }

    pub fn remove(&mut self, id: u64) -> Result<()> {
        self.change(|saved| saved.list.retain(|shortcut| shortcut.id != id))
    }

    /// 用云端或合并后的快捷命令列表原子替换本机文件，并重新连续编号。
    pub fn replace_all(&mut self, mut list: Vec<Shortcut>) -> Result<()> {
        list.retain(|s| !s.command.trim().is_empty());
        for (shortcut, id) in list.iter_mut().zip(1..) {
            shortcut.id = id;
            shortcut.name = shortcut.name.trim().to_string();
            shortcut.command = shortcut.line();
            shortcut.group = sanitize_shortcut_group(&shortcut.group);
        }
        let next = Shortcuts {
            next_id: list.len() as u64,
            list,
        };
        write_atomic(&self.path, &serde_json::to_vec_pretty(&next)?)?;
        self.saved = next;
        self.broken = None;
        Ok(())
    }
}

/// 个人中心与端到端加密云同步的本机配置（令牌和同步主口令绝不落盘，只在系统钥匙串里）。
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct SyncConfig {
    pub server_url: String,
    pub email: String,
    /// 最近一次对齐的云端版本号（用于乐观锁冲突检测）。
    pub base_version: u64,
    /// 最近一次同步时间戳（Unix 秒）。
    pub last_sync_at: Option<u64>,
    /// 最近一次同步密文字节数。
    pub last_cipher_bytes: usize,
    /// 是否同时加密同步主机/代理/AI 密钥库（严格默认关闭）。
    pub sync_secrets: bool,
    /// 启动软件时若钥匙串已记住主口令，是否自动检查同步（默认关闭）。
    pub auto_sync: bool,
    /// 是否把同步主口令记在本机系统钥匙串里（默认关闭）。
    pub remember_passphrase: bool,
    /// 最近一次同步对齐时的本机配置指纹（SHA-256 hex），用于判断是否产生新改动。
    pub last_local_hash: String,
}

impl SyncConfig {
    pub fn is_logged_in(&self) -> bool {
        !self.server_url.trim().is_empty() && !self.email.trim().is_empty()
    }

    pub fn clear_account(&mut self) {
        self.email.clear();
        self.base_version = 0;
        self.last_sync_at = None;
        self.last_cipher_bytes = 0;
        self.sync_secrets = false;
        self.auto_sync = false;
        self.remember_passphrase = false;
        self.last_local_hash.clear();
    }

    pub(crate) fn sanitize(&mut self) {
        self.server_url = normalize_ai_url(&self.server_url);
        if self.server_url.len() > 160 {
            self.server_url.clear();
        }
        self.email = self
            .email
            .trim()
            .chars()
            .filter(|c| !c.is_control() && !c.is_whitespace())
            .take(160)
            .collect::<String>()
            .to_ascii_lowercase();
        if self.email.is_empty() || self.server_url.is_empty() {
            self.base_version = 0;
            self.last_sync_at = None;
            self.auto_sync = false;
            self.remember_passphrase = false;
            self.last_local_hash.clear();
        }
        if self.last_local_hash.len() > 128
            || !self.last_local_hash.bytes().all(|b| b.is_ascii_hexdigit())
        {
            self.last_local_hash.clear();
        }
    }
}

/// 把 AI 接口地址规范化（统一小写协议和主机名、去默认端口与末尾斜杠），便于钥匙串分槽与比对。
pub fn normalize_ai_url(raw: &str) -> String {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return String::new();
    }
    if let Ok(mut url) = reqwest::Url::parse(trimmed) {
        url.set_fragment(None);
        url.set_query(None);
        let path = url.path().trim_end_matches('/').to_string();
        url.set_path(&path);
        return url.as_str().trim_end_matches('/').to_string();
    }
    trimmed.trim_end_matches('/').to_ascii_lowercase()
}

/// AI 助手当前工作模式。
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AiMode {
    #[default]
    Local,
    Custom,
    Cloud,
}

/// AI 助手配置。API Key 绝不保存在这里，只存系统钥匙串（见 secret.rs）。
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct AiConfig {
    pub mode: AiMode,
    /// 展示用的服务商名，例如 DeepSeek、OpenAI、通义千问、本机 Ollama。
    pub provider: String,
    /// OpenAI 兼容接口根地址，例如 https://api.deepseek.com/v1。
    pub base_url: String,
    /// 模型名称，例如 deepseek-chat。
    pub model: String,
    /// 云端额度模式下选中的服务端模型名（空表示使用服务端默认模型）。
    pub cloud_model: String,
    /// 是否已在系统钥匙串里为当前 base_url 保存了 API Key。
    pub has_api_key: bool,
    /// 会话页 AI 助手默认是否附带主机概况（严格默认关闭）。
    pub include_context: bool,
}

impl AiConfig {
    pub fn is_custom_ready(&self) -> bool {
        !self.base_url.trim().is_empty() && !self.model.trim().is_empty()
    }

    pub fn display_model(&self) -> String {
        let model = self.model.trim();
        let provider = crate::ai::localize_provider_name(&self.provider);
        if !provider.is_empty() && !model.is_empty() {
            format!("{provider} · {model}")
        } else if !model.is_empty() {
            model.to_string()
        } else if !provider.is_empty() {
            provider.to_string()
        } else {
            i18n::tr("自定义模型", "Custom Model").to_string()
        }
    }

    pub fn home_label(&self) -> String {
        match self.mode {
            AiMode::Local => i18n::tr("本地指南", "Local Guide").to_string(),
            AiMode::Cloud => i18n::tr("云端 AI", "Cloud AI").to_string(),
            AiMode::Custom if self.is_custom_ready() => {
                let provider = crate::ai::localize_provider_name(&self.provider);
                if !provider.is_empty() {
                    provider.to_string()
                } else {
                    self.model.trim().to_string()
                }
            }
            AiMode::Custom => i18n::tr("本地指南", "Local Guide").to_string(),
        }
    }

    pub(crate) fn sanitize(&mut self) {
        let clean = |s: &str, max: usize| -> String {
            s.trim()
                .chars()
                .filter(|c| !c.is_control())
                .take(max)
                .collect()
        };
        self.provider = clean(&self.provider, 64);
        self.base_url = clean(&self.base_url, crate::ai::MAX_BASE_URL_LEN);
        if !self.base_url.is_empty() {
            match crate::ai::validate_base_url(&self.base_url) {
                Ok(valid) => self.base_url = valid,
                Err(_) => {
                    self.base_url.clear();
                    self.has_api_key = false;
                    if self.mode == AiMode::Custom {
                        self.mode = AiMode::Local;
                    }
                }
            }
        }
        self.model = clean(&self.model, crate::ai::MAX_MODEL_LEN);
        self.cloud_model = clean(&self.cloud_model, crate::ai::MAX_MODEL_LEN);
        if !self.is_custom_ready() {
            if self.mode == AiMode::Custom {
                self.mode = AiMode::Local;
            }
            if self.base_url.is_empty() {
                self.has_api_key = false;
            }
        }
    }
}

/// SFTP 双击小文本文件的默认打开方式。
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SftpEditMode {
    #[default]
    Builtin,
    External,
}

pub fn sanitize_external_editor(raw: &str) -> String {
    let cleaned: String = raw
        .trim()
        .chars()
        .filter(|c| !c.is_control())
        .collect();
    if cleaned.len() <= 512 {
        cleaned
    } else {
        cleaned[..cleaned.floor_char_boundary(512)].to_string()
    }
}

pub fn sanitize_download_dir(raw: &str) -> String {
    let cleaned: String = raw
        .trim()
        .chars()
        .filter(|c| !c.is_control())
        .collect();
    if cleaned.len() <= 512 {
        cleaned
    } else {
        cleaned[..cleaned.floor_char_boundary(512)].to_string()
    }
}

pub const MAX_HIGHLIGHT_RULES: usize = 16;
pub const MAX_HIGHLIGHT_PATTERN_LEN: usize = 256;

/// 日志正则高亮语义色调。
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum HighlightTone {
    Error,
    Warn,
    Ok,
    #[default]
    Info,
}

impl HighlightTone {
    pub const ALL: [Self; 4] = [Self::Error, Self::Warn, Self::Ok, Self::Info];

    pub fn label(self) -> &'static str {
        match self {
            Self::Error => i18n::tr("错误", "Error"),
            Self::Warn => i18n::tr("告警", "Warn"),
            Self::Ok => i18n::tr("就绪", "OK"),
            Self::Info => i18n::tr("信息", "Info"),
        }
    }
}

/// 一条终端日志正则高亮规则（零远端开销，每帧仅扫描当前可视区行）。
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct HighlightRule {
    pub id: u64,
    pub name: String,
    pub pattern: String,
    pub tone: HighlightTone,
    #[serde(default = "default_true")]
    pub enabled: bool,
}

impl HighlightRule {
    pub fn display_name(&self) -> String {
        if i18n::live() == Lang::En {
            match self.name.as_str() {
                "错误异常" => return "Errors & 5xx".into(),
                "告警重试" => return "Warnings & 4xx".into(),
                "就绪成功" => return "Ready & 2xx".into(),
                "IPv4 地址" => return "IPv4 Address".into(),
                _ => {}
            }
        }
        self.name.clone()
    }
}

pub fn default_highlight_rules() -> Vec<HighlightRule> {
    vec![
        HighlightRule {
            id: 1,
            name: "错误异常".into(),
            pattern: r"\b(ERROR|FATAL|PANIC|FAILED|HTTP 50[0-9])\b".into(),
            tone: HighlightTone::Error,
            enabled: true,
        },
        HighlightRule {
            id: 2,
            name: "告警重试".into(),
            pattern: r"(?:\b(?:WARN|WARNING|TIMEOUT|RETRY|HTTP 4[0-9]{2})\b|timeout=[0-9]+(?:ms|s)?)"
                .into(),
            tone: HighlightTone::Warn,
            enabled: true,
        },
        HighlightRule {
            id: 3,
            name: "就绪成功".into(),
            pattern: r"\b(SUCCESS|READY|ACTIVE|LISTENING|INFO|HTTP 20[0-9])\b".into(),
            tone: HighlightTone::Ok,
            enabled: true,
        },
        HighlightRule {
            id: 4,
            name: "IPv4 地址".into(),
            pattern: r"\b(?:\d{1,3}\.){3}\d{1,3}(?::\d+)?\b".into(),
            tone: HighlightTone::Info,
            enabled: true,
        },
    ]
}

/// 清洗并校验高亮规则列表（上限 16 条，单条正则 <= 256 字符且必须能通过有界 DFA 编译）。
pub fn sanitize_highlight_rules(rules: &mut Vec<HighlightRule>) {
    let mut clean = Vec::new();
    let mut used_ids = std::collections::HashSet::new();
    let mut next_id = 1u64;
    for mut rule in rules.drain(..) {
        if clean.len() >= MAX_HIGHLIGHT_RULES {
            break;
        }
        let pattern = rule.pattern.trim().to_string();
        if pattern.is_empty()
            || pattern.len() > MAX_HIGHLIGHT_PATTERN_LEN
            || pattern.chars().any(char::is_control)
            || crate::term_assist::validate_highlight_regex(&pattern).is_err()
        {
            continue;
        }
        let name: String = rule
            .name
            .trim()
            .chars()
            .filter(|c| !c.is_control())
            .take(48)
            .collect();
        rule.name = if name.trim().is_empty() {
            rule.tone.label().to_string()
        } else {
            name.trim().to_string()
        };
        rule.pattern = pattern;
        if rule.id == 0 || !used_ids.insert(rule.id) {
            while !used_ids.insert(next_id) {
                next_id += 1;
            }
            rule.id = next_id;
        }
        clean.push(rule);
    }
    *rules = clean;
}

/// 用户自己调的东西。
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct Settings {
    /// 界面语言偏好（仅存本机，不参与云同步）。
    #[serde(deserialize_with = "language_or_auto")]
    pub language: LanguagePref,
    /// 终端字号，没调过就是空。
    pub font_size: Option<u8>,
    /// 是否跟随系统明暗自动换主题。
    pub follow_system: bool,
    /// 不跟随系统时用的主题。
    #[serde(deserialize_with = "theme_or_cloud")]
    pub theme: ThemeId,
    /// 跟随系统时，系统浅色用的主题。
    #[serde(deserialize_with = "theme_or_cloud")]
    pub light_theme: ThemeId,
    /// 跟随系统时，系统深色用的主题。
    #[serde(deserialize_with = "theme_or_deepsea")]
    pub dark_theme: ThemeId,
    /// 鼠标拖选终端文字后自动复制到剪贴板。
    #[serde(default = "default_true")]
    pub copy_on_select: bool,
    /// 允许远端通过 OSC 52 写入本机剪贴板（单次限 1 MB，绝不允许读取）。
    #[serde(default = "default_true")]
    pub osc52_clipboard: bool,
    /// 按住 Cmd / Ctrl 点击终端里的 http(s) 链接直接用默认浏览器打开。
    #[serde(default = "default_true")]
    pub click_open_url: bool,
    /// SFTP 文件列表是否显示隐藏文件（默认开启，兼容既有 `.env` 等运维文件直达）。
    #[serde(default = "default_true")]
    pub sftp_show_hidden: bool,
    /// SFTP 远端栏是否自动跟随终端当前目录（默认关闭，按需开启）。
    #[serde(default)]
    pub sftp_follow_terminal: bool,
    /// 本机常用本地目录书签（仅存本机，不进云同步）。
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub local_bookmarks: Vec<String>,
    /// SFTP 双击小文本文件的默认编辑方式（内置轻量编辑器 / 本机外部编辑器）。
    #[serde(default)]
    pub sftp_edit_mode: SftpEditMode,
    /// 自定义本机外部编辑器路径或命令名（仅存本机，留空走系统默认）。
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub external_editor: String,
    /// 终端 `sz`/`tsz` 下载时是否每次弹出目录选择框（默认直接存至默认下载目录）。
    #[serde(default)]
    pub term_ask_download_dir: bool,
    /// 终端 `sz`/`tsz` 默认下载目录（仅存本机，留空回退系统下载目录）。
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub term_download_dir: String,
    /// 客户端本地灰色历史自动补全（Ghost Text，默认开启，历史仅存本机 0600 文件不进云同步）。
    #[serde(default = "default_true")]
    pub term_ghost_text: bool,
    /// 日志关键字正则高亮开关（默认开启，ALT_SCREEN 全屏程序自动暂停）。
    #[serde(default = "default_true")]
    pub term_highlight: bool,
    /// 日志关键字正则高亮规则列表（上限 16 条，参与云同步）。
    #[serde(default = "default_highlight_rules")]
    pub highlight_rules: Vec<HighlightRule>,
    /// 是否全局自动录制会话日志（严格默认关闭；仅存本机，绝不进云同步）。
    #[serde(default)]
    pub term_auto_log: bool,
    /// 会话日志保存目录（仅存本机，留空默认 `<data_dir>/logs`，绝不进云同步）。
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub term_log_dir: String,
    /// AI 助手配置（不含 API Key 明文）。
    #[serde(default)]
    pub ai: AiConfig,
    /// 个人中心与云同步本机配置（不含登录令牌与同步主口令）。
    #[serde(default)]
    pub sync: SyncConfig,
}

const fn default_true() -> bool {
    true
}

fn language_or_auto<'de, D: serde::Deserializer<'de>>(
    d: D,
) -> std::result::Result<LanguagePref, D::Error> {
    Ok(serde_json::Value::deserialize(d)
        .ok()
        .and_then(|v| serde_json::from_value(v).ok())
        .unwrap_or(LanguagePref::Auto))
}

fn theme_or_cloud<'de, D: serde::Deserializer<'de>>(d: D) -> std::result::Result<ThemeId, D::Error> {
    Ok(serde_json::Value::deserialize(d)
        .ok()
        .and_then(|v| serde_json::from_value(v).ok())
        .unwrap_or(ThemeId::Cloud))
}

fn theme_or_deepsea<'de, D: serde::Deserializer<'de>>(d: D) -> std::result::Result<ThemeId, D::Error> {
    Ok(serde_json::Value::deserialize(d)
        .ok()
        .and_then(|v| serde_json::from_value(v).ok())
        .unwrap_or(ThemeId::Deepsea))
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            language: LanguagePref::Auto,
            font_size: None,
            follow_system: false,
            theme: ThemeId::Cloud,
            light_theme: ThemeId::Cloud,
            dark_theme: ThemeId::Deepsea,
            copy_on_select: true,
            osc52_clipboard: true,
            click_open_url: true,
            sftp_show_hidden: true,
            sftp_follow_terminal: false,
            local_bookmarks: Vec::new(),
            sftp_edit_mode: SftpEditMode::Builtin,
            external_editor: String::new(),
            term_ask_download_dir: false,
            term_download_dir: String::new(),
            term_ghost_text: true,
            term_highlight: true,
            highlight_rules: default_highlight_rules(),
            term_auto_log: false,
            term_log_dir: String::new(),
            ai: AiConfig::default(),
            sync: SyncConfig::default(),
        }
    }
}

impl Settings {
    /// 读不出来就用默认的，不为这个打扰用户。
    pub fn open(dir: &Path) -> Self {
        let mut settings: Self = fs::read(dir.join("settings.json"))
            .ok()
            .and_then(|bytes| serde_json::from_slice(&bytes).ok())
            .unwrap_or_default();
        settings.sanitize();
        settings
    }

    /// 文件可能被人手改过：浅色槽只留浅色，深色槽只留深色，字号夹在 10 到 28 之间。
    pub(crate) fn sanitize(&mut self) {
        self.font_size = self.font_size.map(|size| size.clamp(10, 28));
        if self.light_theme.is_dark() {
            self.light_theme = ThemeId::Cloud;
        }
        if !self.dark_theme.is_dark() {
            self.dark_theme = ThemeId::Deepsea;
        }
        sanitize_bookmarks(&mut self.local_bookmarks);
        self.external_editor = sanitize_external_editor(&self.external_editor);
        self.term_download_dir = sanitize_download_dir(&self.term_download_dir);
        self.term_log_dir = sanitize_download_dir(&self.term_log_dir);
        sanitize_highlight_rules(&mut self.highlight_rules);
        self.sync.sanitize();
        self.ai.sanitize();
        if self.ai.mode == AiMode::Cloud && !self.sync.is_logged_in() {
            self.ai.mode = AiMode::Local;
        }
    }

    pub fn effective_term_download_dir(&self) -> PathBuf {
        let custom = self.term_download_dir.trim();
        if !custom.is_empty() {
            if custom == "~" {
                return std::env::home_dir().unwrap_or_else(data_dir);
            }
            if let Some(rest) = custom.strip_prefix("~/").or_else(|| custom.strip_prefix("~\\"))
                && let Some(home) = std::env::home_dir()
            {
                return home.join(rest);
            }
            PathBuf::from(custom)
        } else {
            dirs::download_dir()
                .or_else(std::env::home_dir)
                .unwrap_or_else(data_dir)
        }
    }

    pub fn effective_term_log_dir(&self) -> PathBuf {
        let custom = self.term_log_dir.trim();
        if !custom.is_empty() {
            if custom == "~" {
                return std::env::home_dir().unwrap_or_else(data_dir);
            }
            if let Some(rest) = custom.strip_prefix("~/").or_else(|| custom.strip_prefix("~\\"))
                && let Some(home) = std::env::home_dir()
            {
                return home.join(rest);
            }
            PathBuf::from(custom)
        } else {
            data_dir().join("logs")
        }
    }

    pub fn default_term_log_dir_display() -> String {
        let dir = data_dir().join("logs");
        if let Some(home) = std::env::home_dir()
            && let Ok(rel) = dir.strip_prefix(&home)
        {
            return format!("~/{}", rel.display());
        }
        dir.display().to_string()
    }

    pub fn resolved_theme(&self, system_dark: bool) -> ThemeId {
        if self.follow_system {
            if system_dark { self.dark_theme } else { self.light_theme }
        } else {
            self.theme
        }
    }

    pub fn save(&self, dir: &Path) -> Result<()> {
        write_atomic(&dir.join("settings.json"), &serde_json::to_vec_pretty(self)?)
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum KeyCheck {
    Known,
    Unknown,
    /// 和上次记下的不一样。里面是上次的指纹。
    Changed { saved: String },
}

/// 供偏好设置「服务器指纹管理」展示的一条已信任主机记录。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct KnownHostEntry {
    pub host_token: String,
    pub display_host: String,
    pub algorithm: String,
    pub fingerprint: String,
    pub key_openssh: String,
}

fn format_display_host(token: &str) -> String {
    if let Some(rest) = token.strip_prefix('[')
        && let Some((host, port)) = rest.split_once("]:")
    {
        if host.contains(':') {
            return format!("[{host}]:{port}");
        }
        return format!("{host}:{port}");
    }
    token.to_string()
}

fn short_key_algorithm(raw: &str) -> String {
    match raw {
        "ssh-ed25519" => "Ed25519".into(),
        "ecdsa-sha2-nistp256" | "ecdsa-sha2-nistp384" | "ecdsa-sha2-nistp521" => "ECDSA".into(),
        "ssh-rsa" | "rsa-sha2-256" | "rsa-sha2-512" => "RSA".into(),
        other => other.to_string(),
    }
}

fn known_lock() -> &'static Mutex<()> {
    static LOCK: Mutex<()> = Mutex::new(());
    &LOCK
}

/// 认识的服务器。一行一台：`[地址]:端口 算法 公钥`，和 OpenSSH 的 known_hosts 一个写法。
#[derive(Clone)]
pub struct KnownHosts {
    path: PathBuf,
}

impl KnownHosts {
    pub fn open(dir: &Path) -> Self {
        Self {
            path: dir.join("known_hosts"),
        }
    }

    fn label(addr: &str, port: u16) -> String {
        format!("[{}]:{port}", normalize_addr(addr).to_ascii_lowercase())
    }

    /// 文件读不出来或某一行看不懂时返回错误，不当成“没见过”放过去。
    pub fn check(&self, addr: &str, port: u16, key: &PublicKey) -> Result<KeyCheck> {
        let _guard = known_lock().lock().unwrap_or_else(|e| e.into_inner());
        let text = match fs::read_to_string(&self.path) {
            Ok(text) => text,
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(KeyCheck::Unknown),
            Err(err) => return Err(err.into()),
        };
        let label = Self::label(addr, port);
        let mut saved = None;
        for line in text.lines() {
            let Some((host, rest)) = line.split_once(' ') else {
                continue;
            };
            if host != label {
                continue;
            }
            let known = PublicKey::from_openssh(rest)
                .context(i18n::tr("记下的服务器指纹读不懂", "Cannot parse saved host fingerprint"))?;
            if known.key_data() == key.key_data() {
                return Ok(KeyCheck::Known);
            }
            saved = Some(fingerprint(&known));
        }
        Ok(match saved {
            Some(saved) => KeyCheck::Changed { saved },
            None => KeyCheck::Unknown,
        })
    }

    pub fn remember(&self, addr: &str, port: u16, key: &PublicKey) -> Result<()> {
        let _guard = known_lock().lock().unwrap_or_else(|e| e.into_inner());
        let mut text = match fs::read_to_string(&self.path) {
            Ok(text) => text,
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => String::new(),
            Err(err) => return Err(err.into()),
        };
        if !text.is_empty() && !text.ends_with('\n') {
            text.push('\n');
        }
        // 去掉公钥后面的备注，只留算法和公钥本身。
        let key = key.to_openssh()?;
        let key = key.split(' ').take(2).collect::<Vec<_>>().join(" ");
        text.push_str(&format!("{} {key}\n", Self::label(addr, port)));
        write_atomic(&self.path, text.as_bytes())
    }

    /// 列出全部可识别的已信任服务器指纹（跳过空行或坏行，不影响查看与移除其他主机）。
    pub fn list(&self) -> Result<Vec<KnownHostEntry>> {
        let _guard = known_lock().lock().unwrap_or_else(|e| e.into_inner());
        let text = match fs::read_to_string(&self.path) {
            Ok(text) => text,
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
            Err(err) => return Err(err.into()),
        };
        let mut entries = Vec::new();
        for line in text.lines() {
            let trimmed = line.trim();
            if trimmed.is_empty() || trimmed.starts_with('#') {
                continue;
            }
            let Some((host, rest)) = trimmed.split_once(' ') else {
                continue;
            };
            let rest = rest.trim();
            let Ok(known) = PublicKey::from_openssh(rest) else {
                continue;
            };
            let key_openssh = rest.split_whitespace().take(2).collect::<Vec<_>>().join(" ");
            let raw_alg = key_openssh.split_whitespace().next().unwrap_or("");
            entries.push(KnownHostEntry {
                host_token: host.to_string(),
                display_host: format_display_host(host),
                algorithm: short_key_algorithm(raw_alg),
                fingerprint: fingerprint(&known),
                key_openssh,
            });
        }
        Ok(entries)
    }

    /// 按主机标记与规范化公钥移除指定条目（保留其他无法解析的行不误删）。
    pub fn remove(&self, host_token: &str, key_openssh: &str) -> Result<bool> {
        let _guard = known_lock().lock().unwrap_or_else(|e| e.into_inner());
        let text = match fs::read_to_string(&self.path) {
            Ok(text) => text,
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(false),
            Err(err) => return Err(err.into()),
        };
        let target_key = key_openssh
            .split_whitespace()
            .take(2)
            .collect::<Vec<_>>()
            .join(" ");
        let mut removed = false;
        let mut kept: Vec<&str> = Vec::new();
        for line in text.lines() {
            let trimmed = line.trim();
            if let Some((host, rest)) = trimmed.split_once(' ') {
                let norm = rest
                    .split_whitespace()
                    .take(2)
                    .collect::<Vec<_>>()
                    .join(" ");
                if host == host_token && norm == target_key {
                    removed = true;
                    continue;
                }
            }
            kept.push(line);
        }
        if !removed {
            return Ok(false);
        }
        let mut out = kept.join("\n");
        if !out.is_empty() {
            out.push('\n');
        }
        write_atomic(&self.path, out.as_bytes())?;
        Ok(true)
    }
}

pub fn fingerprint(key: &PublicKey) -> String {
    key.fingerprint(HashAlg::Sha256).to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    // 只有公钥，是专门为测试生成的，没有对应的服务器。
    const KEY_A: &str =
        "ssh-ed25519 AAAAC3NzaC1lZDI1NTE5AAAAIAABAgMEBQYHCAkKCwwNDg8QERITFBUWFxgZGhscHR4f";
    const KEY_B: &str =
        "ssh-ed25519 AAAAC3NzaC1lZDI1NTE5AAAAIB8eHRwbGhkYFxYVFBMSERAPDg0MCwoJCAcGBQQDAgEA";

    fn temp(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("ssh-tool-{name}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let _ = fs::remove_file(&dir);
        dir
    }

    #[test]
    fn host_key_first_seen_then_known_then_changed() {
        let dir = temp("known");
        let known = KnownHosts::open(&dir);
        let a = PublicKey::from_openssh(KEY_A).unwrap();
        let b = PublicKey::from_openssh(KEY_B).unwrap();

        assert_eq!(known.check("Example.com", 22, &a).unwrap(), KeyCheck::Unknown);
        known.remember("Example.com", 22, &a).unwrap();
        assert_eq!(known.check("example.com", 22, &a).unwrap(), KeyCheck::Known);
        // 换了端口就是另一台，要重新确认。
        assert_eq!(known.check("example.com", 2222, &a).unwrap(), KeyCheck::Unknown);
        assert_eq!(
            known.check("example.com", 22, &b).unwrap(),
            KeyCheck::Changed { saved: fingerprint(&a) }
        );
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn broken_record_is_an_error_not_unknown() {
        let dir = temp("broken");
        fs::create_dir_all(&dir).unwrap();
        fs::write(dir.join("known_hosts"), "[example.com]:22 ssh-ed25519 ???\n").unwrap();
        let known = KnownHosts::open(&dir);
        let a = PublicKey::from_openssh(KEY_A).unwrap();
        assert!(known.check("example.com", 22, &a).is_err());
        fs::remove_dir_all(dir).unwrap();
    }

    fn host(name: &str, group: &str) -> Host {
        Host {
            id: 0,
            name: name.into(),
            addr: "example.com".into(),
            port: 22,
            user: "ops".into(),
            group: group.into(),
            protocol: Protocol::Ssh,
            proxy_id: None,
            auth: Auth::Key("/tmp/key".into()),
            serial: None,
            rdp: None,
            ssh: None,
            remember: true,
            last: None,
        }
    }

    #[test]
    fn ssh_options_agent_and_jump_chain_validation() {
        let dir = temp("jump-chain");
        let _ = fs::remove_dir_all(&dir);
        let mut store = HostStore::open(&dir).unwrap();
        let bastion = store
            .put(Host {
                name: "跳板一".into(),
                addr: "bastion.example.com".into(),
                auth: Auth::Agent,
                remember: true,
                ssh: Some(SshOptions {
                    forward_agent: false,
                    has_totp: true,
                    keepalive_secs: Some(45),
                    auto_reconnect: true,
                    ..Default::default()
                }),
                ..host("跳板一", DEFAULT_GROUP)
            })
            .unwrap();
        let mid = store
            .put(Host {
                name: "跳板二".into(),
                addr: "mid.example.com".into(),
                auth: Auth::Agent,
                ssh: Some(SshOptions {
                    jump_id: Some(bastion.id),
                    keepalive_secs: Some(30),
                    ..Default::default()
                }),
                ..host("跳板二", DEFAULT_GROUP)
            })
            .unwrap();
        let core = store
            .put(Host {
                name: "核心库".into(),
                addr: "10.0.24.15".into(),
                auth: Auth::Agent,
                ssh: Some(SshOptions {
                    jump_id: Some(mid.id),
                    forward_agent: true,
                    ..Default::default()
                }),
                ..host("核心库", DEFAULT_GROUP)
            })
            .unwrap();

        let chain = store
            .resolve_jump_chain(core.ssh_opts().jump_id, core.id)
            .unwrap();
        assert_eq!(chain.iter().map(|h| h.id).collect::<Vec<_>>(), vec![bastion.id, mid.id]);
        assert!(store.would_create_jump_cycle(bastion.id, core.id));
        assert!(store.would_create_jump_cycle(bastion.id, bastion.id));
        assert_eq!(store.hosts_jumping_via(bastion.id), 1);

        // 重开时清洗 Auth::Agent 冗余 remember 与默认 30s 心跳；删跳板二后核心库解绑 jump_id。
        let mut reopened = HostStore::open(&dir).unwrap();
        assert!(!reopened.get(bastion.id).unwrap().remember);
        assert_eq!(reopened.get(mid.id).unwrap().ssh_opts().keepalive_secs, None);
        assert_eq!(reopened.get(bastion.id).unwrap().ssh_opts().keepalive_secs, Some(45));

        reopened.remove(mid.id).unwrap();
        assert_eq!(reopened.get(core.id).unwrap().ssh_opts().jump_id, None);

        // 手改 JSON 构造环路 A -> B -> A，打开时自动解环。
        let raw = format!(
            r#"{{"next_id":2,"groups":[],"hosts":[
                {{"id":1,"name":"A","addr":"a.example.com","port":22,"user":"ops","group":"默认分组","protocol":"ssh","auth":"agent","ssh":{{"jump_id":2}}}},
                {{"id":2,"name":"B","addr":"b.example.com","port":22,"user":"ops","group":"默认分组","protocol":"ssh","auth":"agent","ssh":{{"jump_id":1}}}}
            ]}}"#
        );
        fs::write(dir.join("hosts.json"), raw).unwrap();
        let fixed = HostStore::open(&dir).unwrap();
        assert_eq!(fixed.get(1).unwrap().ssh_opts().jump_id, None);
        assert_eq!(fixed.get(2).unwrap().ssh_opts().jump_id, None);

        // 超过 MAX_JUMP_HOPS 被拦截。
        let mut deep_hosts = Vec::new();
        for i in 1..=(MAX_JUMP_HOPS as u64 + 1) {
            deep_hosts.push(Host {
                id: i,
                ssh: (i > 1).then(|| SshOptions { jump_id: Some(i - 1), ..Default::default() }),
                ..host(&format!("h{i}"), DEFAULT_GROUP)
            });
        }
        assert_eq!(
            resolve_jump_chain_slice(&deep_hosts, Some(MAX_JUMP_HOPS as u64 + 1), 99),
            Err(JumpChainError::TooDeep)
        );
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn hosts_survive_reopening() {
        let dir = temp("hosts");
        let mut store = HostStore::open(&dir).unwrap();
        let a = store.put(host("甲", DEFAULT_GROUP)).unwrap();
        let b = store.put(host("乙", "生产")).unwrap();
        assert_ne!(a.id, b.id);
        store.put(Host { name: "甲改".into(), ..a.clone() }).unwrap();
        store.touch(b.id, 100).unwrap();
        store.touch(a.id, 200).unwrap();

        let mut store = HostStore::open(&dir).unwrap();
        assert_eq!(store.get(a.id).unwrap().name, "甲改");
        let recent: Vec<_> = store.recent().iter().map(|h| h.id).collect();
        assert_eq!(recent, [a.id, b.id]);

        // 删掉的编号不再用，免得新主机被当成老主机。
        store.remove(b.id).unwrap();
        let c = store.put(host("丙", DEFAULT_GROUP)).unwrap();
        assert!(c.id > b.id);

        // 批量导入一次写盘并自动创建分组。
        let added = store
            .put_many(vec![host("批一", "导入组"), host("批二", "导入组")])
            .unwrap();
        assert_eq!(added.len(), 2);
        assert!(added[1].id > added[0].id);
        let reopened = HostStore::open(&dir).unwrap();
        assert!(reopened.groups().iter().any(|(g, n)| g == "导入组" && *n == 2));
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn proxies_and_sftp_protocol_survive_and_clean_references() {
        let dir = temp("proxies");
        let mut store = HostStore::open(&dir).unwrap();
        let p = store
            .put_proxy(Proxy {
                id: 0,
                name: "办公网".into(),
                kind: ProxyKind::Socks5,
                addr: "127.0.0.1".into(),
                port: 1080,
                user: "ops".into(),
                has_password: true,
            })
            .unwrap();
        let sftp_host = store
            .put(Host {
                protocol: Protocol::Sftp,
                proxy_id: Some(p.id),
                ..host("静态文件", DEFAULT_GROUP)
            })
            .unwrap();
        assert_eq!(store.hosts_using_proxy(p.id), 1);

        let mut reopened = HostStore::open(&dir).unwrap();
        assert_eq!(reopened.proxy(p.id), Some(&p));
        let loaded = reopened.get(sftp_host.id).unwrap();
        assert_eq!(loaded.protocol, Protocol::Sftp);
        assert_eq!(loaded.proxy_id, Some(p.id));

        // 删除代理后，引用它的主机自动回到“不使用代理”。
        reopened.remove_proxy(p.id).unwrap();
        assert!(reopened.proxy(p.id).is_none());
        assert_eq!(reopened.get(sftp_host.id).unwrap().proxy_id, None);
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn normalize_addr_and_sanitize_hand_edited_proxies() {
        assert_eq!(normalize_addr(" [::1] "), "::1");
        assert_eq!(normalize_addr("[[::1]]"), "[[::1]]");
        assert_eq!(normalize_addr("example.com"), "example.com");

        let dir = temp("sanitize-proxies");
        fs::create_dir_all(&dir).unwrap();
        fs::write(
            dir.join("hosts.json"),
            r#"{
  "next_id": 1,
  "groups": [],
  "hosts": [
    {"id": 1, "name": "机1", "addr": "10.0.0.1", "port": 22, "user": "ops", "group": "默认分组", "auth": "password", "remember": false, "proxy_id": 99}
  ],
  "next_proxy_id": 1,
  "proxies": [
    {"id": 0, "name": "", "kind": "socks5", "addr": "[::1]", "port": 1080, "user": "", "has_password": true},
    {"id": 2, "name": "甲", "kind": "socks5", "addr": "127.0.0.1", "port": 1080, "user": "u", "has_password": true},
    {"id": 2, "name": "乙重复", "kind": "http", "addr": "127.0.0.1", "port": 8080, "user": "", "has_password": false},
    {"id": 3, "name": "坏端口", "kind": "http", "addr": "127.0.0.1", "port": 0, "user": "", "has_password": false},
    {"id": 4, "name": "空地址", "kind": "http", "addr": "  ", "port": 8080, "user": "", "has_password": false}
  ]
}"#,
        )
        .unwrap();
        let store = HostStore::open(&dir).unwrap();
        assert_eq!(store.proxies().len(), 3);
        let ids: std::collections::HashSet<u64> = store.proxies().iter().map(|p| p.id).collect();
        assert_eq!(ids.len(), 3);
        assert!(!ids.contains(&0));
        let first = &store.proxies()[0];
        assert_eq!(first.addr, "::1");
        assert_eq!(first.name, "::1:1080");
        assert!(!first.has_password);
        assert_eq!(store.get(1).unwrap().proxy_id, None);
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn forwards_survive_reopening_and_clean_with_host() {
        let dir = temp("forwards");
        let mut store = HostStore::open(&dir).unwrap();
        let h = store.put(host("Web", DEFAULT_GROUP)).unwrap();
        let r1 = store
            .put_forward(ForwardRule {
                id: 0,
                name: "MySQL".into(),
                host_id: h.id,
                kind: ForwardKind::Local,
                bind_addr: "127.0.0.1".into(),
                bind_port: 13306,
                target_addr: "127.0.0.1".into(),
                target_port: 3306,
            })
            .unwrap();
        let r2 = store
            .put_forward(ForwardRule {
                id: 0,
                name: "SOCKS5".into(),
                host_id: h.id,
                kind: ForwardKind::Dynamic,
                bind_addr: "127.0.0.1".into(),
                bind_port: 10808,
                target_addr: String::new(),
                target_port: 0,
            })
            .unwrap();
        assert_ne!(r1.id, r2.id);

        let mut reopened = HostStore::open(&dir).unwrap();
        assert_eq!(reopened.forwards().len(), 2);
        assert_eq!(reopened.forward(r1.id), Some(&r1));
        assert_eq!(reopened.forward(r2.id), Some(&r2));

        // 删掉主机时顺带清掉绑定它的转发规则。
        reopened.remove(h.id).unwrap();
        assert!(reopened.forwards().is_empty());
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn telnet_and_serial_hosts_survive_and_sanitize() {
        let dir = temp("telnet-serial");
        let mut store = HostStore::open(&dir).unwrap();
        let tn = store
            .put(Host {
                id: 0,
                name: "核心交换机".into(),
                addr: "192.0.2.1".into(),
                port: 23,
                user: "ignored".into(),
                group: DEFAULT_GROUP.into(),
                protocol: Protocol::Telnet,
                proxy_id: None,
                auth: Auth::Password,
                serial: None,
                rdp: None,
                ssh: None,
                remember: true,
                last: None,
            })
            .unwrap();
        let sr = store
            .put(Host {
                id: 0,
                name: "机房 Console".into(),
                addr: "/dev/cu.usbserial-1410".into(),
                port: 99,
                user: "ignored".into(),
                group: DEFAULT_GROUP.into(),
                protocol: Protocol::Serial,
                proxy_id: Some(7),
                auth: Auth::Password,
                serial: Some(SerialConfig {
                    baud: 115200,
                    data_bits: 7,
                    parity: SerialParity::Even,
                    stop_bits: 2,
                    flow: SerialFlow::RtsCts,
                }),
                rdp: None,
                ssh: None,
                remember: true,
                last: None,
            })
            .unwrap();
        let rdp = store
            .put(Host {
                id: 0,
                name: "Windows 办公机".into(),
                addr: "[::1]".into(),
                port: 0,
                user: " Administrator\n".into(),
                group: DEFAULT_GROUP.into(),
                protocol: Protocol::Rdp,
                proxy_id: Some(9),
                auth: Auth::Key("/ignored".into()),
                serial: None,
                rdp: Some(RdpConfig {
                    display: RdpDisplay::Fit1920x1080,
                    clipboard: false,
                    admin_session: true,
                }),
                ssh: None,
                remember: true,
                last: None,
            })
            .unwrap();

        let reopened = HostStore::open(&dir).unwrap();
        let loaded_tn = reopened.get(tn.id).unwrap();
        assert_eq!(loaded_tn.protocol, Protocol::Telnet);
        assert_eq!(loaded_tn.port, 23);
        assert!(loaded_tn.user.is_empty());
        assert!(!loaded_tn.remember);

        let loaded_sr = reopened.get(sr.id).unwrap();
        assert_eq!(loaded_sr.protocol, Protocol::Serial);
        assert_eq!(loaded_sr.port, 0);
        assert_eq!(loaded_sr.proxy_id, None);
        assert!(!loaded_sr.remember);
        assert_eq!(loaded_sr.serial.as_ref().unwrap().summary(), "115200 7E2");

        let loaded_rdp = reopened.get(rdp.id).unwrap();
        assert_eq!(loaded_rdp.protocol, Protocol::Rdp);
        assert_eq!(loaded_rdp.addr, "::1");
        assert_eq!(loaded_rdp.port, 3389);
        assert_eq!(loaded_rdp.user, "Administrator");
        assert_eq!(loaded_rdp.proxy_id, None);
        assert_eq!(loaded_rdp.auth, Auth::Password);
        assert!(loaded_rdp.remember);
        let rcfg = loaded_rdp.rdp.as_ref().unwrap();
        assert_eq!(rcfg.display, RdpDisplay::Fit1920x1080);
        assert!(!rcfg.clipboard);
        assert!(rcfg.admin_session);
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn a_copy_sits_right_below_and_is_a_new_host() {
        let dir = temp("copy");
        let mut store = HostStore::open(&dir).unwrap();
        let a = store.put(host("甲", "生产")).unwrap();
        let b = store.put(host("乙", DEFAULT_GROUP)).unwrap();
        store.touch(a.id, 100).unwrap();
        let first = store.duplicate(a.id).unwrap().unwrap();
        let second = store.duplicate(a.id).unwrap().unwrap();
        assert!(store.duplicate(999).unwrap().is_none());

        let store = HostStore::open(&dir).unwrap();
        let names: Vec<_> = store.hosts().iter().map(|h| h.name.as_str()).collect();
        assert_eq!(names, ["甲", "甲 副本 2", "甲 副本", "乙"]);
        assert!(first.id > b.id && second.id > first.id);
        // 除了编号、名字和“上次连上”，别的都一样。
        assert_eq!(first, Host { id: first.id, name: first.name.clone(), last: None, ..a });
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn groups_rename_and_remove_keep_hosts() {
        let dir = temp("groups");
        let mut store = HostStore::open(&dir).unwrap();
        let a = store.put(host("甲", "生产")).unwrap();
        assert!(store.add_group("空的").unwrap());
        assert!(!store.add_group("生产").unwrap());
        assert!(!store.rename_group("空的", "生产").unwrap());
        assert!(!store.rename_group(DEFAULT_GROUP, "别的").unwrap());

        assert!(store.rename_group("生产", "线上").unwrap());
        assert_eq!(store.get(a.id).unwrap().group, "线上");
        store.remove_group("线上").unwrap();
        assert_eq!(store.get(a.id).unwrap().group, DEFAULT_GROUP);
        let groups = HostStore::open(&dir).unwrap().groups();
        assert_eq!(groups, [(DEFAULT_GROUP.to_string(), 1), ("空的".to_string(), 0)]);
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn failed_save_changes_nothing() {
        let dir = temp("readonly");
        fs::write(&dir, "这里是个文件，建不了文件夹").unwrap();
        let mut store = HostStore::empty(&dir);
        assert!(store.put(host("甲", DEFAULT_GROUP)).is_err());
        assert!(store.hosts().is_empty());
        fs::remove_file(dir).unwrap();
    }

    #[test]
    fn shortcuts_are_kept_and_never_run_themselves() {
        let dir = temp("shortcuts");
        let mut store = ShortcutStore::open(&dir);
        assert_eq!(store.list().len(), 4);
        store.remove(2).unwrap();
        store.put(Shortcut { id: 0, name: "看日志".into(), command: "tail -f a.log".into(), group: " 系统排障 \n".into() }).unwrap();
        store.put(Shortcut { id: 1, name: String::new(), command: "df -h /".into(), group: String::new() }).unwrap();

        let mut store = ShortcutStore::open(&dir);
        let labels: Vec<_> = store.list().iter().map(|one| (one.id, one.label())).collect();
        assert_eq!(labels, [(1, "df -h /"), (2, "uptime"), (3, "ls -lah"), (4, "看日志")]);
        assert_eq!(store.groups(), vec!["系统排障"]);
        assert_eq!(store.get(4).unwrap().group, "系统排障");
        // 全删光也算数，下次打开不会又冒出来。
        (1..=4).for_each(|id| store.remove(id).unwrap());
        assert!(ShortcutStore::open(&dir).list().is_empty());

        // 手改过，编号重了、是 0、没写：一条不少，也不会点这条填出那条。
        let edited = r#"{"next_id": 1, "list": [{"id": 1, "command": "a"}, {"id": 1, "command": "b"},
            {"id": 0, "command": "c"}, {"command": "d"}]}"#;
        fs::write(dir.join("shortcuts.json"), edited).unwrap();
        let mut store = ShortcutStore::open(&dir);
        store.put(Shortcut { command: "e".into(), ..Default::default() }).unwrap();
        store.remove(2).unwrap();
        let all: Vec<_> = store.list().iter().map(|one| &store.get(one.id).unwrap().command[..]).collect();
        assert_eq!(all, ["a", "c", "d", "e"]);

        // 文件坏了：先用自带的，但不能把它盖掉。
        fs::write(dir.join("shortcuts.json"), "{oops").unwrap();
        let mut store = ShortcutStore::open(&dir);
        assert_eq!(store.list().len(), 4);
        assert!(store.remove(1).is_err() && store.list().len() == 4);
        assert_eq!(fs::read(dir.join("shortcuts.json")).unwrap(), b"{oops");
        fs::remove_dir_all(&dir).unwrap();

        let sly = Shortcut { command: "ls\nrm x\r".into(), ..Default::default() };
        assert_eq!(sly.line(), "ls rm x ");
    }

    #[test]
    fn settings_keep_themes_and_handle_old_or_edited_files() {
        let dir = temp("settings");
        fs::create_dir_all(&dir).unwrap();
        // 旧版文件只有 font_size，主题应回落到默认值。
        fs::write(dir.join("settings.json"), r#"{"font_size": 16}"#).unwrap();
        let old = Settings::open(&dir);
        assert_eq!(old.language, LanguagePref::Auto);
        assert_eq!(old.font_size, Some(16));
        assert!(!old.follow_system);
        assert_eq!(old.theme, ThemeId::Cloud);
        assert_eq!(old.light_theme, ThemeId::Cloud);
        assert_eq!(old.dark_theme, ThemeId::Deepsea);
        assert_eq!(old.resolved_theme(false), ThemeId::Cloud);
        assert_eq!(old.resolved_theme(true), ThemeId::Cloud);

        // 跟随系统并挑一套浅色、一套深色，同时指定界面语言。
        let custom = Settings {
            language: LanguagePref::En,
            font_size: Some(15),
            follow_system: true,
            theme: ThemeId::Sand,
            light_theme: ThemeId::Sand,
            dark_theme: ThemeId::Mint,
            copy_on_select: false,
            osc52_clipboard: false,
            click_open_url: true,
            ai: AiConfig {
                mode: AiMode::Custom,
                provider: "DeepSeek".into(),
                base_url: "https://api.deepseek.com/v1".into(),
                model: "deepseek-chat".into(),
                cloud_model: "deepseek-reasoner".into(),
                has_api_key: true,
                include_context: false,
            },
            sync: SyncConfig::default(),
            sftp_show_hidden: true,
            sftp_follow_terminal: false,
            local_bookmarks: Vec::new(),
            sftp_edit_mode: SftpEditMode::Builtin,
            external_editor: String::new(),
            term_ask_download_dir: true,
            term_download_dir: "/tmp/vt-dl".into(),
            term_ghost_text: false,
            term_highlight: true,
            highlight_rules: default_highlight_rules(),
            term_auto_log: true,
            term_log_dir: "/tmp/vt-logs".into(),
        };
        custom.save(&dir).unwrap();
        let loaded = Settings::open(&dir);
        assert_eq!(loaded, custom);
        assert_eq!(loaded.language, LanguagePref::En);
        assert_eq!(loaded.resolved_theme(false), ThemeId::Sand);
        assert_eq!(loaded.resolved_theme(true), ThemeId::Mint);
        assert!(!loaded.ai.include_context);

        // 手改错乱的浅/深色槽、不认识的主题名或语言名、越界字号和残缺的 AI 配置都会被兜底纠正，不会连累其他字段。
        fs::write(
            dir.join("settings.json"),
            r#"{"language": "typo", "font_size": 200, "follow_system": true, "theme": "typo", "light_theme": "mint", "dark_theme": "sand", "ai": {"mode": "custom", "base_url": "", "model": "", "has_api_key": true}}"#,
        )
        .unwrap();
        let fixed = Settings::open(&dir);
        assert_eq!(fixed.language, LanguagePref::Auto);
        assert_eq!(fixed.font_size, Some(28));
        assert_eq!(fixed.theme, ThemeId::Cloud);
        assert_eq!(fixed.light_theme, ThemeId::Cloud);
        assert_eq!(fixed.dark_theme, ThemeId::Deepsea);
        assert_eq!(fixed.ai.mode, AiMode::Local);
        assert!(!fixed.ai.has_api_key);
        assert!(!fixed.ai.include_context);
        assert!(old.copy_on_select && old.osc52_clipboard && old.click_open_url);
        assert!(fixed.copy_on_select && fixed.osc52_clipboard && fixed.click_open_url);
        assert_eq!(old.sftp_edit_mode, SftpEditMode::Builtin);
        assert!(old.external_editor.is_empty());
        assert_eq!(
            sanitize_external_editor("  /usr/bin/code\n\x00  "),
            "/usr/bin/code"
        );
        assert!(sanitize_external_editor(&"a".repeat(600)).len() == 512);
        assert!(!old.term_ask_download_dir && old.term_download_dir.is_empty());
        assert_eq!(sanitize_download_dir("  /tmp/dl\r\n\x00 "), "/tmp/dl");
        assert_eq!(sanitize_download_dir(&"b".repeat(600)).len(), 512);
        let mut dl_custom = Settings::default();
        dl_custom.term_ask_download_dir = true;
        dl_custom.term_download_dir = "/tmp/vt-downloads".into();
        dl_custom.save(&dir).unwrap();
        let dl_loaded = Settings::open(&dir);
        assert!(dl_loaded.term_ask_download_dir);
        assert_eq!(dl_loaded.term_download_dir, "/tmp/vt-downloads");
        assert_eq!(dl_loaded.effective_term_download_dir(), PathBuf::from("/tmp/vt-downloads"));
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn migrate_legacy_dir_preserves_old_and_skips_symlinks_and_rdp() {
        let root = temp("migrate-legacy");
        let _ = fs::remove_dir_all(&root);
        let old_dir = root.join("ssh-tool");
        let new_dir = root.join("violetterm");
        fs::create_dir_all(old_dir.join("sync-backups")).unwrap();
        fs::write(old_dir.join("hosts.json"), br#"{"hosts":[]}"#).unwrap();
        fs::write(old_dir.join("sync-backups").join("b1.json"), b"backup").unwrap();
        fs::write(old_dir.join("temp.rdp"), b"must-skip").unwrap();
        #[cfg(unix)]
        let _ = std::os::unix::fs::symlink(old_dir.join("hosts.json"), old_dir.join("link.json"));

        assert!(migrate_legacy_dir(&old_dir, &new_dir).unwrap());
        assert_eq!(fs::read(new_dir.join("hosts.json")).unwrap(), br#"{"hosts":[]}"#);
        assert_eq!(fs::read(new_dir.join("sync-backups").join("b1.json")).unwrap(), b"backup");
        assert!(!new_dir.join("temp.rdp").exists());
        assert!(!new_dir.join("link.json").exists());
        // 旧目录原封不动保留作为兜底备份。
        assert!(old_dir.join("hosts.json").exists());

        // 若新目录已存在，不再覆盖。
        fs::write(new_dir.join("hosts.json"), b"new-data").unwrap();
        assert!(!migrate_legacy_dir(&old_dir, &new_dir).unwrap());
        assert_eq!(fs::read(new_dir.join("hosts.json")).unwrap(), b"new-data");
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn known_hosts_list_and_remove_handles_ipv6_and_corrupt_lines() {
        let dir = temp("known-list");
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let known = KnownHosts::open(&dir);
        let key_a = PublicKey::from_openssh(KEY_A).unwrap();
        let key_b = PublicKey::from_openssh(KEY_B).unwrap();
        known.remember("bastion.example.com", 22, &key_a).unwrap();
        known.remember("::1", 2222, &key_b).unwrap();
        let mut raw = fs::read_to_string(dir.join("known_hosts")).unwrap();
        raw.push_str("# comment line\nbroken_entry\n");
        fs::write(dir.join("known_hosts"), raw).unwrap();

        let entries = known.list().unwrap();
        assert_eq!(entries.len(), 2);
        assert_eq!(entries[0].display_host, "bastion.example.com:22");
        assert_eq!(entries[0].algorithm, "Ed25519");
        assert_eq!(entries[1].display_host, "[::1]:2222");

        assert!(known.remove(&entries[0].host_token, &entries[0].key_openssh).unwrap());
        assert!(!known.remove(&entries[0].host_token, &entries[0].key_openssh).unwrap());
        let left = known.list().unwrap();
        assert_eq!(left.len(), 1);
        assert_eq!(left[0].display_host, "[::1]:2222");
        // 未解析的注释行/坏行保留不被静默误删。
        let after = fs::read_to_string(dir.join("known_hosts")).unwrap();
        assert!(after.contains("# comment line"));
        assert!(after.contains("broken_entry"));
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn bookmarks_sanitize_dedup_and_cap() {
        let mut raw = vec![
            "  /etc/nginx  ".into(),
            "/etc/nginx".into(),
            "".into(),
            "/bad\npath".into(),
            format!("/{}", "a".repeat(1030)),
        ];
        for i in 0..40 {
            raw.push(format!("/opt/dir-{i}"));
        }
        sanitize_bookmarks(&mut raw);
        assert_eq!(raw.len(), MAX_BOOKMARKS);
        assert_eq!(raw[0], "/etc/nginx");
        assert_eq!(raw[1], "/opt/dir-0");
        assert!(!raw.iter().any(|s| s.contains('\n')));
        let s = Settings::default();
        assert!(s.sftp_show_hidden);
        assert!(!s.sftp_follow_terminal);
    }
}
