//! 个人中心与云同步 HTTP 客户端：
//! 复用现有 `reqwest 0.12.28` + `rustls-tls-native-roots`（零新增外部包），
//! 严格禁用 HTTP 重定向（防 Bearer 令牌外泄）、限制响应体大小并支持随时取消。

use crate::{
    i18n::{self, Lang},
    ssh::runtime,
    store::normalize_ai_url,
    sync_crypto::KdfParams,
};
use futures::channel::oneshot;
use reqwest::{Client, StatusCode, redirect::Policy};
use serde::{Deserialize, Serialize};
use std::{
    net::IpAddr,
    sync::OnceLock,
    time::{Duration, Instant},
};
use tokio::task::AbortHandle;

pub const MAX_SYNC_URL_LEN: usize = 160;
const CONNECT_TIMEOUT: Duration = Duration::from_secs(10);
const REQUEST_TIMEOUT: Duration = Duration::from_secs(25);
const MAX_RESPONSE_BYTES: usize = 5 * 1024 * 1024;

#[derive(Clone, Debug, Deserialize)]
pub struct HealthInfo {
    pub ok: bool,
    #[serde(default = "default_true")]
    pub allow_register: bool,
    #[serde(default)]
    pub invite_required: bool,
}

fn default_true() -> bool {
    true
}

#[derive(Clone, Debug, Deserialize)]
pub struct AuthResult {
    pub token: String,
    pub email: String,
}

#[derive(Clone, Debug, Deserialize)]
pub struct VaultMeta {
    pub version: u64,
    pub updated_at: i64,
    pub size_bytes: usize,
}

#[derive(Clone, Debug, Default, Deserialize, PartialEq, Eq)]
#[serde(default)]
pub struct CloudAiUsageItem {
    pub id: i64,
    pub model: String,
    pub prompt_tokens: u64,
    pub completion_tokens: u64,
    pub total_tokens: u64,
    pub quota_cost: u64,
    pub created_at: i64,
}

#[derive(Clone, Debug, Default, Deserialize, PartialEq, Eq)]
#[serde(default)]
pub struct CloudAiQuota {
    pub enabled: bool,
    pub quota_limit: u64,
    pub quota_used: u64,
    pub quota_remaining: u64,
    pub tokens_used: u64,
    pub default_model: String,
    pub models: Vec<String>,
    pub recent: Vec<CloudAiUsageItem>,
}

impl CloudAiQuota {
    pub fn active_model(&self, preferred: &str) -> String {
        let p = preferred.trim();
        if !p.is_empty() && self.models.iter().any(|m| m == p) {
            return p.to_string();
        }
        if !self.default_model.is_empty() {
            return self.default_model.clone();
        }
        self.models
            .first()
            .cloned()
            .unwrap_or_else(|| "deepseek-chat".into())
    }
}

#[derive(Clone, Debug, Deserialize)]
pub struct MeInfo {
    pub email: String,
    pub vault: Option<VaultMeta>,
    #[serde(default)]
    pub ai: Option<CloudAiQuota>,
}

#[derive(Clone, Debug, Deserialize)]
pub struct RemoteVault {
    pub version: u64,
    pub salt_b64: String,
    pub kdf_params: KdfParams,
    pub nonce_b64: String,
    pub ciphertext_b64: String,
    #[serde(default)]
    pub includes_secrets: bool,
    #[serde(default)]
    pub updated_at: i64,
}

#[derive(Clone, Debug)]
pub enum PutVaultOutcome {
    Saved(VaultMeta),
    Conflict(Option<RemoteVault>),
}

#[derive(Clone, Debug, Serialize)]
pub struct PutVaultBody {
    pub base_version: u64,
    pub force: bool,
    pub salt_b64: String,
    pub kdf_params: KdfParams,
    pub nonce_b64: String,
    pub ciphertext_b64: String,
    pub includes_secrets: bool,
    pub client_meta: String,
}

#[derive(Deserialize)]
struct ErrorEnvelope {
    error: String,
}

#[derive(Deserialize)]
struct GetVaultEnvelope {
    exists: bool,
    #[serde(default)]
    version: u64,
    #[serde(default)]
    salt_b64: String,
    kdf_params: Option<KdfParams>,
    #[serde(default)]
    nonce_b64: String,
    #[serde(default)]
    ciphertext_b64: String,
    #[serde(default)]
    includes_secrets: bool,
    #[serde(default)]
    updated_at: i64,
}

#[derive(Deserialize)]
struct ConflictEnvelope {
    #[serde(default)]
    current: Option<RemoteVault>,
}

#[derive(Clone, Debug)]
pub enum SyncError {
    Unauthorized(String),
    Message(String),
}

impl SyncError {
    pub fn text(&self) -> &str {
        match self {
            Self::Unauthorized(s) | Self::Message(s) => s,
        }
    }
}

pub fn validate_sync_url(raw: &str) -> Result<String, String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err(i18n::tr(
            "请填写同步服务器地址（例如 https://sync.example.com）",
            "Enter the sync server URL (e.g. https://sync.example.com)",
        )
        .into());
    }
    if trimmed.chars().count() > MAX_SYNC_URL_LEN {
        return Err(match i18n::live() {
            Lang::ZhCn => format!("服务器地址太长（最多 {MAX_SYNC_URL_LEN} 个字符）"),
            Lang::En => format!("Server URL is too long (max {MAX_SYNC_URL_LEN} characters)"),
        });
    }
    if trimmed.chars().any(|c| c.is_control() || c.is_whitespace()) {
        return Err(i18n::tr(
            "服务器地址不能包含空格或换行",
            "Server URL cannot contain spaces or line breaks",
        )
        .into());
    }
    let url = reqwest::Url::parse(trimmed).map_err(|_| {
        i18n::tr(
            "服务器地址格式不对，请填写完整的 http:// 或 https:// 地址",
            "Invalid server URL. Enter a full http:// or https:// URL",
        )
        .to_string()
    })?;
    if !matches!(url.scheme(), "http" | "https") {
        return Err(i18n::tr(
            "服务器地址只支持 http:// 或 https://",
            "Server URL must use http:// or https://",
        )
        .into());
    }
    if url.host_str().is_none() {
        return Err(i18n::tr(
            "服务器地址缺少域名或 IP",
            "Server URL is missing a host or IP address",
        )
        .into());
    }
    if !url.username().is_empty() || url.password().is_some() {
        return Err(i18n::tr(
            "不要把账号密码写在服务器地址里",
            "Do not include credentials in the server URL",
        )
        .into());
    }
    if url.query().is_some() || url.fragment().is_some() {
        return Err(i18n::tr(
            "服务器地址不要带 ? 参数或 # 锚点",
            "Server URL must not include ? query parameters or # fragments",
        )
        .into());
    }
    let norm = normalize_ai_url(trimmed);
    if norm.chars().count() > MAX_SYNC_URL_LEN {
        return Err(match i18n::live() {
            Lang::ZhCn => format!("服务器地址太长（最多 {MAX_SYNC_URL_LEN} 个字符）"),
            Lang::En => format!("Server URL is too long (max {MAX_SYNC_URL_LEN} characters)"),
        });
    }
    Ok(norm)
}

/// 判断是否是明文 `http://` 且不是本机回环地址，用来给用户友好的安全提示。
pub fn is_non_local_http(raw: &str) -> bool {
    let Ok(url) = reqwest::Url::parse(raw.trim()) else {
        return false;
    };
    if url.scheme() != "http" {
        return false;
    }
    let Some(host) = url.host_str() else {
        return true;
    };
    let bare = host.trim_start_matches('[').trim_end_matches(']');
    if bare.eq_ignore_ascii_case("localhost") {
        return false;
    }
    if let Ok(ip) = bare.parse::<IpAddr>() {
        return !ip.is_loopback();
    }
    true
}

pub fn validate_email(raw: &str) -> Result<String, String> {
    let email = raw.trim().to_ascii_lowercase();
    if email.len() < 5 || email.len() > 160 {
        return Err(i18n::tr("请输入正确的邮箱地址", "Enter a valid email address").into());
    }
    if email.chars().any(|c| c.is_whitespace() || c.is_control()) {
        return Err(i18n::tr(
            "邮箱不能包含空格或换行",
            "Email cannot contain spaces or line breaks",
        )
        .into());
    }
    let Some((local, domain)) = email.split_once('@') else {
        return Err(i18n::tr("请输入正确的邮箱地址", "Enter a valid email address").into());
    };
    if local.is_empty()
        || domain.is_empty()
        || domain.contains('@')
        || !domain.contains('.')
        || domain.starts_with('.')
        || domain.ends_with('.')
        || domain.contains("..")
    {
        return Err(i18n::tr("请输入正确的邮箱地址", "Enter a valid email address").into());
    }
    Ok(email)
}

fn http_client() -> Result<&'static Client, SyncError> {
    static CLIENT: OnceLock<Result<Client, String>> = OnceLock::new();
    CLIENT
        .get_or_init(|| {
            Client::builder()
                .redirect(Policy::none())
                .connect_timeout(CONNECT_TIMEOUT)
                .timeout(REQUEST_TIMEOUT)
                .user_agent(concat!("ssh-tool/", env!("CARGO_PKG_VERSION")))
                .build()
                .map_err(|err| err.to_string())
        })
        .as_ref()
        .map_err(|e| {
            SyncError::Message(match i18n::live() {
                Lang::ZhCn => format!("初始化网络客户端失败：{e}"),
                Lang::En => format!("Failed to initialize HTTP client: {e}"),
            })
        })
}

async fn read_response_capped(mut resp: reqwest::Response) -> Result<(StatusCode, Vec<u8>), SyncError> {
    let status = resp.status();
    if status.is_redirection() {
        return Err(SyncError::Message(
            i18n::tr(
                "同步服务器返回了重定向（已为安全拦截），请直接填写最终的 https:// 地址",
                "Sync server returned a redirect (blocked for security). Enter the final https:// URL directly",
            )
            .into(),
        ));
    }
    if let Some(len) = resp.content_length()
        && len as usize > MAX_RESPONSE_BYTES
    {
        return Err(SyncError::Message(
            i18n::tr("服务端返回内容过大，已停止读取", "Server response is too large; aborted")
                .into(),
        ));
    }
    let mut out = Vec::new();
    while let Some(chunk) = resp.chunk().await.map_err(|err| {
        SyncError::Message(match i18n::live() {
            Lang::ZhCn => format!("读取服务器回应失败：{err}"),
            Lang::En => format!("Failed to read server response: {err}"),
        })
    })? {
        if out.len().saturating_add(chunk.len()) > MAX_RESPONSE_BYTES {
            return Err(SyncError::Message(
                i18n::tr(
                    "服务端返回内容过大，已停止读取",
                    "Server response is too large; aborted",
                )
                .into(),
            ));
        }
        out.extend_from_slice(&chunk);
    }
    Ok((status, out))
}

fn parse_error(status: StatusCode, body: &[u8]) -> SyncError {
    let msg = serde_json::from_slice::<ErrorEnvelope>(body)
        .ok()
        .map(|e| e.error)
        .filter(|s| !s.trim().is_empty())
        .unwrap_or_else(|| match i18n::live() {
            Lang::ZhCn => format!("服务器返回状态码 {}", status.as_u16()),
            Lang::En => format!("Server returned HTTP {}", status.as_u16()),
        });
    if status == StatusCode::UNAUTHORIZED {
        SyncError::Unauthorized(msg)
    } else {
        SyncError::Message(msg)
    }
}

fn map_send_err(err: reqwest::Error) -> SyncError {
    if err.is_timeout() {
        SyncError::Message(
            i18n::tr(
                "连接同步服务器超时，请检查网络或地址",
                "Connection to sync server timed out. Check your network and URL",
            )
            .into(),
        )
    } else if err.is_connect() {
        SyncError::Message(
            i18n::tr(
                "连不上同步服务器，请检查地址、端口和服务是否已启动",
                "Cannot reach sync server. Check the URL, port, and server status",
            )
            .into(),
        )
    } else {
        SyncError::Message(match i18n::live() {
            Lang::ZhCn => format!("网络请求失败：{err}"),
            Lang::En => format!("Network request failed: {err}"),
        })
    }
}

pub async fn health(base_url: &str) -> Result<(HealthInfo, Duration), SyncError> {
    let base = validate_sync_url(base_url).map_err(SyncError::Message)?;
    let started = Instant::now();
    let resp = http_client()?
        .get(format!("{base}/v1/health"))
        .header(reqwest::header::ACCEPT_LANGUAGE, i18n::live().accept_language())
        .send()
        .await
        .map_err(map_send_err)?;
    let (status, body) = read_response_capped(resp).await?;
    if !status.is_success() {
        return Err(parse_error(status, &body));
    }
    let info: HealthInfo = serde_json::from_slice(&body).map_err(|_| {
        SyncError::Message(
            i18n::tr(
                "这个地址返回的不是 SSH Tool 同步服务",
                "This URL is not an SSH Tool sync server",
            )
            .into(),
        )
    })?;
    if !info.ok {
        return Err(SyncError::Message(
            i18n::tr("同步服务报告状态异常", "Sync server reported an unhealthy status").into(),
        ));
    }
    Ok((info, started.elapsed()))
}

pub async fn register(
    base_url: &str,
    email: &str,
    password: &str,
    invite_code: &str,
) -> Result<AuthResult, SyncError> {
    let base = validate_sync_url(base_url).map_err(SyncError::Message)?;
    let email = validate_email(email).map_err(SyncError::Message)?;
    let resp = http_client()?
        .post(format!("{base}/v1/auth/register"))
        .header(reqwest::header::ACCEPT_LANGUAGE, i18n::live().accept_language())
        .json(&serde_json::json!({
            "email": email,
            "password": password,
            "invite_code": invite_code.trim(),
        }))
        .send()
        .await
        .map_err(map_send_err)?;
    let (status, body) = read_response_capped(resp).await?;
    if !status.is_success() {
        return Err(parse_error(status, &body));
    }
    serde_json::from_slice(&body).map_err(|_| {
        SyncError::Message(
            i18n::tr(
                "服务端注册响应格式不对",
                "Invalid registration response from server",
            )
            .into(),
        )
    })
}

pub async fn login(base_url: &str, email: &str, password: &str) -> Result<AuthResult, SyncError> {
    let base = validate_sync_url(base_url).map_err(SyncError::Message)?;
    let email = validate_email(email).map_err(SyncError::Message)?;
    let resp = http_client()?
        .post(format!("{base}/v1/auth/login"))
        .header(reqwest::header::ACCEPT_LANGUAGE, i18n::live().accept_language())
        .json(&serde_json::json!({
            "email": email,
            "password": password,
        }))
        .send()
        .await
        .map_err(map_send_err)?;
    let (status, body) = read_response_capped(resp).await?;
    if !status.is_success() {
        return Err(parse_error(status, &body));
    }
    serde_json::from_slice(&body).map_err(|_| {
        SyncError::Message(
            i18n::tr("服务端登录响应格式不对", "Invalid login response from server").into(),
        )
    })
}

pub async fn logout(base_url: &str, token: &str) -> Result<(), SyncError> {
    let base = validate_sync_url(base_url).map_err(SyncError::Message)?;
    let _ = http_client()?
        .post(format!("{base}/v1/auth/logout"))
        .header(reqwest::header::ACCEPT_LANGUAGE, i18n::live().accept_language())
        .bearer_auth(token)
        .send()
        .await;
    Ok(())
}

pub async fn me(base_url: &str, token: &str) -> Result<MeInfo, SyncError> {
    let base = validate_sync_url(base_url).map_err(SyncError::Message)?;
    let resp = http_client()?
        .get(format!("{base}/v1/me"))
        .header(reqwest::header::ACCEPT_LANGUAGE, i18n::live().accept_language())
        .bearer_auth(token)
        .send()
        .await
        .map_err(map_send_err)?;
    let (status, body) = read_response_capped(resp).await?;
    if !status.is_success() {
        return Err(parse_error(status, &body));
    }
    serde_json::from_slice(&body).map_err(|_| {
        SyncError::Message(
            i18n::tr(
                "服务端账号信息格式不对",
                "Invalid account info response from server",
            )
            .into(),
        )
    })
}

pub async fn ai_quota(base_url: &str, token: &str) -> Result<CloudAiQuota, SyncError> {
    let base = validate_sync_url(base_url).map_err(SyncError::Message)?;
    let resp = http_client()?
        .get(format!("{base}/v1/ai/quota"))
        .header(reqwest::header::ACCEPT_LANGUAGE, i18n::live().accept_language())
        .bearer_auth(token)
        .send()
        .await
        .map_err(map_send_err)?;
    let (status, body) = read_response_capped(resp).await?;
    if !status.is_success() {
        return Err(parse_error(status, &body));
    }
    serde_json::from_slice(&body).map_err(|_| {
        SyncError::Message(
            i18n::tr(
                "服务端云端 AI 额度格式不对",
                "Invalid Cloud AI quota response from server",
            )
            .into(),
        )
    })
}

pub async fn get_vault(base_url: &str, token: &str) -> Result<Option<RemoteVault>, SyncError> {
    let base = validate_sync_url(base_url).map_err(SyncError::Message)?;
    let resp = http_client()?
        .get(format!("{base}/v1/sync/vault"))
        .header(reqwest::header::ACCEPT_LANGUAGE, i18n::live().accept_language())
        .bearer_auth(token)
        .send()
        .await
        .map_err(map_send_err)?;
    let (status, body) = read_response_capped(resp).await?;
    if !status.is_success() {
        return Err(parse_error(status, &body));
    }
    let env: GetVaultEnvelope = serde_json::from_slice(&body).map_err(|_| {
        SyncError::Message(
            i18n::tr("云端仓库响应格式不对", "Invalid cloud vault response").into(),
        )
    })?;
    if !env.exists {
        return Ok(None);
    }
    let kdf_params = env.kdf_params.ok_or_else(|| {
        SyncError::Message(
            i18n::tr(
                "云端仓库缺少加密参数",
                "Cloud vault is missing encryption parameters",
            )
            .into(),
        )
    })?;
    Ok(Some(RemoteVault {
        version: env.version,
        salt_b64: env.salt_b64,
        kdf_params,
        nonce_b64: env.nonce_b64,
        ciphertext_b64: env.ciphertext_b64,
        includes_secrets: env.includes_secrets,
        updated_at: env.updated_at,
    }))
}

pub async fn put_vault(
    base_url: &str,
    token: &str,
    body_req: &PutVaultBody,
) -> Result<PutVaultOutcome, SyncError> {
    let base = validate_sync_url(base_url).map_err(SyncError::Message)?;
    let resp = http_client()?
        .put(format!("{base}/v1/sync/vault"))
        .header(reqwest::header::ACCEPT_LANGUAGE, i18n::live().accept_language())
        .bearer_auth(token)
        .json(body_req)
        .send()
        .await
        .map_err(map_send_err)?;
    let (status, body) = read_response_capped(resp).await?;
    if status == StatusCode::CONFLICT {
        let conflict: ConflictEnvelope = serde_json::from_slice(&body).map_err(|_| {
            SyncError::Message(
                i18n::tr(
                    "云端版本冲突，但未能解析最新密文",
                    "Cloud version conflict, and the latest vault could not be parsed",
                )
                .into(),
            )
        })?;
        return Ok(PutVaultOutcome::Conflict(conflict.current));
    }
    if !status.is_success() {
        return Err(parse_error(status, &body));
    }
    let meta: VaultMeta = serde_json::from_slice(&body).map_err(|_| {
        SyncError::Message(
            i18n::tr(
                "上传成功但返回格式不对",
                "Upload succeeded, but the server response format is invalid",
            )
            .into(),
        )
    })?;
    Ok(PutVaultOutcome::Saved(meta))
}

/// 在 Tokio 运行时上执行任意同步网络/加密异步任务，返回可随时取消的句柄和结果通道。
pub fn spawn_op<T, Fut>(fut: Fut) -> (AbortHandle, oneshot::Receiver<T>)
where
    T: Send + 'static,
    Fut: std::future::Future<Output = T> + Send + 'static,
{
    let (tx, rx) = oneshot::channel();
    let handle = runtime().spawn(async move {
        let out = fut.await;
        let _ = tx.send(out);
    });
    (handle.abort_handle(), rx)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sync_url_and_email_validation() {
        assert_eq!(
            validate_sync_url("HTTPS://Sync.Example.com:443/").unwrap(),
            "https://sync.example.com"
        );
        assert_eq!(
            validate_sync_url("http://127.0.0.1:8787/").unwrap(),
            "http://127.0.0.1:8787"
        );
        assert!(!is_non_local_http("http://127.0.0.1:8787"));
        assert!(!is_non_local_http("http://localhost:8787"));
        assert!(!is_non_local_http("https://sync.example.com"));
        assert!(is_non_local_http("http://sync.example.com"));

        assert!(validate_sync_url("ftp://sync.example.com").is_err());
        assert!(validate_sync_url("https://user:pw@sync.example.com").is_err());
        assert!(validate_sync_url("https://sync.example.com?a=1").is_err());
        assert!(validate_email("Ops@Example.COM").unwrap() == "ops@example.com");
        assert!(validate_email("not-an-email").is_err());
        assert!(validate_email("a@b").is_err());
    }
}
