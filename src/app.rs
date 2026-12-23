//! 主窗口的状态。动作在 connect（连接）和 form（填表）里，
//! 画面在 home（首页和左栏）、session（会话页）、dialogs（弹窗）里；
//! menu 是“⋯”和右键菜单，find 是终端的查找条，files 和 file_dialogs 是文件管理，
//! monitor 是监控，shortcuts 是快捷命令，动作和画面都在自己文件里。

mod connect;
mod dialogs;
mod file_dialogs;
mod files;
mod find;
mod form;
mod home;
mod menu;
mod monitor;
#[cfg(feature = "selftest")]
pub mod selftest;
mod session;
mod shortcuts;

use crate::{
    ssh::{self, Command, Event, Failure, PendingKey, Target},
    store::{self, DEFAULT_GROUP, Host, HostStore, KnownHosts, Settings, ShortcutStore},
    term::{Shared, TermSize},
    term_view::{FontSize, TerminalView},
    ui::*,
};
use connect::AskSecret;
use file_dialogs::FileDialog;
use files::{Files, Leftovers};
use find::FindBar;
use form::{AskGroup, Form};
use futures::{StreamExt as _, channel::mpsc as ui_mpsc};
use menu::{At, Doomed, OpenMenu, Owner};
use monitor::Monitor;
use shortcuts::AskShortcut;
use gpui::{
    App, Context, DismissEvent, Entity, FocusHandle, Focusable as _, KeyBinding, SharedString,
    Subscription, Task, Window, actions, div, prelude::*, px, rgb,
};
use gpui_component::input::{InputEvent, InputState};
use std::{collections::{HashMap, HashSet}, sync::Arc, time::Duration};
use tokio::sync::mpsc::UnboundedSender;

actions!(
    app,
    [FocusSearch, NewConnection, CloseDialog, Find, CloseFind, ZoomIn, ZoomOut, ZoomReset, PickAll]
);

pub fn init(cx: &mut App) {
    #[cfg(target_os = "macos")]
    cx.bind_keys([
        KeyBinding::new("cmd-k", FocusSearch, Some("SshTool")),
        KeyBinding::new("cmd-t", NewConnection, Some("SshTool")),
        KeyBinding::new("cmd-f", Find, Some("SshTool")),
        KeyBinding::new("cmd-=", ZoomIn, Some("SshTool")),
        KeyBinding::new("cmd-+", ZoomIn, Some("SshTool")),
        KeyBinding::new("cmd--", ZoomOut, Some("SshTool")),
        KeyBinding::new("cmd-0", ZoomReset, Some("SshTool")),
        KeyBinding::new("cmd-a", PickAll, Some("SshFiles")),
    ]);
    #[cfg(not(target_os = "macos"))]
    cx.bind_keys([
        KeyBinding::new("ctrl-shift-k", FocusSearch, Some("SshTool")),
        KeyBinding::new("ctrl-shift-t", NewConnection, Some("SshTool")),
        KeyBinding::new("ctrl-shift-f", Find, Some("SshTool")),
        KeyBinding::new("ctrl-=", ZoomIn, Some("SshTool")),
        KeyBinding::new("ctrl-+", ZoomIn, Some("SshTool")),
        KeyBinding::new("ctrl--", ZoomOut, Some("SshTool")),
        KeyBinding::new("ctrl-0", ZoomReset, Some("SshTool")),
        KeyBinding::new("ctrl-a", PickAll, Some("SshFiles")),
    ]);
    cx.bind_keys([
        KeyBinding::new("escape", CloseDialog, Some("SshDialog")),
        KeyBinding::new("escape", CloseFind, Some("SshFind")),
    ]);
}

enum Status {
    Connecting,
    Connected,
    Closed,
    Failed(Failure),
}

/// 会话页上面的几个页签。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Tab {
    Terminal,
    Files,
    Monitor,
}

struct Session {
    id: usize,
    host: Host,
    status: Status,
    pending_key: Option<PendingKey>,
    /// 登录成功后要存进钥匙串的密码。
    keep: Option<String>,
    commands: UnboundedSender<Command>,
    view: Entity<TerminalView>,
    find: Option<FindBar>,
    tab: Tab,
    files: Entity<Files>,
    monitor: Entity<Monitor>,
    _wishes: Subscription,
    _events: Task<()>,
}

impl Session {
    /// 断开了：文件和监控都放手，连接才真的关掉。
    fn let_go(&self, cx: &mut App) {
        self.files.update(cx, |files, cx| files.disconnected(cx));
        self.monitor.update(cx, |monitor, _| monitor.disconnected());
    }
}

impl Drop for Session {
    fn drop(&mut self) {
        let _ = self.commands.send(Command::Close);
    }
}

enum Dialog {
    Form(Form),
    Secret(AskSecret),
    Group(AskGroup),
    Delete(Doomed),
    File(FileDialog),
    Shortcut(AskShortcut),
    /// 关这个标签，可是还有东西在传。
    Close(usize),
}

/// 首页列表里看哪些主机。
#[derive(Clone, Debug, PartialEq, Eq)]
enum Filter {
    All,
    Group(String),
    Recent,
}

pub struct AppView {
    focus: FocusHandle,
    hosts: HostStore,
    known: KnownHosts,
    shortcuts: ShortcutStore,
    /// 每台服务器上没来得及收拾的，按地址、端口、用户名分开。
    leftovers: HashMap<(String, u16, String), Leftovers>,
    /// 启动时读不出主机列表的原因。这时不允许保存，免得盖掉原文件。
    broken: Option<SharedString>,
    sessions: Vec<Session>,
    /// 正在看的会话编号，None 就是首页。
    active: Option<usize>,
    next_id: usize,
    filter: Filter,
    settings: Settings,
    search: Entity<InputState>,
    sidebar: bool,
    /// 左栏的“我的分组”有没有收起来，和里面哪些分组展开了。
    groups_folded: bool,
    unfolded: HashSet<String>,
    dialog: Option<Dialog>,
    /// 弹窗里没有输入框时，焦点放在弹窗本身上，按 Esc 才关得掉。
    dialog_focus: FocusHandle,
    menu: Option<OpenMenu>,
    /// 正在等系统钥匙串给密码。
    unlocking: Option<Task<()>>,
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
        let settings = Settings::open(&dir);
        cx.set_global(settings.font_size.map_or_else(FontSize::default, FontSize::clamped));
        let focus = cx.focus_handle();
        window.focus(&focus, cx);
        Self {
            focus,
            hosts,
            known: KnownHosts::open(&dir),
            shortcuts: ShortcutStore::open(&dir),
            leftovers: HashMap::new(),
            broken,
            sessions: Vec::new(),
            active: None,
            next_id: 0,
            filter: Filter::All,
            settings,
            search,
            sidebar: true,
            groups_folded: false,
            unfolded: HashSet::new(),
            dialog: None,
            dialog_focus: cx.focus_handle(),
            menu: None,
            unlocking: None,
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
            .any(|s| s.host.id == host.id && matches!(s.status, Status::Connected))
    }

    fn show(&mut self, id: Option<usize>, window: &mut Window, cx: &mut Context<Self>) {
        self.active = id;
        match id.and_then(|id| self.session(id)) {
            Some(session) => {
                let to = match session.tab {
                    Tab::Terminal => session.view.focus_handle(cx),
                    Tab::Files => session.files.read(cx).focus_handle(),
                    // 监控页没有要打字的地方。
                    Tab::Monitor => self.focus.clone(),
                };
                window.focus(&to, cx);
            }
            None => window.focus(&self.focus, cx),
        }
        cx.notify();
    }

    /// 在终端、文件管理和监控之间切换。
    fn switch(&mut self, id: usize, tab: Tab, window: &mut Window, cx: &mut Context<Self>) {
        let Some(session) = self.session_mut(id) else {
            return;
        };
        session.tab = tab;
        match tab {
            Tab::Terminal => {}
            Tab::Files => session.files.clone().update(cx, |files, cx| files.shown(window, cx)),
            Tab::Monitor => session.monitor.clone().update(cx, |monitor, cx| monitor.shown(cx)),
        }
        self.show(Some(id), window, cx);
    }

    /// 首页的“文件管理”：去最近打开的那个连着的会话。
    fn open_files(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let on = |s: &&Session| matches!(s.status, Status::Connected);
        match self.sessions.iter().rfind(on).map(|s| s.id) {
            Some(id) => self.switch(id, Tab::Files, window, cx),
            None => self.warn(crate::copy::FILES_NEED_HOST, window, cx),
        }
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

    fn close_dialog(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        // 测试连接正停在核对指纹：先只关那一层，填好的表留着。
        if let Some(Dialog::Form(form)) = &self.dialog
            && form.test.as_ref().is_some_and(|test| test.pending_key.is_some())
        {
            return self.answer_test_key(false, cx);
        }
        self.dialog = None;
        self.show(self.active, window, cx);
    }

    /// 调终端字号，所有终端一起变，下次打开还是这个。
    fn zoom(&mut self, step: i8, window: &mut Window, cx: &mut Context<Self>) {
        let now = cx.global::<FontSize>().0;
        let next = match step {
            0 => FontSize::default(),
            step => FontSize::clamped(now.saturating_add_signed(step)),
        };
        if next.0 == now {
            return;
        }
        cx.set_global(next);
        self.settings.font_size = Some(next.0);
        if let Err(err) = self.settings.save(&store::data_dir()) {
            self.warn(format!("字号没存下来：{err}"), window, cx);
        }
        window.refresh();
    }

    fn filter(&mut self, filter: Filter, window: &mut Window, cx: &mut Context<Self>) {
        self.filter = filter;
        self.show(None, window, cx);
    }

    /// 点了标签上的叉：还有东西在传就先问一句。
    fn ask_close(&mut self, id: usize, window: &mut Window, cx: &mut Context<Self>) {
        let Some(session) = self.session(id) else {
            return;
        };
        if session.files.read(cx).unfinished() == 0 {
            return self.close_session(id, window, cx);
        }
        self.dialog = Some(Dialog::Close(id));
        window.focus(&self.dialog_focus, cx);
        cx.notify();
    }

    fn close_anyway(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(Dialog::Close(id)) = self.dialog.take() {
            self.show(self.active, window, cx);
            self.close_session(id, window, cx);
        }
    }

    fn close_session(&mut self, id: usize, window: &mut Window, cx: &mut Context<Self>) {
        let Some(index) = self.sessions.iter().position(|s| s.id == id) else {
            return;
        };
        // 正在传的马上停下，半截文件在后台删掉，不等别处松手。
        self.sessions.remove(index).let_go(cx);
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
                                        this.ask_close(id, window, cx);
                                    })),
                            )
                            .on_click(cx.listener(move |this, _, window, cx| {
                                this.show(Some(id), window, cx)
                            }))
                    }))
                    .child(
                        row().flex_none().h(px(42.)).child(
                            clickable(icon_button("add-tab", "plus", 17.)).on_click(
                                cx.listener(|this, _, window, cx| this.open_form(None, window, cx)),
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
                            .on_click(cx.listener(|this, _, window, cx| this.open_form(None, window, cx))),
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
            // 弹窗开着时这几个快捷键不管用，免得填到一半的表没了。
            .on_action(cx.listener(|this, _: &FocusSearch, window, cx| {
                if this.dialog.is_some() {
                    return;
                }
                this.sidebar = true;
                this.search.update(cx, |input, cx| input.focus(window, cx));
                cx.notify();
            }))
            .on_action(cx.listener(|this, _: &NewConnection, window, cx| {
                if this.dialog.is_none() {
                    this.open_form(None, window, cx);
                }
            }))
            .on_action(cx.listener(|this, _: &Find, window, cx| this.open_find(window, cx)))
            .on_action(cx.listener(|this, _: &ZoomIn, window, cx| this.zoom(1, window, cx)))
            .on_action(cx.listener(|this, _: &ZoomOut, window, cx| this.zoom(-1, window, cx)))
            .on_action(cx.listener(|this, _: &ZoomReset, window, cx| this.zoom(0, window, cx)))
            .when(self.sidebar, |this| this.child(self.sidebar(cx)))
            .child(
                col()
                    .flex_1()
                    .min_w_0()
                    .h_full()
                    .child(self.top_bar(cx))
                    .child(page),
            )
            .children(self.question_dialog(cx))
            .children(self.render_dialog(cx))
            .children(self.render_menu())
    }
}
