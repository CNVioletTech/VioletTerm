//! 文件的底层。本地和服务器用同一套说法：位置、条目、出错原因，和看、建、改名、删。
//! 传文件在 transfer.rs，画面在 app/files.rs。

use crate::{
    i18n::{self, Lang},
    ssh::{Link, runtime},
    trash,
};
use futures::{StreamExt as _, TryStreamExt as _, stream};
use russh_sftp::{
    client::{Config, RawSftpSession, error::Error as SftpError},
    extensions,
    protocol::{FileAttributes, FileType, OpenFlags, SftpHandle, SftpString, StatusCode},
};
use std::{
    borrow::Cow,
    fs, io,
    path::{Component, Path, PathBuf},
    pin::Pin,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
    },
    task::Poll,
    time::{Duration, Instant, UNIX_EPOCH},
};
use tokio::{
    io::{AsyncRead, AsyncWrite},
    sync::{Semaphore, SemaphorePermit},
    task::JoinHandle,
};

/// 服务器多久不回应就算断了，单位秒。
const PATIENCE: u64 = 120;
/// 看文件夹、删文件时，同时发出去的请求数。
const ABREAST: usize = 16;
/// 一个文件夹最多列这么多，整棵树最多这么多层。正常用不到，防服务器没完没了地给。
const MOST_ENTRIES: usize = 500_000;
pub const DEEPEST: usize = 128;
/// Windows 上盘符的上一层。
fn drives_label_for(lang: Lang) -> &'static str {
    match lang {
        Lang::ZhCn => "此电脑",
        Lang::En => "This PC",
    }
}

fn drives_label() -> &'static str {
    drives_label_for(i18n::live())
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Side {
    Local,
    Remote,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Trouble {
    /// 没有权限。
    Denied(Side),
    /// 找不到，可能刚被删掉或改名。
    Missing(Side),
    /// 名字已经有了。
    Taken,
    /// 同名的一个是文件、一个是文件夹。
    Clash,
    /// 本地磁盘满了。
    Full,
    /// 管道、设备这类，传不了。
    Odd,
    /// 服务器没开 SFTP。
    NoSftp,
    /// 服务器说不行，没说为什么。
    Refused,
    /// 传完一核对，大小对不上。
    Short,
    /// 东西太多或者套得太深。
    Huge,
    Lost,
    /// 用户取消的。
    Stopped,
    Other(String),
}

impl From<io::Error> for Trouble {
    fn from(err: io::Error) -> Self {
        match err.kind() {
            io::ErrorKind::PermissionDenied => Self::Denied(Side::Local),
            io::ErrorKind::NotFound => Self::Missing(Side::Local),
            io::ErrorKind::AlreadyExists => Self::Taken,
            io::ErrorKind::StorageFull | io::ErrorKind::QuotaExceeded => Self::Full,
            _ => Self::Other(err.to_string()),
        }
    }
}

impl From<SftpError> for Trouble {
    fn from(err: SftpError) -> Self {
        match err {
            SftpError::Status(status) => match status.status_code {
                StatusCode::PermissionDenied => Self::Denied(Side::Remote),
                StatusCode::NoSuchFile => Self::Missing(Side::Remote),
                StatusCode::NoConnection | StatusCode::ConnectionLost => Self::Lost,
                StatusCode::Failure => Self::Refused,
                _ => Self::Other(status.error_message),
            },
            SftpError::Limited(why) => Self::Other(why),
            SftpError::UnexpectedPacket => Self::Other(err.to_string()),
            // 剩下的都是通道断了：读不到、写不出、等太久。
            SftpError::IO(_) | SftpError::Timeout | SftpError::UnexpectedBehavior(_) => Self::Lost,
        }
    }
}

/// 一个文件或文件夹在哪。服务器上的名字不一定是 UTF-8，所以留着原样的字节。
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub enum Place {
    /// 空的表示“此电脑”，下面是各个盘符，只有 Windows 有。
    Local(PathBuf),
    Remote(SftpString),
}

impl Place {
    /// 服务器上登录后所在的文件夹。
    pub fn remote_home() -> Self {
        Self::Remote("".into())
    }

    pub fn local_home() -> Self {
        Self::Local(std::env::home_dir().unwrap_or_else(|| PathBuf::from("/")))
    }

    pub fn side(&self) -> Side {
        match self {
            Self::Local(_) => Side::Local,
            Self::Remote(_) => Side::Remote,
        }
    }

    /// Windows 的“此电脑”那一层。
    pub fn is_drives(&self) -> bool {
        matches!(self, Self::Local(path) if path.as_os_str().is_empty())
    }

    pub fn shown(&self) -> String {
        match self {
            Self::Local(path) if path.as_os_str().is_empty() => drives_label().into(),
            Self::Local(path) => path.display().to_string(),
            Self::Remote(path) => path.to_string_lossy().into_owned(),
        }
    }

    pub fn join(&self, name: &str) -> Self {
        match self {
            Self::Local(path) => Self::Local(path.join(name)),
            Self::Remote(path) => Self::Remote(path.join(name)),
        }
    }

    pub fn parent(&self) -> Option<Self> {
        match self {
            Self::Local(path) => match path.parent() {
                Some(up) => Some(Self::Local(up.into())),
                None if cfg!(windows) && !path.as_os_str().is_empty() => {
                    Some(Self::Local(PathBuf::new()))
                }
                None => None,
            },
            Self::Remote(path) => {
                let path = path.as_bytes();
                let path = path.strip_suffix(b"/").unwrap_or(path);
                match path.iter().rposition(|byte| *byte == b'/')? {
                    0 => Some(Self::Remote("/".into())),
                    cut => Some(Self::Remote((&path[..cut]).into())),
                }
            }
        }
    }

    /// 用户在路径栏里打的字。现在的位置用来算相对路径。
    pub fn typed(&self, text: &str) -> Self {
        let home = text.strip_prefix('~').filter(|rest| {
            rest.is_empty() || rest.starts_with('/') || cfg!(windows) && rest.starts_with('\\')
        });
        match self {
            Self::Local(_)
                if cfg!(windows)
                    && (text == drives_label_for(Lang::ZhCn)
                        || text.eq_ignore_ascii_case(drives_label_for(Lang::En))) =>
            {
                Self::Local(PathBuf::new())
            }
            Self::Local(now) => Self::Local(match (home, std::env::home_dir()) {
                (Some(rest), Some(home)) => home.join(rest.trim_start_matches(['/', '\\'])),
                _ => now.join(text),
            }),
            // 相对路径由服务器从登录后的文件夹算起，正好就是 ~。
            Self::Remote(now) => Self::Remote(match home {
                Some(rest) => rest.trim_start_matches('/').into(),
                None if text.starts_with('/') => text.into(),
                None => now.join(text),
            }),
        }
    }

    /// 把那边的一个条目放到这个文件夹里，该叫什么。
    pub fn receive(&self, entry: &Entry) -> Self {
        match self {
            // 服务器给的名字不能全信，不能让它写到别的文件夹去。
            Self::Local(path) => Self::Local(path.join(&*safe_name(&entry.name))),
            Self::Remote(path) => Self::Remote(path.join(entry.raw_name())),
        }
    }

    /// 自己就是 other，或者在 other 里面。
    pub fn is_inside(&self, other: &Self) -> bool {
        match (self, other) {
            (Self::Local(path), Self::Local(other)) => path.starts_with(other),
            (Self::Remote(path), Self::Remote(other)) => {
                let other = other.strip_suffix(b"/").unwrap_or(other);
                path.strip_prefix(other)
                    .is_some_and(|rest| rest.is_empty() || rest.starts_with(b"/"))
            }
            _ => false,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Kind {
    Folder,
    File,
    /// 管道、设备、指向不存在的链接。
    Other,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Entry {
    pub name: String,
    pub place: Place,
    /// 链接看的是它指向的东西。
    pub kind: Kind,
    pub link: bool,
    /// 软链接指向的原始目标路径（非软链接或读取失败时为 `None`）。
    pub link_target: Option<String>,
    /// 软链接目标不存在或不可达（断链）。
    pub broken_link: bool,
    /// Windows 本地文件隐藏属性（Unix 下恒为 `false`，靠 `.` 前缀判断）。
    pub win_hidden: bool,
    pub size: u64,
    /// 从 1970 年起的秒数。
    pub modified: Option<i64>,
    /// 谁能读写。Windows 本地的没有。
    pub mode: Option<u32>,
}

/// 断线时没来得及收拾、留在服务器上的。
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Leftover {
    /// 传到一半的临时文件，删掉就行。
    Part(SftpString),
    /// 要被盖掉的旧文件先挪到了 aside，不知道新的 part 有没有放到 to。
    Old { aside: SftpString, part: SftpString, to: SftpString },
}

/// 清洗显示用软链目标中的控制字符与 BiDi 控制符，防止终端/列表欺骗。
fn sanitize_display_target(raw: String) -> String {
    raw.chars()
        .map(|c| {
            if c.is_control() || matches!(c, '\u{202a}'..='\u{202e}' | '\u{2066}'..='\u{2069}') {
                '\u{FFFD}'
            } else {
                c
            }
        })
        .collect()
}

impl Entry {
    pub fn is_hidden(&self) -> bool {
        self.name.starts_with('.') || self.win_hidden
    }

    fn local(path: PathBuf, own: fs::Metadata) -> Self {
        let link = own.is_symlink();
        let win_hidden = is_win_hidden(&own);
        let (seen, link_target, broken_link) = if link {
            let target = fs::read_link(&path)
                .ok()
                .map(|p| sanitize_display_target(p.to_string_lossy().into_owned()));
            match fs::metadata(&path) {
                Ok(m) => (m, target, false),
                Err(err) if err.kind() == io::ErrorKind::NotFound => (own, target, true),
                Err(_) => (own, target, false),
            }
        } else {
            (own, None, false)
        };
        let kind = match () {
            _ if seen.is_dir() => Kind::Folder,
            _ if seen.is_file() => Kind::File,
            _ => Kind::Other,
        };
        let name = path.file_name().unwrap_or(path.as_os_str()).to_string_lossy().into_owned();
        let kind = if is_out_of_reach(&path) { Kind::Other } else { kind };
        Self {
            name,
            kind,
            link,
            link_target,
            broken_link,
            win_hidden,
            size: if kind == Kind::File { seen.len() } else { 0 },
            modified: seen.modified().ok().map(seconds),
            mode: mode_of(&seen),
            place: Place::Local(path),
        }
    }

    fn remote(
        path: SftpString,
        seen: &FileAttributes,
        link: bool,
        link_target: Option<String>,
        broken_link: bool,
    ) -> Self {
        let kind = match seen.file_type() {
            FileType::Dir => Kind::Folder,
            FileType::File => Kind::File,
            // 个别服务器不给类型，当普通文件。
            FileType::Other if seen.permissions.is_none() => Kind::File,
            FileType::Other | FileType::Symlink => Kind::Other,
        };
        let cut = path.iter().rposition(|byte| *byte == b'/').map_or(0, |cut| cut + 1);
        Self {
            name: String::from_utf8_lossy(&path[cut..]).into_owned(),
            kind,
            link,
            link_target,
            broken_link,
            win_hidden: false,
            size: if kind == Kind::File { seen.size.unwrap_or(0) } else { 0 },
            modified: seen.mtime.map(i64::from),
            mode: seen.permissions,
            place: Place::Remote(path),
        }
    }

    /// 传到服务器上用的名字，尽量保留原样的字节。
    fn raw_name(&self) -> Cow<'_, [u8]> {
        #[cfg(unix)]
        if let Place::Local(path) = &self.place
            && let Some(name) = path.file_name()
        {
            use std::os::unix::ffi::OsStrExt as _;
            return Cow::Borrowed(name.as_bytes());
        }
        Cow::Borrowed(self.name.as_bytes())
    }
}

/// 本地文件的权限。Windows 上没有这个说法。
pub fn mode_of(_seen: &fs::Metadata) -> Option<u32> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        return Some(_seen.permissions().mode());
    }
    #[cfg(not(unix))]
    None
}

fn seconds(time: std::time::SystemTime) -> i64 {
    match time.duration_since(UNIX_EPOCH) {
        Ok(after) => after.as_secs() as i64,
        Err(before) => -(before.duration().as_secs() as i64),
    }
}

/// Windows 不许用的文件名，比如 `con`、`nul.txt`。
fn is_reserved(name: &str) -> bool {
    let stem = name.split('.').next().unwrap_or(name).trim_end();
    let numbered = |stem: &str| {
        let (word, digit) = stem.split_at_checked(3).unwrap_or(("", ""));
        (word.eq_ignore_ascii_case("com") || word.eq_ignore_ascii_case("lpt"))
            && matches!(digit.as_bytes(), [b'1'..=b'9'])
    };
    ["con", "prn", "aux", "nul"].iter().any(|word| stem.eq_ignore_ascii_case(word)) || numbered(stem)
}

fn is_bad(c: char, windows: bool) -> bool {
    matches!(c, '/' | '\0') || windows && (c.is_control() || "<>:\"\\|?*".contains(c))
}

/// 用户起的名字能不能用。
pub fn is_good_name(name: &str, side: Side) -> bool {
    let windows = cfg!(windows) && side == Side::Local;
    !matches!(name, "" | "." | "..")
        && !name.contains(|c| is_bad(c, windows))
        && !(windows && (name.ends_with(['.', ' ']) || is_reserved(name)))
}

/// 服务器上的名字存到本地时，不能用的符号换成下划线。
fn safe_name(name: &str) -> Cow<'_, str> {
    safe_name_on(name, cfg!(windows))
}

fn safe_name_on(name: &str, windows: bool) -> Cow<'_, str> {
    if matches!(name, "" | "." | "..") {
        return "_".into();
    }
    let mut safe = Cow::Borrowed(name);
    if name.contains(|c| is_bad(c, windows)) {
        safe = name.replace(|c| is_bad(c, windows), "_").into();
    }
    if windows && (safe.ends_with(['.', ' ']) || is_reserved(&safe)) {
        // 设备名带后缀也不行，所以加在最前面。
        safe = format!("_{}", safe.trim_end_matches(['.', ' '])).into();
    }
    safe
}

/// 在后台线程里做，界面这边等结果。不等了（丢掉它）就停下。
pub fn background<T: Send + 'static>(
    work: impl Future<Output = Result<T, Trouble>> + Send + 'static,
) -> Background<T> {
    Background(runtime().spawn(work))
}

pub struct Background<T>(JoinHandle<Result<T, Trouble>>);

impl<T> Future for Background<T> {
    type Output = Result<T, Trouble>;

    fn poll(mut self: Pin<&mut Self>, cx: &mut std::task::Context<'_>) -> Poll<Self::Output> {
        Pin::new(&mut self.0).poll(cx).map(|end| end.unwrap_or(Err(Trouble::Stopped)))
    }
}

impl<T> Drop for Background<T> {
    fn drop(&mut self) {
        self.0.abort();
    }
}

/// 会卡住的活（读写本地磁盘）放到专门的线程里。
pub(crate) async fn blocking<T: Send + 'static>(
    work: impl FnOnce() -> Result<T, Trouble> + Send + 'static,
) -> Result<T, Trouble> {
    tokio::task::spawn_blocking(work)
        .await
        .unwrap_or_else(|err| Err(Trouble::Other(err.to_string())))
}

fn list_local(at: &Path) -> Result<Vec<Entry>, Trouble> {
    if at.as_os_str().is_empty() {
        return Ok(drives());
    }
    let mut all = Vec::new();
    for item in fs::read_dir(at)? {
        // 列到一半被删掉的，跳过。
        let Ok((item, own)) = item.and_then(|item| item.metadata().map(|own| (item, own))) else {
            continue;
        };
        if !is_system(&own) {
            all.push(Entry::local(item.path(), own));
        }
    }
    Ok(all)
}

/// 把权限位格式化为 9 字符 POSIX 字符串（断链显示 `lrwxrwxrwx`，无权限信息如 Windows 本地显示 `—`）。
pub fn format_mode(mode: Option<u32>, broken_link: bool) -> String {
    if broken_link {
        return "lrwxrwxrwx".into();
    }
    let Some(m) = mode else {
        return "—".into();
    };
    let mut out = String::with_capacity(9);
    let bit = |mask: u32, ch: char| if (m & mask) != 0 { ch } else { '-' };
    out.push(bit(0o400, 'r'));
    out.push(bit(0o200, 'w'));
    out.push(match (m & 0o100 != 0, m & 0o4000 != 0) {
        (true, true) => 's',
        (false, true) => 'S',
        (true, false) => 'x',
        (false, false) => '-',
    });
    out.push(bit(0o040, 'r'));
    out.push(bit(0o020, 'w'));
    out.push(match (m & 0o010 != 0, m & 0o2000 != 0) {
        (true, true) => 's',
        (false, true) => 'S',
        (true, false) => 'x',
        (false, false) => '-',
    });
    out.push(bit(0o004, 'r'));
    out.push(bit(0o002, 'w'));
    out.push(match (m & 0o001 != 0, m & 0o1000 != 0) {
        (true, true) => 't',
        (false, true) => 'T',
        (true, false) => 'x',
        (false, false) => '-',
    });
    out
}

/// 把权限位格式化为 4 位八进制（如 `0755` / `4755`）。
pub fn format_octal_mode(mode: u32) -> String {
    if (mode & 0o7000) != 0 {
        format!("{:04o}", mode & 0o7777)
    } else {
        format!("0{:03o}", mode & 0o0777)
    }
}

/// 解析 3 或 4 位八进制权限字符串（如 `"755"`、`"0644"`、`"4755"`），拒绝非法字符与越界值。
pub fn parse_octal_mode(raw: &str) -> Option<u32> {
    let trimmed = raw.trim();
    if !(3..=4).contains(&trimmed.len()) || !trimmed.bytes().all(|b| (b'0'..=b'7').contains(&b)) {
        return None;
    }
    u32::from_str_radix(trimmed, 8).ok().map(|v| v & 0o7777)
}

/// Windows 自己藏起来的系统文件，资源管理器默认也不显示。
fn is_system(_own: &fs::Metadata) -> bool {
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt as _;
        const HIDDEN_AND_SYSTEM: u32 = 0x2 | 0x4;
        return _own.file_attributes() & HIDDEN_AND_SYSTEM == HIDDEN_AND_SYSTEM;
    }
    #[cfg(not(windows))]
    false
}

fn is_win_hidden(_own: &fs::Metadata) -> bool {
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt as _;
        const FILE_ATTRIBUTE_HIDDEN: u32 = 0x2;
        return _own.file_attributes() & FILE_ATTRIBUTE_HIDDEN != 0;
    }
    #[cfg(not(windows))]
    false
}

fn drives() -> Vec<Entry> {
    let drive = |letter: u8| {
        let path = PathBuf::from(format!("{}:\\", letter as char));
        path.exists().then(|| Entry {
            name: format!("{}:", letter as char),
            place: Place::Local(path),
            kind: Kind::Folder,
            link: false,
            link_target: None,
            broken_link: false,
            win_hidden: false,
            size: 0,
            modified: None,
            mode: None,
        })
    };
    (b'A'..=b'Z').filter_map(drive).collect()
}

/// 相对路径和 `..` 换成完整的位置。
fn settle_local(at: &Path) -> io::Result<PathBuf> {
    if at.as_os_str().is_empty() {
        return Ok(PathBuf::new());
    }
    let at = std::path::absolute(at)?;
    if at.components().any(|part| part == Component::ParentDir) {
        return fs::canonicalize(at);
    }
    Ok(at)
}

/// Windows 会悄悄去掉名字结尾的点和空格，照这种名字去开、去删，碰到的是另一个文件。
/// 别的系统（比如 WSL）能建出这种名字来，只能看，不能动。
pub fn is_out_of_reach(path: &Path) -> bool {
    let name = path.file_name().unwrap_or_default().to_string_lossy();
    cfg!(windows) && name.ends_with(['.', ' '])
}

fn rename_local(from: &Path, to: &Path) -> Result<(), Trouble> {
    // 只改大小写时，不分大小写的磁盘上“已经有的那个”就是它自己。Windows 自己分得清。
    #[cfg(unix)]
    if is_same(from, to) {
        return Ok(fs::rename(from, to)?);
    }
    move_new(from, to)
}

/// 两个名字指的是不是同一个文件，只差大小写。
#[cfg(unix)]
fn is_same(from: &Path, to: &Path) -> bool {
    use std::os::unix::fs::MetadataExt as _;
    let id = |path| fs::symlink_metadata(path).map(|seen| (seen.dev(), seen.ino())).ok();
    from.to_string_lossy().to_lowercase() == to.to_string_lossy().to_lowercase()
        && id(from).is_some_and(|from| id(to) == Some(from))
}

/// 换个名字，已经有同名的就不动。系统自带的改名会悄悄盖掉。
#[cfg(unix)]
pub fn move_new(from: &Path, to: &Path) -> Result<(), Trouble> {
    if fs::symlink_metadata(from)?.is_dir() {
        // 文件夹盖不掉有东西的文件夹，看一眼就够了。
        if fs::symlink_metadata(to).is_ok() {
            return Err(Trouble::Taken);
        }
        return Ok(fs::rename(from, to)?);
    }
    // 先占住名字：占不到就是已经有了，占到了别人也抢不走。
    fs::File::options().write(true).create_new(true).open(to)?;
    if let Err(err) = fs::rename(from, to) {
        let _ = fs::remove_file(to);
        return Err(err.into());
    }
    Ok(())
}

#[cfg(windows)]
pub fn move_new(from: &Path, to: &Path) -> Result<(), Trouble> {
    use std::os::windows::ffi::OsStrExt as _;
    use windows_sys::Win32::Storage::FileSystem::MoveFileExW;
    if is_out_of_reach(from) || is_out_of_reach(to) {
        return Err(Trouble::Other(crate::copy::get().name_bad.into()));
    }
    let wide = |path: &Path| -> io::Result<Vec<u16>> {
        let path = std::path::absolute(path)?;
        let text = path.as_os_str();
        // 超过 260 个字的路径要加这个开头，系统才认。
        let plain = matches!(path.components().next(), Some(Component::Prefix(drive))
            if matches!(drive.kind(), std::path::Prefix::Disk(_)));
        let start = if plain && text.len() > 240 { "\\\\?\\" } else { "" };
        Ok(start.encode_utf16().chain(text.encode_wide()).chain([0]).collect())
    };
    let (from, to) = (wide(from)?, wide(to)?);
    // SAFETY: 两个都以 0 结尾，调用期间一直有效。
    match unsafe { MoveFileExW(from.as_ptr(), to.as_ptr(), 0) } {
        0 => Err(io::Error::last_os_error().into()),
        _ => Ok(()),
    }
}

/// 服务器上的一条 SFTP 通道。
pub struct Sftp {
    pub raw: RawSftpSession,
    /// 服务器能不能“改名并盖掉原来的”。
    swaps: bool,
}

impl Sftp {
    pub async fn start(
        stream: impl AsyncRead + AsyncWrite + Unpin + Send + 'static,
    ) -> Result<Self, Trouble> {
        let config = Config { request_timeout_secs: PATIENCE, ..Config::default() };
        let raw = RawSftpSession::new_with_config(stream, config);
        let version = raw.init().await.map_err(|err| match err {
            SftpError::Timeout => Trouble::Lost,
            _ => Trouble::NoSftp,
        })?;
        let swaps = version.extensions.get(extensions::POSIX_RENAME).is_some_and(|v| v == "1");
        Ok(Self { raw, swaps })
    }

    async fn list(self: &Arc<Self>, at: &SftpString) -> Result<Vec<Entry>, Trouble> {
        let folder = Opened(self.clone(), Some(self.raw.opendir(at).await?.handle));
        let mut found = Vec::new();
        while let Some(handle) = &folder.1 {
            match self.raw.readdir(handle).await {
                Ok(_) if found.len() > MOST_ENTRIES => return Err(Trouble::Huge),
                Ok(some) => found.extend(some.files),
                Err(SftpError::Status(end)) if end.status_code == StatusCode::Eof => break,
                Err(err) => return Err(err.into()),
            }
        }
        drop(folder);
        // 名字里带斜杠的不正常，不认。
        found.retain(|file| {
            !matches!(file.filename.as_bytes(), b"" | b"." | b"..") && !file.filename.contains(&b'/')
        });
        // 链接并发问 stat 与 readlink：既知道目标类型和是否断链，也拿到目标路径展示。
        let all = stream::iter(found).map(|file| async move {
            let path = at.join(&file.filename);
            let link = file.attrs.is_symlink();
            if link {
                let (aim, target) = tokio::join!(self.raw.stat(&path), self.raw.readlink(&path));
                let link_target = target
                    .ok()
                    .and_then(|mut n| n.files.pop())
                    .map(|f| sanitize_display_target(f.filename.to_string_lossy().into_owned()));
                let (attrs, broken_link) = match aim {
                    Ok(found) => (found.attrs, false),
                    Err(err) => match Trouble::from(err) {
                        Trouble::Missing(_) => (file.attrs, true),
                        Trouble::Lost => return Err(Trouble::Lost),
                        _ => (file.attrs, false),
                    },
                };
                Ok(Entry::remote(path, &attrs, true, link_target, broken_link))
            } else {
                Ok(Entry::remote(path, &file.attrs, false, None, false))
            }
        });
        all.buffered(ABREAST).try_collect().await
    }

    async fn info(&self, at: &SftpString) -> Result<Option<Entry>, Trouble> {
        match self.raw.stat(at).await {
            Ok(found) => Ok(Some(Entry::remote(at.clone(), &found.attrs, false, None, false))),
            Err(err) => match err.into() {
                Trouble::Missing(_) => Ok(None),
                why => Err(why),
            },
        }
    }

    pub async fn real(&self, at: &SftpString) -> Result<SftpString, Trouble> {
        let at = if at.is_empty() { &".".into() } else { at };
        let mut found = self.raw.realpath(at).await?.files;
        found.pop().map(|file| file.filename).ok_or(Trouble::Missing(Side::Remote))
    }

    /// 改名，有同名的就不动。
    pub async fn rename(&self, from: &SftpString, to: &SftpString) -> Result<(), Trouble> {
        // 按规矩服务器自己会拦，但有的服务器会直接盖掉，所以先看一眼。
        if self.raw.lstat(to).await.is_ok() {
            return Err(Trouble::Taken);
        }
        self.raw.rename(from, to).await?;
        Ok(())
    }

    /// 用 from 换掉 to。断在半路、旧文件没能放回去的，记到 left 里。
    pub(crate) async fn replace(
        &self,
        from: &SftpString,
        to: &SftpString,
        left: &Mutex<Vec<Leftover>>,
    ) -> Result<(), Trouble> {
        if self.swaps {
            self.raw.posix_rename(from, to).await?;
            return Ok(());
        }
        // 不能直接盖的服务器：先把旧的挪开，新的放好了再删；没放好就把旧的挪回来。
        let aside = aside(from);
        let put = async {
            self.raw.rename(to, &aside).await?;
            self.raw.rename(from, to).await
        };
        let end = put.await;
        // 断线的时候不知道走到了哪一步，重连后看一眼就清楚了。
        let old = Leftover::Old { aside: aside.clone(), part: from.clone(), to: to.clone() };
        if !self.tidy(&old).await {
            left.lock().unwrap().push(old);
        }
        end?;
        Ok(())
    }

    /// 收拾一样留下的东西。返回收拾好了没有。
    async fn tidy(&self, left: &Leftover) -> bool {
        let gone = |done: Result<_, SftpError>| match done.map_err(Trouble::from) {
            Ok(_) | Err(Trouble::Missing(_)) => true,
            Err(_) => false,
        };
        match left {
            Leftover::Part(part) => gone(self.raw.remove(part).await),
            Leftover::Old { aside, part, to } => {
                let there = async |at| match self.raw.lstat(at).await.map_err(Trouble::from) {
                    Ok(_) => Some(true),
                    Err(Trouble::Missing(_)) => Some(false),
                    Err(_) => None,
                };
                let (Some(old), Some(waiting), Some(taken)) =
                    (there(aside).await, there(part).await, there(to).await)
                else {
                    return false;
                };
                let settled = match (old, taken) {
                    // 旧的根本没挪走，或者已经放回去了。
                    (false, _) => true,
                    (true, false) => gone(self.raw.rename(aside, to).await),
                    // 新的不在原处了，就是放好了，旧的可以删。
                    (true, true) if !waiting => gone(self.raw.remove(aside).await),
                    // 新的没放好，位置却被别的程序占了。旧的不能删，就留在旁边。
                    (true, true) => true,
                };
                settled && gone(self.raw.remove(part).await)
            }
        }
    }

    /// 批量修改权限（绝不跟随软链接，递归时限制深度与条目总数防死循环）。
    async fn chmod_one(&self, at: &SftpString, perm: u32) -> Result<(), Trouble> {
        let now = match self.raw.lstat(at).await.map_err(Trouble::from) {
            Ok(now) => now,
            Err(Trouble::Missing(_)) => return Ok(()),
            Err(why) => return Err(why),
        };
        if now.attrs.is_symlink() {
            return Ok(());
        }
        let attrs = FileAttributes {
            permissions: Some(perm),
            ..Default::default()
        };
        self.raw
            .setstat(at, attrs)
            .await
            .map(|_| ())
            .map_err(Trouble::from)
    }

    async fn list_child_paths_no_links(
        self: &Arc<Self>,
        at: &SftpString,
    ) -> Result<Vec<(SftpString, bool)>, Trouble> {
        let folder = Opened(self.clone(), Some(self.raw.opendir(at).await?.handle));
        let mut children = Vec::new();
        while let Some(handle) = &folder.1 {
            match self.raw.readdir(handle).await {
                Ok(some) => {
                    for file in some.files {
                        if matches!(file.filename.as_bytes(), b"" | b"." | b"..")
                            || file.filename.contains(&b'/')
                            || file.attrs.is_symlink()
                        {
                            continue;
                        }
                        children.push((at.join(&file.filename), file.attrs.is_dir()));
                        if children.len() > MOST_ENTRIES {
                            return Err(Trouble::Huge);
                        }
                    }
                }
                Err(SftpError::Status(end)) if end.status_code == StatusCode::Eof => break,
                Err(err) => return Err(err.into()),
            }
        }
        Ok(children)
    }

    async fn chmod(
        self: &Arc<Self>,
        what: Vec<Entry>,
        perm: u32,
        recursive: bool,
    ) -> Result<(), Trouble> {
        if !recursive {
            let sftp = self.clone();
            return stream::iter(what)
                .map(|entry| {
                    let sftp = sftp.clone();
                    async move {
                        let at = entry.place.on_server().clone();
                        sftp.chmod_one(&at, perm).await
                    }
                })
                .buffer_unordered(ABREAST)
                .try_collect()
                .await;
        }
        let mut files = Vec::new();
        let mut levels: Vec<Vec<SftpString>> = Vec::new();
        let mut level: Vec<SftpString> =
            what.into_iter().map(|entry| entry.place.on_server().clone()).collect();
        let mut visited = 0usize;
        while !level.is_empty() {
            if levels.len() > DEEPEST {
                return Err(Trouble::Huge);
            }
            let current = std::mem::take(&mut level);
            let sftp = self.clone();
            let step = stream::iter(current).map(|at| {
                let sftp = sftp.clone();
                async move {
                    let now = match sftp.raw.lstat(&at).await.map_err(Trouble::from) {
                        Ok(now) => now,
                        Err(Trouble::Missing(_)) => return Ok(None),
                        Err(why) => return Err(why),
                    };
                    if now.attrs.is_symlink() {
                        return Ok(None);
                    }
                    if now.attrs.is_dir() {
                        let children = sftp.list_child_paths_no_links(&at).await?;
                        Ok(Some((at, Some(children))))
                    } else {
                        Ok(Some((at, None)))
                    }
                }
            });
            let results: Vec<Option<(SftpString, Option<Vec<(SftpString, bool)>>)>> =
                step.buffer_unordered(ABREAST).try_collect().await?;
            let mut cur_dirs = Vec::new();
            for item in results.into_iter().flatten() {
                visited += 1;
                if visited > 4 * MOST_ENTRIES {
                    return Err(Trouble::Huge);
                }
                match item {
                    (dir_at, Some(children)) => {
                        cur_dirs.push(dir_at);
                        for (child_at, is_dir) in children {
                            if is_dir {
                                level.push(child_at);
                            } else {
                                files.push(child_at);
                                visited += 1;
                                if visited > 4 * MOST_ENTRIES {
                                    return Err(Trouble::Huge);
                                }
                            }
                        }
                    }
                    (file_at, None) => files.push(file_at),
                }
            }
            if !cur_dirs.is_empty() {
                levels.push(cur_dirs);
            }
        }
        // 后序改权：先改文件，再从最深子目录逐级向上改目录，防止提前剥离 +x/+r 锁死目录。
        let sftp = self.clone();
        stream::iter(files)
            .map(|at| {
                let sftp = sftp.clone();
                async move { sftp.chmod_one(&at, perm).await }
            })
            .buffer_unordered(ABREAST)
            .try_collect::<()>()
            .await?;
        for dirs in levels.into_iter().rev() {
            let sftp = self.clone();
            stream::iter(dirs)
                .map(|at| {
                    let sftp = sftp.clone();
                    async move { sftp.chmod_one(&at, perm).await }
                })
                .buffer_unordered(ABREAST)
                .try_collect::<()>()
                .await?;
        }
        Ok(())
    }

    /// 连里面的东西一起删。链接只删链接本身，不碰它指向的东西。
    async fn delete(self: &Arc<Self>, what: Vec<Entry>) -> Result<(), Trouble> {
        let folder = |entry: &Entry| entry.kind == Kind::Folder && !entry.link;
        let (mut files, mut links, mut levels) = (Vec::new(), Vec::new(), Vec::new());
        let mut level = what;
        while !level.is_empty() {
            let (folders, rest): (Vec<_>, Vec<_>) = level.drain(..).partition(folder);
            files.extend(rest);
            if levels.len() > DEEPEST || files.len() > 4 * MOST_ENTRIES {
                return Err(Trouble::Huge);
            }
            // 列表可能是一会儿之前的：文件夹要是已经换成了链接，只删链接，不能走进去。
            let look = |entry: Entry| async move {
                let at = entry.place.on_server();
                match self.raw.lstat(at).await.map_err(Trouble::from) {
                    Ok(now) if now.attrs.is_dir() => {
                        Ok(Some((at.clone(), Some(self.list(at).await?))))
                    }
                    Ok(_) => Ok(Some((at.clone(), None))),
                    Err(Trouble::Missing(_)) => Ok(None),
                    Err(why) => Err(why),
                }
            };
            let looked: Vec<_> =
                stream::iter(folders).map(look).buffer_unordered(ABREAST).try_collect().await?;
            let mut places = Vec::new();
            for (at, inside) in looked.into_iter().flatten() {
                match inside {
                    Some(inside) => {
                        places.push(at);
                        level.extend(inside);
                    }
                    None => links.push(at),
                }
            }
            levels.push(places);
        }
        // 已经不在了也算删掉。
        let gone = |done: Result<_, SftpError>| match done.map_err(Trouble::from) {
            Ok(_) | Err(Trouble::Missing(_)) => Ok(()),
            Err(why) => Err(why),
        };
        let files = files.into_iter().map(|entry| entry.place.on_server().clone()).chain(links);
        let remove = |at: SftpString| async move { gone(self.raw.remove(at).await) };
        let files = stream::iter(files).map(remove).buffer_unordered(ABREAST);
        files.try_collect::<()>().await?;
        for places in levels.into_iter().rev() {
            let remove = |at: SftpString| async move { gone(self.raw.rmdir(at).await) };
            let folders = stream::iter(places).map(remove).buffer_unordered(ABREAST);
            folders.try_collect::<()>().await?;
        }
        Ok(())
    }
}

impl Place {
    /// 已经知道是服务器上的，取出它的路径。
    fn on_server(&self) -> &SftpString {
        match self {
            Self::Remote(path) => path,
            Self::Local(_) => unreachable!(
                "{}",
                i18n::tr("本地文件不该交给服务器", "local file should not be sent to server")
            ),
        }
    }
}

/// 旧文件临时挪到哪儿。名字看得见（不以点开头），万一没能放回去，用户自己也找得到。
fn aside(part: &SftpString) -> SftpString {
    let cut = part.iter().rposition(|byte| *byte == b'/').map_or(0, |cut| cut + 1);
    let name = part[cut..].strip_prefix(b".").unwrap_or(&part[cut..]);
    let name = name.strip_suffix(b".part").unwrap_or(name);
    [&part[..cut], name, b".old"].concat().into()
}

/// 服务器上打开着的文件夹。列到一半不要了，也会关上。
struct Opened(Arc<Sftp>, Option<SftpHandle>);

impl Drop for Opened {
    fn drop(&mut self) {
        if let Some(handle) = self.1.take() {
            let sftp = self.0.clone();
            runtime().spawn(async move {
                let _ = sftp.raw.close(handle).await;
            });
        }
    }
}

/// 管着同时有多少块数据在路上，按网速自己调。
///
/// 传文件和终端走同一条连接，在路上的太多，打一个字要等前面的都送完才有回音；
/// 太少又跑不满网速。所以看每一块多久有回应：比最快的时候慢太多就是排队了，少放一点。
pub struct Flow {
    seats: Semaphore,
    pace: Mutex<Pace>,
}

/// 占着的一个位置。中途丢掉也会还回去。
pub struct Seat<'a> {
    flow: &'a Flow,
    permit: SemaphorePermit<'a>,
    since: Instant,
}

struct Pace {
    /// 现在有几个位置，和想要几个。
    seats: usize,
    wanted: usize,
    /// 最快的一次回应，约等于不排队时来回要多久。
    quickest: Duration,
    /// 这一轮收到几个回应、一共多久。
    count: usize,
    total: Duration,
}

impl Pace {
    const LEAST: usize = 2;
    const MOST: usize = 64;
    const START: usize = 16;
    /// 最多让别人多等这么久。
    const QUEUE: Duration = Duration::from_millis(120);

    fn new() -> Self {
        Self {
            seats: Self::START,
            wanted: Self::START,
            quickest: Duration::MAX,
            count: 0,
            total: Duration::ZERO,
        }
    }

    /// 收到一个回应。每收够一轮调一次。
    fn mark(&mut self, took: Duration) {
        self.quickest = self.quickest.min(took);
        self.count += 1;
        self.total += took;
        if self.count < self.wanted {
            return;
        }
        let usual = self.total / self.count as u32;
        let limit = self.quickest + Self::QUEUE;
        let next = if usual > limit {
            let fit = self.wanted as f64 * limit.as_secs_f64() / usual.as_secs_f64();
            (fit as usize).max(self.wanted / 2)
        } else if usual < limit - Self::QUEUE / 4 {
            self.wanted + (self.wanted / 4).max(1)
        } else {
            self.wanted
        };
        self.wanted = next.clamp(Self::LEAST, Self::MOST);
        (self.count, self.total) = (0, Duration::ZERO);
    }
}

impl Flow {
    fn new() -> Self {
        Self { seats: Semaphore::new(Pace::START), pace: Mutex::new(Pace::new()) }
    }

    pub async fn take(&self) -> Seat<'_> {
        let permit = self
            .seats
            .acquire()
            .await
            .expect(i18n::tr("从来不关", "flow semaphore is never closed"));
        Seat { flow: self, permit, since: Instant::now() }
    }
}

impl Seat<'_> {
    /// 有回应了，把位置让出来。
    pub fn done(self) {
        let mut pace = self.flow.pace.lock().unwrap();
        pace.mark(self.since.elapsed());
        if pace.seats > pace.wanted {
            self.permit.forget();
            pace.seats -= 1;
        } else {
            self.flow.seats.add_permits(pace.wanted - pace.seats);
            pace.seats = pace.wanted;
        }
    }
}

/// 干活的一条线：本地的事直接做，第一次用到服务器时才开 SFTP。
/// 浏览和传输各用一条，传大文件时照样能翻文件夹。
pub struct Lane {
    /// 只有单元测试里没有。
    link: Option<Arc<Link>>,
    sftp: tokio::sync::Mutex<Option<Arc<Sftp>>>,
    /// 通道坏了，下次用的时候重开一条。整条连接断了的话，重开也会说断了。
    broken: AtomicBool,
    /// 上次确认通道好着是什么时候。
    checked: Mutex<Option<Instant>>,
    pub flow: Flow,
}

impl Lane {
    pub fn new(link: Arc<Link>) -> Arc<Self> {
        Arc::new(Self {
            link: Some(link),
            sftp: Default::default(),
            broken: AtomicBool::new(false),
            checked: Mutex::default(),
            flow: Flow::new(),
        })
    }

    #[cfg(all(test, unix))]
    pub fn local() -> Arc<Self> {
        Arc::new(Self {
            link: None,
            sftp: Default::default(),
            broken: AtomicBool::new(false),
            checked: Mutex::default(),
            flow: Flow::new(),
        })
    }

    pub async fn sftp(&self) -> Result<Arc<Sftp>, Trouble> {
        let mut now = self.sftp.lock().await;
        if let Some(sftp) = &*now
            && !self.broken.load(Ordering::Relaxed)
        {
            return Ok(sftp.clone());
        }
        let link = self.link.as_ref().ok_or(Trouble::Lost)?;
        let fresh = Arc::new(Sftp::start(link.sftp().await?).await?);
        self.broken.store(false, Ordering::Relaxed);
        *now = Some(fresh.clone());
        Ok(fresh)
    }

    /// 做完一件事看一眼结果，通道断了就记下来。
    pub fn note<T>(&self, end: Result<T, Trouble>) -> Result<T, Trouble> {
        if matches!(end, Err(Trouble::Lost)) {
            self.broken.store(true, Ordering::Relaxed);
        }
        end
    }

    /// 开始传之前看看通道还在不在，断了的话后面会重开一条。刚看过就不看了。
    pub async fn wake(&self) {
        let fresh = |at: Instant| at.elapsed() < Duration::from_secs(1);
        if !self.checked.lock().unwrap().is_some_and(fresh) {
            let _ = self.note(self.real(&Place::remote_home()).await);
            *self.checked.lock().unwrap() = Some(Instant::now());
        }
    }

    /// 打开一个文件夹，返回它完整的位置和里面的东西。
    pub async fn open(&self, at: Place) -> Result<(Place, Vec<Entry>), Trouble> {
        match self.note(self.look(at.clone()).await) {
            // 可能只是这条通道断了，换一条再试一次。
            Err(Trouble::Lost) => self.note(self.look(at).await),
            end => end,
        }
    }

    async fn look(&self, at: Place) -> Result<(Place, Vec<Entry>), Trouble> {
        let at = match at {
            Place::Local(path) => Place::Local(blocking(move || Ok(settle_local(&path)?)).await?),
            Place::Remote(path) => {
                let settled = path.starts_with(b"/")
                    && !path[1..].split(|byte| *byte == b'/').any(|part| matches!(part, b"." | b".."));
                if settled {
                    let bytes = path.as_bytes();
                    let trimmed = if bytes.len() > 1 {
                        let mut end = bytes.len();
                        while end > 1 && bytes[end - 1] == b'/' {
                            end -= 1;
                        }
                        &bytes[..end]
                    } else {
                        bytes
                    };
                    Place::Remote(trimmed.into())
                } else {
                    Place::Remote(self.sftp().await?.real(&path).await?)
                }
            }
        };
        let found = self.list(&at).await?;
        Ok((at, found))
    }

    pub async fn list(&self, at: &Place) -> Result<Vec<Entry>, Trouble> {
        match at.clone() {
            Place::Local(path) => blocking(move || list_local(&path)).await,
            Place::Remote(path) => self.sftp().await?.list(&path).await,
        }
    }

    /// 这个位置上有什么。没有就是 None。
    pub async fn info(&self, at: &Place) -> Result<Option<Entry>, Trouble> {
        match at.clone() {
            Place::Local(path) => {
                blocking(move || match fs::symlink_metadata(&path) {
                    Ok(seen) => Ok(Some(Entry::local(path, seen))),
                    Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(None),
                    Err(err) => Err(err.into()),
                })
                .await
            }
            Place::Remote(path) => self.sftp().await?.info(&path).await,
        }
    }

    /// 顺着链接找到真正的位置。
    pub async fn real(&self, at: &Place) -> Result<Place, Trouble> {
        match at.clone() {
            Place::Local(path) => {
                blocking(move || Ok(Place::Local(fs::canonicalize(path)?))).await
            }
            Place::Remote(path) => Ok(Place::Remote(self.sftp().await?.real(&path).await?)),
        }
    }

    /// mode 是照着哪个文件夹的权限建，没有就按默认的。
    pub async fn make_folder(&self, at: &Place, mode: Option<u32>) -> Result<(), Trouble> {
        // 自己总得进得去，不然里面的东西放不了。
        let mode = mode.map(|mode| mode & 0o777 | 0o700);
        match at.clone() {
            Place::Local(path) => {
                blocking(move || {
                    #[allow(unused_mut)]
                    let mut maker = fs::DirBuilder::new();
                    #[cfg(unix)]
                    if let Some(mode) = mode {
                        std::os::unix::fs::DirBuilderExt::mode(&mut maker, mode);
                    }
                    Ok(maker.create(path)?)
                })
                .await
            }
            Place::Remote(path) => {
                let sftp = self.sftp().await?;
                let looks = FileAttributes { permissions: mode, ..Default::default() };
                let res = match sftp.raw.mkdir(&path, looks).await {
                    Ok(_) => Ok(()),
                    Err(err) => match err.into() {
                        Trouble::Refused if sftp.raw.lstat(&path).await.is_ok() => Err(Trouble::Taken),
                        why => Err(why),
                    },
                };
                self.note(res)
            }
        }
    }

    /// 新建空白文件（若同名已存在则返回 `Trouble::Taken`，绝不截断已有文件）。
    pub async fn make_file(&self, at: &Place) -> Result<(), Trouble> {
        match at.clone() {
            Place::Local(path) => {
                blocking(move || {
                    if is_out_of_reach(&path) {
                        return Err(Trouble::Other(crate::copy::get().name_bad.into()));
                    }
                    fs::OpenOptions::new()
                        .write(true)
                        .create_new(true)
                        .open(path)?;
                    Ok(())
                })
                .await
            }
            Place::Remote(path) => {
                let sftp = self.sftp().await?;
                let flags = OpenFlags::WRITE | OpenFlags::CREATE | OpenFlags::EXCLUDE;
                let res = match sftp.raw.open(&path, flags, FileAttributes::empty()).await {
                    Ok(opened) => {
                        let _ = sftp.raw.close(opened.handle).await;
                        Ok(())
                    }
                    Err(err) => match err.into() {
                        Trouble::Refused if sftp.raw.lstat(&path).await.is_ok() => {
                            Err(Trouble::Taken)
                        }
                        why => Err(why),
                    },
                };
                self.note(res)
            }
        }
    }

    /// 修改文件或目录权限。严格不跟随软链接（每项与递归子节点均重新 `lstat` / `symlink_metadata` 校验）。
    pub async fn chmod(&self, what: Vec<Entry>, mode: u32, recursive: bool) -> Result<(), Trouble> {
        let perm = mode & 0o7777;
        let (local, remote): (Vec<_>, Vec<_>) =
            what.into_iter().partition(|entry| entry.place.side() == Side::Local);
        if !local.is_empty() {
            #[cfg(unix)]
            blocking(move || chmod_local_batch(local, perm, recursive)).await?;
            #[cfg(not(unix))]
            return Err(Trouble::Refused);
        }
        if !remote.is_empty() {
            let sftp = self.sftp().await?;
            self.note(sftp.chmod(remote, perm, recursive).await)?;
        }
        Ok(())
    }

    /// 在原来的文件夹里换个名字，返回新的位置。
    pub async fn rename(&self, from: &Place, name: &str) -> Result<Place, Trouble> {
        let to = from.parent().ok_or(Trouble::Refused)?.join(name);
        match (from.clone(), to.clone()) {
            (Place::Local(from), Place::Local(to)) => {
                blocking(move || rename_local(&from, &to)).await?
            }
            (Place::Remote(from), Place::Remote(to)) => {
                let sftp = self.sftp().await?;
                self.note(sftp.rename(&from, &to).await)?
            }
            _ => unreachable!(
                "{}",
                i18n::tr("改名不会换到另一边", "rename cannot cross local and remote sides")
            ),
        }
        Ok(to)
    }

    /// 单次外部拖入或双栏互拖最多处理的顶层条目数。
    pub const MAX_DROP_ITEMS: usize = 512;

    /// 批量将外部拖入的本地路径转为 `Entry`（直接跑在后台 Tokio 阻塞池，避免在 GPUI 执行器下 panic；
    /// 用 `symlink_metadata`，自动去重，忽略不存在或无文件名项，超过上限返回 `truncated = true`）。
    pub async fn entries_from_local_paths(paths: Vec<PathBuf>) -> (Vec<Entry>, bool) {
        runtime()
            .spawn_blocking(move || {
                let mut out = Vec::new();
                let mut seen = std::collections::HashSet::new();
                let mut truncated = false;
                for path in paths {
                    if path.file_name().is_none() {
                        continue;
                    }
                    let Ok(meta) = fs::symlink_metadata(&path) else {
                        continue;
                    };
                    let entry = Entry::local(path, meta);
                    if seen.insert(entry.place.clone()) {
                        if out.len() >= Self::MAX_DROP_ITEMS {
                            truncated = true;
                            break;
                        }
                        out.push(entry);
                    }
                }
                (out, truncated)
            })
            .await
            .unwrap_or_default()
    }

    /// 本地的进系统废纸篓，服务器上的直接删。
    pub async fn delete(&self, what: Vec<Entry>) -> Result<(), Trouble> {
        let (local, remote): (Vec<_>, Vec<_>) =
            what.into_iter().partition(|entry| entry.place.side() == Side::Local);
        if !local.is_empty() {
            blocking(move || {
                local.iter().try_for_each(|entry| match &entry.place {
                    Place::Local(path) => trash::put(path),
                    Place::Remote(_) => Ok(()),
                })
            })
            .await?;
        }
        if !remote.is_empty() {
            let sftp = self.sftp().await?;
            self.note(sftp.delete(remote).await)?;
        }
        Ok(())
    }

    /// 重新连上后，收拾断线时留在服务器上的。没收拾成的还回来，下次再试。
    pub async fn sweep(&self, mut left: Vec<Leftover>) -> Vec<Leftover> {
        if let Ok(sftp) = self.sftp().await {
            let mut still = Vec::new();
            for item in left {
                if !sftp.tidy(&item).await {
                    still.push(item);
                }
            }
            left = still;
        }
        left
    }
}

#[cfg(unix)]
fn chmod_one_local(path: &Path, perm: u32) -> Result<(), Trouble> {
    use std::os::unix::fs::OpenOptionsExt as _;
    use std::os::unix::io::AsRawFd as _;
    match fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW)
        .open(path)
    {
        Ok(file) => {
            if file.metadata()?.file_type().is_symlink() {
                return Ok(());
            }
            let rc = unsafe { libc::fchmod(file.as_raw_fd(), perm as libc::mode_t) };
            if rc != 0 {
                return Err(io::Error::last_os_error().into());
            }
            Ok(())
        }
        Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(err) if err.raw_os_error() == Some(libc::ELOOP) => Ok(()),
        #[cfg(target_os = "macos")]
        Err(err) if err.raw_os_error() == Some(libc::EFTYPE) => Ok(()),
        Err(err) if err.kind() == io::ErrorKind::PermissionDenied => {
            #[cfg(target_os = "macos")]
            {
                use std::os::unix::ffi::OsStrExt as _;
                let Ok(cpath) = std::ffi::CString::new(path.as_os_str().as_bytes()) else {
                    return Err(Trouble::Odd);
                };
                let rc = unsafe {
                    libc::fchmodat(
                        libc::AT_FDCWD,
                        cpath.as_ptr(),
                        perm as libc::mode_t,
                        libc::AT_SYMLINK_NOFOLLOW,
                    )
                };
                if rc != 0 {
                    let e = io::Error::last_os_error();
                    if e.kind() != io::ErrorKind::NotFound {
                        return Err(e.into());
                    }
                }
                Ok(())
            }
            #[cfg(not(target_os = "macos"))]
            {
                use std::os::unix::fs::PermissionsExt as _;
                let meta = match fs::symlink_metadata(path) {
                    Ok(m) => m,
                    Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(()),
                    Err(e) => return Err(e.into()),
                };
                if meta.file_type().is_symlink() {
                    return Ok(());
                }
                fs::set_permissions(path, fs::Permissions::from_mode(perm))?;
                Ok(())
            }
        }
        Err(err) => Err(err.into()),
    }
}

#[cfg(unix)]
fn chmod_local_batch(what: Vec<Entry>, perm: u32, recursive: bool) -> Result<(), Trouble> {
    let mut stack: Vec<(PathBuf, usize)> = what
        .into_iter()
        .filter_map(|e| match e.place {
            Place::Local(p) => Some((p, 0)),
            Place::Remote(_) => None,
        })
        .collect();
    let mut files = Vec::new();
    let mut dirs = Vec::new();
    while let Some((path, depth)) = stack.pop() {
        if depth > DEEPEST || files.len() + dirs.len() > 4 * MOST_ENTRIES {
            return Err(Trouble::Huge);
        }
        let meta = match fs::symlink_metadata(&path) {
            Ok(m) => m,
            Err(err) if err.kind() == io::ErrorKind::NotFound => continue,
            Err(err) => return Err(err.into()),
        };
        if meta.file_type().is_symlink() {
            continue;
        }
        if meta.is_dir() {
            if recursive {
                for item in fs::read_dir(&path)? {
                    let item = item?;
                    stack.push((item.path(), depth + 1));
                }
            }
            dirs.push(path);
        } else {
            files.push(path);
        }
    }
    // 后序改权：先改文件，再自底向上改目录，防止提前剥离 +x/+r 锁死子项。
    for path in &files {
        chmod_one_local(path, perm)?;
    }
    for path in dirs.iter().rev() {
        chmod_one_local(path, perm)?;
    }
    Ok(())
}

/// 单元测试用系统自带的 sftp-server，不经过网络。Windows 自带的那个只能由 sshd 启动，
/// 所以那边只测本地的部分，和服务器来往的在自动验收里测。
#[cfg(test)]
pub mod testing {
    use super::*;
    #[cfg(unix)]
    use tokio::process::{Child, Command};

    #[cfg(unix)]
    fn find_sftp_server() -> &'static str {
        #[cfg(target_os = "macos")]
        {
            "/usr/libexec/sftp-server"
        }
        #[cfg(not(target_os = "macos"))]
        {
            const CANDIDATES: &[&str] = &[
                "/usr/lib/openssh/sftp-server",
                "/usr/libexec/openssh/sftp-server",
                "/usr/lib/ssh/sftp-server",
                "/usr/libexec/sftp-server",
                "/usr/lib64/misc/sftp-server",
            ];
            CANDIDATES
                .iter()
                .copied()
                .find(|p| std::path::Path::new(p).is_file())
                .unwrap_or(CANDIDATES[0])
        }
    }

    /// 只能碰本地文件的。
    pub fn offline() -> Lane {
        Lane {
            link: None,
            sftp: Default::default(),
            broken: AtomicBool::new(false),
            checked: Mutex::default(),
            flow: Flow::new(),
        }
    }

    #[cfg(unix)]
    pub async fn lane() -> (Arc<Lane>, Child) {
        lane_that(true).await
    }

    /// swaps 为假时，当它是不会“改名并盖掉”的服务器。
    #[cfg(unix)]
    pub async fn lane_that(swaps: bool) -> (Arc<Lane>, Child) {
        use std::process::Stdio;
        let mut server = Command::new(find_sftp_server())
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .kill_on_drop(true)
            .spawn()
            .unwrap();
        let stream = tokio::io::join(server.stdout.take().unwrap(), server.stdin.take().unwrap());
        let sftp = Sftp::start(stream).await.unwrap();
        assert!(sftp.swaps);
        let sftp = Arc::new(Sftp { swaps, ..sftp });
        let lane = Lane { sftp: Some(sftp).into(), ..offline() };
        (Arc::new(lane), server)
    }

    /// 这个测试自己的文件夹，用完就删。
    pub struct Room(pub PathBuf);

    impl Room {
        pub fn new(name: &str) -> Self {
            let path = std::env::temp_dir().join(format!("ssh-tool-{name}-{}", std::process::id()));
            let _ = fs::remove_dir_all(&path);
            fs::create_dir_all(&path).unwrap();
            Self(fs::canonicalize(path).unwrap())
        }

        pub fn local(&self, name: &str) -> Place {
            Place::Local(self.0.join(name))
        }

        #[cfg(unix)]
        pub fn remote(&self, name: &str) -> Place {
            let path = self.0.join(name);
            Place::Remote(path.to_str().unwrap().trim_end_matches('/').into())
        }
    }

    impl Drop for Room {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{testing::*, *};

    fn remote(path: &str) -> Place {
        Place::Remote(path.into())
    }

    #[test]
    fn going_up_stops_at_the_root() {
        let up = |path: &str| remote(path).parent().map(|up| up.shown());
        assert_eq!(up("/var/www/").as_deref(), Some("/var"));
        assert_eq!(up("/var").as_deref(), Some("/"));
        assert_eq!(up("/"), None);
        let top = Place::Local(PathBuf::from(if cfg!(windows) { "C:\\" } else { "/" }));
        let drives = cfg!(windows).then(|| Place::Local(PathBuf::new()));
        assert_eq!(top.parent(), drives);
        assert_eq!(drives.and_then(|drives| drives.parent()), None);
    }

    /// 假装有一条线路，看最后排多长的队、跑不跑得满。
    #[test]
    fn slow_links_do_not_queue_up() {
        const BLOCK: f64 = 32_768.;
        for (rtt, speed) in [(0.02, 2e6), (0.02, 6e6), (0.3, 1e6), (0.001, 2e8), (0.05, 1e5), (0.2, 5e6)] {
            let mut pace = Pace::new();
            // 第一块出发的时候前面没人排队。
            pace.mark(Duration::from_secs_f64(rtt + BLOCK / speed));
            for _ in 0..5000 {
                let took = f64::max(rtt + BLOCK / speed, pace.wanted as f64 * BLOCK / speed);
                pace.mark(Duration::from_secs_f64(took));
            }
            let queue = pace.wanted as f64 * BLOCK / speed;
            let line = format!("来回 {rtt} 秒、每秒 {speed} 字节：{} 个位置，排队 {queue:.3} 秒", pace.wanted);
            // 至少有两块在路上，所以特别慢的线路要等两块。
            let least = 2. * BLOCK / speed;
            assert!(queue <= f64::max(least, rtt + BLOCK / speed + 0.13), "排太长了，{line}");
            assert!(queue >= f64::min(rtt, 64. * BLOCK / speed), "没跑满，{line}");
        }
    }

    #[test]
    fn typed_paths() {
        let at = remote("/var/www");
        assert_eq!(at.typed("/etc"), remote("/etc"));
        assert_eq!(at.typed("site"), remote("/var/www/site"));
        assert_eq!(at.typed("~"), remote(""));
        assert_eq!(at.typed("~/site"), remote("site"));
        assert_eq!(at.typed("~old"), remote("/var/www/~old"));
        let home = std::env::home_dir().unwrap();
        let at = Place::Local(home.join("a"));
        assert_eq!(at.typed("~/b"), Place::Local(home.join("b")));
        assert_eq!(at.typed("b"), Place::Local(home.join("a").join("b")));
    }

    #[test]
    fn inside_means_whole_names() {
        assert!(remote("/a/b/c").is_inside(&remote("/a/b")));
        assert!(remote("/a/b").is_inside(&remote("/a/b")));
        assert!(remote("/a").is_inside(&remote("/")));
        assert!(!remote("/a/bc").is_inside(&remote("/a/b")));
    }

    /// 服务器不怀好意，也写不到选定的文件夹外面去。
    #[test]
    fn server_names_cannot_escape() {
        for windows in [false, true] {
            for name in ["..", ".", "", "../../x", "/etc/passwd"] {
                let safe = safe_name_on(name, windows);
                assert!(!safe.contains('/') && !matches!(&*safe, "" | "." | ".."), "{name}");
            }
        }
        for name in ["..\\..\\x", "C:\\x", "a:b", "nul", "com1.txt", "a. ", "...", "a\nb"] {
            let safe = safe_name_on(name, true);
            assert!(!safe.contains(|c| is_bad(c, true)), "{name}");
            assert!(!safe.ends_with(['.', ' ']) && !is_reserved(&safe) && !safe.is_empty(), "{name}");
        }
        for name in ["正常.txt", ".env", "console.log", "a b"] {
            assert_eq!(safe_name_on(name, true), name);
        }
        assert_eq!(safe_name_on("a:b", false), "a:b");
    }

    #[test]
    fn names_people_may_use() {
        for side in [Side::Local, Side::Remote] {
            assert!(is_good_name("新文件夹", side));
            for bad in ["", ".", "..", "a/b"] {
                assert!(!is_good_name(bad, side), "{bad}");
            }
        }
        assert!(is_good_name("a:b", Side::Remote));
        assert_eq!(is_good_name("a:b", Side::Local), !cfg!(windows));
    }

    #[tokio::test]
    async fn local_folders() {
        let room = Room::new("local");
        folders_work(&offline(), room.local("f"), Side::Local).await;
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn remote_folders() {
        let (lane, _server) = lane().await;
        let room = Room::new("remote");
        folders_work(&lane, room.remote("f"), Side::Remote).await;
        let (home, _) = lane.open(Place::remote_home()).await.unwrap();
        assert!(home.shown().starts_with('/'));
    }

    async fn folders_work(lane: &Lane, at: Place, side: Side) {
        assert_eq!(lane.info(&at).await, Ok(None));
        lane.make_folder(&at, None).await.unwrap();
        assert_eq!(lane.make_folder(&at, None).await, Err(Trouble::Taken));
        for name in ["甲", "乙"] {
            lane.make_folder(&at.join(name), None).await.unwrap();
        }
        assert_eq!(lane.rename(&at.join("甲"), "乙").await, Err(Trouble::Taken));
        assert_eq!(lane.rename(&at.join("甲"), "丙").await, Ok(at.join("丙")));
        assert_eq!(lane.rename(&at.join("甲"), "丁").await, Err(Trouble::Missing(side)));
        let (settled, found) = lane.open(at.join("乙").join("..")).await.unwrap();
        assert_eq!(settled.side(), side);
        let mut names: Vec<_> = found.iter().map(|e| (e.name.as_str(), e.kind)).collect();
        names.sort_by_key(|(name, _)| *name);
        assert_eq!(names, [("丙", Kind::Folder), ("乙", Kind::Folder)]);
        assert_eq!(lane.list(&at.join("没有")).await, Err(Trouble::Missing(side)));
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn sizes_and_times_are_right() {
        let (lane, _server) = lane().await;
        let room = Room::new("sizes");
        let file = fs::File::create(room.0.join("a.bin")).unwrap();
        file.set_len(12_345).unwrap();
        file.set_modified(UNIX_EPOCH + Duration::from_secs(1_700_000_000)).unwrap();
        for at in [room.local(""), room.remote("")] {
            let found = lane.list(&at).await.unwrap();
            assert_eq!(found.len(), 1);
            assert_eq!((found[0].size, found[0].modified), (12_345, Some(1_700_000_000)));
        }
    }

    /// 删服务器上的文件夹：里面的都删，链接指向的东西不能动。
    #[cfg(unix)]
    #[tokio::test]
    async fn deleting_never_follows_links() {
        use std::os::unix::fs::symlink;
        let (lane, _server) = lane().await;
        let room = Room::new("delete");
        let keep = room.0.join("keep");
        fs::create_dir_all(&keep).unwrap();
        fs::write(keep.join("precious"), "x").unwrap();
        let doomed = room.0.join("doomed");
        fs::create_dir_all(doomed.join("a/b/c")).unwrap();
        for name in ["1", "a/2", "a/b/3", "a/b/c/.4"] {
            fs::write(doomed.join(name), "x").unwrap();
        }
        symlink(&keep, doomed.join("a/link")).unwrap();
        symlink(&keep, room.0.join("top")).unwrap();
        symlink("nowhere", doomed.join("broken")).unwrap();

        let mut what = lane.list(&room.remote("")).await.unwrap();
        what.retain(|entry| entry.name != "keep");
        assert_eq!(what.len(), 2);
        assert!(what.iter().all(|entry| entry.kind == Kind::Folder));
        lane.delete(what.clone()).await.unwrap();
        assert!(!doomed.exists() && fs::symlink_metadata(room.0.join("top")).is_err());
        assert!(keep.join("precious").exists());
        // 已经没了的再删一次不算错。
        what.retain(|entry| entry.link);
        lane.delete(what).await.unwrap();

        // 列出来以后，文件夹被换成了链接：只删链接。
        fs::create_dir(room.0.join("current")).unwrap();
        let mut what = lane.list(&room.remote("")).await.unwrap();
        what.retain(|entry| entry.name == "current");
        assert!(!what[0].link);
        fs::remove_dir(room.0.join("current")).unwrap();
        symlink(&keep, room.0.join("current")).unwrap();
        lane.delete(what).await.unwrap();
        assert!(fs::symlink_metadata(room.0.join("current")).is_err());
        assert!(keep.join("precious").exists());
    }

    /// 盖文件盖到一半断线：重连后旧的放回去，新的已经放好的就不动。
    #[cfg(unix)]
    #[tokio::test]
    async fn sweeping_brings_the_old_file_back() {
        let (lane, _server) = lane().await;
        let room = Room::new("sweep");
        for (name, text) in [
            // a：旧的挪开了，新的没放上去。b：新的放好了，旧的没来得及删。
            ("a.1.old", "old"),
            (".a.1.part", "half"),
            ("b.1.old", "old"),
            ("b", "new"),
            (".c.1.part", "half"),
            // d：旧的挪开以后，别的程序又建了一个。e：旧的还没挪。
            ("d.1.old", "old"),
            (".d.1.part", "half"),
            ("d", "other"),
            (".e.1.part", "half"),
            ("e", "old"),
        ] {
            fs::write(room.0.join(name), text).unwrap();
        }
        let at = |name: &str| room.remote(name).on_server().clone();
        let old = |name: &str| {
            let part = at(&format!(".{name}.1.part"));
            assert_eq!(aside(&part), at(&format!("{name}.1.old")));
            Leftover::Old { aside: aside(&part), part, to: at(name) }
        };
        let left = vec![
            old("a"), old("b"), old("d"), old("e"), old("gone"), Leftover::Part(at(".c.1.part")),
        ];
        assert_eq!(lane.sweep(left).await, []);
        let mut names: Vec<_> = lane.list(&room.remote("")).await.unwrap();
        names.sort_by(|a, b| a.name.cmp(&b.name));
        let names: Vec<_> = names.iter().map(|entry| entry.name.as_str()).collect();
        assert_eq!(names, ["a", "b", "d", "d.1.old", "e"]);
        for (name, text) in [("a", "old"), ("b", "new"), ("d", "other"), ("d.1.old", "old"), ("e", "old")] {
            assert_eq!(fs::read_to_string(room.0.join(name)).unwrap(), text, "{name}");
        }
    }

    /// 名字以点结尾的，Windows 会当成没有点的那个。不能删错、改错。
    #[cfg(windows)]
    #[test]
    fn names_windows_cannot_reach_are_left_alone() {
        let room = Room::new("dots");
        // room 的路径是 \\?\ 开头的写法，系统不做任何加工，才建得出结尾带点的名字。
        // 用户平时看到的是没有这个开头的。
        let long = |name: &str| room.0.join(name);
        let plain = room.0.to_str().unwrap().strip_prefix(r"\\?\").unwrap();
        let plain = Path::new(plain);
        fs::write(long("report"), "good").unwrap();
        fs::write(long("report."), "odd").unwrap();
        let all = list_local(plain).unwrap();
        let odd = all.iter().find(|entry| entry.name == "report.").unwrap();
        assert_eq!(odd.kind, Kind::Other);
        let Place::Local(at) = &odd.place else { unreachable!() };
        assert!(crate::trash::put(at).is_err());
        assert!(rename_local(at, &plain.join("new")).is_err());
        assert!(rename_local(&plain.join("report"), &plain.join("x ")).is_err());
        assert_eq!(fs::read_to_string(long("report")).unwrap(), "good");
        assert_eq!(fs::read_to_string(long("report.")).unwrap(), "odd");
        fs::remove_file(long("report.")).unwrap();
    }

    #[test]
    fn mode_format_and_octal_parse_cover_special_bits_and_reject_bad() {
        assert_eq!(format_mode(None, false), "—");
        assert_eq!(format_mode(Some(0o100644), false), "rw-r--r--");
        assert_eq!(format_mode(Some(0o040755), false), "rwxr-xr-x");
        assert_eq!(format_mode(Some(0o4755), false), "rwsr-xr-x");
        assert_eq!(format_mode(Some(0o2740), false), "rwxr-S---");
        assert_eq!(format_mode(Some(0o1777), false), "rwxrwxrwt");
        assert_eq!(format_mode(Some(0o1666), false), "rw-rw-rwT");
        assert_eq!(format_mode(Some(0o100644), true), "lrwxrwxrwx");
        assert_eq!(format_octal_mode(0o100755), "0755");
        assert_eq!(format_octal_mode(0o4755), "4755");
        assert_eq!(parse_octal_mode("755"), Some(0o755));
        assert_eq!(parse_octal_mode("0640"), Some(0o640));
        assert_eq!(parse_octal_mode(" 1777 "), Some(0o1777));
        for bad in ["", "75", "00755", "0789", "rwx", "-755"] {
            assert_eq!(parse_octal_mode(bad), None, "{bad}");
        }
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn make_file_readlink_and_chmod_never_follow_symlinks() {
        use std::os::unix::fs::{PermissionsExt as _, symlink};
        let (lane, _server) = lane().await;
        let room = Room::new("v14-b1");
        let existing = room.0.join("keep.txt");
        fs::write(&existing, "important").unwrap();
        assert_eq!(lane.make_file(&room.local("keep.txt")).await, Err(Trouble::Taken));
        assert_eq!(lane.make_file(&room.remote("keep.txt")).await, Err(Trouble::Taken));
        assert_eq!(fs::read_to_string(&existing).unwrap(), "important");

        lane.make_file(&room.local("empty-local.conf")).await.unwrap();
        lane.make_file(&room.remote("empty-remote.conf")).await.unwrap();
        assert_eq!(fs::read(room.0.join("empty-local.conf")).unwrap(), b"");
        assert_eq!(fs::read(room.0.join("empty-remote.conf")).unwrap(), b"");

        // 软链目标与断链识别
        let outside = room.0.join("outside.txt");
        fs::write(&outside, "secret").unwrap();
        fs::set_permissions(&outside, fs::Permissions::from_mode(0o600)).unwrap();
        let tree = room.0.join("tree");
        fs::create_dir_all(tree.join("sub")).unwrap();
        fs::write(tree.join("sub/file.sh"), "#!/bin/sh\n").unwrap();
        fs::set_permissions(tree.join("sub/file.sh"), fs::Permissions::from_mode(0o644)).unwrap();
        symlink(&outside, tree.join("out-link")).unwrap();
        symlink("/no/such/target", tree.join("dead-link")).unwrap();

        let listed_local = lane.list(&room.local("tree")).await.unwrap();
        let listed_remote = lane.list(&room.remote("tree")).await.unwrap();
        for listed in [&listed_local, &listed_remote] {
            let live = listed.iter().find(|e| e.name == "out-link").unwrap();
            assert!(live.link && !live.broken_link);
            assert!(live.link_target.as_deref().is_some_and(|t| t.ends_with("outside.txt")));
            let dead = listed.iter().find(|e| e.name == "dead-link").unwrap();
            assert!(dead.link && dead.broken_link);
            assert_eq!(dead.link_target.as_deref(), Some("/no/such/target"));
        }

        // 递归 chmod（本地与远端）绝不跟随软链改动 outside.txt 权限。
        let tree_remote: Vec<_> = lane
            .list(&room.remote(""))
            .await
            .unwrap()
            .into_iter()
            .filter(|e| e.name == "tree")
            .collect();
        lane.chmod(tree_remote, 0o750, true).await.unwrap();
        assert_eq!(fs::metadata(tree.join("sub/file.sh")).unwrap().permissions().mode() & 0o777, 0o750);
        assert_eq!(fs::metadata(&outside).unwrap().permissions().mode() & 0o777, 0o600);

        let tree_local: Vec<_> = lane
            .list(&room.local(""))
            .await
            .unwrap()
            .into_iter()
            .filter(|e| e.name == "tree")
            .collect();
        lane.chmod(tree_local.clone(), 0o700, true).await.unwrap();
        assert_eq!(fs::metadata(tree.join("sub/file.sh")).unwrap().permissions().mode() & 0o777, 0o700);
        assert_eq!(fs::metadata(&outside).unwrap().permissions().mode() & 0o777, 0o600);

        // 后序验证：递归设为 0o600 不锁死子项遍历（先非递归恢复根目录与子目录 +x 后再验子文件已变 0o600，最后全树恢复 0o755）。
        lane.chmod(tree_local.clone(), 0o600, true).await.unwrap();
        assert_eq!(fs::symlink_metadata(&tree).unwrap().permissions().mode() & 0o777, 0o600);
        lane.chmod(tree_local.clone(), 0o755, false).await.unwrap();
        assert_eq!(fs::symlink_metadata(tree.join("sub")).unwrap().permissions().mode() & 0o777, 0o600);
        fs::set_permissions(tree.join("sub"), fs::Permissions::from_mode(0o755)).unwrap();
        assert_eq!(fs::metadata(tree.join("sub/file.sh")).unwrap().permissions().mode() & 0o777, 0o600);
        lane.chmod(tree_local, 0o755, true).await.unwrap();
        assert_eq!(fs::symlink_metadata(tree.join("sub")).unwrap().permissions().mode() & 0o777, 0o755);
        assert_eq!(fs::metadata(tree.join("sub/file.sh")).unwrap().permissions().mode() & 0o777, 0o755);
        assert_eq!(fs::metadata(&outside).unwrap().permissions().mode() & 0o777, 0o600);
    }

    #[test]
    fn moving_never_replaces() {
        let room = Room::new("move");
        let at = |name: &str| room.0.join(name);
        fs::write(at("a"), "a").unwrap();
        fs::write(at("b"), "b").unwrap();
        fs::create_dir(at("d")).unwrap();
        assert_eq!(move_new(&at("a"), &at("b")), Err(Trouble::Taken));
        assert_eq!(move_new(&at("d"), &at("b")), Err(Trouble::Taken));
        assert_eq!(fs::read_to_string(at("b")).unwrap(), "b");
        assert_eq!(move_new(&at("a"), &at("c")), Ok(()));
        assert_eq!(move_new(&at("d"), &at("e")), Ok(()));
        assert!(move_new(&at("没有"), &at("f")).is_err() && !at("f").exists());
        assert!(!at("a").exists() && at("e").is_dir());
        // 只改大小写，是同一个文件。
        assert_eq!(rename_local(&at("c"), &at("C")), Ok(()));
        let names: Vec<_> = fs::read_dir(&room.0).unwrap().map(|i| i.unwrap().file_name()).collect();
        assert!(names.iter().any(|name| name == "C") && !names.iter().any(|name| name == "c"));
    }
}
