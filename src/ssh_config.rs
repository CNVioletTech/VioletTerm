//! 解析 OpenSSH 配置文件（~/.ssh/config 这种格式）。
//! 只读取用户自己选的文件及其同目录下的安全 Include 文本配置；
//! 绝不跨目录逃逸、不跟随出界符号链接、不读取私钥或 known_hosts/authorized_keys。

use crate::{
    i18n::{self, Lang},
    store::{Auth, Host, MAX_KEEPALIVE_SECS},
};
use anyhow::{Context as _, Result, bail};
use std::{
    collections::HashSet,
    fs::{self, File},
    io::Read as _,
    path::{Component, Path, PathBuf},
};

/// 配置文件上限：总字节与主文件上限 2 MiB，防止误选大文件撑爆内存。
const MAX_BYTES: u64 = 2 * 1024 * 1024;
/// 单个被 Include 的子文件上限 256 KiB。
const MAX_INCLUDE_FILE_BYTES: u64 = 256 * 1024;
/// Include 最大递归深度。
const MAX_INCLUDE_DEPTH: usize = 4;
/// 单次导入最多展开多少个 Include 子文件。
const MAX_INCLUDE_FILES: usize = 32;
/// 一次最多解析这么多台主机。
pub const MAX_HOSTS: usize = 500;

/// 解析出来的一台候选主机。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ParsedHost {
    pub name: String,
    pub addr: String,
    pub port: u16,
    pub user: String,
    pub auth: Auth,
    /// OpenSSH `ProxyJump` 链（按先后顺序，如 `["jump-a", "ops@jump-b:2222"]`）。
    pub proxy_jump: Vec<String>,
    pub forward_agent: bool,
    pub keepalive_secs: Option<u16>,
    /// 软件里已经有地址、端口、用户名都一样（或名字一样）的主机。
    pub duplicate: bool,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ParseOutcome {
    pub hosts: Vec<ParsedHost>,
    /// 跳过了多少个带通配符（*、?）的规则段。
    pub skipped_wildcards: usize,
    /// 跳过了多少条或多少个不安全/未匹配的 Include 引用。
    pub skipped_includes: usize,
    /// 安全展开了多少个 Include 子文件。
    pub expanded_includes: usize,
    /// 是否因为超过上限而截断。
    pub truncated: bool,
}

/// 从磁盘读取并解析用户选中的 OpenSSH 配置文件（支持安全 Include 展开）。
pub fn load_file(path: &Path, existing: &[Host]) -> Result<ParseOutcome> {
    let meta = fs::metadata(path).with_context(|| match i18n::live() {
        Lang::ZhCn => format!("打不开文件：{}", path.display()),
        Lang::En => format!("Cannot open file: {}", path.display()),
    })?;
    if !meta.is_file() {
        bail!(
            "{}",
            i18n::tr("选中的不是普通文件", "Selected item is not a regular file")
        );
    }
    let file = File::open(path).with_context(|| match i18n::live() {
        Lang::ZhCn => format!("读不了文件：{}", path.display()),
        Lang::En => format!("Cannot read file: {}", path.display()),
    })?;
    let mut bytes = Vec::new();
    file.take(MAX_BYTES + 1)
        .read_to_end(&mut bytes)
        .with_context(|| match i18n::live() {
            Lang::ZhCn => format!("读不了文件：{}", path.display()),
            Lang::En => format!("Cannot read file: {}", path.display()),
        })?;
    if bytes.len() as u64 > MAX_BYTES {
        bail!(
            "{}",
            i18n::tr(
                "文件超过 2 MB，不像 OpenSSH 配置文件",
                "File exceeds 2 MB and does not look like an OpenSSH config file",
            )
        );
    }
    let text = String::from_utf8(bytes).map_err(|_| {
        anyhow::anyhow!(
            "{}",
            i18n::tr(
                "这个文件不是文本配置，请选 OpenSSH 配置文件",
                "This file is not a valid text config. Please select an OpenSSH config file.",
            )
        )
    })?;
    let text_len = text.len() as u64;
    let canon_file = fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
    let root_dir = canon_file
        .parent()
        .map(Path::to_path_buf)
        .unwrap_or_else(|| PathBuf::from("."));
    let home_dir = std::env::home_dir();
    let canon_home_ssh = home_dir
        .as_ref()
        .and_then(|h| fs::canonicalize(h.join(".ssh")).ok());
    let allow_home_ssh = canon_home_ssh
        .as_deref()
        .is_some_and(|ssh_dir| root_dir.starts_with(ssh_dir));
    let mut visited = HashSet::new();
    visited.insert(canon_file);
    let mut include_state = IncludeState {
        root_dir,
        home_dir,
        allow_home_ssh,
        visited,
        included_files: 0,
        total_bytes: text_len,
        expanded_includes: 0,
        skipped_includes: 0,
    };
    Ok(parse_internal(
        &text,
        existing,
        &default_user(),
        Some(&mut include_state),
    ))
}

fn default_user() -> String {
    std::env::var("USER")
        .or_else(|_| std::env::var("USERNAME"))
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "root".into())
}

struct IncludeState {
    root_dir: PathBuf,
    home_dir: Option<PathBuf>,
    allow_home_ssh: bool,
    visited: HashSet<PathBuf>,
    included_files: usize,
    total_bytes: u64,
    expanded_includes: usize,
    skipped_includes: usize,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
enum IdentityChoice {
    #[default]
    Unset,
    /// `IdentityFile none`：明确不用密钥，阻止继续继承后面通配符块里的密钥。
    Disabled,
    Path(String),
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
enum ProxyJumpChoice {
    #[default]
    Unset,
    /// `ProxyJump none`：明确禁用跳板，阻止继承后面通配符块的跳板。
    Disabled,
    Chain(Vec<String>),
}

struct Block {
    patterns: Vec<String>,
    hostname: Option<String>,
    port: Option<u16>,
    user: Option<String>,
    identity_file: IdentityChoice,
    proxy_jump: ProxyJumpChoice,
    forward_agent: Option<bool>,
    keepalive_secs: Option<u16>,
}

impl Block {
    fn new(patterns: Vec<String>) -> Self {
        Self {
            patterns,
            hostname: None,
            port: None,
            user: None,
            identity_file: IdentityChoice::Unset,
            proxy_jump: ProxyJumpChoice::Unset,
            forward_agent: None,
            keepalive_secs: None,
        }
    }

    fn has_any(&self) -> bool {
        self.hostname.is_some()
            || self.port.is_some()
            || self.user.is_some()
            || !matches!(self.identity_file, IdentityChoice::Unset)
            || !matches!(self.proxy_jump, ProxyJumpChoice::Unset)
            || self.forward_agent.is_some()
            || self.keepalive_secs.is_some()
    }
}

struct ParserState {
    blocks: Vec<Block>,
    in_match: bool,
    aliases: Vec<String>,
    seen_aliases: HashSet<String>,
    skipped_wildcards: usize,
    skipped_includes: usize,
    truncated: bool,
}

/// 纯文本解析（不读取外部 Include 文件）：按 OpenSSH “先匹配到的选项优先” 规则合并配置。
#[cfg(test)]
pub fn parse(text: &str, existing: &[Host], fallback_user: &str) -> ParseOutcome {
    parse_internal(text, existing, fallback_user, None)
}

fn parse_internal(
    text: &str,
    existing: &[Host],
    fallback_user: &str,
    mut include_state: Option<&mut IncludeState>,
) -> ParseOutcome {
    // 第一个 Host 之前的全局配置对所有主机生效，不计入通配符统计。
    let mut state = ParserState {
        blocks: vec![Block::new(vec!["*".into()])],
        in_match: false,
        aliases: Vec::new(),
        seen_aliases: HashSet::new(),
        skipped_wildcards: 0,
        skipped_includes: 0,
        truncated: false,
    };
    let start_dir = include_state.as_ref().map(|s| s.root_dir.clone());
    feed_text(
        text,
        &mut state,
        include_state.as_deref_mut(),
        start_dir.as_deref(),
        0,
    );

    let expanded_includes = include_state.as_ref().map_or(0, |s| s.expanded_includes);
    let skipped_includes = state.skipped_includes
        + include_state.as_ref().map_or(0, |s| s.skipped_includes);

    // 过滤掉没写任何有用选项的空块，防止超长垃圾文件拖慢匹配。
    state.blocks.retain(Block::has_any);

    let existing_keys: HashSet<(String, u16, String)> = existing
        .iter()
        .filter(|h| h.protocol == crate::store::Protocol::Ssh)
        .map(|h| {
            (
                crate::store::normalize_addr(&h.addr).to_ascii_lowercase(),
                h.port,
                h.user.clone(),
            )
        })
        .collect();
    let existing_names: HashSet<&str> = existing.iter().map(|h| h.name.as_str()).collect();
    let home = std::env::home_dir()
        .map(|p| p.display().to_string())
        .unwrap_or_else(|| "~".into());
    let mut hosts = Vec::with_capacity(state.aliases.len());

    for alias in state.aliases {
        let mut hostname: Option<String> = None;
        let mut port: Option<u16> = None;
        let mut user: Option<String> = None;
        let mut identity = IdentityChoice::Unset;
        let mut proxy_jump = ProxyJumpChoice::Unset;
        let mut forward_agent: Option<bool> = None;
        let mut keepalive_secs: Option<u16> = None;

        for block in &state.blocks {
            if !patterns_match(&block.patterns, &alias) {
                continue;
            }
            if hostname.is_none() {
                hostname = block.hostname.clone();
            }
            if port.is_none() {
                port = block.port;
            }
            if user.is_none() {
                user = block.user.clone();
            }
            if matches!(identity, IdentityChoice::Unset) {
                identity = block.identity_file.clone();
            }
            if matches!(proxy_jump, ProxyJumpChoice::Unset) {
                proxy_jump = block.proxy_jump.clone();
            }
            if forward_agent.is_none() {
                forward_agent = block.forward_agent;
            }
            if keepalive_secs.is_none() {
                keepalive_secs = block.keepalive_secs;
            }
            if hostname.is_some()
                && port.is_some()
                && user.is_some()
                && !matches!(identity, IdentityChoice::Unset)
                && !matches!(proxy_jump, ProxyJumpChoice::Unset)
                && forward_agent.is_some()
                && keepalive_secs.is_some()
            {
                break;
            }
        }

        let addr = hostname
            .map(|h| expand_hostname(&h, &alias))
            .unwrap_or_else(|| alias.clone());
        if addr.is_empty() || addr.contains(char::is_whitespace) {
            continue;
        }
        let port = port.unwrap_or(22);
        let user = user.unwrap_or_else(|| fallback_user.to_string());
        let auth = match identity {
            IdentityChoice::Path(path) => {
                Auth::Key(expand_tokens(&path, &alias, &addr, port, &user, fallback_user, &home))
            }
            IdentityChoice::Unset | IdentityChoice::Disabled => Auth::Password,
        };
        let proxy_jump = match proxy_jump {
            ProxyJumpChoice::Chain(hops) => hops,
            ProxyJumpChoice::Unset | ProxyJumpChoice::Disabled => Vec::new(),
        };
        let duplicate = existing_keys.contains(&(addr.to_ascii_lowercase(), port, user.clone()))
            || existing_names.contains(alias.as_str());
        hosts.push(ParsedHost {
            name: alias,
            addr,
            port,
            user,
            auth,
            proxy_jump,
            forward_agent: forward_agent.unwrap_or(false),
            keepalive_secs,
            duplicate,
        });
    }

    ParseOutcome {
        hosts,
        skipped_wildcards: state.skipped_wildcards,
        skipped_includes,
        expanded_includes,
        truncated: state.truncated,
    }
}

fn feed_text(
    text: &str,
    state: &mut ParserState,
    mut include_state: Option<&mut IncludeState>,
    current_dir: Option<&Path>,
    depth: usize,
) {
    // Windows 记事本等编辑器常带 UTF-8 BOM，去掉后再解析第一行。
    let text = text.strip_prefix('\u{feff}').unwrap_or(text);

    for raw in text.lines() {
        let line = strip_comment(raw).trim();
        if line.is_empty() {
            continue;
        }
        let Some((key, rest)) = split_keyword(line) else {
            continue;
        };
        match key.to_ascii_lowercase().as_str() {
            "host" => {
                state.in_match = false;
                let patterns = split_args(rest);
                if patterns.is_empty() {
                    continue;
                }
                let mut had_concrete = false;
                for pat in &patterns {
                    if pat.starts_with('!') || is_wildcard(pat) {
                        continue;
                    }
                    had_concrete = true;
                    if state.seen_aliases.insert(pat.clone()) {
                        if state.aliases.len() < MAX_HOSTS {
                            state.aliases.push(pat.clone());
                        } else {
                            state.truncated = true;
                        }
                    }
                }
                if !had_concrete {
                    state.skipped_wildcards += 1;
                }
                state.blocks.push(Block::new(patterns));
            }
            "match" => {
                // Match 块带运行条件，静态导入时不套用其中的选项。
                state.in_match = true;
            }
            "include" if !state.in_match => {
                let patterns = split_args(rest);
                if patterns.is_empty() {
                    continue;
                }
                let (Some(inc), Some(base_dir)) = (include_state.as_deref_mut(), current_dir) else {
                    state.skipped_includes += 1;
                    continue;
                };
                if depth >= MAX_INCLUDE_DEPTH {
                    inc.skipped_includes += 1;
                    continue;
                }
                for pat in patterns {
                    let files = resolve_include_files(&pat, base_dir, inc);
                    if files.is_empty() {
                        inc.skipped_includes += 1;
                        continue;
                    }
                    for (canon_path, content) in files {
                        inc.expanded_includes += 1;
                        let child_dir = canon_path.parent().map(Path::to_path_buf);
                        let saved_in_match = state.in_match;
                        state.in_match = false;
                        feed_text(
                            &content,
                            state,
                            Some(&mut *inc),
                            child_dir.as_deref(),
                            depth + 1,
                        );
                        state.in_match = saved_in_match;
                    }
                }
            }
            _ if state.in_match => {}
            other => {
                let Some(block) = state.blocks.last_mut() else {
                    continue;
                };
                let Some(value) = split_args(rest).into_iter().next() else {
                    continue;
                };
                if value.is_empty() {
                    continue;
                }
                match other {
                    "hostname" if block.hostname.is_none() => {
                        if !value.contains(char::is_whitespace) {
                            block.hostname = Some(value);
                        }
                    }
                    "port" if block.port.is_none() => {
                        if let Ok(port) = value.parse::<u16>()
                            && port > 0
                        {
                            block.port = Some(port);
                        }
                    }
                    "user" if block.user.is_none() => {
                        block.user = Some(value);
                    }
                    "identityfile" if matches!(block.identity_file, IdentityChoice::Unset) => {
                        if value.eq_ignore_ascii_case("none") {
                            block.identity_file = IdentityChoice::Disabled;
                        } else {
                            block.identity_file = IdentityChoice::Path(value);
                        }
                    }
                    "proxyjump" if matches!(block.proxy_jump, ProxyJumpChoice::Unset) => {
                        let raw_pj = rest.trim().trim_matches('"').trim();
                        if raw_pj.eq_ignore_ascii_case("none") {
                            block.proxy_jump = ProxyJumpChoice::Disabled;
                        } else {
                            let hops: Vec<String> = raw_pj
                                .split(',')
                                .map(str::trim)
                                .filter(|s| {
                                    !s.is_empty()
                                        && !s.chars().any(|c| c.is_whitespace() || c.is_control())
                                })
                                .map(ToString::to_string)
                                .collect();
                            if !hops.is_empty() {
                                block.proxy_jump = ProxyJumpChoice::Chain(hops);
                            }
                        }
                    }
                    "forwardagent" if block.forward_agent.is_none() => {
                        if value.eq_ignore_ascii_case("yes") || value.eq_ignore_ascii_case("true") {
                            block.forward_agent = Some(true);
                        } else if value.eq_ignore_ascii_case("no")
                            || value.eq_ignore_ascii_case("false")
                        {
                            block.forward_agent = Some(false);
                        }
                    }
                    "serveraliveinterval" if block.keepalive_secs.is_none() => {
                        if let Ok(secs) = value.parse::<u16>()
                            && secs <= MAX_KEEPALIVE_SECS
                        {
                            block.keepalive_secs = Some(secs);
                        }
                    }
                    _ => {}
                }
            }
        }
    }
}

fn is_forbidden_include_name(name: &str) -> bool {
    let lower = name.to_ascii_lowercase();
    name.starts_with('.')
        || lower.starts_with("known_hosts")
        || lower.starts_with("authorized_keys")
        || lower.ends_with(".pub")
        || lower.ends_with(".ppk")
        || lower.ends_with(".pem")
        || lower.ends_with(".key")
}

struct WildcardBudget {
    visited_dirs: HashSet<(PathBuf, usize)>,
    max_dirs: usize,
    max_candidates: usize,
}

impl WildcardBudget {
    fn new() -> Self {
        Self {
            visited_dirs: HashSet::new(),
            max_dirs: 64,
            max_candidates: MAX_INCLUDE_FILES * 4,
        }
    }
}

fn resolve_include_files(
    raw_pattern: &str,
    current_dir: &Path,
    inc: &mut IncludeState,
) -> Vec<(PathBuf, String)> {
    let pat = raw_pattern.trim();
    if pat.is_empty() || pat.chars().any(|c| c == '\0' || c.is_control()) {
        return Vec::new();
    }
    // 统一分隔符为 `/` 方便拆分通配符段（同时兼容 Windows 反斜杠）。
    let normalized = pat.replace('\\', "/");
    let (base, rel_part) = if let Some(rest) = normalized.strip_prefix("~/") {
        if !inc.allow_home_ssh {
            return Vec::new();
        }
        let Some(home) = inc.home_dir.as_deref() else {
            return Vec::new();
        };
        (home.to_path_buf(), rest)
    } else if normalized == "~" {
        return Vec::new();
    } else if Path::new(pat).is_absolute() {
        let p = Path::new(pat);
        let mut prefix = PathBuf::new();
        let mut rest_segments: Vec<String> = Vec::new();
        let mut hit_wild = false;
        for comp in p.components() {
            match comp {
                Component::ParentDir => return Vec::new(),
                Component::CurDir => {}
                Component::RootDir | Component::Prefix(_) if !hit_wild => prefix.push(comp),
                Component::Normal(seg) => {
                    let s = seg.to_string_lossy();
                    if !hit_wild && !is_wildcard(&s) {
                        prefix.push(seg);
                    } else {
                        hit_wild = true;
                        rest_segments.push(s.into_owned());
                    }
                }
                _ => return Vec::new(),
            }
        }
        if rest_segments.is_empty() {
            return load_single_include(&prefix, inc).into_iter().collect();
        }
        let mut candidates = Vec::new();
        let mut budget = WildcardBudget::new();
        collect_wildcard_paths(&prefix, &rest_segments, &inc.root_dir, &mut candidates, &mut budget);
        candidates.sort();
        return candidates
            .into_iter()
            .filter_map(|p| load_single_include(&p, inc))
            .collect();
    } else {
        (current_dir.to_path_buf(), normalized.as_str())
    };

    let mut segments = Vec::new();
    for seg in rel_part.split('/') {
        if seg.is_empty() || seg == "." {
            continue;
        }
        if seg == ".." {
            return Vec::new();
        }
        segments.push(seg.to_string());
    }
    if segments.is_empty() {
        return Vec::new();
    }

    let mut candidates = Vec::new();
    let mut budget = WildcardBudget::new();
    collect_wildcard_paths(&base, &segments, &inc.root_dir, &mut candidates, &mut budget);
    candidates.sort();
    candidates
        .into_iter()
        .filter_map(|p| load_single_include(&p, inc))
        .collect()
}

fn collect_wildcard_paths(
    dir: &Path,
    segments: &[String],
    root_dir: &Path,
    out: &mut Vec<PathBuf>,
    budget: &mut WildcardBudget,
) {
    if out.len() >= budget.max_candidates || budget.visited_dirs.len() >= budget.max_dirs {
        return;
    }
    let Some((first, rest)) = segments.split_first() else {
        return;
    };
    if !is_wildcard(first) {
        let next = dir.join(first);
        if rest.is_empty() {
            if out.len() < budget.max_candidates {
                out.push(next);
            }
        } else if let Ok(canon) = fs::canonicalize(&next)
            && canon.starts_with(root_dir)
            && canon.is_dir()
            && budget.visited_dirs.len() < budget.max_dirs
        {
            collect_wildcard_paths(&canon, rest, root_dir, out, budget);
        }
        return;
    }

    let Ok(canon_dir) = fs::canonicalize(dir) else {
        return;
    };
    if !canon_dir.starts_with(root_dir) {
        return;
    }
    if !budget.visited_dirs.insert((canon_dir.clone(), segments.len())) {
        return;
    }
    let Ok(entries) = fs::read_dir(&canon_dir) else {
        return;
    };
    let mut names: Vec<String> = entries
        .filter_map(|e| e.ok())
        .filter_map(|e| e.file_name().into_string().ok())
        .filter(|name| !name.starts_with('.') && wildcard_match(first, name))
        .collect();
    names.sort();
    for name in names {
        if out.len() >= budget.max_candidates || budget.visited_dirs.len() >= budget.max_dirs {
            return;
        }
        let child = canon_dir.join(&name);
        if rest.is_empty() {
            if !is_forbidden_include_name(&name) {
                out.push(child);
            }
        } else if let Ok(canon) = fs::canonicalize(&child)
            && canon.starts_with(root_dir)
            && canon.is_dir()
        {
            collect_wildcard_paths(&canon, rest, root_dir, out, budget);
        }
    }
}

fn load_single_include(path: &Path, inc: &mut IncludeState) -> Option<(PathBuf, String)> {
    let Some(name) = path.file_name().and_then(|s| s.to_str()) else {
        return None;
    };
    if is_forbidden_include_name(name) {
        return None;
    }
    if inc.included_files >= MAX_INCLUDE_FILES {
        inc.skipped_includes += 1;
        return None;
    }
    let Ok(canon) = fs::canonicalize(path) else {
        return None;
    };
    if !canon.starts_with(&inc.root_dir) {
        inc.skipped_includes += 1;
        return None;
    }
    if inc.visited.contains(&canon) {
        return None;
    }
    let Ok(meta) = fs::metadata(&canon) else {
        return None;
    };
    if !meta.is_file() || meta.len() > MAX_INCLUDE_FILE_BYTES {
        inc.skipped_includes += 1;
        return None;
    }
    if inc.total_bytes.saturating_add(meta.len()) > MAX_BYTES {
        inc.skipped_includes += 1;
        return None;
    }
    let Ok(file) = File::open(&canon) else {
        return None;
    };
    let mut bytes = Vec::new();
    if file
        .take(MAX_INCLUDE_FILE_BYTES + 1)
        .read_to_end(&mut bytes)
        .is_err()
    {
        return None;
    }
    let blen = bytes.len() as u64;
    if blen > MAX_INCLUDE_FILE_BYTES || inc.total_bytes.saturating_add(blen) > MAX_BYTES {
        inc.skipped_includes += 1;
        return None;
    }
    let Ok(text) = String::from_utf8(bytes) else {
        inc.skipped_includes += 1;
        return None;
    };
    // 防误读私钥文件：若包含 PEM 或 PuTTY 私钥头则整文件跳过。
    if text.lines().any(|l| {
        let trimmed = l.trim_start();
        trimmed.starts_with("-----BEGIN ") || trimmed.starts_with("PuTTY-User-Key-File-")
    }) {
        inc.skipped_includes += 1;
        return None;
    }
    inc.visited.insert(canon.clone());
    inc.included_files += 1;
    inc.total_bytes = inc.total_bytes.saturating_add(blen);
    Some((canon, text))
}

fn is_wildcard(pat: &str) -> bool {
    pat.contains('*') || pat.contains('?')
}

/// OpenSSH 匹配规则：只要命中任意一个否定模式（!xxx）就不匹配；否则命中任意一个肯定模式即匹配。
fn patterns_match(patterns: &[String], target: &str) -> bool {
    let mut matched = false;
    for pat in patterns {
        if let Some(neg) = pat.strip_prefix('!') {
            if pat_matches(neg, target) {
                return false;
            }
        } else if !matched && pat_matches(pat, target) {
            matched = true;
        }
    }
    matched
}

fn pat_matches(pat: &str, text: &str) -> bool {
    if pat == "*" {
        return true;
    }
    if !is_wildcard(pat) {
        return pat == text;
    }
    wildcard_match(pat, text)
}

fn wildcard_match(pat: &str, text: &str) -> bool {
    let p: Vec<char> = pat.chars().collect();
    let t: Vec<char> = text.chars().collect();
    let (mut pi, mut ti) = (0usize, 0usize);
    let (mut star, mut match_ti) = (None, 0usize);
    while ti < t.len() {
        if pi < p.len() && (p[pi] == '?' || p[pi] == t[ti]) {
            pi += 1;
            ti += 1;
        } else if pi < p.len() && p[pi] == '*' {
            star = Some(pi);
            pi += 1;
            match_ti = ti;
        } else if let Some(s) = star {
            pi = s + 1;
            match_ti += 1;
            ti = match_ti;
        } else {
            return false;
        }
    }
    while pi < p.len() && p[pi] == '*' {
        pi += 1;
    }
    pi == p.len()
}

/// 只去掉行首或空白后面紧跟的 `#` 注释，避免误截 `~/.ssh/team#1` 这种路径里的 `#`。
fn strip_comment(line: &str) -> &str {
    let mut in_quotes = false;
    let mut prev_ws = true;
    for (idx, ch) in line.char_indices() {
        match ch {
            '"' => {
                in_quotes = !in_quotes;
                prev_ws = false;
            }
            '#' if !in_quotes && prev_ws => return &line[..idx],
            c => prev_ws = c.is_whitespace(),
        }
    }
    line
}

/// 支持 `Key Value` 和 `Key=Value` 两种写法。
fn split_keyword(line: &str) -> Option<(&str, &str)> {
    let split = line.find(|c: char| c.is_whitespace() || c == '=')?;
    let key = &line[..split];
    let rest = line[split..].trim_start();
    let rest = rest.strip_prefix('=').map_or(rest, str::trim_start);
    if key.is_empty() || rest.is_empty() {
        return None;
    }
    Some((key, rest))
}

fn split_args(rest: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut cur = String::new();
    let mut in_quotes = false;
    for ch in rest.chars() {
        match ch {
            '"' => in_quotes = !in_quotes,
            c if c.is_whitespace() && !in_quotes => {
                if !cur.is_empty() {
                    out.push(std::mem::take(&mut cur));
                }
            }
            c => cur.push(c),
        }
    }
    if !cur.is_empty() {
        out.push(cur);
    }
    out
}

fn expand_hostname(template: &str, alias: &str) -> String {
    let mut out = String::with_capacity(template.len());
    let mut chars = template.chars();
    while let Some(c) = chars.next() {
        if c == '%' {
            match chars.next() {
                Some('h') => out.push_str(alias),
                Some('%') => out.push('%'),
                Some(other) => {
                    out.push('%');
                    out.push(other);
                }
                None => out.push('%'),
            }
        } else {
            out.push(c);
        }
    }
    out
}

fn expand_tokens(
    path: &str,
    alias: &str,
    host: &str,
    port: u16,
    remote_user: &str,
    local_user: &str,
    home: &str,
) -> String {
    let mut out = String::with_capacity(path.len());
    let mut chars = path.chars();
    while let Some(c) = chars.next() {
        if c == '%' {
            match chars.next() {
                Some('d') => out.push_str(home),
                Some('h') => out.push_str(host),
                Some('n') => out.push_str(alias),
                Some('p') => out.push_str(&port.to_string()),
                Some('r') => out.push_str(remote_user),
                Some('u') => out.push_str(local_user),
                Some('%') => out.push('%'),
                Some(other) => {
                    out.push('%');
                    out.push(other);
                }
                None => out.push('%'),
            }
        } else {
            out.push(c);
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::store::{DEFAULT_GROUP, Protocol};

    #[test]
    fn parses_hosts_wildcards_equals_and_comments() {
        let cfg = r#"
            # 生产集群
            Host web-1 web-2
                HostName %h.prod.example.com
                User=deploy
                Port 2222
                IdentityFile "~/.ssh/id_prod_%r" "~/.ssh/ignored_second"

            Host db
                HostName 10.0.0.5 # 内网库
                # 没写 Port 和 User，应继承下面 Host * 的默认值

            Match host db exec "true"
                Port 9999

            Host *.prod.example.com !web-2
                Port 2200

            Host *
                User ops
                Port 22022
                IdentityFile ~/.ssh/id_default
        "#;
        let out = parse(cfg, &[], "localuser");
        assert_eq!(out.skipped_wildcards, 2);
        assert_eq!(out.skipped_includes, 0);
        assert!(!out.truncated);
        assert_eq!(out.hosts.len(), 3);

        assert_eq!(out.hosts[0].name, "web-1");
        assert_eq!(out.hosts[0].addr, "web-1.prod.example.com");
        assert_eq!(out.hosts[0].port, 2222);
        assert_eq!(out.hosts[0].user, "deploy");
        assert_eq!(out.hosts[0].auth, Auth::Key("~/.ssh/id_prod_deploy".into()));

        assert_eq!(out.hosts[1].name, "web-2");
        assert_eq!(out.hosts[1].addr, "web-2.prod.example.com");
        assert_eq!(out.hosts[1].port, 2222);

        // db 跳过 Match 块，继承 Host * 的 User/Port/IdentityFile。
        assert_eq!(out.hosts[2].name, "db");
        assert_eq!(out.hosts[2].addr, "10.0.0.5");
        assert_eq!(out.hosts[2].port, 22022);
        assert_eq!(out.hosts[2].user, "ops");
        assert_eq!(out.hosts[2].auth, Auth::Key("~/.ssh/id_default".into()));
    }

    #[test]
    fn handles_bom_leading_globals_identity_none_hash_and_include() {
        let home = std::env::home_dir()
            .map(|p| p.display().to_string())
            .unwrap_or_else(|| "~".into());
        let cfg = "\u{feff}Include config.d/*\n\
                   Port 2200\n\
                   Host first\n\
                     HostName 192.0.2.1\n\
                     IdentityFile %d/.ssh/team#1_%u\n\
                   Host pwd-only\n\
                     HostName 192.0.2.2\n\
                     IdentityFile none\n\
                   Host *\n\
                     User fallback\n\
                     IdentityFile ~/.ssh/id_global\n";
        let out = parse(cfg, &[], "alice");
        assert_eq!(out.skipped_includes, 1);
        assert_eq!(out.skipped_wildcards, 1);
        assert_eq!(out.hosts.len(), 2);

        // 首行 BOM 不丢第一条，顶部全局 Port 2200 生效，%d/%u 和路径里的 # 保留。
        assert_eq!(out.hosts[0].name, "first");
        assert_eq!(out.hosts[0].port, 2200);
        assert_eq!(out.hosts[0].user, "fallback");
        assert_eq!(out.hosts[0].auth, Auth::Key(format!("{home}/.ssh/team#1_alice")));

        // IdentityFile none 阻止继承 Host * 的全局密钥，回落为密码认证。
        assert_eq!(out.hosts[1].name, "pwd-only");
        assert_eq!(out.hosts[1].port, 2200);
        assert_eq!(out.hosts[1].auth, Auth::Password);
    }

    #[test]
    fn detects_duplicates_and_respects_negated_wildcards() {
        let existing = vec![Host {
            id: 1,
            name: "已存在".into(),
            addr: "192.0.2.10".into(),
            port: 22,
            user: "ops".into(),
            group: DEFAULT_GROUP.into(),
            protocol: Protocol::Ssh,
            proxy_id: None,
            auth: Auth::Password,
            serial: None,
            rdp: None,
            ssh: None,
            remember: true,
            last: None,
        }];
        let cfg = r#"
            Host app-1
                HostName 192.0.2.10
                User ops
            Host app-2
                HostName 192.0.2.20
            Host * !app-2
                User special
        "#;
        let out = parse(cfg, &existing, "me");
        assert_eq!(out.hosts.len(), 2);
        assert!(out.hosts[0].duplicate);
        assert!(!out.hosts[1].duplicate);
        // app-2 被 !app-2 排除了，所以不继承 special，用默认本机用户名 me。
        assert_eq!(out.hosts[1].user, "me");
        assert_eq!(out.hosts[1].auth, Auth::Password);
    }

    #[test]
    fn rejects_non_utf8_and_huge_files() {
        let dir = std::env::temp_dir().join(format!("ssh-tool-cfg-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let bad = dir.join("bin");
        fs::write(&bad, [0xff, 0xfe, 0x00]).unwrap();
        assert!(load_file(&bad, &[]).is_err());

        let good = dir.join("config");
        fs::write(&good, "Host demo\n  HostName 127.0.0.1\n  User tester\n").unwrap();
        let out = load_file(&good, &[]).unwrap();
        assert_eq!(out.hosts.len(), 1);
        assert_eq!(out.hosts[0].name, "demo");
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn expands_safe_includes_proxyjump_and_blocks_traversal_cycles_and_private_keys() {
        let root = std::env::temp_dir().join(format!("vt-ssh-inc-{}", std::process::id()));
        let outside = std::env::temp_dir().join(format!("vt-ssh-out-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        let _ = fs::remove_dir_all(&outside);
        fs::create_dir_all(root.join("conf.d")).unwrap();
        fs::create_dir_all(&outside).unwrap();

        fs::write(
            outside.join("secret.conf"),
            "Host evil\n  HostName 198.51.100.99\n",
        )
        .unwrap();
        fs::write(
            root.join("conf.d/01-jump.conf"),
            "Host bastion\n  HostName 203.0.113.10\n  User ops\n  ForwardAgent yes\n  ServerAliveInterval 60\n",
        )
        .unwrap();
        fs::write(
            root.join("conf.d/02-app.conf"),
            "Host app-1\n  HostName 192.0.2.50\n  ProxyJump bastion, ops@203.0.113.11:2222\nInclude ../config\n",
        )
        .unwrap();
        // 含 PEM 头的假私钥文件必须被跳过。
        fs::write(
            root.join("conf.d/03-key.conf"),
            "-----BEGIN OPENSSH PRIVATE KEY-----\nHost fake\n  HostName 192.0.2.99\n",
        )
        .unwrap();
        // known_hosts 和 .pub 以及隐藏文件必须被跳过。
        fs::write(
            root.join("conf.d/known_hosts"),
            "Host kh\n  HostName 192.0.2.88\n",
        )
        .unwrap();
        fs::write(
            root.join("conf.d/.hidden.conf"),
            "Host hid\n  HostName 192.0.2.77\n",
        )
        .unwrap();
        fs::write(
            root.join("conf.d/id_rsa.pub"),
            "Host pubh\n  HostName 192.0.2.66\n",
        )
        .unwrap();
        #[cfg(unix)]
        let _ = std::os::unix::fs::symlink(outside.join("secret.conf"), root.join("conf.d/04-link.conf"));

        let main_cfg = format!(
            "Include conf.d/*\nInclude ../vt-ssh-out-{}/secret.conf\nHost app-direct\n  HostName 192.0.2.51\n  ProxyJump none\nHost *\n  ProxyJump bastion\n",
            std::process::id()
        );
        fs::write(root.join("config"), main_cfg).unwrap();

        let out = load_file(&root.join("config"), &[]).unwrap();
        let names: Vec<&str> = out.hosts.iter().map(|h| h.name.as_str()).collect();
        assert!(names.contains(&"bastion"), "应展开 bastion: {names:?}");
        assert!(names.contains(&"app-1"), "应展开 app-1: {names:?}");
        assert!(names.contains(&"app-direct"));
        assert!(!names.contains(&"evil"), "不得穿越父目录读取外部文件");
        assert!(!names.contains(&"fake"), "不得读取含 PEM 私钥头的文件");
        assert!(!names.contains(&"kh"));
        assert!(!names.contains(&"hid"));
        assert!(!names.contains(&"pubh"));
        assert_eq!(out.expanded_includes, 2);
        assert!(out.skipped_includes >= 2);

        let bastion = out.hosts.iter().find(|h| h.name == "bastion").unwrap();
        assert!(bastion.forward_agent);
        assert_eq!(bastion.keepalive_secs, Some(60));

        let app1 = out.hosts.iter().find(|h| h.name == "app-1").unwrap();
        assert_eq!(
            app1.proxy_jump,
            vec!["bastion".to_string(), "ops@203.0.113.11:2222".to_string()]
        );

        let direct = out.hosts.iter().find(|h| h.name == "app-direct").unwrap();
        assert!(direct.proxy_jump.is_empty(), "ProxyJump none 应阻止继承 Host *");

        let _ = fs::remove_dir_all(&root);
        let _ = fs::remove_dir_all(&outside);
    }
}
