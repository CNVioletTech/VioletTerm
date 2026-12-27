use anyhow::{Context as _, Result};
use ssh_tool_server::{AppState, ServerConfig, serve};
use std::{net::SocketAddr, path::PathBuf};
use tokio::{net::TcpListener, sync::oneshot};

fn env_bool(name: &str, default: bool) -> bool {
    match std::env::var(name) {
        Ok(v) => matches!(v.trim().to_ascii_lowercase().as_str(), "1" | "true" | "yes" | "on"),
        Err(_) => default,
    }
}

#[tokio::main]
async fn main() -> Result<()> {
    let listen_addr: SocketAddr = std::env::var("LISTEN_ADDR")
        .unwrap_or_else(|_| "127.0.0.1:8787".into())
        .parse()
        .context("LISTEN_ADDR 格式不对，例如 127.0.0.1:8787 或 0.0.0.0:8787")?;
    let db_path = std::env::var("DB_PATH")
        .map(PathBuf::from)
        .unwrap_or_else(|_| PathBuf::from("./data/sync.db"));
    let allow_register = env_bool("ALLOW_REGISTER", true);
    let invite_code = std::env::var("INVITE_CODE")
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty());
    let trust_proxy = env_bool("TRUST_PROXY", false);
    let ttl_days: i64 = std::env::var("SESSION_TTL_DAYS")
        .ok()
        .and_then(|s| s.parse().ok())
        .filter(|&d| (1..=365).contains(&d))
        .unwrap_or(30);

    let cfg = ServerConfig {
        listen_addr,
        db_path,
        allow_register,
        invite_code,
        trust_proxy,
        session_ttl_secs: ttl_days * 24 * 3600,
    };
    let state = AppState::open(cfg.clone())?;
    let listener = TcpListener::bind(cfg.listen_addr)
        .await
        .with_context(|| format!("无法监听 {}", cfg.listen_addr))?;

    println!(
        "ssh-tool-server 已启动：http://{}（数据库：{}，公开注册：{}，邀请码：{}）",
        listener.local_addr()?,
        cfg.db_path.display(),
        if cfg.allow_register { "开启" } else { "关闭" },
        if cfg.invite_code.is_some() { "已设置" } else { "未设置" },
    );

    let (stop_tx, stop_rx) = oneshot::channel();
    tokio::spawn(async move {
        #[cfg(unix)]
        {
            use tokio::signal::unix::{SignalKind, signal};
            let mut term = signal(SignalKind::terminate()).ok();
            tokio::select! {
                _ = tokio::signal::ctrl_c() => {}
                _ = async {
                    if let Some(ref mut s) = term {
                        s.recv().await;
                    } else {
                        std::future::pending::<()>().await;
                    }
                } => {}
            }
        }
        #[cfg(not(unix))]
        {
            let _ = tokio::signal::ctrl_c().await;
        }
        println!("收到退出信号，正在优雅关闭…");
        let _ = stop_tx.send(());
    });
    serve(listener, state, stop_rx).await
}
