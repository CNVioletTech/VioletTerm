//! v1.5 第 2 批终端辅助引擎（全部纯客户端本地实现，零远端开销）：
//! 1. 行内灰色历史自动补全（Ghost Text）与双重密码/敏感词防漏护栏；
//! 2. 线性时间、有界 DFA 的日志关键字正则高亮；
//! 3. 流式去 ANSI / 保护中文 UTF-8 多字节 / 跳过 ALT_SCREEN 的时间戳异步会话日志落盘与 50 MiB 轮转；
//! 4. `{{变量名=默认值}}` 快捷命令单行模板解析与清洗（跳过 Docker/Go `{{.Field}}` 字面量）。

use crate::{
    ai,
    store::{self, HighlightRule, HighlightTone, MAX_HIGHLIGHT_PATTERN_LEN},
    theme::Palette,
};
use alacritty_terminal::{
    Term,
    grid::Dimensions as _,
    index::{Column, Line},
    term::{TermMode, cell::Flags},
};
use anyhow::{Context as _, Result};
use regex::{Regex, RegexBuilder};
use serde::{Deserialize, Serialize};
use std::{
    collections::HashSet,
    fs::{self, File},
    io::{BufWriter, Write as _},
    path::{Path, PathBuf},
    sync::{
        Arc, Mutex, OnceLock, RwLock,
        atomic::{AtomicBool, AtomicU64, Ordering},
        mpsc::{self, SyncSender},
    },
    thread::{self, JoinHandle},
    time::{Duration, Instant},
};

// ─────────────────────────────────────────────────────────────────────────────
// 1. 在线开关与有界正则高亮引擎
// ─────────────────────────────────────────────────────────────────────────────

/// 单条高亮正则编译与 DFA 状态机内存上限（256 KiB），彻底防止内存炸弹与卡顿。
pub const REGEX_COMPILE_LIMIT: usize = 256 * 1024;

static GHOST_TEXT_ON: AtomicBool = AtomicBool::new(true);
static HIGHLIGHT_ON: AtomicBool = AtomicBool::new(true);

pub struct CompiledRule {
    pub tone: HighlightTone,
    pub regex: Regex,
}

#[derive(Default)]
pub struct CompiledHighlightSet {
    pub rules: Vec<CompiledRule>,
}

struct CachedHighlightState {
    source: Vec<HighlightRule>,
    set: Arc<CompiledHighlightSet>,
}

fn highlight_cache() -> &'static RwLock<CachedHighlightState> {
    static CACHE: OnceLock<RwLock<CachedHighlightState>> = OnceLock::new();
    CACHE.get_or_init(|| {
        let source = store::default_highlight_rules();
        let set = Arc::new(compile_highlight_rules(&source));
        RwLock::new(CachedHighlightState { source, set })
    })
}

pub fn set_live_assist(ghost_text: bool, highlight: bool, rules: &[HighlightRule]) {
    GHOST_TEXT_ON.store(ghost_text, Ordering::Relaxed);
    HIGHLIGHT_ON.store(highlight, Ordering::Relaxed);
    let cache = highlight_cache();
    if let Ok(read) = cache.read()
        && read.source.as_slice() == rules
    {
        return;
    }
    let compiled = Arc::new(compile_highlight_rules(rules));
    let mut write = cache.write().unwrap_or_else(|e| e.into_inner());
    write.source = rules.to_vec();
    write.set = compiled;
}

pub fn ghost_text_enabled() -> bool {
    GHOST_TEXT_ON.load(Ordering::Relaxed)
}

pub fn highlight_enabled() -> bool {
    HIGHLIGHT_ON.load(Ordering::Relaxed)
}

pub fn compiled_highlight_set() -> Arc<CompiledHighlightSet> {
    highlight_cache()
        .read()
        .unwrap_or_else(|e| e.into_inner())
        .set
        .clone()
}

pub fn active_rule_count() -> usize {
    compiled_highlight_set().rules.len()
}

/// 严格校验并编译高亮正则：禁止空串、超长、控制字符以及会匹配空字符串的表达式。
pub fn validate_highlight_regex(pattern: &str) -> std::result::Result<Regex, String> {
    let trimmed = pattern.trim();
    if trimmed.is_empty() {
        return Err("正则表达式不能为空".into());
    }
    if trimmed.len() > MAX_HIGHLIGHT_PATTERN_LEN {
        return Err(format!("正则表达式长度不能超过 {MAX_HIGHLIGHT_PATTERN_LEN} 字节"));
    }
    if trimmed.chars().any(char::is_control) {
        return Err("正则表达式不能包含控制或换行字符".into());
    }
    let regex = RegexBuilder::new(trimmed)
        .size_limit(REGEX_COMPILE_LIMIT)
        .dfa_size_limit(REGEX_COMPILE_LIMIT)
        .build()
        .map_err(|err| format!("正则语法错误：{err}"))?;
    if regex.is_match("") {
        return Err("正则表达式不能匹配空字符串".into());
    }
    Ok(regex)
}

pub fn compile_highlight_rules(rules: &[HighlightRule]) -> CompiledHighlightSet {
    let mut compiled = Vec::new();
    for rule in rules
        .iter()
        .filter(|r| r.enabled)
        .take(store::MAX_HIGHLIGHT_RULES)
    {
        if let Ok(regex) = validate_highlight_regex(&rule.pattern) {
            compiled.push(CompiledRule {
                tone: rule.tone,
                regex,
            });
        }
    }
    CompiledHighlightSet { rules: compiled }
}

/// 单个字符在行字符串中的 UTF-8 字节区间与终端列区间。
#[derive(Clone, Copy, Debug)]
pub struct CharByteSpan {
    pub byte_start: usize,
    pub byte_end: usize,
    pub col_start: usize,
    pub col_end: usize,
}

impl CompiledHighlightSet {
    /// 按规则优先级把匹配到的 `[col_start..col_end)` 填入 `out_row`，已着色的单元格不覆盖。
    pub fn match_line(
        &self,
        line_text: &str,
        spans: &[CharByteSpan],
        out_row: &mut [Option<HighlightTone>],
    ) {
        if self.rules.is_empty() || line_text.is_empty() || spans.is_empty() || out_row.is_empty() {
            return;
        }
        let cols = out_row.len();
        for rule in &self.rules {
            for m in rule.regex.find_iter(line_text) {
                let (m_start, m_end) = (m.start(), m.end());
                if m_start >= m_end {
                    continue;
                }
                let first = spans.partition_point(|s| s.byte_end <= m_start);
                for span in &spans[first..] {
                    if span.byte_start >= m_end {
                        break;
                    }
                    let c0 = span.col_start.min(cols);
                    let c1 = span.col_end.min(cols);
                    if c0 < c1 {
                        for slot in &mut out_row[c0..c1] {
                            if slot.is_none() {
                                *slot = Some(rule.tone);
                            }
                        }
                    }
                }
            }
        }
    }
}

fn is_dark_bg(rgb: u32) -> bool {
    let r = ((rgb >> 16) & 0xff) as f32;
    let g = ((rgb >> 8) & 0xff) as f32;
    let b = (rgb & 0xff) as f32;
    (0.299 * r + 0.587 * g + 0.114 * b) < 128.0
}

fn blend_hex(bg: u32, fg: u32, fg_pct: u32) -> u32 {
    let inv = 100 - fg_pct;
    let ch = |shift: u32| {
        let b = (bg >> shift) & 0xff;
        let f = (fg >> shift) & 0xff;
        ((b * inv + f * fg_pct) / 100).min(255)
    };
    (ch(16) << 16) | (ch(8) << 8) | ch(0)
}

/// 根据终端背景明暗返回 `(前景 HEX, 柔和徽标背景 HEX, 是否加下划线)`。
pub fn tone_colors(p: &Palette, tone: HighlightTone) -> (u32, u32, bool) {
    let dark = is_dark_bg(p.term_bg);
    match (tone, dark) {
        (HighlightTone::Error, true) => (0xff8a96, blend_hex(p.term_bg, 0xe5484d, 22), false),
        (HighlightTone::Error, false) => (0xb4232c, blend_hex(p.term_bg, 0xe5484d, 14), false),
        (HighlightTone::Warn, true) => (0xffca6b, blend_hex(p.term_bg, 0xf5a524, 20), false),
        (HighlightTone::Warn, false) => (0x9a5b00, blend_hex(p.term_bg, 0xf5a524, 16), false),
        (HighlightTone::Ok, true) => (0x5ce0a8, blend_hex(p.term_bg, 0x1fbf84, 19), false),
        (HighlightTone::Ok, false) => (0x0c744f, blend_hex(p.term_bg, 0x1fbf84, 14), false),
        (HighlightTone::Info, true) => (0x7cb7ff, blend_hex(p.term_bg, 0x3b82f6, 17), true),
        (HighlightTone::Info, false) => (0x1d5fd6, blend_hex(p.term_bg, 0x3b82f6, 12), true),
    }
}

// ─────────────────────────────────────────────────────────────────────────────
// 2. 本地 Ghost Text 历史存储与双重密码/敏感词防漏护栏
// ─────────────────────────────────────────────────────────────────────────────

pub const MAX_HISTORY: usize = 1000;

const DEFAULT_SEED_COMMANDS: &[&str] = &[
    "journalctl -u nginx -n 100 --no-pager",
    "journalctl -f -n 50",
    "systemctl status nginx",
    "systemctl restart nginx",
    "tail -f /var/log/nginx/error.log",
    "tail -n 200 /var/log/syslog",
    "docker ps --format \"table {{.Names}}\\t{{.Status}}\\t{{.Ports}}\"",
    "docker logs -f --tail 100 app",
    "docker compose ps",
    "ss -tulpn",
    "netstat -tulpn",
    "df -hT",
    "du -sh * | sort -hr | head -n 20",
    "free -h",
    "ls -lah",
    "htop",
    "nvidia-smi",
    "ip -brief addr",
];

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
struct HistoryFile {
    entries: Vec<String>,
}

struct HistoryState {
    path: PathBuf,
    entries: Vec<String>,
}

impl HistoryState {
    fn load(path: PathBuf) -> Self {
        let safe_meta = fs::symlink_metadata(&path);
        let is_regular = safe_meta
            .as_ref()
            .is_ok_and(|m| m.file_type().is_file() && !m.file_type().is_symlink());
        let entries = if let Err(err) = safe_meta
            && err.kind() == std::io::ErrorKind::NotFound
        {
            DEFAULT_SEED_COMMANDS
                .iter()
                .map(|s| (*s).to_string())
                .collect()
        } else if is_regular {
            match fs::read(&path) {
                Ok(bytes) => serde_json::from_slice::<HistoryFile>(&bytes)
                    .map(|h| {
                        h.entries
                            .into_iter()
                            .filter(|e| !e.trim().is_empty() && !is_sensitive_command(e))
                            .take(MAX_HISTORY)
                            .collect()
                    })
                    .unwrap_or_default(),
                Err(_) => Vec::new(),
            }
        } else {
            Vec::new()
        };
        Self { path, entries }
    }

    fn save(&self) -> Result<()> {
        let bytes = serde_json::to_vec_pretty(&HistoryFile {
            entries: self.entries.clone(),
        })?;
        store::write_atomic(&self.path, &bytes)
    }
}

fn history_store() -> &'static Mutex<HistoryState> {
    static STORE: OnceLock<Mutex<HistoryState>> = OnceLock::new();
    let expected = store::data_dir().join("history.json");
    let mutex = STORE.get_or_init(|| Mutex::new(HistoryState::load(expected.clone())));
    let mut guard = mutex.lock().unwrap_or_else(|e| e.into_inner());
    if guard.path != expected {
        *guard = HistoryState::load(expected);
    }
    drop(guard);
    mutex
}

pub fn history_len() -> usize {
    history_store()
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .entries
        .len()
}

pub fn clear_history() -> Result<()> {
    let mutex = history_store();
    let mut guard = mutex.lock().unwrap_or_else(|e| e.into_inner());
    guard.entries.clear();
    guard.save()
}

pub fn record_echoed_command(raw: &str) -> bool {
    let cmd = raw.trim();
    if is_sensitive_command(cmd) {
        return false;
    }
    let mutex = history_store();
    let mut guard = mutex.lock().unwrap_or_else(|e| e.into_inner());
    if guard.entries.first().is_some_and(|first| first == cmd) {
        return true;
    }
    guard.entries.retain(|e| e != cmd);
    guard.entries.insert(0, cmd.to_string());
    if guard.entries.len() > MAX_HISTORY {
        guard.entries.truncate(MAX_HISTORY);
    }
    let _ = guard.save();
    true
}

pub fn suggest_for_prefix(typed: &str) -> Option<String> {
    if typed.chars().count() < 2 || is_sensitive_command(typed) {
        return None;
    }
    let mutex = history_store();
    let guard = mutex.lock().unwrap_or_else(|e| e.into_inner());
    guard.entries.iter().find_map(|entry| {
        (entry.len() > typed.len() && entry.starts_with(typed))
            .then(|| entry[typed.len()..].to_string())
    })
}

/// `Alt+→` 采纳下一词：包含前导空白 + 下一个连续非空白词段。
pub fn next_word_prefix(suffix: &str) -> &str {
    let mut seen_word = false;
    for (idx, ch) in suffix.char_indices() {
        if ch.is_whitespace() {
            if seen_word {
                return &suffix[..idx];
            }
        } else {
            seen_word = true;
        }
    }
    suffix
}

/// 第一道护栏：识别无回显认证/密码/动态码提示符，拒绝学习与补全。
pub fn is_auth_prompt_prefix(prefix: &str) -> bool {
    let low = prefix.to_ascii_lowercase();
    const ASCII_HINTS: &[&str] = &[
        "password",
        "passwd",
        "passphrase",
        "pass:",
        "pass ",
        "passcode",
        "verification code",
        "one-time",
        "authenticator",
        "credential",
        "api key",
        "api-key",
        "otp",
        "totp",
        "2fa",
        "mfa",
        "secret",
        "token",
        "pin:",
        "pin ",
        "[sudo]",
        "login:",
        "username:",
        "auth code",
    ];
    if ASCII_HINTS.iter().any(|h| low.contains(h)) {
        return true;
    }
    [
        "密码",
        "口令",
        "验证码",
        "动态码",
        "动态口令",
        "一次性口令",
        "二次验证",
        "两步验证",
        "令牌",
        "私钥密码",
    ]
    .iter()
    .any(|h| prefix.contains(h))
}

/// 将屏幕逻辑行拆分为 `(提示符前缀, 用户命令行)`；非 Shell 提示符或认证提示行返回 `None`。
pub fn split_shell_prompt_line(line: &str) -> Option<(&str, &str)> {
    let mut chars = line.char_indices().peekable();
    let mut count = 0usize;
    let mut found_delim: Option<usize> = None;
    let mut plain_gt: Option<usize> = None;

    while let Some((idx, ch)) = chars.next() {
        if count >= 96 {
            break;
        }
        // 在提示符里碰到引号就说明已经进入命令行参数了，不再向后匹配分隔符。
        if matches!(ch, '"' | '\'') {
            break;
        }
        let next = chars.peek().copied();
        if matches!(ch, '$' | '#' | '%' | '❯' | '➜')
            && next.is_some_and(|(_, nc)| nc == ' ')
        {
            let prefix = &line[..idx + ch.len_utf8()];
            // 避免把行内变量 `$ ` 或单独注释当成错误前缀；需要提示符前缀不是空引号且不含控制符。
            if !is_auth_prompt_prefix(prefix) {
                found_delim = Some(idx + ch.len_utf8() + 1);
                break;
            }
            return None;
        }
        if ch == '>' && plain_gt.is_none() && count < 64 {
            let prefix = &line[..idx];
            let is_win_prompt = prefix.starts_with("PS ")
                || (prefix.len() >= 3
                    && prefix.as_bytes()[0].is_ascii_alphabetic()
                    && prefix.as_bytes()[1] == b':'
                    && matches!(prefix.as_bytes()[2], b'\\' | b'/'));
            if is_win_prompt {
                if is_auth_prompt_prefix(prefix) {
                    return None;
                }
                let after = idx + 1;
                let rest = if next.is_some_and(|(_, nc)| nc == ' ') {
                    after + 1
                } else {
                    after
                };
                found_delim = Some(rest);
                break;
            }
            if next.is_some_and(|(_, nc)| nc == ' ')
                && count < 48
                && !prefix.trim_end().ends_with([':', '?'])
                && !prefix.contains(char::is_whitespace)
            {
                plain_gt = Some(idx + 2);
            }
        }
        count += 1;
    }

    let cmd_start = found_delim.or(plain_gt)?;
    let prefix = &line[..cmd_start];
    if is_auth_prompt_prefix(prefix) {
        return None;
    }
    Some((prefix, &line[cmd_start..]))
}

/// 第二道护栏：过滤包含密码、密钥、Token 或凭据环境变量赋值的命令。
pub fn is_sensitive_command(raw: &str) -> bool {
    let cmd = raw.trim();
    if cmd.chars().count() < 2 || cmd.len() > 512 || cmd.chars().any(char::is_control) {
        return true;
    }
    let low = cmd.to_ascii_lowercase();
    if low.contains("-----begin")
        || low.contains("bearer ")
        || low.contains("authorization:")
        || low.contains("x-api-key:")
        || low.contains("private-token:")
        || low.contains("cookie:")
        || low.contains("--password")
        || low.contains("--http-password")
        || low.contains("--ftp-password")
        || low.contains("--proxy-password")
        || low.contains("--passwd")
        || low.contains("--passphrase")
        || low.contains("--token")
        || low.contains("--secret")
        || low.contains("--api-key")
        || low.contains("--apikey")
        || low.contains("--access-key")
        || low.contains("--private-key")
        || low.contains("--proxy-user")
        || low.contains("sshpass")
        || low.contains("chpasswd")
        || low.contains("openssl passwd")
        || low.contains("pgpassword=")
        || low.contains("mysql_pwd=")
        || low.contains("rediscli_auth=")
        || low.contains("identified by")
    {
        return true;
    }
    // 检查命令中全部 `://userinfo@` URL 凭据（含单令牌形式如 `https://ghp_xxx@github.com/...`）。
    let mut search_from = 0usize;
    while let Some(rel) = low[search_from..].find("://") {
        let after_start = search_from + rel + 3;
        let after = &low[after_start..];
        let end = after
            .find(|c: char| c == '/' || c.is_whitespace() || matches!(c, '"' | '\'' | ';' | '|' | '&'))
            .unwrap_or(after.len());
        let authority = &after[..end];
        if let Some((userinfo, _)) = authority.split_once('@')
            && !userinfo.is_empty()
        {
            return true;
        }
        search_from = after_start;
    }
    // 按完整子命令段拆分（含 &&、||、|、;、子 Shell 括号与反引号），穿透 sudo/env/nohup/docker exec 等包装器检查敏感参数。
    let normalized_sep = cmd
        .replace("&&", "\n")
        .replace("||", "\n")
        .replace(['|', ';', '(', ')', '`'], "\n");
    for segment in normalized_sep.lines() {
        let tokens: Vec<&str> = segment.split_whitespace().collect();
        if tokens.is_empty() {
            continue;
        }
        let mut has_sudo = false;
        let mut has_redis = false;
        let mut has_curl = false;
        let mut has_mysql = false;
        let mut has_container_cli = false;
        let mut has_login_subcmd = false;
        let mut has_htpasswd = false;
        for (idx, tok) in tokens.iter().enumerate() {
            let unquoted = tok.trim_matches(|c| matches!(c, '"' | '\''));
            let t_low = unquoted.to_ascii_lowercase();
            let bin = t_low.rsplit(['/', '\\']).next().unwrap_or(&t_low);
            if bin == "sudo" {
                has_sudo = true;
            } else if bin.contains("redis") {
                has_redis = true;
            } else if bin == "curl" {
                has_curl = true;
            } else if matches!(bin, "mysql" | "mariadb" | "mysqldump")
                || bin.starts_with("mysql")
                || bin.starts_with("mariadb")
            {
                has_mysql = true;
            } else if matches!(bin, "docker" | "podman") {
                has_container_cli = true;
            } else if has_container_cli && bin == "login" {
                has_login_subcmd = true;
            } else if bin == "htpasswd" {
                has_htpasswd = true;
            }
            if has_sudo && (t_low == "-s" || t_low == "-ks" || t_low == "-sk") {
                return true;
            }
            if has_redis && (t_low == "-a" || (t_low.starts_with("-a") && t_low.len() > 2)) {
                return true;
            }
            if has_container_cli
                && has_login_subcmd
                && (unquoted == "-p" || (unquoted.starts_with("-p") && unquoted.len() > 2))
            {
                return true;
            }
            if has_htpasswd
                && unquoted.starts_with('-')
                && !unquoted.starts_with("--")
                && unquoted.chars().skip(1).any(|c| c == 'b')
            {
                return true;
            }
            if has_curl
                && (t_low == "-u"
                    || t_low == "--user"
                    || (t_low.starts_with("-u") && t_low.len() > 2 && !t_low.starts_with("-ul"))
                    || (unquoted.starts_with("-U") && unquoted.len() > 2)
                    || (unquoted.starts_with('-')
                        && !unquoted.starts_with("--")
                        && !unquoted.starts_with("-ul")
                        && unquoted.chars().skip(1).all(|c| c.is_ascii_alphabetic())
                        && unquoted.chars().skip(1).any(|c| c == 'u')))
            {
                return true;
            }
            if has_mysql && t_low.starts_with("-p") && t_low.len() > 2 && !unquoted.starts_with("-P")
            {
                // `mysqldump -pPass` / `mysql -u root -pSecret`；排除 `-P3306`（大写 P 端口）。
                return true;
            }
            // 处理空格分隔的 `$env:PASS = "secret"` 与紧凑 `NAME=VALUE` / `export "API_KEY=..."`
            let mut candidate_lhs: Option<&str> = None;
            if unquoted == "=" && idx > 0 && idx + 1 < tokens.len() {
                candidate_lhs = Some(tokens[idx - 1].trim_matches(|c| matches!(c, '"' | '\'')));
            } else if let Some((lhs, rhs)) = unquoted.split_once('=')
                && !rhs.trim_matches(|c| matches!(c, '"' | '\'')).is_empty()
            {
                candidate_lhs = Some(lhs);
            }
            if let Some(lhs) = candidate_lhs {
                let low_lhs = lhs.to_ascii_lowercase();
                let stripped = low_lhs.strip_prefix("$env:").unwrap_or(&low_lhs);
                let name = stripped.to_ascii_uppercase();
                const SENSITIVE_VAR_PARTS: &[&str] = &[
                    "PASS",
                    "PWD",
                    "SECRET",
                    "TOKEN",
                    "API_KEY",
                    "APIKEY",
                    "ACCESS_KEY",
                    "PRIVATE_KEY",
                    "CRED",
                    "COOKIE",
                    "JWT",
                ];
                let is_pw_var = name == "PW" || name.ends_with("_PW") || name.ends_with("-PW");
                if !name.is_empty()
                    && name != "OLDPWD"
                    && (is_pw_var || SENSITIVE_VAR_PARTS.iter().any(|part| name.contains(part)))
                    && name
                        .chars()
                        .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-')
                {
                    return true;
                }
            }
        }
    }
    false
}

fn row_has_wrapline<T>(term: &Term<T>, line_idx: i32) -> bool {
    let grid = term.grid();
    let cols = grid.columns();
    if cols == 0 {
        return false;
    }
    grid[Line(line_idx)][Column(cols - 1)]
        .flags
        .contains(Flags::WRAPLINE)
}

fn append_grid_row<T>(term: &Term<T>, line_idx: i32, end_col: usize, out: &mut String) {
    let grid = term.grid();
    let cols = grid.columns();
    let limit = end_col.min(cols);
    let cells = &grid[Line(line_idx)];
    for col in 0..limit {
        let cell = &cells[Column(col)];
        if cell
            .flags
            .intersects(Flags::WIDE_CHAR_SPACER | Flags::LEADING_WIDE_CHAR_SPACER)
        {
            continue;
        }
        if cell.flags.contains(Flags::HIDDEN) || matches!(cell.c, '\0' | '\t') {
            out.push(' ');
        } else {
            out.push(cell.c);
        }
    }
}

/// 仅在按 Enter 时从终端网格已回显的光标逻辑行提取命令（绝不记录按键流或 stty -echo 密码输入）。
pub fn extract_echoed_command_for_history<T>(term: &Term<T>) -> Option<String> {
    let mode = term.mode();
    if mode.contains(TermMode::ALT_SCREEN)
        || mode.intersects(TermMode::MOUSE_MODE)
        || !mode.contains(TermMode::SHOW_CURSOR)
    {
        return None;
    }
    let grid = term.grid();
    let cols = grid.columns();
    let cur = grid.cursor.point.line.0;
    let top = term.topmost_line().0;
    let bottom = term.bottommost_line().0;

    let mut start = cur;
    for _ in 0..3 {
        if start > top && row_has_wrapline(term, start - 1) {
            start -= 1;
        } else {
            break;
        }
    }
    let mut end = cur;
    for _ in 0..3 {
        if end < bottom && row_has_wrapline(term, end) {
            end += 1;
        } else {
            break;
        }
    }

    let mut logical = String::new();
    for line_idx in start..=end {
        append_grid_row(term, line_idx, cols, &mut logical);
    }
    let (_, cmd_part) = split_shell_prompt_line(&logical)?;
    let cmd = cmd_part.trim();
    (!is_sensitive_command(cmd)).then(|| cmd.to_string())
}

/// 计算当前光标处的 Ghost Text 灰色补全后缀。仅在光标严格位于命令行末尾且右侧全为空白时返回。
pub fn compute_ghost_suffix<T>(term: &Term<T>) -> Option<String> {
    let mode = term.mode();
    if mode.contains(TermMode::ALT_SCREEN)
        || mode.intersects(TermMode::MOUSE_MODE)
        || !mode.contains(TermMode::SHOW_CURSOR)
    {
        return None;
    }
    let grid = term.grid();
    if grid.display_offset() != 0 {
        return None;
    }
    let cols = grid.columns();
    let rows = grid.screen_lines() as i32;
    let cur = grid.cursor.point;
    if cur.line.0 < 0 || cur.line.0 >= rows || cols == 0 {
        return None;
    }
    // 光标所在行若向下一行折行，说明光标后面还有内容，不显示补全。
    if row_has_wrapline(term, cur.line.0) {
        return None;
    }
    // 光标右侧必须全为空白。
    let cur_row = &grid[cur.line];
    for col in cur.column.0..cols {
        let cell = &cur_row[Column(col)];
        if !cell.flags.contains(Flags::HIDDEN) && !matches!(cell.c, ' ' | '\t' | '\0') {
            return None;
        }
    }
    let top = term.topmost_line().0;
    let mut start = cur.line.0;
    for _ in 0..3 {
        if start > top && row_has_wrapline(term, start - 1) {
            start -= 1;
        } else {
            break;
        }
    }
    let mut logical = String::new();
    for line_idx in start..cur.line.0 {
        append_grid_row(term, line_idx, cols, &mut logical);
    }
    append_grid_row(term, cur.line.0, cur.column.0, &mut logical);
    let (_, typed) = split_shell_prompt_line(&logical)?;
    suggest_for_prefix(typed)
}

// ─────────────────────────────────────────────────────────────────────────────
// 3. 流式去 ANSI / 时间戳异步会话日志落盘与 50 MiB 轮转
// ─────────────────────────────────────────────────────────────────────────────

pub const MAX_LOG_FILE_BYTES: u64 = 50 * 1024 * 1024;
const MAX_LOG_LINE_BYTES: usize = 16 * 1024;
const LOG_CHANNEL_CAP: usize = 512;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum AnsiState {
    Ground,
    Esc,
    EscIntermediate,
    Csi,
    Osc,
    OscEsc,
    StString,
    StStringEsc,
}

/// 字节级 7-bit ANSI/CSI/OSC/DCS 剥离器，内置流式 UTF-8 缓冲，确保中文 `0x80..=0x9f` 续字节绝不损坏。
pub struct AnsiLogStripper {
    state: AnsiState,
    csi_buf: Vec<u8>,
    esc_len: usize,
    utf8_pending: Vec<u8>,
    line_buf: String,
    cr_pending: bool,
    in_alt_screen: bool,
    alt_initialized: bool,
}

impl Default for AnsiLogStripper {
    fn default() -> Self {
        Self::new()
    }
}

impl AnsiLogStripper {
    pub fn new() -> Self {
        Self {
            state: AnsiState::Ground,
            csi_buf: Vec::with_capacity(32),
            esc_len: 0,
            utf8_pending: Vec::with_capacity(4),
            line_buf: String::with_capacity(256),
            cr_pending: false,
            in_alt_screen: false,
            alt_initialized: false,
        }
    }

    /// 喂入一段原始输出字节，返回格式化好的带时间戳日志文本。
    pub fn feed(&mut self, bytes: &[u8], initial_alt: bool, timestamp: &str) -> String {
        if !self.alt_initialized {
            self.in_alt_screen = initial_alt;
            self.alt_initialized = true;
        }
        let mut out = String::new();
        let mut ground = Vec::new();
        for &b in bytes {
            match self.state {
                AnsiState::Ground => {
                    if b == 0x1b {
                        self.flush_ground(&mut ground, timestamp, &mut out);
                        self.state = AnsiState::Esc;
                    } else {
                        ground.push(b);
                    }
                }
                AnsiState::Esc => match b {
                    b'[' => {
                        self.csi_buf.clear();
                        self.esc_len = 0;
                        self.state = AnsiState::Csi;
                    }
                    b']' => {
                        self.esc_len = 0;
                        self.state = AnsiState::Osc;
                    }
                    b'P' | b'^' | b'_' | b'X' => {
                        self.esc_len = 0;
                        self.state = AnsiState::StString;
                    }
                    0x20..=0x2f => self.state = AnsiState::EscIntermediate,
                    _ => self.state = AnsiState::Ground,
                },
                AnsiState::EscIntermediate => {
                    if matches!(b, 0x18 | 0x1a) {
                        self.state = AnsiState::Ground;
                    } else if !(0x20..=0x2f).contains(&b) {
                        self.state = AnsiState::Ground;
                    }
                }
                AnsiState::Csi => {
                    self.esc_len = self.esc_len.saturating_add(1);
                    if matches!(b, 0x18 | 0x1a) || self.esc_len > 256 {
                        self.csi_buf.clear();
                        self.esc_len = 0;
                        self.state = AnsiState::Ground;
                    } else if (0x40..=0x7e).contains(&b) {
                        self.handle_csi(b);
                        self.csi_buf.clear();
                        self.esc_len = 0;
                        self.state = AnsiState::Ground;
                    } else if self.csi_buf.len() < 128 {
                        self.csi_buf.push(b);
                    }
                }
                AnsiState::Osc => {
                    self.esc_len = self.esc_len.saturating_add(1);
                    if self.esc_len > 4096 {
                        self.esc_len = 0;
                        self.state = AnsiState::Ground;
                    } else {
                        match b {
                            0x07 | 0x18 | 0x1a => {
                                self.esc_len = 0;
                                self.state = AnsiState::Ground;
                            }
                            0x1b => self.state = AnsiState::OscEsc,
                            _ => {}
                        }
                    }
                }
                AnsiState::OscEsc => match b {
                    b'\\' | 0x18 | 0x1a => {
                        self.esc_len = 0;
                        self.state = AnsiState::Ground;
                    }
                    b'[' => {
                        self.csi_buf.clear();
                        self.esc_len = 0;
                        self.state = AnsiState::Csi;
                    }
                    b']' => {
                        self.esc_len = 0;
                        self.state = AnsiState::Osc;
                    }
                    0x1b => {}
                    _ => {
                        self.esc_len = 0;
                        self.state = AnsiState::Ground;
                    }
                },
                AnsiState::StString => {
                    self.esc_len = self.esc_len.saturating_add(1);
                    if self.esc_len > 4096 {
                        self.esc_len = 0;
                        self.state = AnsiState::Ground;
                    } else {
                        match b {
                            0x18 | 0x1a => {
                                self.esc_len = 0;
                                self.state = AnsiState::Ground;
                            }
                            0x1b => self.state = AnsiState::StStringEsc,
                            _ => {}
                        }
                    }
                }
                AnsiState::StStringEsc => match b {
                    b'\\' | 0x18 | 0x1a => {
                        self.esc_len = 0;
                        self.state = AnsiState::Ground;
                    }
                    b'[' => {
                        self.csi_buf.clear();
                        self.esc_len = 0;
                        self.state = AnsiState::Csi;
                    }
                    b']' => {
                        self.esc_len = 0;
                        self.state = AnsiState::Osc;
                    }
                    0x1b => {}
                    _ => {
                        self.esc_len = 0;
                        self.state = AnsiState::Ground;
                    }
                },
            }
        }
        self.flush_ground(&mut ground, timestamp, &mut out);
        out
    }

    pub fn finish(&mut self, timestamp: &str) -> String {
        let mut out = String::new();
        self.utf8_pending.clear();
        if !self.line_buf.is_empty() && !self.in_alt_screen {
            self.emit_line(timestamp, &mut out);
        } else {
            self.line_buf.clear();
        }
        out
    }

    fn handle_csi(&mut self, final_byte: u8) {
        if let Some(params) = self.csi_buf.strip_prefix(b"?")
            && matches!(final_byte, b'h' | b'l')
        {
            let entering = final_byte == b'h';
            let text = std::str::from_utf8(params).unwrap_or("");
            for part in text.split(';') {
                if matches!(part, "1049" | "1047" | "47") {
                    if entering && !self.in_alt_screen {
                        self.line_buf.clear();
                        self.cr_pending = false;
                    }
                    self.in_alt_screen = entering;
                }
            }
            return;
        }
        if final_byte == b'K' && !self.in_alt_screen {
            let p = std::str::from_utf8(&self.csi_buf).unwrap_or("");
            if p == "2" {
                self.line_buf.clear();
                self.cr_pending = false;
            } else if p.is_empty() || p == "0" {
                if self.cr_pending {
                    self.line_buf.clear();
                    self.cr_pending = false;
                }
            }
        }
    }

    fn flush_ground(&mut self, ground: &mut Vec<u8>, timestamp: &str, out: &mut String) {
        if ground.is_empty() {
            return;
        }
        if self.in_alt_screen {
            ground.clear();
            self.utf8_pending.clear();
            return;
        }
        let mut combined = Vec::with_capacity(self.utf8_pending.len() + ground.len());
        combined.extend_from_slice(&self.utf8_pending);
        combined.extend_from_slice(ground);
        ground.clear();
        self.utf8_pending.clear();

        let mut rest = combined.as_slice();
        while !rest.is_empty() {
            match std::str::from_utf8(rest) {
                Ok(valid) => {
                    self.consume_str(valid, timestamp, out);
                    break;
                }
                Err(err) => {
                    let valid_up_to = err.valid_up_to();
                    if valid_up_to > 0
                        && let Ok(valid) = std::str::from_utf8(&rest[..valid_up_to])
                    {
                        self.consume_str(valid, timestamp, out);
                    }
                    if let Some(bad_len) = err.error_len() {
                        self.consume_char('\u{fffd}', timestamp, out);
                        rest = &rest[valid_up_to + bad_len..];
                    } else {
                        self.utf8_pending.extend_from_slice(&rest[valid_up_to..]);
                        break;
                    }
                }
            }
        }
    }

    fn consume_str(&mut self, s: &str, timestamp: &str, out: &mut String) {
        for ch in s.chars() {
            self.consume_char(ch, timestamp, out);
        }
    }

    fn consume_char(&mut self, ch: char, timestamp: &str, out: &mut String) {
        match ch {
            '\n' => {
                self.cr_pending = false;
                self.emit_line(timestamp, out);
            }
            '\r' => {
                self.cr_pending = true;
            }
            '\x08' => {
                if self.cr_pending {
                    self.line_buf.clear();
                    self.cr_pending = false;
                } else {
                    self.line_buf.pop();
                }
            }
            '\t' => {
                if self.cr_pending {
                    self.line_buf.clear();
                    self.cr_pending = false;
                }
                if self.line_buf.len() < MAX_LOG_LINE_BYTES {
                    self.line_buf.push('\t');
                }
            }
            c if c.is_control() => {}
            c => {
                if self.cr_pending {
                    self.line_buf.clear();
                    self.cr_pending = false;
                }
                if self.line_buf.len() + c.len_utf8() > MAX_LOG_LINE_BYTES {
                    self.emit_line(timestamp, out);
                }
                self.line_buf.push(c);
            }
        }
    }

    fn emit_line(&mut self, timestamp: &str, out: &mut String) {
        out.push('[');
        out.push_str(timestamp);
        out.push_str("] ");
        out.push_str(&self.line_buf);
        out.push('\n');
        self.line_buf.clear();
    }
}

fn now_timestamp_parts() -> (String, String, String) {
    let now = jiff::Timestamp::now().to_zoned_datetime(jiff::tz::TimeZone::system());
    (
        format!("{:04}-{:02}", now.year(), now.month()),
        format!(
            "{:04}{:02}{:02}_{:02}{:02}{:02}",
            now.year(),
            now.month(),
            now.day(),
            now.hour(),
            now.minute(),
            now.second()
        ),
        format!(
            "{:04}-{:02}-{:02} {:02}:{:02}:{:02}",
            now.year(),
            now.month(),
            now.day(),
            now.hour(),
            now.minute(),
            now.second()
        ),
    )
}

pub fn sanitize_log_stem(raw: &str) -> String {
    let mut stem: String = raw
        .trim()
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.') {
                c
            } else {
                '_'
            }
        })
        .collect();
    while stem.starts_with('.') {
        stem.remove(0);
    }
    stem = stem.trim_matches('_').to_string();
    if stem.len() > 48 {
        stem.truncate(stem.floor_char_boundary(48));
    }
    if stem.is_empty() {
        return "session".into();
    }
    let upper = stem.to_ascii_uppercase();
    let base = upper.split('.').next().unwrap_or(&upper);
    let reserved = matches!(
        base,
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
    if reserved {
        format!("vt_{stem}")
    } else {
        stem
    }
}

fn ensure_safe_dir(dir: &Path, _chmod_existing: bool) -> Result<()> {
    match fs::symlink_metadata(dir) {
        Ok(meta) => {
            if meta.file_type().is_symlink() {
                anyhow::bail!("日志目录不能是符号链接：{}", dir.display());
            }
            if !meta.is_dir() {
                anyhow::bail!("日志路径不是有效目录：{}", dir.display());
            }
            #[cfg(unix)]
            if _chmod_existing {
                use std::os::unix::fs::PermissionsExt as _;
                let _ = fs::set_permissions(dir, fs::Permissions::from_mode(0o700));
            }
        }
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
            for anc in dir.ancestors() {
                if let Ok(meta) = fs::symlink_metadata(anc) {
                    if meta.file_type().is_symlink() {
                        anyhow::bail!("日志目录上级不能是符号链接：{}", anc.display());
                    }
                    if !meta.is_dir() {
                        anyhow::bail!("日志目录上级不是有效目录：{}", anc.display());
                    }
                    break;
                }
            }
            store::create_private_dir(dir)
                .with_context(|| format!("创建日志目录失败：{}", dir.display()))?;
        }
        Err(err) => return Err(err.into()),
    }
    Ok(())
}

fn open_secure_log_file_unique(month_dir: &Path, base_name: &str) -> Result<(PathBuf, File)> {
    for attempt in 0..64u32 {
        let name = if attempt == 0 {
            format!("{base_name}.log")
        } else {
            format!("{base_name}_{attempt}.log")
        };
        let path = month_dir.join(name);
        let mut opts = fs::OpenOptions::new();
        opts.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt as _;
            opts.mode(0o600)
                .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK);
        }
        match opts.open(&path) {
            Ok(file) => {
                let meta = file.metadata()?;
                if !meta.is_file() {
                    anyhow::bail!("日志目标不是普通文件：{}", path.display());
                }
                #[cfg(unix)]
                {
                    use std::os::unix::fs::PermissionsExt as _;
                    let _ = file.set_permissions(fs::Permissions::from_mode(0o600));
                }
                return Ok((path, file));
            }
            Err(err) if err.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(err) => {
                return Err(err)
                    .with_context(|| format!("无法创建日志文件：{}", path.display()));
            }
        }
    }
    anyhow::bail!("同秒日志文件重名次数过多：{}", month_dir.display())
}

enum LogCmd {
    Chunk { bytes: Vec<u8>, initial_alt: bool },
}

#[derive(Clone, Debug)]
pub struct LogSnapshot {
    pub path: PathBuf,
    pub bytes: u64,
    pub elapsed: Duration,
}

pub struct SessionLogger {
    tx: Option<SyncSender<LogCmd>>,
    stop_flag: Arc<AtomicBool>,
    dropped_chunks: Arc<AtomicU64>,
    worker: Option<JoinHandle<()>>,
    written_bytes: Arc<AtomicU64>,
    current_path: Arc<Mutex<PathBuf>>,
    started_at: Instant,
}

impl SessionLogger {
    pub fn start(base_dir: &Path, stem: &str, sid: usize) -> Result<Self> {
        Self::start_with_limit(base_dir, stem, sid, MAX_LOG_FILE_BYTES)
    }

    pub fn start_with_limit(
        base_dir: &Path,
        stem: &str,
        sid: usize,
        max_file_bytes: u64,
    ) -> Result<Self> {
        // 对用户指定的既有顶层目录不强行 chmod 0700，仅保证非符号链接与普通目录；新建目录及月份子目录统一 0700。
        ensure_safe_dir(base_dir, false)?;
        let (ym, stamp, _ts) = now_timestamp_parts();
        let month_dir = base_dir.join(ym);
        ensure_safe_dir(&month_dir, true)?;
        let safe_stem = sanitize_log_stem(stem);
        let base_name = format!("{safe_stem}_{stamp}_s{sid}");
        let (first_path, file) = open_secure_log_file_unique(&month_dir, &base_name)?;

        let written_bytes = Arc::new(AtomicU64::new(0));
        let current_path = Arc::new(Mutex::new(first_path));
        let stop_flag = Arc::new(AtomicBool::new(false));
        let dropped_chunks = Arc::new(AtomicU64::new(0));
        let (tx, rx) = mpsc::sync_channel::<LogCmd>(LOG_CHANNEL_CAP);

        let wb = written_bytes.clone();
        let cp = current_path.clone();
        let sf = stop_flag.clone();
        let dc = dropped_chunks.clone();
        let worker = thread::Builder::new()
            .name(format!("vt-log-s{sid}"))
            .spawn(move || {
                let mut stripper = AnsiLogStripper::new();
                let mut writer = BufWriter::with_capacity(16 * 1024, file);
                let mut part = 1u32;
                let mut file_bytes = 0u64;
                let mut last_flush = Instant::now();
                let limit = max_file_bytes.max(1024);

                let write_text = |text: &str,
                                  writer: &mut BufWriter<File>,
                                  part: &mut u32,
                                  file_bytes: &mut u64| {
                    if text.is_empty() {
                        return;
                    }
                    let data = text.as_bytes();
                    if *file_bytes > 0 && file_bytes.saturating_add(data.len() as u64) > limit {
                        let _ = writer.flush();
                        let next_part = *part + 1;
                        let part_stem = format!("{base_name}_part{next_part}");
                        if let Ok((next_path, next_file)) =
                            open_secure_log_file_unique(&month_dir, &part_stem)
                        {
                            *part = next_part;
                            *writer = BufWriter::with_capacity(16 * 1024, next_file);
                            *file_bytes = 0;
                            *cp.lock().unwrap_or_else(|e| e.into_inner()) = next_path;
                        } else {
                            // 轮转建文件失败时不再继续无上限撑大当前卷。
                            return;
                        }
                    }
                    if writer.write_all(data).is_ok() {
                        *file_bytes = file_bytes.saturating_add(data.len() as u64);
                        wb.fetch_add(data.len() as u64, Ordering::Relaxed);
                    }
                };

                loop {
                    match rx.recv_timeout(Duration::from_millis(500)) {
                        Ok(LogCmd::Chunk { bytes, initial_alt }) => {
                            let dropped = dc.swap(0, Ordering::Relaxed);
                            if dropped > 0 {
                                let (_, _, ts) = now_timestamp_parts();
                                let note = format!("[{ts}] [VioletTerm] dropped {dropped} log chunk(s) under backpressure\n");
                                write_text(&note, &mut writer, &mut part, &mut file_bytes);
                            }
                            let (_, _, ts) = now_timestamp_parts();
                            let text = stripper.feed(&bytes, initial_alt, &ts);
                            write_text(&text, &mut writer, &mut part, &mut file_bytes);
                            if last_flush.elapsed() >= Duration::from_millis(500) {
                                let _ = writer.flush();
                                last_flush = Instant::now();
                            }
                        }
                        Err(mpsc::RecvTimeoutError::Timeout) => {
                            if sf.load(Ordering::Relaxed) {
                                break;
                            }
                            let _ = writer.flush();
                            last_flush = Instant::now();
                        }
                        Err(mpsc::RecvTimeoutError::Disconnected) => break,
                    }
                }
                let (_, _, ts) = now_timestamp_parts();
                let tail = stripper.finish(&ts);
                write_text(&tail, &mut writer, &mut part, &mut file_bytes);
                let _ = writer.flush();
            })
            .context("启动会话日志写盘线程失败")?;

        Ok(Self {
            tx: Some(tx),
            stop_flag,
            dropped_chunks,
            worker: Some(worker),
            written_bytes,
            current_path,
            started_at: Instant::now(),
        })
    }

    pub fn write_chunk(&self, bytes: &[u8], initial_alt: bool) {
        if bytes.is_empty() {
            return;
        }
        if let Some(tx) = &self.tx
            && tx
                .try_send(LogCmd::Chunk {
                    bytes: bytes.to_vec(),
                    initial_alt,
                })
                .is_err()
        {
            self.dropped_chunks.fetch_add(1, Ordering::Relaxed);
        }
    }

    pub fn snapshot(&self) -> LogSnapshot {
        LogSnapshot {
            path: self
                .current_path
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .clone(),
            bytes: self.written_bytes.load(Ordering::Relaxed),
            elapsed: self.started_at.elapsed(),
        }
    }

    pub fn stop(mut self) {
        self.shutdown();
    }

    fn shutdown(&mut self) {
        self.stop_flag.store(true, Ordering::Relaxed);
        drop(self.tx.take());
        if let Some(worker) = self.worker.take() {
            let _ = worker.join();
        }
    }
}

impl Drop for SessionLogger {
    fn drop(&mut self) {
        self.shutdown();
    }
}

pub fn format_log_bytes(bytes: u64) -> String {
    if bytes < 1024 {
        format!("{bytes} B")
    } else if bytes < 1024 * 1024 {
        format!("{:.1} KB", bytes as f64 / 1024.0)
    } else {
        format!("{:.1} MB", bytes as f64 / (1024.0 * 1024.0))
    }
}

pub fn format_log_elapsed(d: Duration) -> String {
    let secs = d.as_secs();
    let mins = secs / 60;
    let rem = secs % 60;
    if mins >= 60 {
        format!("{}:{:02}:{:02}", mins / 60, mins % 60, rem)
    } else {
        format!("{mins:02}:{rem:02}")
    }
}

pub fn shorten_display_path(path: &Path) -> String {
    if let Some(home) = std::env::home_dir()
        && let Ok(rel) = path.strip_prefix(&home)
    {
        return format!("~/{}", rel.display());
    }
    path.display().to_string()
}

// ─────────────────────────────────────────────────────────────────────────────
// 4. {{变量名=默认值}} 快捷命令模板解析器
// ─────────────────────────────────────────────────────────────────────────────

pub const MAX_TEMPLATE_VARS: usize = 12;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TemplateVar {
    pub name: String,
    pub default_value: String,
}

fn parse_template_token(inner: &str) -> Option<(String, String)> {
    let trimmed = inner.trim();
    if trimmed.is_empty() || trimmed.chars().any(char::is_control) {
        return None;
    }
    // 放过 Docker / Go 模板字面量（如 {{.ID}}、{{ .Names }}），绝不误当交互变量。
    if trimmed.starts_with('.') && !trimmed.contains('=') {
        return None;
    }
    let (raw_name, raw_default) = match trimmed.split_once('=') {
        Some((n, d)) => (n.trim(), d.trim()),
        None => (trimmed, ""),
    };
    if raw_name.is_empty() || raw_name.chars().count() > 36 {
        return None;
    }
    Some((raw_name.to_string(), raw_default.to_string()))
}

pub fn parse_template_vars(cmd: &str) -> Vec<TemplateVar> {
    let mut vars = Vec::new();
    let mut seen = HashSet::new();
    let mut rest = cmd;
    while let Some(open) = rest.find("{{") {
        let after_open = &rest[open + 2..];
        let Some(close) = after_open.find("}}") else {
            break;
        };
        let inner = &after_open[..close];
        if let Some((name, default_value)) = parse_template_token(inner)
            && seen.insert(name.clone())
        {
            vars.push(TemplateVar {
                name,
                default_value,
            });
            if vars.len() >= MAX_TEMPLATE_VARS {
                break;
            }
        }
        rest = &after_open[close + 2..];
    }
    vars
}

pub fn render_template_command(cmd: &str, values: &[(String, String)]) -> String {
    let mut out = String::with_capacity(cmd.len() + 32);
    let mut rest = cmd;
    while let Some(open) = rest.find("{{") {
        out.push_str(&rest[..open]);
        let after_open = &rest[open + 2..];
        let Some(close) = after_open.find("}}") else {
            out.push_str(&rest[open..]);
            rest = "";
            break;
        };
        let inner = &after_open[..close];
        if let Some((name, default_value)) = parse_template_token(inner) {
            let chosen = values
                .iter()
                .find(|(k, _)| k == &name)
                .map(|(_, v)| v.as_str())
                .unwrap_or(&default_value);
            out.push_str(&ai::sanitize_terminal_line(chosen));
        } else {
            out.push_str("{{");
            out.push_str(inner);
            out.push_str("}}");
        }
        rest = &after_open[close + 2..];
    }
    out.push_str(rest);
    ai::sanitize_terminal_line(&out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{SystemTime, UNIX_EPOCH};

    fn unique_tmp_dir(tag: &str) -> PathBuf {
        let ns = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        std::env::temp_dir().join(format!("vt-assist-{tag}-{}-{ns}", std::process::id()))
    }

    #[test]
    fn regex_validation_blocks_invalid_long_and_empty_matches() {
        assert!(validate_highlight_regex(r"\bERROR\b").is_ok());
        assert!(validate_highlight_regex("").is_err());
        assert!(validate_highlight_regex("a*").is_err());
        assert!(validate_highlight_regex("(foo|bar)?").is_err());
        assert!(validate_highlight_regex("[unclosed").is_err());
        assert!(validate_highlight_regex(&"a".repeat(MAX_HIGHLIGHT_PATTERN_LEN + 1)).is_err());
        assert!(validate_highlight_regex("foo\nbar").is_err());
        let set = compile_highlight_rules(&store::default_highlight_rules());
        assert_eq!(set.rules.len(), 4);
    }

    #[test]
    fn highlight_match_line_maps_utf8_and_respects_priority() {
        let rules = store::default_highlight_rules();
        let set = compile_highlight_rules(&rules);
        let text = "中文 ERROR 10.24.0.1:8080 OK";
        let mut spans = Vec::new();
        let mut col = 0usize;
        for (byte_start, ch) in text.char_indices() {
            let width = unicode_width::UnicodeWidthChar::width(ch).unwrap_or(1).max(1);
            spans.push(CharByteSpan {
                byte_start,
                byte_end: byte_start + ch.len_utf8(),
                col_start: col,
                col_end: col + width,
            });
            col += width;
        }
        let mut row = vec![None; col];
        set.match_line(text, &spans, &mut row);
        // "中文 " 占 2+2+1=5 列，ERROR 从第 5 列开始
        assert_eq!(row[0], None);
        assert_eq!(row[5], Some(HighlightTone::Error));
        assert_eq!(row[9], Some(HighlightTone::Error));
        // IPv4 在第 11 列
        assert_eq!(row[11], Some(HighlightTone::Info));
    }

    #[test]
    fn dual_password_and_secret_guards_block_leaks() {
        assert_eq!(
            split_shell_prompt_line("ops@api-gw:~$ journalctl -u nginx"),
            Some(("ops@api-gw:~$ ", "journalctl -u nginx"))
        );
        assert_eq!(
            split_shell_prompt_line("root@host:~# tail -f /var/log/syslog"),
            Some(("root@host:~# ", "tail -f /var/log/syslog"))
        );
        assert_eq!(split_shell_prompt_line("[sudo] password for ops: secret123"), None);
        assert_eq!(split_shell_prompt_line("Enter passphrase for key: abcdef"), None);
        assert_eq!(split_shell_prompt_line("请输入动态验证码: 123456"), None);
        assert_eq!(split_shell_prompt_line("PS C:\\Users\\ops> Get-Process"), Some(("PS C:\\Users\\ops> ", "Get-Process")));

        assert_eq!(split_shell_prompt_line("Enter API key> sk-123"), None);
        assert_eq!(split_shell_prompt_line("请输入动态口令: 123456"), None);
        assert!(is_sensitive_command("cd /tmp && mysql -u root -pMySecretPass db"));
        assert!(is_sensitive_command("sudo mysql -u root -pMySecretPass db"));
        assert!(is_sensitive_command("curl -uuser:pass https://example.com"));
        assert!(is_sensitive_command("curl https://a.example.com https://u:p@b.example.com"));
        assert!(is_sensitive_command("git clone https://ghp_xxx@github.com/org/repo"));
        assert!(is_sensitive_command("wget --http-password=secret https://example.com"));
        assert!(is_sensitive_command("redis-cli -asecret ping"));
        assert!(is_sensitive_command("sudo -kS id"));
        assert!(is_sensitive_command("$Env:DB_PW = \"secret\""));
        assert!(is_sensitive_command("export API_KEY=sk-12345"));
        assert!(is_sensitive_command("curl -H 'Authorization: Bearer abc' https://example.com"));
        assert!(is_sensitive_command("mysql -u root -pMySecretPass db"));
        assert!(is_sensitive_command("redis-cli -a hunter2 ping"));
        assert!(is_sensitive_command("psql postgres://ops:pass@db.example.com/app"));
        assert!(is_sensitive_command("echo foo | sudo -S id"));
        assert!(!is_sensitive_command("journalctl -u nginx -n 100"));
        assert!(!is_sensitive_command("docker ps --format \"table {{.ID}}\\t{{.Names}}\""));
        assert!(!is_sensitive_command("cd $OLDPWD"));
    }

    #[test]
    fn ansi_stripper_preserves_utf8_cjk_across_chunk_boundaries_and_skips_alt_screen() {
        let mut s = AnsiLogStripper::new();
        let raw = "\x1b[32m中文日志无乱码\x1b[0m\r\nprogress 10%\rprogress 100%\r\n";
        let bytes = raw.as_bytes();
        // 故意在汉字 3 字节 UTF-8 中间切分（含 0x80..=0x9f 续字节）。
        let mut out = String::new();
        for chunk in bytes.chunks(2) {
            out.push_str(&s.feed(chunk, false, "2026-12-30 12:00:00"));
        }
        assert!(out.contains("[2026-12-30 12:00:00] 中文日志无乱码\n"), "实际：{out:?}");
        assert!(out.contains("progress 100%"), "实际：{out:?}");
        assert!(!out.contains("progress 10%"), "应被 \\r 覆写：{out:?}");
        assert!(!out.contains('\x1b'));

        // ALT_SCREEN 全屏程序重绘噪点自动跳过
        let alt = s.feed(b"\x1b[?1049hVIM_NOISE_1\x1b[?1049lafter\n", false, "2026-12-30 12:00:01");
        assert!(!alt.contains("VIM_NOISE_1"));
        assert!(alt.contains("after"));
        // 未闭合 OSC 遇到 CAN(0x18) 可立即恢复，不吞后续日志
        let recovered = s.feed(b"\x1b]0;unterminated\x18OK_RECOVERED\n", false, "2026-12-30 12:00:02");
        assert!(recovered.contains("OK_RECOVERED"));
    }

    #[test]
    fn session_logger_rotates_and_rejects_symlinks() {
        let root = unique_tmp_dir("logger");
        let _ = fs::remove_dir_all(&root);
        let logger = SessionLogger::start_with_limit(&root, "../prod:api", 7, 1024).unwrap();
        let first_path = logger.snapshot().path;
        for i in 0..80 {
            logger.write_chunk(format!("line-{i:03} 中文测试内容 OK\n").as_bytes(), false);
        }
        logger.stop();
        let month_dir = first_path.parent().unwrap();
        let logs: Vec<_> = fs::read_dir(month_dir)
            .unwrap()
            .filter_map(|e| e.ok())
            .map(|e| e.path())
            .collect();
        assert!(logs.len() >= 2, "超过上限应自动轮转分卷，实际：{logs:?}");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            let mode = fs::metadata(&first_path).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode, 0o600);
            let dir_mode = fs::metadata(&root).unwrap().permissions().mode() & 0o777;
            assert_eq!(dir_mode, 0o700);
        }
        assert_eq!(sanitize_log_stem("CON"), "vt_CON");
        assert_eq!(sanitize_log_stem("..a/b:c*"), "a_b_c");

        #[cfg(unix)]
        {
            let link = root.join("symlink-logs");
            let _ = std::os::unix::fs::symlink(month_dir, &link);
            assert!(SessionLogger::start(&link, "test", 1).is_err());
            assert!(SessionLogger::start(&link.join("nested"), "test", 1).is_err());
        }
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn template_parser_handles_defaults_dedup_docker_literals_and_sanitizes() {
        let cmd = r#"journalctl -u {{服务=nginx}} -n {{行数=100}} --tag={{服务}} --fmt "{{.ID}}" {{extra}}"#;
        let vars = parse_template_vars(cmd);
        assert_eq!(
            vars,
            vec![
                TemplateVar { name: "服务".into(), default_value: "nginx".into() },
                TemplateVar { name: "行数".into(), default_value: "100".into() },
                TemplateVar { name: "extra".into(), default_value: "".into() },
            ]
        );
        let rendered = render_template_command(
            cmd,
            &[
                ("服务".into(), "api-gw\nrm -rf /".into()),
                ("行数".into(), "200".into()),
                ("extra".into(), "\u{202e}ok".into()),
            ],
        );
        assert!(!rendered.contains('\n'));
        assert!(!rendered.contains('\u{202e}'));
        assert!(rendered.contains("{{.ID}}"));
        assert!(rendered.contains("-u api-gw rm -rf /"));
        assert!(rendered.contains("--tag=api-gw rm -rf /"));
        assert!(rendered.contains("-n 200"));
        assert!(parse_template_vars(r#"docker ps --format "table {{.ID}}\t{{.Names}}""#).is_empty());
    }
}
