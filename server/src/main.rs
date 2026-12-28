use anyhow::{Context as _, Result};
use violetterm_server::{
    AppState, ServerConfig, ServerLang,
    ai::{AiServerConfig, parse_models_list, validate_upstream_url},
    db::{DEFAULT_AI_QUOTA, Db, MAX_AI_QUOTA},
    detect_cli_lang, serve,
};
use std::{net::SocketAddr, path::PathBuf};
use tokio::{net::TcpListener, sync::oneshot};
use zeroize::Zeroizing;

fn env_bool(name: &str, default: bool) -> bool {
    match std::env::var(name) {
        Ok(v) => matches!(v.trim().to_ascii_lowercase().as_str(), "1" | "true" | "yes" | "on"),
        Err(_) => default,
    }
}

fn default_db_path() -> PathBuf {
    std::env::var("DB_PATH")
        .map(PathBuf::from)
        .unwrap_or_else(|_| PathBuf::from("./data/sync.db"))
}

fn print_quota_help(lang: ServerLang) {
    println!(
        "{}",
        lang.tr(
            "用法：\n\
             \x20 violetterm-server                              启动同步与云端 AI 服务端\n\
             \x20 violetterm-server quota list [--db PATH]       查看全部账号的 AI 额度与消耗\n\
             \x20 violetterm-server quota set <邮箱> <总额度> [--db PATH]\n\
             \x20 violetterm-server quota add <邮箱> <增减值> [--db PATH]\n\
             \x20 violetterm-server quota reset <邮箱> [--db PATH]  清零已用次数",
            "Usage:\n\
             \x20 violetterm-server                                 Start the sync & Cloud AI server\n\
             \x20 violetterm-server quota list [--db PATH]          List AI quota and usage for all accounts\n\
             \x20 violetterm-server quota set <email> <limit> [--db PATH]\n\
             \x20 violetterm-server quota add <email> <delta> [--db PATH]\n\
             \x20 violetterm-server quota reset <email> [--db PATH] Reset used count to 0"
        )
    );
}

fn run_quota_cli(args: &[String], lang: ServerLang) -> Result<()> {
    let mut db_path = default_db_path();
    let mut pos: Vec<&str> = Vec::new();
    let mut i = 0;
    while i < args.len() {
        let arg = &args[i];
        if arg == "--help" || arg == "-h" {
            print_quota_help(lang);
            return Ok(());
        } else if arg == "--db" {
            let p = args.get(i + 1).context(lang.tr(
                "--db 后面需要填写数据库路径",
                "--db requires a database path",
            ))?;
            db_path = PathBuf::from(p);
            i += 2;
        } else if let Some(p) = arg.strip_prefix("--db=") {
            anyhow::ensure!(
                !p.is_empty(),
                "{}",
                lang.tr("--db= 后面需要填写数据库路径", "--db= requires a database path")
            );
            db_path = PathBuf::from(p);
            i += 1;
        } else if arg.starts_with("--")
            || (arg.starts_with('-') && arg.len() > 1 && arg.parse::<i64>().is_err())
        {
            anyhow::bail!(
                "{}",
                match lang {
                    ServerLang::Zh => format!("不认识的参数：{arg}（只支持 --db PATH）"),
                    ServerLang::En => format!("Unknown option: {arg} (only --db PATH is supported)"),
                }
            );
        } else {
            pos.push(arg);
            i += 1;
        }
    }
    let Some(&sub) = pos.first() else {
        print_quota_help(lang);
        return Ok(());
    };
    if matches!(sub, "help" | "-h" | "--help") {
        print_quota_help(lang);
        return Ok(());
    }
    anyhow::ensure!(
        db_path.is_file(),
        "{}",
        match lang {
            ServerLang::Zh => format!(
                "找不到数据库文件：{}（请先启动过服务端，或用 --db 指定正确的路径）",
                db_path.display()
            ),
            ServerLang::En => format!(
                "Database file not found: {} (start the server first, or specify the path with --db)",
                db_path.display()
            ),
        }
    );
    let db = Db::open(&db_path)?;
    match sub {
        "list" => {
            let rows = db.list_all_quotas()?;
            if rows.is_empty() {
                println!(
                    "{}",
                    lang.tr("（数据库里还没有注册账号）", "(no registered accounts yet)")
                );
                return Ok(());
            }
            println!(
                "{:<32} {:>10} {:>10} {:>10} {:>12}",
                lang.tr("邮箱", "Email"),
                lang.tr("已用", "Used"),
                lang.tr("总额度", "Limit"),
                lang.tr("剩余", "Remaining"),
                lang.tr("累计Tokens", "Total Tokens"),
            );
            for r in rows {
                println!(
                    "{:<32} {:>10} {:>10} {:>10} {:>12}",
                    r.email, r.quota_used, r.quota_limit, r.quota_remaining, r.tokens_used
                );
            }
        }
        "set" => {
            let usage = lang.tr("用法：quota set <邮箱> <总额度>", "Usage: quota set <email> <limit>");
            let email = pos.get(1).context(usage)?;
            let limit: u64 = pos
                .get(2)
                .context(usage)?
                .parse()
                .context(lang.tr("总额度必须是非负整数", "Limit must be a non-negative integer"))?;
            anyhow::ensure!(
                limit <= MAX_AI_QUOTA,
                "{}",
                match lang {
                    ServerLang::Zh => format!("总额度不能超过 {MAX_AI_QUOTA}"),
                    ServerLang::En => format!("Limit cannot exceed {MAX_AI_QUOTA}"),
                }
            );
            match db.set_user_quota(email, limit)? {
                Some(s) => match lang {
                    ServerLang::Zh => println!(
                        "已更新 {email}：剩余 {} / {} 次（已用 {} 次）",
                        s.quota_remaining, s.quota_limit, s.quota_used
                    ),
                    ServerLang::En => println!(
                        "Updated {email}: {} / {} remaining ({} used)",
                        s.quota_remaining, s.quota_limit, s.quota_used
                    ),
                },
                None => anyhow::bail!(
                    "{}",
                    match lang {
                        ServerLang::Zh => format!("找不到账号：{email}"),
                        ServerLang::En => format!("Account not found: {email}"),
                    }
                ),
            }
        }
        "add" => {
            let usage = lang.tr("用法：quota add <邮箱> <增减值>", "Usage: quota add <email> <delta>");
            let email = pos.get(1).context(usage)?;
            let delta: i64 = pos
                .get(2)
                .context(usage)?
                .parse()
                .context(lang.tr(
                    "增减值必须是整数（如 100 或 -50）",
                    "Delta must be an integer (e.g. 100 or -50)",
                ))?;
            match db.add_user_quota(email, delta)? {
                Some(s) => match lang {
                    ServerLang::Zh => println!(
                        "已调整 {email}：剩余 {} / {} 次（已用 {} 次）",
                        s.quota_remaining, s.quota_limit, s.quota_used
                    ),
                    ServerLang::En => println!(
                        "Adjusted {email}: {} / {} remaining ({} used)",
                        s.quota_remaining, s.quota_limit, s.quota_used
                    ),
                },
                None => anyhow::bail!(
                    "{}",
                    match lang {
                        ServerLang::Zh => format!("找不到账号：{email}"),
                        ServerLang::En => format!("Account not found: {email}"),
                    }
                ),
            }
        }
        "reset" => {
            let email = pos.get(1).context(lang.tr(
                "用法：quota reset <邮箱>",
                "Usage: quota reset <email>",
            ))?;
            match db.reset_user_quota_used(email)? {
                Some(s) => match lang {
                    ServerLang::Zh => println!(
                        "已重置 {email} 的已用次数：剩余 {} / {} 次",
                        s.quota_remaining, s.quota_limit
                    ),
                    ServerLang::En => println!(
                        "Reset used count for {email}: {} / {} remaining",
                        s.quota_remaining, s.quota_limit
                    ),
                },
                None => anyhow::bail!(
                    "{}",
                    match lang {
                        ServerLang::Zh => format!("找不到账号：{email}"),
                        ServerLang::En => format!("Account not found: {email}"),
                    }
                ),
            }
        }
        _ => print_quota_help(lang),
    }
    Ok(())
}

#[tokio::main]
async fn main() -> Result<()> {
    let lang = detect_cli_lang();
    let args: Vec<String> = std::env::args().skip(1).collect();
    if let Some(first) = args.first().map(String::as_str) {
        match first {
            "quota" => return run_quota_cli(&args[1..], lang),
            "-h" | "--help" | "help" => {
                print_quota_help(lang);
                return Ok(());
            }
            "serve" => {}
            other => anyhow::bail!(
                "{}",
                match lang {
                    ServerLang::Zh => format!("不认识的子命令：{other}（用 --help 查看用法）"),
                    ServerLang::En => format!("Unknown subcommand: {other} (run with --help for usage)"),
                }
            ),
        }
    }

    let listen_addr: SocketAddr = std::env::var("LISTEN_ADDR")
        .unwrap_or_else(|_| "127.0.0.1:8787".into())
        .parse()
        .context(lang.tr(
            "LISTEN_ADDR 格式不对，例如 127.0.0.1:8787 或 0.0.0.0:8787",
            "Invalid LISTEN_ADDR format (e.g. 127.0.0.1:8787 or 0.0.0.0:8787)",
        ))?;
    let db_path = default_db_path();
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

    let ai_default_quota: u64 = std::env::var("AI_DEFAULT_QUOTA")
        .ok()
        .and_then(|s| s.parse().ok())
        .filter(|&q| q <= MAX_AI_QUOTA)
        .unwrap_or(DEFAULT_AI_QUOTA);
    let ai_rate_limit_per_min: usize = std::env::var("AI_RATE_LIMIT_PER_MIN")
        .ok()
        .and_then(|s| s.parse().ok())
        .filter(|&n| (1..=600).contains(&n))
        .unwrap_or(20);

    let ai = match std::env::var("AI_UPSTREAM_URL")
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
    {
        Some(raw_url) => {
            let upstream_url = validate_upstream_url(&raw_url)?;
            let upstream_key = std::env::var("AI_UPSTREAM_KEY")
                .ok()
                .map(|s| s.trim().to_string())
                .filter(|s| !s.is_empty())
                .map(Zeroizing::new);
            let models = std::env::var("AI_MODELS")
                .ok()
                .map(|s| parse_models_list(&s))
                .unwrap_or_else(|| vec!["deepseek-chat".into()]);
            Some(AiServerConfig {
                upstream_url,
                upstream_key,
                models,
            })
        }
        None => None,
    };

    let cfg = ServerConfig {
        listen_addr,
        db_path,
        allow_register,
        invite_code,
        trust_proxy,
        session_ttl_secs: ttl_days * 24 * 3600,
        ai,
        ai_default_quota,
        ai_rate_limit_per_min,
    };
    let state = AppState::open(cfg.clone())?;
    let listener = TcpListener::bind(cfg.listen_addr)
        .await
        .with_context(|| match lang {
            ServerLang::Zh => format!("无法监听 {}", cfg.listen_addr),
            ServerLang::En => format!("Failed to bind {}", cfg.listen_addr),
        })?;

    match lang {
        ServerLang::Zh => println!(
            "violetterm-server 已启动：http://{}（数据库：{}，公开注册：{}，邀请码：{}，云端 AI：{}）",
            listener.local_addr()?,
            cfg.db_path.display(),
            if cfg.allow_register { "开启" } else { "关闭" },
            if cfg.invite_code.is_some() { "已设置" } else { "未设置" },
            match &cfg.ai {
                Some(a) => format!("已开启 [{}]", a.models.join(", ")),
                None => "未开启".into(),
            },
        ),
        ServerLang::En => println!(
            "violetterm-server listening on http://{} (db: {}, register: {}, invite: {}, cloud_ai: {})",
            listener.local_addr()?,
            cfg.db_path.display(),
            if cfg.allow_register { "open" } else { "closed" },
            if cfg.invite_code.is_some() { "required" } else { "none" },
            match &cfg.ai {
                Some(a) => format!("enabled [{}]", a.models.join(", ")),
                None => "disabled".into(),
            },
        ),
    }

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
        println!(
            "{}",
            lang.tr(
                "收到退出信号，正在优雅关闭…",
                "Shutdown signal received, stopping gracefully…"
            )
        );
        let _ = stop_tx.send(());
    });
    serve(listener, state, stop_rx).await
}
