//! 主窗口的状态和动作。画面分在 home（首页和左栏）、session（会话页）、dialogs（弹窗）里。

mod dialogs;
mod home;
#[cfg(feature = "selftest")]
pub mod selftest;
mod session;

use crate::{
    ssh::{self, Command, Event, Failure, Target},
    store::{self, Host, HostStore, KnownHosts},
    term::{Shared, TermSize},
    term_view::TerminalView,
    ui::*,
};
use futures::{StreamExt as _, channel::{mpsc as ui_mpsc, oneshot}};
use gpui::{
    App, Context, Entity, FocusHandle, Focusable as _, KeyBinding, SharedString, Subscription,
    Task, Window, actions, div, prelude::*, px, rgb,
};
use gpui_component::input::{InputEvent, InputState};
use std::{sync::Arc, time::Duration};
use tokio::sync::mpsc::UnboundedSender;

const DEFAULT_GROUP: &str = "默认分组";

actions!(app, [FocusSearch, NewConnection, CloseDialog]);

pub fn init(cx: &mut App) {
    #[cfg(target_os = "macos")]
    cx.bind_keys([
        KeyBinding::new("cmd-k", FocusSearch, Some("SshTool")),
        KeyBinding::new("cmd-t", NewConnection, Some("SshTool")),
    ]);
    #[cfg(not(target_os = "macos"))]
    cx.bind_keys([
        KeyBinding::new("ctrl-shift-k", FocusSearch, Some("SshTool")),
        KeyBinding::new("ctrl-shift-t", NewConnection, Some("SshTool")),
    ]);
    cx.bind_keys([KeyBinding::new("escape", CloseDialog, Some("SshDialog"))]);
}

enum Status {
    Connecting,
    Connected,
    Closed,
    Failed(Failure),
}

/// 等用户核对的服务器指纹。
struct PendingKey {
    algorithm: String,
    fingerprint: String,
    reply: oneshot::Sender<bool>,
}

struct Session {
    id: usize,
    host: Host,
    status: Status,
    pending_key: Option<PendingKey>,
    commands: UnboundedSender<Command>,
    view: Entity<TerminalView>,
    _events: Task<()>,
}

impl Drop for Session {
    fn drop(&mut self) {
        let _ = self.commands.send(Command::Close);
    }
}

/// 新建连接弹窗。
struct Form {
    name: Entity<InputState>,
    addr: Entity<InputState>,
    port: Entity<InputState>,
    group: Entity<InputState>,
    user: Entity<InputState>,
    password: Entity<InputState>,
    error: Option<SharedString>,
    _enter: Vec<Subscription>,
}

/// 连接已保存的主机前，问一次密码。
struct AskPassword {
    host: Host,
    password: Entity<InputState>,
    error: Option<SharedString>,
    _enter: Subscription,
}

enum Dialog {
    New(Form),
    Password(AskPassword),
}

pub struct AppView {
    focus: FocusHandle,
    hosts: HostStore,
    known: KnownHosts,
    /// 启动时读不出主机列表的原因。这时不允许保存，免得盖掉原文件。
    broken: Option<SharedString>,
    sessions: Vec<Session>,
    /// 正在看的会话编号，None 就是首页。
    active: Option<usize>,
    next_id: usize,
    recent: Vec<Host>,
    search: Entity<InputState>,
    sidebar: bool,
    dialog: Option<Dialog>,
    _search: Subscription,
}

impl AppView {
    pub fn new(window: &mut Window, cx: &mut Context<Self>) -> Self {
        let dir = store::data_dir();
        let (hosts, broken) = match HostStore::open(&dir) {
            Ok(hosts) => (hosts, None),
            Err(err) => (HostStore::empty(&dir), Some(format!("{err:#}").into())),
        };
        let search = cx.new(|cx| InputState::new(window, cx).placeholder("搜索主机"));
        let _search = cx.subscribe(&search, |_, _, event: &InputEvent, cx| {
            if matches!(event, InputEvent::Change) {
                cx.notify();
            }
        });
        let focus = cx.focus_handle();
        window.focus(&focus, cx);
        Self {
            focus,
            hosts,
            known: KnownHosts::open(&dir),
            broken,
            sessions: Vec::new(),
            active: None,
            next_id: 0,
            recent: Vec::new(),
            search,
            sidebar: true,
            dialog: None,
            _search,
        }
    }

    fn session(&self, id: usize) -> Option<&Session> {
        self.sessions.iter().find(|s| s.id == id)
    }

    fn session_mut(&mut self, id: usize) -> Option<&mut Session> {
        self.sessions.iter_mut().find(|s| s.id == id)
    }

    fn online(&self) -> usize {
        let on = |s: &&Session| matches!(s.status, Status::Connected);
        self.sessions.iter().filter(on).count()
    }

    fn is_online(&self, host: &Host) -> bool {
        self.sessions
            .iter()
            .any(|s| s.host == *host && matches!(s.status, Status::Connected))
    }

    fn show(&mut self, id: Option<usize>, window: &mut Window, cx: &mut Context<Self>) {
        self.active = id;
        match id.and_then(|id| self.session(id)) {
            Some(session) => window.focus(&session.view.focus_handle(cx), cx),
            None => window.focus(&self.focus, cx),
        }
        cx.notify();
    }

    fn input(
        text: &'static str,
        value: &str,
        secret: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Entity<InputState> {
        let value = SharedString::from(value.to_string());
        cx.new(|cx| {
            InputState::new(window, cx)
                .placeholder(text)
                .default_value(value)
                .masked(secret)
        })
    }

    fn open_form(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let form = Form {
            name: Self::input("给它起个名字", "", false, window, cx),
            addr: Self::input("IP 或域名，比如 example.com", "", false, window, cx),
            port: Self::input("22", "22", false, window, cx),
            group: Self::input(DEFAULT_GROUP, DEFAULT_GROUP, false, window, cx),
            user: Self::input("登录用的用户名", "", false, window, cx),
            password: Self::input("登录密码", "", true, window, cx),
            error: None,
            _enter: Vec::new(),
        };
        let enter = [&form.name, &form.addr, &form.port, &form.group, &form.user, &form.password]
            .map(|input| {
                cx.subscribe_in(input, window, |this, _, event: &InputEvent, window, cx| {
                    if matches!(event, InputEvent::PressEnter { .. }) {
                        this.submit_form(true, window, cx);
                    }
                })
            });
        form.name.update(cx, |input, cx| input.focus(window, cx));
        self.dialog = Some(Dialog::New(Form {
            _enter: enter.into(),
            ..form
        }));
        cx.notify();
    }

    fn submit_form(&mut self, connect: bool, window: &mut Window, cx: &mut Context<Self>) {
        let Some(Dialog::New(form)) = &self.dialog else {
            return;
        };
        let read = |input: &Entity<InputState>| input.read(cx).value().trim().to_string();
        let addr = read(&form.addr);
        let user = read(&form.user);
        let password = form.password.read(cx).value().to_string();
        let port = read(&form.port).parse::<u16>().ok().filter(|port| *port > 0);
        let or = |text: String, other: &str| if text.is_empty() { other.to_string() } else { text };
        let name = or(read(&form.name), &addr);
        let group = or(read(&form.group), DEFAULT_GROUP);

        let problem = if addr.is_empty() || addr.contains(char::is_whitespace) {
            Some("服务器地址没填对".to_string())
        } else if port.is_none() {
            Some("端口要填 1 到 65535 的数字".to_string())
        } else if user.is_empty() {
            Some("用户名没填".to_string())
        } else if connect && password.is_empty() {
            Some("密码没填".to_string())
        } else {
            self.broken.as_ref().map(|why| format!("现在不能保存：{why}"))
        };
        let host = Host { name, addr, port: port.unwrap_or(22), user, group };
        let problem = problem.or_else(|| {
            if self.hosts.hosts.contains(&host) {
                return None;
            }
            self.hosts.add(host.clone()).err().map(|err| format!("没存下来：{err}"))
        });
        if let Some(problem) = problem {
            if let Some(Dialog::New(form)) = &mut self.dialog {
                form.error = Some(problem.into());
            }
            cx.notify();
            return;
        }
        self.dialog = None;
        if connect {
            self.connect(host, password, window, cx);
        } else {
            window.focus(&self.focus, cx);
        }
        cx.notify();
    }

    fn ask_password(&mut self, host: Host, window: &mut Window, cx: &mut Context<Self>) {
        let password = Self::input("登录密码", "", true, window, cx);
        password.update(cx, |input, cx| input.focus(window, cx));
        let _enter = cx.subscribe_in(&password, window, |this, _, event: &InputEvent, window, cx| {
            if matches!(event, InputEvent::PressEnter { .. }) {
                this.submit_password(window, cx);
            }
        });
        self.dialog = Some(Dialog::Password(AskPassword {
            host,
            password,
            error: None,
            _enter,
        }));
        cx.notify();
    }

    fn submit_password(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(Dialog::Password(ask)) = &mut self.dialog else {
            return;
        };
        let password = ask.password.read(cx).value().to_string();
        if password.is_empty() {
            ask.error = Some("密码没填".into());
            cx.notify();
            return;
        }
        let host = ask.host.clone();
        self.dialog = None;
        self.connect(host, password, window, cx);
    }

    fn close_dialog(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.dialog = None;
        self.show(self.active, window, cx);
    }

    fn connect(&mut self, host: Host, password: String, window: &mut Window, cx: &mut Context<Self>) {
        // 同一台上次失败或断开的标签直接换掉，不越攒越多。
        self.sessions.retain(|s| {
            s.host != host || matches!(s.status, Status::Connecting | Status::Connected)
        });
        let id = self.next_id;
        self.next_id += 1;

        let (commands, commands_rx) = tokio::sync::mpsc::unbounded_channel();
        let (events, mut events_rx) = ui_mpsc::unbounded();
        let size = TermSize { cols: 80, rows: 24 };
        let shared = Arc::new(Shared::new(size, commands.clone(), events.clone()));
        let view = cx.new(|cx| TerminalView::new(shared.clone(), commands.clone(), cx));

        let screen = view.downgrade();
        let redraw = shared.clone();
        let _events = cx.spawn_in(window, async move |this, cx| {
            while let Some(event) = events_rx.next().await {
                if matches!(event, Event::Wakeup) {
                    redraw.woken();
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

        let target = Target {
            addr: host.addr.clone(),
            port: host.port,
            user: host.user.clone(),
        };
        ssh::connect(target, password, self.known.clone(), shared, commands_rx, events);
        self.sessions.push(Session {
            id,
            host,
            status: Status::Connecting,
            pending_key: None,
            commands,
            view,
            _events,
        });
        self.show(Some(id), window, cx);
    }

    fn on_event(&mut self, id: usize, event: Event, window: &mut Window, cx: &mut Context<Self>) {
        let Some(session) = self.session_mut(id) else {
            return;
        };
        match event {
            Event::ConfirmKey { algorithm, fingerprint, reply } => {
                session.pending_key = Some(PendingKey { algorithm, fingerprint, reply });
            }
            Event::Connected => {
                session.status = Status::Connected;
                let host = session.host.clone();
                self.recent.retain(|h| *h != host);
                self.recent.insert(0, host);
                if self.active == Some(id) && self.dialog.is_none() {
                    self.show(Some(id), window, cx);
                }
            }
            Event::Closed => session.status = Status::Closed,
            Event::Failed(why) => {
                session.pending_key = None;
                session.status = Status::Failed(why);
            }
            Event::Wakeup => {}
        }
        cx.notify();
    }

    fn answer_key(&mut self, id: usize, trust: bool, cx: &mut Context<Self>) {
        if let Some(pending) = self.session_mut(id).and_then(|s| s.pending_key.take()) {
            let _ = pending.reply.send(trust);
        }
        cx.notify();
    }

    fn close_session(&mut self, id: usize, window: &mut Window, cx: &mut Context<Self>) {
        let Some(index) = self.sessions.iter().position(|s| s.id == id) else {
            return;
        };
        self.sessions.remove(index);
        if self.active == Some(id) {
            let next = self.sessions.get(index).or(self.sessions.last()).map(|s| s.id);
            self.show(next, window, cx);
        }
        cx.notify();
    }

    fn top_bar(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let tab = |id: SharedString, active: bool| {
            row()
                .id(id)
                .flex_none()
                .h(px(42.))
                .px(px(18.))
                .gap(px(8.))
                .rounded_t(px(10.))
                .cursor_pointer()
                .map(|this| {
                    if active {
                        this.bg(rgb(0xffffff)).shadow(shadow(0x2b519614, 0., 6.))
                    } else {
                        this.hover(|style| style.bg(rgb(TILE)))
                    }
                })
        };
        let home = self.active.is_none();
        let tone = |active: bool| if active { PRIMARY } else { TEXT };
        row()
            .flex_none()
            .h(px(50.))
            .items_end()
            .pl(px(10.))
            .pr(px(12.))
            .gap(px(4.))
            .bg(rgb(PAGE))
            .when(!self.sidebar, |this| {
                // 左栏收起后，给 Mac 的红黄绿按钮让位。
                this.when(cfg!(target_os = "macos"), |this| this.pl(px(76.))).child(
                    row().h(px(42.)).child(
                        clickable(icon_button("show-sidebar", "panel-left", 17.)).on_click(
                            cx.listener(|this, _, _, cx| {
                                this.sidebar = true;
                                cx.notify();
                            }),
                        ),
                    ),
                )
            })
            .child(
                row()
                    .id("tabs")
                    .min_w_0()
                    .flex_1()
                    .items_end()
                    .gap(px(4.))
                    .overflow_x_scroll()
                    .child(
                        tab("home-tab".into(), home)
                            .child(icon("house", 16., tone(home)))
                            .child(text("首页", 13., tone(home)))
                            .on_click(cx.listener(|this, _, window, cx| this.show(None, window, cx))),
                    )
                    .children(self.sessions.iter().map(|session| {
                        let id = session.id;
                        let active = self.active == Some(id);
                        tab(format!("tab-{id}").into(), active)
                            .child(div().size(px(8.)).rounded_full().bg(rgb(match session.status {
                                Status::Connected => GREEN,
                                Status::Connecting => 0xe0a020,
                                Status::Closed => 0xa9b4c8,
                                Status::Failed(_) => RED,
                            })))
                            .child(text(session.host.name.clone(), 13., tone(active)))
                            .child(
                                row()
                                    .id(("close-tab", id))
                                    .justify_center()
                                    .size(px(18.))
                                    .rounded(px(5.))
                                    .hover(|style| style.bg(rgb(0xdde7f8)))
                                    .child(icon("x", 13., TEXT_3))
                                    .on_click(cx.listener(move |this, _, window, cx| {
                                        cx.stop_propagation();
                                        this.close_session(id, window, cx);
                                    })),
                            )
                            .on_click(cx.listener(move |this, _, window, cx| {
                                this.show(Some(id), window, cx)
                            }))
                    }))
                    .child(
                        row().flex_none().h(px(42.)).child(
                            clickable(icon_button("add-tab", "plus", 17.)).on_click(
                                cx.listener(|this, _, window, cx| this.open_form(window, cx)),
                            ),
                        ),
                    ),
            )
            .child(
                row()
                    .flex_none()
                    .h(px(42.))
                    .gap(px(8.))
                    .child(
                        clickable(row().id("quick-connect").gap(px(5.)).h(px(28.)).px(px(8.)).rounded(px(7.)))
                            .child(icon("zap", 16., PRIMARY))
                            .child(text("快速连接", 12.5, TEXT))
                            .on_click(cx.listener(|this, _, window, cx| this.open_form(window, cx))),
                    )
                    .child(home::soon(icon_button("palette", "palette", 17.)))
                    .child(home::soon(icon_button("settings", "settings", 17.)))
                    .child(home::soon(
                        row()
                            .id("account")
                            .gap(px(5.))
                            .h(px(28.))
                            .px(px(8.))
                            .child(icon("user", 16., TEXT_2))
                            .child(text("个人中心", 12.5, TEXT)),
                    )),
            )
    }
}

impl Render for AppView {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let page = match self.active.and_then(|id| self.session(id)) {
            Some(session) => self.session_page(session, cx).into_any_element(),
            None => self.home_page(cx).into_any_element(),
        };
        let family = if cfg!(target_os = "macos") {
            ".SystemUIFont"
        } else {
            "Microsoft YaHei UI"
        };
        div()
            .key_context("SshTool")
            .track_focus(&self.focus)
            .relative()
            .flex()
            .size_full()
            .font_family(family)
            .text_color(rgb(TEXT))
            .bg(rgb(PAGE))
            .on_action(cx.listener(|this, _: &FocusSearch, window, cx| {
                this.sidebar = true;
                this.search.update(cx, |input, cx| input.focus(window, cx));
                cx.notify();
            }))
            .on_action(cx.listener(|this, _: &NewConnection, window, cx| {
                this.open_form(window, cx);
            }))
            .when(self.sidebar, |this| this.child(self.sidebar(cx)))
            .child(
                col()
                    .flex_1()
                    .min_w_0()
                    .h_full()
                    .child(self.top_bar(cx))
                    .child(page),
            )
            .children(self.render_dialog(cx))
    }
}
