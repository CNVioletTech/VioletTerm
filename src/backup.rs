//! 本地端到端加密备份与恢复（`.vtbak`）：
//! - 密钥派生：Argon2id（默认 64 MiB, t=3, p=1，参数校验复用 `sync_crypto::KdfParams`）；
//! - 认证加密：AES-256-GCM（每次导出全新 12 字节随机 Nonce），AAD 使用独立域分隔标签
//!   `b"violetterm-vtbak-v1\0"` 并绑定版本、导出时间、密钥库开关、数量摘要、盐与 KDF 参数；
//! - 原子落盘：先写同目录 `0600` 临时文件并 `sync_all`，再原子替换目标文件。

use crate::{
    i18n::{self, Lang},
    sync_crypto::{
        self, KdfParams, PAYLOAD_SCHEMA, SyncPayload, derive_key, generate_salt_b64,
        validate_new_passphrase,
    },
};
use base64::{Engine as _, engine::general_purpose::STANDARD as B64};
use ring::{
    aead::{AES_256_GCM, Aad, LessSafeKey, Nonce, UnboundKey},
    rand::{SecureRandom as _, SystemRandom},
};
use serde::{Deserialize, Serialize};
use std::{
    fs::{self, File},
    io::{Read as _, Write as _},
    path::Path,
    sync::atomic::{AtomicU64, Ordering},
};
use zeroize::Zeroizing;

static TMP_SEQ: AtomicU64 = AtomicU64::new(0);

pub const VTBAK_MAGIC: &str = "violetterm-backup";
pub const VTBAK_VERSION: u32 = 1;
pub const MAX_VTBAK_BYTES: u64 = 16 * 1024 * 1024;
const AAD_DOMAIN: &[u8] = b"violetterm-vtbak-v1\0";

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct VtbakEnvelope {
    pub magic: String,
    pub version: u32,
    pub exported_at: u64,
    pub includes_secrets: bool,
    pub host_count: usize,
    pub group_count: usize,
    pub kdf: KdfParams,
    pub salt_b64: String,
    pub nonce_b64: String,
    pub ciphertext_b64: String,
}

#[derive(Clone, Debug)]
pub struct VtbakSummary {
    pub file_name: String,
    pub exported_at: u64,
    pub includes_secrets: bool,
    pub host_count: usize,
    pub group_count: usize,
    pub size_bytes: u64,
}

fn build_vtbak_aad(env: &VtbakEnvelope) -> Vec<u8> {
    let kdf_canon = env.kdf.canonical_str();
    let mut aad = Vec::with_capacity(96 + env.salt_b64.len() + kdf_canon.len());
    aad.extend_from_slice(AAD_DOMAIN);
    let version = env.version.to_be_bytes();
    let exported_at = env.exported_at.to_be_bytes();
    let inc: &[u8] = if env.includes_secrets { b"1" } else { b"0" };
    let host_count = (env.host_count as u64).to_be_bytes();
    let group_count = (env.group_count as u64).to_be_bytes();
    for part in [
        version.as_slice(),
        exported_at.as_slice(),
        inc,
        host_count.as_slice(),
        group_count.as_slice(),
        env.salt_b64.trim().as_bytes(),
        kdf_canon.as_bytes(),
    ] {
        aad.extend_from_slice(&(part.len() as u32).to_be_bytes());
        aad.extend_from_slice(part);
    }
    aad
}

fn validate_envelope_header(env: &VtbakEnvelope) -> Result<(), String> {
    if env.magic != VTBAK_MAGIC {
        return Err(i18n::tr(
            "这个文件不是紫薇终端的 .vtbak 备份包",
            "This file is not a valid VioletTerm .vtbak backup",
        )
        .into());
    }
    if env.version != VTBAK_VERSION {
        return Err(match i18n::live() {
            Lang::ZhCn => format!("不支持的备份包版本（v{}）", env.version),
            Lang::En => format!("Unsupported backup format version (v{})", env.version),
        });
    }
    env.kdf.validate()?;
    Ok(())
}

/// 读取并校验 `.vtbak` 文件头部（不解密、不要求口令）。
pub fn inspect_vtbak_file(path: &Path) -> Result<(VtbakSummary, VtbakEnvelope), String> {
    let meta = fs::metadata(path).map_err(|err| match i18n::live() {
        Lang::ZhCn => format!("打不开备份文件：{err}"),
        Lang::En => format!("Cannot open backup file: {err}"),
    })?;
    if !meta.is_file() {
        return Err(i18n::tr("选中的不是普通文件", "Selected item is not a regular file").into());
    }
    if meta.len() > MAX_VTBAK_BYTES {
        return Err(i18n::tr(
            "备份文件超过 16 MB 上限，已拒绝读取",
            "Backup file exceeds the 16 MB limit",
        )
        .into());
    }
    let file = File::open(path).map_err(|err| match i18n::live() {
        Lang::ZhCn => format!("读取备份文件失败：{err}"),
        Lang::En => format!("Failed to read backup file: {err}"),
    })?;
    let mut bytes = Vec::new();
    file.take(MAX_VTBAK_BYTES + 1)
        .read_to_end(&mut bytes)
        .map_err(|err| match i18n::live() {
            Lang::ZhCn => format!("读取备份文件失败：{err}"),
            Lang::En => format!("Failed to read backup file: {err}"),
        })?;
    if bytes.len() as u64 > MAX_VTBAK_BYTES {
        return Err(i18n::tr(
            "备份文件超过 16 MB 上限，已拒绝读取",
            "Backup file exceeds the 16 MB limit",
        )
        .into());
    }
    let env: VtbakEnvelope = serde_json::from_slice(&bytes).map_err(|_| {
        i18n::tr(
            "备份文件损坏或不是有效的 .vtbak 格式",
            "Backup file is corrupted or not a valid .vtbak file",
        )
        .to_string()
    })?;
    validate_envelope_header(&env)?;
    let file_name = path
        .file_name()
        .and_then(|s| s.to_str())
        .map(ToString::to_string)
        .unwrap_or_else(|| path.display().to_string());
    let summary = VtbakSummary {
        file_name,
        exported_at: env.exported_at,
        includes_secrets: env.includes_secrets,
        host_count: env.host_count,
        group_count: env.group_count,
        size_bytes: bytes.len() as u64,
    };
    Ok((summary, env))
}

/// 加密封装一份本地备份包。
pub fn seal_vtbak(
    payload: &SyncPayload,
    passphrase: &str,
    includes_secrets: bool,
) -> Result<VtbakEnvelope, String> {
    seal_vtbak_with_kdf(payload, passphrase, includes_secrets, KdfParams::default())
}

fn seal_vtbak_with_kdf(
    payload: &SyncPayload,
    passphrase: &str,
    includes_secrets: bool,
    kdf: KdfParams,
) -> Result<VtbakEnvelope, String> {
    validate_new_passphrase(passphrase)?;
    kdf.validate()?;
    let salt_b64 = generate_salt_b64()?;
    let derived = derive_key(passphrase, &salt_b64, &kdf)?;

    let mut clean = payload.clone();
    clean.schema = PAYLOAD_SCHEMA;
    if !includes_secrets {
        clean.secrets = None;
    }
    let exported_at = SyncPayload::now_secs();
    let host_count = clean.hosts.len();
    let group_count = clean.groups.len().max(1);

    let mut env = VtbakEnvelope {
        magic: VTBAK_MAGIC.into(),
        version: VTBAK_VERSION,
        exported_at,
        includes_secrets,
        host_count,
        group_count,
        kdf,
        salt_b64,
        nonce_b64: String::new(),
        ciphertext_b64: String::new(),
    };

    let mut plain = Zeroizing::new(serde_json::to_vec(&clean).map_err(|err| match i18n::live() {
        Lang::ZhCn => format!("序列化备份数据失败：{err}"),
        Lang::En => format!("Failed to serialize backup data: {err}"),
    })?);
    plain.reserve(AES_256_GCM.tag_len());
    let mut nonce_bytes = [0u8; 12];
    SystemRandom::new().fill(&mut nonce_bytes).map_err(|_| {
        i18n::tr("生成随机加密 Nonce 失败", "Failed to generate encryption nonce").to_string()
    })?;
    let aad = build_vtbak_aad(&env);
    // 直接复用 sync_crypto 的密钥推导结果进行 AES-256-GCM 密封。
    let ct = seal_with_derived(&derived, nonce_bytes, &aad, &mut plain)?;
    env.nonce_b64 = B64.encode(nonce_bytes);
    env.ciphertext_b64 = B64.encode(&ct);
    Ok(env)
}

/// 用口令解开 `.vtbak` 备份包（严格验证 AAD；若包头标记不含密钥则强制丢弃 `secrets`）。
pub fn open_vtbak(env: &VtbakEnvelope, passphrase: &str) -> Result<SyncPayload, String> {
    validate_envelope_header(env)?;
    let derived = derive_key(passphrase, &env.salt_b64, &env.kdf)?;
    let nonce_raw = B64.decode(env.nonce_b64.trim()).map_err(|_| {
        i18n::tr("备份包 Nonce 格式无效", "Invalid backup nonce format").to_string()
    })?;
    let nonce_bytes: [u8; 12] = nonce_raw.try_into().map_err(|_| {
        i18n::tr("备份包 Nonce 长度无效", "Invalid backup nonce length").to_string()
    })?;
    let mut buf = Zeroizing::new(B64.decode(env.ciphertext_b64.trim()).map_err(|_| {
        i18n::tr("备份包密文格式无效", "Invalid backup ciphertext format").to_string()
    })?);
    let aad = build_vtbak_aad(env);
    let opened = open_with_derived(&derived, nonce_bytes, &aad, &mut buf)?;
    let mut payload: SyncPayload =
        serde_json::from_slice(opened).map_err(|err| match i18n::live() {
            Lang::ZhCn => format!("备份内容格式不兼容：{err}"),
            Lang::En => format!("Incompatible backup payload format: {err}"),
        })?;
    if payload.schema != PAYLOAD_SCHEMA {
        return Err(match i18n::live() {
            Lang::ZhCn => format!("不支持的备份数据版本（schema {}）", payload.schema),
            Lang::En => format!("Unsupported backup schema version ({})", payload.schema),
        });
    }
    if payload.hosts.len() != env.host_count {
        return Err(i18n::tr(
            "备份包主机数量与头部摘要不一致，已拒绝恢复",
            "Backup host count does not match its header",
        )
        .into());
    }
    if !env.includes_secrets {
        payload.secrets = None;
    }
    Ok(payload)
}

fn seal_with_derived(
    derived: &sync_crypto::DerivedKey,
    nonce_bytes: [u8; 12],
    aad: &[u8],
    plain: &mut Zeroizing<Vec<u8>>,
) -> Result<Vec<u8>, String> {
    let unbound = UnboundKey::new(&AES_256_GCM, derived.key_bytes()).map_err(|_| {
        i18n::tr("初始化 AES-256-GCM 失败", "Failed to initialize AES-256-GCM").to_string()
    })?;
    let key = LessSafeKey::new(unbound);
    key.seal_in_place_append_tag(
        Nonce::assume_unique_for_key(nonce_bytes),
        Aad::from(aad),
        &mut **plain,
    )
    .map_err(|_| i18n::tr("加密备份数据失败", "Failed to encrypt backup data").to_string())?;
    Ok(plain.to_vec())
}

fn open_with_derived<'a>(
    derived: &sync_crypto::DerivedKey,
    nonce_bytes: [u8; 12],
    aad: &[u8],
    buf: &'a mut Zeroizing<Vec<u8>>,
) -> Result<&'a [u8], String> {
    let unbound = UnboundKey::new(&AES_256_GCM, derived.key_bytes()).map_err(|_| {
        i18n::tr("初始化解密器失败", "Failed to initialize decryptor").to_string()
    })?;
    let key = LessSafeKey::new(unbound);
    key.open_in_place(
        Nonce::assume_unique_for_key(nonce_bytes),
        Aad::from(aad),
        &mut **buf,
    )
    .map(|slice| &*slice)
    .map_err(|_| {
        i18n::tr(
            "备份口令不对或备份文件已被篡改，无法解密",
            "Wrong backup passphrase or tampered backup file",
        )
        .to_string()
    })
}

/// 原子写入 `.vtbak` 文件（Unix 强制 `0600` 权限，先 `sync_all` 再 rename）。
pub fn write_vtbak_atomic(path: &Path, env: &VtbakEnvelope) -> Result<(), String> {
    let bytes = serde_json::to_vec_pretty(env).map_err(|err| match i18n::live() {
        Lang::ZhCn => format!("生成备份文件失败：{err}"),
        Lang::En => format!("Failed to encode backup file: {err}"),
    })?;
    if bytes.len() as u64 > MAX_VTBAK_BYTES {
        return Err(i18n::tr(
            "备份体积超过 16 MB 上限，无法导出",
            "Backup exceeds the 16 MB limit",
        )
        .into());
    }
    let parent = path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    fs::create_dir_all(parent).map_err(|err| match i18n::live() {
        Lang::ZhCn => format!("创建备份目录失败：{err}"),
        Lang::En => format!("Failed to create backup directory: {err}"),
    })?;
    let seq = TMP_SEQ.fetch_add(1, Ordering::Relaxed);
    let mut rand_bytes = [0u8; 8];
    SystemRandom::new().fill(&mut rand_bytes).map_err(|_| {
        i18n::tr("生成随机临时文件名失败", "Failed to generate random temp name").to_string()
    })?;
    let rand_hex: String = rand_bytes.iter().map(|b| format!("{b:02x}")).collect();
    let tmp_name = format!(
        ".{}.tmp-{}-{seq}-{rand_hex}",
        path.file_name()
            .and_then(|s| s.to_str())
            .unwrap_or("violetterm.vtbak"),
        std::process::id()
    );
    let tmp = parent.join(tmp_name);
    let write_res = (|| -> std::io::Result<()> {
        let mut opts = fs::OpenOptions::new();
        opts.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt as _;
            opts.mode(0o600);
        }
        let mut file = opts.open(&tmp)?;
        file.write_all(&bytes)?;
        file.sync_all()?;
        Ok(())
    })();
    if let Err(err) = write_res {
        let _ = fs::remove_file(&tmp);
        return Err(match i18n::live() {
            Lang::ZhCn => format!("写入备份文件失败：{err}"),
            Lang::En => format!("Failed to write backup file: {err}"),
        });
    }
    fs::rename(&tmp, path).map_err(|err| {
        let _ = fs::remove_file(&tmp);
        match i18n::live() {
            Lang::ZhCn => format!("保存备份文件失败：{err}"),
            Lang::En => format!("Failed to finalize backup file: {err}"),
        }
    })?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        store::{Auth, DEFAULT_GROUP, Host, Protocol},
        sync_crypto::{SecretRef, SyncedSecret, SyncedSettings},
    };

    fn test_kdf() -> KdfParams {
        KdfParams {
            alg: "argon2id".into(),
            m_kib: 16_384,
            t_cost: 2,
            p_cost: 1,
        }
    }

    fn sample_payload(with_secret: bool) -> SyncPayload {
        let host = Host {
            id: 1,
            name: "prod-web".into(),
            addr: "192.0.2.10".into(),
            port: 22,
            user: "deploy".into(),
            group: "生产环境".into(),
            protocol: Protocol::Ssh,
            proxy_id: None,
            auth: Auth::Password,
            serial: None,
            rdp: None,
            ssh: None,
            remember: true,
            last: None,
        };
        let secrets = with_secret.then(|| {
            vec![SyncedSecret {
                target: SecretRef::from_host(&host),
                value: "test-only-pw".into(),
            }]
        });
        SyncPayload {
            schema: PAYLOAD_SCHEMA,
            exported_at: SyncPayload::now_secs(),
            groups: vec![DEFAULT_GROUP.into(), "生产环境".into()],
            hosts: vec![host],
            proxies: Vec::new(),
            forwards: Vec::new(),
            shortcuts: Vec::new(),
            settings: SyncedSettings::default(),
            secrets,
        }
    }

    #[test]
    fn roundtrip_wrong_passphrase_tamper_kdf_guard_and_perms() {
        let payload_with = sample_payload(true);
        let env_no_sec =
            seal_vtbak_with_kdf(&payload_with, "BackupPass!2026", false, test_kdf()).unwrap();
        let opened_no_sec = open_vtbak(&env_no_sec, "BackupPass!2026").unwrap();
        assert!(opened_no_sec.secrets.is_none());
        assert_eq!(opened_no_sec.hosts.len(), 1);

        let env_sec =
            seal_vtbak_with_kdf(&payload_with, "BackupPass!2026", true, test_kdf()).unwrap();
        assert!(open_vtbak(&env_sec, "WrongPass!2026").is_err());

        let opened_sec = open_vtbak(&env_sec, "BackupPass!2026").unwrap();
        assert_eq!(opened_sec.secrets.as_ref().map(Vec::len), Some(1));

        // 篡改头部任意字段（如 host_count / includes_secrets / exported_at）必须触发 AAD 失败。
        let mut tampered = env_sec.clone();
        tampered.host_count = 999;
        assert!(open_vtbak(&tampered, "BackupPass!2026").is_err());

        let mut tampered_sec = env_sec.clone();
        tampered_sec.includes_secrets = false;
        assert!(open_vtbak(&tampered_sec, "BackupPass!2026").is_err());

        let mut huge_kdf = env_sec.clone();
        huge_kdf.kdf.m_kib = 1_048_576;
        assert!(open_vtbak(&huge_kdf, "BackupPass!2026").is_err());

        let dir = std::env::temp_dir().join(format!("vt-bak-test-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let file = dir.join("sample.vtbak");
        write_vtbak_atomic(&file, &env_sec).unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            let mode = fs::metadata(&file).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode, 0o600);
        }
        let (summary, loaded) = inspect_vtbak_file(&file).unwrap();
        assert_eq!(summary.host_count, 1);
        assert!(summary.includes_secrets);
        assert_eq!(open_vtbak(&loaded, "BackupPass!2026").unwrap().hosts[0].name, "prod-web");
        let _ = fs::remove_dir_all(&dir);
    }
}
