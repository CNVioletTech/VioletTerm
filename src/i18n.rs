//! 多语言（i18n）底座：语言检测、全局热切换与扩展映射。
//! 零新增第三方包：macOS 读 `NSLocale::preferredLanguages`，Windows 读 `GetUserDefaultLocaleName`。
//! 界面线程通过 GPUI `ActiveLang` 全局状态渲染，后台线程（SSH/SFTP/转发/同步/AI）通过无锁 `AtomicU8` 读取当前语言。

use gpui::{App, Global};
use serde::{Deserialize, Serialize};
use std::sync::atomic::{AtomicU8, Ordering};

/// 运行期生效的具体语言。新增语言只需在此加枚举项并补齐对应翻译，编译器会检查所有分支。
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
#[repr(u8)]
pub enum Lang {
    #[default]
    ZhCn = 0,
    En = 1,
}

impl Lang {
    /// 供 `gpui-component::set_locale` 与 HTTP 协商使用的标准语言代码。
    pub const fn code(self) -> &'static str {
        match self {
            Self::ZhCn => "zh-CN",
            Self::En => "en",
        }
    }

    /// 发往自建服务端 `server/` 的 `Accept-Language` 请求头值。
    pub const fn accept_language(self) -> &'static str {
        match self {
            Self::ZhCn => "zh-CN,zh;q=0.9,en;q=0.5",
            Self::En => "en-US,en;q=0.9",
        }
    }

    /// 语言自身母语名称（无论当前界面是什么语言都固定显示母语，防止误切后找不回来）。
    pub const fn native_name(self) -> &'static str {
        match self {
            Self::ZhCn => "简体中文",
            Self::En => "English",
        }
    }

    pub const fn is_en(self) -> bool {
        matches!(self, Self::En)
    }

    #[inline]
    pub const fn tr(self, zh: &'static str, en: &'static str) -> &'static str {
        match self {
            Self::ZhCn => zh,
            Self::En => en,
        }
    }

    const fn index(self) -> u8 {
        self as u8
    }

    const fn from_index(index: u8) -> Self {
        match index {
            1 => Self::En,
            _ => Self::ZhCn,
        }
    }
}

/// 存在本机 `settings.json` 中的用户语言偏好（不参与云同步）。
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum LanguagePref {
    #[default]
    Auto,
    ZhCn,
    En,
}

impl LanguagePref {
    pub const ALL: [Self; 3] = [Self::Auto, Self::ZhCn, Self::En];

    pub const fn resolve(self, system: Lang) -> Lang {
        match self {
            Self::Auto => system,
            Self::ZhCn => Lang::ZhCn,
            Self::En => Lang::En,
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::Auto => tr("跟随系统", "Follow System"),
            Self::ZhCn => Lang::ZhCn.native_name(),
            Self::En => Lang::En.native_name(),
        }
    }

    pub const fn id(self) -> &'static str {
        match self {
            Self::Auto => "auto",
            Self::ZhCn => "zh_cn",
            Self::En => "en",
        }
    }
}

/// 界面线程用的当前语言全局状态。
#[derive(Clone, Copy, Default)]
pub struct ActiveLang(pub Lang);

impl Global for ActiveLang {}

/// 供后台线程与纯文本函数无锁读取的当前生效语言。
static LIVE: AtomicU8 = AtomicU8::new(0);

#[inline]
pub fn set_live(lang: Lang) {
    LIVE.store(lang.index(), Ordering::Relaxed);
}

#[inline]
pub fn live() -> Lang {
    Lang::from_index(LIVE.load(Ordering::Relaxed))
}

#[inline]
pub fn is_en() -> bool {
    live().is_en()
}

/// 按当前生效语言返回对应文案。
#[inline]
pub fn tr(zh: &'static str, en: &'static str) -> &'static str {
    live().tr(zh, en)
}

pub fn current(cx: &App) -> Lang {
    cx.try_global::<ActiveLang>().map_or_else(live, |lang| lang.0)
}

/// 切换生效语言：同时更新无锁原子态、GPUI 全局态、`gpui-component` 内置语言与 macOS 原生菜单栏。
pub fn apply_language(lang: Lang, cx: &mut App) {
    set_live(lang);
    cx.set_global(ActiveLang(lang));
    gpui_component::set_locale(lang.code());
    #[cfg(target_os = "macos")]
    crate::app::refresh_menus(cx);
}

/// 解析 BCP-47 / POSIX 语言标签（如 `zh-Hans-CN`、`zh_CN.UTF-8`、`en-US`、`ja-JP`）。
/// 中文系映射到 `Lang::ZhCn`，其余有效语言统一回退到 `Lang::En`；无效/`C`/`POSIX` 返回 `None`。
pub fn parse_locale_tag(raw: &str) -> Option<Lang> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    // 去掉 POSIX 编码后缀与修饰符（例如 zh_CN.UTF-8@euro）
    let base = trimmed.split(['.', '@', ':']).next().unwrap_or("").trim();
    if base.is_empty() {
        return None;
    }
    let lower = base.to_ascii_lowercase().replace('_', "-");
    if lower == "c" || lower == "posix" {
        return None;
    }
    let primary = lower.split('-').next().unwrap_or("");
    if primary.is_empty() {
        return None;
    }
    if primary == "zh" {
        Some(Lang::ZhCn)
    } else {
        Some(Lang::En)
    }
}

/// 读取环境变量指定的语言（测试与自动验收优先使用 `VIOLETTERM_LANG`，兼容 `SSH_TOOL_LANG`）。
fn detect_env_override() -> Option<Lang> {
    std::env::var("VIOLETTERM_LANG")
        .or_else(|_| std::env::var("SSH_TOOL_LANG"))
        .ok()
        .and_then(|v| parse_locale_tag(&v))
}

#[cfg(not(target_os = "windows"))]
fn detect_posix_env() -> Option<Lang> {
    for key in ["LC_ALL", "LC_MESSAGES", "LANG"] {
        if let Ok(val) = std::env::var(key)
            && let Some(lang) = parse_locale_tag(&val)
        {
            return Some(lang);
        }
    }
    None
}

#[cfg(target_os = "macos")]
fn detect_os_locale() -> Option<Lang> {
    use objc2_foundation::NSLocale;
    let langs = NSLocale::preferredLanguages();
    if let Some(first) = langs.firstObject() {
        let tag = first.to_string();
        if let Some(lang) = parse_locale_tag(&tag) {
            return Some(lang);
        }
    }
    detect_posix_env()
}

#[cfg(target_os = "windows")]
fn detect_os_locale() -> Option<Lang> {
    use windows_sys::Win32::Globalization::{GetUserDefaultLocaleName, GetUserDefaultUILanguage};
    // 优先读 Windows 界面显示语言（UI Language），而不是可能被用户单独改过的区域格式（Locale）。
    // SAFETY: 无参数 Win32 API，返回当前用户 UI LANGID。
    let lang_id = unsafe { GetUserDefaultUILanguage() };
    let primary = lang_id & 0x03ff;
    if primary == 0x04 {
        return Some(Lang::ZhCn);
    } else if primary != 0 {
        return Some(Lang::En);
    }
    let mut buf = [0u16; 85];
    // SAFETY: buf 长度为 85（等于 LOCALE_NAME_MAX_LENGTH），有效可写。
    let len = unsafe { GetUserDefaultLocaleName(buf.as_mut_ptr(), buf.len() as i32) };
    if len > 1 {
        let n = (len as usize).min(buf.len());
        let slice = &buf[..n.saturating_sub(1)];
        let tag = String::from_utf16_lossy(slice);
        if let Some(lang) = parse_locale_tag(&tag) {
            return Some(lang);
        }
    }
    None
}

#[cfg(not(any(target_os = "macos", target_os = "windows")))]
fn detect_os_locale() -> Option<Lang> {
    detect_posix_env()
}

/// 检测操作系统首选语言；支持 `SSH_TOOL_LANG` 环境变量覆盖。
pub fn detect_system() -> Lang {
    detect_env_override()
        .or_else(detect_os_locale)
        .unwrap_or(Lang::En)
}

/// `DEFAULT_GROUP` 在磁盘上保持 `"默认分组"` 以保证配置与云同步 100% 兼容，仅在界面展示层按语言映射。
pub fn group_label_for(lang: Lang, name: &str) -> &str {
    if name == crate::store::DEFAULT_GROUP {
        lang.tr("默认分组", "Default")
    } else {
        name
    }
}

pub fn group_label(name: &str) -> &str {
    group_label_for(live(), name)
}

/// 新建或重命名分组时禁止占用默认分组名称（无论当前处于中文还是英文界面，均同时保留底层存储键与英文显示名，避免切换语言后出现两个同名“Default”分组）。
pub fn is_reserved_default_group(name: &str) -> bool {
    let t = name.trim();
    t == crate::store::DEFAULT_GROUP || t.eq_ignore_ascii_case("default")
}

/// 英文复数辅助（例如 `1 server` / `3 servers`）。
pub fn count_servers_for(lang: Lang, n: usize) -> String {
    match lang {
        Lang::ZhCn => format!("{n} 台服务器"),
        Lang::En => {
            if n == 1 {
                "1 server".into()
            } else {
                format!("{n} servers")
            }
        }
    }
}

pub fn count_servers(n: usize) -> String {
    count_servers_for(live(), n)
}

pub fn count_hosts_short(n: usize) -> String {
    match live() {
        Lang::ZhCn => format!("{n} 台"),
        Lang::En => n.to_string(),
    }
}

pub fn count_units_short(n: usize) -> String {
    match live() {
        Lang::ZhCn => format!("{n} 个"),
        Lang::En => n.to_string(),
    }
}

pub fn count_hosts_word(n: usize) -> String {
    match live() {
        Lang::ZhCn => format!("{n} 台主机"),
        Lang::En => {
            if n == 1 {
                "1 host".into()
            } else {
                format!("{n} hosts")
            }
        }
    }
}

pub fn count_files_word(n: usize) -> String {
    match live() {
        Lang::ZhCn => format!("{n} 项"),
        Lang::En => {
            if n == 1 {
                "1 item".into()
            } else {
                format!("{n} items")
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_locale_tags_cover_macos_windows_and_posix() {
        assert_eq!(parse_locale_tag("zh-Hans-CN"), Some(Lang::ZhCn));
        assert_eq!(parse_locale_tag("zh_CN.UTF-8"), Some(Lang::ZhCn));
        assert_eq!(parse_locale_tag("zh-TW"), Some(Lang::ZhCn));
        assert_eq!(parse_locale_tag("ZH"), Some(Lang::ZhCn));
        assert_eq!(parse_locale_tag("en-US"), Some(Lang::En));
        assert_eq!(parse_locale_tag("en_GB.UTF-8"), Some(Lang::En));
        assert_eq!(parse_locale_tag("ja-JP"), Some(Lang::En));
        assert_eq!(parse_locale_tag("de_DE@euro"), Some(Lang::En));
        assert_eq!(parse_locale_tag("C"), None);
        assert_eq!(parse_locale_tag("POSIX"), None);
        assert_eq!(parse_locale_tag("  "), None);
    }

    #[test]
    fn pref_resolution_and_default_group_display() {
        assert_eq!(LanguagePref::Auto.resolve(Lang::ZhCn), Lang::ZhCn);
        assert_eq!(LanguagePref::Auto.resolve(Lang::En), Lang::En);
        assert_eq!(LanguagePref::ZhCn.resolve(Lang::En), Lang::ZhCn);
        assert_eq!(LanguagePref::En.resolve(Lang::ZhCn), Lang::En);

        assert_eq!(group_label_for(Lang::En, crate::store::DEFAULT_GROUP), "Default");
        assert_eq!(group_label_for(Lang::En, "Prod"), "Prod");
        assert_eq!(group_label_for(Lang::ZhCn, crate::store::DEFAULT_GROUP), "默认分组");

        assert!(is_reserved_default_group("Default"));
        assert!(is_reserved_default_group("default"));
        assert!(is_reserved_default_group(crate::store::DEFAULT_GROUP));
        assert!(!is_reserved_default_group("Production"));

        assert_eq!(count_servers_for(Lang::En, 1), "1 server");
        assert_eq!(count_servers_for(Lang::En, 2), "2 servers");
        assert_eq!(count_servers_for(Lang::ZhCn, 2), "2 台服务器");
    }
}
