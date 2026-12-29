//! 主窗口的状态。动作在 connect（连接）和 form（填表）里，
//! 画面在 home（首页和左栏）、session（会话页）、dialogs（弹窗）里；
//! menu 是“⋯”和右键菜单，find 是终端的查找条，files 和 file_dialogs 是文件管理，
//! monitor 是监控，shortcuts 是快捷命令，settings 是偏好设置，动作和画面都在自己文件里。

mod account;
mod ai;
mod broadcast;
mod connect;
mod dialogs;
mod editor_dialog;
mod file_dialogs;
mod files;
mod find;
mod form;
mod forward;
mod groups;
mod home;
mod import;
mod menu;
mod monitor;
mod proxy;
#[cfg(feature = "selftest")]
pub mod selftest;
mod session;
mod settings;
mod shortcuts;
mod term_transfer;

use crate::{
    i18n::{self, Lang},
    secret::Slot,
    ssh::{self, Command, Event, Failure, Link, PendingKey, Target},
    store::{self, DEFAULT_GROUP, Host, HostStore, KnownHosts, Protocol, Settings, ShortcutStore},
    term::{Shared, TermSize},
    term_view::{FontSize, TerminalView},
    theme::{self, ON_PRIMARY},
    ui::*,
};
use account::{AccountModal, AccountView, SyncSession};
use ai::{AiPane, AiSettingsModal};
use broadcast::BroadcastState;
use connect::{AskSecret, AuthModalState, ReconnectState};
use editor_dialog::EditorModal;
use file_dialogs::FileDialog;
use files::{Files, Leftovers};
use find::FindBar;
use form::{AskGroup, Form};
use forward::{ForwardManager, ForwardState};
use groups::ManageGroups;
use import::ImportState;
use futures::{StreamExt as _, channel::mpsc as ui_mpsc};
use gpui::{
    App, ClickEvent, Context, DismissEvent, Entity, FocusHandle, Focusable as _, KeyBinding,
    SharedString, Subscription, Task, Window, WindowControlArea, actions, div, prelude::*, px,
    rgb,
};
use gpui_component::input::{InputEvent, InputState};
use menu::{At, Doomed, OpenMenu, Owner};
use monitor::Monitor;
use settings::{Prefs, UpdateState};
use shortcuts::AskShortcut;
use std::{
    collections::{HashMap, HashSet},
    sync::Arc,
    time::{Duration, Instant},
};
use tokio::sync::mpsc::UnboundedSender;

actions!(
    app,
    [
        Quit,
        OpenSettings,
        FocusSearch,
        NewConnection,
        CloseDialog,
        Find,
        CloseFind,
        ZoomIn,
        ZoomOut,
        ZoomReset,
        PickAll,
        ToggleBroadcast,
        CloseBroadcast
    ]
);

#[cfg(target_os = "macos")]
pub fn refresh_menus(cx: &mut App) {
    let app_name = crate::copy::app_name();
    cx.set_menus(vec![gpui::Menu {
        name: app_name.into(),
        items: vec![
            gpui::MenuItem::action(i18n::tr("偏好设置…", "Preferences…"), OpenSettings),
            gpui::MenuItem::separator(),
            gpui::MenuItem::action(
                match i18n::live() {
                    Lang::ZhCn => format!("退出 {app_name}"),
                    Lang::En => format!("Quit {app_name}"),
                },
                Quit,
            ),
        ],
        disabled: false,
    }]);
}

pub fn init(cx: &mut App) {
    #[cfg(target_os = "macos")]
    cx.bind_keys([
        KeyBinding::new("cmd-q", Quit, None),
        KeyBinding::new("cmd-,", OpenSettings, None),
        KeyBinding::new("cmd-k", FocusSearch, Some("SshTool")),
        KeyBinding::new("cmd-t", NewConnection, Some("SshTool")),
        KeyBinding::new("cmd-f", Find, Some("SshTool")),
        KeyBinding::new("cmd-=", ZoomIn, Some("SshTool")),
        KeyBinding::new("cmd-+", ZoomIn, Some("SshTool")),
        KeyBinding::new("cmd--", ZoomOut, Some("SshTool")),
        KeyBinding::new("cmd-0", ZoomReset, Some("SshTool")),
        KeyBinding::new("cmd-shift-b", ToggleBroadcast, Some("SshTool")),
        KeyBinding::new("cmd-a", PickAll, Some("SshFiles")),
    ]);
    #[cfg(not(target_os = "macos"))]
    cx.bind_keys([
        KeyBinding::new("alt-f4", Quit, None),
        KeyBinding::new("ctrl-,", OpenSettings, None),
        KeyBinding::new("ctrl-shift-k", FocusSearch, Some("SshTool")),
        KeyBinding::new("ctrl-shift-t", NewConnection, Some("SshTool")),
        KeyBinding::new("ctrl-shift-f", Find, Some("SshTool")),
        KeyBinding::new("ctrl-=", ZoomIn, Some("SshTool")),
        KeyBinding::new("ctrl-+", ZoomIn, Some("SshTool")),
        KeyBinding::new("ctrl--", ZoomOut, Some("SshTool")),
        KeyBinding::new("ctrl-0", ZoomReset, Some("SshTool")),
        KeyBinding::new("ctrl-shift-b", ToggleBroadcast, Some("SshTool")),
        KeyBinding::new("ctrl-a", PickAll, Some("SshFiles")),
    ]);
    cx.bind_keys([
        KeyBinding::new("escape", CloseDialog, Some("SshDialog")),
        KeyBinding::new("escape", CloseFind, Some("SshFind")),
        KeyBinding::new("escape", CloseBroadcast, Some("SshBroadcast")),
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

/// 会话是连远端 SSH 还是本机终端。
pub(super) enum SessionKind {
    Ssh(Host),
    Local { shell: String },
}

struct Session {
    id: usize,
    kind: SessionKind,
    status: Status,
    link: Option<Arc<Link>>,
    pending_key: Option<PendingKey>,
    pending_auth: Option<AuthModalState>,
    /// 至少成功连上过一次（用于断线后保留滚屏历史、底部重连提示条与回车原地重连）。
    ever_connected: bool,
    reconnect: Option<ReconnectState>,
    /// 登录成功后要存进钥匙串的凭据（含跳板链各跳与目标主机）。
    keep_all: Vec<(Slot, String)>,
    commands: UnboundedSender<Command>,
    view: Entity<TerminalView>,
    find: Option<FindBar>,
    tab: Tab,
    files: Option<Entity<Files>>,
    monitor: Option<Entity<Monitor>>,
    ai: AiPane,
    /// 非 OSC 7 Shell 执行 `cd` 后的延迟目录探测任务。
    cwd_probe: Option<Task<()>>,
    /// 外部文件拖入空闲终端后弹出的快捷菜单状态。
    pending_drop: Option<term_transfer::PendingTermDrop>,
    /// 从拖拽菜单选择 `trz`/`rz` 上传后暂存的本地文件（20s 有效）。
    staged_upload: Option<(Vec<std::path::PathBuf>, Instant)>,
    /// 已手动关闭的终端内联传输卡片编号。
    transfer_card_dismissed_id: u64,
    /// 当前会话正在执行的终端内联传输 UI 收尾任务。
    transfer_task: Option<Task<()>>,
    _view_sel: Subscription,
    _view_input: Subscription,
    _view_menu: Subscription,
    _wishes: Option<Subscription>,
    _events: Task<()>,
}

impl Session {
    fn is_local(&self) -> bool {
        matches!(self.kind, SessionKind::Local { .. })
    }

    fn is_sftp(&self) -> bool {
        self.host().is_some_and(|h| h.protocol == Protocol::Sftp)
    }

    fn is_telnet(&self) -> bool {
        self.host().is_some_and(|h| h.protocol == Protocol::Telnet)
    }

    fn is_serial(&self) -> bool {
        self.host().is_some_and(|h| h.protocol == Protocol::Serial)
    }

    fn supports_files(&self) -> bool {
        self.host()
            .is_some_and(|h| matches!(h.protocol, Protocol::Ssh | Protocol::Sftp))
    }

    fn supports_monitor(&self) -> bool {
        self.host().is_some_and(|h| h.protocol == Protocol::Ssh)
    }

    fn supports_forwards(&self) -> bool {
        self.host().is_some_and(|h| h.protocol == Protocol::Ssh)
    }

    fn host(&self) -> Option<&Host> {
        match &self.kind {
            SessionKind::Ssh(host) => Some(host),
            SessionKind::Local { .. } => None,
        }
    }

    fn title(&self) -> &str {
        match &self.kind {
            SessionKind::Ssh(host) => &host.name,
            SessionKind::Local { .. } => crate::copy::get().local_title,
        }
    }

    fn subtitle(&self) -> String {
        match &self.kind {
            SessionKind::Ssh(host) if host.protocol == Protocol::Sftp => {
                format!("SFTP · {}@{}:{}", host.user, host.addr, host.port)
            }
            SessionKind::Ssh(host) if host.protocol == Protocol::Telnet => {
                format!("Telnet · {}:{}", host.addr, host.port)
            }
            SessionKind::Ssh(host) if host.protocol == Protocol::Serial => {
                let cfg = host.serial.clone().unwrap_or_default();
                format!("{} · {} · {}", Protocol::Serial.label(), host.addr, cfg.summary())
            }
            SessionKind::Ssh(host) => format!("{}@{}:{}", host.user, host.addr, host.port),
            SessionKind::Local { shell } if shell.is_empty() => "localhost".into(),
            SessionKind::Local { shell } => format!("localhost · {shell}"),
        }
    }

    fn unfinished(&self, cx: &App) -> usize {
        self.files.as_ref().map_or(0, |files| files.read(cx).unfinished())
            + usize::from(self.view.read(cx).shared_handle().has_active_transfer())
    }

    /// 断开了：文件和监控都放手，连接才真的关掉。
    fn let_go(&mut self, cx: &mut App) {
        self.link = None;
        self.pending_auth = None;
        self.pending_drop = None;
        self.staged_upload = None;
        self.transfer_task = None;
        self.view.read(cx).shared_handle().abort_transfer_on_disconnect();
        if let Some(files) = &self.files {
            files.update(cx, |files, cx| files.disconnected(cx));
        }
        if let Some(monitor) = &self.monitor {
            monitor.update(cx, |monitor, _| monitor.disconnected());
        }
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
    ManageGroups(ManageGroups),
    Import(ImportState),
    Forwards(ForwardManager),
    Delete(Doomed),
    File(FileDialog),
    Editor(EditorModal),
    Shortcut(AskShortcut),
    Settings(Prefs),
    AiSettings(AiSettingsModal),
    Account(AccountModal),
    /// 关标签，可是还有东西在传。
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
    /// 每台服务器上没来得及收拾的，按地址、端口、用户名和代理分开。
    leftovers: HashMap<(String, u16, String, Option<u64>), Leftovers>,
    /// 正在后台运行或启动中的端口转发（按规则编号索引）。
    forwards: HashMap<u64, ForwardState>,
    /// 等待同一台主机首条后台 SSH 连接完成的后续转发规则编号。
    forward_waiters: HashMap<u64, Vec<u64>>,
    /// 后台端口转发触发服务器指纹确认时的独立焦点（不依赖 dialog 是否打开）。
    forward_key_focus: FocusHandle,
    /// 启动时读不出主机列表的原因。这时不允许保存，免得盖掉原文件。
    broken: Option<SharedString>,
    sessions: Vec<Session>,
    /// 正在看的会话编号，None 就是首页。
    active: Option<usize>,
    next_id: usize,
    filter: Filter,
    settings: Settings,
    /// 系统现在是不是深色模式。
    system_dark: bool,
    /// 启动时检测到的操作系统首选语言（偏好为“跟随系统”时生效）。
    system_lang: Lang,
    /// 已经确认退出，放行窗口关闭。
    allow_close: bool,
    /// 用户点了“立即退出”或连按两次退出，不再等后台清理。
    force_quit: bool,
    /// 退出前的确认框，叠在别的弹窗上面，取消时不会把下面填了一半的表清掉。
    /// Some(false) 在问，Some(true) 正在等半截文件删完。
    quitting: Option<bool>,
    quit_focus: FocusHandle,
    /// 等半截文件删完再退出。
    stopping: Option<Task<()>>,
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
    /// 当前已登录的端到端加密云同步会话（令牌与派生密钥仅驻留内存并在锁定/退出时零化）。
    sync_session: Option<SyncSession>,
    /// 单调递增的云同步账号代次（登录/退出/401 时递增），防止旧异步回调误伤新会话。
    sync_session_gen: u64,
    /// 多执行面板与同步键盘状态（仅驻留内存，不落盘不进云同步）。
    broadcast: BroadcastState,
    /// 软件内更新检查状态（仅驻留内存）。
    update_state: UpdateState,
    update_task: (Option<tokio::task::AbortHandle>, Option<Task<()>>),
    _search: Subscription,
    _appearance: Subscription,
}

impl Drop for AppView {
    fn drop(&mut self) {
        if let Some(abort) = self.update_task.0.take() {
            abort.abort();
        }
    }
}

impl AppView {
    pub fn new(window: &mut Window, cx: &mut Context<Self>) -> Self {
        let dir = store::data_dir();
        cx.background_executor()
            .spawn(async move {
                crate::rdp::sweep_stale_rdp_files();
                crate::editor::sweep_stale_temp_dirs();
            })
            .detach();
        let (hosts, broken) = match HostStore::open(&dir) {
            Ok(hosts) => (hosts, None),
            Err(err) => (HostStore::empty(&dir), Some(format!("{err:#}").into())),
        };
        let settings = Settings::open(&dir);
        let system_lang = i18n::detect_system();
        i18n::apply_language(settings.language.resolve(system_lang), cx);
        let search = cx.new(|cx| {
            InputState::new(window, cx).placeholder(i18n::tr("搜索主机", "Search hosts"))
        });
        let _search = cx.subscribe(&search, |_, _, event: &InputEvent, cx| {
            if matches!(event, InputEvent::Change) {
                cx.notify();
            }
        });
        let system_dark = theme::is_system_dark(window.appearance());
        cx.set_global(settings.font_size.map_or_else(FontSize::default, FontSize::clamped));
        apply_theme(settings.resolved_theme(system_dark), cx);

        let _appearance = cx.observe_window_appearance(window, |this, window, cx| {
            let dark = theme::is_system_dark(window.appearance());
            if this.system_dark == dark {
                return;
            }
            this.system_dark = dark;
            let active = match &this.dialog {
                Some(Dialog::Settings(prefs)) => prefs.draft.resolved_theme(dark),
                _ => this.settings.resolved_theme(dark),
            };
            if active != theme::current_id(cx) {
                apply_theme(active, cx);
                cx.notify();
            }
        });

        let view = cx.weak_entity();
        window.on_window_should_close(cx, move |window, cx| {
            view.update(cx, |this, cx| this.may_close_window(window, cx))
                .unwrap_or(true)
        });

        let focus = cx.focus_handle();
        window.focus(&focus, cx);
        let mut this = Self {
            focus,
            hosts,
            known: KnownHosts::open(&dir),
            shortcuts: ShortcutStore::open(&dir),
            leftovers: HashMap::new(),
            forwards: HashMap::new(),
            forward_waiters: HashMap::new(),
            forward_key_focus: cx.focus_handle(),
            broken,
            sessions: Vec::new(),
            active: None,
            next_id: 0,
            filter: Filter::All,
            settings,
            system_dark,
            system_lang,
            allow_close: false,
            force_quit: false,
            quitting: None,
            quit_focus: cx.focus_handle(),
            stopping: None,
            search,
            sidebar: true,
            groups_folded: false,
            unfolded: HashSet::new(),
            dialog: None,
            dialog_focus: cx.focus_handle(),
            menu: None,
            unlocking: None,
            sync_session: None,
            sync_session_gen: 0,
            broadcast: BroadcastState::default(),
            update_state: UpdateState::Idle,
            update_task: (None, None),
            _search,
            _appearance,
        };
        this.maybe_startup_sync(window, cx);
        this
    }

    /// 供进程强退前兜底：把所有还在传的停下来，让服务器上的半截文件有机会删掉，并停掉端口转发。
    pub fn has_unfinished(&self, cx: &App) -> bool {
        self.unfinished_all(cx) > 0 || self.active_forwards_count() > 0
    }

    pub fn is_force_quitting(&self) -> bool {
        self.force_quit
    }

    pub fn stop_all_transfers(&mut self, cx: &mut App) {
        self.forward_waiters.clear();
        self.forwards.clear();
        for session in &mut self.sessions {
            session.let_go(cx);
        }
    }

    pub fn open_preferences(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.open_settings(window, cx);
    }

    pub(super) fn has_modal(&self) -> bool {
        self.dialog.is_some()
            || self.quitting.is_some()
            || self.pending_forward_key().is_some()
            || self.pending_forward_auth_rule().is_some()
            || self
                .active
                .and_then(|id| self.session(id))
                .is_some_and(|s| s.pending_key.is_some() || s.pending_auth.is_some())
    }

    fn unfinished_all(&self, cx: &App) -> usize {
        self.sessions.iter().map(|session| session.unfinished(cx)).sum()
    }

    fn has_busy_work(&self, cx: &App) -> bool {
        self.unfinished_all(cx) > 0 || self.active_forwards_count() > 0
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
        if host.protocol == Protocol::Rdp {
            return false;
        }
        self.sessions.iter().any(|s| {
            s.host()
                .is_some_and(|h| h.id == host.id && h.protocol == host.protocol)
                && matches!(s.status, Status::Connected)
        })
    }

    fn show(&mut self, id: Option<usize>, window: &mut Window, cx: &mut Context<Self>) {
        self.active = id;
        self.prune_broadcast_targets(cx);
        match id.and_then(|id| self.session(id)) {
            Some(session) => {
                let term_view = (session.tab == Tab::Terminal).then(|| session.view.clone());
                let to = match session.tab {
                    Tab::Terminal => session.view.focus_handle(cx),
                    Tab::Files => session
                        .files
                        .as_ref()
                        .map_or_else(|| self.focus.clone(), |files| files.read(cx).focus_handle()),
                    // 监控页没有要打字的地方。
                    Tab::Monitor => self.focus.clone(),
                };
                window.focus(&to, cx);
                // 通知 TerminalView 重绘，避免 GPUI reuse_paint 保留旧的失焦 input_handler 槽位。
                if let Some(view) = term_view {
                    view.update(cx, |_, cx| cx.notify());
                }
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
        if tab == Tab::Files && !session.supports_files() {
            return;
        }
        if tab == Tab::Monitor && !session.supports_monitor() {
            return;
        }
        if session.is_sftp() && tab != Tab::Files {
            return;
        }
        session.tab = tab;
        match tab {
            Tab::Terminal => {}
            Tab::Files => {
                if let Some(files) = session.files.clone() {
                    files.update(cx, |files, cx| files.shown(window, cx));
                }
            }
            Tab::Monitor => {
                if let Some(monitor) = session.monitor.clone() {
                    monitor.update(cx, |monitor, cx| monitor.shown(cx));
                }
            }
        }
        self.show(Some(id), window, cx);
    }

    /// 首页的“文件管理”：去最近打开的那个连着的 SSH / SFTP 会话。
    fn open_files(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let on = |s: &&Session| s.supports_files() && matches!(s.status, Status::Connected);
        match self.sessions.iter().rfind(on).map(|s| s.id) {
            Some(id) => self.switch(id, Tab::Files, window, cx),
            None => self.warn(crate::copy::get().files_need_host, window, cx),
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

    /// 按 Esc 时先退弹窗里的子层（管理分组的原地改名/删除确认、测试连接的核对指纹），再关整个弹窗。
    pub(super) fn escape_dialog(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if let Some((rule_id, _, _)) = self.pending_forward_key() {
            return self.answer_forward_key(rule_id, false, window, cx);
        }
        if let Some(rule_id) = self.pending_forward_auth_rule() {
            return self.cancel_forward_auth(rule_id, window, cx);
        }
        if self.dialog.is_none()
            && let Some(id) = self.active
            && let Some(session) = self.session(id)
        {
            if session.pending_auth.is_some() {
                return self.cancel_session_auth(id, window, cx);
            }
            if session.pending_key.is_some() {
                return self.answer_key(id, false, cx);
            }
            if session.pending_drop.is_some() {
                return self.dismiss_term_drop(id, cx);
            }
        }
        if let Some(Dialog::Forwards(mgr)) = &self.dialog
            && mgr.modal.is_some()
        {
            return self.close_forward_modal(window, cx);
        }
        if let Some(Dialog::ManageGroups(mg)) = &self.dialog
            && (mg.editing.is_some() || mg.confirming_delete.is_some())
        {
            return self.cancel_edit_group(window, cx);
        }
        if let Some(Dialog::Form(form)) = &self.dialog
            && form.proxy_modal.is_some()
        {
            return self.close_proxy_modal(window, cx);
        }
        if let Some(Dialog::Form(form)) = &self.dialog
            && form.test.as_ref().is_some_and(|test| test.pending_auth.is_some())
        {
            return self.answer_test_auth(None, cx);
        }
        if let Some(Dialog::Form(form)) = &self.dialog
            && form.test.as_ref().is_some_and(|test| test.pending_key.is_some())
        {
            return self.answer_test_key(false, cx);
        }
        if let Some(Dialog::Account(modal)) = &mut self.dialog {
            if !matches!(modal.view, AccountView::Auth(_) | AccountView::Overview) {
                modal.cancel_inflight();
                modal.view = AccountView::Overview;
                modal.error = None;
                window.focus(&self.dialog_focus, cx);
                cx.notify();
                return;
            }
        }
        if let Some(Dialog::AiSettings(modal)) = &self.dialog
            && modal.saving
        {
            return;
        }
        if matches!(self.dialog, Some(Dialog::Editor(_))) {
            return self.escape_builtin_editor(window, cx);
        }
        self.close_dialog(window, cx);
    }

    fn close_dialog(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        // 偏好设置：取消要把实时预览过的主题和字号退回去。
        if matches!(self.dialog, Some(Dialog::Settings(_))) {
            self.revert_settings(window, cx);
        }
        if let Some(Dialog::Import(state)) = &mut self.dialog {
            state.clear_sensitive(window, cx);
        }
        self.dialog = None;
        self.show(self.active, window, cx);
    }

    /// 调终端字号，所有终端一起变，下次打开还是这个。
    fn zoom(&mut self, step: i8, window: &mut Window, cx: &mut Context<Self>) {
        if self.has_modal() {
            return;
        }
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
            self.warn(
                match i18n::live() {
                    Lang::ZhCn => format!("字号没存下来：{err}"),
                    Lang::En => format!("Failed to save font size: {err}"),
                },
                window,
                cx,
            );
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
        if session.unfinished(cx) == 0 {
            return self.close_session(id, window, cx);
        }
        self.dialog = Some(Dialog::Close(id));
        window.focus(&self.dialog_focus, cx);
        cx.notify();
    }

    /// 点了窗口的关闭按钮（Mac 红点、Windows 右上角叉、任务栏关闭）。返回 true 才真的关。
    pub fn may_close_window(&mut self, window: &mut Window, cx: &mut Context<Self>) -> bool {
        if self.allow_close || !self.has_busy_work(cx) {
            self.stop_all_forwards(cx);
            return true;
        }
        if self.quitting == Some(true) {
            return false;
        }
        self.ask_close_window(window, cx);
        false
    }

    /// Cmd+Q / Alt+F4 / Mac 菜单栏“退出”。
    pub fn request_quit(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.quitting == Some(true) {
            return self.quit_now(true, window, cx);
        }
        if !self.has_busy_work(cx) {
            return self.quit_now(false, window, cx);
        }
        self.ask_close_window(window, cx);
    }

    fn ask_close_window(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.menu = None;
        self.quitting = Some(false);
        window.activate_window();
        window.focus(&self.quit_focus, cx);
        cx.notify();
    }

    pub(super) fn close_quit_dialog(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.quitting == Some(true) {
            return;
        }
        self.quitting = None;
        if self.dialog.is_some() {
            window.focus(&self.dialog_focus, cx);
            cx.notify();
        } else {
            self.show(self.active, window, cx);
        }
    }

    fn close_anyway(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(Dialog::Close(id)) = self.dialog.take() {
            self.show(self.active, window, cx);
            self.close_session(id, window, cx);
        }
    }

    pub(super) fn confirm_quit(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.stop_all_forwards(cx);
        if self.unfinished_all(cx) == 0
            && crate::transfer::is_idle()
            && crate::forward::is_idle()
        {
            self.quit_now(false, window, cx);
        } else {
            self.stop_and_quit(window, cx);
        }
    }

    /// 确认退出且还有传输或远程转发在收尾：先停下全部任务，给后台短暂时间把服务器上的 .part 和 -R 远程端口清理干净，再关窗口。
    fn stop_and_quit(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let had_transfers = self.unfinished_all(cx) > 0 || !crate::transfer::is_idle();
        self.quitting = Some(true);
        self.stop_all_forwards(cx);
        for session in &mut self.sessions {
            session.let_go(cx);
        }
        let limit = if had_transfers { 5500 } else { 2500 };
        let deadline = Instant::now() + Duration::from_millis(limit);
        self.stopping = Some(cx.spawn_in(window, async move |this, cx| {
            loop {
                let done = this
                    .update(cx, |this, cx| {
                        this.unfinished_all(cx) == 0
                            && crate::transfer::is_idle()
                            && crate::forward::is_idle()
                    })
                    .unwrap_or(true);
                if done || Instant::now() >= deadline {
                    let _ = this.update_in(cx, |this, window, cx| this.quit_now(false, window, cx));
                    break;
                }
                cx.background_executor().timer(Duration::from_millis(50)).await;
            }
        }));
        cx.notify();
    }

    pub(super) fn quit_now(&mut self, force: bool, window: &mut Window, cx: &mut Context<Self>) {
        self.stopping = None;
        self.allow_close = true;
        self.force_quit = force;
        self.quitting = None;
        self.stop_all_forwards(cx);
        for session in &mut self.sessions {
            session.let_go(cx);
        }
        window.remove_window();
    }

    fn close_session(&mut self, id: usize, window: &mut Window, cx: &mut Context<Self>) {
        let Some(index) = self.sessions.iter().position(|s| s.id == id) else {
            return;
        };
        // 正在传的马上停下，半截文件在后台删掉，不等别处松手。
        let mut doomed = self.sessions.remove(index);
        doomed.reconnect = None;
        doomed.let_go(cx);
        self.broadcast.targets.remove(&id);
        if self.active == Some(id) {
            let next = self.sessions.get(index).or(self.sessions.last()).map(|s| s.id);
            self.show(next, window, cx);
        } else {
            self.prune_broadcast_targets(cx);
        }
        cx.notify();
    }

    fn top_bar(&self, window: &Window, cx: &mut Context<Self>) -> impl IntoElement {
        let p = theme::current(cx);
        let windows = cfg!(target_os = "windows");
        let show_csd_controls = windows
            || (cfg!(target_os = "linux")
                && matches!(window.window_decorations(), gpui::Decorations::Client { .. }));
        let tab = |id: SharedString, active: bool| {
            let tile_hover = p.tile;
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
                        this.bg(rgb(p.card)).shadow(shadow(p.shadow_tab, 0., 6.))
                    } else {
                        this.hover(move |style| style.bg(rgb(tile_hover)))
                    }
                })
        };
        let home = self.active.is_none();
        let tone = |active: bool| if active { p.primary } else { p.text };
        let close_hover = p.active_hover;
        let palette_on = self.menu_open_for(&Owner::Theme);
        let settings_on = matches!(self.dialog, Some(Dialog::Settings(_)));
        row()
            .flex_none()
            .h(px(50.))
            .bg(rgb(p.page))
            .child(
                col()
                    .flex_1()
                    .min_w_0()
                    .h_full()
                    // 最上面留 8px 整条都能拖动窗口，标签开再多、左栏收起来也不怕没处抓。
                    .child(
                        div()
                            .flex_none()
                            .w_full()
                            .h(px(8.))
                            .window_control_area(WindowControlArea::Drag),
                    )
                    .child(
                        row()
                            .flex_1()
                            .min_w_0()
                            .items_end()
                            .pl(px(10.))
                            .pr(px(if show_csd_controls { 8. } else { 12. }))
                            .gap(px(4.))
                            .when(!self.sidebar, |this| {
                                // 左栏收起后，给 Mac 的红黄绿按钮让位。
                                this.when(cfg!(target_os = "macos"), |this| this.pl(px(76.))).child(
                                    row().h(px(42.)).child(
                                        clickable(p, icon_button(p, "show-sidebar", "panel-left", 17.))
                                            .on_click(cx.listener(|this, _, _, cx| {
                                                this.sidebar = true;
                                                cx.notify();
                                            })),
                                    ),
                                )
                            })
                            .child(
                                row()
                                    .id("tabs")
                                    .min_w_0()
                                    .flex_1()
                                    .h_full()
                                    .items_end()
                                    .gap(px(4.))
                                    .overflow_x_scroll()
                                    .child(
                                        tab("home-tab".into(), home)
                                            .child(icon("house", 16., tone(home)))
                                            .child(text(i18n::tr("首页", "Home"), 13., tone(home)))
                                            .on_click(cx.listener(|this, _, window, cx| {
                                                this.show(None, window, cx)
                                            })),
                                    )
                                    .children(self.sessions.iter().map(|session| {
                                        let id = session.id;
                                        let active = self.active == Some(id);
                                        let synced = self.is_tab_live_synced(id, cx);
                                        tab(format!("tab-{id}").into(), active)
                                            .child(div().size(px(8.)).rounded_full().bg(rgb(
                                                match session.status {
                                                    Status::Connected => p.ok,
                                                    Status::Connecting => p.warn,
                                                    Status::Closed => p.idle,
                                                    Status::Failed(_) => p.danger,
                                                },
                                            )))
                                            .when(synced, |this| {
                                                this.child(
                                                    row()
                                                        .flex_none()
                                                        .justify_center()
                                                        .size(px(16.))
                                                        .rounded(px(4.))
                                                        .bg(rgb(p.warn_soft))
                                                        .child(icon("radio", 11., p.warn_text)),
                                                )
                                            })
                                            .child(text(session.title().to_string(), 13., tone(active)))
                                            .child(
                                                row()
                                                    .id(("close-tab", id))
                                                    .justify_center()
                                                    .size(px(18.))
                                                    .rounded(px(5.))
                                                    .hover(move |style| style.bg(rgb(close_hover)))
                                                    .child(icon("x", 13., p.text_3))
                                                    .on_click(cx.listener(
                                                        move |this, _, window, cx| {
                                                            cx.stop_propagation();
                                                            this.ask_close(id, window, cx);
                                                        },
                                                    )),
                                            )
                                            .on_click(cx.listener(move |this, _, window, cx| {
                                                this.show(Some(id), window, cx)
                                            }))
                                    }))
                                    .child(
                                        row().flex_none().h(px(42.)).child(
                                            clickable(p, icon_button(p, "add-tab", "plus", 17.))
                                                .on_click(cx.listener(|this, _, window, cx| {
                                                    this.open_form(None, window, cx)
                                                })),
                                        ),
                                    )
                                    // 空白处用来拖动窗口；Windows 上双击还能最大化/还原。
                                    .child(
                                        div()
                                            .flex_1()
                                            .min_w(px(20.))
                                            .h_full()
                                            .window_control_area(WindowControlArea::Drag),
                                    ),
                            )
                            .child(
                                row()
                                    .flex_none()
                                    .h(px(42.))
                                    .gap(px(8.))
                                    .child(
                                        clickable(
                                            p,
                                            row()
                                                .id("quick-connect")
                                                .gap(px(5.))
                                                .h(px(28.))
                                                .px(px(8.))
                                                .rounded(px(7.)),
                                        )
                                        .child(icon("zap", 16., p.primary))
                                        .child(text(i18n::tr("快速连接", "Quick Connect"), 12.5, p.text))
                                        .on_click(cx.listener(|this, _, window, cx| {
                                            this.open_form(None, window, cx)
                                        })),
                                    )
                                    .child(
                                        clickable(
                                            p,
                                            icon_button_in(p, "palette", "palette", 17., palette_on),
                                        )
                                        .on_click(cx.listener(
                                            |this, event: &ClickEvent, window, cx| {
                                                this.open_menu(
                                                    Owner::Theme,
                                                    At::Button(event.position()),
                                                    window,
                                                    cx,
                                                )
                                            },
                                        )),
                                    )
                                    .child(
                                        clickable(
                                            p,
                                            icon_button_in(
                                                p,
                                                "settings",
                                                "settings",
                                                17.,
                                                settings_on,
                                            ),
                                        )
                                        .on_click(cx.listener(|this, _, window, cx| {
                                            this.open_settings(window, cx)
                                        })),
                                    )
                                    .child(self.topbar_account_button(cx)),
                            ),
                    ),
            )
            .when(show_csd_controls, |this| this.child(self.window_controls(window, cx)))
    }

    /// Windows / Linux CSD 右上角的最小化、最大化/还原、关闭按钮。
    /// 交给系统的 WindowControlArea：悬停最大化会出分屏菜单，点关闭走 on_window_should_close。
    fn window_controls(&self, window: &Window, cx: &Context<Self>) -> impl IntoElement {
        let p = theme::current(cx);
        let hover_bg = p.active;
        let close_bg = 0xe81123;
        let windows = cfg!(target_os = "windows");
        let caps = window.window_controls();
        let show_min = windows || caps.minimize;
        let show_max = windows || caps.maximize;
        let control = |id: &'static str, icon_name: gpui_component::IconName, area: WindowControlArea, close: bool| {
            let base_fg = p.text_2;
            row()
                .id(id)
                .flex_none()
                .justify_center()
                .w(px(44.))
                .h_full()
                .text_color(rgb(base_fg))
                .window_control_area(area)
                .hover(move |style| {
                    if close {
                        style.bg(rgb(close_bg)).text_color(rgb(ON_PRIMARY))
                    } else {
                        style.bg(rgb(hover_bg))
                    }
                })
                .child(gpui_component::Icon::new(icon_name).size(px(14.)))
        };
        let max_icon = if window.is_maximized() {
            gpui_component::IconName::WindowRestore
        } else {
            gpui_component::IconName::WindowMaximize
        };
        row()
            .flex_none()
            .h_full()
            .when(show_min, |this| {
                this.child(control("win-min", gpui_component::IconName::WindowMinimize, WindowControlArea::Min, false))
            })
            .when(show_max, |this| {
                this.child(control("win-max", max_icon, WindowControlArea::Max, false))
            })
            .child(control("win-close", gpui_component::IconName::WindowClose, WindowControlArea::Close, true))
    }
}

impl Render for AppView {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let p = theme::current(cx);
        let page = match self.active.and_then(|id| self.session(id)) {
            Some(session) => self.session_page(session, window, cx).into_any_element(),
            None => self.home_page(cx).into_any_element(),
        };
        let family = if cfg!(any(target_os = "macos", target_os = "linux")) {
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
            .text_color(rgb(p.text))
            .bg(rgb(p.page))
            .on_action(cx.listener(|this, _: &Quit, window, cx| this.request_quit(window, cx)))
            .on_action(cx.listener(|this, _: &OpenSettings, window, cx| {
                this.open_settings(window, cx)
            }))
            // 弹窗开着时这几个快捷键不管用，免得填到一半的表没了。
            .on_action(cx.listener(|this, _: &FocusSearch, window, cx| {
                if this.has_modal() {
                    return;
                }
                this.sidebar = true;
                this.search.update(cx, |input, cx| input.focus(window, cx));
                cx.notify();
            }))
            .on_action(cx.listener(|this, _: &NewConnection, window, cx| {
                if !this.has_modal() {
                    this.open_form(None, window, cx);
                }
            }))
            .on_action(cx.listener(|this, _: &Find, window, cx| this.open_find(window, cx)))
            .on_action(cx.listener(|this, _: &ZoomIn, window, cx| this.zoom(1, window, cx)))
            .on_action(cx.listener(|this, _: &ZoomOut, window, cx| this.zoom(-1, window, cx)))
            .on_action(cx.listener(|this, _: &ZoomReset, window, cx| this.zoom(0, window, cx)))
            .on_action(cx.listener(|this, _: &ToggleBroadcast, window, cx| {
                this.toggle_broadcast(window, cx)
            }))
            .when(self.sidebar, |this| this.child(self.sidebar(cx)))
            .child(
                col()
                    .flex_1()
                    .min_w_0()
                    .h_full()
                    .child(self.top_bar(window, cx))
                    .child(page),
            )
            .children(self.question_dialog(cx))
            .children(self.render_dialog(window, cx))
            .children(self.render_forward_key_dialog(cx))
            .children(self.render_forward_auth_dialog(cx))
            .children(self.render_quit_dialog(cx))
            .children(self.render_menu())
    }
}
