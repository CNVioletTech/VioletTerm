//! SSH 连接。跑在后台线程里，收到的内容直接喂给终端模型，界面只在需要重画时被叫醒。

use crate::{
    files::Trouble,
    proxy::{self, ProxyError, ProxyTarget},
    store::{KeyCheck, KnownHosts, Protocol, fingerprint},
    term::{Shared, TermSize},
};
use alacritty_terminal::vte::ansi::{Processor, StdSyncHandler};
use futures::channel::{mpsc as ui_mpsc, oneshot};
use russh::{
    Channel, ChannelMsg, ChannelStream, Disconnect, client,
    keys::{PrivateKey, PrivateKeyWithHashAlg, PublicKeyOrCertificate, decode_secret_key},
};
use std::{
    path::{Path, PathBuf},
    sync::{Arc, Mutex, OnceLock, atomic::{AtomicBool, Ordering}},
    time::Duration,
};
use tokio::{runtime::Runtime, sync::mpsc, time::Instant};

/// 等服务器回应最多等几秒。用户核对指纹的时间不算在里面。
const PATIENCE: u64 = if cfg!(test) { 2 } else { 15 };

#[derive(Clone)]
pub struct Target {
    pub addr: String,
    pub port: u16,
    pub user: String,
    pub proxy: Option<ProxyTarget>,
}

/// 用什么登录。里面有密码，故意不实现 Debug，免得不小心打进日志。
#[derive(Clone)]
pub enum Login {
    Password(String),
    Key { path: PathBuf, passphrase: Option<String> },
}

/// 界面 → 连接
pub enum Command {
    Input(Vec<u8>),
    Resize(TermSize),
    Close,
}

/// 等用户核对的服务器指纹。
pub struct PendingKey {
    pub algorithm: String,
    pub fingerprint: String,
    pub reply: oneshot::Sender<bool>,
}

/// 连接 → 界面
pub enum Event {
    /// 没见过的服务器，等用户核对指纹。
    ConfirmKey(PendingKey),
    /// 登录好了。传文件和终端用同一条连接。
    Connected(Arc<Link>),
    /// 本地终端已启动，带上实际使用的 Shell 名字（如 zsh、PowerShell）。
    LocalStarted(String),
    /// 终端内容变了，该重画了。
    Wakeup,
    Closed,
    Failed(Failure),
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Failure {
    Connect(String),
    /// 代理认证失败。
    ProxyAuth,
    /// 连不上代理或代理连不上目标。
    Proxy(String),
    /// SFTP 独立连接，但服务器没开 SFTP 子系统。
    NoSftp,
    /// 本地终端打不开。
    Local(String),
    /// 密码不对。
    Auth,
    /// 服务器不认这把密钥。
    KeyRejected,
    /// 密钥文件有口令：wrong 为 false 是还没给，为 true 是给错了。
    Passphrase { wrong: bool },
    /// 密钥文件读不了。
    KeyFile(String),
    /// 文件读得出来，但不是能用的私钥。
    NotAKey,
    KeyChanged { saved: String, got: String },
    KeyDeclined,
    Lost(String),
}

pub(crate) fn runtime() -> &'static Runtime {
    static RUNTIME: OnceLock<Runtime> = OnceLock::new();
    RUNTIME.get_or_init(|| {
        tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .thread_name("ssh")
            .enable_all()
            .build()
            .expect("后台线程起不来")
    })
}

/// 登录好的一条连接。终端、浏览文件、传文件各拿一份，都放手了才断开。
pub struct Link(Option<client::Handle<Client>>);

impl Link {
    fn handle(&self) -> &client::Handle<Client> {
        self.0.as_ref().expect("放手之前都在")
    }

    /// 另开一条传文件的通道。
    pub async fn sftp(&self) -> Result<ChannelStream<client::Msg>, Trouble> {
        let failed = |err: russh::Error| match err {
            russh::Error::ChannelOpenFailure(_) => Trouble::NoSftp,
            _ => Trouble::Lost,
        };
        let mut channel = self.handle().channel_open_session().await.map_err(failed)?;
        channel.request_subsystem(true, "sftp").await.map_err(failed)?;
        loop {
            match channel.wait().await {
                Some(ChannelMsg::Success) => return Ok(channel.into_stream()),
                Some(ChannelMsg::Failure | ChannelMsg::Close) => return Err(Trouble::NoSftp),
                None => return Err(Trouble::Lost),
                Some(_) => {}
            }
        }
    }

    /// 确认服务器开了 SFTP 子系统并干净关闭探针通道（避免 MaxSessions 1 服务器残留占位）。
    pub async fn probe_sftp(&self) -> Result<(), Trouble> {
        let failed = |err: russh::Error| match err {
            russh::Error::ChannelOpenFailure(_) => Trouble::NoSftp,
            _ => Trouble::Lost,
        };
        let mut channel = self.handle().channel_open_session().await.map_err(failed)?;
        channel.request_subsystem(true, "sftp").await.map_err(failed)?;
        loop {
            match channel.wait().await {
                Some(ChannelMsg::Success) => break,
                Some(ChannelMsg::Failure | ChannelMsg::Close) => return Err(Trouble::NoSftp),
                None => return Err(Trouble::Lost),
                Some(_) => {}
            }
        }
        let _ = channel.close().await;
        let _ = tokio::time::timeout(Duration::from_secs(2), async {
            while let Some(msg) = channel.wait().await {
                if matches!(msg, ChannelMsg::Close) {
                    break;
                }
            }
        })
        .await;
        Ok(())
    }

    /// 另开一条通道跑一条命令，不影响用户的终端。让不让跑、说了什么，从通道里看。
    pub async fn run(&self, command: &str) -> Result<Channel<client::Msg>, russh::Error> {
        let channel = self.handle().channel_open_session().await?;
        channel.exec(true, command).await?;
        Ok(channel)
    }
}

impl Drop for Link {
    fn drop(&mut self) {
        if let Some(handle) = self.0.take() {
            runtime().spawn(async move {
                let bye = handle.disconnect(Disconnect::ByApplication, "", "en");
                let _ = tokio::time::timeout(Duration::from_secs(5), bye).await;
            });
        }
    }
}

struct Client {
    target: Target,
    known: KnownHosts,
    ui: ui_mpsc::UnboundedSender<Event>,
    refused: Arc<Mutex<Option<Failure>>>,
    /// 正在等用户核对指纹。
    asking: Arc<AtomicBool>,
    /// 连接真正断开时通知（给不开终端的 SFTP 连接感知断线用）。
    disconnected: Arc<Mutex<Option<oneshot::Sender<Option<String>>>>>,
}

impl Client {
    fn refuse(&self, why: Failure) -> bool {
        *self.refused.lock().unwrap() = Some(why);
        false
    }
}

impl client::Handler for Client {
    type Error = russh::Error;

    async fn disconnected(
        &mut self,
        reason: client::DisconnectReason<Self::Error>,
    ) -> Result<(), Self::Error> {
        let why = match &reason {
            client::DisconnectReason::ReceivedDisconnect(_) => None,
            client::DisconnectReason::Error(err) => Some(err.to_string()),
        };
        if let Some(tx) = self.disconnected.lock().unwrap().take() {
            let _ = tx.send(why);
        }
        match reason {
            client::DisconnectReason::ReceivedDisconnect(_) => Ok(()),
            client::DisconnectReason::Error(err) => Err(err),
        }
    }

    // 之后重新协商密钥时，russh 默认只接受同一把服务器密钥，不用另写。
    async fn check_server_key(
        &mut self,
        presented: &PublicKeyOrCertificate,
    ) -> Result<bool, Self::Error> {
        let PublicKeyOrCertificate::PublicKey { key, .. } = presented else {
            return Ok(self.refuse(Failure::Connect("这台服务器用的是证书，这一版还不支持".into())));
        };
        let Target { addr, port, .. } = &self.target;
        match self.known.check(addr, *port, key) {
            Ok(KeyCheck::Known) => Ok(true),
            Ok(KeyCheck::Changed { saved }) => Ok(self.refuse(Failure::KeyChanged {
                saved,
                got: fingerprint(key),
            })),
            Ok(KeyCheck::Unknown) => {
                let (reply, answer) = oneshot::channel();
                let _ = self.ui.unbounded_send(Event::ConfirmKey(PendingKey {
                    algorithm: key.algorithm().to_string(),
                    fingerprint: fingerprint(key),
                    reply,
                }));
                self.asking.store(true, Ordering::Relaxed);
                // 窗口关了、标签关了都算没同意。
                let trusted = answer.await.unwrap_or(false);
                self.asking.store(false, Ordering::Relaxed);
                if !trusted {
                    return Ok(self.refuse(Failure::KeyDeclined));
                }
                match self.known.remember(addr, *port, key) {
                    Ok(()) => Ok(true),
                    Err(err) => Ok(self.refuse(Failure::Connect(format!("指纹没存下来：{err}")))),
                }
            }
            Err(err) => Ok(self.refuse(Failure::Connect(err.to_string()))),
        }
    }
}

/// 打开一个终端，一直用到断开。
pub fn connect(
    target: Target,
    login: Login,
    known: KnownHosts,
    shared: Arc<Shared>,
    commands: mpsc::UnboundedReceiver<Command>,
    ui: ui_mpsc::UnboundedSender<Event>,
) {
    let events = ui.clone();
    spawn(ui, async move {
        let (link, _) = open(target, login, known, &events).await?;
        shell(link, shared, commands, events).await
    });
}

/// 打开一条只传文件的 SFTP 连接，不开 PTY 也不开 Shell（禁用 Shell 的 SFTP 账号也能用）。
pub fn connect_sftp(
    target: Target,
    login: Login,
    known: KnownHosts,
    mut commands: mpsc::UnboundedReceiver<Command>,
    ui: ui_mpsc::UnboundedSender<Event>,
) {
    let events = ui.clone();
    spawn(ui, async move {
        let (link, closed_rx) = open(target, login, known, &events).await?;
        // 登录成功后立即验证 SFTP 子系统能打开，避免连上后才发现服务器没开 SFTP。
        match tokio::time::timeout(Duration::from_secs(PATIENCE), link.probe_sftp()).await {
            Ok(Ok(())) => {}
            Ok(Err(Trouble::NoSftp)) => return Err(Failure::NoSftp),
            Ok(Err(_)) => return Err(Failure::Connect("服务器断开了连接".into())),
            Err(_) => return Err(Failure::Connect(format!("等了 {PATIENCE} 秒没有回应"))),
        }
        let _ = events.unbounded_send(Event::Connected(link.clone()));

        let end = tokio::select! {
            reason = closed_rx => match reason {
                Ok(None) | Err(_) => Ok(()),
                Ok(Some(why)) => Err(Failure::Lost(why)),
            },
            cmd = async {
                while let Some(cmd) = commands.recv().await {
                    if matches!(cmd, Command::Close) {
                        break;
                    }
                }
            } => {
                let _ = cmd;
                Ok(())
            }
        };
        drop(link);
        end
    });
}

/// 只试能不能登录，不开终端；SFTP 模式还会顺带确认服务器开了 SFTP 子系统。
pub fn test(
    protocol: Protocol,
    target: Target,
    login: Login,
    known: KnownHosts,
    ui: ui_mpsc::UnboundedSender<Event>,
) {
    let events = ui.clone();
    spawn(ui, async move {
        let (link, _) = open(target, login, known, &events).await?;
        if protocol == Protocol::Sftp {
            match tokio::time::timeout(Duration::from_secs(PATIENCE), link.probe_sftp()).await {
                Ok(Ok(())) => {}
                Ok(Err(Trouble::NoSftp)) => return Err(Failure::NoSftp),
                Ok(Err(_)) => return Err(Failure::Connect("SFTP 通道打不开".into())),
                Err(_) => return Err(Failure::Connect(format!("等了 {PATIENCE} 秒没有回应"))),
            }
        }
        let _ = events.unbounded_send(Event::Connected(link));
        Ok(())
    });
}

fn spawn(
    ui: ui_mpsc::UnboundedSender<Event>,
    work: impl Future<Output = Result<(), Failure>> + Send + 'static,
) {
    runtime().spawn(async move {
        // 标签或弹窗关掉以后，不管连到哪一步都停下，不能背着用户继续登录。
        let gone = async {
            while !ui.is_closed() {
                tokio::time::sleep(Duration::from_millis(200)).await;
            }
        };
        let end = tokio::select! {
            end = work => end,
            _ = gone => return,
        };
        let _ = ui.unbounded_send(match end {
            Ok(()) => Event::Closed,
            Err(why) => Event::Failed(why),
        });
    });
}

/// 解开密钥文件。先当没有口令试，确实上了锁才用口令。
fn load_key(path: &Path, passphrase: Option<&str>) -> Result<PrivateKey, Failure> {
    let unreadable = |err: std::io::Error| Failure::KeyFile(err.to_string());
    // 私钥只有几 KB。选错成大文件时别整个读进内存。
    if std::fs::metadata(path).map_err(unreadable)?.len() > 256 * 1024 {
        return Err(Failure::NotAKey);
    }
    let bytes = std::fs::read(path).map_err(unreadable)?;
    let text = String::from_utf8(bytes).map_err(|_| Failure::NotAKey)?;
    let putty = text.trim_start().starts_with("PuTTY-User-Key-File-");
    let locked = match decode_secret_key(&text, None) {
        Ok(key) => return Ok(key),
        Err(russh::keys::Error::KeyIsEncrypted) => true,
        Err(_) => putty && !text.contains("Encryption: none"),
    };
    match passphrase {
        _ if !locked => Err(Failure::NotAKey),
        None => Err(Failure::Passphrase { wrong: false }),
        Some(passphrase) => decode_secret_key(&text, Some(passphrase))
            .map_err(|_| Failure::Passphrase { wrong: true }),
    }
}

enum Ready {
    Password(String),
    Key(Arc<PrivateKey>),
}

/// 连上、核对指纹、登录。
async fn open(
    target: Target,
    login: Login,
    known: KnownHosts,
    ui: &ui_mpsc::UnboundedSender<Event>,
) -> Result<(Arc<Link>, oneshot::Receiver<Option<String>>), Failure> {
    // 密钥文件有问题就别去连了。解口令很费 CPU，放到专门的线程里。
    let ready = match login {
        Login::Password(password) => Ready::Password(password),
        Login::Key { path, passphrase } => {
            let load = move || load_key(&path, passphrase.as_deref());
            let key = tokio::task::spawn_blocking(load)
                .await
                .map_err(|err| Failure::KeyFile(err.to_string()))??;
            Ready::Key(Arc::new(key))
        }
    };

    let mut config = client::Config::default();
    config.nodelay = true;
    config.keepalive_interval = Some(Duration::from_secs(30));
    let config = Arc::new(config);
    let refused = Arc::new(Mutex::new(None));
    let asking = Arc::new(AtomicBool::new(false));
    let (closed_tx, closed_rx) = oneshot::channel();
    let handler = Client {
        target: target.clone(),
        known,
        ui: ui.clone(),
        refused: refused.clone(),
        asking: asking.clone(),
        disconnected: Arc::new(Mutex::new(Some(closed_tx))),
    };

    // 光看“网络通不通”不够：开着代理软件时，什么地址都能马上接通，然后没有下文。
    let silence = async {
        let mut waited = 0;
        while waited < PATIENCE {
            tokio::time::sleep(Duration::from_secs(1)).await;
            if !asking.load(Ordering::Relaxed) {
                waited += 1;
            }
        }
    };
    let via_proxy_pending = Arc::new(AtomicBool::new(target.proxy.is_some()));
    let proxy_flag = via_proxy_pending.clone();
    let greet = async {
        let target_addr = crate::store::normalize_addr(&target.addr);
        let socket = match &target.proxy {
            Some(proxy) => {
                let s = proxy::connect(proxy, &target_addr, target.port)
                    .await
                    .map_err(|err| match err {
                        ProxyError::Auth => Failure::ProxyAuth,
                        other => Failure::Proxy(other.to_string()),
                    })?;
                proxy_flag.store(false, Ordering::Relaxed);
                s
            }
            None => {
                let address = (target_addr.as_str(), target.port);
                let s = tokio::net::TcpStream::connect(address)
                    .await
                    .map_err(|err| Failure::Connect(err.to_string()))?;
                let _ = s.set_nodelay(true);
                s
            }
        };
        client::connect_stream(config, socket, handler).await.map_err(|err| {
            let why = refused.lock().unwrap().take();
            why.unwrap_or_else(|| Failure::Connect(err.to_string()))
        })
    };
    let mut session = tokio::select! {
        session = greet => session?,
        _ = silence => {
            if via_proxy_pending.load(Ordering::Relaxed) {
                return Err(Failure::Proxy(format!("连接代理等了 {PATIENCE} 秒没有回应")));
            }
            return Err(Failure::Connect(format!("等了 {PATIENCE} 秒没有回应")));
        }
    };

    let refused = match ready {
        Ready::Password(password) => {
            (!with_password(&mut session, &target.user, password).await?).then_some(Failure::Auth)
        }
        Ready::Key(key) => {
            (!with_key(&mut session, &target.user, key).await?).then_some(Failure::KeyRejected)
        }
    };
    match refused {
        None => Ok((Arc::new(Link(Some(session))), closed_rx)),
        Some(why) => {
            let _ = session.disconnect(Disconnect::ByApplication, "", "en").await;
            Err(why)
        }
    }
}

async fn shell(
    link: Arc<Link>,
    shared: Arc<Shared>,
    mut commands: mpsc::UnboundedReceiver<Command>,
    ui: ui_mpsc::UnboundedSender<Event>,
) -> Result<(), Failure> {
    let lost = |err: russh::Error| Failure::Lost(err.to_string());
    let channel = link.handle().channel_open_session().await.map_err(lost)?;
    let size = shared.size();
    channel
        .request_pty(true, "xterm-256color", size.cols as u32, size.rows as u32, 0, 0, &[])
        .await
        .map_err(lost)?;
    channel.request_shell(true).await.map_err(lost)?;
    let _ = ui.unbounded_send(Event::Connected(link.clone()));

    // 读和写分开跑：服务器猛刷屏的时候，Ctrl+C 也要能马上发出去。
    let (mut reader, writer) = channel.split();
    let writing = tokio::spawn(async move {
        while let Some(command) = commands.recv().await {
            let sent = match command {
                Command::Input(bytes) => writer.data(&bytes[..]).await,
                Command::Resize(size) => {
                    writer
                        .window_change(size.cols as u32, size.rows as u32, 0, 0)
                        .await
                }
                Command::Close => break,
            };
            if sent.is_err() {
                return;
            }
        }
        let _ = writer.close().await;
    });

    let mut parser: Processor<StdSyncHandler> = Processor::new();
    let mut finished = false;
    loop {
        // 程序说“先别画，等我画完”却一直没画完时，到点就照样显示。
        let deadline = parser.sync_timeout().sync_timeout();
        let message = tokio::select! {
            message = reader.wait() => message,
            _ = tokio::time::sleep_until(deadline.map_or_else(Instant::now, Instant::from_std)),
                if deadline.is_some() =>
            {
                parser.stop_sync(&mut *shared.term.lock());
                shared.wake();
                continue;
            }
        };
        match message {
            Some(ChannelMsg::Data { data } | ChannelMsg::ExtendedData { data, .. }) => {
                parser.advance(&mut *shared.term.lock(), &data);
                shared.wake();
            }
            Some(ChannelMsg::ExitStatus { .. } | ChannelMsg::ExitSignal { .. }) => finished = true,
            Some(ChannelMsg::Eof | ChannelMsg::Close) => {
                finished = true;
                break;
            }
            Some(_) => {}
            None => break,
        }
    }
    writing.abort();
    // 终端结束了就放手。文件那边也放手以后，连接才真的断开。
    drop(link);
    if finished {
        Ok(())
    } else {
        Err(Failure::Lost("连接断开了".into()))
    }
}

async fn with_key(
    session: &mut client::Handle<Client>,
    user: &str,
    key: Arc<PrivateKey>,
) -> Result<bool, Failure> {
    let lost = |err: russh::Error| Failure::Connect(err.to_string());
    // RSA 密钥要先问服务器认哪种签名，新系统不收老的 SHA-1。
    let hash = if key.algorithm().is_rsa() {
        session.best_supported_rsa_hash().await.map_err(lost)?.flatten()
    } else {
        None
    };
    let key = PrivateKeyWithHashAlg::new(key, hash);
    let answer = session.authenticate_publickey(user, key).await.map_err(lost)?;
    Ok(answer.success())
}

/// 先用普通密码登录；服务器只肯一问一答时，对唯一一个不回显的问题回答同一个密码。
async fn with_password(
    session: &mut client::Handle<Client>,
    user: &str,
    password: String,
) -> Result<bool, Failure> {
    use client::{AuthResult, KeyboardInteractiveAuthResponse as Reply};
    let lost = |err: russh::Error| Failure::Connect(err.to_string());

    let first = session
        .authenticate_password(user, password.clone())
        .await
        .map_err(lost)?;
    match first {
        AuthResult::Success => return Ok(true),
        AuthResult::Failure {
            remaining_methods, ..
        } => {
            let interactive = russh::MethodKind::KeyboardInteractive;
            let plain = russh::MethodKind::Password;
            if remaining_methods.contains(&plain) || !remaining_methods.contains(&interactive) {
                return Ok(false);
            }
        }
    }

    let mut reply = session
        .authenticate_keyboard_interactive_start(user, None)
        .await
        .map_err(lost)?;
    let mut answered = false;
    loop {
        let answers = match reply {
            Reply::Success => return Ok(true),
            Reply::Failure { .. } => return Ok(false),
            Reply::InfoRequest { prompts, .. } => match prompts.as_slice() {
                [] => Vec::new(),
                [only] if !only.echo && !answered => {
                    answered = true;
                    vec![password.clone()]
                }
                _ => return Ok(false),
            },
        };
        reply = session
            .authenticate_keyboard_interactive_respond(answers)
            .await
            .map_err(lost)?;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::process::Command as Run;

    /// 用系统自带的 ssh-keygen 现做一把，测完就删。
    fn key_file(name: &str, kind: &str, passphrase: &str) -> PathBuf {
        let path = std::env::temp_dir().join(format!("ssh-tool-key-{name}-{}", std::process::id()));
        let _ = std::fs::remove_file(&path);
        let made = Run::new("ssh-keygen")
            .args(["-q", "-t", kind, "-N", passphrase, "-C", "test", "-f"])
            .arg(&path)
            .status()
            .unwrap();
        assert!(made.success());
        path
    }

    fn remove(path: &Path) {
        std::fs::remove_file(path).unwrap();
        std::fs::remove_file(path.with_extension("pub")).unwrap();
    }

    #[test]
    fn plain_keys_open_without_a_passphrase() {
        for kind in ["ed25519", "ecdsa", "rsa"] {
            let path = key_file(kind, kind, "");
            assert!(load_key(&path, None).is_ok(), "{kind}");
            // 存着一个多余的口令也不该碍事。
            assert!(load_key(&path, Some("extra")).is_ok(), "{kind}");
            remove(&path);
        }
    }

    #[test]
    fn locked_keys_say_what_is_missing() {
        let path = key_file("locked", "ed25519", "only-for-this-test");
        let why = |passphrase| load_key(&path, passphrase).err();
        assert_eq!(why(None), Some(Failure::Passphrase { wrong: false }));
        assert_eq!(why(Some("nope")), Some(Failure::Passphrase { wrong: true }));
        assert_eq!(why(Some("only-for-this-test")), None);
        remove(&path);
    }

    #[test]
    fn other_files_are_not_keys() {
        let path = std::env::temp_dir().join(format!("ssh-tool-not-a-key-{}", std::process::id()));
        assert!(matches!(load_key(&path, None), Err(Failure::KeyFile(_))));
        for content in [&b"hello"[..], b"\xff\xfe\x00", b"ssh-ed25519 AAAA public"] {
            std::fs::write(&path, content).unwrap();
            assert_eq!(load_key(&path, None).err(), Some(Failure::NotAKey));
        }
        std::fs::remove_file(&path).unwrap();
    }

    /// 只接电话不说话的“服务器”，和一个正在连它的测试连接。
    fn silent_server() -> (std::net::TcpListener, ui_mpsc::UnboundedReceiver<Event>) {
        let server = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = server.local_addr().unwrap().port();
        let target = Target { addr: "127.0.0.1".into(), port, user: "nobody".into(), proxy: None };
        let (ui, events) = ui_mpsc::unbounded();
        let known = KnownHosts::open(&std::env::temp_dir().join("ssh-tool-no-such-dir"));
        test(Protocol::Ssh, target, Login::Password("only-for-this-test".into()), known, ui);
        (server, events)
    }

    #[test]
    fn a_silent_server_is_given_up_on() {
        use futures::StreamExt as _;
        let (_server, mut events) = silent_server();
        let started = std::time::Instant::now();
        let end = futures::executor::block_on(events.next());
        assert!(matches!(end, Some(Event::Failed(Failure::Connect(_)))));
        assert!(started.elapsed() < Duration::from_secs(PATIENCE + 2));
    }

    /// 连到一半关掉标签，马上断开，不会接着去登录。
    #[test]
    fn closing_the_tab_stops_the_attempt() {
        use std::io::{ErrorKind, Read as _};
        let (server, events) = silent_server();
        let (mut socket, _) = server.accept().unwrap();
        // 比“没有回应”的时限短，才知道是关标签起的作用。
        socket.set_read_timeout(Some(Duration::from_secs(1))).unwrap();
        let mut got = [0; 8];
        socket.read_exact(&mut got).unwrap();
        assert_eq!(&got, b"SSH-2.0-");

        drop(events);
        let mut rest = Vec::new();
        match socket.read_to_end(&mut rest) {
            Ok(_) => {}
            Err(err) => assert_eq!(err.kind(), ErrorKind::ConnectionReset, "1 秒了还没断开"),
        }
    }
}
