//! SSH 连接。跑在后台线程里，收到的内容直接喂给终端模型，界面只在需要重画时被叫醒。

use crate::{
    store::{KeyCheck, KnownHosts, fingerprint},
    term::{Shared, TermSize},
};
use alacritty_terminal::vte::ansi::{Processor, StdSyncHandler};
use futures::channel::{mpsc as ui_mpsc, oneshot};
use russh::{ChannelMsg, Disconnect, client, keys::PublicKeyOrCertificate};
use std::{
    sync::{Arc, Mutex, OnceLock},
    time::Duration,
};
use tokio::{runtime::Runtime, sync::mpsc, time::Instant};

const CONNECT_TIMEOUT: Duration = Duration::from_secs(15);

#[derive(Clone)]
pub struct Target {
    pub addr: String,
    pub port: u16,
    pub user: String,
}

/// 界面 → 连接
pub enum Command {
    Input(Vec<u8>),
    Resize(TermSize),
    Close,
}

/// 连接 → 界面
pub enum Event {
    /// 没见过的服务器，等用户核对指纹。
    ConfirmKey {
        algorithm: String,
        fingerprint: String,
        reply: oneshot::Sender<bool>,
    },
    Connected,
    /// 终端内容变了，该重画了。
    Wakeup,
    Closed,
    Failed(Failure),
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Failure {
    Connect(String),
    Auth,
    KeyChanged { saved: String, got: String },
    KeyDeclined,
    Lost(String),
}

fn runtime() -> &'static Runtime {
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

struct Client {
    target: Target,
    known: KnownHosts,
    ui: ui_mpsc::UnboundedSender<Event>,
    refused: Arc<Mutex<Option<Failure>>>,
}

impl Client {
    fn refuse(&self, why: Failure) -> bool {
        *self.refused.lock().unwrap() = Some(why);
        false
    }
}

impl client::Handler for Client {
    type Error = russh::Error;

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
                let _ = self.ui.unbounded_send(Event::ConfirmKey {
                    algorithm: key.algorithm().to_string(),
                    fingerprint: fingerprint(key),
                    reply,
                });
                // 窗口关了、标签关了都算没同意。
                if !answer.await.unwrap_or(false) {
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

pub fn connect(
    target: Target,
    password: String,
    known: KnownHosts,
    shared: Arc<Shared>,
    commands: mpsc::UnboundedReceiver<Command>,
    ui: ui_mpsc::UnboundedSender<Event>,
) {
    // 标签关掉以后，不管连到哪一步都停下，不能背着用户继续登录。
    let watched = ui.clone();
    let tab_closed = async move {
        while !watched.is_closed() {
            tokio::time::sleep(Duration::from_millis(200)).await;
        }
    };
    runtime().spawn(async move {
        let end = tokio::select! {
            end = run(target, password, known, shared, commands, ui.clone()) => end,
            _ = tab_closed => return,
        };
        let _ = ui.unbounded_send(match end {
            Ok(()) => Event::Closed,
            Err(why) => Event::Failed(why),
        });
    });
}

async fn run(
    target: Target,
    password: String,
    known: KnownHosts,
    shared: Arc<Shared>,
    mut commands: mpsc::UnboundedReceiver<Command>,
    ui: ui_mpsc::UnboundedSender<Event>,
) -> Result<(), Failure> {
    let mut config = client::Config::default();
    config.nodelay = true;
    config.keepalive_interval = Some(Duration::from_secs(30));
    let config = Arc::new(config);
    let refused = Arc::new(Mutex::new(None));
    let handler = Client {
        target: target.clone(),
        known,
        ui: ui.clone(),
        refused: refused.clone(),
    };

    // 只给“连上网络”这一步限时；等用户核对指纹不能限时。
    let address = (target.addr.as_str(), target.port);
    let socket = tokio::time::timeout(CONNECT_TIMEOUT, tokio::net::TcpStream::connect(address))
        .await
        .map_err(|_| Failure::Connect("等了 15 秒没有回应".into()))?
        .map_err(|err| Failure::Connect(err.to_string()))?;
    let _ = socket.set_nodelay(true);

    let mut session = client::connect_stream(config, socket, handler)
        .await
        .map_err(|err| {
            let why = refused.lock().unwrap().take();
            why.unwrap_or_else(|| Failure::Connect(err.to_string()))
        })?;

    if !log_in(&mut session, &target.user, password).await? {
        let _ = session
            .disconnect(Disconnect::ByApplication, "", "en")
            .await;
        return Err(Failure::Auth);
    }

    let lost = |err: russh::Error| Failure::Lost(err.to_string());
    let channel = session.channel_open_session().await.map_err(lost)?;
    let size = shared.size();
    channel
        .request_pty(true, "xterm-256color", size.cols as u32, size.rows as u32, 0, 0, &[])
        .await
        .map_err(lost)?;
    channel.request_shell(true).await.map_err(lost)?;
    let _ = ui.unbounded_send(Event::Connected);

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
    let _ = session
        .disconnect(Disconnect::ByApplication, "", "en")
        .await;
    if finished {
        Ok(())
    } else {
        Err(Failure::Lost("连接断开了".into()))
    }
}

/// 先用普通密码登录；服务器只肯一问一答时，对唯一一个不回显的问题回答同一个密码。
async fn log_in(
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
