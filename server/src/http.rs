//! HTTP/1.1 JSON 与流式 SSE 路由、请求体限流与慢连接超时。

use crate::{
    AppState, ServerLang,
    ai::{self, ClientChatReq},
    auth::{
        constant_time_eq, generate_token, hash_password, hash_token, normalize_email,
        validate_password, verify_password,
    },
    db::{PutVaultInput, PutVaultResult, UserRow},
    parse_accept_language,
};
use bytes::{BufMut as _, Bytes, BytesMut};
use http_body_util::{BodyExt as _, Full, combinators::BoxBody};
use hyper::{Method, Request, Response, StatusCode, body::Incoming, header};
use serde::{Deserialize, Serialize};
use std::{
    net::{IpAddr, SocketAddr},
    sync::Arc,
    time::Duration,
};

pub type BoxedBody = BoxBody<Bytes, std::io::Error>;

const MAX_AUTH_BODY: usize = 8 * 1024;
const MAX_AI_BODY: usize = 128 * 1024;
const MAX_VAULT_BODY: usize = 4 * 1024 * 1024;
const BODY_READ_TIMEOUT: Duration = Duration::from_secs(30);
const ARGON2_WAIT_TIMEOUT: Duration = Duration::from_secs(5);

#[derive(Serialize)]
struct ErrorBody {
    error: String,
}

#[derive(Deserialize)]
struct RegisterReq {
    email: String,
    password: String,
    #[serde(default)]
    invite_code: String,
}

#[derive(Deserialize)]
struct LoginReq {
    email: String,
    password: String,
}

#[derive(Deserialize)]
struct PutVaultReq {
    #[serde(default)]
    base_version: u64,
    #[serde(default)]
    force: bool,
    salt_b64: String,
    kdf_params: serde_json::Value,
    nonce_b64: String,
    ciphertext_b64: String,
    #[serde(default)]
    includes_secrets: bool,
    #[serde(default)]
    client_meta: String,
}

pub async fn handle(
    req: Request<Incoming>,
    peer: SocketAddr,
    state: Arc<AppState>,
) -> Response<BoxedBody> {
    let client_ip = extract_client_ip(&req, peer, state.config.trust_proxy);
    let lang = parse_accept_language(
        req.headers()
            .get(header::ACCEPT_LANGUAGE)
            .and_then(|v| v.to_str().ok()),
    );
    let method = req.method().clone();
    let path = req.uri().path().to_string();

    match (method, path.as_str()) {
        (Method::GET, "/v1/health") => json_response(
            StatusCode::OK,
            &serde_json::json!({
                "ok": true,
                "service": "violetterm-server",
                "version": env!("CARGO_PKG_VERSION"),
                "allow_register": state.config.allow_register,
                "invite_required": state.config.invite_code.as_ref().is_some_and(|c| !c.is_empty()),
                "ai_enabled": state.config.ai.is_some(),
            }),
        ),
        (Method::POST, "/v1/auth/register") => handle_register(req, &client_ip, state, lang).await,
        (Method::POST, "/v1/auth/login") => handle_login(req, &client_ip, state, lang).await,
        (Method::POST, "/v1/auth/logout") => handle_logout(req, state).await,
        (Method::GET, "/v1/me") => handle_me(req, state, lang).await,
        (Method::GET, "/v1/sync/vault") => handle_get_vault(req, state, lang).await,
        (Method::PUT, "/v1/sync/vault") => handle_put_vault(req, state, lang).await,
        (Method::GET, "/v1/ai/quota") => handle_ai_quota(req, state, lang).await,
        (Method::POST, "/v1/ai/chat") => handle_ai_chat(req, state, lang).await,
        _ => err_response(StatusCode::NOT_FOUND, lang.tr("接口不存在", "Endpoint not found")),
    }
}

/// 当 `TRUST_PROXY=true` 且直连来自回环/内网反代时，从 X-Forwarded-For 取最右侧合法 IP（或 X-Real-IP），
/// 避免客户端在最左侧伪造随机字符串绕过限流。
fn extract_client_ip(req: &Request<Incoming>, peer: SocketAddr, trust_proxy: bool) -> String {
    if trust_proxy && is_trusted_proxy_peer(peer.ip()) {
        if let Some(xff) = req
            .headers()
            .get("x-forwarded-for")
            .and_then(|v| v.to_str().ok())
            && xff.len() <= 1024
        {
            if let Some(ip) = xff
                .rsplit(',')
                .map(str::trim)
                .find_map(|s| s.parse::<IpAddr>().ok())
            {
                return ip.to_string();
            }
        }
        if let Some(real_ip) = req
            .headers()
            .get("x-real-ip")
            .and_then(|v| v.to_str().ok())
            && let Ok(ip) = real_ip.trim().parse::<IpAddr>()
        {
            return ip.to_string();
        }
    }
    peer.ip().to_string()
}

fn is_trusted_proxy_peer(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(v4) => v4.is_loopback() || v4.is_private() || v4.is_link_local(),
        IpAddr::V6(v6) => v6.is_loopback() || ((v6.segments()[0] & 0xfe00) == 0xfc00),
    }
}

async fn read_body_limited(
    req: Request<Incoming>,
    limit: usize,
    lang: ServerLang,
) -> Result<Bytes, Response<BoxedBody>> {
    if let Some(len) = req
        .headers()
        .get(header::CONTENT_LENGTH)
        .and_then(|v| v.to_str().ok())
        .and_then(|s| s.parse::<usize>().ok())
        && len > limit
    {
        return Err(err_response(
            StatusCode::PAYLOAD_TOO_LARGE,
            lang.tr("请求体积超过服务端上限", "Request body exceeds server limit"),
        ));
    }
    let mut body = req.into_body();
    let mut out = BytesMut::new();
    let read_fut = async {
        while let Some(frame) = body.frame().await {
            let frame = frame.map_err(|_| {
                err_response(
                    StatusCode::BAD_REQUEST,
                    lang.tr("读取请求体失败", "Failed to read request body"),
                )
            })?;
            if let Some(chunk) = frame.data_ref() {
                if out.len().saturating_add(chunk.len()) > limit {
                    return Err(err_response(
                        StatusCode::PAYLOAD_TOO_LARGE,
                        lang.tr("请求体积超过服务端上限", "Request body exceeds server limit"),
                    ));
                }
                out.put_slice(chunk);
            }
        }
        Ok(out.freeze())
    };
    match tokio::time::timeout(BODY_READ_TIMEOUT, read_fut).await {
        Ok(res) => res,
        Err(_) => Err(err_response(
            StatusCode::REQUEST_TIMEOUT,
            lang.tr("读取请求超时", "Request body timed out"),
        )),
    }
}

fn bearer_token(req: &Request<Incoming>) -> Option<String> {
    let raw = req.headers().get(header::AUTHORIZATION)?.to_str().ok()?;
    let token = raw.strip_prefix("Bearer ")?.trim();
    if token.len() < 32 || token.len() > 256 || !token.bytes().all(|b| b.is_ascii_alphanumeric()) {
        return None;
    }
    Some(token.to_string())
}

async fn require_user(
    req: &Request<Incoming>,
    state: &Arc<AppState>,
    lang: ServerLang,
) -> Result<(UserRow, String), Response<BoxedBody>> {
    let Some(token) = bearer_token(req) else {
        return Err(err_response(
            StatusCode::UNAUTHORIZED,
            lang.tr("登录已失效，请重新登录", "Session expired. Please sign in again."),
        ));
    };
    let thash = hash_token(&token);
    let st = state.clone();
    let thash_q = thash.clone();
    let verified = tokio::task::spawn_blocking(move || st.db.verify_session(&thash_q)).await;
    match verified {
        Ok(Ok(Some(user))) => Ok((user, thash)),
        Ok(Ok(None)) => Err(err_response(
            StatusCode::UNAUTHORIZED,
            lang.tr("登录已失效，请重新登录", "Session expired. Please sign in again."),
        )),
        _ => Err(err_response(
            StatusCode::INTERNAL_SERVER_ERROR,
            lang.tr("服务端校验会话失败", "Failed to verify session"),
        )),
    }
}

async fn handle_register(
    req: Request<Incoming>,
    client_ip: &str,
    state: Arc<AppState>,
    lang: ServerLang,
) -> Response<BoxedBody> {
    if !state.config.allow_register {
        return err_response(
            StatusCode::FORBIDDEN,
            lang.tr(
                "这台同步服务器已关闭新用户注册",
                "Registration is closed on this server",
            ),
        );
    }
    if !state.auth_limiter.allow(&format!("reg:{client_ip}")) {
        return err_response(
            StatusCode::TOO_MANY_REQUESTS,
            lang.tr("操作太频繁，请稍后再试", "Too many requests. Please try again later."),
        );
    }
    let body = match read_body_limited(req, MAX_AUTH_BODY, lang).await {
        Ok(b) => b,
        Err(resp) => return resp,
    };
    let parsed: RegisterReq = match serde_json::from_slice(&body) {
        Ok(v) => v,
        Err(_) => {
            return err_response(
                StatusCode::BAD_REQUEST,
                lang.tr("请求格式不对", "Invalid request format"),
            );
        }
    };
    if let Some(expected) = state.config.invite_code.as_deref().filter(|s| !s.is_empty())
        && !constant_time_eq(parsed.invite_code.trim(), expected)
    {
        return err_response(
            StatusCode::FORBIDDEN,
            lang.tr("邀请码不对", "Invalid invite code"),
        );
    }
    let email = match normalize_email(&parsed.email, lang) {
        Ok(e) => e,
        Err(msg) => return err_response(StatusCode::BAD_REQUEST, msg),
    };
    if let Err(msg) = validate_password(&parsed.password, lang) {
        return err_response(StatusCode::BAD_REQUEST, msg);
    }

    let _permit = match tokio::time::timeout(
        ARGON2_WAIT_TIMEOUT,
        state.argon2_sem.clone().acquire_owned(),
    )
    .await
    {
        Ok(Ok(p)) => p,
        _ => {
            return err_response(
                StatusCode::SERVICE_UNAVAILABLE,
                lang.tr("服务器繁忙，请稍后再试", "Server is busy. Please try again later."),
            );
        }
    };
    let password = parsed.password;
    let hashed = match tokio::task::spawn_blocking(move || hash_password(&password)).await {
        Ok(Ok(h)) => h,
        _ => {
            return err_response(
                StatusCode::INTERNAL_SERVER_ERROR,
                lang.tr("服务端密码处理失败", "Failed to process password"),
            );
        }
    };
    drop(_permit);

    let st_db = state.clone();
    let email_c = email.clone();
    let default_quota = state.config.ai_default_quota;
    let user = match tokio::task::spawn_blocking(move || {
        st_db.db.create_user(&email_c, &hashed, default_quota)
    })
    .await
    {
        Ok(Ok(Some(u))) => u,
        Ok(Ok(None)) => {
            return err_response(
                StatusCode::CONFLICT,
                lang.tr(
                    "这个邮箱已经注册过了，请直接登录",
                    "This email is already registered. Please sign in.",
                ),
            );
        }
        _ => {
            return err_response(
                StatusCode::INTERNAL_SERVER_ERROR,
                lang.tr("保存账号失败", "Failed to save account"),
            );
        }
    };

    let (token, thash) = generate_token();
    let ttl = state.config.session_ttl_secs;
    let st_db = state.clone();
    let uid = user.id;
    let expires_at =
        match tokio::task::spawn_blocking(move || st_db.db.create_session(uid, &thash, ttl)).await {
            Ok(Ok(exp)) => exp,
            _ => {
                return err_response(
                    StatusCode::INTERNAL_SERVER_ERROR,
                    lang.tr("创建登录会话失败", "Failed to create login session"),
                );
            }
        };
    json_response(
        StatusCode::CREATED,
        &serde_json::json!({
            "token": token,
            "email": user.email,
            "expires_at": expires_at,
        }),
    )
}

async fn handle_login(
    req: Request<Incoming>,
    client_ip: &str,
    state: Arc<AppState>,
    lang: ServerLang,
) -> Response<BoxedBody> {
    if !state.auth_limiter.allow(&format!("ip:{client_ip}")) {
        return err_response(
            StatusCode::TOO_MANY_REQUESTS,
            lang.tr(
                "尝试次数过多，请 1 分钟后再试",
                "Too many attempts. Please try again in 1 minute.",
            ),
        );
    }
    let body = match read_body_limited(req, MAX_AUTH_BODY, lang).await {
        Ok(b) => b,
        Err(resp) => return resp,
    };
    let parsed: LoginReq = match serde_json::from_slice(&body) {
        Ok(v) => v,
        Err(_) => {
            return err_response(
                StatusCode::BAD_REQUEST,
                lang.tr("请求格式不对", "Invalid request format"),
            );
        }
    };
    let email = match normalize_email(&parsed.email, lang) {
        Ok(e) => e,
        Err(_) => {
            return err_response(
                StatusCode::UNAUTHORIZED,
                lang.tr("邮箱或密码不对", "Invalid email or password"),
            );
        }
    };
    if !state.auth_limiter.allow(&format!("email:{email}")) {
        return err_response(
            StatusCode::TOO_MANY_REQUESTS,
            lang.tr(
                "该账号登录尝试过多，请稍后再试",
                "Too many login attempts for this account. Please try again later.",
            ),
        );
    }
    let st_db = state.clone();
    let email_q = email.clone();
    let user = match tokio::task::spawn_blocking(move || st_db.db.find_user_by_email(&email_q)).await
    {
        Ok(Ok(u)) => u,
        _ => {
            return err_response(
                StatusCode::INTERNAL_SERVER_ERROR,
                lang.tr("查询账号失败", "Failed to look up account"),
            );
        }
    };

    let _permit = match tokio::time::timeout(
        ARGON2_WAIT_TIMEOUT,
        state.argon2_sem.clone().acquire_owned(),
    )
    .await
    {
        Ok(Ok(p)) => p,
        _ => {
            return err_response(
                StatusCode::SERVICE_UNAVAILABLE,
                lang.tr("服务器繁忙，请稍后再试", "Server is busy. Please try again later."),
            );
        }
    };
    let stored_hash = user.as_ref().map(|u| u.password_hash.clone());
    let password = parsed.password;
    let ok = tokio::task::spawn_blocking(move || verify_password(&password, stored_hash.as_deref()))
        .await
        .unwrap_or(false);
    drop(_permit);

    let Some(user) = user.filter(|_| ok) else {
        return err_response(
            StatusCode::UNAUTHORIZED,
            lang.tr("邮箱或密码不对", "Invalid email or password"),
        );
    };

    let (token, thash) = generate_token();
    let ttl = state.config.session_ttl_secs;
    let st_db = state.clone();
    let uid = user.id;
    let expires_at =
        match tokio::task::spawn_blocking(move || st_db.db.create_session(uid, &thash, ttl)).await {
            Ok(Ok(exp)) => exp,
            _ => {
                return err_response(
                    StatusCode::INTERNAL_SERVER_ERROR,
                    lang.tr("创建登录会话失败", "Failed to create login session"),
                );
            }
        };
    json_response(
        StatusCode::OK,
        &serde_json::json!({
            "token": token,
            "email": user.email,
            "expires_at": expires_at,
        }),
    )
}

async fn handle_logout(req: Request<Incoming>, state: Arc<AppState>) -> Response<BoxedBody> {
    if let Some(token) = bearer_token(&req) {
        let thash = hash_token(&token);
        let _ = tokio::task::spawn_blocking(move || state.db.delete_session(&thash)).await;
    }
    json_response(StatusCode::OK, &serde_json::json!({ "ok": true }))
}

async fn handle_me(
    req: Request<Incoming>,
    state: Arc<AppState>,
    lang: ServerLang,
) -> Response<BoxedBody> {
    let (user, _) = match require_user(&req, &state, lang).await {
        Ok(u) => u,
        Err(resp) => return resp,
    };
    let st_db = state.clone();
    let uid = user.id;
    let (vault, quota) = match tokio::task::spawn_blocking(move || {
        Ok::<_, anyhow::Error>((st_db.db.get_vault_meta(uid)?, st_db.db.get_ai_quota(uid)?))
    })
    .await
    {
        Ok(Ok(pair)) => pair,
        _ => {
            return err_response(
                StatusCode::INTERNAL_SERVER_ERROR,
                lang.tr("读取账号状态失败", "Failed to load account status"),
            );
        }
    };
    let ai_summary = match &state.config.ai {
        Some(cfg) => serde_json::json!({
            "enabled": true,
            "quota_limit": quota.quota_limit,
            "quota_used": quota.quota_used,
            "quota_remaining": quota.quota_remaining,
            "tokens_used": quota.tokens_used,
            "default_model": cfg.default_model(),
            "models": cfg.models,
        }),
        None => serde_json::json!({
            "enabled": false,
            "quota_limit": quota.quota_limit,
            "quota_used": quota.quota_used,
            "quota_remaining": quota.quota_remaining,
            "tokens_used": quota.tokens_used,
            "default_model": "",
            "models": [],
        }),
    };
    json_response(
        StatusCode::OK,
        &serde_json::json!({
            "email": user.email,
            "created_at": user.created_at,
            "vault": vault,
            "ai": ai_summary,
        }),
    )
}

async fn handle_ai_quota(
    req: Request<Incoming>,
    state: Arc<AppState>,
    lang: ServerLang,
) -> Response<BoxedBody> {
    let (user, _) = match require_user(&req, &state, lang).await {
        Ok(u) => u,
        Err(resp) => return resp,
    };
    let st_db = state.clone();
    let uid = user.id;
    let (quota, recent) = match tokio::task::spawn_blocking(move || {
        Ok::<_, anyhow::Error>((st_db.db.get_ai_quota(uid)?, st_db.db.list_ai_usage(uid, 20)?))
    })
    .await
    {
        Ok(Ok(pair)) => pair,
        _ => {
            return err_response(
                StatusCode::INTERNAL_SERVER_ERROR,
                lang.tr("读取 AI 额度失败", "Failed to load AI quota"),
            );
        }
    };
    let (enabled, default_model, models) = match &state.config.ai {
        Some(cfg) => (true, cfg.default_model().to_string(), cfg.models.clone()),
        None => (false, String::new(), Vec::new()),
    };
    json_response(
        StatusCode::OK,
        &serde_json::json!({
            "enabled": enabled,
            "quota_limit": quota.quota_limit,
            "quota_used": quota.quota_used,
            "quota_remaining": quota.quota_remaining,
            "tokens_used": quota.tokens_used,
            "default_model": default_model,
            "models": models,
            "recent": recent,
        }),
    )
}

async fn handle_ai_chat(
    req: Request<Incoming>,
    state: Arc<AppState>,
    lang: ServerLang,
) -> Response<BoxedBody> {
    let (user, _) = match require_user(&req, &state, lang).await {
        Ok(u) => u,
        Err(resp) => return resp,
    };
    let body = match read_body_limited(req, MAX_AI_BODY, lang).await {
        Ok(b) => b,
        Err(resp) => return resp,
    };
    let parsed: ClientChatReq = match serde_json::from_slice(&body) {
        Ok(v) => v,
        Err(_) => {
            return err_response(
                StatusCode::BAD_REQUEST,
                lang.tr("AI 对话请求格式不对", "Invalid AI chat request format"),
            );
        }
    };
    ai::handle_chat(user.id, parsed, state, lang).await
}

async fn handle_get_vault(
    req: Request<Incoming>,
    state: Arc<AppState>,
    lang: ServerLang,
) -> Response<BoxedBody> {
    let (user, _) = match require_user(&req, &state, lang).await {
        Ok(u) => u,
        Err(resp) => return resp,
    };
    let st_db = state.clone();
    let uid = user.id;
    match tokio::task::spawn_blocking(move || st_db.db.get_vault(uid)).await {
        Ok(Ok(None)) => json_response(StatusCode::OK, &serde_json::json!({ "exists": false })),
        Ok(Ok(Some(v))) => json_response(
            StatusCode::OK,
            &serde_json::json!({
                "exists": true,
                "version": v.version,
                "salt_b64": v.salt_b64,
                "kdf_params": v.kdf_params,
                "nonce_b64": v.nonce_b64,
                "ciphertext_b64": v.ciphertext_b64,
                "includes_secrets": v.includes_secrets,
                "updated_at": v.updated_at,
                "client_meta": v.client_meta,
            }),
        ),
        _ => err_response(
            StatusCode::INTERNAL_SERVER_ERROR,
            lang.tr("读取云端密文失败", "Failed to load cloud vault"),
        ),
    }
}

async fn handle_put_vault(
    req: Request<Incoming>,
    state: Arc<AppState>,
    lang: ServerLang,
) -> Response<BoxedBody> {
    let (user, _) = match require_user(&req, &state, lang).await {
        Ok(u) => u,
        Err(resp) => return resp,
    };
    let body = match read_body_limited(req, MAX_VAULT_BODY, lang).await {
        Ok(b) => b,
        Err(resp) => return resp,
    };
    let parsed: PutVaultReq = match serde_json::from_slice(&body) {
        Ok(v) => v,
        Err(_) => {
            return err_response(
                StatusCode::BAD_REQUEST,
                lang.tr("密文请求格式不对", "Invalid vault request format"),
            );
        }
    };
    if parsed.salt_b64.len() < 16
        || parsed.salt_b64.len() > 128
        || parsed.nonce_b64.len() < 12
        || parsed.nonce_b64.len() > 64
        || parsed.ciphertext_b64.len() < 20
        || !parsed.kdf_params.is_object()
    {
        return err_response(
            StatusCode::BAD_REQUEST,
            lang.tr(
                "加密参数或密文字段不完整",
                "Incomplete encryption parameters or ciphertext",
            ),
        );
    }
    let kdf_params_json = match serde_json::to_string(&parsed.kdf_params) {
        Ok(s) if s.len() <= 512 => s,
        _ => {
            return err_response(
                StatusCode::BAD_REQUEST,
                lang.tr("KDF 参数异常", "Invalid KDF parameters"),
            );
        }
    };
    let client_meta: String = parsed
        .client_meta
        .chars()
        .filter(|c| !c.is_control())
        .take(64)
        .collect();

    let input = PutVaultInput {
        base_version: parsed.base_version,
        force: parsed.force,
        salt_b64: parsed.salt_b64,
        kdf_params_json,
        nonce_b64: parsed.nonce_b64,
        ciphertext_b64: parsed.ciphertext_b64,
        includes_secrets: parsed.includes_secrets,
        client_meta,
    };
    let st_db = state.clone();
    let uid = user.id;
    match tokio::task::spawn_blocking(move || st_db.db.put_vault(uid, input)).await {
        Ok(Ok(PutVaultResult::Saved(meta))) => json_response(StatusCode::OK, &meta),
        Ok(Ok(PutVaultResult::Conflict(current))) => json_response(
            StatusCode::CONFLICT,
            &serde_json::json!({
                "error": lang.tr(
                    "版本冲突：云端已被其他设备更新",
                    "Version conflict: cloud vault was updated by another device",
                ),
                "current": current,
            }),
        ),
        _ => err_response(
            StatusCode::INTERNAL_SERVER_ERROR,
            lang.tr("保存云端密文失败", "Failed to save cloud vault"),
        ),
    }
}

fn json_response<T: Serialize>(status: StatusCode, body: &T) -> Response<BoxedBody> {
    let bytes = serde_json::to_vec(body).unwrap_or_else(|_| b"{\"error\":\"encode\"}".to_vec());
    Response::builder()
        .status(status)
        .header(header::CONTENT_TYPE, "application/json; charset=utf-8")
        .header(header::CACHE_CONTROL, "no-store")
        .header("X-Content-Type-Options", "nosniff")
        .body(
            Full::new(Bytes::from(bytes))
                .map_err(|never| match never {})
                .boxed(),
        )
        .expect("response")
}

fn err_response(status: StatusCode, msg: &str) -> Response<BoxedBody> {
    json_response(
        status,
        &ErrorBody {
            error: msg.to_string(),
        },
    )
}
