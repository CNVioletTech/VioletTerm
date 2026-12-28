//! 解析 OpenSSH 配置文件（~/.ssh/config 这种格式）。
//! 只读取用户自己选的文件里的文本，绝不读取或复制密钥文件内容，也不自动展开 Include 外部文件。

use crate::{
    i18n::{self, Lang},
    store::{Auth, Host, Protocol},
};
use anyhow::{Context as _, Result, bail};
use std::{
    collections::HashSet,
    fs::{self, File},
    io::Read as _,
    path::Path,
};

/// 配置文件上限：正常配置只有几 KB，防止误选大文件撑爆内存。
const MAX_BYTES: u64 = 2 * 1024 * 1024;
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
    /// 软件里已经有地址、端口、用户名都一样（或名字一样）的主机。
    pub duplicate: bool,
}

impl ParsedHost {
    pub fn into_host(self, group: String) -> Host {
        Host {
            id: 0,
            name: self.name,
            addr: self.addr,
            port: self.port,
            user: self.user,
            group,
            protocol: Protocol::Ssh,
            proxy_id: None,
            auth: self.auth,
            serial: None,
            rdp: None,
            ssh: None,
            remember: true,
            last: None,
        }
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ParseOutcome {
    pub hosts: Vec<ParsedHost>,
    /// 跳过了多少个带通配符（*、?）的规则段。
    pub skipped_wildcards: usize,
    /// 跳过了多少条 Include 指令（不自动读取外部文件）。
    pub skipped_includes: usize,
    /// 是否因为超过上限而截断。
    pub truncated: bool,
}

/// 从磁盘读取并解析用户选中的 OpenSSH 配置文件。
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
    Ok(parse(&text, existing, &default_user()))
}

fn default_user() -> String {
    std::env::var("USER")
        .or_else(|_| std::env::var("USERNAME"))
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "root".into())
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
enum IdentityChoice {
    #[default]
    Unset,
    /// `IdentityFile none`：明确不用密钥，阻止继续继承后面通配符块里的密钥。
    Disabled,
    Path(String),
}

struct Block {
    patterns: Vec<String>,
    hostname: Option<String>,
    port: Option<u16>,
    user: Option<String>,
    identity_file: IdentityChoice,
}

impl Block {
    fn has_any(&self) -> bool {
        self.hostname.is_some()
            || self.port.is_some()
            || self.user.is_some()
            || !matches!(self.identity_file, IdentityChoice::Unset)
    }
}

/// 纯文本解析：按 OpenSSH “先匹配到的选项优先” 规则合并文件顶部全局项、具体别名与通配符块。
pub fn parse(text: &str, existing: &[Host], fallback_user: &str) -> ParseOutcome {
    // Windows 记事本等编辑器常带 UTF-8 BOM，去掉后再解析第一行。
    let text = text.strip_prefix('\u{feff}').unwrap_or(text);

    // 第一个 Host 之前的全局配置对所有主机生效，不计入通配符统计。
    let mut blocks: Vec<Block> = vec![Block {
        patterns: vec!["*".into()],
        hostname: None,
        port: None,
        user: None,
        identity_file: IdentityChoice::Unset,
    }];
    let mut in_match = false;
    let mut aliases: Vec<String> = Vec::new();
    let mut seen_aliases: HashSet<String> = HashSet::new();
    let mut skipped_wildcards = 0usize;
    let mut skipped_includes = 0usize;
    let mut truncated = false;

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
                in_match = false;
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
                    if seen_aliases.insert(pat.clone()) {
                        if aliases.len() < MAX_HOSTS {
                            aliases.push(pat.clone());
                        } else {
                            truncated = true;
                        }
                    }
                }
                if !had_concrete {
                    skipped_wildcards += 1;
                }
                blocks.push(Block {
                    patterns,
                    hostname: None,
                    port: None,
                    user: None,
                    identity_file: IdentityChoice::Unset,
                });
            }
            "match" => {
                // Match 块带运行条件，静态导入时不套用其中的选项。
                in_match = true;
            }
            "include" => {
                skipped_includes += 1;
            }
            _ if in_match => {}
            other => {
                let Some(block) = blocks.last_mut() else {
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
                    _ => {}
                }
            }
        }
    }

    // 过滤掉没写任何有用选项的空块，防止超长垃圾文件拖慢匹配。
    blocks.retain(Block::has_any);

    let existing_keys: HashSet<(String, u16, String)> = existing
        .iter()
        .map(|h| (h.addr.to_ascii_lowercase(), h.port, h.user.clone()))
        .collect();
    let existing_names: HashSet<&str> = existing.iter().map(|h| h.name.as_str()).collect();
    let home = std::env::home_dir()
        .map(|p| p.display().to_string())
        .unwrap_or_else(|| "~".into());
    let mut hosts = Vec::with_capacity(aliases.len());

    for alias in aliases {
        let mut hostname: Option<String> = None;
        let mut port: Option<u16> = None;
        let mut user: Option<String> = None;
        let mut identity = IdentityChoice::Unset;

        for block in &blocks {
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
            if hostname.is_some()
                && port.is_some()
                && user.is_some()
                && !matches!(identity, IdentityChoice::Unset)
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
        let duplicate = existing_keys.contains(&(addr.to_ascii_lowercase(), port, user.clone()))
            || existing_names.contains(alias.as_str());
        hosts.push(ParsedHost { name: alias, addr, port, user, auth, duplicate });
    }

    ParseOutcome { hosts, skipped_wildcards, skipped_includes, truncated }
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
    use crate::store::DEFAULT_GROUP;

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
}
