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

#[cfg(not(any(target_os = "macos", windows)))]
pub fn put(_: &Path) -> Result<(), Trouble> {
    Err(Trouble::Other(
        i18n::tr("这个系统还不支持", "Trash is not supported on this platform").into(),
    ))
}
