//! 第三版第三批自动验收：个人中心账号注册/登录、端到端加密上传（Argon2id + AES-256-GCM）、
//! 锁定与错口令拦截、跨设备版本冲突智能合并与本地自动备份、可选密钥库加密同步以及退出清理钥匙串。

use super::*;
use crate::{
    app::account::{AccountModal, AccountView, ConflictChoice, ConflictForm, HealthState, SyncSession},
    store::{Protocol, RdpConfig, RdpDisplay, Shortcut},
    sync::{RemoteVault, VaultMeta},
    sync_crypto::{self, KdfParams, PAYLOAD_SCHEMA, SyncPayload, SyncedSettings},
    theme::ThemeId,
};
use std::sync::{Arc, Mutex};
use tokio::{
    io::{AsyncReadExt as _, AsyncWriteExt as _},
    net::TcpListener,
    sync::oneshot,
};
use zeroize::Zeroizing;

#[derive(Clone)]
struct StoredVault {
    version: u64,
    salt_b64: String,
    kdf_params: KdfParams,
    nonce_b64: String,
    ciphertext_b64: String,
    includes_secrets: bool,
    updated_at: i64,
}

#[derive(Default)]
struct MockState {
    email: Option<String>,
    password: Option<String>,
    token: Option<String>,
    vault: Option<StoredVault>,
}

struct MockSyncServer {
    port: u16,
    state: Arc<Mutex<MockState>>,
    stop: Option<oneshot::Sender<()>>,
    thread: Option<std::thread::JoinHandle<()>>,
}

impl Drop for MockSyncServer {
    fn drop(&mut self) {
        if let Some(tx) = self.stop.take() {
            let _ = tx.send(());
        }
        if let Some(h) = self.thread.take() {
            let _ = h.join();
        }
    }
}

fn spawn_mock_sync_server() -> anyhow::Result<MockSyncServer> {
    let state = Arc::new(Mutex::new(MockState::default()));
    let state_bg = state.clone();
    let (ready_tx, ready_rx) = std::sync::mpsc::sync_channel::<anyhow::Result<u16>>(1);
    let (stop_tx, mut stop_rx) = oneshot::channel::<()>();

    let thread = std::thread::Builder::new()
        .name("selftest-sync-srv".into())
        .spawn(move || {
            let rt = match tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
            {
                Ok(rt) => rt,
                Err(err) => {
                    let _ = ready_tx.send(Err(err.into()));
                    return;
                }
            };
            rt.block_on(async move {
                let listener = match TcpListener::bind("127.0.0.1:0").await {
                    Ok(l) => l,
                    Err(err) => {
                        let _ = ready_tx.send(Err(err.into()));
                        return;
                    }
                };
                let port = listener.local_addr().map(|a| a.port()).unwrap_or(0);
                let _ = ready_tx.send(Ok(port));
                loop {
                    tokio::select! {
                        _ = &mut stop_rx => break,
                        accepted = listener.accept() => {
                            let Ok((mut sock, _)) = accepted else { break };
                            let st = state_bg.clone();
                            tokio::spawn(async move {
                                // 读完整 HTTP/1.1 请求（头 + Content-Length 体）
                                let mut raw = Vec::new();
                                let mut buf = [0u8; 4096];
                                let mut header_end = None;
                                let mut content_len = 0usize;
                                loop {
                                    let Ok(n) = sock.read(&mut buf).await else { return };
                                    if n == 0 {
                                        break;
                                    }
                                    raw.extend_from_slice(&buf[..n]);
                                    if header_end.is_none()
                                        && let Some(pos) = raw.windows(4).position(|w| w == b"\r\n\r\n")
                                    {
                                        header_end = Some(pos + 4);
                                        let hdr = String::from_utf8_lossy(&raw[..pos]);
                                        for line in hdr.lines() {
                                            if let Some((k, v)) = line.split_once(':')
                                                && k.eq_ignore_ascii_case("content-length")
                                            {
                                                content_len = v.trim().parse().unwrap_or(0);
                                            }
                                        }
                                    }
                                    if let Some(end) = header_end
                                        && raw.len() >= end + content_len
                                    {
                                        break;
                                    }
                                }
                                let Some(end) = header_end else { return };
                                let hdr_str = String::from_utf8_lossy(&raw[..end - 4]).to_string();
                                let body_bytes = &raw[end..(end + content_len).min(raw.len())];
                                let mut lines = hdr_str.lines();
                                let first = lines.next().unwrap_or("");
                                let mut parts = first.split_whitespace();
                                let method = parts.next().unwrap_or("");
                                let path = parts.next().unwrap_or("");
                                let auth_tok = lines.find_map(|l| {
                                    let (k, v) = l.split_once(':')?;
                                    if k.eq_ignore_ascii_case("authorization") {
                                        v.trim().strip_prefix("Bearer ").map(str::to_string)
                                    } else {
                                        None
                                    }
                                });

                                let (status, resp_json) = handle_mock(&st, method, path, auth_tok.as_deref(), body_bytes);
                                let body = resp_json.to_string();
                                let reason = match status {
                                    200 => "OK",
                                    201 => "Created",
                                    400 => "Bad Request",
                                    401 => "Unauthorized",
                                    409 => "Conflict",
                                    _ => "Not Found",
                                };
                                let resp = format!(
                                    "HTTP/1.1 {status} {reason}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                                    body.len()
                                );
                                let _ = sock.write_all(resp.as_bytes()).await;
                                let _ = sock.shutdown().await;
                            });
                        }
                    }
                }
            });
        })?;
    let port = ready_rx.recv()??;
    Ok(MockSyncServer {
        port,
        state,
        stop: Some(stop_tx),
        thread: Some(thread),
    })
}

fn handle_mock(
    state: &Arc<Mutex<MockState>>,
    method: &str,
    path: &str,
    auth: Option<&str>,
    body: &[u8],
) -> (u16, serde_json::Value) {
    let mut st = state.lock().unwrap();
    let now = SyncPayload::now_secs() as i64;
    let check_auth = |st: &MockState, auth: Option<&str>| -> bool {
        st.token.as_deref().is_some() && st.token.as_deref() == auth
    };

    match (method, path) {
        ("GET", "/v1/health") => (
            200,
            serde_json::json!({
                "ok": true,
                "version": "1.0.0",
                "allow_register": true,
                "invite_required": false,
            }),
        ),
        ("POST", "/v1/auth/register") => {
            let Ok(v) = serde_json::from_slice::<serde_json::Value>(body) else {
                return (400, serde_json::json!({"error": "bad json"}));
            };
            let email = v["email"].as_str().unwrap_or("").to_ascii_lowercase();
            let pw = v["password"].as_str().unwrap_or("").to_string();
            let tok = "a".repeat(64);
            st.email = Some(email.clone());
            st.password = Some(pw);
            st.token = Some(tok.clone());
            (201, serde_json::json!({"token": tok, "email": email, "expires_at": now + 3600}))
        }
        ("POST", "/v1/auth/login") => {
            let Ok(v) = serde_json::from_slice::<serde_json::Value>(body) else {
                return (400, serde_json::json!({"error": "bad json"}));
            };
            let email = v["email"].as_str().unwrap_or("").to_ascii_lowercase();
            let pw = v["password"].as_str().unwrap_or("");
            if st.email.as_deref() == Some(email.as_str()) && st.password.as_deref() == Some(pw) {
                let tok = "b".repeat(64);
                st.token = Some(tok.clone());
                (200, serde_json::json!({"token": tok, "email": email, "expires_at": now + 3600}))
            } else {
                (401, serde_json::json!({"error": "邮箱或密码不对"}))
            }
        }
        ("POST", "/v1/auth/logout") => {
            st.token = None;
            (200, serde_json::json!({"ok": true}))
        }
        ("GET", "/v1/me") => {
            if !check_auth(&st, auth) {
                return (401, serde_json::json!({"error": "登录已失效，请重新登录"}));
            }
            let meta = st.vault.as_ref().map(|v| {
                serde_json::json!({
                    "version": v.version,
                    "updated_at": v.updated_at,
                    "size_bytes": (v.ciphertext_b64.len() * 3) / 4,
                    "includes_secrets": v.includes_secrets,
                })
            });
            (200, serde_json::json!({"email": st.email.clone().unwrap_or_default(), "vault": meta}))
        }
        ("GET", "/v1/sync/vault") => {
            if !check_auth(&st, auth) {
                return (401, serde_json::json!({"error": "登录已失效，请重新登录"}));
            }
            match &st.vault {
                None => (200, serde_json::json!({"exists": false})),
                Some(v) => (
                    200,
                    serde_json::json!({
                        "exists": true,
                        "version": v.version,
                        "salt_b64": v.salt_b64,
                        "kdf_params": v.kdf_params,
                        "nonce_b64": v.nonce_b64,
                        "ciphertext_b64": v.ciphertext_b64,
                        "includes_secrets": v.includes_secrets,
                        "updated_at": v.updated_at,
                    }),
                ),
            }
        }
        ("PUT", "/v1/sync/vault") => {
            if !check_auth(&st, auth) {
                return (401, serde_json::json!({"error": "登录已失效，请重新登录"}));
            }
            let Ok(v) = serde_json::from_slice::<serde_json::Value>(body) else {
                return (400, serde_json::json!({"error": "bad json"}));
            };
            let base = v["base_version"].as_u64().unwrap_or(0);
            let force = v["force"].as_bool().unwrap_or(false);
            if let Some(cur) = &st.vault
                && !force
                && base != cur.version
            {
                return (
                    409,
                    serde_json::json!({
                        "error": "版本冲突",
                        "current": {
                            "version": cur.version,
                            "salt_b64": cur.salt_b64,
                            "kdf_params": cur.kdf_params,
                            "nonce_b64": cur.nonce_b64,
                            "ciphertext_b64": cur.ciphertext_b64,
                            "includes_secrets": cur.includes_secrets,
                            "updated_at": cur.updated_at,
                        }
                    }),
                );
            }
            let next_ver = st.vault.as_ref().map_or(1, |c| c.version + 1);
            let kdf: KdfParams = serde_json::from_value(v["kdf_params"].clone()).unwrap_or_default();
            let stored = StoredVault {
                version: next_ver,
                salt_b64: v["salt_b64"].as_str().unwrap_or("").to_string(),
                kdf_params: kdf,
                nonce_b64: v["nonce_b64"].as_str().unwrap_or("").to_string(),
                ciphertext_b64: v["ciphertext_b64"].as_str().unwrap_or("").to_string(),
                includes_secrets: v["includes_secrets"].as_bool().unwrap_or(false),
                updated_at: now,
            };
            let size = (stored.ciphertext_b64.len() * 3) / 4;
            let inc = stored.includes_secrets;
            st.vault = Some(stored);
            (
                200,
                serde_json::json!({
                    "version": next_ver,
                    "updated_at": now,
                    "size_bytes": size,
                    "includes_secrets": inc,
                }),
            )
        }
        _ => (404, serde_json::json!({"error": "not found"})),
    }
}

struct SyncCleanupGuard {
    slots: Vec<Slot>,
}

impl Drop for SyncCleanupGuard {
    fn drop(&mut self) {
        for slot in &self.slots {
            let _ = slot.delete();
        }
    }
}

pub async fn check(app: &App_, cx: &mut Cx) -> anyhow::Result<()> {
    let srv = spawn_mock_sync_server()?;
    let url = format!("http://127.0.0.1:{}", srv.port);
    let email = "sync-test@example.com";
    let login_pw = "LoginPass-2026!";
    let master_pw = "Master-Vault-Secret-2026!";

    let token_slot = Slot::of_sync_token(&url, email);
    let pass_slot = Slot::of_sync_passphrase(&url, email);
    let _cleanup = SyncCleanupGuard {
        slots: vec![token_slot.clone(), pass_slot.clone()],
    };

    // 1. 打开个人中心、测连通、注册账号
    app.update_in(cx, |app, window, cx| {
        app.open_account(window, cx);
        let Some(Dialog::Account(modal)) = &app.dialog else {
            anyhow::bail!("个人中心弹窗没打开");
        };
        let AccountView::Auth(ref form) = modal.view else {
            anyhow::bail!("未登录时应进入登录页");
        };
        form.server_url.update(cx, |s, cx| s.set_value(&url, window, cx));
        app.check_sync_health(window, cx);
        Ok(())
    })??;

    wait(cx, "同步服务器连通性检测完成", 10, |cx| {
        app.update(cx, |app, _| match &app.dialog {
            Some(Dialog::Account(m)) => match &m.view {
                AccountView::Auth(f) => matches!(f.health, Some(HealthState::Online { .. })).then_some(()),
                _ => None,
            },
            _ => None,
        })
        .ok()?
    })
    .await?;

    app.update_in(cx, |app, window, cx| {
        app.toggle_auth_mode(window, cx);
        let Some(Dialog::Account(modal)) = &app.dialog else {
            anyhow::bail!("个人中心弹窗丢失");
        };
        let AccountView::Auth(ref form) = modal.view else {
            anyhow::bail!("应处于注册页");
        };
        form.email.update(cx, |s, cx| s.set_value(email, window, cx));
        form.password.update(cx, |s, cx| s.set_value(login_pw, window, cx));
        form.confirm_password
            .update(cx, |s, cx| s.set_value(login_pw, window, cx));
        app.submit_auth(window, cx);
        Ok(())
    })??;

    wait(cx, "注册并登录完成", 10, |cx| {
        app.update(cx, |app, _| match &app.dialog {
            Some(Dialog::Account(m)) if matches!(m.view, AccountView::Overview) && !m.is_busy() => {
                Some(())
            }
            _ => None,
        })
        .ok()?
    })
    .await?;

    anyhow::ensure!(
        stored(cx, &token_slot).await?.is_some(),
        "登录令牌没有存进系统钥匙串"
    );
    no_secret_on_disk(login_pw)?;

    // 2. 首次点击开启同步 -> 设主口令 -> 端到端加密上传 v1
    app.update_in(cx, |app, window, cx| app.trigger_sync(window, cx))?;
    wait(cx, "弹出设置主口令界面", 10, |cx| {
        app.update(cx, |app, _| match &app.dialog {
            Some(Dialog::Account(m)) if matches!(m.view, AccountView::SetPassphrase(_)) => Some(()),
            _ => None,
        })
        .ok()?
    })
    .await?;

    // 拦截过短主口令
    app.update_in(cx, |app, window, cx| {
        if let Some(Dialog::Account(m)) = &app.dialog
            && let AccountView::SetPassphrase(ref f) = m.view
        {
            f.passphrase.update(cx, |s, cx| s.set_value("short", window, cx));
            f.confirm.update(cx, |s, cx| s.set_value("short", window, cx));
        }
        app.submit_set_passphrase(window, cx);
        let err = match &app.dialog {
            Some(Dialog::Account(m)) => m.error.clone(),
            _ => None,
        };
        anyhow::ensure!(err.is_some(), "过短同步主口令没有被拦下");

        if let Some(Dialog::Account(m)) = &mut app.dialog
            && let AccountView::SetPassphrase(ref mut f) = m.view
        {
            f.passphrase
                .update(cx, |s, cx| s.set_value(master_pw, window, cx));
            f.confirm
                .update(cx, |s, cx| s.set_value(master_pw, window, cx));
            f.remember_in_keychain = true;
        }
        app.submit_set_passphrase(window, cx);
        Ok(())
    })??;

    wait(cx, "端到端加密首次上传 v1 完成", 15, |cx| {
        app.update(cx, |app, _| {
            (app.settings.sync.base_version == 1
                && matches!(&app.dialog, Some(Dialog::Account(m)) if matches!(m.view, AccountView::Overview) && !m.is_busy()))
            .then_some(())
        })
        .ok()?
    })
    .await?;

    // 核对服务端只收到密文，且本机磁盘无主口令明文、钥匙串已存主口令
    {
        let st = srv.state.lock().unwrap();
        let v = st.vault.as_ref().expect("server should store vault v1");
        anyhow::ensure!(v.version == 1 && !v.includes_secrets);
        anyhow::ensure!(
            !v.ciphertext_b64.contains("127.0.0.1") && !v.ciphertext_b64.contains(master_pw),
            "云端密文里出现了明文！"
        );
    }
    no_secret_on_disk(master_pw)?;
    anyhow::ensure!(
        stored(cx, &pass_slot).await?.as_deref() == Some(master_pw),
        "主口令没按勾选存进系统钥匙串"
    );

    // 3. 锁定口令 -> 模拟另一台设备上传 v2，同时本机也新增一台主机 -> 触发解锁 + 错口令拦截 + 冲突智能合并
    app.update_in(cx, |app, window, cx| app.lock_sync_passphrase(window, cx))?;
    for _ in 0..30 {
        if stored(cx, &pass_slot).await?.is_none() {
            break;
        }
        pause(cx, 50).await;
    }
    anyhow::ensure!(
        stored(cx, &pass_slot).await?.is_none(),
        "锁定口令后钥匙串里还留着主口令"
    );

    // 模拟设备 B 基于 v1 上传 v2（新增“云端新增机”与快捷命令“ss -tulpn”）
    {
        let v1 = srv.state.lock().unwrap().vault.clone().unwrap();
        let key = sync_crypto::derive_key(master_pw, &v1.salt_b64, &v1.kdf_params)
            .map_err(|e| anyhow::anyhow!(e))?;
        let mut p2 = sync_crypto::decrypt_payload(
            &key,
            email,
            &v1.nonce_b64,
            &v1.ciphertext_b64,
            v1.includes_secrets,
        )
        .map_err(|e| anyhow::anyhow!(e))?;
        p2.hosts.push(Host {
            id: 99,
            name: "云端新增机".into(),
            addr: "198.51.100.20".into(),
            port: 22,
            user: "cloud".into(),
            group: "云端分组".into(),
            protocol: Protocol::Ssh,
            proxy_id: None,
            auth: Auth::Password,
            serial: None,
            rdp: None,
            ssh: None,
            remember: false,
            last: Some(200),
        });
        p2.groups.push("云端分组".into());
        p2.shortcuts.push(Shortcut {
            id: 99,
            name: "看端口".into(),
            command: "ss -tulpn".into(),
            group: String::new(),
        });
        let blob = sync_crypto::encrypt_payload(&key, email, &p2, false)
            .map_err(|e| anyhow::anyhow!(e))?;
        let mut st = srv.state.lock().unwrap();
        st.vault = Some(StoredVault {
            version: 2,
            salt_b64: blob.salt_b64,
            kdf_params: blob.kdf_params,
            nonce_b64: blob.nonce_b64,
            ciphertext_b64: blob.ciphertext_b64,
            includes_secrets: false,
            updated_at: SyncPayload::now_secs() as i64,
        });
    }

    // 同时本机也新增一台主机“本机新增机”
    app.update(cx, |app, _| {
        app.hosts.put(Host {
            id: 0,
            name: "本机新增机".into(),
            addr: "198.51.100.10".into(),
            port: 22,
            user: "local".into(),
            group: DEFAULT_GROUP.into(),
            protocol: Protocol::Ssh,
            proxy_id: None,
            auth: Auth::Password,
            serial: None,
            rdp: None,
            ssh: None,
            remember: false,
            last: Some(150),
        })
    })??;

    // 点立即同步 -> 因已锁定，弹出解锁框
    app.update_in(cx, |app, window, cx| app.trigger_sync(window, cx))?;
    wait(cx, "弹出解锁主口令框", 10, |cx| {
        app.update(cx, |app, _| match &app.dialog {
            Some(Dialog::Account(m)) if matches!(m.view, AccountView::Unlock(_)) => Some(()),
            _ => None,
        })
        .ok()?
    })
    .await?;

    // 先输错主口令：必须报错拦下
    app.update_in(cx, |app, window, cx| {
        if let Some(Dialog::Account(m)) = &app.dialog
            && let AccountView::Unlock(ref f) = m.view
        {
            f.passphrase
                .update(cx, |s, cx| s.set_value("Wrong-Passphrase-999!", window, cx));
        }
        app.submit_unlock(window, cx);
    })?;
    let wrong_err = wait(cx, "错主口令报错", 15, |cx| {
        app.update(cx, |app, _| match &app.dialog {
            Some(Dialog::Account(m)) if !m.is_busy() => m.error.clone().map(|e| e.to_string()),
            _ => None,
        })
        .ok()?
    })
    .await?;
    anyhow::ensure!(wrong_err.contains("主口令不对"), "错口令报错不对：{wrong_err}");

    // 再输正确主口令 -> 解锁并识别双边冲突，弹出冲突处理框（默认选中智能合并）
    app.update_in(cx, |app, window, cx| {
        if let Some(Dialog::Account(m)) = &app.dialog
            && let AccountView::Unlock(ref f) = m.view
        {
            f.passphrase
                .update(cx, |s, cx| s.set_value(master_pw, window, cx));
        }
        app.submit_unlock(window, cx);
    })?;
    wait(cx, "弹出同步冲突处理框", 15, |cx| {
        app.update(cx, |app, _| match &app.dialog {
            Some(Dialog::Account(m))
                if matches!(
                    &m.view,
                    AccountView::Conflict(c) if c.choice == ConflictChoice::Merge
                ) =>
            {
                Some(())
            }
            _ => None,
        })
        .ok()?
    })
    .await?;

    // 按默认“智能合并”完成同步 -> 推送 v3，两边新增主机和快捷命令都在，且自动留了本地备份
    app.update_in(cx, |app, window, cx| app.submit_conflict(window, cx))?;
    wait(cx, "智能合并并推送 v3 完成", 15, |cx| {
        app.update(cx, |app, _| {
            (app.settings.sync.base_version == 3
                && matches!(&app.dialog, Some(Dialog::Account(m)) if matches!(m.view, AccountView::Overview) && !m.is_busy()))
            .then_some(())
        })
        .ok()?
    })
    .await?;

    app.update(cx, |app, _| {
        let names: Vec<_> = app.hosts.hosts().iter().map(|h| h.name.as_str()).collect();
        anyhow::ensure!(
            names.contains(&"本机新增机") && names.contains(&"云端新增机"),
            "智能合并丢了主机：{names:?}"
        );
        anyhow::ensure!(
            app.shortcuts.list().iter().any(|s| s.command == "ss -tulpn"),
            "智能合并丢了云端新增的快捷命令"
        );
        Ok(())
    })??;

    let backup_dir = store::data_dir().join("sync-backups");
    let has_backup = std::fs::read_dir(&backup_dir)
        .ok()
        .is_some_and(|mut it| it.next().is_some());
    anyhow::ensure!(has_backup, "覆盖本机前没有自动生成 sync-backups 备份");

    // 4. 开启可选密码同步 -> 写入一条受保护主机密码 -> 同步 v4 -> 验证云端密文解回该密码 & 再点同步不会误判脏而重复上传 -> 退出并核对钥匙串全清
    let secret_host = Host {
        id: 0,
        name: "含密钥测试机".into(),
        addr: "198.51.100.30".into(),
        port: 22,
        user: "vault-user".into(),
        group: DEFAULT_GROUP.into(),
        protocol: Protocol::Ssh,
        proxy_id: None,
        auth: Auth::Password,
        serial: None,
        rdp: None,
        ssh: None,
        remember: true,
        last: Some(180),
    };
    let secret_host_slot = Slot::of(&secret_host);
    let test_secret_pw = "Vault-Synced-Host-Pw-99!";
    {
        let s = secret_host_slot.clone();
        let _ = crate::secret::enqueue(move || s.write(test_secret_pw)).await;
    }
    app.update_in(cx, |app, window, cx| {
        let _ = app.hosts.put(secret_host);
        app.toggle_sync_secrets(true, cx);
        app.trigger_sync(window, cx);
    })?;
    wait(cx, "含密钥库同步 v4 完成", 15, |cx| {
        app.update(cx, |app, _| {
            (app.settings.sync.base_version == 4
                && matches!(&app.dialog, Some(Dialog::Account(m)) if matches!(m.view, AccountView::Overview) && !m.is_busy()))
            .then_some(())
        })
        .ok()?
    })
    .await?;
    {
        let v4 = srv.state.lock().unwrap().vault.clone().expect("vault v4");
        anyhow::ensure!(v4.includes_secrets, "开启密码同步后云端标记未置 true");
        anyhow::ensure!(
            !v4.ciphertext_b64.contains(test_secret_pw),
            "云端密文里出现了主机密码明文！"
        );
        let key = sync_crypto::derive_key(master_pw, &v4.salt_b64, &v4.kdf_params)
            .map_err(|e| anyhow::anyhow!(e))?;
        let dec = sync_crypto::decrypt_payload(
            &key,
            email,
            &v4.nonce_b64,
            &v4.ciphertext_b64,
            v4.includes_secrets,
        )
        .map_err(|e| anyhow::anyhow!(e))?;
        let found = dec
            .secrets
            .as_deref()
            .unwrap_or(&[])
            .iter()
            .any(|s| s.value == test_secret_pw);
        anyhow::ensure!(found, "云端密文解密后未找到勾选同步的主机密码");
    }

    // 关键回归验证：开启 sync_secrets 同步完成后，本机不应再被误判为脏，再次点击立即同步应保持 v4（UpToDate）。
    app.update_in(cx, |app, window, cx| {
        anyhow::ensure!(
            !app.current_local_dirty(),
            "开启 sync_secrets 同步完 v4 后仍被误判为本地有未同步改动"
        );
        app.trigger_sync(window, cx);
        Ok(())
    })??;
    wait(cx, "二次同步确认 UpToDate", 10, |cx| {
        app.update(cx, |app, _| match &app.dialog {
            Some(Dialog::Account(m))
                if !m.is_busy()
                    && m.info.as_deref().is_some_and(|s| s.contains("已是最新")) =>
            {
                Some(())
            }
            _ => None,
        })
        .ok()?
    })
    .await?;
    anyhow::ensure!(
        srv.state.lock().unwrap().vault.as_ref().map(|v| v.version) == Some(4),
        "无改动二次同步不应递增版本号"
    );

    // 清理测试新增的主机/分组/快捷命令与测试凭据并退出账号
    {
        let s = secret_host_slot.clone();
        let _ = crate::secret::enqueue(move || s.delete()).await;
    }
    app.update_in(cx, |app, window, cx| {
        let drop_ids: Vec<u64> = app
            .hosts
            .hosts()
            .iter()
            .filter(|h| matches!(h.name.as_str(), "本机新增机" | "云端新增机" | "含密钥测试机"))
            .map(|h| h.id)
            .collect();
        for id in drop_ids {
            let _ = app.hosts.remove(id);
        }
        let _ = app.hosts.remove_group("云端分组");
        if let Some(sc_id) = app
            .shortcuts
            .list()
            .iter()
            .find(|s| s.command == "ss -tulpn")
            .map(|s| s.id)
        {
            let _ = app.shortcuts.remove(sc_id);
        }
        app.toggle_sync_secrets(false, cx);
        app.logout_account(window, cx);
        app.settings.sync.server_url.clear();
        let _ = app.settings.save(&store::data_dir());
        app.close_dialog(window, cx);
    })?;
    let _ = std::fs::remove_dir_all(&backup_dir);

    for _ in 0..40 {
        if stored(cx, &token_slot).await?.is_none() && stored(cx, &pass_slot).await?.is_none() {
            break;
        }
        pause(cx, 50).await;
    }
    anyhow::ensure!(
        stored(cx, &token_slot).await?.is_none() && stored(cx, &pass_slot).await?.is_none(),
        "退出登录后钥匙串里仍残留同步令牌或主口令"
    );

    pass(
        "cloud-sync-e2ee",
        "个人中心注册登录、主口令端到端加密上传、锁定与错口令拦截、冲突智能合并、本地自动备份与退出清钥匙串全通过",
    );
    Ok(())
}

/// 摆拍第三版第三批（个人中心与端到端加密云同步）5 张实物图。
pub async fn pose(app: &App_, cx: &mut Cx, hold: &str, host: &Host) -> anyhow::Result<()> {
    let seed_hosts = |cx: &mut Cx| {
        app.update(cx, |app, _| {
            let _ = app.hosts.put(Host {
                id: 0,
                name: "生产 Web".into(),
                addr: "web.example.com".into(),
                port: 22,
                user: "ops".into(),
                group: "生产环境".into(),
                protocol: Protocol::Ssh,
                proxy_id: None,
                auth: Auth::Password,
                serial: None,
                rdp: None,
                ssh: None,
                remember: false,
                last: None,
            });
            let _ = app.hosts.put(Host {
                id: 0,
                name: "静态资源库".into(),
                addr: "static.example.com".into(),
                port: 22,
                user: "sftp".into(),
                group: "生产环境".into(),
                protocol: Protocol::Sftp,
                proxy_id: None,
                auth: Auth::Password,
                serial: None,
                rdp: None,
                ssh: None,
                remember: false,
                last: None,
            });
            let _ = app.hosts.put(Host {
                id: 0,
                name: "Windows 研发机".into(),
                addr: "192.168.10.20".into(),
                port: 3389,
                user: r"CORP\Administrator".into(),
                group: "办公桌面".into(),
                protocol: Protocol::Rdp,
                proxy_id: None,
                auth: Auth::Password,
                serial: None,
                rdp: Some(RdpConfig {
                    display: RdpDisplay::FullScreen,
                    clipboard: true,
                    admin_session: false,
                }),
                ssh: None,
                remember: false,
                last: None,
            });
        })
    };

    let seed_logged_in = |cx: &mut Cx, dark: bool| {
        let now = SyncPayload::now_secs();
        app.update_in(cx, |app, window, cx| {
            if dark {
                app.settings.theme = ThemeId::Deepsea;
                app.settings.follow_system = false;
                crate::ui::apply_theme(ThemeId::Deepsea, cx);
            }
            app.settings.sync.server_url = "https://sync.example.com".into();
            app.settings.sync.email = "ops@example.com".into();
            app.settings.sync.base_version = 12;
            app.settings.sync.last_sync_at = Some(now.saturating_sub(120));
            app.settings.sync.last_cipher_bytes = 14_540;
            app.settings.sync.sync_secrets = false;
            app.settings.sync.auto_sync = false;
            // 用轻参数派生一个演示密钥以呈现“已解锁”态
            let salt = sync_crypto::generate_salt_b64().unwrap();
            let kdf = KdfParams {
                alg: "argon2id".into(),
                m_kib: 16_384,
                t_cost: 2,
                p_cost: 1,
            };
            let key = sync_crypto::derive_key("demo-passphrase-2026!", &salt, &kdf).unwrap();
            let (groups, hosts, proxies, forwards) = app.hosts.export_sync();
            let p = SyncPayload {
                schema: PAYLOAD_SCHEMA,
                exported_at: now,
                groups,
                hosts,
                proxies,
                forwards,
                shortcuts: app.shortcuts.list().to_vec(),
                settings: SyncedSettings::from_settings(&app.settings),
                secrets: None,
            };
            app.settings.sync.last_local_hash = sync_crypto::payload_fingerprint(&p);
            app.sync_session = Some(SyncSession {
                server_url: "https://sync.example.com".into(),
                email: "ops@example.com".into(),
                token: Zeroizing::new("demo-token".into()),
                unlocked: Some(key),
                remote_meta: Some(VaultMeta {
                    version: 12,
                    updated_at: now as i64 - 120,
                    size_bytes: 14_540,
                }),
                attention: false,
                ai_quota: None,
            });
            app.show(None, window, cx);
        })
    };

    let _ = host;
    let _ = seed_hosts(cx);
    match hold {
        "v3-sync-login" => {
            app.update_in(cx, |app, window, cx| {
                app.show(None, window, cx);
                app.open_account(window, cx);
                if let Some(Dialog::Account(modal)) = &mut app.dialog
                    && let AccountView::Auth(ref mut f) = modal.view
                {
                    f.server_url
                        .update(cx, |s, cx| s.set_value("https://sync.example.com", window, cx));
                    f.email
                        .update(cx, |s, cx| s.set_value("ops@example.com", window, cx));
                    f.password
                        .update(cx, |s, cx| s.set_value("demo-password-2026", window, cx));
                    f.health = Some(HealthState::Online {
                        latency_ms: 18,
                        allow_register: true,
                        invite_required: false,
                    });
                }
                cx.notify();
            })?;
        }
        "v3-sync-overview" | "v3-sync-dark" => {
            seed_logged_in(cx, hold == "v3-sync-dark")?;
            app.update_in(cx, |app, _window, cx| {
                app.dialog = Some(Dialog::Account(AccountModal {
                    view: AccountView::Overview,
                    busy: None,
                    error: None,
                    info: None,
                    op_gen: 0,
                    abort: None,
                    _task: None,
                }));
                cx.notify();
            })?;
        }
        "v3-sync-passphrase" => {
            seed_logged_in(cx, false)?;
            app.update_in(cx, |app, window, cx| {
                app.dialog = Some(Dialog::Account(AccountModal {
                    view: AccountView::Overview,
                    busy: None,
                    error: None,
                    info: None,
                    op_gen: 0,
                    abort: None,
                    _task: None,
                }));
                app.open_change_passphrase(window, cx);
                if let Some(Dialog::Account(m)) = &mut app.dialog
                    && let AccountView::SetPassphrase(ref mut f) = m.view
                {
                    f.changing = false;
                    f.passphrase
                        .update(cx, |s, cx| s.set_value("Correct-Horse-Battery-99!", window, cx));
                    f.confirm
                        .update(cx, |s, cx| s.set_value("Correct-Horse-Battery-99!", window, cx));
                    f.remember_in_keychain = true;
                }
                cx.notify();
            })?;
        }
        "v3-sync-conflict" => {
            seed_logged_in(cx, false)?;
            app.update_in(cx, |app, _window, cx| {
                let now = SyncPayload::now_secs();
                let (groups, hosts, proxies, forwards) = app.hosts.export_sync();
                let shortcuts = app.shortcuts.list().to_vec();
                let mut local_hosts = hosts.clone();
                local_hosts.push(Host {
                    id: 99,
                    name: "灰度节点".into(),
                    addr: "10.0.1.99".into(),
                    port: 22,
                    user: "ops".into(),
                    group: "生产环境".into(),
                    protocol: Protocol::Ssh,
                    proxy_id: None,
                    auth: Auth::Password,
                    serial: None,
                    rdp: None,
                    ssh: None,
                    remember: false,
                    last: None,
                });
                let mut remote_sc = shortcuts.clone();
                remote_sc.push(Shortcut {
                    id: 99,
                    name: "看连接".into(),
                    command: "ss -tulpn".into(),
                    group: String::new(),
                });
                let local_payload = SyncPayload {
                    schema: PAYLOAD_SCHEMA,
                    exported_at: now,
                    groups: groups.clone(),
                    hosts: local_hosts,
                    proxies: proxies.clone(),
                    forwards: forwards.clone(),
                    shortcuts,
                    settings: SyncedSettings::from_settings(&app.settings),
                    secrets: None,
                };
                let remote_payload = SyncPayload {
                    schema: PAYLOAD_SCHEMA,
                    exported_at: now.saturating_sub(300),
                    groups,
                    hosts,
                    proxies,
                    forwards,
                    shortcuts: remote_sc,
                    settings: SyncedSettings::from_settings(&app.settings),
                    secrets: None,
                };
                let remote_vault = RemoteVault {
                    version: 12,
                    salt_b64: String::new(),
                    kdf_params: KdfParams::default(),
                    nonce_b64: String::new(),
                    ciphertext_b64: String::new(),
                    includes_secrets: false,
                    updated_at: now as i64 - 300,
                };
                app.dialog = Some(Dialog::Account(AccountModal {
                    view: AccountView::Conflict(ConflictForm {
                        base_version: 11,
                        local_payload,
                        remote_vault,
                        remote_payload,
                        choice: ConflictChoice::Merge,
                    }),
                    busy: None,
                    error: None,
                    info: None,
                    op_gen: 0,
                    abort: None,
                    _task: None,
                }));
                cx.notify();
            })?;
        }
        _ => {}
    }
    pause(cx, 400).await;
    Ok(())
}
