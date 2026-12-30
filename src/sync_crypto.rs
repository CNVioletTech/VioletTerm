//! 端到端零知识加密与三向智能合并：
//! - 密钥派生：Argon2id（64 MiB, t=3, p=1）从用户主口令 + 16 字节随机盐派生 256 位对称密钥；
//! - 认证加密：AES-256-GCM（每次上传强制生成全新 12 字节随机 Nonce），AAD 绑定邮箱、盐、KDF 参数和密钥库标记；
//! - 密钥零化：派生密钥封装在 `Zeroizing<[u8; 32]>` 里，锁定或退出时自动覆写内存；
//! - 类型安全密钥库：同步的凭据只允许指向 Host / Proxy / AI 槽位，绝不允许触碰同步令牌或同步主口令。

use crate::{
    i18n::{self, Lang},
    secret::Slot,
    store::{
        AiConfig, Auth, DEFAULT_GROUP, ForwardRule, Host, Protocol, Proxy, ProxyKind, Settings,
        Shortcut, normalize_addr, normalize_ai_url,
    },
    theme::ThemeId,
};
use argon2::{Algorithm, Argon2, Params, Version};
use base64::{Engine as _, engine::general_purpose::STANDARD as B64};
use ring::{
    aead::{AES_256_GCM, Aad, LessSafeKey, Nonce, UnboundKey},
    digest::{SHA256, digest},
    rand::{SecureRandom as _, SystemRandom},
};
use serde::{Deserialize, Serialize};
use std::{
    collections::{HashMap, HashSet},
    fs,
    io::Write as _,
    path::{Path, PathBuf},
    sync::atomic::{AtomicU64, Ordering},
    time::{SystemTime, UNIX_EPOCH},
};
use zeroize::{Zeroize as _, Zeroizing};

pub const PAYLOAD_SCHEMA: u32 = 1;
pub const MIN_PASSPHRASE_CHARS: usize = 10;
pub const MAX_PASSPHRASE_BYTES: usize = 256;

/// KDF 参数（严格限定边界，防止恶意服务端下发超大内存参数造成客户端卡死/OOM）。
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct KdfParams {
    pub alg: String,
    pub m_kib: u32,
    pub t_cost: u32,
    pub p_cost: u32,
}

impl Default for KdfParams {
    fn default() -> Self {
        Self {
            alg: "argon2id".into(),
            m_kib: 65_536,
            t_cost: 3,
            p_cost: 1,
        }
    }
}

impl KdfParams {
    pub fn validate(&self) -> Result<(), String> {
        if self.alg != "argon2id" {
            return Err(i18n::tr("不支持的云端加密算法", "Unsupported cloud encryption algorithm").into());
        }
        if !(16_384..=131_072).contains(&self.m_kib)
            || !(2..=6).contains(&self.t_cost)
            || !(1..=4).contains(&self.p_cost)
        {
            return Err(i18n::tr(
                "云端加密参数超出安全允许范围，已拒绝解密",
                "Cloud encryption parameters exceed safe limits; decryption rejected",
            )
            .into());
        }
        Ok(())
    }

    pub fn canonical_str(&self) -> String {
        format!("{}:{}:{}:{}", self.alg, self.m_kib, self.t_cost, self.p_cost)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PassphraseStrength {
    Weak,
    Medium,
    Strong,
}

impl PassphraseStrength {
    pub fn label(self) -> &'static str {
        match self {
            Self::Weak => i18n::tr("偏弱", "Weak"),
            Self::Medium => i18n::tr("中等", "Medium"),
            Self::Strong => i18n::tr("强", "Strong"),
        }
    }
}

pub fn estimate_strength(passphrase: &str) -> PassphraseStrength {
    let len = passphrase.chars().count();
    let mut classes = 0u8;
    if passphrase.chars().any(|c| c.is_ascii_lowercase()) {
        classes += 1;
    }
    if passphrase.chars().any(|c| c.is_ascii_uppercase()) {
        classes += 1;
    }
    if passphrase.chars().any(|c| c.is_ascii_digit()) {
        classes += 1;
    }
    if passphrase
        .chars()
        .any(|c| !c.is_ascii_alphanumeric() && !c.is_control())
    {
        classes += 1;
    }
    if len >= 14 && classes >= 3 || len >= 18 && classes >= 2 {
        PassphraseStrength::Strong
    } else if len >= MIN_PASSPHRASE_CHARS && classes >= 2 {
        PassphraseStrength::Medium
    } else {
        PassphraseStrength::Weak
    }
}

pub fn validate_new_passphrase(passphrase: &str) -> Result<(), String> {
    let chars = passphrase.chars().count();
    if chars < MIN_PASSPHRASE_CHARS {
        return Err(match i18n::live() {
            Lang::ZhCn => format!("同步主口令至少需要 {MIN_PASSPHRASE_CHARS} 位"),
            Lang::En => format!("Sync passphrase must be at least {MIN_PASSPHRASE_CHARS} characters"),
        });
    }
    if passphrase.len() > MAX_PASSPHRASE_BYTES {
        return Err(i18n::tr(
            "同步主口令太长了（最多 256 字节）",
            "Sync passphrase is too long (max 256 bytes)",
        )
        .into());
    }
    Ok(())
}

/// 已解锁并保存在内存里的端到端加密密钥（Drop 时自动零化 32 字节密钥）。
#[derive(Clone)]
pub struct DerivedKey {
    key: Zeroizing<[u8; 32]>,
    pub salt_b64: String,
    pub kdf: KdfParams,
}

impl DerivedKey {
    pub(crate) fn key_bytes(&self) -> &[u8; 32] {
        &self.key
    }
}

impl std::fmt::Debug for DerivedKey {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("DerivedKey")
            .field("salt_b64", &self.salt_b64)
            .field("kdf", &self.kdf)
            .finish()
    }
}

pub fn generate_salt_b64() -> Result<String, String> {
    let rng = SystemRandom::new();
    let mut salt = [0u8; 16];
    rng.fill(&mut salt)
        .map_err(|_| i18n::tr("生成系统随机盐失败", "Failed to generate random salt").to_string())?;
    Ok(B64.encode(salt))
}

pub fn derive_key(passphrase: &str, salt_b64: &str, kdf: &KdfParams) -> Result<DerivedKey, String> {
    kdf.validate()?;
    if passphrase.is_empty() || passphrase.len() > MAX_PASSPHRASE_BYTES {
        return Err(i18n::tr("请输入有效的同步主口令", "Enter a valid sync passphrase").into());
    }
    let salt = B64.decode(salt_b64.trim()).map_err(|_| {
        i18n::tr("云端加密盐格式不对", "Invalid cloud encryption salt format").to_string()
    })?;
    if !(16..=64).contains(&salt.len()) {
        return Err(
            i18n::tr("云端加密盐长度异常", "Invalid cloud encryption salt length").into(),
        );
    }
    let params = Params::new(kdf.m_kib, kdf.t_cost, kdf.p_cost, Some(32)).map_err(|err| {
        match i18n::live() {
            Lang::ZhCn => format!("加密参数无效：{err}"),
            Lang::En => format!("Invalid encryption parameters: {err}"),
        }
    })?;
    let argon2 = Argon2::new(Algorithm::Argon2id, Version::V0x13, params);
    let mut key = Zeroizing::new([0u8; 32]);
    argon2
        .hash_password_into(passphrase.as_bytes(), &salt, &mut *key)
        .map_err(|err| match i18n::live() {
            Lang::ZhCn => format!("派生加密密钥失败：{err}"),
            Lang::En => format!("Failed to derive encryption key: {err}"),
        })?;
    Ok(DerivedKey {
        key,
        salt_b64: salt_b64.trim().to_string(),
        kdf: kdf.clone(),
    })
}

fn build_aad(email: &str, salt_b64: &str, kdf: &KdfParams, includes_secrets: bool) -> Vec<u8> {
    let email_norm = email.trim().to_ascii_lowercase();
    let kdf_canon = kdf.canonical_str();
    let mut aad = Vec::with_capacity(64 + email_norm.len() + salt_b64.len() + kdf_canon.len());
    // 固定 v1 端到端加密协议的 AAD 域分隔标签，严禁随品牌改名变更，以免老云端密文仓库解密失败。
    aad.extend_from_slice(b"ssh-tool-e2ee-v1\0");
    for part in [
        email_norm.as_bytes(),
        salt_b64.as_bytes(),
        kdf_canon.as_bytes(),
        if includes_secrets { b"1" } else { b"0" },
    ] {
        aad.extend_from_slice(&(part.len() as u32).to_be_bytes());
        aad.extend_from_slice(part);
    }
    aad
}

#[derive(Clone, Debug)]
pub struct EncryptedBlob {
    pub salt_b64: String,
    pub kdf_params: KdfParams,
    pub nonce_b64: String,
    pub ciphertext_b64: String,
}

pub fn encrypt_payload(
    derived: &DerivedKey,
    email: &str,
    payload: &SyncPayload,
    includes_secrets: bool,
) -> Result<EncryptedBlob, String> {
    let mut plain = Zeroizing::new(serde_json::to_vec(payload).map_err(|err| {
        match i18n::live() {
            Lang::ZhCn => format!("序列化同步数据失败：{err}"),
            Lang::En => format!("Failed to serialize sync data: {err}"),
        }
    })?);
    plain.reserve(AES_256_GCM.tag_len());
    let rng = SystemRandom::new();
    let mut nonce_bytes = [0u8; 12];
    rng.fill(&mut nonce_bytes).map_err(|_| {
        i18n::tr("生成随机加密 Nonce 失败", "Failed to generate encryption nonce").to_string()
    })?;
    let unbound = UnboundKey::new(&AES_256_GCM, &*derived.key).map_err(|_| {
        i18n::tr("初始化 AES-256-GCM 失败", "Failed to initialize AES-256-GCM").to_string()
    })?;
    let key = LessSafeKey::new(unbound);
    let aad = build_aad(email, &derived.salt_b64, &derived.kdf, includes_secrets);
    key.seal_in_place_append_tag(
        Nonce::assume_unique_for_key(nonce_bytes),
        Aad::from(aad.as_slice()),
        &mut *plain,
    )
    .map_err(|_| i18n::tr("加密同步数据失败", "Failed to encrypt sync data").to_string())?;
    Ok(EncryptedBlob {
        salt_b64: derived.salt_b64.clone(),
        kdf_params: derived.kdf.clone(),
        nonce_b64: B64.encode(nonce_bytes),
        ciphertext_b64: B64.encode(&*plain),
    })
}

pub fn decrypt_payload(
    derived: &DerivedKey,
    email: &str,
    nonce_b64: &str,
    ciphertext_b64: &str,
    includes_secrets: bool,
) -> Result<SyncPayload, String> {
    let nonce_raw = B64.decode(nonce_b64.trim()).map_err(|_| {
        i18n::tr(
            "云端密文 Nonce 格式不对",
            "Invalid cloud ciphertext nonce format",
        )
        .to_string()
    })?;
    let nonce_bytes: [u8; 12] = nonce_raw.try_into().map_err(|_| {
        i18n::tr(
            "云端密文 Nonce 长度不对",
            "Invalid cloud ciphertext nonce length",
        )
        .to_string()
    })?;
    let mut buf = Zeroizing::new(B64.decode(ciphertext_b64.trim()).map_err(|_| {
        i18n::tr("云端密文格式不对", "Invalid cloud ciphertext format").to_string()
    })?);
    let unbound = UnboundKey::new(&AES_256_GCM, &*derived.key).map_err(|_| {
        i18n::tr("初始化解密器失败", "Failed to initialize decryptor").to_string()
    })?;
    let key = LessSafeKey::new(unbound);
    let aad = build_aad(email, &derived.salt_b64, &derived.kdf, includes_secrets);
    let opened = key
        .open_in_place(
            Nonce::assume_unique_for_key(nonce_bytes),
            Aad::from(aad.as_slice()),
            &mut *buf,
        )
        .map_err(|_| {
            i18n::tr(
                "主口令不对，无法解密云端数据，请核对大小写后再试",
                "Incorrect passphrase. Unable to decrypt cloud data — check letter case and try again",
            )
            .to_string()
        })?;
    let payload: SyncPayload = serde_json::from_slice(opened).map_err(|err| match i18n::live() {
        Lang::ZhCn => format!("云端解密后的数据格式不兼容：{err}"),
        Lang::En => format!("Incompatible decrypted cloud data format: {err}"),
    })?;
    if payload.schema != PAYLOAD_SCHEMA {
        return Err(match i18n::live() {
            Lang::ZhCn => format!("不支持的云端数据版本（schema {}）", payload.schema),
            Lang::En => format!("Unsupported cloud data version (schema {})", payload.schema),
        });
    }
    Ok(payload)
}

/// 类型安全的密钥引用：仅允许指向主机、代理或 AI 模型槽位，绝不能写回同步令牌或主口令。
#[derive(Clone, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum SecretRef {
    Host {
        protocol: Protocol,
        addr: String,
        port: u16,
        user: String,
        auth: Auth,
    },
    Totp {
        addr: String,
        port: u16,
        user: String,
    },
    Proxy {
        kind: ProxyKind,
        addr: String,
        port: u16,
        user: String,
    },
    Ai {
        base_url: String,
    },
}

impl SecretRef {
    pub fn from_host(host: &Host) -> Self {
        Self::Host {
            protocol: host.protocol,
            addr: normalize_addr(&host.addr).to_ascii_lowercase(),
            port: host.port,
            user: host.user.clone(),
            auth: host.auth.clone(),
        }
    }

    pub fn from_totp(host: &Host) -> Self {
        Self::Totp {
            addr: normalize_addr(&host.addr).to_ascii_lowercase(),
            port: host.port,
            user: host.user.clone(),
        }
    }

    pub fn from_proxy(proxy: &Proxy) -> Self {
        Self::Proxy {
            kind: proxy.kind,
            addr: normalize_addr(&proxy.addr).to_ascii_lowercase(),
            port: proxy.port,
            user: proxy.user.clone(),
        }
    }

    pub fn from_ai(base_url: &str) -> Self {
        Self::Ai {
            base_url: normalize_ai_url(base_url),
        }
    }

    pub fn to_slot(&self) -> Slot {
        match self {
            Self::Host {
                protocol,
                addr,
                port,
                user,
                auth,
            } => {
                let probe = Host {
                    id: 0,
                    name: String::new(),
                    addr: addr.clone(),
                    port: *port,
                    user: user.clone(),
                    group: DEFAULT_GROUP.into(),
                    protocol: *protocol,
                    proxy_id: None,
                    auth: auth.clone(),
                    serial: None,
                    rdp: None,
                    ssh: None,
                    remember: true,
                    last: None,
                };
                Slot::of(&probe)
            }
            Self::Totp { addr, port, user } => {
                let probe = Host {
                    id: 0,
                    name: String::new(),
                    addr: addr.clone(),
                    port: *port,
                    user: user.clone(),
                    group: DEFAULT_GROUP.into(),
                    protocol: Protocol::Ssh,
                    proxy_id: None,
                    auth: Auth::Password,
                    serial: None,
                    rdp: None,
                    ssh: None,
                    remember: false,
                    last: None,
                };
                Slot::of_totp(&probe)
            }
            Self::Proxy {
                kind,
                addr,
                port,
                user,
            } => {
                let probe = Proxy {
                    id: 0,
                    name: String::new(),
                    kind: *kind,
                    addr: addr.clone(),
                    port: *port,
                    user: user.clone(),
                    has_password: true,
                };
                Slot::of_proxy(&probe)
            }
            Self::Ai { base_url } => Slot::of_ai(base_url),
        }
    }
}

#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SyncedSecret {
    pub target: SecretRef,
    pub value: String,
}

impl std::fmt::Debug for SyncedSecret {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SyncedSecret")
            .field("target", &self.target)
            .field("value", &"<redacted>")
            .finish()
    }
}

impl Drop for SyncedSecret {
    fn drop(&mut self) {
        self.value.zeroize();
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct SyncedSettings {
    pub font_size: Option<u8>,
    pub follow_system: bool,
    pub theme: ThemeId,
    pub light_theme: ThemeId,
    pub dark_theme: ThemeId,
    #[serde(default = "default_true")]
    pub copy_on_select: bool,
    #[serde(default = "default_true")]
    pub osc52_clipboard: bool,
    #[serde(default = "default_true")]
    pub click_open_url: bool,
    #[serde(default = "default_true")]
    pub sftp_show_hidden: bool,
    #[serde(default)]
    pub sftp_follow_terminal: bool,
    #[serde(default)]
    pub sftp_edit_mode: crate::store::SftpEditMode,
    #[serde(default)]
    pub term_ask_download_dir: bool,
    #[serde(default = "default_true")]
    pub term_ghost_text: bool,
    #[serde(default = "default_true")]
    pub term_highlight: bool,
    #[serde(default = "crate::store::default_highlight_rules")]
    pub highlight_rules: Vec<crate::store::HighlightRule>,
    pub ai: AiConfig,
}

const fn default_true() -> bool {
    true
}

impl Default for SyncedSettings {
    fn default() -> Self {
        Self::from_settings(&Settings::default())
    }
}

impl SyncedSettings {
    pub fn from_settings(s: &Settings) -> Self {
        Self {
            font_size: s.font_size,
            follow_system: s.follow_system,
            theme: s.theme,
            light_theme: s.light_theme,
            dark_theme: s.dark_theme,
            copy_on_select: s.copy_on_select,
            osc52_clipboard: s.osc52_clipboard,
            click_open_url: s.click_open_url,
            sftp_show_hidden: s.sftp_show_hidden,
            sftp_follow_terminal: s.sftp_follow_terminal,
            sftp_edit_mode: s.sftp_edit_mode,
            term_ask_download_dir: s.term_ask_download_dir,
            term_ghost_text: s.term_ghost_text,
            term_highlight: s.term_highlight,
            highlight_rules: s.highlight_rules.clone(),
            ai: s.ai.clone(),
        }
    }

    pub fn apply_into(&self, dst: &mut Settings) {
        dst.font_size = self.font_size.map(|sz| sz.clamp(10, 28));
        dst.follow_system = self.follow_system;
        dst.theme = self.theme;
        dst.light_theme = if self.light_theme.is_dark() {
            ThemeId::Cloud
        } else {
            self.light_theme
        };
        dst.dark_theme = if self.dark_theme.is_dark() {
            self.dark_theme
        } else {
            ThemeId::Deepsea
        };
        dst.copy_on_select = self.copy_on_select;
        dst.osc52_clipboard = self.osc52_clipboard;
        dst.click_open_url = self.click_open_url;
        dst.sftp_show_hidden = self.sftp_show_hidden;
        dst.sftp_follow_terminal = self.sftp_follow_terminal;
        dst.sftp_edit_mode = self.sftp_edit_mode;
        dst.term_ask_download_dir = self.term_ask_download_dir;
        dst.term_ghost_text = self.term_ghost_text;
        dst.term_highlight = self.term_highlight;
        dst.highlight_rules = self.highlight_rules.clone();
        crate::store::sanitize_highlight_rules(&mut dst.highlight_rules);
        dst.ai = self.ai.clone();
        dst.ai.sanitize();
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SyncPayload {
    pub schema: u32,
    pub exported_at: u64,
    #[serde(default)]
    pub groups: Vec<String>,
    #[serde(default)]
    pub hosts: Vec<Host>,
    #[serde(default)]
    pub proxies: Vec<Proxy>,
    #[serde(default)]
    pub forwards: Vec<ForwardRule>,
    #[serde(default)]
    pub shortcuts: Vec<Shortcut>,
    #[serde(default)]
    pub settings: SyncedSettings,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub secrets: Option<Vec<SyncedSecret>>,
}

impl SyncPayload {
    pub fn now_secs() -> u64 {
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0, |d| d.as_secs())
    }
}

/// 计算配置内容的稳定指纹（忽略 `exported_at` 时间戳和可选密钥库），用来判断本机自上次同步后有没有实际改动。
pub fn payload_fingerprint(payload: &SyncPayload) -> String {
    let mut normalized = payload.clone();
    normalized.exported_at = 0;
    normalized.secrets = None;
    let bytes = Zeroizing::new(serde_json::to_vec(&normalized).unwrap_or_default());
    let d = digest(&SHA256, &bytes);
    let mut out = String::with_capacity(64);
    for b in d.as_ref() {
        use std::fmt::Write as _;
        let _ = write!(&mut out, "{b:02x}");
    }
    out
}

/// 三向/加法智能合并：两边新增的主机、分组、代理、转发和快捷命令都保留，同条目以较新的为准。
pub fn merge_payloads(
    local: &SyncPayload,
    remote: &SyncPayload,
    include_secrets: bool,
) -> SyncPayload {
    // 1. 分组并集（去空白与重复）
    let mut groups: Vec<String> = Vec::new();
    let mut seen_groups = HashSet::new();
    for g in local.groups.iter().chain(remote.groups.iter()) {
        let trimmed = g.trim();
        if trimmed != DEFAULT_GROUP && !trimmed.is_empty() && seen_groups.insert(trimmed.to_string())
        {
            groups.push(trimmed.to_string());
        }
    }

    // 2. 代理按 (kind, addr, port, user) 合并，建立本机/远端代理 ID 映射表
    type ProxyKey = (ProxyKind, String, u16, String);
    let proxy_key = |p: &Proxy| -> ProxyKey {
        (
            p.kind,
            normalize_addr(&p.addr).to_ascii_lowercase(),
            p.port,
            p.user.clone(),
        )
    };
    let mut proxies: Vec<Proxy> = Vec::new();
    let mut proxy_by_key: HashMap<ProxyKey, u64> = HashMap::new();
    let mut next_pid = 1u64;
    let mut local_proxy_map: HashMap<u64, u64> = HashMap::new();
    let mut remote_proxy_map: HashMap<u64, u64> = HashMap::new();
    let mut proxy_key_by_new_id: HashMap<u64, ProxyKey> = HashMap::new();

    for p in &local.proxies {
        let k = proxy_key(p);
        let id = next_pid;
        next_pid += 1;
        proxy_by_key.insert(k.clone(), id);
        proxy_key_by_new_id.insert(id, k);
        local_proxy_map.insert(p.id, id);
        proxies.push(Proxy { id, ..p.clone() });
    }
    for p in &remote.proxies {
        let k = proxy_key(p);
        if let Some(&existing_id) = proxy_by_key.get(&k) {
            remote_proxy_map.insert(p.id, existing_id);
        } else {
            let id = next_pid;
            next_pid += 1;
            proxy_by_key.insert(k.clone(), id);
            proxy_key_by_new_id.insert(id, k);
            remote_proxy_map.insert(p.id, id);
            proxies.push(Proxy { id, ..p.clone() });
        }
    }

    // 3. 主机按逻辑端点 + 代理身份 + 认证方式合并，同名端点保留较新 `last`（平手按导出时间），并重映射 proxy_id
    let auth_disc = |a: &Auth| match a {
        Auth::Password => 0u8,
        Auth::Key(_) => 1u8,
        Auth::Agent => 2u8,
    };
    let host_key = |h: &Host, mapped_pid: Option<u64>| {
        let pkey = mapped_pid.and_then(|pid| proxy_key_by_new_id.get(&pid).cloned());
        match h.protocol {
            Protocol::Serial => (
                Protocol::Serial,
                h.addr.trim().to_ascii_lowercase(),
                0u16,
                String::new(),
                None,
                0u8,
            ),
            Protocol::Telnet => (
                Protocol::Telnet,
                normalize_addr(&h.addr).to_ascii_lowercase(),
                h.port,
                String::new(),
                pkey,
                0u8,
            ),
            _ => (
                h.protocol,
                normalize_addr(&h.addr).to_ascii_lowercase(),
                h.port,
                h.user.clone(),
                pkey,
                auth_disc(&h.auth),
            ),
        }
    };
    let normalize_group = |raw: &str, seen: &mut HashSet<String>, out: &mut Vec<String>| -> String {
        let g = raw.trim();
        if g.is_empty() || g == DEFAULT_GROUP {
            DEFAULT_GROUP.into()
        } else {
            let s = g.to_string();
            if seen.insert(s.clone()) {
                out.push(s.clone());
            }
            s
        }
    };
    let mut hosts: Vec<Host> = Vec::new();
    let mut host_idx_by_key = HashMap::new();
    let mut local_host_map: HashMap<u64, u64> = HashMap::new();
    let mut remote_host_map: HashMap<u64, u64> = HashMap::new();
    let mut host_from_remote: Vec<bool> = Vec::new();
    let mut next_hid = 1u64;

    for h in &local.hosts {
        let mapped_pid = h.proxy_id.and_then(|pid| local_proxy_map.get(&pid).copied());
        let k = host_key(h, mapped_pid);
        let id = next_hid;
        next_hid += 1;
        let idx = hosts.len();
        host_idx_by_key.insert(k, idx);
        local_host_map.insert(h.id, id);
        let mut copy = h.clone();
        copy.id = id;
        copy.proxy_id = mapped_pid;
        copy.group = normalize_group(&copy.group, &mut seen_groups, &mut groups);
        hosts.push(copy);
        host_from_remote.push(false);
    }
    for h in &remote.hosts {
        let rem_proxy = h.proxy_id.and_then(|pid| remote_proxy_map.get(&pid).copied());
        let k = host_key(h, rem_proxy);
        if let Some(&idx) = host_idx_by_key.get(&k) {
            let existing_id = hosts[idx].id;
            remote_host_map.insert(h.id, existing_id);
            let local_ts = hosts[idx].last.unwrap_or(0);
            let remote_ts = h.last.unwrap_or(0);
            let remote_wins =
                remote_ts > local_ts || (remote_ts == local_ts && remote.exported_at > local.exported_at);
            if remote_wins {
                let mut chosen = h.clone();
                chosen.id = existing_id;
                chosen.proxy_id = rem_proxy;
                chosen.group = normalize_group(&chosen.group, &mut seen_groups, &mut groups);
                hosts[idx] = chosen;
                host_from_remote[idx] = true;
            }
        } else {
            let id = next_hid;
            next_hid += 1;
            host_idx_by_key.insert(k, hosts.len());
            remote_host_map.insert(h.id, id);
            let mut copy = h.clone();
            copy.id = id;
            copy.proxy_id = rem_proxy;
            copy.group = normalize_group(&copy.group, &mut seen_groups, &mut groups);
            hosts.push(copy);
            host_from_remote.push(true);
        }
    }

    // 第二遍重映射每台主机的跳板机引用 `ssh.jump_id`，指向合并后的真实主机编号，并校验无环/协议合法。
    for (idx, host) in hosts.iter_mut().enumerate() {
        let map = if host_from_remote[idx] {
            &remote_host_map
        } else {
            &local_host_map
        };
        if let Some(mut opts) = host.ssh.take() {
            opts.jump_id = opts
                .jump_id
                .and_then(|old_jid| map.get(&old_jid).copied())
                .filter(|&new_jid| new_jid != host.id);
            host.ssh = opts.normalized();
        }
    }
    crate::store::sanitize_jump_chains(&mut hosts);

    // 4. 端口转发按 (host_id, kind, bind_addr, bind_port, target_addr, target_port) 去重合并
    let mut forwards: Vec<ForwardRule> = Vec::new();
    let mut seen_fwds = HashSet::new();
    let mut next_fid = 1u64;
    let push_fwd = |f: &ForwardRule,
                    hmap: &HashMap<u64, u64>,
                    seen: &mut HashSet<_>,
                    out: &mut Vec<ForwardRule>,
                    next_fid: &mut u64| {
        let Some(&mapped_hid) = hmap.get(&f.host_id) else {
            return;
        };
        let key = (
            mapped_hid,
            f.kind,
            normalize_addr(&f.bind_addr).to_ascii_lowercase(),
            f.bind_port,
            normalize_addr(&f.target_addr).to_ascii_lowercase(),
            f.target_port,
        );
        if seen.insert(key) {
            let id = *next_fid;
            *next_fid += 1;
            out.push(ForwardRule {
                id,
                host_id: mapped_hid,
                ..f.clone()
            });
        }
    };
    for f in &local.forwards {
        push_fwd(f, &local_host_map, &mut seen_fwds, &mut forwards, &mut next_fid);
    }
    for f in &remote.forwards {
        push_fwd(f, &remote_host_map, &mut seen_fwds, &mut forwards, &mut next_fid);
    }

    // 5. 快捷命令按命令行内容去重合并（保留并补全非空分组）
    let mut shortcuts: Vec<Shortcut> = Vec::new();
    let mut seen_cmds: HashMap<String, usize> = HashMap::new();
    let mut next_sid = 1u64;
    for s in local.shortcuts.iter().chain(remote.shortcuts.iter()) {
        let line = s.line();
        let norm = line.trim().to_string();
        if norm.is_empty() {
            continue;
        }
        let group = crate::store::sanitize_shortcut_group(&s.group);
        if let Some(&idx) = seen_cmds.get(&norm) {
            if shortcuts[idx].group.is_empty() && !group.is_empty() {
                shortcuts[idx].group = group;
            }
            continue;
        }
        let id = next_sid;
        next_sid += 1;
        seen_cmds.insert(norm, shortcuts.len());
        shortcuts.push(Shortcut {
            id,
            name: s.name.trim().to_string(),
            command: line,
            group,
        });
    }

    // 6. 偏好设置取较新导出时间的一侧并做合法性清洗
    let mut settings = if remote.exported_at > local.exported_at {
        remote.settings.clone()
    } else {
        local.settings.clone()
    };
    settings.ai.sanitize();

    // 7. 可选加密密钥库并集
    let secrets = if include_secrets {
        let mut map: HashMap<SecretRef, String> = HashMap::new();
        let (first, second) = if remote.exported_at > local.exported_at {
            (local.secrets.as_deref(), remote.secrets.as_deref())
        } else {
            (remote.secrets.as_deref(), local.secrets.as_deref())
        };
        for item in first.into_iter().flatten() {
            if !item.value.is_empty() {
                map.insert(item.target.clone(), item.value.clone());
            }
        }
        for item in second.into_iter().flatten() {
            if !item.value.is_empty() {
                map.insert(item.target.clone(), item.value.clone());
            }
        }
        let mut merged: Vec<SyncedSecret> = map
            .into_iter()
            .map(|(target, value)| SyncedSecret { target, value })
            .collect();
        merged.sort_by(|a, b| {
            serde_json::to_string(&a.target)
                .unwrap_or_default()
                .cmp(&serde_json::to_string(&b.target).unwrap_or_default())
        });
        Some(merged)
    } else {
        None
    };

    SyncPayload {
        schema: PAYLOAD_SCHEMA,
        exported_at: SyncPayload::now_secs(),
        groups,
        hosts,
        proxies,
        forwards,
        shortcuts,
        settings,
        secrets,
    }
}

static BACKUP_SEQ: AtomicU64 = AtomicU64::new(0);

/// 覆盖本机配置前，自动把现有 hosts.json / shortcuts.json / settings.json 备份到 `<data_dir>/sync-backups/`（最多保留最近 5 份）。
pub fn backup_local_before_overwrite(dir: &Path) -> Result<PathBuf, String> {
    fs::create_dir_all(dir).map_err(|err| match i18n::live() {
        Lang::ZhCn => format!("创建数据目录失败：{err}"),
        Lang::En => format!("Failed to create data directory: {err}"),
    })?;
    let backups_root = dir.join("sync-backups");
    match fs::symlink_metadata(&backups_root) {
        Ok(meta) => {
            if meta.file_type().is_symlink() || !meta.is_dir() {
                return Err(i18n::tr(
                    "本地备份路径不是合法目录，已中止写入",
                    "Local backup path is not a valid directory; write aborted",
                )
                .into());
            }
        }
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
            fs::create_dir(&backups_root).map_err(|e| match i18n::live() {
                Lang::ZhCn => format!("创建同步前本地备份根目录失败：{e}"),
                Lang::En => format!("Failed to create local backup root directory: {e}"),
            })?;
        }
        Err(err) => {
            return Err(match i18n::live() {
                Lang::ZhCn => format!("检查本地备份目录失败：{err}"),
                Lang::En => format!("Failed to inspect local backup directory: {err}"),
            });
        }
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        let _ = fs::set_permissions(&backups_root, fs::Permissions::from_mode(0o700));
    }

    let ts = SyncPayload::now_secs();
    let pid = std::process::id();
    let seq = BACKUP_SEQ.fetch_add(1, Ordering::Relaxed);
    let dst = backups_root.join(format!("backup-{ts:016}-{pid:06}-{seq:06}"));
    fs::create_dir(&dst).map_err(|err| match i18n::live() {
        Lang::ZhCn => format!("创建同步前本地备份目录失败：{err}"),
        Lang::En => format!("Failed to create pre-sync local backup directory: {err}"),
    })?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        let _ = fs::set_permissions(&dst, fs::Permissions::from_mode(0o700));
    }

    for name in ["hosts.json", "shortcuts.json", "settings.json"] {
        let src = dir.join(name);
        let Ok(meta) = fs::symlink_metadata(&src) else {
            continue;
        };
        if !meta.file_type().is_file() {
            continue;
        }
        let data = fs::read(&src).map_err(|err| match i18n::live() {
            Lang::ZhCn => format!("读取 {name} 失败：{err}"),
            Lang::En => format!("Failed to read {name}: {err}"),
        })?;
        let target = dst.join(name);
        let mut opts = fs::OpenOptions::new();
        opts.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt as _;
            opts.mode(0o600);
        }
        let mut f = opts.open(&target).map_err(|err| match i18n::live() {
            Lang::ZhCn => format!("创建备份文件 {name} 失败：{err}"),
            Lang::En => format!("Failed to create backup file {name}: {err}"),
        })?;
        f.write_all(&data).map_err(|err| match i18n::live() {
            Lang::ZhCn => format!("写入备份文件 {name} 失败：{err}"),
            Lang::En => format!("Failed to write backup file {name}: {err}"),
        })?;
    }

    // 清理旧备份，只删本程序生成的 `backup-*` 目录且只留最近 5 份。
    if let Ok(entries) = fs::read_dir(&backups_root) {
        let mut dirs: Vec<PathBuf> = entries
            .flatten()
            .filter(|e| {
                e.file_type().is_ok_and(|t| t.is_dir())
                    && e.file_name()
                        .to_str()
                        .is_some_and(|n| n.starts_with("backup-"))
            })
            .map(|e| e.path())
            .collect();
        dirs.sort();
        if dirs.len() > 5 {
            for old in &dirs[..dirs.len() - 5] {
                let _ = fs::remove_dir_all(old);
            }
        }
    }
    Ok(dst)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::store::ForwardKind;

    fn sample_payload() -> SyncPayload {
        SyncPayload {
            schema: PAYLOAD_SCHEMA,
            exported_at: 1_700_000_000,
            groups: vec!["生产环境".into()],
            hosts: vec![Host {
                id: 1,
                name: "Web 1".into(),
                addr: "10.0.0.1".into(),
                port: 22,
                user: "ops".into(),
                group: "生产环境".into(),
                protocol: Protocol::Ssh,
                proxy_id: Some(1),
                auth: Auth::Password,
                serial: None,
                rdp: None,
                ssh: None,
                remember: true,
                last: Some(100),
            }],
            proxies: vec![Proxy {
                id: 1,
                name: "办公网".into(),
                kind: ProxyKind::Socks5,
                addr: "127.0.0.1".into(),
                port: 1080,
                user: String::new(),
                has_password: false,
            }],
            forwards: vec![ForwardRule {
                id: 1,
                name: "DB".into(),
                host_id: 1,
                kind: ForwardKind::Local,
                bind_addr: "127.0.0.1".into(),
                bind_port: 13306,
                target_addr: "127.0.0.1".into(),
                target_port: 3306,
            }],
            shortcuts: vec![Shortcut {
                id: 1,
                name: "看磁盘".into(),
                command: "df -h".into(),
                group: "系统排障".into(),
            }],
            settings: SyncedSettings::default(),
            secrets: None,
        }
    }

    #[test]
    fn e2ee_roundtrip_wrong_passphrase_and_aad_tamper_rejected() {
        let salt = generate_salt_b64().unwrap();
        // 单测用最低允许参数 16 MiB / t=2，保持安全边界验证又跑得快。
        let kdf = KdfParams {
            alg: "argon2id".into(),
            m_kib: 16_384,
            t_cost: 2,
            p_cost: 1,
        };
        let key = derive_key("Correct-Horse-99!", &salt, &kdf).unwrap();
        let payload = sample_payload();
        let blob = encrypt_payload(&key, "ops@example.com", &payload, false).unwrap();

        // 密文里绝不出现明文主机地址
        let decoded = B64.decode(&blob.ciphertext_b64).unwrap();
        assert!(!decoded.windows(8).any(|w| w == b"10.0.0.1"));

        // 正确口令与一致元数据可解回完全一致的载荷
        let back = decrypt_payload(
            &key,
            "Ops@Example.com",
            &blob.nonce_b64,
            &blob.ciphertext_b64,
            false,
        )
        .unwrap();
        assert_eq!(back, payload);

        // 篡改邮箱或 includes_secrets（AAD 不匹配）必须解密失败
        assert!(decrypt_payload(&key, "other@example.com", &blob.nonce_b64, &blob.ciphertext_b64, false).is_err());
        assert!(decrypt_payload(&key, "ops@example.com", &blob.nonce_b64, &blob.ciphertext_b64, true).is_err());

        // 错误主口令必须解密失败
        let bad_key = derive_key("Wrong-Passphrase-99!", &salt, &kdf).unwrap();
        assert!(decrypt_payload(&bad_key, "ops@example.com", &blob.nonce_b64, &blob.ciphertext_b64, false).is_err());

        // 恶意超大 KDF 参数直接拦下
        let evil_kdf = KdfParams {
            alg: "argon2id".into(),
            m_kib: 4_000_000,
            t_cost: 100,
            p_cost: 1,
        };
        assert!(derive_key("Correct-Horse-99!", &salt, &evil_kdf).is_err());
    }

    #[test]
    fn smart_merge_preserves_both_sides_and_remaps_ids() {
        let local = sample_payload();
        let mut remote = sample_payload();
        remote.exported_at = local.exported_at + 50;
        remote.groups.push("办公桌面".into());
        remote.proxies.push(Proxy {
            id: 9,
            name: "远端代理".into(),
            kind: ProxyKind::Http,
            addr: "proxy.example.com".into(),
            port: 8080,
            user: "u".into(),
            has_password: true,
        });
        remote.hosts.push(Host {
            id: 77,
            name: "远端新增机".into(),
            addr: "10.0.0.2".into(),
            port: 22,
            user: "root".into(),
            group: "办公桌面".into(),
            protocol: Protocol::Ssh,
            proxy_id: Some(9),
            auth: Auth::Password,
            serial: None,
            rdp: None,
            ssh: None,
            remember: false,
            last: Some(200),
        });
        remote.hosts.push(Host {
            id: 78,
            name: "远端跳板后主机".into(),
            addr: "10.0.24.15".into(),
            port: 22,
            user: "ops".into(),
            group: "办公桌面".into(),
            protocol: Protocol::Ssh,
            proxy_id: None,
            auth: Auth::Agent,
            serial: None,
            rdp: None,
            ssh: Some(crate::store::SshOptions {
                jump_id: Some(77),
                has_totp: true,
                ..Default::default()
            }),
            remember: false,
            last: Some(210),
        });
        remote.forwards.push(ForwardRule {
            id: 88,
            name: "远端 Redis".into(),
            host_id: 77,
            kind: ForwardKind::Local,
            bind_addr: "127.0.0.1".into(),
            bind_port: 16379,
            target_addr: "127.0.0.1".into(),
            target_port: 6379,
        });
        remote.shortcuts.push(Shortcut {
            id: 5,
            name: "看内存".into(),
            command: "free -h".into(),
            group: "系统排障".into(),
        });

        let merged = merge_payloads(&local, &remote, false);
        assert_eq!(merged.groups, vec!["生产环境", "办公桌面"]);
        assert_eq!(merged.hosts.len(), 3);
        assert_eq!(merged.proxies.len(), 2);
        assert_eq!(merged.forwards.len(), 2);
        assert_eq!(merged.shortcuts.len(), 2);

        let added_host = merged.hosts.iter().find(|h| h.addr == "10.0.0.2").unwrap();
        let jumped_host = merged.hosts.iter().find(|h| h.addr == "10.0.24.15").unwrap();
        assert_eq!(jumped_host.ssh_opts().jump_id, Some(added_host.id));
        let totp_ref = SecretRef::from_totp(jumped_host);
        assert_eq!(totp_ref.to_slot(), Slot::of_totp(jumped_host));
        let added_proxy = merged.proxies.iter().find(|p| p.addr == "proxy.example.com").unwrap();
        assert_eq!(added_host.proxy_id, Some(added_proxy.id));
        let added_fwd = merged.forwards.iter().find(|f| f.name == "远端 Redis").unwrap();
        assert_eq!(added_fwd.host_id, added_host.id);

        // 指纹忽略 exported_at 和 secrets（确保开启 sync_secrets 后不会反复判定为本地有改动）
        let mut p2 = local.clone();
        p2.exported_at += 999;
        p2.secrets = Some(vec![SyncedSecret {
            target: SecretRef::from_ai("https://api.example.com/v1"),
            value: "sk-demo".into(),
        }]);
        assert_eq!(payload_fingerprint(&local), payload_fingerprint(&p2));
    }
}
