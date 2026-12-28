//! 从“点了连接”到“连上了”：密码从哪来、要不要记住、连上以后记一笔。

use super::*;
use crate::{
    copy,
    i18n::{self, Lang},
    proxy::ProxyTarget,
    secret::Slot,
    ssh::Login,
    store::{Auth, Protocol, Proxy},
};
use gpui_component::{WindowExt as _, notification::{Notification, NotificationType}};
use std::{path::PathBuf, time::{SystemTime, UNIX_EPOCH}};

/// 连接前问一次密码，或者密钥文件的口令。
pub(super) struct AskSecret {
    pub host: Host,
    pub secret: Entity<InputState>,
    pub remember: bool,
    pub error: Option<SharedString>,
    _enter: Subscription,
}

pub(super) fn target(host: &Host, proxy: Option<ProxyTarget>) -> Target {
    Target {
        addr: host.addr.clone(),
        port: host.port,
        user: host.user.clone(),
        proxy,
    }
}

/// 在后台线程里解析代理配置并读取代理密码（如有），不阻塞界面。
/// 记了密码但钥匙串读不到或拒绝访问时直接报错，不静默发空密码。
pub(super) fn resolve_proxy_target(proxy: Option<Proxy>) -> Result<Option<ProxyTarget>, Failure> {
    let Some(proxy) = proxy else {
        return Ok(None);
    };
    let auth = if proxy.user.is_empty() {
        None
    } else {
        let password = if proxy.has_password {
            match Slot::of_proxy(&proxy).read() {
                Ok(Some(pw)) => pw,
                Ok(None) => {
                    return Err(Failure::Proxy(
                        i18n::tr(
                            "钥匙串里找不到这条代理的密码，请编辑代理重新填写。",
                            "Proxy password not found in OS keychain. Edit the proxy to re-enter it.",
                        )
                        .into(),
                    ));
                }
                Err(err) => {
                    return Err(Failure::Proxy(match i18n::live() {
                        Lang::ZhCn => format!("没能从系统钥匙串读出代理密码：{err}"),
                        Lang::En => format!("Failed to read proxy password from OS keychain: {err}"),
                    }));
                }
            }
        } else {
            String::new()
        };
        Some((proxy.user, password))
    };
    Ok(Some(ProxyTarget {
        kind: proxy.kind,
        addr: proxy.addr,
        port: proxy.port,
        auth,
    }))
}

/// 空着的口令当成没有口令。
pub(super) fn login(host: &Host, secret: String) -> Login {
    match &host.auth {
        Auth::Password => Login::Password(secret),
        Auth::Key(path) => Login::Key {
            path: from_home(path),
            passphrase: (!secret.is_empty()).then_some(secret),
        },
    }
}

/// 手打的 `~/keys/web` 换成完整位置。
fn from_home(path: &str) -> PathBuf {
    let rest = path.strip_prefix("~/").or_else(|| path.strip_prefix("~\\"));
    match (rest, std::env::home_dir()) {
        (Some(rest), Some(home)) => home.join(rest),
        _ => PathBuf::from(path),
    }
}

/// 标题和说明。会话页和“测试连接”用同一套说法。
pub(super) fn explain(why: &Failure) -> (&'static str, String) {
    let c = copy::get();
    match why {
        Failure::Auth => (i18n::tr("登录失败", "Authentication Failed"), c.auth_failed.into()),
        Failure::KeyRejected => (i18n::tr("登录失败", "Authentication Failed"), c.key_rejected.into()),
        Failure::Passphrase { wrong: false } => {
            (i18n::tr("密钥有口令", "Passphrase Required"), c.passphrase_needed.into())
        }
        Failure::Passphrase { wrong: true } => {
            (i18n::tr("密钥口令不对", "Wrong Passphrase"), c.passphrase_wrong.into())
        }
        Failure::KeyFile(why) => (
            i18n::tr("密钥文件打不开", "Cannot Open Key File"),
            format!("{}\n{why}", c.key_file_unreadable),
        ),
        Failure::NotAKey => (i18n::tr("密钥文件不能用", "Invalid Private Key"), c.not_a_key.into()),
        Failure::KeyDeclined => (
            i18n::tr("已取消连接", "Connection Cancelled"),
            i18n::tr("你没有确认这台服务器的指纹。", "You declined the server's host fingerprint.").into(),
        ),
        Failure::Connect(why) => (
            i18n::tr("连接失败", "Connection Failed"),
            format!("{}\n{why}", c.connect_failed),
        ),
        Failure::ProxyAuth => (i18n::tr("代理认证失败", "Proxy Auth Failed"), c.proxy_auth_failed.into()),
        Failure::Proxy(why) => (i18n::tr("代理连接失败", "Proxy Error"), why.clone()),
        Failure::NoSftp => (i18n::tr("不支持 SFTP", "SFTP Unavailable"), c.no_sftp.into()),
        Failure::Local(why) => (i18n::tr("本地终端打不开", "Local Terminal Error"), why.clone()),
        Failure::Serial(why) => (i18n::tr("串口打不开", "Serial Port Error"), why.clone()),
        Failure::Lost(why) => (i18n::tr("连接断开了", "Connection Lost"), why.clone()),
        Failure::KeyChanged { saved, got } => (
            c.key_changed_title,
            match i18n::live() {
                Lang::ZhCn => format!("{}\n\n上次记下的：{saved}\n这次收到的：{got}", c.key_changed_body),
                Lang::En => format!("{}\n\nSaved fingerprint: {saved}\nReceived fingerprint: {got}", c.key_changed_body),
            },
        ),
    }
}

impl AppView {
    /// 连一台保存过的主机：有记住的密码就直接连，没有就问；Telnet 与串口不需要先输 SSH 密码；RDP 唤起系统原生客户端。
    pub(super) fn start(&mut self, host: Host, window: &mut Window, cx: &mut Context<Self>) {
        if host.protocol == Protocol::Rdp {
            self.launch_rdp(host, None, window, cx);
            return;
        }
        if host.protocol == Protocol::Serial {
            // 串口设备独占，若已有活着的会话占着同一串口，直接切过去而不是重复打开。
            let norm = crate::serial::validate_device_path(&host.addr).ok();
            if let Some(existing_id) = self.sessions.iter().rev().find_map(|s| {
                let h = s.host()?;
                let active = matches!(s.status, Status::Connecting | Status::Connected);
                if active && h.protocol == Protocol::Serial {
                    let same = match (&norm, crate::serial::validate_device_path(&h.addr).ok()) {
                        (Some(a), Some(b)) => a.eq_ignore_ascii_case(&b),
                        _ => h.addr.eq_ignore_ascii_case(&host.addr),
                    };
                    return same.then_some(s.id);
                }
                None
            }) {
                self.show(Some(existing_id), window, cx);
                return;
            }
            self.connect(host, Login::Password(String::new()), None, window, cx);
            return;
        }
        if host.protocol == Protocol::Telnet {
            self.connect(host, Login::Password(String::new()), None, window, cx);
            return;
        }
        if !host.remember {
            return self.start_without_saved(host, window, cx);
        }
        // 系统可能弹窗让用户点“允许”，所以放到 FIFO 钥匙串队列里等，界面不能卡住也不乱序。
        let slot = Slot::of(&host);
        let reading = crate::secret::enqueue(move || slot.read());
        self.unlocking = Some(cx.spawn_in(window, async move |this, cx| {
            let Ok(saved) = reading.await else {
                return;
            };
            let _ = this.update_in(cx, |this, window, cx| {
                this.unlocking = None;
                match saved {
                    Ok(Some(secret)) => {
                        let login = login(&host, secret);
                        this.connect(host, login, None, window, cx);
                    }
                    // 读不出来就当没存过，再问一次（如果中途开了别的弹窗，不顶掉）。
                    Ok(None) | Err(_) if !this.has_modal() => this.start_without_saved(host, window, cx),
                    Ok(None) | Err(_) => {}
                }
            });
        }));
    }

    fn start_without_saved(&mut self, host: Host, window: &mut Window, cx: &mut Context<Self>) {
        match host.auth {
            Auth::Password => self.ask_secret(host, window, cx),
            // 大多数密钥没有口令，先直接试；真有口令时会停下来问。
            Auth::Key(_) => {
                let login = login(&host, String::new());
                self.connect(host, login, None, window, cx);
            }
        }
    }

    /// “重新连接” / “重新打开”：本地终端原地重开一个；SSH 上次密码不对就直接问。
    pub(super) fn retry(&mut self, id: usize, window: &mut Window, cx: &mut Context<Self>) {
        let Some(session) = self.session(id) else {
            return;
        };
        if session.is_local() {
            self.close_session(id, window, cx);
            self.open_local(window, cx);
            return;
        }
        let was_auth_fail = matches!(
            session.status,
            Status::Failed(Failure::Auth | Failure::Passphrase { .. })
        );
        // 会话开着的时候主机可能改过，以保存的为准。
        let host = session.host().expect("非本地会话必有主机");
        let host = self.hosts.get(host.id).unwrap_or(host).clone();
        let ask = was_auth_fail && matches!(host.protocol, Protocol::Ssh | Protocol::Sftp);
        if ask {
            self.ask_secret(host, window, cx);
        } else {
            self.start(host, window, cx);
        }
    }

    /// 唤起系统原生 RDP 客户端（Windows: mstsc.exe，macOS: Microsoft Windows App），并记入“最近连接”。
    pub(super) fn launch_rdp(
        &mut self,
        host: Host,
        one_time_password: Option<String>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let host_for_bg = host.clone();
        // 先经 FIFO 钥匙串队列读完（Windows 上保证排在刚提交的写入/删除后面），再在后台线程启动客户端。
        #[cfg(windows)]
        let pw_rx = if one_time_password.as_ref().is_some_and(|p| !p.is_empty()) {
            None
        } else if host.remember {
            let slot = Slot::of(&host);
            Some(crate::secret::enqueue(move || slot.read()))
        } else {
            None
        };
        #[cfg(not(windows))]
        let _ = &one_time_password;

        cx.spawn_in(window, async move |this, cx| {
            #[cfg(windows)]
            let (pw, keychain_miss) = if let Some(pw) = one_time_password.filter(|p| !p.is_empty()) {
                (Some(pw), false)
            } else if let Some(rx) = pw_rx {
                match rx.await {
                    Ok(Ok(Some(pw))) if !pw.is_empty() => (Some(pw), false),
                    _ => (None, true),
                }
            } else {
                (None, false)
            };
            #[cfg(not(windows))]
            let (pw, keychain_miss): (Option<String>, bool) = (None, false);

            let res = cx
                .background_executor()
                .spawn(async move { crate::rdp::launch(&host_for_bg, pw.as_deref()) })
                .await;
            let _ = this.update_in(cx, |this, window, cx| match res {
                Ok(outcome) => {
                    if this.broken.is_none() && this.hosts.get(host.id).is_some() {
                        let now = SystemTime::now().duration_since(UNIX_EPOCH);
                        let _ = this.hosts.touch(host.id, now.map_or(0, |now| now.as_secs()));
                    }
                    let msg = if keychain_miss {
                        match i18n::live() {
                            Lang::ZhCn => format!(
                                "已通过 {} 打开「{}」（未读到已保存密码，请在远程桌面窗口中输入）",
                                outcome.client_name, host.name
                            ),
                            Lang::En => format!(
                                "Opened \"{}\" via {} (saved password unavailable — please enter it in the RDP window)",
                                host.name, outcome.client_name
                            ),
                        }
                    } else if outcome.dpapi_fallback {
                        match i18n::live() {
                            Lang::ZhCn => format!(
                                "已通过 {} 打开「{}」（本机凭据加密未生效，请在远程桌面窗口中输入密码）",
                                outcome.client_name, host.name
                            ),
                            Lang::En => format!(
                                "Opened \"{}\" via {} (local credential encryption unavailable — please enter your password in the RDP window)",
                                host.name, outcome.client_name
                            ),
                        }
                    } else {
                        match i18n::live() {
                            Lang::ZhCn => format!("已通过 {} 打开「{}」", outcome.client_name, host.name),
                            Lang::En => format!("Opened \"{}\" via {}", host.name, outcome.client_name),
                        }
                    };
                    let note = Notification::new().message(msg).with_type(NotificationType::Success);
                    window.push_notification(note, cx);
                    cx.notify();
                }
                Err(err) => {
                    this.warn(err, window, cx);
                }
            });
        })
        .detach();
    }

    /// 打开一个本机终端标签。
    pub(super) fn open_local(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let id = self.next_id;
        self.next_id += 1;

        let (commands, commands_rx) = tokio::sync::mpsc::unbounded_channel();
        let (events, mut events_rx) = ui_mpsc::unbounded();
        let size = TermSize { cols: 80, rows: 24 };
        let shared = Arc::new(Shared::new(size, commands.clone(), events.clone()));
        let view = cx.new(|cx| TerminalView::new(shared.clone(), commands.clone(), cx));
        let _view_sel = cx.subscribe(&view, move |this, _, _: &crate::term_view::SelectionChanged, cx| {
            if this.session(id).is_some_and(|s| s.ai.open && s.ai.include_context) {
                cx.notify();
            }
        });
        let _view_input = cx.subscribe_in(&view, window, move |this, _, input: &crate::term_view::UserInput, window, cx| {
            this.on_terminal_user_input(id, input, window, cx);
        });
        let _view_menu = cx.subscribe_in(
            &view,
            window,
            move |this, _, req: &crate::term_view::ContextMenuRequested, window, cx| {
                this.open_menu(
                    Owner::Terminal {
                        session: id,
                        url: req.url.clone(),
                    },
                    At::Pointer(req.position),
                    window,
                    cx,
                );
            },
        );

        let screen = view.downgrade();
        let redraw = shared.clone();
        let _events = cx.spawn_in(window, async move |this, cx| {
            while let Some(event) = events_rx.next().await {
                if matches!(event, Event::Wakeup) {
                    redraw.woken();
                    if let Some(clip) = redraw.take_osc52()
                        && crate::term::osc52_enabled()
                    {
                        let _ = cx.update(|_, cx| {
                            cx.write_to_clipboard(gpui::ClipboardItem::new_string(clip));
                        });
                    }
                    if screen.update(cx, |_, cx| cx.notify()).is_err() {
                        break;
                    }
                    cx.background_executor().timer(Duration::from_millis(8)).await;
                    continue;
                }
                let alive = this.update_in(cx, |this, window, cx| {
                    this.on_event(id, event, window, cx);
                });
                if alive.is_err() {
                    break;
                }
            }
        });

        let include_ctx = self.settings.ai.include_context;
        crate::pty::spawn(shared, commands_rx, events);
        self.sessions.push(Session {
            id,
            kind: SessionKind::Local { shell: String::new() },
            status: Status::Connecting,
            link: None,
            pending_key: None,
            keep: None,
            commands,
            view,
            find: None,
            tab: Tab::Terminal,
            files: None,
            monitor: None,
            ai: AiPane::new(include_ctx),
            _view_sel,
            _view_input,
            _view_menu,
            _wishes: None,
            _events,
        });
        self.show(Some(id), window, cx);
    }

    pub(super) fn ask_secret(&mut self, host: Host, window: &mut Window, cx: &mut Context<Self>) {
        let hint = match host.auth {
            Auth::Password => i18n::tr("登录密码", "Login password"),
            Auth::Key(_) => i18n::tr("密钥口令", "Key passphrase"),
        };
        let secret = Self::input(hint, "", true, window, cx);
        secret.update(cx, |input, cx| input.focus(window, cx));
        let _enter = cx.subscribe_in(&secret, window, |this, _, event: &InputEvent, window, cx| {
            if matches!(event, InputEvent::PressEnter { .. }) {
                this.submit_secret(window, cx);
            }
        });
        self.dialog = Some(Dialog::Secret(AskSecret {
            remember: host.remember,
            host,
            secret,
            error: None,
            _enter,
        }));
        cx.notify();
    }

    pub(super) fn submit_secret(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(Dialog::Secret(ask)) = &mut self.dialog else {
            return;
        };
        let secret = ask.secret.read(cx).value().to_string();
        if secret.is_empty() {
            ask.error = Some(i18n::tr("还没填", "Required").into());
            cx.notify();
            return;
        }
        let mut host = ask.host.clone();
        // 这台可能已经从列表里删了，那就只连接，不记密码。
        let saved = self.hosts.get(host.id).is_some();
        let changed = saved && host.remember != ask.remember;
        host.remember = saved && ask.remember;
        self.dialog = None;
        if changed && self.broken.is_none() {
            if let Err(err) = self.hosts.put(host.clone()) {
                self.warn(
                    match i18n::live() {
                        Lang::ZhCn => format!("没存下来：{err}"),
                        Lang::En => format!("Failed to save: {err}"),
                    },
                    window,
                    cx,
                );
            } else if !host.remember {
                self.forget(Slot::of(&host), window, cx);
            }
        }
        let keep = host.remember.then(|| secret.clone());
        let login = login(&host, secret);
        self.connect(host, login, keep, window, cx);
    }

    /// keep 是登录成功后要存进钥匙串的密码。没登录成功的不存。
    pub(super) fn connect(
        &mut self,
        host: Host,
        login: Login,
        keep: Option<String>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        // 同一台上次失败或断开的标签直接换掉，不越攒越多。
        // 文件管理接着用原来的：开着的文件夹、没传完的都还在，点一下就能重传。
        let mut before: Option<(Entity<Files>, Tab)> = None;
        self.sessions.retain(|s| {
            let Some(old) = s.host() else {
                return true;
            };
            let keep =
                old.id != host.id || matches!(s.status, Status::Connecting | Status::Connected);
            if !keep {
                // 改过地址、端口、用户名或代理就是另一台了，不能把没传完的接着往那边传。
                let was = (&old.addr, old.port, &old.user, old.proxy_id);
                if was == (&host.addr, host.port, &host.user, host.proxy_id)
                    && let Some(files) = s.files.clone()
                {
                    before = Some((files, s.tab));
                }
            }
            keep
        });
        let is_sftp = host.protocol == Protocol::Sftp;
        let is_telnet = host.protocol == Protocol::Telnet;
        let is_serial = host.protocol == Protocol::Serial;
        let is_ssh_like = matches!(host.protocol, Protocol::Ssh | Protocol::Sftp);
        let (files, tab) = if is_ssh_like {
            let (f, t) = before.unwrap_or_else(|| {
                let name = host.name.clone().into();
                let server = (host.addr.clone(), host.port, host.user.clone(), host.proxy_id);
                let left = self.leftovers.entry(server).or_default().clone();
                let initial = if is_sftp { Tab::Files } else { Tab::Terminal };
                (cx.new(|cx| Files::new(name, left, window, cx)), initial)
            });
            let t = if is_sftp { Tab::Files } else { t };
            f.update(cx, |files, _| files.title = host.name.clone().into());
            (Some(f), t)
        } else {
            (None, Tab::Terminal)
        };
        let _wishes = files.as_ref().map(|files| {
            // 有同名文件要问时，弹窗画在整个窗口上。
            cx.observe(files, |_, _, cx| cx.notify()).detach();
            cx.subscribe_in(files, window, |this, files, wish, window, cx| {
                this.grant(files, wish, window, cx)
            })
        });
        let monitor = (host.protocol == Protocol::Ssh).then(|| {
            let monitor = cx.new(|_| Monitor::new());
            // 读不到时的说明画在会话页上。
            cx.observe(&monitor, |_, _, cx| cx.notify()).detach();
            monitor
        });
        let id = self.next_id;
        self.next_id += 1;

        let (commands, commands_rx) = tokio::sync::mpsc::unbounded_channel();
        let (events, mut events_rx) = ui_mpsc::unbounded();
        let size = TermSize { cols: 80, rows: 24 };
        let shared = Arc::new(Shared::new(size, commands.clone(), events.clone()));
        let view = cx.new(|cx| TerminalView::new(shared.clone(), commands.clone(), cx));
        let _view_sel = cx.subscribe(&view, move |this, _, _: &crate::term_view::SelectionChanged, cx| {
            if this.session(id).is_some_and(|s| s.ai.open && s.ai.include_context) {
                cx.notify();
            }
        });
        let _view_input = cx.subscribe_in(&view, window, move |this, _, input: &crate::term_view::UserInput, window, cx| {
            this.on_terminal_user_input(id, input, window, cx);
        });
        let _view_menu = cx.subscribe_in(
            &view,
            window,
            move |this, _, req: &crate::term_view::ContextMenuRequested, window, cx| {
                this.open_menu(
                    Owner::Terminal {
                        session: id,
                        url: req.url.clone(),
                    },
                    At::Pointer(req.position),
                    window,
                    cx,
                );
            },
        );

        let proxy_cfg = (!is_serial)
            .then(|| host.proxy_id.and_then(|pid| self.hosts.proxy(pid).cloned()))
            .flatten();
        let known = self.known.clone();
        let connect_host = host.clone();
        let screen = view.downgrade();
        let redraw = shared.clone();
        let _events = cx.spawn_in(window, async move |this, cx| {
            if is_serial {
                let cfg = connect_host.serial.clone().unwrap_or_default();
                crate::serial::connect(connect_host.addr.clone(), cfg, shared, commands_rx, events);
            } else {
                let proxy = match cx
                    .background_executor()
                    .spawn(async move { resolve_proxy_target(proxy_cfg) })
                    .await
                {
                    Ok(proxy) => proxy,
                    Err(why) => {
                        let _ = this.update_in(cx, |this, window, cx| {
                            this.on_event(id, Event::Failed(why), window, cx);
                        });
                        return;
                    }
                };
                if is_telnet {
                    crate::telnet::connect(
                        crate::telnet::TelnetTarget {
                            addr: connect_host.addr.clone(),
                            port: connect_host.port,
                            proxy,
                        },
                        shared,
                        commands_rx,
                        events,
                    );
                } else {
                    let tgt = target(&connect_host, proxy);
                    if is_sftp {
                        ssh::connect_sftp(tgt, login, known, commands_rx, events);
                    } else {
                        ssh::connect(tgt, login, known, shared, commands_rx, events);
                    }
                }
            }
            while let Some(event) = events_rx.next().await {
                if matches!(event, Event::Wakeup) {
                    redraw.woken();
                    if let Some(clip) = redraw.take_osc52()
                        && crate::term::osc52_enabled()
                    {
                        let _ = cx.update(|_, cx| {
                            cx.write_to_clipboard(gpui::ClipboardItem::new_string(clip));
                        });
                    }
                    if screen.update(cx, |_, cx| cx.notify()).is_err() {
                        break;
                    }
                    // 猛刷屏时最多一秒叫 120 次，留出时间给键盘鼠标。
                    cx.background_executor().timer(Duration::from_millis(8)).await;
                    continue;
                }
                let alive = this.update_in(cx, |this, window, cx| {
                    this.on_event(id, event, window, cx);
                });
                if alive.is_err() {
                    break;
                }
            }
        });

        let include_ctx = self.settings.ai.include_context;
        self.sessions.push(Session {
            id,
            kind: SessionKind::Ssh(host),
            status: Status::Connecting,
            link: None,
            pending_key: None,
            keep,
            commands,
            view,
            find: None,
            tab,
            files,
            monitor,
            ai: AiPane::new(include_ctx),
            _view_sel,
            _view_input,
            _view_menu,
            _wishes,
            _events,
        });
        self.show(Some(id), window, cx);
    }

    fn on_event(&mut self, id: usize, event: Event, window: &mut Window, cx: &mut Context<Self>) {
        let front = self.active == Some(id) && !self.has_modal();
        let Some(session) = self.session_mut(id) else {
            return;
        };
        match event {
            Event::ConfirmKey(pending) => session.pending_key = Some(pending),
            Event::LocalStarted(shell) => {
                session.status = Status::Connected;
                if let SessionKind::Local { shell: slot } = &mut session.kind {
                    *slot = shell;
                }
                if front {
                    self.show(Some(id), window, cx);
                }
            }
            Event::StreamConnected => {
                session.status = Status::Connected;
                let host_id = session.host().map(|h| h.id);
                if let Some(hid) = host_id
                    && self.broken.is_none()
                {
                    let now = SystemTime::now().duration_since(UNIX_EPOCH);
                    let _ = self.hosts.touch(hid, now.map_or(0, |now| now.as_secs()));
                }
                if front {
                    self.show(Some(id), window, cx);
                }
            }
            Event::Connected(link) => {
                session.status = Status::Connected;
                session.link = Some(link.clone());
                let tab = session.tab;
                let files = session.files.clone();
                let monitor = session.monitor.clone();
                let ssh_host = session.host().cloned();
                if let Some(ref host) = ssh_host {
                    let slot = Slot::of(host);
                    if let Some(secret) = session.keep.take() {
                        self.keep(slot, secret, window, cx);
                    }
                    if self.broken.is_none() {
                        let now = SystemTime::now().duration_since(UNIX_EPOCH);
                        // “最近连接”没记上不值得打断用户。
                        let _ = self.hosts.touch(host.id, now.map_or(0, |now| now.as_secs()));
                    }
                }
                if let Some(monitor) = monitor {
                    monitor.update(cx, |monitor, cx| {
                        monitor.connected(link.clone());
                        if tab == Tab::Monitor {
                            monitor.shown(cx);
                        }
                    });
                }
                if let Some(files) = files {
                    files.update(cx, |files, cx| {
                        files.connected(link, cx);
                        if tab == Tab::Files {
                            files.shown(window, cx);
                        }
                    });
                }
                if front {
                    self.show(Some(id), window, cx);
                }
            }
            Event::Closed => {
                session.status = Status::Closed;
                session.let_go(cx);
            }
            Event::Failed(why) => {
                let ask = front && matches!(why, Failure::Passphrase { .. });
                let host = session.host().cloned();
                session.pending_key = None;
                session.keep = None;
                session.status = Status::Failed(why);
                session.let_go(cx);
                if ask && let Some(host) = host {
                    self.ask_secret(host, window, cx);
                }
            }
            Event::Wakeup => {}
        }
        if self.prune_broadcast_targets(cx) {
            self.refresh_broadcast_placeholder(window, cx);
        }
        cx.notify();
    }

    pub(super) fn answer_key(&mut self, id: usize, trust: bool, cx: &mut Context<Self>) {
        if let Some(pending) = self.session_mut(id).and_then(|s| s.pending_key.take()) {
            let _ = pending.reply.send(trust);
        }
        cx.notify();
    }

    pub(super) fn warn(
        &self,
        what: impl Into<SharedString>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let note = Notification::new().message(what).with_type(NotificationType::Warning);
        window.push_notification(note, cx);
    }

    /// 存进系统钥匙串（登录成功后调用）。存不进去要说一声，不影响这次连接。
    pub(super) fn keep(&self, slot: Slot, secret: String, window: &mut Window, cx: &mut Context<Self>) {
        self.keep_with_notice(slot, secret, copy::get().keychain_failed, window, cx);
    }

    /// 存进系统钥匙串（仅保存表单或 RDP 保存时调用）。
    pub(super) fn keep_saved(
        &self,
        slot: Slot,
        secret: String,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.keep_with_notice(slot, secret, copy::get().keychain_save_failed, window, cx);
    }

    fn keep_with_notice(
        &self,
        slot: Slot,
        secret: String,
        prefix: &'static str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let writing = crate::secret::enqueue(move || slot.write(&secret));
        cx.spawn_in(window, async move |this, cx| {
            if let Ok(Err(err)) = writing.await {
                let _ = this.update_in(cx, |this, window, cx| {
                    this.warn(format!("{prefix}\n{err}"), window, cx)
                });
            }
        })
        .detach();
    }

    /// 从钥匙串里删掉。还有别的主机用着同一个就留着。
    pub(super) fn forget(&self, slot: Slot, window: &mut Window, cx: &mut Context<Self>) {
        if self.hosts.hosts().iter().any(|host| host.remember && Slot::of(host) == slot) {
            return;
        }
        let deleting = crate::secret::enqueue(move || slot.delete());
        cx.spawn_in(window, async move |this, cx| {
            if let Ok(Err(err)) = deleting.await {
                let _ = this.update_in(cx, |this, window, cx| {
                    this.warn(
                        match i18n::live() {
                            Lang::ZhCn => format!("旧密码没能从钥匙串里删掉：{err}"),
                            Lang::En => format!("Failed to remove old password from OS keychain: {err}"),
                        },
                        window,
                        cx,
                    )
                });
            }
        })
        .detach();
    }
}

#[cfg(test)]
mod tests {
    use super::from_home;

    #[test]
    fn tilde_means_the_home_folder() {
        let home = std::env::home_dir().unwrap();
        assert_eq!(from_home("~/keys/web"), home.join("keys/web"));
        for path in ["/keys/~/web", "~other/web", "C:\\keys\\web"] {
            assert_eq!(from_home(path).to_str(), Some(path));
        }
    }
}
