//! 云端 AI 中转与流式 SSE 透传：
//! - 严格校验上游地址与模型白名单，防 SSRF 重定向与未授权高价模型滥用；
//! - 原子预扣 1 次额度，上游在吐出首段正文前失败则自动退还额度；
//! - 实时透传 SSE `data:` 帧并在 `[DONE]` 前追加 `event: quota`，让客户端零额外请求更新剩余次数与 Token 消耗；
//! - 严禁把 `AI_UPSTREAM_KEY` 写进日志或返回给客户端。

use crate::{AppState, ServerLang, db::AiQuotaSnapshot, detect_cli_lang, http::BoxedBody};
use bytes::Bytes;
use http_body_util::{BodyExt as _, Full};
use hyper::{
    Response, StatusCode,
    body::{Body, Frame},
    header,
};
use reqwest::{Client, redirect::Policy};
use serde::{Deserialize, Serialize};
use std::{
    pin::Pin,
    sync::Arc,
    task::{Context, Poll},
    time::Duration,
};
use tokio::sync::mpsc;
use zeroize::Zeroizing;

const MAX_AI_MESSAGES: usize = 32;
const MAX_AI_TOTAL_CHARS: usize = 32_000;
const MAX_UPSTREAM_RAW_BYTES: usize = 2 * 1024 * 1024;
const MAX_STREAM_DURATION: Duration = Duration::from_secs(180);
const CLIENT_SEND_TIMEOUT: Duration = Duration::from_secs(30);
const UPSTREAM_CONNECT_TIMEOUT: Duration = Duration::from_secs(15);
const UPSTREAM_READ_TIMEOUT: Duration = Duration::from_secs(60);
const MAX_REQ_TOKENS: u64 = 100_000_000;

/// RAII 额度预扣守卫：任何提前取消、断连或 panic 都会在 Drop 时自动异步退还，
/// 只有在显式退款或确认入账时才解除武装，绝不漏退也不重复退。
struct QuotaGuard {
    state: Arc<AppState>,
    user_id: i64,
    armed: bool,
}

impl QuotaGuard {
    fn new(state: Arc<AppState>, user_id: i64) -> Self {
        Self {
            state,
            user_id,
            armed: true,
        }
    }

    fn disarm(&mut self) {
        self.armed = false;
    }

    async fn refund_now(mut self) {
        if self.armed {
            self.armed = false;
            refund_quietly(&self.state, self.user_id).await;
        }
    }
}

impl Drop for QuotaGuard {
    fn drop(&mut self) {
        if self.armed {
            self.armed = false;
            let st = self.state.clone();
            let uid = self.user_id;
            if let Ok(handle) = tokio::runtime::Handle::try_current() {
                handle.spawn_blocking(move || {
                    let _ = st.db.refund_ai_quota(uid);
                });
            }
        }
    }
}

#[derive(Clone)]
pub struct AiServerConfig {
    pub upstream_url: String,
    pub upstream_key: Option<Zeroizing<String>>,
    pub models: Vec<String>,
}

impl std::fmt::Debug for AiServerConfig {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("AiServerConfig")
            .field("upstream_url", &self.upstream_url)
            .field("has_key", &self.upstream_key.is_some())
            .field("models", &self.models)
            .finish()
    }
}

impl AiServerConfig {
    pub fn default_model(&self) -> &str {
        self.models
            .first()
            .map(String::as_str)
            .unwrap_or("deepseek-chat")
    }

    pub fn is_allowed_model(&self, model: &str) -> bool {
        self.models.iter().any(|m| m == model)
    }
}

pub fn validate_upstream_url(raw: &str) -> anyhow::Result<String> {
    let lang = detect_cli_lang();
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        anyhow::bail!(lang.tr("AI_UPSTREAM_URL 不能为空", "AI_UPSTREAM_URL cannot be empty"));
    }
    if trimmed.len() > 384 || trimmed.chars().any(|c| c.is_control() || c.is_whitespace()) {
        anyhow::bail!(lang.tr("AI_UPSTREAM_URL 格式不对", "Invalid AI_UPSTREAM_URL format"));
    }
    let mut url = reqwest::Url::parse(trimmed).map_err(|_| {
        anyhow::anyhow!(lang.tr(
            "AI_UPSTREAM_URL 必须是合法的 http:// 或 https:// 地址",
            "AI_UPSTREAM_URL must be a valid http:// or https:// URL"
        ))
    })?;
    if !matches!(url.scheme(), "http" | "https") || url.host_str().is_none() {
        anyhow::bail!(lang.tr(
            "AI_UPSTREAM_URL 只支持 http:// 或 https://",
            "AI_UPSTREAM_URL must use http:// or https://"
        ));
    }
    if !url.username().is_empty() || url.password().is_some() {
        anyhow::bail!(lang.tr(
            "不要把密钥写在 AI_UPSTREAM_URL 里，请用 AI_UPSTREAM_KEY",
            "Do not put credentials in AI_UPSTREAM_URL; use AI_UPSTREAM_KEY instead"
        ));
    }
    if url.query().is_some() || url.fragment().is_some() {
        anyhow::bail!(lang.tr(
            "AI_UPSTREAM_URL 不要带查询参数或锚点",
            "AI_UPSTREAM_URL must not contain query parameters or fragments"
        ));
    }
    let clean_path = url.path().trim_end_matches('/').to_string();
    url.set_path(&clean_path);
    Ok(url.as_str().trim_end_matches('/').to_string())
}

pub fn parse_models_list(raw: &str) -> Vec<String> {
    let mut out = Vec::new();
    for part in raw.split(',') {
        let m = part.trim();
        if !m.is_empty()
            && m.len() <= 128
            && !m.chars().any(char::is_control)
            && !out.iter().any(|x| x == m)
        {
            out.push(m.to_string());
        }
    }
    if out.is_empty() {
        out.push("deepseek-chat".into());
    }
    out
}

pub fn build_upstream_client(upstream_url: &str) -> anyhow::Result<Client> {
    let mut b = Client::builder()
        .redirect(Policy::none())
        .connect_timeout(UPSTREAM_CONNECT_TIMEOUT)
        .read_timeout(UPSTREAM_READ_TIMEOUT)
        .user_agent(concat!("violetterm-server/", env!("CARGO_PKG_VERSION")));
    if is_loopback_url(upstream_url) {
        b = b.no_proxy();
    }
    b.build().map_err(|e| match detect_cli_lang() {
        ServerLang::Zh => anyhow::anyhow!("初始化上游 AI 客户端失败：{e}"),
        ServerLang::En => anyhow::anyhow!("Failed to initialize upstream AI HTTP client: {e}"),
    })
}

fn is_loopback_url(raw: &str) -> bool {
    let Ok(url) = reqwest::Url::parse(raw) else {
        return false;
    };
    let Some(host) = url.host_str() else {
        return false;
    };
    let bare = host.trim_matches(|c| c == '[' || c == ']');
    bare.eq_ignore_ascii_case("localhost")
        || bare
            .parse::<std::net::IpAddr>()
            .is_ok_and(|ip| ip.is_loopback())
}

fn completions_url(base: &str) -> String {
    if base.ends_with("/chat/completions") {
        base.to_string()
    } else {
        format!("{base}/chat/completions")
    }
}

#[derive(Deserialize)]
pub struct ClientChatReq {
    #[serde(default)]
    pub model: String,
    pub messages: Vec<ClientMessage>,
    #[serde(default = "default_true")]
    pub stream: bool,
    #[serde(default)]
    pub max_tokens: Option<u32>,
}

fn default_true() -> bool {
    true
}

#[derive(Clone, Deserialize, Serialize)]
pub struct ClientMessage {
    pub role: String,
    pub content: String,
}

#[derive(Serialize)]
struct UpstreamRequest {
    model: String,
    messages: Vec<ClientMessage>,
    stream: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    stream_options: Option<StreamOptions>,
    #[serde(skip_serializing_if = "Option::is_none")]
    max_tokens: Option<u32>,
}

#[derive(Serialize)]
struct StreamOptions {
    include_usage: bool,
}

#[derive(Deserialize)]
struct UpstreamChunkInspect {
    #[serde(default)]
    choices: Vec<UpstreamChoice>,
    #[serde(default)]
    usage: Option<UpstreamUsage>,
}

#[derive(Deserialize)]
struct UpstreamChoice {
    #[serde(default)]
    delta: Option<UpstreamDelta>,
    #[serde(default)]
    message: Option<UpstreamDelta>,
}

#[derive(Deserialize)]
struct UpstreamDelta {
    #[serde(default)]
    content: Option<String>,
}

#[derive(Clone, Copy, Default, Deserialize)]
struct UpstreamUsage {
    #[serde(default)]
    prompt_tokens: u64,
    #[serde(default)]
    completion_tokens: u64,
    #[serde(default)]
    total_tokens: u64,
}

/// 轻量 mpsc 流式响应体（零额外异步流依赖）。
struct MpscBody {
    rx: mpsc::Receiver<Result<Frame<Bytes>, std::io::Error>>,
}

impl Body for MpscBody {
    type Data = Bytes;
    type Error = std::io::Error;

    fn poll_frame(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
    ) -> Poll<Option<Result<Frame<Self::Data>, Self::Error>>> {
        self.rx.poll_recv(cx)
    }
}

fn full_json<T: Serialize>(status: StatusCode, body: &T) -> Response<BoxedBody> {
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

fn sanitize_upstream_err(raw: &str, key: Option<&str>) -> String {
    let mut clean: String = raw
        .chars()
        .map(|c| if c.is_control() { ' ' } else { c })
        .collect();
    if let Some(k) = key.map(str::trim).filter(|k| !k.is_empty())
        && clean.contains(k)
    {
        clean = clean.replace(k, "***");
    }
    clean.trim().chars().take(180).collect()
}

fn estimate_tokens(chars: usize) -> u64 {
    // 兜底估算（上游不返回 usage 时使用，中英混排粗估每 ~2.5 字符 1 token）。
    ((chars as f64) / 2.5).ceil().max(1.0) as u64
}

pub async fn handle_chat(
    user_id: i64,
    parsed: ClientChatReq,
    state: Arc<AppState>,
    lang: ServerLang,
) -> Response<BoxedBody> {
    let (Some(ai_cfg), Some(client)) = (state.config.ai.as_ref(), state.ai_client.as_ref()) else {
        return full_json(
            StatusCode::SERVICE_UNAVAILABLE,
            &serde_json::json!({
                "error": lang.tr(
                    "这台同步服务器暂未开启云端 AI 中转",
                    "Cloud AI relay is not enabled on this server",
                ),
                "code": "ai_disabled",
            }),
        );
    };
    if !state.ai_limiter.allow(&format!("ai:{user_id}")) {
        return full_json(
            StatusCode::TOO_MANY_REQUESTS,
            &serde_json::json!({
                "error": lang.tr(
                    "AI 请求太频繁，请稍后再试",
                    "Too many AI requests. Please try again later.",
                )
            }),
        );
    }

    // 校验模型白名单与消息内容长度
    let model = if parsed.model.trim().is_empty() {
        ai_cfg.default_model().to_string()
    } else {
        parsed.model.trim().to_string()
    };
    if !ai_cfg.is_allowed_model(&model) {
        return full_json(
            StatusCode::BAD_REQUEST,
            &serde_json::json!({
                "error": match lang {
                    ServerLang::Zh => format!("服务端未开放模型 {model}"),
                    ServerLang::En => format!("Model \"{model}\" is not enabled on this server"),
                },
                "allowed_models": ai_cfg.models,
            }),
        );
    }
    if parsed.messages.is_empty() || parsed.messages.len() > MAX_AI_MESSAGES {
        return full_json(
            StatusCode::BAD_REQUEST,
            &serde_json::json!({
                "error": lang.tr("对话消息条数不合法", "Invalid number of chat messages")
            }),
        );
    }
    let mut total_prompt_chars = 0usize;
    let mut has_user = false;
    for m in &parsed.messages {
        if !matches!(m.role.as_str(), "system" | "user" | "assistant") {
            return full_json(
                StatusCode::BAD_REQUEST,
                &serde_json::json!({
                    "error": lang.tr("消息角色不合法", "Invalid message role")
                }),
            );
        }
        if m.role == "user" && !m.content.trim().is_empty() {
            has_user = true;
        }
        total_prompt_chars = total_prompt_chars.saturating_add(m.content.chars().count());
    }
    if !has_user || total_prompt_chars > MAX_AI_TOTAL_CHARS {
        return full_json(
            StatusCode::BAD_REQUEST,
            &serde_json::json!({
                "error": lang.tr(
                    "提问内容为空或超出长度上限",
                    "Prompt is empty or exceeds the maximum length",
                )
            }),
        );
    }

    // 限制上游并发流数量
    let permit = match state.ai_sem.clone().try_acquire_owned() {
        Ok(p) => p,
        Err(_) => {
            return full_json(
                StatusCode::SERVICE_UNAVAILABLE,
                &serde_json::json!({
                    "error": lang.tr(
                        "服务端 AI 并发已满，请稍后再试",
                        "Server AI concurrency limit reached. Please try again later.",
                    )
                }),
            );
        }
    };

    // 原子预扣 1 次额度，并用 RAII 守卫兜底防取消/panic 漏退
    let st_db = state.clone();
    let reserved = match tokio::task::spawn_blocking(move || st_db.db.reserve_ai_quota(user_id)).await {
        Ok(Ok(Ok(snap))) => snap,
        Ok(Ok(Err(cur))) => {
            return full_json(
                StatusCode::PAYMENT_REQUIRED,
                &serde_json::json!({
                    "error": match lang {
                        ServerLang::Zh => format!(
                            "云端 AI 额度已用完（0 / {} 次），请联系管理员增加额度或切换本地指南 / 自定义模型",
                            cur.quota_limit
                        ),
                        ServerLang::En => format!(
                            "Cloud AI quota exhausted (0 / {}). Contact your admin to add quota, or switch to Local Guide / Custom Model.",
                            cur.quota_limit
                        ),
                    },
                    "code": "quota_exceeded",
                    "quota": cur,
                }),
            );
        }
        _ => {
            return full_json(
                StatusCode::INTERNAL_SERVER_ERROR,
                &serde_json::json!({
                    "error": lang.tr("读取云端 AI 额度失败", "Failed to read Cloud AI quota")
                }),
            );
        }
    };
    let mut guard = QuotaGuard::new(state.clone(), user_id);
    let deadline = tokio::time::Instant::now() + MAX_STREAM_DURATION;

    let endpoint = completions_url(&ai_cfg.upstream_url);
    let max_tokens = parsed.max_tokens.map(|n| n.clamp(1, 4096));
    let wire = UpstreamRequest {
        model: model.clone(),
        messages: parsed.messages,
        stream: parsed.stream,
        stream_options: parsed.stream.then_some(StreamOptions {
            include_usage: true,
        }),
        max_tokens,
    };

    let mut req_builder = client
        .post(&endpoint)
        .header(reqwest::header::ACCEPT, "text/event-stream")
        .json(&wire);
    if let Some(key) = ai_cfg.upstream_key.as_deref() {
        req_builder = req_builder.bearer_auth(key.as_str());
    }

    let mut resp = match tokio::time::timeout_at(deadline, req_builder.send()).await {
        Ok(Ok(r)) => r,
        Ok(Err(err)) => {
            guard.refund_now().await;
            let msg = if err.is_timeout() {
                lang.tr(
                    "上游大模型响应超时，已自动退还本次额度，请稍后再试",
                    "Upstream AI model timed out (quota refunded). Please try again later.",
                )
            } else {
                lang.tr(
                    "服务端连不上上游大模型接口，已自动退还本次额度",
                    "Server cannot reach upstream AI endpoint (quota refunded).",
                )
            };
            return full_json(StatusCode::BAD_GATEWAY, &serde_json::json!({ "error": msg }));
        }
        Err(_) => {
            guard.refund_now().await;
            return full_json(
                StatusCode::BAD_GATEWAY,
                &serde_json::json!({
                    "error": lang.tr(
                        "上游大模型响应超时，已自动退还本次额度，请稍后再试",
                        "Upstream AI model timed out (quota refunded). Please try again later.",
                    )
                }),
            );
        }
    };

    let status = resp.status();
    if !status.is_success() {
        guard.refund_now().await;
        // 上游 401/403 经常在 error.message 里回显脱敏前缀/后缀密钥或管理员账单信息，绝不透传原文。
        if status == reqwest::StatusCode::UNAUTHORIZED || status == reqwest::StatusCode::FORBIDDEN {
            return full_json(
                StatusCode::BAD_GATEWAY,
                &serde_json::json!({
                    "error": lang.tr(
                        "上游大模型鉴权失败（请联系管理员检查服务端 AI 配置或账户余额），已自动退还本次额度",
                        "Upstream AI authentication failed (contact admin to check server AI config or balance). Quota refunded.",
                    )
                }),
            );
        }
        let err_deadline = (tokio::time::Instant::now() + Duration::from_secs(5)).min(deadline);
        let mut err_buf = Vec::new();
        while let Ok(Ok(Some(chunk))) = tokio::time::timeout_at(err_deadline, resp.chunk()).await {
            let remain = 8192usize.saturating_sub(err_buf.len());
            if remain == 0 {
                break;
            }
            err_buf.extend_from_slice(&chunk[..chunk.len().min(remain)]);
        }
        let body_str = String::from_utf8_lossy(&err_buf);
        let upstream_msg = serde_json::from_str::<serde_json::Value>(&body_str)
            .ok()
            .and_then(|v| v["error"]["message"].as_str().map(str::to_string))
            .unwrap_or_default();
        let clean = sanitize_upstream_err(&upstream_msg, ai_cfg.upstream_key.as_deref().map(String::as_str));
        let msg = if clean.is_empty() {
            match lang {
                ServerLang::Zh => format!(
                    "上游大模型返回错误（HTTP {}），已自动退还本次额度",
                    status.as_u16()
                ),
                ServerLang::En => format!(
                    "Upstream AI returned HTTP {} (quota refunded)",
                    status.as_u16()
                ),
            }
        } else {
            match lang {
                ServerLang::Zh => format!(
                    "上游大模型返回错误（HTTP {}）：{clean}（已退还本次额度）",
                    status.as_u16()
                ),
                ServerLang::En => format!(
                    "Upstream AI returned HTTP {}: {clean} (quota refunded)",
                    status.as_u16()
                ),
            }
        };
        return full_json(StatusCode::BAD_GATEWAY, &serde_json::json!({ "error": msg }));
    }

    let content_type = resp
        .headers()
        .get(reqwest::header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .unwrap_or("")
        .to_ascii_lowercase();

    // 若上游直接回整包 JSON（非 SSE），在内存中转为标准 SSE + event: quota 发回客户端，统一协议。
    if content_type.contains("application/json") {
        let mut raw = Vec::new();
        loop {
            match tokio::time::timeout_at(deadline, resp.chunk()).await {
                Ok(Ok(Some(chunk))) => {
                    if raw.len().saturating_add(chunk.len()) > 512 * 1024 {
                        guard.refund_now().await;
                        return full_json(
                            StatusCode::BAD_GATEWAY,
                            &serde_json::json!({
                                "error": lang.tr(
                                    "上游返回体积过大，已退还本次额度",
                                    "Upstream response is too large (quota refunded)",
                                )
                            }),
                        );
                    }
                    raw.extend_from_slice(&chunk);
                }
                Ok(Ok(None)) => break,
                Ok(Err(_)) | Err(_) => {
                    guard.refund_now().await;
                    return full_json(
                        StatusCode::BAD_GATEWAY,
                        &serde_json::json!({
                            "error": lang.tr(
                                "读取上游大模型响应超时或中断，已退还本次额度",
                                "Upstream AI response timed out or disconnected (quota refunded)",
                            )
                        }),
                    );
                }
            }
        }
        let text = String::from_utf8_lossy(&raw).to_string();
        let parsed_chunk = serde_json::from_str::<UpstreamChunkInspect>(&text).ok();
        let reply_text = parsed_chunk
            .as_ref()
            .and_then(|c| {
                c.choices
                    .iter()
                    .find_map(|ch| ch.message.as_ref().or(ch.delta.as_ref()).and_then(|d| d.content.clone()))
            })
            .unwrap_or_default();
        if reply_text.is_empty() {
            guard.refund_now().await;
            return full_json(
                StatusCode::BAD_GATEWAY,
                &serde_json::json!({
                    "error": lang.tr(
                        "上游大模型未返回正文内容，已退还本次额度",
                        "Upstream AI returned an empty response (quota refunded)",
                    )
                }),
            );
        }
        let usage = parsed_chunk.and_then(|c| c.usage).unwrap_or_default();
        let (pt, ct, tt) = resolve_usage(usage, total_prompt_chars, reply_text.chars().count());
        guard.disarm();
        let snap = record_usage_or_fallback(&state, user_id, &model, pt, ct, tt, reserved).await;
        let sse = format!(
            "data: {}\n\nevent: quota\ndata: {}\n\ndata: [DONE]\n\n",
            serde_json::json!({"choices":[{"delta":{"content": reply_text}}]}),
            quota_event_json(&snap, tt, &model),
        );
        drop(permit);
        return Response::builder()
            .status(StatusCode::OK)
            .header(header::CONTENT_TYPE, "text/event-stream; charset=utf-8")
            .header(header::CACHE_CONTROL, "no-store")
            .header("X-Content-Type-Options", "nosniff")
            .body(
                Full::new(Bytes::from(sse))
                    .map_err(|never| match never {})
                    .boxed(),
            )
            .expect("response");
    }

    // 实时 SSE 流式透传（监控客户端断开 + 写超时防慢读 DoS 占满 ai_sem）
    let (tx, rx) = mpsc::channel::<Result<Frame<Bytes>, std::io::Error>>(32);
    let state_bg = state.clone();
    tokio::spawn(async move {
        let _permit = permit;
        let mut guard = guard;
        let mut line_buf: Vec<u8> = Vec::new();
        let mut total_raw = 0usize;
        let mut got_text_chars = 0usize;
        let mut usage = UpstreamUsage::default();
        let mut saw_done = false;
        let mut upstream_err = false;
        let mut client_gone = false;

        async fn send_frame(
            tx: &mpsc::Sender<Result<Frame<Bytes>, std::io::Error>>,
            deadline: tokio::time::Instant,
            bytes: Bytes,
        ) -> bool {
            let send_dl = (tokio::time::Instant::now() + CLIENT_SEND_TIMEOUT).min(deadline);
            matches!(
                tokio::time::timeout_at(send_dl, tx.send(Ok(Frame::data(bytes)))).await,
                Ok(Ok(()))
            )
        }

        async fn process_sse_line(
            line_bytes: &[u8],
            tx: &mpsc::Sender<Result<Frame<Bytes>, std::io::Error>>,
            deadline: tokio::time::Instant,
            got_text_chars: &mut usize,
            usage: &mut UpstreamUsage,
            saw_done: &mut bool,
            client_gone: &mut bool,
        ) {
            let line = String::from_utf8_lossy(line_bytes);
            let trimmed = line.trim_end_matches('\r');
            let Some(payload) = trimmed.strip_prefix("data:") else {
                return;
            };
            let data = payload.trim();
            if data == "[DONE]" {
                *saw_done = true;
                return;
            }
            if data.is_empty() {
                return;
            }
            let mut chunk_chars = 0usize;
            if let Ok(ins) = serde_json::from_str::<UpstreamChunkInspect>(data) {
                for ch in &ins.choices {
                    if let Some(t) = ch
                        .delta
                        .as_ref()
                        .or(ch.message.as_ref())
                        .and_then(|d| d.content.as_deref())
                    {
                        chunk_chars = chunk_chars.saturating_add(t.chars().count());
                    }
                }
                if let Some(u) = ins.usage
                    && (u.total_tokens > 0 || u.prompt_tokens > 0 || u.completion_tokens > 0)
                {
                    *usage = u;
                }
            }
            let frame_bytes = Bytes::from(format!("data: {data}\n\n"));
            if send_frame(tx, deadline, frame_bytes).await {
                // 只有在帧成功递交给客户端发送队列后才计入已送达字数，避免断连误扣费。
                *got_text_chars = got_text_chars.saturating_add(chunk_chars);
            } else {
                *client_gone = true;
            }
        }

        loop {
            let next = tokio::select! {
                _ = tx.closed() => {
                    client_gone = true;
                    break;
                }
                res = tokio::time::timeout_at(deadline, resp.chunk()) => match res {
                    Ok(Ok(c)) => c,
                    Ok(Err(_)) | Err(_) => {
                        upstream_err = true;
                        break;
                    }
                }
            };
            let Some(chunk) = next else {
                break;
            };
            total_raw = total_raw.saturating_add(chunk.len());
            if total_raw > MAX_UPSTREAM_RAW_BYTES {
                break;
            }
            for &b in chunk.as_ref() {
                if b == b'\n' {
                    process_sse_line(
                        &line_buf,
                        &tx,
                        deadline,
                        &mut got_text_chars,
                        &mut usage,
                        &mut saw_done,
                        &mut client_gone,
                    )
                    .await;
                    line_buf.clear();
                    if saw_done || client_gone {
                        break;
                    }
                } else if line_buf.len() < 64 * 1024 {
                    line_buf.push(b);
                }
            }
            if saw_done || client_gone {
                break;
            }
        }

        // EOF 时把末尾未带换行的残留 data 行也冲刷掉
        if !saw_done && !client_gone && !upstream_err && !line_buf.is_empty() {
            process_sse_line(
                &line_buf,
                &tx,
                deadline,
                &mut got_text_chars,
                &mut usage,
                &mut saw_done,
                &mut client_gone,
            )
            .await;
        }

        if got_text_chars == 0 {
            guard.refund_now().await;
            return;
        }

        let (pt, ct, tt) = resolve_usage(usage, total_prompt_chars, got_text_chars);
        guard.disarm();
        let snap = record_usage_or_fallback(&state_bg, user_id, &model, pt, ct, tt, reserved).await;
        if client_gone {
            return;
        }
        let tail = if upstream_err {
            format!(
                "event: quota\ndata: {}\n\nevent: error\ndata: {}\n\n",
                quota_event_json(&snap, tt, &model),
                serde_json::json!({
                    "error": lang.tr(
                        "上游大模型响应中途断开，上方内容已保留",
                        "Upstream AI stream disconnected; partial content above was kept",
                    )
                }),
            )
        } else {
            format!(
                "event: quota\ndata: {}\n\ndata: [DONE]\n\n",
                quota_event_json(&snap, tt, &model),
            )
        };
        let _ = send_frame(&tx, deadline, Bytes::from(tail)).await;
    });

    Response::builder()
        .status(StatusCode::OK)
        .header(header::CONTENT_TYPE, "text/event-stream; charset=utf-8")
        .header(header::CACHE_CONTROL, "no-store")
        .header("X-Content-Type-Options", "nosniff")
        .body(MpscBody { rx }.boxed())
        .expect("response")
}

fn resolve_usage(u: UpstreamUsage, prompt_chars: usize, completion_chars: usize) -> (u64, u64, u64) {
    let clamp = |v: u64| v.min(MAX_REQ_TOKENS);
    if u.total_tokens > 0 {
        (clamp(u.prompt_tokens), clamp(u.completion_tokens), clamp(u.total_tokens))
    } else if u.prompt_tokens > 0 || u.completion_tokens > 0 {
        let pt = clamp(u.prompt_tokens);
        let ct = clamp(u.completion_tokens);
        (pt, ct, clamp(pt.saturating_add(ct)))
    } else {
        let pt = clamp(estimate_tokens(prompt_chars));
        let ct = clamp(estimate_tokens(completion_chars));
        (pt, ct, clamp(pt.saturating_add(ct)))
    }
}

fn quota_event_json(snap: &AiQuotaSnapshot, request_tokens: u64, model: &str) -> serde_json::Value {
    serde_json::json!({
        "quota_limit": snap.quota_limit,
        "quota_used": snap.quota_used,
        "quota_remaining": snap.quota_remaining,
        "tokens_used": snap.tokens_used,
        "request_tokens": request_tokens,
        "model": model,
    })
}

async fn refund_quietly(state: &Arc<AppState>, user_id: i64) {
    let st = state.clone();
    let _ = tokio::task::spawn_blocking(move || st.db.refund_ai_quota(user_id)).await;
}

async fn record_usage_or_fallback(
    state: &Arc<AppState>,
    user_id: i64,
    model: &str,
    prompt_tokens: u64,
    completion_tokens: u64,
    total_tokens: u64,
    fallback: AiQuotaSnapshot,
) -> AiQuotaSnapshot {
    let st = state.clone();
    let m = model.to_string();
    tokio::task::spawn_blocking(move || {
        st.db
            .record_ai_usage(user_id, &m, prompt_tokens, completion_tokens, total_tokens)
    })
    .await
    .ok()
    .and_then(|r| r.ok())
    .unwrap_or(fallback)
}
