//! SSH Tool 开源自建同步与云端 AI 额度服务端核心库（可供 `main.rs` 与集成测试共用）。

pub mod ai;
pub mod auth;
pub mod db;
pub mod http;

use ai::AiServerConfig;
use anyhow::Result;
use auth::RateLimiter;
use db::{DEFAULT_AI_QUOTA, Db};
use hyper::{server::conn::http1, service::service_fn};
use hyper_util::rt::{TokioIo, TokioTimer};
use std::{net::SocketAddr, path::PathBuf, sync::Arc, time::Duration};
use tokio::{
    net::TcpListener,
    sync::{Semaphore, oneshot},
};

#[derive(Clone, Debug)]
pub struct ServerConfig {
    pub listen_addr: SocketAddr,
    pub db_path: PathBuf,
    pub allow_register: bool,
    pub invite_code: Option<String>,
    pub trust_proxy: bool,
    pub session_ttl_secs: i64,
    pub ai: Option<AiServerConfig>,
    pub ai_default_quota: u64,
    pub ai_rate_limit_per_min: usize,
}

impl Default for ServerConfig {
    fn default() -> Self {
        Self {
            listen_addr: "127.0.0.1:8787".parse().expect("addr"),
            db_path: PathBuf::from("./data/sync.db"),
            allow_register: true,
            invite_code: None,
            trust_proxy: false,
            session_ttl_secs: 30 * 24 * 3600,
            ai: None,
            ai_default_quota: DEFAULT_AI_QUOTA,
            ai_rate_limit_per_min: 20,
        }
    }
}

pub struct AppState {
    pub config: ServerConfig,
    pub db: Db,
    pub auth_limiter: RateLimiter,
    pub ai_limiter: RateLimiter,
    pub argon2_sem: Arc<Semaphore>,
    pub conn_sem: Arc<Semaphore>,
    pub ai_sem: Arc<Semaphore>,
    pub ai_client: Option<reqwest::Client>,
}

impl AppState {
    pub fn open(config: ServerConfig) -> Result<Arc<Self>> {
        let db = Db::open(&config.db_path)?;
        auth::init_dummy_hash();
        let ai_client = match &config.ai {
            Some(cfg) => Some(ai::build_upstream_client(&cfg.upstream_url)?),
            None => None,
        };
        let ai_limit = config.ai_rate_limit_per_min.clamp(1, 600);
        Ok(Arc::new(Self {
            config,
            db,
            auth_limiter: RateLimiter::new(Duration::from_secs(60), 20),
            ai_limiter: RateLimiter::new(Duration::from_secs(60), ai_limit),
            argon2_sem: Arc::new(Semaphore::new(4)),
            conn_sem: Arc::new(Semaphore::new(256)),
            ai_sem: Arc::new(Semaphore::new(16)),
            ai_client,
        }))
    }
}

pub async fn serve(
    listener: TcpListener,
    state: Arc<AppState>,
    mut shutdown: oneshot::Receiver<()>,
) -> Result<()> {
    loop {
        tokio::select! {
            _ = &mut shutdown => break,
            accepted = listener.accept() => {
                let (stream, peer) = match accepted {
                    Ok(v) => v,
                    Err(_) => {
                        tokio::time::sleep(Duration::from_millis(50)).await;
                        continue;
                    }
                };
                let Ok(permit) = state.conn_sem.clone().try_acquire_owned() else {
                    drop(stream);
                    continue;
                };
                let state = state.clone();
                tokio::spawn(async move {
                    let _permit = permit;
                    let io = TokioIo::new(stream);
                    let svc = service_fn(move |req| {
                        let state = state.clone();
                        async move {
                            Ok::<_, std::convert::Infallible>(http::handle(req, peer, state).await)
                        }
                    });
                    let _ = http1::Builder::new()
                        .timer(TokioTimer::new())
                        .header_read_timeout(Duration::from_secs(10))
                        .keep_alive(false)
                        .serve_connection(io, svc)
                        .await;
                });
            }
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
    use tokio::net::TcpStream;
    use zeroize::Zeroizing;

    async fn raw_req(port: u16, method: &str, path: &str, token: Option<&str>, body: Option<&str>) -> (u16, String) {
        let mut s = TcpStream::connect(format!("127.0.0.1:{port}")).await.unwrap();
        let body_bytes = body.unwrap_or("").as_bytes();
        let mut req = format!(
            "{method} {path} HTTP/1.1\r\nHost: 127.0.0.1\r\nConnection: close\r\nContent-Length: {}\r\n",
            body_bytes.len()
        );
        if body.is_some() {
            req.push_str("Content-Type: application/json\r\n");
        }
        if let Some(t) = token {
            req.push_str(&format!("Authorization: Bearer {t}\r\n"));
        }
        req.push_str("\r\n");
        s.write_all(req.as_bytes()).await.unwrap();
        if !body_bytes.is_empty() {
            s.write_all(body_bytes).await.unwrap();
        }
        let mut resp = Vec::new();
        s.read_to_end(&mut resp).await.unwrap();
        let txt = String::from_utf8_lossy(&resp).to_string();
        let (head, body) = txt.split_once("\r\n\r\n").unwrap();
        let status: u16 = head.lines().next().unwrap().split_whitespace().nth(1).unwrap().parse().unwrap();
        (status, body.to_string())
    }

    #[tokio::test]
    async fn full_auth_sync_conflict_and_invite_flow() {
        let dir = std::env::temp_dir().join(format!("ssh-tool-srv-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let cfg = ServerConfig {
            listen_addr: "127.0.0.1:0".parse().unwrap(),
            db_path: dir.join("sync.db"),
            allow_register: true,
            invite_code: Some("secret-invite".into()),
            trust_proxy: false,
            session_ttl_secs: 3600,
            ai: None,
            ai_default_quota: 200,
            ai_rate_limit_per_min: 20,
        };
        let state = AppState::open(cfg).unwrap();
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let (stop_tx, stop_rx) = oneshot::channel();
        let srv = tokio::spawn(serve(listener, state, stop_rx));

        // 1. Health
        let (st, b) = raw_req(port, "GET", "/v1/health", None, None).await;
        assert_eq!(st, 200);
        let h: serde_json::Value = serde_json::from_str(&b).unwrap();
        assert_eq!(h["ok"], true);
        assert_eq!(h["invite_required"], true);
        assert_eq!(h["ai_enabled"], false);

        // 2. Wrong invite rejected
        let (st, _) = raw_req(
            port,
            "POST",
            "/v1/auth/register",
            None,
            Some(r#"{"email":"ops@example.com","password":"Password123!","invite_code":"wrong"}"#),
        )
        .await;
        assert_eq!(st, 403);

        // 3. Valid register
        let (st, b) = raw_req(
            port,
            "POST",
            "/v1/auth/register",
            None,
            Some(r#"{"email":"Ops@Example.com","password":"Password123!","invite_code":"secret-invite"}"#),
        )
        .await;
        assert_eq!(st, 201);
        let reg: serde_json::Value = serde_json::from_str(&b).unwrap();
        let token = reg["token"].as_str().unwrap().to_string();
        assert_eq!(reg["email"], "ops@example.com");

        // 4. Duplicate register returns 409
        let (st, _) = raw_req(
            port,
            "POST",
            "/v1/auth/register",
            None,
            Some(r#"{"email":"ops@example.com","password":"Password123!","invite_code":"secret-invite"}"#),
        )
        .await;
        assert_eq!(st, 409);

        // 5. Wrong password login returns 401
        let (st, _) = raw_req(
            port,
            "POST",
            "/v1/auth/login",
            None,
            Some(r#"{"email":"ops@example.com","password":"WrongPassword!"}"#),
        )
        .await;
        assert_eq!(st, 401);

        // 6. Empty vault initially
        let (st, b) = raw_req(port, "GET", "/v1/sync/vault", Some(&token), None).await;
        assert_eq!(st, 200);
        let v: serde_json::Value = serde_json::from_str(&b).unwrap();
        assert_eq!(v["exists"], false);

        // 7. Put v1
        let put1 = serde_json::json!({
            "base_version": 0,
            "force": false,
            "salt_b64": "AAAAAAAAAAAAAAAAAAAAAA==",
            "kdf_params": {"alg":"argon2id","m_kib":65536,"t_cost":3,"p_cost":1},
            "nonce_b64": "AAAAAAAAAAAAAAAA",
            "ciphertext_b64": "QUJDREVGR0hJSktMTU5PUFFSU1RVVldYWVo=",
            "includes_secrets": false,
            "client_meta": "macOS"
        })
        .to_string();
        let (st, b) = raw_req(port, "PUT", "/v1/sync/vault", Some(&token), Some(&put1)).await;
        assert_eq!(st, 200);
        let meta: serde_json::Value = serde_json::from_str(&b).unwrap();
        assert_eq!(meta["version"], 1);

        // 8. Stale base_version 0 triggers 409 Conflict with current server vault
        let (st, b) = raw_req(port, "PUT", "/v1/sync/vault", Some(&token), Some(&put1)).await;
        assert_eq!(st, 409);
        let c: serde_json::Value = serde_json::from_str(&b).unwrap();
        assert_eq!(c["current"]["version"], 1);

        // 9. Matching base_version 1 advances to v2
        let put2 = serde_json::json!({
            "base_version": 1,
            "force": false,
            "salt_b64": "AAAAAAAAAAAAAAAAAAAAAA==",
            "kdf_params": {"alg":"argon2id","m_kib":65536,"t_cost":3,"p_cost":1},
            "nonce_b64": "BBBBBBBBBBBBBBBB",
            "ciphertext_b64": "WllyeHd2dXRzcnFwb25tbGtqaWhnZmVkY2Jh",
            "includes_secrets": true,
            "client_meta": "Windows"
        })
        .to_string();
        let (st, b) = raw_req(port, "PUT", "/v1/sync/vault", Some(&token), Some(&put2)).await;
        assert_eq!(st, 200);
        let meta2: serde_json::Value = serde_json::from_str(&b).unwrap();
        assert_eq!(meta2["version"], 2);
        assert_eq!(meta2["includes_secrets"], true);

        // 10. Logout invalidates token
        let (st, _) = raw_req(port, "POST", "/v1/auth/logout", Some(&token), None).await;
        assert_eq!(st, 200);
        let (st, _) = raw_req(port, "GET", "/v1/me", Some(&token), None).await;
        assert_eq!(st, 401);

        let _ = stop_tx.send(());
        let _ = srv.await;
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn cloud_ai_relay_quota_streaming_and_refund_flow() {
        // 1. 起一个本地模拟上游 OpenAI SSE 服务（第 2 次故意返回 500 验证额度退还）。
        let up_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let up_port = up_listener.local_addr().unwrap().port();
        let hits = Arc::new(AtomicUsize::new(0));
        let hits_bg = hits.clone();
        let up_task = tokio::spawn(async move {
            loop {
                let Ok((mut sock, _)) = up_listener.accept().await else { break };
                let n = hits_bg.fetch_add(1, Ordering::SeqCst) + 1;
                tokio::spawn(async move {
                    let mut buf = [0u8; 4096];
                    let _ = sock.read(&mut buf).await;
                    let req_txt = String::from_utf8_lossy(&buf);
                    assert!(req_txt.contains("Bearer sk-upstream-secret-999"));
                    if n == 2 {
                        let body = r#"{"error":{"message":"upstream boom sk-upstream-secret-999"}}"#;
                        let resp = format!(
                            "HTTP/1.1 500 Internal Server Error\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                            body.len()
                        );
                        let _ = sock.write_all(resp.as_bytes()).await;
                        return;
                    }
                    let sse = concat!(
                        "data: {\"choices\":[{\"delta\":{\"content\":\"检查磁盘：\"}}]}\n\n",
                        "data: {\"choices\":[{\"delta\":{\"content\":\"```bash\\ndf -h\\n```\"}}]}\n\n",
                        "data: {\"choices\":[],\"usage\":{\"prompt_tokens\":120,\"completion_tokens\":30,\"total_tokens\":150}}\n\n",
                        "data: [DONE]\n\n"
                    );
                    let resp = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{sse}",
                        sse.len()
                    );
                    let _ = sock.write_all(resp.as_bytes()).await;
                });
            }
        });

        let dir = std::env::temp_dir().join(format!("ssh-tool-srv-ai-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let cfg = ServerConfig {
            listen_addr: "127.0.0.1:0".parse().unwrap(),
            db_path: dir.join("sync.db"),
            allow_register: true,
            invite_code: None,
            trust_proxy: false,
            session_ttl_secs: 3600,
            ai: Some(AiServerConfig {
                upstream_url: format!("http://127.0.0.1:{up_port}/v1"),
                upstream_key: Some(Zeroizing::new("sk-upstream-secret-999".into())),
                models: vec!["deepseek-chat".into(), "deepseek-reasoner".into()],
            }),
            ai_default_quota: 2,
            ai_rate_limit_per_min: 30,
        };
        let state = AppState::open(cfg).unwrap();
        let state_ref = state.clone();
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let (stop_tx, stop_rx) = oneshot::channel();
        let srv = tokio::spawn(serve(listener, state, stop_rx));

        let (st, b) = raw_req(port, "GET", "/v1/health", None, None).await;
        assert_eq!(st, 200);
        assert_eq!(serde_json::from_str::<serde_json::Value>(&b).unwrap()["ai_enabled"], true);

        let (st, b) = raw_req(
            port,
            "POST",
            "/v1/auth/register",
            None,
            Some(r#"{"email":"ai@example.com","password":"Password123!"}"#),
        )
        .await;
        assert_eq!(st, 201);
        let token = serde_json::from_str::<serde_json::Value>(&b).unwrap()["token"]
            .as_str()
            .unwrap()
            .to_string();

        // 初始额度 2 / 2
        let (st, b) = raw_req(port, "GET", "/v1/ai/quota", Some(&token), None).await;
        assert_eq!(st, 200);
        let q: serde_json::Value = serde_json::from_str(&b).unwrap();
        assert_eq!(q["enabled"], true);
        assert_eq!(q["quota_remaining"], 2);

        // 非白名单模型必须被 400 拦下，不扣额度
        let (st, _) = raw_req(
            port,
            "POST",
            "/v1/ai/chat",
            Some(&token),
            Some(r#"{"model":"gpt-5-pro","messages":[{"role":"user","content":"hi"}]}"#),
        )
        .await;
        assert_eq!(st, 400);

        // 第 1 次成功流式对话 -> 透传内容 + event: quota（剩 1 次，150 tokens）
        let chat_body = r#"{"model":"deepseek-chat","messages":[{"role":"user","content":"怎么看磁盘"}],"stream":true}"#;
        let (st, b) = raw_req(port, "POST", "/v1/ai/chat", Some(&token), Some(chat_body)).await;
        assert_eq!(st, 200);
        assert!(b.contains("检查磁盘："));
        assert!(b.contains("event: quota"));
        assert!(b.contains("\"quota_remaining\":1"));
        assert!(b.contains("\"request_tokens\":150"));

        // 第 2 次上游报 500 -> 退还额度 + 严禁泄漏上游 API Key！
        let (st, b) = raw_req(port, "POST", "/v1/ai/chat", Some(&token), Some(chat_body)).await;
        assert_eq!(st, 502);
        assert!(!b.contains("sk-upstream-secret-999"), "错误里泄漏了上游密钥：{b}");
        let (_, qb) = raw_req(port, "GET", "/v1/ai/quota", Some(&token), None).await;
        assert_eq!(serde_json::from_str::<serde_json::Value>(&qb).unwrap()["quota_remaining"], 1);

        // 第 3 次成功 -> 剩余 0 次
        let (st, b) = raw_req(port, "POST", "/v1/ai/chat", Some(&token), Some(chat_body)).await;
        assert_eq!(st, 200);
        assert!(b.contains("\"quota_remaining\":0"));

        // 第 4 次额度耗尽 -> 402 quota_exceeded
        let (st, b) = raw_req(port, "POST", "/v1/ai/chat", Some(&token), Some(chat_body)).await;
        assert_eq!(st, 402);
        assert_eq!(serde_json::from_str::<serde_json::Value>(&b).unwrap()["code"], "quota_exceeded");

        // 管理员通过 DB/CLI 加额度 +5 后恢复可用
        let snap = state_ref.db.add_user_quota("ai@example.com", 5).unwrap().unwrap();
        assert_eq!(snap.quota_limit, 7);
        assert_eq!(snap.quota_remaining, 5);
        let (st, _) = raw_req(port, "POST", "/v1/ai/chat", Some(&token), Some(chat_body)).await;
        assert_eq!(st, 200);

        let (_, qb) = raw_req(port, "GET", "/v1/ai/quota", Some(&token), None).await;
        let qv: serde_json::Value = serde_json::from_str(&qb).unwrap();
        assert_eq!(qv["quota_used"], 3);
        assert_eq!(qv["quota_remaining"], 4);
        assert_eq!(qv["tokens_used"], 450);
        assert_eq!(qv["recent"].as_array().unwrap().len(), 3);

        let _ = stop_tx.send(());
        let _ = srv.await;
        up_task.abort();
        let _ = std::fs::remove_dir_all(&dir);
    }
}
