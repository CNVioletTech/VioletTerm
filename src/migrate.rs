//! 多软件一键搬家解析器：支持 OpenSSH、FinalShell、Xshell（.xsh）、MobaXterm（.mxtsessions）与标准 CSV。
//! 所有导入流程只在用户主动选定的文件/目录范围内读取（不自动扫盘、不跟出界符号链接）；
//! 解析出的密码和 TOTP 密钥全程封装在 `Zeroizing<String>` 中，只在用户点「导入所选」后写入系统钥匙串，绝不写入 JSON 或日志。

use crate::{
    i18n::{self, Lang},
    ssh_config,
    store::{
        self, Auth, DEFAULT_GROUP, Host, Protocol, RdpConfig, SerialConfig, SerialFlow,
        SerialParity, SshOptions,
    },
    totp,
};
use anyhow::{Context as _, Result, bail};
use base64::{Engine as _, engine::general_purpose::STANDARD as B64};
use serde_json::Value;
use std::{
    collections::{HashMap, HashSet},
    fs::{self, File},
    io::Read as _,
    path::{Path, PathBuf},
};
use zeroize::{Zeroize as _, Zeroizing};

pub const MAX_IMPORT_HOSTS: usize = 500;
const MAX_SINGLE_FILE_BYTES: u64 = 4 * 1024 * 1024;
const MAX_DIR_FILES: usize = 1000;
const MAX_DIR_TOTAL_BYTES: u64 = 16 * 1024 * 1024;
const MAX_FINALSHELL_DEPTH: usize = 6;
const MAX_XSHELL_DEPTH: usize = 5;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum ImportSource {
    #[default]
    OpenSsh,
    FinalShell,
    Xshell,
    MobaXterm,
    Csv,
}

impl ImportSource {
    pub const ALL: [Self; 5] = [
        Self::OpenSsh,
        Self::FinalShell,
        Self::Xshell,
        Self::MobaXterm,
        Self::Csv,
    ];

    pub fn label(self) -> &'static str {
        match self {
            Self::OpenSsh => "OpenSSH",
            Self::FinalShell => "FinalShell",
            Self::Xshell => "Xshell (.xsh)",
            Self::MobaXterm => "MobaXterm",
            Self::Csv => "CSV",
        }
    }

    pub fn short_label(self) -> &'static str {
        match self {
            Self::OpenSsh => "OpenSSH",
            Self::FinalShell => "FinalShell",
            Self::Xshell => "Xshell",
            Self::MobaXterm => "MobaXterm",
            Self::Csv => "CSV",
        }
    }

    pub fn hint(self) -> &'static str {
        match self {
            Self::OpenSsh => i18n::tr(
                "选择 ~/.ssh/config 或导出的文本配置，支持安全展开同目录 Include 与 ProxyJump 跳板链。",
                "Choose ~/.ssh/config or an exported text config. Safely expands local Include files and ProxyJump chains.",
            ),
            Self::FinalShell => i18n::tr(
                "选择 FinalShell 的 conn 目录或导出的 *_connect_config.json；会自动识别分组文件夹并尝试还原密码存入系统钥匙串。",
                "Choose FinalShell's conn folder or exported *_connect_config.json files. Preserves folders and decrypts saved passwords straight into the OS keychain.",
            ),
            Self::Xshell => i18n::tr(
                "选择 Xshell 的 Sessions 目录或 .xsh 会话文件；支持 SSH / SFTP / Telnet / 串口和子目录分组。",
                "Choose Xshell's Sessions folder or .xsh files. Supports SSH, SFTP, Telnet, Serial, and folder groups.",
            ),
            Self::MobaXterm => i18n::tr(
                "选择 MobaXterm 导出的 .mxtsessions 或 MobaXterm.ini；识别分组、SSH 网关跳板、Telnet、RDP 和 SFTP。",
                "Choose exported .mxtsessions or MobaXterm.ini. Preserves groups, SSH gateways, Telnet, RDP, and SFTP.",
            ),
            Self::Csv => i18n::tr(
                "选择标准 UTF-8/UTF-16 CSV（支持逗号/分号/制表符及中英表头），可带分组、跳板、密码与 TOTP 字段。",
                "Choose a UTF-8/UTF-16 CSV (comma, semicolon, or tab; English or Chinese headers) with optional group, jump host, password, and TOTP columns.",
            ),
        }
    }

    pub fn supports_dir(self) -> bool {
        matches!(self, Self::FinalShell | Self::Xshell)
    }

    pub fn allow_multiple_files(self) -> bool {
        matches!(self, Self::FinalShell | Self::Xshell | Self::MobaXterm)
    }
}

/// 候选主机的跳板机引用方式（导入完成后按先后顺序绑定真实 host.id）。
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum JumpSpec {
    Name(String),
    Endpoint {
        addr: String,
        port: u16,
        user: Option<String>,
    },
}

/// 导入预览中的一条候选主机。
#[derive(Clone)]
pub struct ImportCandidate {
    pub name: String,
    pub addr: String,
    pub port: u16,
    pub user: String,
    pub protocol: Protocol,
    pub auth: Auth,
    pub source_group: Option<String>,
    pub jump_spec: Option<JumpSpec>,
    pub jump_label: Option<String>,
    pub forward_agent: bool,
    pub keepalive_secs: Option<u16>,
    pub rdp: Option<RdpConfig>,
    pub serial: Option<SerialConfig>,
    pub password: Option<Zeroizing<String>>,
    pub totp: Option<Zeroizing<String>>,
    pub duplicate: bool,
    pub auto_added_jump: bool,
}

impl std::fmt::Debug for ImportCandidate {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ImportCandidate")
            .field("name", &self.name)
            .field("addr", &self.addr)
            .field("port", &self.port)
            .field("user", &self.user)
            .field("protocol", &self.protocol)
            .field("auth", &self.auth)
            .field("source_group", &self.source_group)
            .field("jump_label", &self.jump_label)
            .field("has_password", &self.password.is_some())
            .field("has_totp", &self.totp.is_some())
            .field("duplicate", &self.duplicate)
            .field("auto_added_jump", &self.auto_added_jump)
            .finish()
    }
}

impl ImportCandidate {
    pub fn into_host(self, group: String) -> Host {
        let ssh = if matches!(self.protocol, Protocol::Ssh | Protocol::Sftp) {
            SshOptions {
                forward_agent: self.forward_agent,
                keepalive_secs: self.keepalive_secs,
                has_totp: self.totp.is_some(),
                ..Default::default()
            }
            .normalized()
        } else {
            None
        };
        let mut serial = self.serial;
        if let Some(cfg) = serial.as_mut() {
            cfg.sanitize();
        }
        let user = match self.protocol {
            Protocol::Telnet | Protocol::Serial => String::new(),
            _ => self.user,
        };
        let port = match self.protocol {
            Protocol::Serial => 0,
            _ => self.port,
        };
        let auth = match self.protocol {
            Protocol::Ssh | Protocol::Sftp => self.auth,
            Protocol::Rdp => Auth::Password,
            Protocol::Telnet | Protocol::Serial => Auth::Password,
        };
        Host {
            id: 0,
            name: self.name,
            addr: self.addr,
            port,
            user,
            group,
            protocol: self.protocol,
            proxy_id: None,
            auth,
            serial,
            rdp: self.rdp,
            ssh,
            remember: true,
            last: None,
        }
    }

    pub fn to_parsed_compat(&self) -> ssh_config::ParsedHost {
        ssh_config::ParsedHost {
            name: self.name.clone(),
            addr: self.addr.clone(),
            port: self.port,
            user: self.user.clone(),
            auth: self.auth.clone(),
            proxy_jump: self
                .jump_label
                .iter()
                .flat_map(|s| s.split(" → "))
                .map(ToString::to_string)
                .collect(),
            forward_agent: self.forward_agent,
            keepalive_secs: self.keepalive_secs,
            duplicate: self.duplicate,
        }
    }
}

#[derive(Clone, Debug)]
pub struct ImportBatch {
    pub candidates: Vec<ImportCandidate>,
    pub skipped_wildcards: usize,
    pub skipped_includes: usize,
    pub expanded_includes: usize,
    pub skipped_unsupported: usize,
    pub decrypted_passwords: usize,
    pub failed_passwords: usize,
    pub truncated: bool,
    pub notes: Vec<String>,
}

impl ImportBatch {
    fn empty() -> Self {
        Self {
            candidates: Vec::new(),
            skipped_wildcards: 0,
            skipped_includes: 0,
            expanded_includes: 0,
            skipped_unsupported: 0,
            decrypted_passwords: 0,
            failed_passwords: 0,
            truncated: false,
            notes: Vec::new(),
        }
    }
}

pub fn load_for_source(
    source: ImportSource,
    paths: &[PathBuf],
    existing: &[Host],
) -> Result<ImportBatch> {
    let Some(first) = paths.first() else {
        bail!(
            "{}",
            i18n::tr("请先选择要导入的文件或目录", "Choose a file or folder to import first")
        );
    };
    match source {
        ImportSource::OpenSsh => load_openssh(first, existing),
        ImportSource::FinalShell => load_finalshell(paths, existing),
        ImportSource::Xshell => load_xshell(paths, existing),
        ImportSource::MobaXterm => load_mobaxterm(paths, existing),
        ImportSource::Csv => load_csv(first, existing),
    }
}

/// 1. OpenSSH `config`（支持安全 `Include` 与 `ProxyJump` 链展开）。
pub fn load_openssh(path: &Path, existing: &[Host]) -> Result<ImportBatch> {
    let out = ssh_config::load_file(path, existing)?;
    let mut batch = ImportBatch::empty();
    batch.skipped_wildcards = out.skipped_wildcards;
    batch.skipped_includes = out.skipped_includes;
    batch.expanded_includes = out.expanded_includes;
    batch.truncated = out.truncated;

    let mut pending_chains: Vec<(usize, Vec<String>)> = Vec::new();
    for h in out.hosts {
        let idx = batch.candidates.len();
        let jump_label = (!h.proxy_jump.is_empty()).then(|| h.proxy_jump.join(" → "));
        if !h.proxy_jump.is_empty() {
            pending_chains.push((idx, h.proxy_jump.clone()));
        }
        batch.candidates.push(ImportCandidate {
            name: h.name,
            addr: h.addr,
            port: h.port,
            user: h.user,
            protocol: Protocol::Ssh,
            auth: h.auth,
            source_group: None,
            jump_spec: None,
            jump_label,
            forward_agent: h.forward_agent,
            keepalive_secs: h.keepalive_secs,
            rdp: None,
            serial: None,
            password: None,
            totp: None,
            duplicate: h.duplicate,
            auto_added_jump: false,
        });
    }

    let dup_checker = DupIndex::new(existing);
    for (target_idx, chain) in pending_chains {
        let target_name = batch.candidates[target_idx].name.clone();
        let default_user = batch.candidates[target_idx].user.clone();
        if let Some(last_spec) = ensure_jump_chain(
            &mut batch.candidates,
            &target_name,
            &chain,
            &default_user,
            &dup_checker,
            &mut batch.truncated,
        ) {
            batch.candidates[target_idx].jump_spec = Some(last_spec);
        }
    }
    Ok(batch)
}

/// 2. FinalShell (`conn` 目录或 `*_connect_config.json`)。
pub fn load_finalshell(paths: &[PathBuf], existing: &[Host]) -> Result<ImportBatch> {
    let mut batch = ImportBatch::empty();
    let files = collect_files(paths, MAX_FINALSHELL_DEPTH, &["json"], &mut batch.truncated)?;
    if files.is_empty() {
        bail!(
            "{}",
            i18n::tr(
                "没有找到 FinalShell 的 JSON 配置文件",
                "No FinalShell JSON config files were found",
            )
        );
    }

    let mut folders: HashMap<String, (String, Option<String>)> = HashMap::new();
    let mut conn_values: Vec<(PathBuf, Value)> = Vec::new();
    let mut total_bytes = 0u64;

    for file in files {
        let Ok(bytes) = read_bounded(&file, MAX_SINGLE_FILE_BYTES, &mut total_bytes) else {
            continue;
        };
        let Ok(text) = decode_text_bytes(&bytes, false) else {
            continue;
        };
        let Ok(val) = serde_json::from_str::<Value>(text.trim_start_matches('\u{feff}')) else {
            continue;
        };
        let fname = file
            .file_name()
            .and_then(|s| s.to_str())
            .unwrap_or("")
            .to_ascii_lowercase();
        if fname.ends_with("_folder_config.json") {
            if let Some(obj) = val.as_object() {
                register_finalshell_folder(obj, &mut folders);
            }
            continue;
        }
        conn_values.push((file, val));
    }

    let dup_index = DupIndex::new(existing);
    let fallback_user = default_user();
    let mut seen_in_batch = HashSet::new();

    for (_, val) in conn_values {
        match val {
            Value::Object(obj) => {
                if obj.contains_key("host") {
                    parse_finalshell_entry(&obj, &folders, &fallback_user, &dup_index, &mut seen_in_batch, &mut batch);
                } else if let Some(arr) = obj.get("connections").or_else(|| obj.get("items")).and_then(Value::as_array) {
                    for item in arr {
                        if let Some(child) = item.as_object() {
                            parse_finalshell_entry(child, &folders, &fallback_user, &dup_index, &mut seen_in_batch, &mut batch);
                        }
                    }
                } else if obj.contains_key("name") && obj.contains_key("parent_id") && !obj.contains_key("host") {
                    register_finalshell_folder(&obj, &mut folders);
                }
            }
            Value::Array(arr) => {
                for item in arr {
                    if let Some(obj) = item.as_object() {
                        parse_finalshell_entry(obj, &folders, &fallback_user, &dup_index, &mut seen_in_batch, &mut batch);
                    }
                }
            }
            _ => {}
        }
    }

    if batch.failed_passwords > 0 {
        batch.notes.push(match i18n::live() {
            Lang::ZhCn => format!(
                "{} 台主机的 FinalShell 密文无法自动解密，已按无密码导入（首次连接时填写即可）。",
                batch.failed_passwords
            ),
            Lang::En => format!(
                "{} FinalShell password(s) could not be decrypted automatically; enter them on first connect.",
                batch.failed_passwords
            ),
        });
    }
    Ok(batch)
}

fn register_finalshell_folder(
    obj: &serde_json::Map<String, Value>,
    folders: &mut HashMap<String, (String, Option<String>)>,
) {
    let Some(id) = json_str(obj, "id").filter(|s| !s.is_empty()) else {
        return;
    };
    let name = strip_ctrl(&json_str(obj, "name").unwrap_or_default());
    if name.is_empty() {
        return;
    }
    let parent = json_str(obj, "parent_id")
        .filter(|s| !s.is_empty() && s != "root" && s != "0");
    folders.insert(id, (name, parent));
}

fn resolve_finalshell_group(
    parent_id: Option<&str>,
    folders: &HashMap<String, (String, Option<String>)>,
) -> Option<String> {
    let mut cur = parent_id.filter(|s| !s.is_empty() && *s != "root" && *s != "0");
    let mut parts = Vec::new();
    let mut seen = HashSet::new();
    while let Some(id) = cur {
        if !seen.insert(id) || parts.len() >= 6 {
            break;
        }
        let Some((name, next)) = folders.get(id) else {
            break;
        };
        parts.push(name.as_str());
        cur = next.as_deref();
    }
    parts.reverse();
    normalize_source_group(&parts.join(" / "))
}

fn parse_finalshell_entry(
    obj: &serde_json::Map<String, Value>,
    folders: &HashMap<String, (String, Option<String>)>,
    fallback_user: &str,
    dup_index: &DupIndex,
    seen_in_batch: &mut HashSet<(Protocol, String, u16, String)>,
    batch: &mut ImportBatch,
) {
    if batch.candidates.len() >= MAX_IMPORT_HOSTS {
        batch.truncated = true;
        return;
    }
    let addr = strip_ctrl(&json_str(obj, "host").unwrap_or_default());
    if addr.is_empty() || !store::is_valid_host_addr(&addr) {
        return;
    }
    let conn_type = obj
        .get("conection_type")
        .or_else(|| obj.get("connection_type"))
        .or_else(|| obj.get("type"))
        .and_then(|v| {
            v.as_i64()
                .map(|n| n.to_string())
                .or_else(|| v.as_str().map(ToString::to_string))
        })
        .unwrap_or_default()
        .to_ascii_lowercase();
    let proto_str = json_str(obj, "protocol").unwrap_or_default().to_ascii_lowercase();
    let protocol = if conn_type == "101" || conn_type.contains("rdp") || proto_str == "rdp" {
        Protocol::Rdp
    } else if conn_type.is_empty()
        || conn_type == "100"
        || conn_type == "102"
        || conn_type.contains("ssh")
        || proto_str == "ssh"
    {
        Protocol::Ssh
    } else if conn_type.contains("telnet") || proto_str == "telnet" {
        Protocol::Telnet
    } else {
        batch.skipped_unsupported += 1;
        return;
    };

    let default_port = match protocol {
        Protocol::Rdp => 3389,
        Protocol::Telnet => 23,
        _ => 22,
    };
    let port = obj
        .get("port")
        .or_else(|| obj.get("remote_port"))
        .and_then(json_port)
        .unwrap_or(default_port);
    let user = strip_ctrl(
        &json_str(obj, "user_name")
            .or_else(|| json_str(obj, "username"))
            .or_else(|| json_str(obj, "user"))
            .unwrap_or_default(),
    );
    let user = if protocol == Protocol::Telnet {
        String::new()
    } else if user.is_empty() {
        fallback_user.to_string()
    } else {
        user
    };
    let name = strip_ctrl(&json_str(obj, "name").unwrap_or_default());
    let name = if name.is_empty() { addr.clone() } else { name };

    let key = (protocol, store::normalize_addr(&addr).to_ascii_lowercase(), port, user.clone());
    if !seen_in_batch.insert(key) {
        return;
    }

    let source_group = resolve_finalshell_group(
        json_str(obj, "parent_id").as_deref(),
        folders,
    );
    let auth_type = obj.get("authentication_type").and_then(Value::as_i64).unwrap_or(0);
    let key_hint = json_str(obj, "secret_key_id")
        .or_else(|| json_str(obj, "private_key"))
        .or_else(|| json_str(obj, "key_path"))
        .map(|s| strip_ctrl(&s))
        .filter(|s| !s.is_empty());

    let mut password = None;
    let raw_pw = json_str(obj, "password").unwrap_or_default();
    if !raw_pw.trim().is_empty() {
        if let Some(plain) = decrypt_finalshell_password(raw_pw.trim()) {
            password = Some(plain);
            batch.decrypted_passwords += 1;
        } else {
            batch.failed_passwords += 1;
        }
    }

    // FinalShell 真实 schema：authentication_type == 1 为密码认证，== 2 为公钥认证。
    let auth = if protocol == Protocol::Ssh
        && password.is_none()
        && (auth_type == 2 || (auth_type != 1 && key_hint.is_some()))
    {
        Auth::Key(key_hint.unwrap_or_default())
    } else {
        Auth::Password
    };
    let duplicate = dup_index.is_duplicate(protocol, &name, &addr, port, &user);
    let rdp = (protocol == Protocol::Rdp).then(RdpConfig::default);

    batch.candidates.push(ImportCandidate {
        name,
        addr,
        port,
        user,
        protocol,
        auth,
        source_group,
        jump_spec: None,
        jump_label: None,
        forward_agent: false,
        keepalive_secs: None,
        rdp,
        serial: None,
        password,
        totp: None,
        duplicate,
        auto_added_jump: false,
    });
}

/// 3. Xshell（`Sessions` 目录或 `.xsh` 文件）。
pub fn load_xshell(paths: &[PathBuf], existing: &[Host]) -> Result<ImportBatch> {
    let mut batch = ImportBatch::empty();
    let mut total_bytes = 0u64;
    let mut files_with_group: Vec<(PathBuf, Option<String>)> = Vec::new();
    for root in paths {
        if root.is_dir() {
            let mut found = Vec::new();
            let canon_root = fs::canonicalize(root).unwrap_or_else(|_| root.to_path_buf());
            walk_dir_bounded(&canon_root, &canon_root, 0, MAX_XSHELL_DEPTH, &["xsh"], &mut found, &mut batch.truncated);
            for path in found {
                let rel = path.strip_prefix(&canon_root).ok().and_then(Path::parent);
                let grp = rel.and_then(group_from_rel_path);
                files_with_group.push((path, grp));
            }
        } else if root.is_file() {
            files_with_group.push((root.clone(), None));
        }
    }
    if files_with_group.is_empty() {
        bail!(
            "{}",
            i18n::tr(
                "没有找到 Xshell 的 .xsh 会话文件",
                "No Xshell .xsh session files were found",
            )
        );
    }

    let dup_index = DupIndex::new(existing);
    let fallback_user = default_user();
    let mut seen_in_batch = HashSet::new();
    let mut had_password_hint = false;

    for (path, group) in files_with_group {
        if batch.candidates.len() >= MAX_IMPORT_HOSTS {
            batch.truncated = true;
            break;
        }
        let Ok(bytes) = read_bounded(&path, MAX_SINGLE_FILE_BYTES, &mut total_bytes) else {
            continue;
        };
        let Ok(text) = decode_text_bytes(&bytes, true) else {
            continue;
        };
        let sections = parse_ini_sections(&text);
        let conn = sections.get("connection");
        let auth_sec = sections.get("connection:authentication");
        let ssh_sec = sections.get("connection:ssh");
        let serial_sec = sections.get("serial");
        let proto_raw = ini_get(conn, "protocol").unwrap_or("SSH").to_ascii_uppercase();

        let protocol = match proto_raw.as_str() {
            "SSH" | "SSH2" => Protocol::Ssh,
            "SFTP" => Protocol::Sftp,
            "TELNET" => Protocol::Telnet,
            "SERIAL" => Protocol::Serial,
            _ => {
                batch.skipped_unsupported += 1;
                continue;
            }
        };
        let raw_name = path
            .file_stem()
            .and_then(|s| s.to_str())
            .map(strip_ctrl)
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| "Xshell".into());

        let (addr, port, user, serial) = if protocol == Protocol::Serial {
            let com = ini_get(serial_sec, "comport")
                .or_else(|| ini_get(conn, "host"))
                .map(strip_ctrl)
                .unwrap_or_default();
            if com.is_empty() || com.len() > 128 || com.chars().any(char::is_whitespace) {
                continue;
            }
            let baud = ini_get(serial_sec, "baudrate")
                .and_then(|s| s.parse::<u32>().ok())
                .unwrap_or(9600);
            let data_bits = ini_get(serial_sec, "databits")
                .and_then(|s| s.parse::<u8>().ok())
                .unwrap_or(8);
            let parity = match ini_get(serial_sec, "parity")
                .unwrap_or("")
                .to_ascii_lowercase()
                .as_str()
            {
                "1" | "odd" => SerialParity::Odd,
                "2" | "even" => SerialParity::Even,
                _ => SerialParity::None,
            };
            let stop_bits = match ini_get(serial_sec, "stopbits")
                .unwrap_or("")
                .to_ascii_lowercase()
                .as_str()
            {
                "2" | "2.0" => 2,
                _ => 1,
            };
            let flow = match ini_get(serial_sec, "flowcontrol")
                .unwrap_or("")
                .to_ascii_lowercase()
                .as_str()
            {
                "1" | "xonxoff" | "xon/xoff" | "software" => SerialFlow::XonXoff,
                "2" | "rtscts" | "rts/cts" | "hardware" => SerialFlow::RtsCts,
                _ => SerialFlow::None,
            };
            let mut cfg = SerialConfig { baud, data_bits, parity, stop_bits, flow };
            cfg.sanitize();
            (com, 0, String::new(), Some(cfg))
        } else {
            let host = strip_ctrl(ini_get(conn, "host").unwrap_or(""));
            if host.is_empty() || !store::is_valid_host_addr(&host) {
                continue;
            }
            let default_port = if protocol == Protocol::Telnet { 23 } else { 22 };
            let port = ini_get(conn, "port")
                .and_then(|s| s.trim().parse::<u16>().ok())
                .filter(|&p| p > 0)
                .unwrap_or(default_port);
            let user = if protocol == Protocol::Telnet {
                String::new()
            } else {
                let u = strip_ctrl(ini_get(auth_sec, "username").unwrap_or(""));
                if u.is_empty() { fallback_user.clone() } else { u }
            };
            (host, port, user, None)
        };

        let key = (protocol, store::normalize_addr(&addr).to_ascii_lowercase(), port, user.clone());
        if !seen_in_batch.insert(key) {
            continue;
        }
        let mut forward_agent = false;
        let auth = if matches!(protocol, Protocol::Ssh | Protocol::Sftp) {
            let method = ini_get(auth_sec, "method").unwrap_or("").to_ascii_lowercase();
            let use_agent = ini_get(auth_sec, "useauthagent")
                .or_else(|| ini_get(ssh_sec, "useauthagent"))
                .unwrap_or("0")
                == "1";
            forward_agent = protocol == Protocol::Ssh
                && ini_get(ssh_sec, "agentforwarding").unwrap_or("0") == "1";
            if use_agent {
                Auth::Agent
            } else if method == "publickey" || method == "public key" {
                let key_name = strip_ctrl(ini_get(auth_sec, "userkey").unwrap_or(""));
                Auth::Key(key_name)
            } else {
                if ini_get(auth_sec, "password").is_some_and(|s| !s.trim().is_empty()) {
                    had_password_hint = true;
                }
                Auth::Password
            }
        } else {
            Auth::Password
        };
        let duplicate = dup_index.is_duplicate(protocol, &raw_name, &addr, port, &user);
        batch.candidates.push(ImportCandidate {
            name: raw_name,
            addr,
            port,
            user,
            protocol,
            auth,
            source_group: group,
            jump_spec: None,
            jump_label: None,
            forward_agent,
            keepalive_secs: None,
            rdp: None,
            serial,
            password: None,
            totp: None,
            duplicate,
            auto_added_jump: false,
        });
    }

    if had_password_hint {
        batch.notes.push(
            i18n::tr(
                "Xshell 密码依赖本机系统凭据加密，出于安全考虑不尝试破解；请在首次连接时输入密码或改用 SSH 密钥。",
                "Xshell passwords are tied to Windows user credentials and are not decrypted; enter them on first connect or use an SSH key.",
            )
            .into(),
        );
    }
    Ok(batch)
}

/// 4. MobaXterm（`.mxtsessions` / `MobaXterm.ini`）。
pub fn load_mobaxterm(paths: &[PathBuf], existing: &[Host]) -> Result<ImportBatch> {
    let mut batch = ImportBatch::empty();
    let mut total_bytes = 0u64;
    let dup_index = DupIndex::new(existing);
    let fallback_user = default_user();
    let mut seen_in_batch = HashSet::new();
    let mut pending_jumps: Vec<(usize, Vec<String>)> = Vec::new();
    let mut had_portable_key_token = false;

    for path in paths {
        if batch.candidates.len() >= MAX_IMPORT_HOSTS {
            batch.truncated = true;
            break;
        }
        if !path.is_file() {
            continue;
        }
        let Ok(bytes) = read_bounded(path, MAX_SINGLE_FILE_BYTES, &mut total_bytes) else {
            continue;
        };
        let Ok(text) = decode_text_bytes(&bytes, true) else {
            continue;
        };
        let mut in_bookmarks = false;
        let mut current_group: Option<String> = None;

        for raw in text.lines() {
            let line = raw.trim();
            if line.is_empty() || line.starts_with(';') {
                continue;
            }
            if let Some(sec) = line.strip_prefix('[').and_then(|s| s.strip_suffix(']')) {
                let lower = sec.trim().to_ascii_lowercase();
                in_bookmarks = lower == "bookmarks" || lower.starts_with("bookmarks_");
                current_group = None;
                continue;
            }
            if !in_bookmarks {
                continue;
            }
            let Some((k, v)) = line.split_once('=') else {
                continue;
            };
            let key = k.trim();
            let val = v.trim();
            if key.eq_ignore_ascii_case("subrep") {
                current_group = normalize_source_group(&val.replace('\\', " / "));
                continue;
            }
            if key.eq_ignore_ascii_case("imgnum") {
                continue;
            }
            if batch.candidates.len() >= MAX_IMPORT_HOSTS {
                batch.truncated = true;
                break;
            }
            let Some(rest) = val.strip_prefix('#') else {
                continue;
            };
            let Some((header, body)) = rest.split_once('#') else {
                continue;
            };
            let Some((sub, fields_str)) = body.split_once('%') else {
                continue;
            };
            let protocol = match (header.trim(), sub.trim()) {
                ("109", "0") => Protocol::Ssh,
                ("98", "1") => Protocol::Telnet,
                ("91", "4") => Protocol::Rdp,
                ("140", "7") => Protocol::Sftp,
                _ => {
                    batch.skipped_unsupported += 1;
                    continue;
                }
            };
            let fields: Vec<&str> = fields_str.split('%').collect();
            let addr = strip_ctrl(fields.first().copied().unwrap_or(""));
            if addr.is_empty() || !store::is_valid_host_addr(&addr) {
                continue;
            }
            let default_port = match protocol {
                Protocol::Rdp => 3389,
                Protocol::Telnet => 23,
                _ => 22,
            };
            let port = fields
                .get(1)
                .and_then(|s| s.trim().parse::<u16>().ok())
                .filter(|&p| p > 0)
                .unwrap_or(default_port);
            let raw_user = strip_ctrl(fields.get(2).copied().unwrap_or(""));
            let user = if protocol == Protocol::Telnet {
                String::new()
            } else if raw_user.is_empty() {
                fallback_user.clone()
            } else {
                raw_user
            };
            let name = strip_ctrl(key);
            let name = if name.is_empty() { addr.clone() } else { name };
            let batch_key = (protocol, store::normalize_addr(&addr).to_ascii_lowercase(), port, user.clone());
            if !seen_in_batch.insert(batch_key) {
                continue;
            }

            let mut auth = Auth::Password;
            if matches!(protocol, Protocol::Ssh | Protocol::Sftp) {
                let raw_key = fields
                    .get(14)
                    .copied()
                    .unwrap_or("")
                    .split("__PIPE__")
                    .map(strip_ctrl)
                    .find(|s| !s.is_empty() && s != "0" && s != "-1" && s.parse::<u16>().is_err());
                if let Some(raw_key) = raw_key {
                    let key_path = normalize_mobaxterm_key(&raw_key, &mut had_portable_key_token);
                    auth = Auth::Key(key_path);
                }
            }

            let mut jump_label = None;
            if matches!(protocol, Protocol::Ssh | Protocol::Sftp) {
                let gw_indices = [(8usize, 9usize, 10usize), (7, 8, 9), (13, 14, 15)]
                    .into_iter()
                    .find(|&(hi, _, _)| {
                        let first = fields
                            .get(hi)
                            .copied()
                            .unwrap_or("")
                            .split("__PIPE__")
                            .next()
                            .map(strip_ctrl)
                            .unwrap_or_default();
                        looks_like_gateway_host(&first)
                    });
                if let Some((hi, pi, ui)) = gw_indices {
                    let gw_hosts = fields.get(hi).copied().unwrap_or("");
                    let gw_ports = fields.get(pi).copied().unwrap_or("");
                    let gw_users = fields.get(ui).copied().unwrap_or("");
                    let h_parts: Vec<&str> = gw_hosts.split("__PIPE__").collect();
                    let p_parts: Vec<&str> = gw_ports.split("__PIPE__").collect();
                    let u_parts: Vec<&str> = gw_users.split("__PIPE__").collect();
                    let mut chain = Vec::new();
                    for (i, gh) in h_parts.iter().enumerate() {
                        let gh = strip_ctrl(gh);
                        if !looks_like_gateway_host(&gh) {
                            continue;
                        }
                        let gp = p_parts
                            .get(i)
                            .and_then(|s| s.trim().parse::<u16>().ok())
                            .filter(|&p| p > 0)
                            .unwrap_or(22);
                        let gu = strip_ctrl(u_parts.get(i).copied().unwrap_or(""));
                        let gh_fmt = if gh.contains(':') && !gh.starts_with('[') {
                            format!("[{gh}]")
                        } else {
                            gh
                        };
                        let spec = if !gu.is_empty() {
                            format!("{gu}@{gh_fmt}:{gp}")
                        } else if gp != 22 {
                            format!("{gh_fmt}:{gp}")
                        } else {
                            gh_fmt
                        };
                        chain.push(spec);
                    }
                    if !chain.is_empty() {
                        jump_label = Some(chain.join(" → "));
                        pending_jumps.push((batch.candidates.len(), chain));
                    }
                }
            }

            let duplicate = dup_index.is_duplicate(protocol, &name, &addr, port, &user);
            let rdp = (protocol == Protocol::Rdp).then(RdpConfig::default);
            batch.candidates.push(ImportCandidate {
                name,
                addr,
                port,
                user,
                protocol,
                auth,
                source_group: current_group.clone(),
                jump_spec: None,
                jump_label,
                forward_agent: false,
                keepalive_secs: None,
                rdp,
                serial: None,
                password: None,
                totp: None,
                duplicate,
                auto_added_jump: false,
            });
        }
    }

    for (target_idx, chain) in pending_jumps {
        let target_name = batch.candidates[target_idx].name.clone();
        let default_user = batch.candidates[target_idx].user.clone();
        if let Some(last_spec) = ensure_jump_chain(
            &mut batch.candidates,
            &target_name,
            &chain,
            &default_user,
            &dup_index,
            &mut batch.truncated,
        ) {
            batch.candidates[target_idx].jump_spec = Some(last_spec);
        }
    }
    if had_portable_key_token {
        batch.notes.push(
            i18n::tr(
                "部分 MobaXterm 密钥路径包含 _CurrentDrive_ 或 _ProfileDir_ 占位符，导入后请核对私钥文件路径。",
                "Some MobaXterm key paths use _CurrentDrive_ or _ProfileDir_ placeholders. Verify the private key path after importing.",
            )
            .into(),
        );
    }
    Ok(batch)
}

fn looks_like_gateway_host(s: &str) -> bool {
    !s.is_empty()
        && s != "0"
        && s != "-1"
        && s.parse::<u16>().is_err()
        && store::is_valid_host_addr(s)
}

fn normalize_mobaxterm_key(raw: &str, had_token: &mut bool) -> String {
    if raw.contains("_CurrentDrive_") || raw.contains("_ProfileDir_") {
        *had_token = true;
    }
    raw.replace("_ProfileDir_", "~")
}

/// 5. 标准 CSV（RFC 4180，自动识别逗号/分号/制表符及中英表头）。
pub fn load_csv(path: &Path, existing: &[Host]) -> Result<ImportBatch> {
    let mut total_bytes = 0u64;
    let bytes = Zeroizing::new(read_bounded(path, MAX_SINGLE_FILE_BYTES, &mut total_bytes)?);
    let text_owned = Zeroizing::new(decode_text_bytes(&bytes, true)?);
    let text = text_owned.strip_prefix('\u{feff}').unwrap_or(text_owned.as_str());
    let delimiter = detect_csv_delimiter(text);
    let mut csv_truncated = false;
    let rows = parse_csv_rows(text, delimiter, MAX_IMPORT_HOSTS + 1, &mut csv_truncated);
    if rows.is_empty() {
        return Ok(ImportBatch::empty());
    }
    let header_map = map_csv_headers(&rows[0]);
    if !header_map.contains_key(&CsvCol::Addr) {
        bail!(
            "{}",
            i18n::tr(
                "CSV 表头缺少地址列（如 host / hostname / addr / 地址 / IP）",
                "CSV header is missing an address column (e.g. host, hostname, addr, or ip)",
            )
        );
    }

    let mut batch = ImportBatch::empty();
    batch.truncated = csv_truncated;
    let dup_index = DupIndex::new(existing);
    let fallback_user = default_user();
    let mut seen_in_batch = HashSet::new();
    let mut pending_jumps: Vec<(usize, Vec<String>)> = Vec::new();
    let mut bad_totp = 0usize;

    for row in rows.iter().skip(1) {
        if row.iter().all(|c| c.trim().is_empty()) {
            continue;
        }
        if batch.candidates.len() >= MAX_IMPORT_HOSTS {
            batch.truncated = true;
            break;
        }
        let col = |c: CsvCol| -> String {
            header_map
                .get(&c)
                .and_then(|&idx| row.get(idx))
                .map(|s| strip_ctrl(s))
                .unwrap_or_default()
        };
        let proto_raw = col(CsvCol::Protocol).to_ascii_lowercase();
        let protocol = match proto_raw.as_str() {
            "" | "ssh" | "ssh2" => Protocol::Ssh,
            "sftp" => Protocol::Sftp,
            "telnet" => Protocol::Telnet,
            "rdp" => Protocol::Rdp,
            "serial" | "com" | "console" => Protocol::Serial,
            _ => {
                batch.skipped_unsupported += 1;
                continue;
            }
        };
        let addr = col(CsvCol::Addr);
        if addr.is_empty() || !valid_host_or_serial(protocol, &addr) {
            continue;
        }
        let default_port = match protocol {
            Protocol::Rdp => 3389,
            Protocol::Telnet => 23,
            Protocol::Serial => 0,
            _ => 22,
        };
        let port = if protocol == Protocol::Serial {
            0
        } else {
            col(CsvCol::Port)
                .parse::<u16>()
                .ok()
                .filter(|&p| p > 0)
                .unwrap_or(default_port)
        };
        let user = if matches!(protocol, Protocol::Telnet | Protocol::Serial) {
            String::new()
        } else {
            let u = col(CsvCol::User);
            if u.is_empty() { fallback_user.clone() } else { u }
        };
        let name = {
            let n = col(CsvCol::Name);
            if n.is_empty() { addr.clone() } else { n }
        };
        let batch_key = (protocol, store::normalize_addr(&addr).to_ascii_lowercase(), port, user.clone());
        if !seen_in_batch.insert(batch_key) {
            continue;
        }
        let source_group = normalize_source_group(&col(CsvCol::Group));
        let key_path = col(CsvCol::Key);
        let auth_raw = col(CsvCol::Auth).to_ascii_lowercase();
        let auth = if matches!(protocol, Protocol::Ssh | Protocol::Sftp) {
            if auth_raw == "agent" || auth_raw.contains("代理") {
                Auth::Agent
            } else if auth_raw == "key"
                || auth_raw == "publickey"
                || auth_raw.contains("密钥")
                || auth_raw.contains("私钥")
                || !key_path.is_empty()
            {
                Auth::Key(key_path)
            } else {
                Auth::Password
            }
        } else {
            Auth::Password
        };

        let allow_csv_pw = matches!(protocol, Protocol::Rdp)
            || (matches!(protocol, Protocol::Ssh | Protocol::Sftp) && matches!(auth, Auth::Password));
        let raw_pw = header_map
            .get(&CsvCol::Password)
            .and_then(|&idx| row.get(idx))
            .map(|s| s.trim())
            .filter(|s| !s.is_empty() && !s.chars().any(char::is_control));
        let password = if allow_csv_pw {
            raw_pw.map(|s| Zeroizing::new(s.to_string()))
        } else {
            None
        };
        if password.is_some() {
            batch.decrypted_passwords += 1;
        }

        let raw_totp = header_map
            .get(&CsvCol::Totp)
            .and_then(|&idx| row.get(idx))
            .map(|s| s.trim())
            .filter(|s| !s.is_empty());
        let totp = if matches!(protocol, Protocol::Ssh | Protocol::Sftp) {
            if let Some(t) = raw_totp {
                match totp::validate_and_normalize(t) {
                    Ok(norm) => Some(Zeroizing::new(norm)),
                    Err(_) => {
                        bad_totp += 1;
                        None
                    }
                }
            } else {
                None
            }
        } else {
            None
        };

        let jump_raw = col(CsvCol::Jump);
        let jump_label = if matches!(protocol, Protocol::Ssh | Protocol::Sftp) && !jump_raw.is_empty()
        {
            let hops: Vec<String> = jump_raw
                .split(',')
                .map(str::trim)
                .filter(|s| !s.is_empty() && !s.chars().any(char::is_whitespace))
                .map(ToString::to_string)
                .collect();
            if !hops.is_empty() {
                let lbl = hops.join(" → ");
                pending_jumps.push((batch.candidates.len(), hops));
                Some(lbl)
            } else {
                None
            }
        } else {
            None
        };

        let duplicate = dup_index.is_duplicate(protocol, &name, &addr, port, &user);
        let rdp = (protocol == Protocol::Rdp).then(RdpConfig::default);
        let serial = (protocol == Protocol::Serial).then(SerialConfig::default);
        batch.candidates.push(ImportCandidate {
            name,
            addr,
            port,
            user,
            protocol,
            auth,
            source_group,
            jump_spec: None,
            jump_label,
            forward_agent: false,
            keepalive_secs: None,
            rdp,
            serial,
            password,
            totp,
            duplicate,
            auto_added_jump: false,
        });
    }

    for (target_idx, chain) in pending_jumps {
        let target_name = batch.candidates[target_idx].name.clone();
        let default_user = batch.candidates[target_idx].user.clone();
        if let Some(last_spec) = ensure_jump_chain(
            &mut batch.candidates,
            &target_name,
            &chain,
            &default_user,
            &dup_index,
            &mut batch.truncated,
        ) {
            batch.candidates[target_idx].jump_spec = Some(last_spec);
        }
    }
    if bad_totp > 0 {
        batch.notes.push(match i18n::live() {
            Lang::ZhCn => format!("{bad_totp} 条 CSV 里的 TOTP 密钥格式不正确，已忽略。"),
            Lang::En => format!("Ignored {bad_totp} invalid TOTP secret(s) in the CSV."),
        });
    }
    Ok(batch)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
enum CsvCol {
    Name,
    Addr,
    Port,
    User,
    Group,
    Protocol,
    Auth,
    Key,
    Password,
    Jump,
    Totp,
}

fn map_csv_headers(headers: &[String]) -> HashMap<CsvCol, usize> {
    let mut map = HashMap::new();
    for (idx, h) in headers.iter().enumerate() {
        let key: String = h
            .trim()
            .trim_start_matches('\u{feff}')
            .to_lowercase()
            .chars()
            .filter(|c| !matches!(c, ' ' | '_' | '-'))
            .collect();
        let col = match key.as_str() {
            "name" | "title" | "label" | "alias" | "名称" | "主机名" | "备注名" | "别名" => {
                Some(CsvCol::Name)
            }
            "host" | "hostname" | "addr" | "address" | "ip" | "server" | "地址" | "主机"
            | "ip地址" | "服务器" => Some(CsvCol::Addr),
            "port" | "端口" => Some(CsvCol::Port),
            "user" | "username" | "login" | "用户" | "用户名" | "账号" => Some(CsvCol::User),
            "group" | "folder" | "category" | "tag" | "分组" | "目录" | "文件夹" | "分类" => {
                Some(CsvCol::Group)
            }
            "protocol" | "proto" | "type" | "协议" | "类型" => Some(CsvCol::Protocol),
            "auth" | "authtype" | "method" | "认证" | "认证方式" | "登录方式" => {
                Some(CsvCol::Auth)
            }
            "key" | "keypath" | "identityfile" | "privatekey" | "私钥" | "密钥" | "密钥路径" => {
                Some(CsvCol::Key)
            }
            "password" | "pass" | "pwd" | "密码" => Some(CsvCol::Password),
            "jump" | "proxyjump" | "bastion" | "gateway" | "跳板" | "跳板机" | "堡垒机" => {
                Some(CsvCol::Jump)
            }
            "totp" | "otp" | "2fa" | "mfa" | "secret" | "动态码" | "二步验证" => {
                Some(CsvCol::Totp)
            }
            _ => None,
        };
        if let Some(c) = col {
            map.entry(c).or_insert(idx);
        }
    }
    map
}

fn detect_csv_delimiter(text: &str) -> char {
    let first_line = text.lines().next().unwrap_or("");
    let counts = [
        (',', first_line.matches(',').count()),
        (';', first_line.matches(';').count()),
        ('\t', first_line.matches('\t').count()),
    ];
    counts
        .into_iter()
        .max_by_key(|(_, n)| *n)
        .filter(|(_, n)| *n > 0)
        .map_or(',', |(ch, _)| ch)
}

fn parse_csv_rows(text: &str, delim: char, max_rows: usize, truncated: &mut bool) -> Vec<Vec<String>> {
    const MAX_COLS: usize = 64;
    let mut rows = Vec::new();
    let mut row = Vec::new();
    let mut field = String::new();
    let mut chars = text.chars().peekable();
    let mut in_quotes = false;

    let push_row = |rows: &mut Vec<Vec<String>>, mut r: Vec<String>, truncated: &mut bool| -> bool {
        if r.iter().all(|c| c.trim().is_empty()) {
            return true;
        }
        if rows.len() >= max_rows {
            *truncated = true;
            return false;
        }
        if r.len() > MAX_COLS {
            r.truncate(MAX_COLS);
        }
        rows.push(r);
        true
    };

    while let Some(ch) = chars.next() {
        if in_quotes {
            if ch == '"' {
                if chars.peek() == Some(&'"') {
                    chars.next();
                    field.push('"');
                } else {
                    in_quotes = false;
                }
            } else {
                field.push(ch);
            }
        } else if ch == '"' && field.is_empty() {
            in_quotes = true;
        } else if ch == delim {
            if row.len() < MAX_COLS {
                row.push(std::mem::take(&mut field));
            } else {
                field.clear();
            }
        } else if ch == '\r' {
            if chars.peek() == Some(&'\n') {
                chars.next();
            }
            if row.len() < MAX_COLS {
                row.push(std::mem::take(&mut field));
            } else {
                field.clear();
            }
            if !push_row(&mut rows, std::mem::take(&mut row), truncated) {
                return rows;
            }
        } else if ch == '\n' {
            if row.len() < MAX_COLS {
                row.push(std::mem::take(&mut field));
            } else {
                field.clear();
            }
            if !push_row(&mut rows, std::mem::take(&mut row), truncated) {
                return rows;
            }
        } else {
            field.push(ch);
        }
    }
    if !field.is_empty() || !row.is_empty() {
        if row.len() < MAX_COLS {
            row.push(field);
        }
        let _ = push_row(&mut rows, row, truncated);
    }
    rows
}

/// 保证跳板链上的每一跳都在候选或已有主机中，并按 OpenSSH 顺序（client → hop[0] → hop[1] → target）返回 target 应绑定的最后一跳。
fn ensure_jump_chain(
    candidates: &mut Vec<ImportCandidate>,
    target_name: &str,
    chain: &[String],
    default_user: &str,
    dup_index: &DupIndex,
    truncated: &mut bool,
) -> Option<JumpSpec> {
    let mut prev_spec: Option<JumpSpec> = None;
    let mut prev_label: Option<String> = None;
    let mut seen_in_chain: HashSet<String> = HashSet::new();
    seen_in_chain.insert(target_name.to_ascii_lowercase());
    for raw_hop in chain {
        let Some((spec, hop_name, hop_addr, hop_port, hop_user)) =
            parse_hop_token(raw_hop, default_user)
        else {
            continue;
        };
        if !seen_in_chain.insert(hop_name.to_ascii_lowercase()) {
            continue;
        }
        let existing_idx = candidates.iter().position(|c| match &spec {
            JumpSpec::Name(n) => c.name == *n && c.protocol == Protocol::Ssh,
            JumpSpec::Endpoint { addr, port, user } => {
                c.protocol == Protocol::Ssh
                    && (c.name == raw_hop.as_str()
                        || (store::normalize_addr(&c.addr).eq_ignore_ascii_case(addr)
                            && c.port == *port
                            && user.as_deref().is_none_or(|u| c.user == u)))
            }
        });
        let hop_idx = if let Some(idx) = existing_idx {
            Some(idx)
        } else if dup_index.has_ssh_target(&spec) {
            None
        } else if candidates.len() < MAX_IMPORT_HOSTS {
            let duplicate = dup_index.is_duplicate(Protocol::Ssh, &hop_name, &hop_addr, hop_port, &hop_user);
            candidates.push(ImportCandidate {
                name: hop_name.clone(),
                addr: hop_addr,
                port: hop_port,
                user: hop_user,
                protocol: Protocol::Ssh,
                auth: Auth::Password,
                source_group: None,
                jump_spec: None,
                jump_label: None,
                forward_agent: false,
                keepalive_secs: None,
                rdp: None,
                serial: None,
                password: None,
                totp: None,
                duplicate,
                auto_added_jump: true,
            });
            Some(candidates.len() - 1)
        } else {
            *truncated = true;
            None
        };
        if let (Some(idx), Some(prev)) = (hop_idx, &prev_spec)
            && candidates[idx].auto_added_jump
            && candidates[idx].jump_spec.is_none()
        {
            candidates[idx].jump_spec = Some(prev.clone());
            candidates[idx].jump_label = prev_label.clone();
        }
        prev_label = Some(hop_name);
        prev_spec = Some(spec);
    }
    prev_spec
}

fn parse_hop_token(raw: &str, default_user: &str) -> Option<(JumpSpec, String, String, u16, String)> {
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed.chars().any(|c| c.is_whitespace() || c.is_control()) {
        return None;
    }
    let (user_opt, host_port) = match trimmed.rsplit_once('@') {
        Some((u, hp)) if !u.is_empty() && !hp.is_empty() => (Some(u.to_string()), hp),
        _ => (None, trimmed),
    };
    let (addr, port_opt) = if let Some(rest) = host_port.strip_prefix('[') {
        match rest.split_once(']') {
            Some((ipv6, after)) => {
                let port = after.strip_prefix(':').and_then(|p| p.parse::<u16>().ok()).filter(|&p| p > 0);
                (ipv6.to_string(), port)
            }
            None => return None,
        }
    } else if host_port.matches(':').count() == 1 {
        match host_port.rsplit_once(':') {
            Some((h, p)) => (h.to_string(), p.parse::<u16>().ok().filter(|&p| p > 0)),
            None => (host_port.to_string(), None),
        }
    } else {
        (host_port.to_string(), None)
    };
    if !store::is_valid_host_addr(&addr) {
        return None;
    }
    let has_endpoint_syntax = user_opt.is_some() || port_opt.is_some();
    let port = port_opt.unwrap_or(22);
    let user = user_opt.clone().unwrap_or_else(|| default_user.to_string());
    let spec = if has_endpoint_syntax {
        JumpSpec::Endpoint {
            addr: store::normalize_addr(&addr).to_ascii_lowercase(),
            port,
            user: user_opt,
        }
    } else {
        JumpSpec::Name(trimmed.to_string())
    };
    Some((spec, trimmed.to_string(), addr, port, user))
}

/// 统一去重索引。
struct DupIndex {
    keys: HashSet<(Protocol, String, u16, String)>,
    names: HashSet<String>,
    ssh_hosts: Vec<(String, String, u16, String)>,
}

impl DupIndex {
    fn new(existing: &[Host]) -> Self {
        let mut keys = HashSet::new();
        let mut names = HashSet::new();
        let mut ssh_hosts = Vec::new();
        for h in existing {
            names.insert(h.name.clone());
            let addr_norm = store::normalize_addr(&h.addr).to_ascii_lowercase();
            let (p, u) = match h.protocol {
                Protocol::Serial => (0, String::new()),
                Protocol::Telnet => (h.port, String::new()),
                _ => (h.port, h.user.clone()),
            };
            keys.insert((h.protocol, addr_norm.clone(), p, u.clone()));
            if h.protocol == Protocol::Ssh {
                ssh_hosts.push((h.name.clone(), addr_norm, h.port, u));
            }
        }
        Self { keys, names, ssh_hosts }
    }

    fn is_duplicate(&self, protocol: Protocol, name: &str, addr: &str, port: u16, user: &str) -> bool {
        let addr_norm = store::normalize_addr(addr).to_ascii_lowercase();
        let (p, u) = match protocol {
            Protocol::Serial => (0, String::new()),
            Protocol::Telnet => (port, String::new()),
            _ => (port, user.to_string()),
        };
        self.keys.contains(&(protocol, addr_norm, p, u)) || self.names.contains(name)
    }

    fn has_ssh_target(&self, spec: &JumpSpec) -> bool {
        self.ssh_hosts.iter().any(|(name, addr, port, user)| match spec {
            JumpSpec::Name(n) => name == n,
            JumpSpec::Endpoint { addr: a, port: p, user: u } => {
                addr == a && *port == *p && u.as_deref().is_none_or(|want| user == want)
            }
        })
    }
}

/// 文本编码自动识别：UTF-8 BOM / UTF-16LE BOM / UTF-16BE BOM / UTF-8 / 可选 Latin-1。
fn decode_text_bytes(bytes: &[u8], allow_latin1: bool) -> Result<String> {
    if let Some(rest) = bytes.strip_prefix(&[0xEF, 0xBB, 0xBF]) {
        return String::from_utf8(rest.to_vec()).map_err(|_| anyhow::anyhow!("Invalid UTF-8"));
    }
    if let Some(rest) = bytes.strip_prefix(&[0xFF, 0xFE]) {
        if rest.len() % 2 != 0 {
            bail!("Invalid UTF-16LE byte length");
        }
        let units: Vec<u16> = rest
            .chunks_exact(2)
            .map(|c| u16::from_le_bytes([c[0], c[1]]))
            .collect();
        return String::from_utf16(&units).map_err(|_| anyhow::anyhow!("Invalid UTF-16LE"));
    }
    if let Some(rest) = bytes.strip_prefix(&[0xFE, 0xFF]) {
        if rest.len() % 2 != 0 {
            bail!("Invalid UTF-16BE byte length");
        }
        let units: Vec<u16> = rest
            .chunks_exact(2)
            .map(|c| u16::from_be_bytes([c[0], c[1]]))
            .collect();
        return String::from_utf16(&units).map_err(|_| anyhow::anyhow!("Invalid UTF-16BE"));
    }
    if let Ok(s) = std::str::from_utf8(bytes) {
        return Ok(s.to_string());
    }
    if allow_latin1 && !bytes.contains(&0) {
        return Ok(bytes.iter().map(|&b| b as char).collect());
    }
    bail!(
        "{}",
        i18n::tr(
            "文件编码无法识别（请使用 UTF-8 或 UTF-16 文本文件）",
            "Unsupported text encoding (use UTF-8 or UTF-16)",
        )
    )
}

fn collect_files(
    roots: &[PathBuf],
    max_depth: usize,
    exts: &[&str],
    truncated: &mut bool,
) -> Result<Vec<PathBuf>> {
    let mut out = Vec::new();
    for root in roots {
        if root.is_dir() {
            let canon_root = fs::canonicalize(root).unwrap_or_else(|_| root.to_path_buf());
            walk_dir_bounded(&canon_root, &canon_root, 0, max_depth, exts, &mut out, truncated);
        } else if root.is_file() {
            out.push(root.clone());
        }
    }
    out.sort();
    Ok(out)
}

fn walk_dir_bounded(
    canon_root: &Path,
    dir: &Path,
    depth: usize,
    max_depth: usize,
    exts: &[&str],
    out: &mut Vec<PathBuf>,
    truncated: &mut bool,
) {
    if depth > max_depth || out.len() >= MAX_DIR_FILES {
        if out.len() >= MAX_DIR_FILES {
            *truncated = true;
        }
        return;
    }
    let Ok(entries) = fs::read_dir(dir) else {
        return;
    };
    let mut items: Vec<PathBuf> = entries.filter_map(|e| e.ok().map(|e| e.path())).collect();
    items.sort();
    for path in items {
        if out.len() >= MAX_DIR_FILES {
            *truncated = true;
            return;
        }
        let Ok(meta) = fs::symlink_metadata(&path) else {
            continue;
        };
        if meta.file_type().is_symlink() {
            continue;
        }
        if meta.is_dir() {
            if let Ok(canon) = fs::canonicalize(&path)
                && canon.starts_with(canon_root)
            {
                walk_dir_bounded(canon_root, &path, depth + 1, max_depth, exts, out, truncated);
            }
        } else if meta.is_file() {
            let ext = path
                .extension()
                .and_then(|s| s.to_str())
                .unwrap_or("")
                .to_ascii_lowercase();
            if exts.iter().any(|want| *want == ext) {
                out.push(path);
            }
        }
    }
}

fn read_bounded(path: &Path, max_single: u64, total: &mut u64) -> Result<Vec<u8>> {
    let meta = fs::metadata(path).with_context(|| path.display().to_string())?;
    if !meta.is_file() || meta.len() > max_single || total.saturating_add(meta.len()) > MAX_DIR_TOTAL_BYTES {
        bail!("File exceeds safety limit");
    }
    let mut buf = Vec::new();
    File::open(path)?
        .take(max_single + 1)
        .read_to_end(&mut buf)?;
    let blen = buf.len() as u64;
    if blen > max_single || total.saturating_add(blen) > MAX_DIR_TOTAL_BYTES {
        bail!("File exceeds safety limit");
    }
    *total = total.saturating_add(blen);
    Ok(buf)
}

fn parse_ini_sections(text: &str) -> HashMap<String, HashMap<String, String>> {
    let mut sections: HashMap<String, HashMap<String, String>> = HashMap::new();
    let mut cur = String::new();
    for raw in text.lines() {
        let line = raw.trim();
        if line.is_empty() || line.starts_with(';') || line.starts_with('#') {
            continue;
        }
        if let Some(sec) = line.strip_prefix('[').and_then(|s| s.strip_suffix(']')) {
            cur = sec.trim().to_ascii_lowercase();
            continue;
        }
        if let Some((k, v)) = line.split_once('=') {
            sections
                .entry(cur.clone())
                .or_default()
                .insert(k.trim().to_ascii_lowercase(), v.trim().to_string());
        }
    }
    sections
}

fn ini_get<'a>(sec: Option<&'a HashMap<String, String>>, key: &str) -> Option<&'a str> {
    sec?.get(key).map(String::as_str)
}

fn group_from_rel_path(rel: &Path) -> Option<String> {
    let parts: Vec<String> = rel
        .components()
        .filter_map(|c| match c {
            std::path::Component::Normal(s) => {
                let text = strip_ctrl(&s.to_string_lossy());
                (!text.is_empty()).then_some(text)
            }
            _ => None,
        })
        .collect();
    normalize_source_group(&parts.join(" / "))
}

fn json_str(obj: &serde_json::Map<String, Value>, key: &str) -> Option<String> {
    obj.get(key).and_then(Value::as_str).map(ToString::to_string)
}

fn json_port(v: &Value) -> Option<u16> {
    let n = v
        .as_u64()
        .or_else(|| v.as_str().and_then(|s| s.trim().parse::<u64>().ok()))?;
    (1..=65535).contains(&n).then_some(n as u16)
}

fn strip_ctrl(s: &str) -> String {
    s.chars().filter(|c| !c.is_control()).collect::<String>().trim().to_string()
}

fn normalize_source_group(raw: &str) -> Option<String> {
    let cleaned = strip_ctrl(raw);
    if cleaned.is_empty() || i18n::is_reserved_default_group(&cleaned) || cleaned == DEFAULT_GROUP {
        return None;
    }
    Some(cleaned.chars().take(64).collect())
}

fn valid_host_or_serial(protocol: Protocol, addr: &str) -> bool {
    if protocol == Protocol::Serial {
        !addr.is_empty() && addr.len() <= 128 && !addr.chars().any(|c| c.is_whitespace() || c.is_control())
    } else {
        store::is_valid_host_addr(addr)
    }
}

fn default_user() -> String {
    std::env::var("USER")
        .or_else(|_| std::env::var("USERNAME"))
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "root".into())
}

// ---------------------------------------------------------------------------
// FinalShell 密码解密（纯 Rust 实现：JavaRandom + MD5 / Keccak-384 + DES-ECB/PKCS5）
// ---------------------------------------------------------------------------

struct JavaRandom {
    seed: u64,
}

impl JavaRandom {
    const MULT: u64 = 0x5DEE_CE66_D;
    const ADD: u64 = 0xB;
    const MASK: u64 = (1u64 << 48) - 1;

    fn new(seed: i64) -> Self {
        Self {
            seed: ((seed as u64) ^ Self::MULT) & Self::MASK,
        }
    }

    fn next(&mut self, bits: u32) -> u32 {
        self.seed = (self.seed.wrapping_mul(Self::MULT).wrapping_add(Self::ADD)) & Self::MASK;
        (self.seed >> (48 - bits)) as u32
    }

    fn next_long(&mut self) -> i64 {
        let hi = self.next(32) as i32 as i64;
        let lo = self.next(32) as i32 as i64;
        (hi << 32).wrapping_add(lo)
    }

    fn next_int(&mut self, bound: i32) -> Option<i32> {
        if bound <= 0 {
            return None;
        }
        if (bound & -bound) == bound {
            return Some(((bound as i64 * self.next(31) as i64) >> 31) as i32);
        }
        for _ in 0..1024 {
            let bits = self.next(31) as i32;
            let val = bits % bound;
            if bits.wrapping_sub(val).wrapping_add(bound - 1) >= 0 {
                return Some(val);
            }
        }
        None
    }
}

fn finalshell_key_material(head: &[u8; 8]) -> Option<Zeroizing<[u8; 64]>> {
    let div = JavaRandom::new(head[5] as i8 as i64).next_int(127)?;
    if div == 0 {
        return None;
    }
    let ks = 3_680_984_568_597_093_857i64 / (div as i64);
    let mut random = JavaRandom::new(ks);
    let t = head[0] as i8;
    for _ in 0..t {
        random.next_long();
    }
    let n = random.next_long();
    let mut r2 = JavaRandom::new(n);
    let ld = [
        head[4] as i8 as i64,
        r2.next_long(),
        head[7] as i8 as i64,
        head[3] as i8 as i64,
        r2.next_long(),
        head[1] as i8 as i64,
        random.next_long(),
        head[2] as i8 as i64,
    ];
    let mut out = Zeroizing::new([0u8; 64]);
    for (i, val) in ld.iter().enumerate() {
        out[i * 8..(i + 1) * 8].copy_from_slice(&val.to_be_bytes());
    }
    Some(out)
}

/// 尝试解密 FinalShell 配置里的 Base64 密文（依次尝试 MD5 与 Keccak-384 两种密钥派生）。
pub(crate) fn decrypt_finalshell_password(encoded: &str) -> Option<Zeroizing<String>> {
    let raw = Zeroizing::new(B64.decode(encoded.trim()).ok()?);
    if raw.len() < 16 || (raw.len() - 8) % 8 != 0 {
        return None;
    }
    let head: [u8; 8] = raw[..8].try_into().ok()?;
    let ct = &raw[8..];
    let material = finalshell_key_material(&head)?;

    let md5_key = Zeroizing::new(md5_digest(&*material));
    let mut k1 = Zeroizing::new([0u8; 8]);
    k1.copy_from_slice(&md5_key[..8]);
    if let Some(plain) = des_ecb_decrypt_pkcs5(ct, &k1) {
        return Some(plain);
    }

    let k384 = Zeroizing::new(keccak384_digest(&*material));
    let mut k2 = Zeroizing::new([0u8; 8]);
    k2.copy_from_slice(&k384[..8]);
    des_ecb_decrypt_pkcs5(ct, &k2)
}

fn des_ecb_decrypt_pkcs5(ct: &[u8], key: &[u8; 8]) -> Option<Zeroizing<String>> {
    let mut subkeys = Zeroizing::new(des_subkeys(key));
    let mut plain = Zeroizing::new(vec![0u8; ct.len()]);
    for (chunk_in, chunk_out) in ct.chunks_exact(8).zip(plain.chunks_exact_mut(8)) {
        let block = u64::from_be_bytes(chunk_in.try_into().ok()?);
        let dec = des_block(block, &subkeys, true);
        chunk_out.copy_from_slice(&dec.to_be_bytes());
    }
    subkeys.zeroize();
    let pad = *plain.last()? as usize;
    if pad == 0 || pad > 8 || pad > plain.len() {
        return None;
    }
    if !plain[plain.len() - pad..].iter().all(|&b| b as usize == pad) {
        return None;
    }
    let end = plain.len() - pad;
    let s = std::str::from_utf8(&plain[..end]).ok()?;
    if s.chars().any(|c| c.is_control()) {
        return None;
    }
    Some(Zeroizing::new(s.to_string()))
}

#[cfg(test)]
fn finalshell_encrypt_for_test(plain: &str, head: [u8; 8], use_keccak: bool) -> String {
    let material = finalshell_key_material(&head).unwrap();
    let mut key = [0u8; 8];
    if use_keccak {
        key.copy_from_slice(&keccak384_digest(&*material)[..8]);
    } else {
        key.copy_from_slice(&md5_digest(&*material)[..8]);
    }
    let subkeys = des_subkeys(&key);
    let mut data = plain.as_bytes().to_vec();
    let pad = 8 - (data.len() % 8);
    data.resize(data.len() + pad, pad as u8);
    let mut out = head.to_vec();
    for chunk in data.chunks_exact(8) {
        let block = u64::from_be_bytes(chunk.try_into().unwrap());
        out.extend_from_slice(&des_block(block, &subkeys, false).to_be_bytes());
    }
    let res = B64.encode(&out);
    data.zeroize();
    res
}

// --- 纯 Rust MD5 (RFC 1321) ---
fn md5_digest(input: &[u8]) -> [u8; 16] {
    const S: [u32; 64] = [
        7, 12, 17, 22, 7, 12, 17, 22, 7, 12, 17, 22, 7, 12, 17, 22,
        5, 9, 14, 20, 5, 9, 14, 20, 5, 9, 14, 20, 5, 9, 14, 20,
        4, 11, 16, 23, 4, 11, 16, 23, 4, 11, 16, 23, 4, 11, 16, 23,
        6, 10, 15, 21, 6, 10, 15, 21, 6, 10, 15, 21, 6, 10, 15, 21,
    ];
    const K: [u32; 64] = [
        0xd76aa478, 0xe8c7b756, 0x242070db, 0xc1bdceee, 0xf57c0faf, 0x4787c62a, 0xa8304613, 0xfd469501,
        0x698098d8, 0x8b44f7af, 0xffff5bb1, 0x895cd7be, 0x6b901122, 0xfd987193, 0xa679438e, 0x49b40821,
        0xf61e2562, 0xc040b340, 0x265e5a51, 0xe9b6c7aa, 0xd62f105d, 0x02441453, 0xd8a1e681, 0xe7d3fbc8,
        0x21e1cde6, 0xc33707d6, 0xf4d50d87, 0x455a14ed, 0xa9e3e905, 0xfcefa3f8, 0x676f02d9, 0x8d2a4c8a,
        0xfffa3942, 0x8771f681, 0x6d9d6122, 0xfde5380c, 0xa4beea44, 0x4bdecfa9, 0xf6bb4b60, 0xbebfbc70,
        0x289b7ec6, 0xeaa127fa, 0xd4ef3085, 0x04881d05, 0xd9d4d039, 0xe6db99e5, 0x1fa27cf8, 0xc4ac5665,
        0xf4292244, 0x432aff97, 0xab9423a7, 0xfc93a039, 0x655b59c3, 0x8f0ccc92, 0xffeff47d, 0x85845dd1,
        0x6fa87e4f, 0xfe2ce6e0, 0xa3014314, 0x4e0811a1, 0xf7537e82, 0xbd3af235, 0x2ad7d2bb, 0xeb86d391,
    ];
    let mut msg = input.to_vec();
    let bit_len = (input.len() as u64).wrapping_mul(8);
    msg.push(0x80);
    while msg.len() % 64 != 56 {
        msg.push(0);
    }
    msg.extend_from_slice(&bit_len.to_le_bytes());

    let (mut a0, mut b0, mut c0, mut d0) = (0x6745_2301u32, 0xefcd_ab89u32, 0x98ba_dcfeu32, 0x1032_5476u32);
    for chunk in msg.chunks_exact(64) {
        let mut m = [0u32; 16];
        for i in 0..16 {
            m[i] = u32::from_le_bytes(chunk[i * 4..i * 4 + 4].try_into().unwrap());
        }
        let (mut a, mut b, mut c, mut d) = (a0, b0, c0, d0);
        for i in 0..64 {
            let (f, g) = match i {
                0..=15 => ((b & c) | ((!b) & d), i),
                16..=31 => ((d & b) | ((!d) & c), (5 * i + 1) % 16),
                32..=47 => (b ^ c ^ d, (3 * i + 5) % 16),
                _ => (c ^ (b | (!d)), (7 * i) % 16),
            };
            let sum = f.wrapping_add(a).wrapping_add(K[i]).wrapping_add(m[g]);
            a = d;
            d = c;
            c = b;
            b = b.wrapping_add(sum.rotate_left(S[i]));
        }
        a0 = a0.wrapping_add(a);
        b0 = b0.wrapping_add(b);
        c0 = c0.wrapping_add(c);
        d0 = d0.wrapping_add(d);
    }
    msg.zeroize();
    let mut out = [0u8; 16];
    out[0..4].copy_from_slice(&a0.to_le_bytes());
    out[4..8].copy_from_slice(&b0.to_le_bytes());
    out[8..12].copy_from_slice(&c0.to_le_bytes());
    out[12..16].copy_from_slice(&d0.to_le_bytes());
    out
}

// --- 纯 Rust Keccak-384（原版 Keccak 域分隔字节 0x01，rate = 104 字节） ---
fn keccak384_digest(input: &[u8]) -> [u8; 48] {
    const RATE: usize = 104;
    const RC: [u64; 24] = [
        0x0000000000000001, 0x0000000000008082, 0x800000000000808a, 0x8000000080008000,
        0x000000000000808b, 0x0000000080000001, 0x8000000080008081, 0x8000000000008009,
        0x000000000000008a, 0x0000000000000088, 0x0000000080008009, 0x000000008000000a,
        0x000000008000808b, 0x800000000000008b, 0x8000000000008089, 0x8000000000008003,
        0x8000000000008002, 0x8000000000000080, 0x000000000000800a, 0x800000008000000a,
        0x8000000080008081, 0x8000000000008080, 0x0000000080000001, 0x8000000080008008,
    ];
    const RHO: [u32; 24] = [
        1, 3, 6, 10, 15, 21, 28, 36, 45, 55, 2, 14, 27, 41, 56, 8, 25, 43, 62, 18, 39, 61, 20, 44,
    ];
    const PI: [usize; 24] = [
        10, 7, 11, 17, 18, 3, 5, 16, 8, 21, 24, 4, 15, 23, 19, 13, 12, 2, 20, 14, 22, 9, 6, 1,
    ];
    let keccak_f = |st: &mut [u64; 25]| {
        for &rc in &RC {
            let mut c = [0u64; 5];
            for x in 0..5 {
                c[x] = st[x] ^ st[x + 5] ^ st[x + 10] ^ st[x + 15] ^ st[x + 20];
            }
            for x in 0..5 {
                let d = c[(x + 4) % 5] ^ c[(x + 1) % 5].rotate_left(1);
                for y in (0..25).step_by(5) {
                    st[x + y] ^= d;
                }
            }
            let mut t = st[1];
            for i in 0..24 {
                let j = PI[i];
                let tmp = st[j];
                st[j] = t.rotate_left(RHO[i]);
                t = tmp;
            }
            for y in (0..25).step_by(5) {
                let row = [st[y], st[y + 1], st[y + 2], st[y + 3], st[y + 4]];
                for x in 0..5 {
                    st[y + x] = row[x] ^ ((!row[(x + 1) % 5]) & row[(x + 2) % 5]);
                }
            }
            st[0] ^= rc;
        }
    };
    let mut state = [0u64; 25];
    let mut offset = 0usize;
    while input.len() - offset >= RATE {
        let block = &input[offset..offset + RATE];
        for i in 0..(RATE / 8) {
            state[i] ^= u64::from_le_bytes(block[i * 8..i * 8 + 8].try_into().unwrap());
        }
        keccak_f(&mut state);
        offset += RATE;
    }
    let mut tail = Zeroizing::new([0u8; RATE]);
    let rem = input.len() - offset;
    tail[..rem].copy_from_slice(&input[offset..]);
    tail[rem] ^= 0x01;
    tail[RATE - 1] ^= 0x80;
    for i in 0..(RATE / 8) {
        state[i] ^= u64::from_le_bytes(tail[i * 8..i * 8 + 8].try_into().unwrap());
    }
    keccak_f(&mut state);
    let mut out = [0u8; 48];
    for i in 0..6 {
        out[i * 8..i * 8 + 8].copy_from_slice(&state[i].to_le_bytes());
    }
    state.zeroize();
    out
}

// --- 纯 Rust DES（FIPS 46-3） ---
fn permute(val: u64, in_bits: u32, table: &[u8]) -> u64 {
    let mut out = 0u64;
    for &pos in table {
        let bit = (val >> (in_bits - pos as u32)) & 1;
        out = (out << 1) | bit;
    }
    out
}

fn des_subkeys(key_bytes: &[u8; 8]) -> [u64; 16] {
    const PC1: [u8; 56] = [
        57, 49, 41, 33, 25, 17, 9, 1, 58, 50, 42, 34, 26, 18,
        10, 2, 59, 51, 43, 35, 27, 19, 11, 3, 60, 52, 44, 36,
        63, 55, 47, 39, 31, 23, 15, 7, 62, 54, 46, 38, 30, 22,
        14, 6, 61, 53, 45, 37, 29, 21, 13, 5, 28, 20, 12, 4,
    ];
    const PC2: [u8; 48] = [
        14, 17, 11, 24, 1, 5, 3, 28, 15, 6, 21, 10,
        23, 19, 12, 4, 26, 8, 16, 7, 27, 20, 13, 2,
        41, 52, 31, 37, 47, 55, 30, 40, 51, 45, 33, 48,
        44, 49, 39, 56, 34, 53, 46, 42, 50, 36, 29, 32,
    ];
    const SHIFTS: [u32; 16] = [1, 1, 2, 2, 2, 2, 2, 2, 1, 2, 2, 2, 2, 2, 2, 1];
    let key = u64::from_be_bytes(*key_bytes);
    let cd = permute(key, 64, &PC1);
    let mut c = (cd >> 28) as u32 & 0x0FFF_FFFF;
    let mut d = cd as u32 & 0x0FFF_FFFF;
    let mut subkeys = [0u64; 16];
    for (i, &sh) in SHIFTS.iter().enumerate() {
        c = ((c << sh) | (c >> (28 - sh))) & 0x0FFF_FFFF;
        d = ((d << sh) | (d >> (28 - sh))) & 0x0FFF_FFFF;
        let combined = ((c as u64) << 28) | (d as u64);
        subkeys[i] = permute(combined, 56, &PC2);
    }
    subkeys
}

fn des_block(block: u64, subkeys: &[u64; 16], decrypt: bool) -> u64 {
    const IP: [u8; 64] = [
        58, 50, 42, 34, 26, 18, 10, 2, 60, 52, 44, 36, 28, 20, 12, 4,
        62, 54, 46, 38, 30, 22, 14, 6, 64, 56, 48, 40, 32, 24, 16, 8,
        57, 49, 41, 33, 25, 17, 9, 1, 59, 51, 43, 35, 27, 19, 11, 3,
        61, 53, 45, 37, 29, 21, 13, 5, 63, 55, 47, 39, 31, 23, 15, 7,
    ];
    const FP: [u8; 64] = [
        40, 8, 48, 16, 56, 24, 64, 32, 39, 7, 47, 15, 55, 23, 63, 31,
        38, 6, 46, 14, 54, 22, 62, 30, 37, 5, 45, 13, 53, 21, 61, 29,
        36, 4, 44, 12, 52, 20, 60, 28, 35, 3, 43, 11, 51, 19, 59, 27,
        34, 2, 42, 10, 50, 18, 58, 26, 33, 1, 41, 9, 49, 17, 57, 25,
    ];
    const E: [u8; 48] = [
        32, 1, 2, 3, 4, 5, 4, 5, 6, 7, 8, 9, 8, 9, 10, 11, 12, 13,
        12, 13, 14, 15, 16, 17, 16, 17, 18, 19, 20, 21, 20, 21, 22, 23, 24, 25,
        24, 25, 26, 27, 28, 29, 28, 29, 30, 31, 32, 1,
    ];
    const P: [u8; 32] = [
        16, 7, 20, 21, 29, 12, 28, 17, 1, 15, 23, 26, 5, 18, 31, 10,
        2, 8, 24, 14, 32, 27, 3, 9, 19, 13, 30, 6, 22, 11, 4, 25,
    ];
    const SBOX: [[u8; 64]; 8] = [
        [
            14, 4, 13, 1, 2, 15, 11, 8, 3, 10, 6, 12, 5, 9, 0, 7,
            0, 15, 7, 4, 14, 2, 13, 1, 10, 6, 12, 11, 9, 5, 3, 8,
            4, 1, 14, 8, 13, 6, 2, 11, 15, 12, 9, 7, 3, 10, 5, 0,
            15, 12, 8, 2, 4, 9, 1, 7, 5, 11, 3, 14, 10, 0, 6, 13,
        ],
        [
            15, 1, 8, 14, 6, 11, 3, 4, 9, 7, 2, 13, 12, 0, 5, 10,
            3, 13, 4, 7, 15, 2, 8, 14, 12, 0, 1, 10, 6, 9, 11, 5,
            0, 14, 7, 11, 10, 4, 13, 1, 5, 8, 12, 6, 9, 3, 2, 15,
            13, 8, 10, 1, 3, 15, 4, 2, 11, 6, 7, 12, 0, 5, 14, 9,
        ],
        [
            10, 0, 9, 14, 6, 3, 15, 5, 1, 13, 12, 7, 11, 4, 2, 8,
            13, 7, 0, 9, 3, 4, 6, 10, 2, 8, 5, 14, 12, 11, 15, 1,
            13, 6, 4, 9, 8, 15, 3, 0, 11, 1, 2, 12, 5, 10, 14, 7,
            1, 10, 13, 0, 6, 9, 8, 7, 4, 15, 14, 3, 11, 5, 2, 12,
        ],
        [
            7, 13, 14, 3, 0, 6, 9, 10, 1, 2, 8, 5, 11, 12, 4, 15,
            13, 8, 11, 5, 6, 15, 0, 3, 4, 7, 2, 12, 1, 10, 14, 9,
            10, 6, 9, 0, 12, 11, 7, 13, 15, 1, 3, 14, 5, 2, 8, 4,
            3, 15, 0, 6, 10, 1, 13, 8, 9, 4, 5, 11, 12, 7, 2, 14,
        ],
        [
            2, 12, 4, 1, 7, 10, 11, 6, 8, 5, 3, 15, 13, 0, 14, 9,
            14, 11, 2, 12, 4, 7, 13, 1, 5, 0, 15, 10, 3, 9, 8, 6,
            4, 2, 1, 11, 10, 13, 7, 8, 15, 9, 12, 5, 6, 3, 0, 14,
            11, 8, 12, 7, 1, 14, 2, 13, 6, 15, 0, 9, 10, 4, 5, 3,
        ],
        [
            12, 1, 10, 15, 9, 2, 6, 8, 0, 13, 3, 4, 14, 7, 5, 11,
            10, 15, 4, 2, 7, 12, 9, 5, 6, 1, 13, 14, 0, 11, 3, 8,
            9, 14, 15, 5, 2, 8, 12, 3, 7, 0, 4, 10, 1, 13, 11, 6,
            4, 3, 2, 12, 9, 5, 15, 10, 11, 14, 1, 7, 6, 0, 8, 13,
        ],
        [
            4, 11, 2, 14, 15, 0, 8, 13, 3, 12, 9, 7, 5, 10, 6, 1,
            13, 0, 11, 7, 4, 9, 1, 10, 14, 3, 5, 12, 2, 15, 8, 6,
            1, 4, 11, 13, 12, 3, 7, 14, 10, 15, 6, 8, 0, 5, 9, 2,
            6, 11, 13, 8, 1, 4, 10, 7, 9, 5, 0, 15, 14, 2, 3, 12,
        ],
        [
            13, 2, 8, 4, 6, 15, 11, 1, 10, 9, 3, 14, 5, 0, 12, 7,
            1, 15, 13, 8, 10, 3, 7, 4, 12, 5, 6, 11, 0, 14, 9, 2,
            7, 11, 4, 1, 9, 12, 14, 2, 0, 6, 10, 13, 15, 3, 5, 8,
            2, 1, 14, 7, 4, 10, 8, 13, 15, 12, 9, 0, 3, 5, 6, 11,
        ],
    ];
    let permuted = permute(block, 64, &IP);
    let mut l = (permuted >> 32) as u32;
    let mut r = permuted as u32;
    for i in 0..16 {
        let sk = if decrypt { subkeys[15 - i] } else { subkeys[i] };
        let expanded = permute(r as u64, 32, &E) ^ sk;
        let mut s_out = 0u32;
        for box_idx in 0..8 {
            let six = ((expanded >> (42 - box_idx * 6)) & 0x3F) as usize;
            let row = ((six & 0x20) >> 4) | (six & 0x01);
            let col = (six >> 1) & 0x0F;
            let val = SBOX[box_idx][row * 16 + col] as u32;
            s_out = (s_out << 4) | val;
        }
        let f = permute(s_out as u64, 32, &P) as u32;
        let next_r = l ^ f;
        l = r;
        r = next_r;
    }
    let combined = ((r as u64) << 32) | (l as u64);
    permute(combined, 64, &FP)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn hex(bytes: &[u8]) -> String {
        bytes.iter().map(|b| format!("{b:02x}")).collect()
    }

    #[test]
    fn verifies_pure_rust_des_md5_and_keccak384_vectors() {
        assert_eq!(hex(&md5_digest(b"")), "d41d8cd98f00b204e9800998ecf8427e");
        assert_eq!(hex(&md5_digest(b"abc")), "900150983cd24fb0d6963f7d28e17f72");
        assert_eq!(
            hex(&keccak384_digest(b"")),
            "2c23146a63a29acf99e73b88f8c24eaa7dc60aa771780ccc006afbfa8fe2479b2dd2b21362337441ac12b515911957ff"
        );
        let key = [0x13, 0x34, 0x57, 0x79, 0x9B, 0xBC, 0xDF, 0xF1];
        let sk = des_subkeys(&key);
        let ct = des_block(0x0123_4567_89AB_CDEF, &sk, false);
        assert_eq!(ct, 0x85E8_1354_0F0A_B405);
        assert_eq!(des_block(ct, &sk, true), 0x0123_4567_89AB_CDEF);
    }

    #[test]
    fn parses_finalshell_with_md5_keccak_and_bad_ciphertext() {
        let dir = std::env::temp_dir().join(format!("vt-mig-fs-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();

        fs::write(
            dir.join("f1_folder_config.json"),
            r#"{"id":"f1","name":"生产环境","parent_id":""}"#,
        )
        .unwrap();
        let pw_md5 = finalshell_encrypt_for_test("S3cret-v2!", [7, 2, 3, 4, 5, 9, 8, 1], false);
        let pw_k384 = finalshell_encrypt_for_test("S3cret-v3!", [11, 4, 6, 8, 2, 13, 5, 3], true);
        fs::write(
            dir.join("c1_connect_config.json"),
            serde_json::json!({
                "name": "fs-web",
                "host": "192.0.2.31",
                "port": 2222,
                "user_name": "deploy",
                "parent_id": "f1",
                "password": pw_md5,
            })
            .to_string(),
        )
        .unwrap();
        fs::write(
            dir.join("c2_connect_config.json"),
            serde_json::json!({
                "name": "fs-db",
                "host": "192.0.2.32",
                "port": 22,
                "user_name": "ops",
                "parent_id": "f1",
                "password": pw_k384,
            })
            .to_string(),
        )
        .unwrap();
        fs::write(
            dir.join("c3_connect_config.json"),
            serde_json::json!({
                "name": "fs-badpw",
                "host": "192.0.2.33",
                "port": 22,
                "user_name": "root",
                "password": "!!!not-base64!!!",
            })
            .to_string(),
        )
        .unwrap();
        fs::write(
            dir.join("c4_connect_config.json"),
            serde_json::json!({
                "name": "fs-win",
                "host": "198.51.100.40",
                "port": 3389,
                "user_name": "Admin",
                "conection_type": 101,
            })
            .to_string(),
        )
        .unwrap();

        let batch = load_finalshell(&[dir.clone()], &[]).unwrap();
        assert_eq!(batch.candidates.len(), 4);
        assert_eq!(batch.decrypted_passwords, 2);
        assert_eq!(batch.failed_passwords, 1);

        let web = batch.candidates.iter().find(|c| c.name == "fs-web").unwrap();
        assert_eq!(web.source_group.as_deref(), Some("生产环境"));
        assert_eq!(web.password.as_deref().map(String::as_str), Some("S3cret-v2!"));
        let db = batch.candidates.iter().find(|c| c.name == "fs-db").unwrap();
        assert_eq!(db.password.as_deref().map(String::as_str), Some("S3cret-v3!"));
        let bad = batch.candidates.iter().find(|c| c.name == "fs-badpw").unwrap();
        assert!(bad.password.is_none());
        let rdp = batch.candidates.iter().find(|c| c.name == "fs-win").unwrap();
        assert_eq!(rdp.protocol, Protocol::Rdp);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn parses_xshell_utf16_and_mobaxterm_and_csv() {
        let dir = std::env::temp_dir().join(format!("vt-mig-all-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(dir.join("Sessions/核心业务")).unwrap();

        let xsh = "[CONNECTION]\r\nProtocol=SSH\r\nHost=192.0.2.41\r\nPort=2200\r\n\
                   [CONNECTION:AUTHENTICATION]\r\nUserName=alice\r\nMethod=PublicKey\r\nUserKey=id_ed25519\r\n";
        let mut utf16 = vec![0xFFu8, 0xFEu8];
        for u in xsh.encode_utf16() {
            utf16.extend_from_slice(&u.to_le_bytes());
        }
        fs::write(dir.join("Sessions/核心业务/api.xsh"), utf16).unwrap();
        let xb = load_xshell(&[dir.join("Sessions")], &[]).unwrap();
        assert_eq!(xb.candidates.len(), 1);
        assert_eq!(xb.candidates[0].source_group.as_deref(), Some("核心业务"));
        assert_eq!(xb.candidates[0].auth, Auth::Key("id_ed25519".into()));

        let mxt = "[Bookmarks]\nSubRep=云端\\生产\nImgNum=42\n\
                   mxt-app=#109#0%192.0.2.50%22%deploy%%%%%%203.0.113.10%2222%ops%%%%~/.ssh/id_ed25519\n\
                   mxt-rdp=#91#4%198.51.100.51%3389%Admin\n\
                   mxt-sftp=#140#7%192.0.2.52%22%sftpuser\n";
        let mxt_path = dir.join("test.mxtsessions");
        fs::write(&mxt_path, mxt).unwrap();
        let mb = load_mobaxterm(&[mxt_path], &[]).unwrap();
        assert_eq!(mb.candidates.len(), 4); // 3 sessions + 1 synthesized jump hop
        let app = mb.candidates.iter().find(|c| c.name == "mxt-app").unwrap();
        assert_eq!(app.source_group.as_deref(), Some("云端 / 生产"));
        assert_eq!(app.auth, Auth::Key("~/.ssh/id_ed25519".into()));
        assert!(matches!(app.jump_spec, Some(JumpSpec::Endpoint { port: 2222, .. })));

        let csv_path = dir.join("hosts.csv");
        fs::write(
            &csv_path,
            "名称,地址,端口,用户,分组,跳板机,密码,二步验证\n\
             \"Web, 主节点\",192.0.2.60,22,ops,生产环境,jump.example.com,pw123,JBSWY3DPEHPK3PXP\n\
             bad-totp,192.0.2.61,22,ops,默认分组,,pw456,not-base32!\n",
        )
        .unwrap();
        let cb = load_csv(&csv_path, &[]).unwrap();
        assert_eq!(cb.candidates.len(), 3); // 2 csv + 1 synthesized jump
        let web = cb.candidates.iter().find(|c| c.name == "Web, 主节点").unwrap();
        assert_eq!(web.totp.as_deref().map(String::as_str), Some("JBSWY3DPEHPK3PXP"));
        assert_eq!(web.source_group.as_deref(), Some("生产环境"));
        let bad = cb.candidates.iter().find(|c| c.name == "bad-totp").unwrap();
        assert!(bad.source_group.is_none());
        assert!(bad.totp.is_none());
        assert_eq!(cb.notes.len(), 1);

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn enforces_review_fixes_finalshell_auth_csv_key_and_ipv6_gateway() {
        let dir = std::env::temp_dir().join(format!("vt-mig-rev-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();

        // FinalShell: authentication_type 1 (password) failed decrypt stays Password; 2 becomes Key.
        fs::write(
            dir.join("p1_connect_config.json"),
            r#"{"name":"fs-pw-fail","host":"192.0.2.71","port":22,"user_name":"ops","authentication_type":1,"password":"bad"}"#,
        )
        .unwrap();
        fs::write(
            dir.join("p2_connect_config.json"),
            r#"{"name":"fs-key","host":"192.0.2.72","port":22,"user_name":"ops","authentication_type":2,"secret_key_id":"prod-ed25519"}"#,
        )
        .unwrap();
        let fb = load_finalshell(&[dir.clone()], &[]).unwrap();
        let pw_fail = fb.candidates.iter().find(|c| c.name == "fs-pw-fail").unwrap();
        assert_eq!(pw_fail.auth, Auth::Password);
        let key_host = fb.candidates.iter().find(|c| c.name == "fs-key").unwrap();
        assert_eq!(key_host.auth, Auth::Key("prod-ed25519".into()));

        // MobaXterm IPv6 gateway must keep port 2222 and bracket address.
        let mxt = dir.join("v6.mxtsessions");
        fs::write(
            &mxt,
            "[Bookmarks]\nv6-app=#109#0%192.0.2.73%22%ops%%%%%%2001:db8::1%2222%jumpuser%%%%\n",
        )
        .unwrap();
        let mb = load_mobaxterm(&[mxt], &[]).unwrap();
        let v6_app = mb.candidates.iter().find(|c| c.name == "v6-app").unwrap();
        assert_eq!(
            v6_app.jump_spec,
            Some(JumpSpec::Endpoint {
                addr: "2001:db8::1".into(),
                port: 2222,
                user: Some("jumpuser".into()),
            })
        );

        // CSV row with Key auth + password must NOT store login password into key passphrase slot.
        let csv = dir.join("key_pw.csv");
        fs::write(
            &csv,
            "name,host,user,auth,key,password\n\
             k1,192.0.2.74,ops,key,~/.ssh/id_ed25519,should-not-become-passphrase\n",
        )
        .unwrap();
        let cb = load_csv(&csv, &[]).unwrap();
        assert_eq!(cb.candidates[0].auth, Auth::Key("~/.ssh/id_ed25519".into()));
        assert!(cb.candidates[0].password.is_none());

        let _ = fs::remove_dir_all(&dir);
    }
}
