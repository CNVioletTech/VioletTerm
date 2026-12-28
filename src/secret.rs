//! 密码和密钥口令，只存在系统钥匙串里：Mac 的“钥匙串”、Windows 的“凭据管理器”。
//! 系统可能会弹窗让用户确认，所以都要在后台线程里调用。

use crate::store::{Auth, Host, Protocol, Proxy, normalize_addr, normalize_ai_url};
use futures::channel::oneshot;
use keyring_core::{Entry, Error, Result};
use std::{
    collections::HashMap,
    sync::{Mutex, OnceLock, mpsc},
};

/// 串行化后台钥匙串读写删，避免刚写完马上读或删改交错竞态。
static KEYCHAIN_LOCK: Mutex<()> = Mutex::new(());

/// 严格按提交先后顺序执行钥匙串后台任务（FIFO），防止“保存密码→立即连接”或“清除→重存”乱序竞争。
pub fn enqueue<T, F>(task: F) -> oneshot::Receiver<T>
where
    T: Send + 'static,
    F: FnOnce() -> T + Send + 'static,
{
    static QUEUE: OnceLock<Mutex<mpsc::Sender<Box<dyn FnOnce() + Send>>>> = OnceLock::new();
    let sender = QUEUE.get_or_init(|| {
        let (tx, rx) = mpsc::channel::<Box<dyn FnOnce() + Send>>();
        let _ = std::thread::Builder::new()
            .name("keychain-fifo".into())
            .spawn(move || {
                while let Ok(job) = rx.recv() {
                    if std::panic::catch_unwind(std::panic::AssertUnwindSafe(job)).is_err() {
                        eprintln!("keychain-fifo job panicked and was isolated");
                    }
                }
            });
        Mutex::new(tx)
    });
    let (done_tx, done_rx) = oneshot::channel();
    let job: Box<dyn FnOnce() + Send> = Box::new(move || {
        let _ = done_tx.send(task());
    });
    let _ = sender.lock().unwrap_or_else(|e| e.into_inner()).send(job);
    done_rx
}

/// 自动验收用另一个名字，不碰用户真存的密码；正式版优先用 violetterm 并平滑回退旧 ssh-tool 槽位。
const SERVICE: &str = if cfg!(feature = "selftest") {
    "violetterm-selftest"
} else {
    "violetterm"
};
const LEGACY_SERVICE: Option<&str> = if cfg!(feature = "selftest") {
    None
} else {
    Some("ssh-tool")
};

/// 密码跟着“用户名@地址:端口”走，口令跟着密钥文件走。
/// 主机改了地址就对不上旧密码，不会把一台的密码发给另一台。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Slot(String);

impl Slot {
    pub fn of(host: &Host) -> Self {
        if host.protocol == Protocol::Rdp {
            let addr = normalize_addr(&host.addr).to_ascii_lowercase();
            return Self(format!("rdp {}@[{addr}]:{}", host.user, host.port));
        }
        Self(match &host.auth {
            Auth::Password => {
                let addr = normalize_addr(&host.addr).to_ascii_lowercase();
                format!("password {}@[{addr}]:{}", host.user, host.port)
            }
            Auth::Key(path) => format!("key {path}"),
            Auth::Agent => {
                let addr = normalize_addr(&host.addr).to_ascii_lowercase();
                format!("agent-unused {}@[{addr}]:{}", host.user, host.port)
            }
        })
    }

    /// 2FA / TOTP 动态口令密钥独立槽位，仅存于系统钥匙串，与登录密码/密钥口令严格隔离。
    pub fn of_totp(host: &Host) -> Self {
        let addr = normalize_addr(&host.addr).to_ascii_lowercase();
        Self(format!("totp {}@[{addr}]:{}", host.user, host.port))
    }

    pub fn of_proxy(proxy: &Proxy) -> Self {
        let addr = normalize_addr(&proxy.addr).to_ascii_lowercase();
        Self(format!("proxy {} {}@[{addr}]:{}", proxy.kind.as_str(), proxy.user, proxy.port))
    }

    /// AI 自定义模型的 API Key 跟着规范化后的接口地址走：换了地址不会把旧 Key 发给新站点。
    pub fn of_ai(base_url: &str) -> Self {
        Self(format!("ai {}", normalize_ai_url(base_url)))
    }

    /// 云同步账号登录令牌（按规范化同步服务器地址 + 小写邮箱严格隔离）。
    pub fn of_sync_token(server_url: &str, email: &str) -> Self {
        Self(format!(
            "sync-token {} {}",
            normalize_ai_url(server_url),
            email.trim().to_ascii_lowercase()
        ))
    }

    /// 端到端加密同步主口令（可选记住在本机系统钥匙串里，与登录令牌及主机密码完全隔离）。
    pub fn of_sync_passphrase(server_url: &str, email: &str) -> Self {
        Self(format!(
            "sync-passphrase {} {}",
            normalize_ai_url(server_url),
            email.trim().to_ascii_lowercase()
        ))
    }

    fn entry_for(service: &str, account: &str) -> Result<Entry> {
        static READY: OnceLock<bool> = OnceLock::new();
        if !*READY.get_or_init(|| use_system_store().is_ok()) {
            return Err(Error::NoDefaultStore);
        }
        Self::entry_raw_opts(service, account, cfg!(target_os = "windows"))
    }

    fn entry_raw_opts(service: &str, account: &str, local_modifier: bool) -> Result<Entry> {
        // Windows 默认会让密码跟着域账号漫游到别的电脑，这里只留在本机。
        if local_modifier {
            let local = HashMap::from([("persistence", "Local")]);
            Entry::new_with_modifiers(service, account, &local)
        } else {
            Entry::new(service, account)
        }
    }

    fn read_with_fallback(
        service: &str,
        legacy: Option<&str>,
        account: &str,
        local_modifier: bool,
    ) -> Result<Option<String>> {
        match Self::entry_raw_opts(service, account, local_modifier)?.get_password() {
            Ok(secret) => return Ok(Some(secret)),
            Err(Error::NoEntry) => {}
            Err(err) => return Err(err),
        }
        if let Some(old_service) = legacy {
            match Self::entry_raw_opts(old_service, account, local_modifier)?.get_password() {
                Ok(secret) => {
                    // 读到旧服务名下的凭据时静默写一份到新槽位，保留旧槽位不动。
                    let _ = Self::entry_raw_opts(service, account, local_modifier)
                        .and_then(|e| e.set_password(&secret));
                    return Ok(Some(secret));
                }
                Err(Error::NoEntry) => {}
                Err(err) => return Err(err),
            }
        }
        Ok(None)
    }

    fn delete_with_legacy(
        service: &str,
        legacy: Option<&str>,
        account: &str,
        local_modifier: bool,
    ) -> Result<()> {
        let mut first_err = None;
        if let Err(err) = Self::entry_raw_opts(service, account, local_modifier)?.delete_credential()
            && !matches!(err, Error::NoEntry)
        {
            first_err = Some(err);
        }
        // 同时清理旧服务名下的同名槽位，避免删掉的密码下次读取时从旧槽位复活。
        if let Some(old_service) = legacy
            && let Err(err) =
                Self::entry_raw_opts(old_service, account, local_modifier)?.delete_credential()
            && !matches!(err, Error::NoEntry)
            && first_err.is_none()
        {
            first_err = Some(err);
        }
        match first_err {
            Some(err) => Err(err),
            None => Ok(()),
        }
    }

    fn entry(&self) -> Result<Entry> {
        Self::entry_for(SERVICE, &self.0)
    }

    pub fn read(&self) -> Result<Option<String>> {
        let _guard = KEYCHAIN_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let _ = self.entry()?;
        Self::read_with_fallback(SERVICE, LEGACY_SERVICE, &self.0, cfg!(target_os = "windows"))
    }

    pub fn write(&self, secret: &str) -> Result<()> {
        let _guard = KEYCHAIN_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        self.entry()?.set_password(secret)
    }

    pub fn delete(&self) -> Result<()> {
        let _guard = KEYCHAIN_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let _ = self.entry()?;
        Self::delete_with_legacy(SERVICE, LEGACY_SERVICE, &self.0, cfg!(target_os = "windows"))
    }
}

fn use_system_store() -> Result<()> {
    #[cfg(target_os = "macos")]
    keyring_core::set_default_store(apple_native_keyring_store::keychain::Store::new()?);
    #[cfg(target_os = "windows")]
    keyring_core::set_default_store(windows_native_keyring_store::Store::new()?);
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_password_belongs_to_one_server_only() {
        let host = Host {
            id: 1,
            name: "甲".into(),
            addr: "Example.com".into(),
            port: 22,
            user: "ops".into(),
            group: "默认分组".into(),
            protocol: crate::store::Protocol::Ssh,
            proxy_id: None,
            auth: Auth::Password,
            serial: None,
            rdp: None,
            ssh: None,
            remember: true,
            last: None,
        };
        let slot = Slot::of(&host);
        // 名字、分组、大小写不影响；地址、端口、用户名变了就不是同一份密码。
        let same = Host { id: 2, name: "乙".into(), addr: "example.com".into(), ..host.clone() };
        assert_eq!(Slot::of(&same), slot);
        for other in [
            Host { addr: "example.org".into(), ..host.clone() },
            Host { port: 2222, ..host.clone() },
            Host { user: "root".into(), ..host.clone() },
            Host { auth: Auth::Key("/k".into()), ..host.clone() },
        ] {
            assert_ne!(Slot::of(&other), slot);
        }

        // 代理密码槽和主机密码槽彼此隔离。
        let proxy = Proxy {
            id: 1,
            name: "办公网".into(),
            kind: crate::store::ProxyKind::Socks5,
            addr: "Example.com".into(),
            port: 22,
            user: "ops".into(),
            has_password: true,
        };
        let pslot = Slot::of_proxy(&proxy);
        assert_ne!(pslot, slot);
        assert_ne!(
            Slot::of_proxy(&Proxy { kind: crate::store::ProxyKind::Http, ..proxy.clone() }),
            pslot
        );
        // 方括号 IPv6 与裸 IPv6 落到同一个钥匙串槽位。
        assert_eq!(
            Slot::of_proxy(&Proxy { addr: "[::1]".into(), ..proxy.clone() }),
            Slot::of_proxy(&Proxy { addr: "::1".into(), ..proxy })
        );

        // RDP 密码槽与 SSH 密码槽彼此隔离，哪怕同地址同端口同用户名也不混用。
        let rdp_host = Host { protocol: Protocol::Rdp, ..host.clone() };
        assert_ne!(Slot::of(&rdp_host), slot);
        assert_eq!(
            Slot::of(&Host { addr: "example.com".into(), ..rdp_host.clone() }),
            Slot::of(&rdp_host)
        );

        // AI API Key 槽位跟着接口地址走，大小写和末尾斜杠一致，但不同域名彼此隔离。
        let ai_a = Slot::of_ai("https://api.deepseek.com/v1");
        assert_eq!(ai_a, Slot::of_ai("HTTPS://API.DEEPSEEK.COM:443/v1/"));
        assert_ne!(ai_a, Slot::of_ai("https://api.openai.com/v1"));
        assert_ne!(ai_a, slot);
        assert_ne!(ai_a, pslot);

        // 云同步登录令牌与主口令各自独立槽位，不同服务器或邮箱互不串用。
        let st_a = Slot::of_sync_token("https://sync.example.com/", "Ops@Example.com");
        assert_eq!(st_a, Slot::of_sync_token("HTTPS://SYNC.EXAMPLE.COM:443", "ops@example.com"));
        let sp_a = Slot::of_sync_passphrase("https://sync.example.com", "ops@example.com");
        assert_ne!(st_a, sp_a);
        assert_ne!(st_a, Slot::of_sync_token("https://other.example.com", "ops@example.com"));
        assert_ne!(st_a, ai_a);

        // TOTP 密钥槽位与密码、密钥、RDP、代理、AI、云同步令牌全部隔离。
        let totp_a = Slot::of_totp(&host);
        assert_eq!(totp_a, Slot::of_totp(&Host { id: 9, name: "丙".into(), addr: "example.com".into(), ..host.clone() }));
        assert_ne!(totp_a, slot);
        assert_ne!(totp_a, Slot::of(&rdp_host));
        assert_ne!(totp_a, pslot);
        assert_ne!(totp_a, ai_a);
        assert_ne!(totp_a, st_a);
        assert_ne!(totp_a, Slot::of(&Host { auth: Auth::Agent, ..host }));
    }

    #[test]
    fn legacy_keychain_fallback_migrates_and_delete_clears_both() {
        let _guard = KEYCHAIN_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let prev = keyring_core::get_default_store();
        let store = keyring_core::mock::Store::new().unwrap();
        keyring_core::set_default_store(store);

        let svc = "vt-test-new";
        let old = "vt-test-old";
        let acct = "password ops@[example.com]:22";
        // 只在旧服务名里存了一份凭据（mock store 不支持 entry modifiers，测试显式传 false）。
        Slot::entry_raw_opts(old, acct, false)
            .unwrap()
            .set_password("fake-legacy")
            .unwrap();
        // 读取时自动回退读到旧值，并静默写一份到新服务名，同时保留旧槽位。
        assert_eq!(
            Slot::read_with_fallback(svc, Some(old), acct, false)
                .unwrap()
                .as_deref(),
            Some("fake-legacy")
        );
        assert_eq!(
            Slot::entry_raw_opts(svc, acct, false)
                .unwrap()
                .get_password()
                .unwrap(),
            "fake-legacy"
        );
        assert_eq!(
            Slot::entry_raw_opts(old, acct, false)
                .unwrap()
                .get_password()
                .unwrap(),
            "fake-legacy"
        );
        // 显式删除必须同时删掉新旧槽位，防止旧密码复活。
        Slot::delete_with_legacy(svc, Some(old), acct, false).unwrap();
        assert_eq!(
            Slot::read_with_fallback(svc, Some(old), acct, false).unwrap(),
            None
        );

        if let Some(prev) = prev {
            keyring_core::set_default_store(prev);
        } else {
            keyring_core::unset_default_store();
        }
    }
}
