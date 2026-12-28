//! GitHub Releases 安全更新检查：
//! - 严格禁用 HTTP 重定向（`Policy::none()`）并限制响应体积（64 KiB）与超时（10s）；
//! - 优先查 `CNVioletTech/VioletTerm`，若遇 HTTP 404（仓库尚未改名）再查 `CNVioletTech/ssh-tool`；
//! - 严格按三段 SemVer 整数比较（避免 `"1.10.0" < "1.2.0"`），忽略 draft 与预发布版本；
//! - 下载页链接必须命中固定 GitHub Releases 白名单，否则强制回退至默认 Releases 页。

use crate::i18n::{self, Lang};
use reqwest::{Client, StatusCode, redirect::Policy};
use serde::Deserialize;
use std::time::Duration;

pub const CURRENT_VERSION: &str = env!("CARGO_PKG_VERSION");

const PRIMARY_API: &str = "https://api.github.com/repos/CNVioletTech/VioletTerm/releases/latest";
const FALLBACK_API: &str = "https://api.github.com/repos/CNVioletTech/ssh-tool/releases/latest";
const SAFE_RELEASE_URL: &str = "https://github.com/CNVioletTech/VioletTerm/releases";
const ALLOWED_HTML_PATHS: &[&str] = &[
    "/CNVioletTech/VioletTerm/releases",
    "/CNVioletTech/ssh-tool/releases",
];
const MAX_BODY_BYTES: usize = 64 * 1024;
const REQUEST_TIMEOUT: Duration = Duration::from_secs(10);

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum UpdateOutcome {
    UpToDate,
    Available { version: String, url: String },
}

#[derive(Debug, Deserialize)]
struct ReleasePayload {
    #[serde(default)]
    tag_name: String,
    #[serde(default)]
    html_url: String,
    #[serde(default)]
    draft: bool,
    #[serde(default)]
    prerelease: bool,
}

#[cfg(any(test, feature = "selftest"))]
static TEST_API_OVERRIDE: std::sync::Mutex<Option<(String, Option<String>)>> =
    std::sync::Mutex::new(None);

#[cfg(feature = "selftest")]
pub fn set_test_endpoints(primary: Option<String>, fallback: Option<String>) {
    *TEST_API_OVERRIDE.lock().unwrap_or_else(|e| e.into_inner()) =
        primary.map(|p| (p, fallback));
}

#[cfg(any(test, feature = "selftest"))]
static TEST_LOCAL_HTML_OK: std::sync::atomic::AtomicBool =
    std::sync::atomic::AtomicBool::new(false);

#[cfg(feature = "selftest")]
pub fn allow_test_html_prefix(allow: bool) {
    TEST_LOCAL_HTML_OK.store(allow, std::sync::atomic::Ordering::Relaxed);
}

fn endpoints() -> (String, Option<String>) {
    #[cfg(any(test, feature = "selftest"))]
    if let Some(pair) = TEST_API_OVERRIDE
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .clone()
    {
        return pair;
    }
    (PRIMARY_API.into(), Some(FALLBACK_API.into()))
}

fn parse_semver_part(part: &str) -> Option<u64> {
    if part.is_empty() || (part.len() > 1 && part.starts_with('0')) {
        return None;
    }
    if !part.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    part.parse::<u64>().ok()
}

/// 解析三段正式版 SemVer（如 `v1.2.3` 或 `1.10.0`），拒绝预发布后缀与前导零（如 `-beta.1`、`v01.2.3`）。
pub fn parse_semver(raw: &str) -> Option<(u64, u64, u64)> {
    let trimmed = raw.trim();
    let stripped = trimmed
        .strip_prefix('v')
        .or_else(|| trimmed.strip_prefix('V'))
        .unwrap_or(trimmed);
    if stripped.is_empty() || stripped.contains('-') || stripped.contains('+') {
        return None;
    }
    let mut parts = stripped.split('.');
    let major = parse_semver_part(parts.next()?)?;
    let minor = parse_semver_part(parts.next()?)?;
    let patch = parse_semver_part(parts.next()?)?;
    if parts.next().is_some() {
        return None;
    }
    Some((major, minor, patch))
}

/// 严格校验更新下载链接，只允许固定 GitHub Releases 白名单路径。
pub fn sanitize_release_url(raw: &str) -> String {
    let trimmed = raw.trim();
    let lower = trimmed.to_ascii_lowercase();
    if trimmed.len() <= 512
        && !trimmed.chars().any(|c| c.is_control() || c.is_whitespace())
        && !trimmed.contains('\\')
        && !trimmed.contains("..")
        && !lower.contains("%2e")
        && !lower.contains("%2f")
    {
        if let Ok(parsed) = reqwest::Url::parse(trimmed) {
            let path = parsed.path();
            let valid_github = parsed.scheme() == "https"
                && parsed.host_str() == Some("github.com")
                && parsed.port().is_none()
                && parsed.username().is_empty()
                && parsed.password().is_none()
                && parsed.query().is_none()
                && parsed.fragment().is_none()
                && ALLOWED_HTML_PATHS.iter().any(|allowed| {
                    path == *allowed
                        || path
                            .strip_prefix(allowed)
                            .is_some_and(|rest| rest.starts_with('/'))
                });
            if valid_github {
                // 返回 Url 归一化后的字符串，消除显式 :443 或路径歧义。
                return parsed.as_str().to_string();
            }
            #[cfg(any(test, feature = "selftest"))]
            if TEST_LOCAL_HTML_OK.load(std::sync::atomic::Ordering::Relaxed)
                && parsed.scheme() == "http"
                && parsed.host_str() == Some("127.0.0.1")
                && parsed.username().is_empty()
                && parsed.password().is_none()
            {
                return parsed.as_str().to_string();
            }
        }
    }
    SAFE_RELEASE_URL.to_string()
}

fn build_client(is_loopback: bool) -> Result<Client, String> {
    let mut builder = Client::builder()
        .redirect(Policy::none())
        .timeout(REQUEST_TIMEOUT)
        .user_agent(concat!("VioletTerm/", env!("CARGO_PKG_VERSION")));
    if is_loopback {
        builder = builder.no_proxy();
    }
    builder.build().map_err(|err| match i18n::live() {
        Lang::ZhCn => format!("初始化更新检查客户端失败：{err}"),
        Lang::En => format!("Failed to initialize update client: {err}"),
    })
}

async fn fetch_release_body(url: &str) -> Result<Option<Vec<u8>>, String> {
    let loopback = url.starts_with("http://127.0.0.1:") || url.starts_with("http://[::1]:");
    let client = build_client(loopback)?;
    let mut resp = client
        .get(url)
        .header(reqwest::header::ACCEPT, "application/vnd.github+json")
        .send()
        .await
        .map_err(|err| {
            if err.is_timeout() {
                i18n::tr("检查更新超时，请稍后再试", "Update check timed out").to_string()
            } else {
                match i18n::live() {
                    Lang::ZhCn => format!("无法连接更新服务：{err}"),
                    Lang::En => format!("Unable to reach update server: {err}"),
                }
            }
        })?;
    let status = resp.status();
    if status == StatusCode::NOT_FOUND {
        return Ok(None);
    }
    if status == StatusCode::FORBIDDEN {
        return Err(i18n::tr(
            "检查更新请求过于频繁，请稍后再试",
            "Update check rate limited, please try again later",
        )
        .to_string());
    }
    if !status.is_success() {
        return Err(match i18n::live() {
            Lang::ZhCn => format!("更新服务返回异常（HTTP {}）", status.as_u16()),
            Lang::En => format!("Update server error (HTTP {})", status.as_u16()),
        });
    }
    if resp.content_length().is_some_and(|len| len > MAX_BODY_BYTES as u64) {
        return Err(i18n::tr(
            "更新服务返回内容过大，已安全拦截",
            "Update response exceeded size limit",
        )
        .to_string());
    }
    let mut out = Vec::new();
    while let Some(chunk) = resp.chunk().await.map_err(|err| match i18n::live() {
        Lang::ZhCn => format!("读取更新信息失败：{err}"),
        Lang::En => format!("Failed to read update response: {err}"),
    })? {
        if out.len().saturating_add(chunk.len()) > MAX_BODY_BYTES {
            return Err(i18n::tr(
                "更新服务返回内容过大，已安全拦截",
                "Update response exceeded size limit",
            )
            .to_string());
        }
        out.extend_from_slice(&chunk);
    }
    Ok(Some(out))
}

pub fn evaluate_release_json(body: &[u8], current_version: &str) -> Result<UpdateOutcome, String> {
    let release: ReleasePayload = serde_json::from_slice(body).map_err(|_| {
        i18n::tr("更新信息格式无法识别", "Unrecognized update payload").to_string()
    })?;
    if release.draft || release.prerelease {
        return Ok(UpdateOutcome::UpToDate);
    }
    let Some(remote) = parse_semver(&release.tag_name) else {
        return Ok(UpdateOutcome::UpToDate);
    };
    let Some(current) = parse_semver(current_version) else {
        return Ok(UpdateOutcome::UpToDate);
    };
    if remote > current {
        let version = format!("{}.{}.{}", remote.0, remote.1, remote.2);
        let url = sanitize_release_url(&release.html_url);
        Ok(UpdateOutcome::Available { version, url })
    } else {
        Ok(UpdateOutcome::UpToDate)
    }
}

pub async fn check_latest() -> Result<UpdateOutcome, String> {
    let (primary, fallback) = endpoints();
    let body = match fetch_release_body(&primary).await? {
        Some(body) => body,
        None => match fallback {
            Some(ref fb) => fetch_release_body(fb).await?.ok_or_else(|| {
                i18n::tr("暂未找到已发布的正式版本", "No published release found").to_string()
            })?,
            None => {
                return Err(
                    i18n::tr("暂未找到已发布的正式版本", "No published release found").to_string()
                );
            }
        },
    };
    evaluate_release_json(&body, CURRENT_VERSION)
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::{
        io::{AsyncReadExt as _, AsyncWriteExt as _},
        net::TcpListener,
    };

    #[test]
    fn semver_compares_numerically_and_rejects_prerelease() {
        assert_eq!(parse_semver("v1.2.0"), Some((1, 2, 0)));
        assert_eq!(parse_semver("1.10.3"), Some((1, 10, 3)));
        assert!(parse_semver("1.10.0").unwrap() > parse_semver("1.2.9").unwrap());
        assert_eq!(parse_semver("v1.3.0-beta.1"), None);
        assert_eq!(parse_semver("v01.2.0"), None);
        assert_eq!(parse_semver("1.02.0"), None);
        assert_eq!(parse_semver("1.2"), None);
        assert_eq!(parse_semver("abc"), None);
    }

    #[test]
    fn release_url_whitelist_blocks_untrusted_links() {
        let good = "https://github.com/CNVioletTech/VioletTerm/releases/tag/v1.3.0";
        assert_eq!(sanitize_release_url(good), good);
        let root = "https://github.com/CNVioletTech/VioletTerm/releases";
        assert_eq!(sanitize_release_url(root), root);
        let legacy = "https://github.com/CNVioletTech/ssh-tool/releases/tag/v1.3.0";
        assert_eq!(sanitize_release_url(legacy), legacy);
        assert_eq!(
            sanitize_release_url("https://github.com/CNVioletTech/VioletTerm/releases-evil/x"),
            SAFE_RELEASE_URL
        );
        assert_eq!(
            sanitize_release_url("https://github.com/CNVioletTech/VioletTerm/releases/../other"),
            SAFE_RELEASE_URL
        );
        assert_eq!(
            sanitize_release_url("https://github.com/CNVioletTech/VioletTerm/releases/%2e%2e/other"),
            SAFE_RELEASE_URL
        );
        assert_eq!(
            sanitize_release_url("https://github.com/CNVioletTech/VioletTerm/releases?redirect=https://evil.example.com"),
            SAFE_RELEASE_URL
        );
        assert_eq!(
            sanitize_release_url("https://github.com/CNVioletTech/VioletTerm/releases#frag"),
            SAFE_RELEASE_URL
        );
        assert_eq!(
            sanitize_release_url("https://user:pw@github.com/CNVioletTech/VioletTerm/releases"),
            SAFE_RELEASE_URL
        );
        assert_eq!(
            sanitize_release_url("https://github.com:443/CNVioletTech/VioletTerm/releases/tag/v1.3.0"),
            "https://github.com/CNVioletTech/VioletTerm/releases/tag/v1.3.0"
        );
        assert_eq!(
            sanitize_release_url("https://github.com:8443/CNVioletTech/VioletTerm/releases"),
            SAFE_RELEASE_URL
        );
        assert_eq!(
            sanitize_release_url("https://evil.example.com/download.dmg"),
            SAFE_RELEASE_URL
        );
        assert_eq!(sanitize_release_url("javascript:alert(1)"), SAFE_RELEASE_URL);
        assert_eq!(sanitize_release_url("file:///etc/passwd"), SAFE_RELEASE_URL);
    }

    #[tokio::test]
    async fn check_falls_back_on_404_and_caps_oversized_response() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            for idx in 0..3 {
                let (mut sock, _) = listener.accept().await.unwrap();
                let mut buf = [0u8; 1024];
                let _ = sock.read(&mut buf).await;
                let (status, body) = match idx {
                    0 => ("404 Not Found", "{}".to_string()),
                    1 => (
                        "200 OK",
                        r#"{"tag_name":"v9.9.9","html_url":"https://evil.example.com/x","draft":false,"prerelease":false}"#.to_string(),
                    ),
                    _ => ("200 OK", "a".repeat(MAX_BODY_BYTES + 16)),
                };
                let resp = format!(
                    "HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
                let _ = sock.write_all(resp.as_bytes()).await;
            }
        });

        let primary = format!("http://{addr}/primary");
        let fallback = format!("http://{addr}/fallback");
        let body_opt = fetch_release_body(&primary).await.unwrap();
        assert!(body_opt.is_none());
        let body = fetch_release_body(&fallback).await.unwrap().unwrap();
        let outcome = evaluate_release_json(&body, CURRENT_VERSION).unwrap();
        assert_eq!(
            outcome,
            UpdateOutcome::Available {
                version: "9.9.9".into(),
                url: SAFE_RELEASE_URL.into(),
            }
        );
        // 超出 64 KiB 必须拒绝。
        let oversized = fetch_release_body(&format!("http://{addr}/big")).await;
        assert!(oversized.is_err());
        server.abort();
    }
}
