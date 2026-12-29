//! SFTP 直改编辑器底层：文本探测与编解码、有界读取、带冲突检测与原权限保留的原子回传、
//! 以及 `0700`/`0600` 隔离临时目录与本机外部编辑器启动/清理。

use crate::{
    files::{self, Lane, Leftover, Place, Side, Trouble, mode_of},
    i18n::{self, Lang},
    ssh::runtime,
    store::data_dir,
    transfer,
};
use ring::{
    digest,
    rand::{SecureRandom as _, SystemRandom},
};
use russh_sftp::{
    client::error::Error as SftpError,
    protocol::{FileAttributes, FileType, OpenFlags, StatusCode},
};
use std::{
    fs::{self, File},
    io::{self, Read as _, Write as _},
    ops::Range,
    path::{Path, PathBuf},
    process::{Command, Stdio},
    sync::{
        Arc, Mutex, OnceLock,
        atomic::{AtomicU64, Ordering},
    },
    time::{Duration, SystemTime, UNIX_EPOCH},
};

/// 内置轻量编辑器文件大小上限（2 MiB）。
pub const MAX_BUILTIN_EDIT_BYTES: u64 = 2 * 1024 * 1024;
/// 外部编辑器回传监听大小上限（32 MiB）。
pub const MAX_EXTERNAL_EDIT_BYTES: u64 = 32 * 1024 * 1024;
/// SFTP 读/写分块大小（32 KiB）。
const CHUNK: usize = 32 * 1024;
/// 远端句柄关闭超时。
const CLEANUP: Duration = Duration::from_secs(5);
/// 内置查找最多返回这么多处命中，防退化输入卡住界面。
const MAX_MATCHES: usize = 10_000;

static ACTIVE_EDIT_DIRS: OnceLock<Mutex<Vec<PathBuf>>> = OnceLock::new();
static NEXT_DIR_SEQ: AtomicU64 = AtomicU64::new(0);

fn active_dirs() -> &'static Mutex<Vec<PathBuf>> {
    ACTIVE_EDIT_DIRS.get_or_init(|| Mutex::new(Vec::new()))
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum EncodingInfo {
    Utf8,
    Utf8Bom,
}

impl EncodingInfo {
    pub fn label(self) -> &'static str {
        match self {
            Self::Utf8 => "UTF-8",
            Self::Utf8Bom => "UTF-8 BOM",
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LineEnding {
    Lf,
    CrLf,
}

impl LineEnding {
    pub fn label(self) -> &'static str {
        match self {
            Self::Lf => "LF",
            Self::CrLf => "CRLF",
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TextReject {
    TooLarge(u64),
    Binary,
    NotUtf8,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct FileStamp {
    pub size: u64,
    pub modified: Option<i64>,
    pub mode: Option<u32>,
    pub sha256: [u8; 32],
}

#[derive(Debug)]
pub enum LoadError {
    Reject(TextReject),
    Trouble(Trouble),
}

#[derive(Debug)]
pub enum SaveError {
    RemoteChanged,
    Trouble(Trouble),
}

pub fn sha256_bytes(data: &[u8]) -> [u8; 32] {
    let d = digest::digest(&digest::SHA256, data);
    let mut out = [0u8; 32];
    out.copy_from_slice(d.as_ref());
    out
}

/// 检查字节流是否适合内置文本编辑（拦截超大、含 `\0` 的二进制与非 UTF-8 文件），并记录编码与换行风格。
pub fn inspect_and_decode_text(raw: &[u8]) -> Result<(String, EncodingInfo, LineEnding), TextReject> {
    if raw.len() as u64 > MAX_BUILTIN_EDIT_BYTES {
        return Err(TextReject::TooLarge(raw.len() as u64));
    }
    if raw.contains(&0) {
        return Err(TextReject::Binary);
    }
    let (encoding, body) = if let Some(rest) = raw.strip_prefix(b"\xEF\xBB\xBF") {
        (EncodingInfo::Utf8Bom, rest)
    } else {
        (EncodingInfo::Utf8, raw)
    };
    let text = std::str::from_utf8(body).map_err(|_| TextReject::NotUtf8)?;
    let ending = if text.contains("\r\n") {
        LineEnding::CrLf
    } else {
        LineEnding::Lf
    };
    let normalized = if ending == LineEnding::CrLf {
        text.replace("\r\n", "\n")
    } else {
        text.to_string()
    };
    Ok((normalized, encoding, ending))
}

/// 按打开时探测到的编码与换行风格重新编码文本字节。
pub fn encode_text(text: &str, encoding: EncodingInfo, ending: LineEnding) -> Vec<u8> {
    let normalized = if text.contains("\r\n") {
        text.replace("\r\n", "\n")
    } else {
        text.to_string()
    };
    let body = match ending {
        LineEnding::Lf => normalized,
        LineEnding::CrLf => normalized.replace('\n', "\r\n"),
    };
    let mut out = Vec::with_capacity(body.len() + 3);
    if encoding == EncodingInfo::Utf8Bom {
        out.extend_from_slice(b"\xEF\xBB\xBF");
    }
    out.extend_from_slice(body.as_bytes());
    out
}

/// 外部监听文件单次轮询读取结果（严格防符号链接与超限 OOM）。
pub enum PollRead {
    Unchanged,
    Skip,
    TooLarge(u64),
    SameHash {
        len: u64,
        mtime: Option<SystemTime>,
    },
    Updated {
        len: u64,
        mtime: Option<SystemTime>,
        bytes: Vec<u8>,
        sha: [u8; 32],
    },
}

/// 大小写不敏感子串查找（基于标准库线性 Two-Way 算法），返回 `haystack` 中的精确 UTF-8 字节区间（最多 10,000 处）。
pub fn find_all_case_insensitive(haystack: &str, needle: &str) -> Vec<Range<usize>> {
    if needle.is_empty() || haystack.is_empty() {
        return Vec::new();
    }
    if needle.is_ascii() {
        let h_low = haystack.to_ascii_lowercase();
        let n_low = needle.to_ascii_lowercase();
        return h_low
            .match_indices(&n_low)
            .take(MAX_MATCHES)
            .map(|(i, s)| i..i + s.len())
            .collect();
    }
    let n_low = needle.to_lowercase();
    if n_low.is_empty() {
        return Vec::new();
    }
    let mut h_low = String::with_capacity(haystack.len());
    // 仅记录小写化后字节长度发生变化的字符（如 `İ` -> `i\u{307}`），常规中英文下为空，零额外内存开销。
    let mut deltas: Vec<(usize, usize, usize, usize)> = Vec::new();
    for (orig_s, ch) in haystack.char_indices() {
        let orig_e = orig_s + ch.len_utf8();
        let low_s = h_low.len();
        for lc in ch.to_lowercase() {
            h_low.push(lc);
        }
        let low_e = h_low.len();
        if low_e - low_s != orig_e - orig_s || !deltas.is_empty() {
            if low_e - low_s != orig_e - orig_s {
                deltas.push((low_s, low_e, orig_s, orig_e));
            }
        }
    }
    let map_pos = |pos: usize, is_end: bool| -> usize {
        if deltas.is_empty() {
            return pos;
        }
        let idx = if is_end {
            deltas.partition_point(|d| d.0 < pos)
        } else {
            deltas.partition_point(|d| d.0 <= pos)
        };
        if idx == 0 {
            return pos;
        }
        let (low_s, low_e, orig_s, orig_e) = deltas[idx - 1];
        if pos < low_e && (pos > low_s || !is_end) {
            if is_end { orig_e } else { orig_s }
        } else {
            ((pos as isize) + (orig_e as isize - low_e as isize)) as usize
        }
    };
    let mut hits = Vec::new();
    let mut last_end = 0usize;
    for (low_s, m) in h_low.match_indices(&n_low) {
        let orig_s = map_pos(low_s, false);
        let orig_e = map_pos(low_s + m.len(), true);
        if orig_s >= last_end
            && orig_s < orig_e
            && orig_e <= haystack.len()
            && haystack.is_char_boundary(orig_s)
            && haystack.is_char_boundary(orig_e)
        {
            hits.push(orig_s..orig_e);
            last_end = orig_e;
            if hits.len() >= MAX_MATCHES {
                break;
            }
        }
    }
    hits
}

fn mtime_secs(meta: &fs::Metadata) -> Option<i64> {
    meta.modified()
        .ok()
        .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
        .map(|d| d.as_secs() as i64)
}

fn open_read_bounded_local(path: &Path, follow_symlink: bool) -> io::Result<File> {
    let mut opts = fs::OpenOptions::new();
    opts.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt as _;
        let mut flags = libc::O_NONBLOCK;
        if !follow_symlink {
            flags |= libc::O_NOFOLLOW;
        }
        opts.custom_flags(flags);
    }
    #[cfg(not(unix))]
    let _ = follow_symlink;
    opts.open(path)
}

/// 监听轮询专用有界安全读取：绝不跟随符号链接，非普通文件或超过 32 MiB 直接拒绝。
pub fn poll_read_watch_file(
    path: &Path,
    old_len: u64,
    old_mtime: Option<SystemTime>,
    base_sha: [u8; 32],
) -> PollRead {
    let Ok(link_meta) = fs::symlink_metadata(path) else {
        return PollRead::Skip;
    };
    if link_meta.file_type().is_symlink() || !link_meta.is_file() {
        return PollRead::Skip;
    }
    let Ok(file) = open_read_bounded_local(path, false) else {
        return PollRead::Skip;
    };
    let Ok(fmeta) = file.metadata() else {
        return PollRead::Skip;
    };
    if !fmeta.is_file() {
        return PollRead::Skip;
    }
    let len = fmeta.len();
    let mtime = fmeta.modified().ok();
    if len == old_len && mtime == old_mtime {
        return PollRead::Unchanged;
    }
    if len > MAX_EXTERNAL_EDIT_BYTES {
        return PollRead::TooLarge(len);
    }
    let mut bytes = Vec::with_capacity(len.min(MAX_EXTERNAL_EDIT_BYTES) as usize);
    if file
        .take(MAX_EXTERNAL_EDIT_BYTES.saturating_add(1))
        .read_to_end(&mut bytes)
        .is_err()
    {
        return PollRead::Skip;
    }
    if bytes.len() as u64 > MAX_EXTERNAL_EDIT_BYTES {
        return PollRead::TooLarge(bytes.len() as u64);
    }
    let sha = sha256_bytes(&bytes);
    if sha == base_sha {
        PollRead::SameHash { len, mtime }
    } else {
        PollRead::Updated {
            len,
            mtime,
            bytes,
            sha,
        }
    }
}

/// 有界读取本地或远端文件内容并返回版本指纹（供内置编辑与外部监听共用）。
pub async fn read_raw_for_edit(
    lane: &Lane,
    place: &Place,
    max_bytes: u64,
) -> Result<(Vec<u8>, FileStamp), LoadError> {
    match place.clone() {
        Place::Local(path) => runtime()
            .spawn_blocking(move || {
                let file = open_read_bounded_local(&path, true)
                    .map_err(|e| LoadError::Trouble(Trouble::from(e)))?;
                let fmeta = file
                    .metadata()
                    .map_err(|e| LoadError::Trouble(Trouble::from(e)))?;
                if !fmeta.is_file() {
                    return Err(LoadError::Trouble(Trouble::Clash));
                }
                if fmeta.len() > max_bytes {
                    return Err(LoadError::Reject(TextReject::TooLarge(fmeta.len())));
                }
                let mut buf = Vec::with_capacity(fmeta.len().min(max_bytes) as usize);
                file.take(max_bytes.saturating_add(1))
                    .read_to_end(&mut buf)
                    .map_err(|e| LoadError::Trouble(Trouble::from(e)))?;
                if buf.len() as u64 > max_bytes {
                    return Err(LoadError::Reject(TextReject::TooLarge(buf.len() as u64)));
                }
                let stamp = FileStamp {
                    size: buf.len() as u64,
                    modified: mtime_secs(&fmeta),
                    mode: mode_of(&fmeta),
                    sha256: sha256_bytes(&buf),
                };
                Ok((buf, stamp))
            })
            .await
            .unwrap_or(Err(LoadError::Trouble(Trouble::Stopped))),
        Place::Remote(path) => {
            let sftp = lane.sftp().await.map_err(LoadError::Trouble)?;
            let real = lane
                .note(sftp.real(&path).await)
                .unwrap_or_else(|_| path.clone());
            let attrs = match sftp.raw.stat(&real).await {
                Ok(found) => found.attrs,
                Err(err) => {
                    return Err(LoadError::Trouble(
                        lane.note::<()>(Err(err.into())).unwrap_err(),
                    ));
                }
            };
            if !matches!(attrs.file_type(), FileType::File)
                && !(matches!(attrs.file_type(), FileType::Other) && attrs.permissions.is_none())
            {
                return Err(LoadError::Trouble(Trouble::Clash));
            }
            let declared = attrs.size.unwrap_or(0);
            if declared > max_bytes {
                return Err(LoadError::Reject(TextReject::TooLarge(declared)));
            }
            let handle = match sftp
                .raw
                .open(&real, OpenFlags::READ, FileAttributes::empty())
                .await
            {
                Ok(opened) => opened.handle,
                Err(err) => {
                    return Err(LoadError::Trouble(
                        lane.note::<()>(Err(err.into())).unwrap_err(),
                    ));
                }
            };
            let mut buf = Vec::with_capacity(declared.min(max_bytes) as usize);
            let mut offset = 0u64;
            let read_res: Result<(), LoadError> = async {
                loop {
                    let want = ((max_bytes + 1).saturating_sub(buf.len() as u64)).min(CHUNK as u64)
                        as u32;
                    if want == 0 {
                        return Err(LoadError::Reject(TextReject::TooLarge(buf.len() as u64)));
                    }
                    match sftp.raw.read(&handle, offset, want).await {
                        Ok(data) if data.data.is_empty() => break,
                        Ok(data) => {
                            offset = offset.saturating_add(data.data.len() as u64);
                            buf.extend_from_slice(&data.data);
                            if buf.len() as u64 > max_bytes {
                                return Err(LoadError::Reject(TextReject::TooLarge(
                                    buf.len() as u64,
                                )));
                            }
                        }
                        Err(SftpError::Status(end)) if end.status_code == StatusCode::Eof => break,
                        Err(err) => {
                            return Err(LoadError::Trouble(
                                lane.note::<()>(Err(err.into())).unwrap_err(),
                            ));
                        }
                    }
                }
                Ok(())
            }
            .await;
            let end_attrs = sftp
                .raw
                .fstat(&handle)
                .await
                .map(|s| s.attrs)
                .unwrap_or(attrs);
            let _ = tokio::time::timeout(CLEANUP, sftp.raw.close(handle)).await;
            read_res?;
            let stamp = FileStamp {
                size: buf.len() as u64,
                modified: end_attrs.mtime.map(i64::from),
                mode: end_attrs.permissions,
                sha256: sha256_bytes(&buf),
            };
            Ok((buf, stamp))
        }
    }
}

/// 原子回传编辑后的文件（先写 `0600` `.part` 校验大小并保留原权限位与属主，再原子替换）；
/// `force == false` 时若目标被删除或内容/元信息已变更，返回 `SaveError::RemoteChanged`。
pub async fn write_atomic_for_edit(
    lane: &Lane,
    place: &Place,
    data: Arc<[u8]>,
    expected: Option<FileStamp>,
    force: bool,
    left_out: &Mutex<Vec<Leftover>>,
) -> Result<FileStamp, SaveError> {
    match place.clone() {
        Place::Local(path) => {
            let hash_new = sha256_bytes(&data);
            runtime()
                .spawn_blocking(move || {
                    let real = match fs::symlink_metadata(&path) {
                        Ok(lm) if lm.file_type().is_symlink() => {
                            fs::canonicalize(&path).map_err(|_| SaveError::Trouble(Trouble::Clash))?
                        }
                        _ => path.clone(),
                    };
                    let old_meta = match fs::metadata(&real) {
                        Ok(m) => {
                            if !m.is_file() {
                                return Err(SaveError::Trouble(Trouble::Clash));
                            }
                            Some(m)
                        }
                        Err(e) if e.kind() == io::ErrorKind::NotFound => None,
                        Err(e) => return Err(SaveError::Trouble(Trouble::from(e))),
                    };
                    if !force
                        && let Some(exp) = expected
                    {
                        let Some(m) = old_meta.as_ref() else {
                            return Err(SaveError::RemoteChanged);
                        };
                        if m.len() != exp.size {
                            return Err(SaveError::RemoteChanged);
                        }
                        if exp.size <= MAX_EXTERNAL_EDIT_BYTES {
                            let file = open_read_bounded_local(&real, true)
                                .map_err(|_| SaveError::RemoteChanged)?;
                            let mut cur = Vec::with_capacity(exp.size as usize);
                            file.take(exp.size.saturating_add(1))
                                .read_to_end(&mut cur)
                                .map_err(|_| SaveError::RemoteChanged)?;
                            if cur.len() as u64 != exp.size || sha256_bytes(&cur) != exp.sha256 {
                                return Err(SaveError::RemoteChanged);
                            }
                        } else if exp.modified.is_some() && mtime_secs(m) != exp.modified {
                            return Err(SaveError::RemoteChanged);
                        }
                    }
                    let name = real.file_name().unwrap_or_default().to_string_lossy();
                    let part = real.with_file_name(transfer::part_name(&name));
                    let mut opts = fs::OpenOptions::new();
                    opts.write(true).create_new(true);
                    #[cfg(unix)]
                    {
                        use std::os::unix::fs::OpenOptionsExt as _;
                        opts.mode(0o600);
                    }
                    let mut file = opts.open(&part).map_err(|e| SaveError::Trouble(Trouble::from(e)))?;
                    let write_res = (|| -> io::Result<()> {
                        file.write_all(&data)?;
                        transfer::flush(&file)?;
                        Ok(())
                    })();
                    drop(file);
                    if let Err(err) = write_res {
                        let _ = fs::remove_file(&part);
                        return Err(SaveError::Trouble(err.into()));
                    }
                    #[cfg(unix)]
                    {
                        use std::os::unix::fs::PermissionsExt as _;
                        if let Some(m) = old_meta.as_ref() {
                            let p = m.permissions().mode() & 0o777;
                            let _ = fs::set_permissions(&part, fs::Permissions::from_mode(p));
                        }
                    }
                    if let Err(err) = fs::rename(&part, &real) {
                        let _ = fs::remove_file(&part);
                        return Err(SaveError::Trouble(err.into()));
                    }
                    let after = fs::metadata(&real).map_err(|e| SaveError::Trouble(Trouble::from(e)))?;
                    Ok(FileStamp {
                        size: after.len(),
                        modified: mtime_secs(&after),
                        mode: mode_of(&after),
                        sha256: hash_new,
                    })
                })
                .await
                .unwrap_or(Err(SaveError::Trouble(Trouble::Stopped)))
        }
        Place::Remote(to) => {
            let hash_new = sha256_bytes(&data);
            let sftp = lane.sftp().await.map_err(SaveError::Trouble)?;
            let real = lane
                .note(sftp.real(&to).await)
                .unwrap_or_else(|_| to.clone());
            let old_attrs = match sftp.raw.stat(&real).await {
                Ok(found) => Some(found.attrs),
                Err(err) => match Trouble::from(err) {
                    Trouble::Missing(_) => None,
                    why => return Err(SaveError::Trouble(lane.note::<()>(Err(why)).unwrap_err())),
                },
            };
            if !force
                && let Some(exp) = expected
            {
                let Some(a) = old_attrs.as_ref() else {
                    return Err(SaveError::RemoteChanged);
                };
                if a.size.unwrap_or(0) != exp.size
                    || (exp.modified.is_some() && a.mtime.map(i64::from) != exp.modified)
                {
                    return Err(SaveError::RemoteChanged);
                }
                if exp.size <= MAX_BUILTIN_EDIT_BYTES {
                    let h = sftp
                        .raw
                        .open(&real, OpenFlags::READ, FileAttributes::empty())
                        .await
                        .map_err(|_| SaveError::RemoteChanged)?
                        .handle;
                    let mut cur = Vec::with_capacity(exp.size as usize);
                    let mut off = 0u64;
                    let mut read_ok = true;
                    loop {
                        let want = ((exp.size + 1).saturating_sub(cur.len() as u64))
                            .min(CHUNK as u64) as u32;
                        if want == 0 {
                            read_ok = false;
                            break;
                        }
                        match sftp.raw.read(&h, off, want).await {
                            Ok(chunk) if chunk.data.is_empty() => break,
                            Ok(chunk) => {
                                off = off.saturating_add(chunk.data.len() as u64);
                                cur.extend_from_slice(&chunk.data);
                                if cur.len() as u64 > exp.size {
                                    read_ok = false;
                                    break;
                                }
                            }
                            Err(SftpError::Status(end)) if end.status_code == StatusCode::Eof => {
                                break;
                            }
                            Err(_) => {
                                read_ok = false;
                                break;
                            }
                        }
                    }
                    let _ = tokio::time::timeout(CLEANUP, sftp.raw.close(h)).await;
                    if !read_ok || cur.len() as u64 != exp.size || sha256_bytes(&cur) != exp.sha256 {
                        return Err(SaveError::RemoteChanged);
                    }
                }
            }
            let perm = old_attrs
                .as_ref()
                .and_then(|a| a.permissions)
                .or_else(|| expected.and_then(|e| e.mode));
            // `.part` 一律先用 0600 私有权限写入，原子替换前再恢复原文件权限位。
            let create_attrs = FileAttributes {
                permissions: Some(0o600),
                ..Default::default()
            };
            let part = transfer::beside(&real);
            let flags = OpenFlags::WRITE | OpenFlags::CREATE | OpenFlags::EXCLUDE;
            let handle = match sftp.raw.open(&part, flags, create_attrs).await {
                Ok(opened) => opened.handle,
                Err(err) => {
                    let why = err.into();
                    if why == Trouble::Lost {
                        left_out.lock().unwrap().push(Leftover::Part(part));
                    }
                    return Err(SaveError::Trouble(lane.note::<()>(Err(why)).unwrap_err()));
                }
            };
            let mut open = true;
            let finish: Result<(), Trouble> = async {
                let mut offset = 0u64;
                for slice in data.chunks(CHUNK) {
                    sftp.raw.write(&handle, offset, slice.to_vec()).await?;
                    offset = offset.saturating_add(slice.len() as u64);
                }
                if let Some(old) = &old_attrs {
                    // 先改属主再改权限位；若非 root 无法保留属主，不强行拷贝 setuid/setgid 位。
                    let owner = FileAttributes {
                        uid: old.uid,
                        gid: old.gid,
                        ..Default::default()
                    };
                    let owner_ok = sftp.raw.fsetstat(&handle, owner).await.is_ok();
                    let bits = old.permissions.map(|m| {
                        if owner_ok { m & 0o7777 } else { m & 0o777 }
                    });
                    let looks = FileAttributes {
                        permissions: bits,
                        ..Default::default()
                    };
                    let _ = sftp.raw.fsetstat(&handle, looks).await;
                }
                let seen = sftp.raw.fstat(&handle).await?;
                if seen.attrs.size != Some(data.len() as u64) {
                    return Err(Trouble::Short);
                }
                open = false;
                sftp.raw.close(&handle).await?;
                sftp.replace(&part, &real, left_out).await
            }
            .await;
            let busy = left_out
                .lock()
                .unwrap()
                .iter()
                .any(|left| matches!(left, Leftover::Old { part: with, .. } if *with == part));
            if let Err(why) = finish {
                if !busy {
                    let clean = async {
                        if open {
                            let _ = sftp.raw.close(&handle).await;
                        }
                        sftp.raw.remove(&part).await
                    };
                    match tokio::time::timeout(CLEANUP, clean).await {
                        Ok(Ok(_)) => {}
                        Ok(Err(SftpError::Status(gone)))
                            if gone.status_code == StatusCode::NoSuchFile => {}
                        _ => left_out.lock().unwrap().push(Leftover::Part(part)),
                    }
                }
                return Err(SaveError::Trouble(lane.note::<()>(Err(why)).unwrap_err()));
            }
            let after = sftp.raw.stat(&real).await.ok().map(|s| s.attrs);
            Ok(FileStamp {
                size: data.len() as u64,
                modified: after.as_ref().and_then(|a| a.mtime.map(i64::from)),
                mode: after.as_ref().and_then(|a| a.permissions).or(perm),
                sha256: hash_new,
            })
        }
    }
}

/// 清洗外部编辑临时文件名，拦截路径穿越、非法符号、批处理元字符、BiDi 控制符与 Windows 保留设备名。
pub fn safe_temp_filename(name: &str) -> String {
    let base = name.rsplit(['/', '\\']).next().unwrap_or("");
    let cleaned: String = base
        .chars()
        .map(|c| {
            if c.is_control()
                || matches!(c, '\u{202a}'..='\u{202e}' | '\u{2066}'..='\u{2069}')
                || matches!(
                    c,
                    '<' | '>'
                        | ':'
                        | '"'
                        | '/'
                        | '\\'
                        | '|'
                        | '?'
                        | '*'
                        | '&'
                        | '^'
                        | '%'
                        | '!'
                        | '('
                        | ')'
                        | ';'
                        | '`'
                        | '$'
                        | '\''
                )
            {
                '_'
            } else {
                c
            }
        })
        .collect();
    let trimmed = cleaned.trim_start().trim_end_matches(['.', ' ']);
    let stem = trimmed
        .split('.')
        .next()
        .unwrap_or("")
        .trim_end()
        .to_ascii_uppercase();
    let is_win_reserved = matches!(
        stem.as_str(),
        "CON"
            | "PRN"
            | "AUX"
            | "NUL"
            | "COM1"
            | "COM2"
            | "COM3"
            | "COM4"
            | "COM5"
            | "COM6"
            | "COM7"
            | "COM8"
            | "COM9"
            | "LPT1"
            | "LPT2"
            | "LPT3"
            | "LPT4"
            | "LPT5"
            | "LPT6"
            | "LPT7"
            | "LPT8"
            | "LPT9"
    );
    if !trimmed.is_empty()
        && trimmed.len() <= 180
        && !is_win_reserved
        && files::is_good_name(trimmed, Side::Local)
    {
        trimmed.to_string()
    } else {
        "edited-file.txt".into()
    }
}

/// 临时外部编辑根目录：Windows 放 `%LOCALAPPDATA%` 不漫游，测试时遵循 `VIOLETTERM_DATA_DIR` / `SSH_TOOL_DATA_DIR`。
pub fn edit_root_dir() -> PathBuf {
    if let Some(dir) = std::env::var_os("VIOLETTERM_DATA_DIR")
        .or_else(|| std::env::var_os("SSH_TOOL_DATA_DIR"))
    {
        return PathBuf::from(dir).join("sftp-edit");
    }
    #[cfg(windows)]
    {
        dirs::data_local_dir()
            .unwrap_or_else(data_dir)
            .join("violetterm")
            .join("sftp-edit")
    }
    #[cfg(not(windows))]
    {
        data_dir().join("sftp-edit")
    }
}

fn validate_private_dir(dir: &Path) -> Result<(), String> {
    let meta = fs::symlink_metadata(dir).map_err(|e| format!("stat {}: {e}", dir.display()))?;
    if meta.file_type().is_symlink() || !meta.is_dir() {
        return Err(i18n::tr(
            "临时编辑目录不安全（非真实目录或为软链接）",
            "Temporary edit directory is unsafe (not a real directory)",
        )
        .into());
    }
    #[cfg(unix)]
    {
        use std::os::{
            fd::AsRawFd as _,
            unix::fs::{MetadataExt as _, OpenOptionsExt as _, PermissionsExt as _},
        };
        if meta.uid() != unsafe { libc::geteuid() } {
            return Err(i18n::tr(
                "临时编辑目录属主不匹配",
                "Temporary edit directory owner mismatch",
            )
            .into());
        }
        if meta.permissions().mode() & 0o777 != 0o700 {
            let dir_file = fs::OpenOptions::new()
                .read(true)
                .custom_flags(libc::O_DIRECTORY | libc::O_NOFOLLOW)
                .open(dir)
                .map_err(|e| format!("open dir {}: {e}", dir.display()))?;
            if unsafe { libc::fchmod(dir_file.as_raw_fd(), 0o700) } != 0 {
                return Err(format!(
                    "fchmod 0700 {}: {}",
                    dir.display(),
                    io::Error::last_os_error()
                ));
            }
        }
    }
    Ok(())
}

fn ensure_private_dir(dir: &Path) -> Result<(), String> {
    if matches!(fs::symlink_metadata(dir), Err(ref e) if e.kind() == io::ErrorKind::NotFound) {
        #[cfg(unix)]
        {
            use std::os::unix::fs::DirBuilderExt as _;
            fs::DirBuilder::new()
                .recursive(true)
                .mode(0o700)
                .create(dir)
                .map_err(|e| format!("mkdir {}: {e}", dir.display()))?;
        }
        #[cfg(not(unix))]
        {
            fs::create_dir_all(dir).map_err(|e| format!("mkdir {}: {e}", dir.display()))?;
        }
    }
    // 无论是已有目录还是刚创建，均重新核查非软链、属主与 0700 权限。
    validate_private_dir(dir)
}

/// 在 `0700` 专属子目录内以 `0600` 创建本地临时副本，并返回 `(watch_dir, file_path, mtime)`。
pub fn create_watch_temp_file(
    session_tag: &str,
    remote_name: &str,
    content: &[u8],
) -> Result<(PathBuf, PathBuf, Option<SystemTime>), String> {
    let root = edit_root_dir();
    ensure_private_dir(&root)?;
    let seq = NEXT_DIR_SEQ.fetch_add(1, Ordering::Relaxed);
    let pid = std::process::id();
    let mut rand_bytes = [0u8; 4];
    let rand = if SystemRandom::new().fill(&mut rand_bytes).is_ok() {
        u32::from_ne_bytes(rand_bytes)
    } else {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos() as u64;
        (nanos.rotate_left(17) as u32) ^ pid.wrapping_mul(0x9e37_79b9)
    };
    let tag: String = session_tag
        .chars()
        .filter(|c| c.is_ascii_alphanumeric() || *c == '-' || *c == '_')
        .take(24)
        .collect();
    let watch_dir = root.join(format!(
        "p{pid}-{}-{seq:x}-{rand:08x}",
        if tag.is_empty() { "sftp" } else { &tag }
    ));
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt as _;
        fs::DirBuilder::new()
            .mode(0o700)
            .create(&watch_dir)
            .map_err(|e| format!("mkdir {}: {e}", watch_dir.display()))?;
    }
    #[cfg(not(unix))]
    {
        fs::create_dir(&watch_dir).map_err(|e| format!("mkdir {}: {e}", watch_dir.display()))?;
    }
    let file_path = watch_dir.join(safe_temp_filename(remote_name));
    let mut opts = fs::OpenOptions::new();
    opts.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt as _;
        opts.mode(0o600).custom_flags(libc::O_NOFOLLOW);
    }
    let write_res = (|| -> io::Result<Option<SystemTime>> {
        let mut f = opts.open(&file_path)?;
        f.write_all(content)?;
        transfer::flush(&f)?;
        Ok(f.metadata().ok().and_then(|m| m.modified().ok()))
    })();
    match write_res {
        Ok(mtime) => {
            active_dirs()
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .push(watch_dir.clone());
            Ok((watch_dir, file_path, mtime))
        }
        Err(err) => {
            let _ = fs::remove_dir_all(&watch_dir);
            Err(match i18n::live() {
                Lang::ZhCn => format!("写入临时文件失败：{err}"),
                Lang::En => format!("Failed to write temp file: {err}"),
            })
        }
    }
}

/// 启动时清理异常崩溃/强退遗留的外部编辑临时目录（不干扰当前或其他存活进程）。
pub fn sweep_stale_temp_dirs() {
    let root = edit_root_dir();
    let Ok(root_meta) = fs::symlink_metadata(&root) else {
        return;
    };
    if root_meta.file_type().is_symlink() || !root_meta.is_dir() {
        return;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt as _;
        if root_meta.uid() != unsafe { libc::geteuid() } {
            return;
        }
    }
    let Ok(entries) = fs::read_dir(&root) else {
        return;
    };
    let my_pid = std::process::id();
    let now = SystemTime::now();
    let max_age = Duration::from_secs(24 * 3600);
    let live: Vec<PathBuf> = active_dirs()
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .clone();
    for entry in entries.flatten() {
        let path = entry.path();
        if live.iter().any(|p| p == &path) {
            continue;
        }
        let Ok(meta) = fs::symlink_metadata(&path) else {
            continue;
        };
        if meta.file_type().is_symlink() || !meta.is_dir() {
            continue;
        }
        let name = entry.file_name();
        let name_str = name.to_string_lossy();
        let parsed_pid = name_str
            .strip_prefix('p')
            .and_then(|rest| rest.split('-').next())
            .and_then(|s| s.parse::<u32>().ok());
        if parsed_pid == Some(my_pid) {
            continue;
        }
        let should_delete = match parsed_pid {
            #[cfg(unix)]
            Some(pid) if pid > 0 && pid <= i32::MAX as u32 => {
                unsafe {
                    libc::kill(pid as i32, 0) == -1
                        && io::Error::last_os_error().raw_os_error() == Some(libc::ESRCH)
                }
            }
            _ => meta
                .modified()
                .ok()
                .and_then(|m| now.duration_since(m).ok())
                .is_some_and(|age| age > max_age),
        };
        if should_delete {
            let _ = fs::remove_dir_all(&path);
        }
    }
}

/// 清理单个外部编辑临时目录（仅删除非软链的真实目录）。
pub fn cleanup_watch_dir(watch_dir: &Path) {
    {
        let mut guard = active_dirs().lock().unwrap_or_else(|e| e.into_inner());
        guard.retain(|p| p != watch_dir);
    }
    if let Ok(meta) = fs::symlink_metadata(watch_dir)
        && !meta.file_type().is_symlink()
        && meta.is_dir()
    {
        let _ = fs::remove_dir_all(watch_dir);
    }
}

/// 应用退出时兜底清理全部外部编辑临时目录。
pub fn cleanup_all_temp_dirs() {
    let dirs: Vec<PathBuf> = {
        let mut guard = active_dirs().lock().unwrap_or_else(|e| e.into_inner());
        std::mem::take(&mut *guard)
    };
    for dir in dirs {
        if let Ok(meta) = fs::symlink_metadata(&dir)
            && !meta.file_type().is_symlink()
            && meta.is_dir()
        {
            let _ = fs::remove_dir_all(&dir);
        }
    }
}

fn editor_display_label(custom: &str) -> String {
    let name = custom.rsplit(['/', '\\']).next().unwrap_or(custom);
    let trimmed = name
        .strip_suffix(".app")
        .or_else(|| name.strip_suffix(".exe"))
        .or_else(|| name.strip_suffix(".EXE"))
        .unwrap_or(name);
    if trimmed.is_empty() {
        i18n::tr("外部编辑器", "External").into()
    } else {
        trimmed.to_string()
    }
}

fn spawn_detached(mut cmd: Command) -> io::Result<()> {
    let mut child = cmd
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()?;
    let _ = std::thread::Builder::new()
        .name("ext-editor-reap".into())
        .spawn(move || {
            let _ = child.wait();
        });
    Ok(())
}

/// 直接以 `Command::arg` 唤起外部编辑器，绝不经过 Shell 拼接。
pub fn launch_external_editor(custom_editor: &str, file_path: &Path) -> Result<String, String> {
    let abs_path = std::path::absolute(file_path).unwrap_or_else(|_| file_path.to_path_buf());
    let mut custom = custom_editor.trim();
    if (custom.starts_with('"') && custom.ends_with('"') && custom.len() >= 2)
        || (custom.starts_with('\'') && custom.ends_with('\'') && custom.len() >= 2)
    {
        custom = custom[1..custom.len() - 1].trim();
    }
    let custom_clean = custom.trim_end_matches('/');
    if !custom_clean.is_empty() {
        let cmd = if cfg!(target_os = "macos") && custom_clean.ends_with(".app") {
            let mut c = Command::new("/usr/bin/open");
            c.arg("-a").arg(custom_clean).arg(&abs_path);
            c
        } else {
            let mut c = Command::new(custom_clean);
            c.arg(&abs_path);
            c
        };
        spawn_detached(cmd).map_err(|e| match i18n::live() {
            Lang::ZhCn => format!("无法启动外部编辑器「{custom_clean}」：{e}"),
            Lang::En => format!("Failed to launch external editor '{custom_clean}': {e}"),
        })?;
        return Ok(editor_display_label(custom_clean));
    }
    #[cfg(target_os = "macos")]
    {
        let mut cmd = Command::new("/usr/bin/open");
        cmd.arg("-t").arg(&abs_path);
        spawn_detached(cmd).map_err(|e| format!("open -t: {e}"))?;
        Ok(i18n::tr("系统默认", "System Default").into())
    }
    #[cfg(target_os = "windows")]
    {
        let mut cmd = Command::new("notepad.exe");
        cmd.arg(&abs_path);
        spawn_detached(cmd).map_err(|e| format!("notepad.exe: {e}"))?;
        Ok("Notepad".into())
    }
    #[cfg(not(any(target_os = "macos", target_os = "windows")))]
    {
        // Linux 上绝不调用 xdg-open 打开不可信远端文件（防止触发任意 MIME / .desktop 执行）。
        let env_editor = std::env::var("VISUAL")
            .ok()
            .or_else(|| std::env::var("EDITOR").ok());
        if let Some(raw) = env_editor {
            let trimmed = raw.trim();
            if !trimmed.is_empty()
                && trimmed.len() <= 256
                && !trimmed.chars().any(|c| c.is_whitespace() || c.is_control())
            {
                let mut cmd = Command::new(trimmed);
                cmd.arg(&abs_path);
                if spawn_detached(cmd).is_ok() {
                    return Ok(editor_display_label(trimmed));
                }
            }
        }
        for candidate in [
            "code", "zed", "gedit", "kate", "mousepad", "xed", "pluma", "geany",
        ] {
            let mut cmd = Command::new(candidate);
            cmd.arg(&abs_path);
            match spawn_detached(cmd) {
                Ok(()) => return Ok(candidate.to_string()),
                Err(e) if e.kind() == io::ErrorKind::NotFound => continue,
                Err(_) => continue,
            }
        }
        Err(i18n::tr(
            "未检测到可用文本编辑器，请在「偏好设置 → SFTP 文件编辑」指定外部编辑器路径，或改用内置编辑器",
            "No text editor found. Configure an editor path in Preferences → SFTP File Editing, or use the built-in editor",
        )
        .into())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn text_codec_detects_bom_crlf_binary_and_size_limit() {
        let (txt, enc, end) = inspect_and_decode_text(b"\xEF\xBB\xBFline1\r\nline2\r\n").unwrap();
        assert_eq!(txt, "line1\nline2\n");
        assert_eq!(enc, EncodingInfo::Utf8Bom);
        assert_eq!(end, LineEnding::CrLf);
        assert_eq!(encode_text(&txt, enc, end), b"\xEF\xBB\xBFline1\r\nline2\r\n");

        let (plain, enc2, end2) = inspect_and_decode_text(b"hello\nworld").unwrap();
        assert_eq!(plain, "hello\nworld");
        assert_eq!(enc2, EncodingInfo::Utf8);
        assert_eq!(end2, LineEnding::Lf);

        assert_eq!(inspect_and_decode_text(b"abc\x00def"), Err(TextReject::Binary));
        assert_eq!(inspect_and_decode_text(b"\xff\xfe\x80"), Err(TextReject::NotUtf8));
        let huge = vec![b'a'; (MAX_BUILTIN_EDIT_BYTES as usize) + 1];
        assert_eq!(
            inspect_and_decode_text(&huge),
            Err(TextReject::TooLarge(huge.len() as u64))
        );
    }

    #[test]
    fn case_insensitive_find_handles_ascii_and_utf8() {
        let h = "Server_Name api.EXAMPLE.com;\n# 配置：日志路径\nserver_name web;";
        let m1 = find_all_case_insensitive(h, "server_name");
        assert_eq!(m1.len(), 2);
        assert_eq!(&h[m1[0].clone()], "Server_Name");
        assert_eq!(&h[m1[1].clone()], "server_name");

        let m2 = find_all_case_insensitive(h, "日志");
        assert_eq!(m2.len(), 1);
        assert_eq!(&h[m2[0].clone()], "日志");
        assert!(find_all_case_insensitive(h, "").is_empty());

        let expanded = "AİB";
        let m3 = find_all_case_insensitive(expanded, "İ");
        assert_eq!(m3.len(), 1);
        assert_eq!(&expanded[m3[0].clone()], "İ");
        let m4 = find_all_case_insensitive(expanded, "a");
        assert_eq!(m4.len(), 1);
        assert_eq!(&expanded[m4[0].clone()], "A");
        let m5 = find_all_case_insensitive(expanded, "b");
        assert_eq!(m5.len(), 1);
        assert_eq!(&expanded[m5[0].clone()], "B");
    }

    #[test]
    fn safe_temp_filename_blocks_traversal_and_reserved() {
        assert_eq!(safe_temp_filename("../../etc/nginx.conf"), "nginx.conf");
        assert_eq!(safe_temp_filename(".."), "edited-file.txt");
        assert_eq!(safe_temp_filename("a:b*c?.conf"), "a_b_c_.conf");
        assert_eq!(safe_temp_filename("foo%PATH%&calc!.bat"), "foo_PATH__calc_.bat");
        assert_eq!(safe_temp_filename("evil\u{202E}txt.sh"), "evil_txt.sh");
        assert_eq!(safe_temp_filename("file. ."), "file");
        assert_eq!(safe_temp_filename("CON"), "edited-file.txt");
        assert_eq!(safe_temp_filename("con.txt"), "edited-file.txt");
        assert_eq!(safe_temp_filename("nul"), "edited-file.txt");
        assert_eq!(safe_temp_filename("com1.log"), "edited-file.txt");
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn atomic_edit_preserves_mode_detects_conflict_and_cleans_temp_dir() {
        use std::os::unix::fs::PermissionsExt as _;
        let lane = Lane::local();
        let dir = std::env::temp_dir().join(format!("vt-ed-test-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let file_path = dir.join("app.sh");
        fs::write(&file_path, b"#!/bin/sh\r\necho v1\r\n").unwrap();
        fs::set_permissions(&file_path, fs::Permissions::from_mode(0o750)).unwrap();

        let place = Place::Local(file_path.clone());
        let (raw, stamp) = read_raw_for_edit(&lane, &place, MAX_BUILTIN_EDIT_BYTES)
            .await
            .unwrap();
        assert_eq!(raw, b"#!/bin/sh\r\necho v1\r\n");
        let left = Mutex::new(Vec::new());

        let new_stamp = write_atomic_for_edit(
            &lane,
            &place,
            Arc::from(b"#!/bin/sh\r\necho v2\r\n".as_slice()),
            Some(stamp),
            false,
            &left,
        )
        .await
        .unwrap();
        assert_eq!(
            fs::metadata(&file_path).unwrap().permissions().mode() & 0o777,
            0o750
        );

        // 模拟他人改动文件 -> 非强制保存必须报 RemoteChanged
        fs::write(&file_path, b"#!/bin/sh\r\necho other\r\n").unwrap();
        let conflict = write_atomic_for_edit(
            &lane,
            &place,
            Arc::from(b"#!/bin/sh\r\necho mine\r\n".as_slice()),
            Some(new_stamp),
            false,
            &left,
        )
        .await;
        assert!(matches!(conflict, Err(SaveError::RemoteChanged)));

        // 强制覆盖
        write_atomic_for_edit(
            &lane,
            &place,
            Arc::from(b"#!/bin/sh\r\necho mine\r\n".as_slice()),
            Some(new_stamp),
            true,
            &left,
        )
        .await
        .unwrap();
        assert_eq!(fs::read(&file_path).unwrap(), b"#!/bin/sh\r\necho mine\r\n");

        // 目标被外部删除 -> 非强制保存也必须报 RemoteChanged
        fs::remove_file(&file_path).unwrap();
        let deleted = write_atomic_for_edit(
            &lane,
            &place,
            Arc::from(b"recreate?\n".as_slice()),
            Some(new_stamp),
            false,
            &left,
        )
        .await;
        assert!(matches!(deleted, Err(SaveError::RemoteChanged)));

        // 临时目录权限 0700 / 文件权限 0600 与清理
        let (watch_dir, temp_file, _) =
            create_watch_temp_file("unit", "pg_hba.conf", b"local all all trust\n").unwrap();
        assert_eq!(
            fs::symlink_metadata(&watch_dir).unwrap().permissions().mode() & 0o777,
            0o700
        );
        assert_eq!(
            fs::symlink_metadata(&temp_file).unwrap().permissions().mode() & 0o777,
            0o600
        );
        cleanup_watch_dir(&watch_dir);
        assert!(!watch_dir.exists());

        let _ = fs::remove_dir_all(&dir);
    }
}
