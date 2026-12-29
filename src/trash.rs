//! 把本地文件移到系统的废纸篓（Windows 叫回收站），删错了能找回来。

use crate::{files::Trouble, i18n};
use std::path::Path;

#[cfg(target_os = "macos")]
pub fn put(path: &Path) -> Result<(), Trouble> {
    use objc2::rc::autoreleasepool;
    use objc2_foundation::{NSFileManager, NSString, NSURL};
    let text = path.to_str().ok_or_else(|| {
        Trouble::Other(i18n::tr("文件名不是 UTF-8", "File name is not valid UTF-8").into())
    })?;
    autoreleasepool(|_| {
        let url = NSURL::fileURLWithPath(&NSString::from_str(text));
        NSFileManager::defaultManager()
            .trashItemAtURL_resultingItemURL_error(&url, None)
            .map_err(|err| Trouble::Other(err.localizedDescription().to_string()))
    })
}

#[cfg(windows)]
pub fn put(path: &Path) -> Result<(), Trouble> {
    use std::os::windows::ffi::OsStrExt as _;
    use windows_sys::Win32::UI::Shell::{
        FO_DELETE, FOF_ALLOWUNDO, FOF_NOCONFIRMATION, FOF_NOERRORUI, FOF_SILENT,
        FOF_WANTNUKEWARNING, SHFILEOPSTRUCTW, SHFileOperationW,
    };
    if crate::files::is_out_of_reach(path) {
        return Err(Trouble::Other(crate::copy::get().name_bad.into()));
    }
    // 系统要求以两个 0 结尾。
    let from: Vec<u16> = path.as_os_str().encode_wide().chain([0, 0]).collect();
    // 放不进回收站、只能直接抹掉的（比如太大），让系统自己再问一次用户。
    let flags =
        FOF_ALLOWUNDO | FOF_NOCONFIRMATION | FOF_NOERRORUI | FOF_SILENT | FOF_WANTNUKEWARNING;
    let mut job = SHFILEOPSTRUCTW {
        wFunc: FO_DELETE,
        pFrom: from.as_ptr(),
        fFlags: flags as u16,
        ..Default::default()
    };
    // SAFETY: job 里的指针在调用期间都有效，from 以两个 0 结尾。
    match unsafe { SHFileOperationW(&mut job) } {
        0 if job.fAnyOperationsAborted != 0 => Err(Trouble::Stopped),
        0 => Ok(()),
        // 0x78 是系统说的“没有权限”，5 是通用的同一个意思。
        0x78 | 5 => Err(Trouble::Denied(crate::files::Side::Local)),
        2 | 3 => Err(Trouble::Missing(crate::files::Side::Local)),
        code => Err(Trouble::Other(match i18n::live() {
            i18n::Lang::ZhCn => format!("系统错误 {code:#x}"),
            i18n::Lang::En => format!("System error {code:#x}"),
        })),
    }
}

#[cfg(all(unix, not(target_os = "macos")))]
pub fn put(path: &Path) -> Result<(), Trouble> {
    let trash_dir = xdg_trash_dir().ok_or_else(|| {
        Trouble::Other(
            i18n::tr(
                "找不到当前用户的回收站目录",
                "Could not determine the user Trash directory",
            )
            .into(),
        )
    })?;
    trash_into_dir(path, &trash_dir)
}

#[cfg(all(unix, not(target_os = "macos")))]
fn xdg_trash_dir() -> Option<std::path::PathBuf> {
    if let Some(data_home) = std::env::var_os("XDG_DATA_HOME") {
        let p = std::path::PathBuf::from(data_home);
        if p.is_absolute() {
            return Some(p.join("Trash"));
        }
    }
    dirs::data_local_dir()
        .map(|d| d.join("Trash"))
        .or_else(|| std::env::home_dir().map(|h| h.join(".local/share/Trash")))
}

#[cfg(any(all(unix, not(target_os = "macos")), all(test, unix)))]
fn map_io_err(err: std::io::Error) -> Trouble {
    match err.kind() {
        std::io::ErrorKind::NotFound => Trouble::Missing(crate::files::Side::Local),
        std::io::ErrorKind::PermissionDenied => Trouble::Denied(crate::files::Side::Local),
        _ => Trouble::Other(err.to_string()),
    }
}

#[cfg(any(all(unix, not(target_os = "macos")), all(test, unix)))]
fn ensure_private_dir(dir: &Path) -> Result<(), Trouble> {
    use std::{
        fs::{self, OpenOptions},
        io::ErrorKind,
        os::{
            fd::AsRawFd as _,
            unix::fs::{DirBuilderExt as _, MetadataExt as _, OpenOptionsExt as _},
        },
    };
    match fs::symlink_metadata(dir) {
        Ok(meta) if !meta.file_type().is_dir() => {
            return Err(Trouble::Other(
                i18n::tr(
                    "回收站路径不是普通文件夹，已拒绝操作",
                    "Trash path is not a regular directory; refusing operation",
                )
                .into(),
            ));
        }
        Ok(_) => {}
        Err(err) if err.kind() == ErrorKind::NotFound => {
            match fs::DirBuilder::new().recursive(true).mode(0o700).create(dir) {
                Ok(()) => {}
                Err(create_err) if create_err.kind() == ErrorKind::AlreadyExists => {}
                Err(create_err) => return Err(map_io_err(create_err)),
            }
        }
        Err(err) => return Err(map_io_err(err)),
    }
    // 使用 O_DIRECTORY | O_NOFOLLOW 打开目录句柄，再校验属主并 fchmod，杜绝符号链接 TOCTOU 竞态。
    let dir_file = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_DIRECTORY | libc::O_NOFOLLOW)
        .open(dir)
        .map_err(map_io_err)?;
    let meta = dir_file.metadata().map_err(map_io_err)?;
    if !meta.file_type().is_dir() {
        return Err(Trouble::Other(
            i18n::tr(
                "回收站路径不是普通文件夹，已拒绝操作",
                "Trash path is not a regular directory; refusing operation",
            )
            .into(),
        ));
    }
    if meta.uid() != unsafe { libc::geteuid() } {
        return Err(Trouble::Denied(crate::files::Side::Local));
    }
    if unsafe { libc::fchmod(dir_file.as_raw_fd(), 0o700) } != 0 {
        return Err(map_io_err(std::io::Error::last_os_error()));
    }
    Ok(())
}

#[cfg(any(all(unix, not(target_os = "macos")), all(test, unix)))]
fn truncate_utf8_bytes(s: &str, max_bytes: usize) -> &str {
    if s.len() <= max_bytes {
        return s;
    }
    let mut end = max_bytes;
    while end > 0 && !s.is_char_boundary(end) {
        end -= 1;
    }
    &s[..end]
}

#[cfg(any(all(unix, not(target_os = "macos")), all(test, unix)))]
fn encode_trash_path(raw: &[u8]) -> String {
    let mut out = String::with_capacity(raw.len());
    for &b in raw {
        if b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b'~' | b'/') {
            out.push(b as char);
        } else {
            use std::fmt::Write as _;
            let _ = write!(&mut out, "%{b:02X}");
        }
    }
    out
}

#[cfg(any(all(unix, not(target_os = "macos")), all(test, unix)))]
fn format_deletion_date() -> String {
    let dt = jiff::Timestamp::now().to_zoned_datetime(jiff::tz::TimeZone::system());
    format!(
        "{:04}-{:02}-{:02}T{:02}:{:02}:{:02}",
        dt.year(),
        dt.month(),
        dt.day(),
        dt.hour(),
        dt.minute(),
        dt.second(),
    )
}

#[cfg(any(all(unix, not(target_os = "macos")), all(test, unix)))]
fn copy_entry_no_follow(
    src: &Path,
    dst: &Path,
    pending_modes: &mut Vec<(std::path::PathBuf, u32)>,
) -> std::io::Result<()> {
    use std::{
        fs::{self, OpenOptions},
        io,
        os::unix::fs::{DirBuilderExt as _, OpenOptionsExt as _, PermissionsExt as _},
    };
    let meta = fs::symlink_metadata(src)?;
    let ft = meta.file_type();
    if ft.is_symlink() {
        let target = fs::read_link(src)?;
        std::os::unix::fs::symlink(target, dst)?;
        Ok(())
    } else if ft.is_dir() {
        // 先以 0o700 创建并递归拷贝全部子项，等整棵树拷贝成功后再统一恢复原目录权限（防止 0o555 目录阻断写入或回滚）。
        fs::DirBuilder::new().mode(0o700).create(dst)?;
        let orig_mode = meta.permissions().mode() & 0o777;
        for entry in fs::read_dir(src)? {
            let entry = entry?;
            copy_entry_no_follow(&entry.path(), &dst.join(entry.file_name()), pending_modes)?;
        }
        if orig_mode != 0o700 {
            pending_modes.push((dst.to_path_buf(), orig_mode));
        }
        Ok(())
    } else if ft.is_file() {
        let mut reader = OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_NOFOLLOW)
            .open(src)?;
        let mut writer = OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(meta.permissions().mode() & 0o777)
            .custom_flags(libc::O_NOFOLLOW)
            .open(dst)?;
        io::copy(&mut reader, &mut writer)?;
        writer.sync_all()?;
        Ok(())
    } else {
        Err(io::Error::new(
            io::ErrorKind::Unsupported,
            "unsupported special file type",
        ))
    }
}

#[cfg(any(all(unix, not(target_os = "macos")), all(test, unix)))]
fn remove_entry_no_follow(path: &Path) -> std::io::Result<()> {
    let meta = std::fs::symlink_metadata(path)?;
    if meta.file_type().is_dir() {
        std::fs::remove_dir_all(path)
    } else {
        std::fs::remove_file(path)
    }
}

#[cfg(any(all(unix, not(target_os = "macos")), all(test, unix)))]
fn apply_dir_modes_no_follow(pending_modes: Vec<(std::path::PathBuf, u32)>) {
    use std::{fs::OpenOptions, os::{fd::AsRawFd as _, unix::fs::OpenOptionsExt as _}};
    for (dir, mode) in pending_modes {
        if let Ok(f) = OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_DIRECTORY | libc::O_NOFOLLOW)
            .open(&dir)
        {
            unsafe {
                let _ = libc::fchmod(f.as_raw_fd(), mode as libc::mode_t);
            }
        }
    }
}

#[cfg(any(all(unix, not(target_os = "macos")), all(test, unix)))]
fn trash_into_dir(path: &Path, trash_dir: &Path) -> Result<(), Trouble> {
    use std::{
        fs::{self, OpenOptions},
        io::{ErrorKind, Write as _},
        os::unix::{ffi::OsStrExt as _, fs::OpenOptionsExt as _},
    };

    // 去掉多余末尾斜杠（根目录除外），避免 POSIX lstat 跟随指向目录的符号链接。
    let trimmed = {
        let raw = path.as_os_str().as_bytes();
        let end = raw.iter().rposition(|&b| b != b'/').map_or(0, |i| i + 1);
        if end == 0 {
            path
        } else {
            Path::new(std::ffi::OsStr::from_bytes(&raw[..end]))
        }
    };

    // 先检查目标本身是否存在，绝不跟随符号链接。
    let _ = fs::symlink_metadata(trimmed).map_err(map_io_err)?;
    let name = trimmed.file_name().ok_or_else(|| {
        Trouble::Other(
            i18n::tr("不能把根目录移到回收站", "Cannot move root directory to Trash").into(),
        )
    })?;
    let name_str = name.to_str().ok_or_else(|| {
        Trouble::Other(i18n::tr("文件名不是 UTF-8", "File name is not valid UTF-8").into())
    })?;
    if name_str == "." || name_str == ".." || name_str.contains('/') {
        return Err(Trouble::Other(crate::copy::get().name_bad.into()));
    }

    let parent = trimmed
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    let abs_parent = fs::canonicalize(parent).map_err(map_io_err)?;
    let abs_path = abs_parent.join(name);

    ensure_private_dir(trash_dir)?;
    let abs_trash = fs::canonicalize(trash_dir).map_err(map_io_err)?;
    if abs_trash.starts_with(&abs_path) {
        return Err(Trouble::Other(
            i18n::tr(
                "不能把回收站目录或它的上级目录移到回收站",
                "Cannot move the Trash directory or its parent into Trash",
            )
            .into(),
        ));
    }
    let files_dir = abs_trash.join("files");
    let info_dir = abs_trash.join("info");
    ensure_private_dir(&files_dir)?;
    ensure_private_dir(&info_dir)?;

    let encoded_path = encode_trash_path(abs_path.as_os_str().as_bytes());
    let deleted_at = format_deletion_date();
    let trashinfo = format!("[Trash Info]\nPath={encoded_path}\nDeletionDate={deleted_at}\n");

    // 限制回收站条目基名长度 <= 200 字节（按 UTF-8 字符边界截断），避免拼接 `.{attempt}.trashinfo` 超过 NAME_MAX (255)。
    let base_name = truncate_utf8_bytes(name_str, 200);
    for attempt in 1..=10_000u32 {
        let candidate = if attempt == 1 {
            base_name.to_string()
        } else {
            format!("{base_name}.{attempt}")
        };
        let info_path = info_dir.join(format!("{candidate}.trashinfo"));
        let files_path = files_dir.join(&candidate);

        let mut opts = OpenOptions::new();
        opts.write(true)
            .create_new(true)
            .mode(0o600)
            .custom_flags(libc::O_NOFOLLOW);
        let mut info_file = match opts.open(&info_path) {
            Ok(f) => f,
            Err(err) if err.kind() == ErrorKind::AlreadyExists => continue,
            Err(err) => return Err(map_io_err(err)),
        };

        if let Err(err) = info_file
            .write_all(trashinfo.as_bytes())
            .and_then(|_| info_file.sync_all())
        {
            drop(info_file);
            let _ = fs::remove_file(&info_path);
            return Err(map_io_err(err));
        }
        drop(info_file);

        // 原子不覆盖移动（Linux RENAME_NOREPLACE / macOS RENAME_EXCL），杜绝并发覆盖已有回收站文件。
        match rustix::fs::renameat_with(
            rustix::fs::CWD,
            &abs_path,
            rustix::fs::CWD,
            &files_path,
            rustix::fs::RenameFlags::NOREPLACE,
        ) {
            Ok(()) => return Ok(()),
            Err(err) if err == rustix::io::Errno::EXIST => {
                let _ = fs::remove_file(&info_path);
                continue;
            }
            Err(err) if err == rustix::io::Errno::XDEV => {
                let mut pending_modes = Vec::new();
                if let Err(copy_err) = copy_entry_no_follow(&abs_path, &files_path, &mut pending_modes)
                {
                    let _ = remove_entry_no_follow(&files_path);
                    let _ = fs::remove_file(&info_path);
                    return Err(map_io_err(copy_err));
                }
                apply_dir_modes_no_follow(pending_modes);
                // 拷贝已完整落盘后若删除源文件部分失败，保留回收站里的完整副本，绝不回滚抹掉唯一副本。
                if let Err(rm_err) = remove_entry_no_follow(&abs_path) {
                    return Err(Trouble::Other(match i18n::live() {
                        i18n::Lang::ZhCn => {
                            format!("已复制到回收站，但清理原位置失败（已保留回收站副本）：{rm_err}")
                        }
                        i18n::Lang::En => {
                            format!("Copied to Trash, but removing the original failed (Trash copy kept): {rm_err}")
                        }
                    }));
                }
                return Ok(());
            }
            Err(err) => {
                let _ = fs::remove_file(&info_path);
                return Err(map_io_err(std::io::Error::from_raw_os_error(err.raw_os_error())));
            }
        }
    }

    Err(Trouble::Other(
        i18n::tr(
            "回收站里同名文件过多，请先清空回收站",
            "Too many identically named items in Trash; empty Trash and retry",
        )
        .into(),
    ))
}

#[cfg(not(any(target_os = "macos", windows, all(unix, not(target_os = "macos")))))]
pub fn put(_: &Path) -> Result<(), Trouble> {
    Err(Trouble::Other(
        i18n::tr("这个系统还不支持", "Trash is not supported on this platform").into(),
    ))
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use std::fs;

    #[test]
    fn freedesktop_trash_encodes_collisions_symlinks_and_dirs() {
        let root = std::env::temp_dir().join(format!(
            "vt-trash-test-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap_or_default()
                .as_nanos()
        ));
        let work = root.join("work");
        let trash = root.join("Trash");
        fs::create_dir_all(&work).unwrap();

        // 1. 中文、空格、百分号路径编码
        let cjk = work.join("报告 100%.txt");
        fs::write(&cjk, b"hello").unwrap();
        trash_into_dir(&cjk, &trash).unwrap();
        assert!(!cjk.exists());
        assert_eq!(fs::read(trash.join("files/报告 100%.txt")).unwrap(), b"hello");
        let info = fs::read_to_string(trash.join("info/报告 100%.txt.trashinfo")).unwrap();
        assert!(info.starts_with("[Trash Info]\nPath=/"), "{info}");
        assert!(info.contains("%20100%25.txt\n"), "{info}");
        assert!(info.contains("\nDeletionDate="), "{info}");

        // 2. 同名冲突自动追加 .2，绝不覆盖前一份
        fs::write(&cjk, b"second").unwrap();
        trash_into_dir(&cjk, &trash).unwrap();
        assert_eq!(fs::read(trash.join("files/报告 100%.txt")).unwrap(), b"hello");
        assert_eq!(fs::read(trash.join("files/报告 100%.txt.2")).unwrap(), b"second");
        assert!(trash.join("info/报告 100%.txt.2.trashinfo").is_file());

        // 3. 符号链接不跟随：只移走链接本身，原目标文件完好无损
        let target = work.join("keep.txt");
        fs::write(&target, b"keep").unwrap();
        let link = work.join("link.txt");
        std::os::unix::fs::symlink(&target, &link).unwrap();
        trash_into_dir(&link, &trash).unwrap();
        assert!(target.is_file());
        assert_eq!(fs::read(&target).unwrap(), b"keep");
        assert!(fs::symlink_metadata(trash.join("files/link.txt")).unwrap().file_type().is_symlink());

        // 4. 嵌套目录完整移动
        let nested = work.join("nested");
        fs::create_dir_all(nested.join("sub")).unwrap();
        fs::write(nested.join("sub/a.log"), b"log").unwrap();
        trash_into_dir(&nested, &trash).unwrap();
        assert!(!nested.exists());
        assert_eq!(fs::read(trash.join("files/nested/sub/a.log")).unwrap(), b"log");

        // 5. 拒绝把回收站写成符号链接目录
        let fake_trash = root.join("fake-trash");
        std::os::unix::fs::symlink(&work, &fake_trash).unwrap();
        let extra = work.join("extra.txt");
        fs::write(&extra, b"x").unwrap();
        assert!(trash_into_dir(&extra, &fake_trash).is_err());
        assert!(extra.is_file());

        // 6. 超长文件名（250 字节）按 UTF-8 边界截断条目名避免 ENAMETOOLONG，但 trashinfo Path= 保留完整原路径。
        let long_name = format!("{}.txt", "a".repeat(246));
        let long_file = work.join(&long_name);
        fs::write(&long_file, b"long").unwrap();
        trash_into_dir(&long_file, &trash).unwrap();
        assert!(!long_file.exists());
        let trunc = format!("{}.trashinfo", &long_name[..200]);
        let long_info = fs::read_to_string(trash.join("info").join(&trunc)).unwrap();
        assert!(long_info.contains(&long_name), "{long_info}");

        let _ = fs::remove_dir_all(&root);
    }
}
