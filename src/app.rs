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
mod tabs;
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
use shortcuts::{AskShortcut, FillShortcutVars};
use tabs::{CloseTarget, FocusDir, MAX_SPLIT_PANES, SplitAxis, SplitDrag, TabColor, TabDrag, TabDragGhost, TabEntry};
use std::{
    cell::RefCell,
    collections::{HashMap, HashSet},
    rc::Rc,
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
        CloseBroadcast,
        SplitRight,
        SplitDown,
        FocusPaneLeft,
        FocusPaneRight,
        FocusPaneUp,
        FocusPaneDown,
        CloseActivePane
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
        KeyBinding::new("cmd-d", SplitRight, Some("SshTool")),
        KeyBinding::new("cmd-shift-d", SplitDown, Some("SshTool")),
        KeyBinding::new("cmd-alt-left", FocusPaneLeft, Some("SshTool")),
        KeyBinding::new("cmd-alt-right", FocusPaneRight, Some("SshTool")),
        KeyBinding::new("cmd-alt-up", FocusPaneUp, Some("SshTool")),
        KeyBinding::new("cmd-alt-down", FocusPaneDown, Some("SshTool")),
        KeyBinding::new("cmd-shift-w", CloseActivePane, Some("SshTool")),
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
        KeyBinding::new("ctrl-shift-d", SplitRight, Some("SshTool")),
        KeyBinding::new("alt-shift-d", SplitDown, Some("SshTool")),
        KeyBinding::new("alt-shift-left", FocusPaneLeft, Some("SshTool")),
        KeyBinding::new("alt-shift-right", FocusPaneRight, Some("SshTool")),
        KeyBinding::new("alt-shift-up", FocusPaneUp, Some("SshTool")),
        KeyBinding::new("alt-shift-down", FocusPaneDown, Some("SshTool")),
        KeyBinding::new("ctrl-shift-w", CloseActivePane, Some("SshTool")),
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
    /// 非空时表示该终端窗格跑的是隔离的远端命令 PTY（如容器 `docker exec`），重连与 MaxSessions 1 降级均保留。
    exec_command: Option<String>,
    /// 容器终端的短名称徽标（界面按当前语言拼装“容器 <name>”/“Container <name>”）。
    pane_badge: Option<String>,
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
            SessionKind::Ssh(host) => {
                if let Some(badge) = &self.pane_badge {
                    match i18n::live() {
                        Lang::ZhCn => format!("容器 {badge} · {}:{}", host.addr, host.port),
                        Lang::En => format!("Container {badge} · {}:{}", host.addr, host.port),
                    }
                } else {
                    format!("{}@{}:{}", host.user, host.addr, host.port)
                }
            }
            SessionKind::Local { shell } if shell.is_empty() => "localhost".into(),
            SessionKind::Local { shell } => format!("localhost · {shell}"),
        }
    }

    /// 断开了：通知当前 `Files`/`Monitor` 断开，但保留 `files_wishes` 至销毁时统一裁剪。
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
    ShortcutVars(FillShortcutVars),
    Settings(Prefs),
    AiSettings(AiSettingsModal),
    Account(AccountModal),
    /// 关标签或分屏窗格，可是还有东西在传。
    Close(CloseTarget),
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
    /// 顶栏标签页列表（每个标签内含 1..=4 个终端分屏窗格，叶子 `sid` 与 `sessions` 严格双射）。
    tabs: Vec<TabEntry>,
    /// 正在看的焦点窗格编号（`Session::id`），None 就是首页。
    active: Option<usize>,
    next_id: usize,
    next_tab_id: usize,
    next_branch_id: usize,
    /// 当前正在拖拽调整比例的分割线。
    split_drag: Option<SplitDrag>,
    /// 最近一帧各分屏窗格和分屏容器的几何范围（供方向键切换焦点与拖拽比例计算）。
    pane_bounds: Rc<RefCell<HashMap<usize, gpui::Bounds<gpui::Pixels>>>>,
    branch_bounds: Rc<RefCell<HashMap<usize, gpui::Bounds<gpui::Pixels>>>>,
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
    /// 每个 `Files` 实体的观察与 Wish 订阅，按 `EntityId` 保存在 `AppView` 上，
    /// 避免关闭原始分屏窗格后共享 `Files` 的兄弟窗格丢失订阅。
    files_wishes: HashMap<gpui::EntityId, (Subscription, Subscription)>,
    /// 每个 `Monitor` 实体的弹窗标志、观察与 Wish 订阅，按 `EntityId` 保存在 `AppView` 上。
    monitor_wishes: HashMap<gpui::EntityId, (std::rc::Rc<std::cell::Cell<bool>>, Subscription, Subscription)>,
    /// 当前已登录的端到端加密云同步会话（令牌与派生密钥仅驻留内存并在锁定/退出时零化）。
    sync_session: Option<SyncSession>,
    /// 单调递增的云同步账号代次（登录/退出/401 时递增），防止旧异步回调误伤新会话。
    sync_session_gen: u64,
    /// 多执行面板与同步键盘状态（仅驻留内存，不落盘不进云同步）。
    broadcast: BroadcastState,
    /// 底部快捷命令栏当前选中的分组筛选（None 表示“全部”）。
    shortcut_group_filter: Option<String>,
    /// 有会话正在录制日志时每秒刷新一次已录制时长与文件大小。
    log_ticker: Option<Task<()>>,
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
        crate::term_assist::set_live_assist(
            settings.term_ghost_text,
            settings.term_highlight,
            &settings.highlight_rules,
        );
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
            tabs: Vec::new(),
            active: None,
            next_id: 0,
            next_tab_id: 1,
            next_branch_id: 1,
            split_drag: None,
            pane_bounds: Rc::new(RefCell::new(HashMap::new())),
            branch_bounds: Rc::new(RefCell::new(HashMap::new())),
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
            files_wishes: HashMap::new(),
            monitor_wishes: HashMap::new(),
            sync_session: None,
            sync_session_gen: 0,
            broadcast: BroadcastState::default(),
            shortcut_group_filter: None,
            log_ticker: None,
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
        let all_sids: Vec<usize> = self.sessions.iter().map(|s| s.id).collect();
        self.unfinished_for_sessions(&all_sids, cx) > 0 || self.active_forwards_count() > 0
    }

    pub fn is_force_quitting(&self) -> bool {
        self.force_quit
    }

    pub fn stop_all_loggers(&self, cx: &App) {
        for session in &self.sessions {
            session.view.read(cx).shared_handle().stop_logging();
        }
    }

    pub fn stop_all_transfers(&mut self, cx: &mut App) {
        self.forward_waiters.clear();
        self.forwards.clear();
        for session in &mut self.sessions {
            session.view.read(cx).shared_handle().stop_logging();
            session.let_go(cx);
        }
    }

    pub fn open_preferences(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.open_settings(window, cx);
    }

    pub(super) fn has_modal(&self) -> bool {
        if self.dialog.is_some()
            || self.quitting.is_some()
            || self.pending_forward_key().is_some()
            || self.pending_forward_auth_rule().is_some()
        {
            return true;
        }
        if let Some(mid) = self
            .active
            .and_then(|id| self.session(id))
            .filter(|s| s.tab == Tab::Monitor)
            .and_then(|s| s.monitor.as_ref().map(|m| m.entity_id()))
            && self
                .monitor_wishes
                .get(&mid)
                .is_some_and(|(flag, _, _)| flag.get())
        {
            return true;
        }
        let Some(tab) = self.active_tab() else {
            return false;
        };
        tab.tree.leaves().into_iter().any(|sid| {
            self.session(sid)
                .is_some_and(|s| s.pending_key.is_some() || s.pending_auth.is_some())
        })
    }

    fn unfinished_all(&self, cx: &App) -> usize {
        let all_sids: Vec<usize> = self.sessions.iter().map(|s| s.id).collect();
        self.unfinished_for_sessions(&all_sids, cx)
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
        if id.is_none() {
            self.split_drag = None;
        }
        self.active = id;
        if let Some(sid) = id
            && let Some(tab_id) = self.tab_id_of_session(sid)
            && let Some(tab) = self.tab_mut(tab_id)
        {
            tab.focused = sid;
        }
        if self.prune_broadcast_targets(cx) {
            self.refresh_broadcast_placeholder(window, cx);
        }
        let active_monitor_id = id
            .and_then(|sid| self.session(sid))
            .filter(|s| s.tab == Tab::Monitor)
            .and_then(|s| s.monitor.as_ref().map(|m| m.entity_id()));
        let mut seen_monitors = HashSet::new();
        for s in &self.sessions {
            if let Some(m) = s.monitor.clone() {
                let mid = m.entity_id();
                if seen_monitors.insert(mid) && Some(mid) != active_monitor_id {
                    m.update(cx, |monitor, cx| monitor.hidden(cx));
                }
            }
        }
        if let Some(mid) = active_monitor_id
            && let Some(m) = self
                .sessions
                .iter()
                .find_map(|s| s.monitor.clone().filter(|m| m.entity_id() == mid))
        {
            m.update(cx, |monitor, cx| monitor.shown(window, cx));
        }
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

    /// 在终端、文件管理和监控之间切换；分屏标签里若焦点窗格不支持文件/监控，自动切到同标签里支持的兄弟窗格。
    fn switch(&mut self, id: usize, tab: Tab, window: &mut Window, cx: &mut Context<Self>) {
        let Some(tab_id) = self.tab_id_of_session(id) else {
            return;
        };
        let leaves = self.tab(tab_id).map(|t| t.tree.leaves()).unwrap_or_default();
        let target_sid = match tab {
            Tab::Terminal => {
                if self.session(id).is_some_and(|s| !s.is_sftp()) {
                    Some(id)
                } else {
                    leaves
                        .iter()
                        .copied()
                        .find(|&sid| self.session(sid).is_some_and(|s| !s.is_sftp()))
                }
            }
            Tab::Files => {
                if self.session(id).is_some_and(|s| s.supports_files()) {
                    Some(id)
                } else {
                    leaves
                        .iter()
                        .copied()
                        .find(|&sid| {
                            self.session(sid)
                                .is_some_and(|s| s.supports_files() && matches!(s.status, Status::Connected))
                        })
                        .or_else(|| {
                            leaves
                                .iter()
                                .copied()
                                .find(|&sid| self.session(sid).is_some_and(|s| s.supports_files()))
                        })
                }
            }
            Tab::Monitor => {
                if self.session(id).is_some_and(|s| s.supports_monitor()) {
                    Some(id)
                } else {
                    leaves
                        .iter()
                        .copied()
                        .find(|&sid| {
                            self.session(sid)
                                .is_some_and(|s| s.supports_monitor() && matches!(s.status, Status::Connected))
                        })
                        .or_else(|| {
                            leaves
                                .iter()
                                .copied()
                                .find(|&sid| self.session(sid).is_some_and(|s| s.supports_monitor()))
                        })
                }
            }
        };
        let Some(target_sid) = target_sid else {
            return;
        };
        if self.session(target_sid).is_some_and(|s| s.is_sftp()) && tab != Tab::Files {
            return;
        }
        self.set_tab_view_mode(tab_id, tab, cx);
        if let Some(t) = self.tab_mut(tab_id) {
            t.focused = target_sid;
        }
        if let Some(session) = self.session(target_sid) {
            match tab {
                Tab::Terminal => {}
                Tab::Files => {
                    if let Some(files) = session.files.clone() {
                        files.update(cx, |files, cx| files.shown(window, cx));
                    }
                }
                Tab::Monitor => {
                    if let Some(monitor) = session.monitor.clone() {
                        monitor.update(cx, |monitor, cx| monitor.shown(window, cx));
                    }
                }
            }
        }
        self.show(Some(target_sid), window, cx);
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
        if let Some(m) = self
            .active
            .and_then(|id| self.session(id))
            .filter(|s| s.tab == Tab::Monitor)
            .and_then(|s| s.monitor.clone())
            && m.update(cx, |m, cx| m.dismiss_modal(cx))
        {
            return;
        }
        if let Some((rule_id, _, _)) = self.pending_forward_key() {
            return self.answer_forward_key(rule_id, false, window, cx);
        }
        if let Some(rule_id) = self.pending_forward_auth_rule() {
            return self.cancel_forward_auth(rule_id, window, cx);
        }
        if self.dialog.is_none()
            && let Some(tab) = self.active_tab()
        {
            let mut order = vec![tab.focused];
            for sid in tab.tree.leaves() {
                if sid != tab.focused {
                    order.push(sid);
                }
            }
            for sid in order {
                if let Some(session) = self.session(sid) {
                    if session.pending_auth.is_some() {
                        return self.cancel_session_auth(sid, window, cx);
                    }
                    if session.pending_key.is_some() {
                        return self.answer_key(sid, false, cx);
                    }
                    if session.pending_drop.is_some() {
                        return self.dismiss_term_drop(sid, cx);
                    }
                }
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

    /// 点了标签上的叉：还有东西在传就先问一句（已锁定标签会拦下提示）。
    #[cfg(feature = "selftest")]
    fn ask_close(&mut self, id: usize, window: &mut Window, cx: &mut Context<Self>) {
        self.ask_close_pane(id, window, cx);
    }

    /// 点了窗口的关闭按钮（Mac 红点、Windows 右上角叉、任务栏关闭）。返回 true 才真的关。
    pub fn may_close_window(&mut self, window: &mut Window, cx: &mut Context<Self>) -> bool {
        if self.allow_close || !self.has_busy_work(cx) {
            self.stop_all_loggers(cx);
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
        if let Some(Dialog::Close(target)) = self.dialog.take() {
            match target {
                CloseTarget::Pane(sid) => self.close_pane_now(sid, window, cx),
                CloseTarget::Tabs(tab_ids) => self.close_tabs_now(&tab_ids, window, cx),
            }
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
            session.view.read(cx).shared_handle().stop_logging();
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
            session.view.read(cx).shared_handle().stop_logging();
            session.let_go(cx);
        }
        window.remove_window();
    }

    #[cfg(feature = "selftest")]
    fn close_session(&mut self, id: usize, window: &mut Window, cx: &mut Context<Self>) {
        self.close_pane_now(id, window, cx);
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
                                    .children(self.tabs.iter().map(|tab_entry| {
                                        let tab_id = tab_entry.tab_id;
                                        let leaves = tab_entry.tree.leaves();
                                        let focused_sid = tab_entry.focused;
                                        let first_sid = leaves.first().copied().unwrap_or(focused_sid);
                                        let Some(primary) = self.session(first_sid) else {
                                            return div().id(("tab-empty", tab_id)).into_any_element();
                                        };
                                        let active = self
                                            .active
                                            .is_some_and(|sid| tab_entry.tree.contains(sid));
                                        let synced = leaves
                                            .iter()
                                            .any(|&sid| self.is_tab_live_synced(sid, cx));
                                        let tab_title: SharedString = if leaves.len() > 1 {
                                            format!("{} ({})", primary.title(), leaves.len()).into()
                                        } else {
                                            primary.title().to_string().into()
                                        };
                                        let has_failed = leaves.iter().any(|&sid| {
                                            self.session(sid)
                                                .is_some_and(|s| matches!(s.status, Status::Failed(_)))
                                        });
                                        let has_connecting = leaves.iter().any(|&sid| {
                                            self.session(sid)
                                                .is_some_and(|s| matches!(s.status, Status::Connecting))
                                        });
                                        let all_closed = leaves.iter().all(|&sid| {
                                            self.session(sid)
                                                .is_some_and(|s| matches!(s.status, Status::Closed))
                                        });
                                        let dot_color = if has_failed {
                                            p.danger
                                        } else if has_connecting {
                                            p.warn
                                        } else if all_closed {
                                            p.idle
                                        } else {
                                            tab_entry.color.map_or(p.ok, TabColor::hex)
                                        };
                                        let locked = tab_entry.locked;
                                        let drag_payload = TabDrag {
                                            tab_id,
                                            title: tab_title.clone(),
                                            color: tab_entry.color,
                                        };
                                        let accent_bar = tab_entry.color;
                                        let drag_border = p.primary;
                                        tab(format!("tab-{tab_id}").into(), active)
                                            .relative()
                                            .px(px(14.))
                                            .gap(px(6.))
                                            .on_drag(drag_payload, |drag, _, _, cx| {
                                                cx.new(|_| TabDragGhost::new(drag))
                                            })
                                            .drag_over::<TabDrag>(move |style, _, _, _| {
                                                style.border_l_2().border_color(rgb(drag_border))
                                            })
                                            .on_drop::<TabDrag>(cx.listener(
                                                move |this, dragged: &TabDrag, _, cx| {
                                                    this.move_tab_before(dragged.tab_id, tab_id, cx);
                                                },
                                            ))
                                            .child(
                                                div()
                                                    .flex_none()
                                                    .size(px(8.))
                                                    .rounded_full()
                                                    .bg(rgb(dot_color)),
                                            )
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
                                            .child(
                                                text(tab_title, 12.5, tone(active))
                                                    .max_w(px(210.))
                                                    .truncate(),
                                            )
                                            .child(if locked {
                                                row()
                                                    .id(("lock-tab", tab_id))
                                                    .justify_center()
                                                    .size(px(18.))
                                                    .rounded(px(5.))
                                                    .hover(move |style| style.bg(rgb(close_hover)))
                                                    .child(icon("lock", 12., p.text_3))
                                                    .on_click(cx.listener(
                                                        move |this, _, window, cx| {
                                                            cx.stop_propagation();
                                                            this.warn_tab_locked(window, cx);
                                                        },
                                                    ))
                                            } else {
                                                row()
                                                    .id(("close-tab", tab_id))
                                                    .justify_center()
                                                    .size(px(18.))
                                                    .rounded(px(5.))
                                                    .hover(move |style| style.bg(rgb(close_hover)))
                                                    .child(icon("x", 13., p.text_3))
                                                    .on_click(cx.listener(
                                                        move |this, _, window, cx| {
                                                            cx.stop_propagation();
                                                            this.ask_close_tab(tab_id, window, cx);
                                                        },
                                                    ))
                                            })
                                            .when_some(accent_bar, |this, c| {
                                                this.child(
                                                    div()
                                                        .absolute()
                                                        .left(px(10.))
                                                        .right(px(10.))
                                                        .bottom_0()
                                                        .h(px(2.))
                                                        .rounded_t(px(2.))
                                                        .bg(rgb(c.hex())),
                                                )
                                            })
                                            .on_mouse_down(
                                                gpui::MouseButton::Right,
                                                cx.listener(move |this, ev: &gpui::MouseDownEvent, window, cx| {
                                                    cx.stop_propagation();
                                                    this.open_menu(
                                                        Owner::Tab(tab_id),
                                                        At::Pointer(ev.position),
                                                        window,
                                                        cx,
                                                    );
                                                }),
                                            )
                                            .on_click(cx.listener(move |this, _, window, cx| {
                                                this.show(Some(focused_sid), window, cx)
                                            }))
                                            .into_any_element()
                                    }))
                                    .child(
                                        row()
                                            .flex_none()
                                            .h(px(42.))
                                            .on_drop::<TabDrag>(cx.listener(
                                                |this, dragged: &TabDrag, _, cx| {
                                                    this.move_tab_to_end(dragged.tab_id, cx);
                                                },
                                            ))
                                            .child(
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
                                            .on_drop::<TabDrag>(cx.listener(
                                                |this, dragged: &TabDrag, _, cx| {
                                                    this.move_tab_to_end(dragged.tab_id, cx);
                                                },
                                            ))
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
            .on_key_down(cx.listener(|this, ev: &gpui::KeyDownEvent, _, cx| {
                if ev.keystroke.key == "escape"
                    && let Some(m) = this
                        .active
                        .and_then(|id| this.session(id))
                        .filter(|s| s.tab == Tab::Monitor)
                        .and_then(|s| s.monitor.clone())
                    && m.update(cx, |m, cx| m.dismiss_modal(cx))
                {
                    cx.stop_propagation();
                }
            }))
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
            .on_action(cx.listener(|this, _: &SplitRight, window, cx| {
                if let Some(sid) = this.active {
                    this.split_pane_same(sid, SplitAxis::Horizontal, window, cx);
                }
            }))
            .on_action(cx.listener(|this, _: &SplitDown, window, cx| {
                if let Some(sid) = this.active {
                    this.split_pane_same(sid, SplitAxis::Vertical, window, cx);
                }
            }))
            .on_action(cx.listener(|this, _: &FocusPaneLeft, window, cx| {
                this.focus_pane_dir(FocusDir::Left, window, cx);
            }))
            .on_action(cx.listener(|this, _: &FocusPaneRight, window, cx| {
                this.focus_pane_dir(FocusDir::Right, window, cx);
            }))
            .on_action(cx.listener(|this, _: &FocusPaneUp, window, cx| {
                this.focus_pane_dir(FocusDir::Up, window, cx);
            }))
            .on_action(cx.listener(|this, _: &FocusPaneDown, window, cx| {
                this.focus_pane_dir(FocusDir::Down, window, cx);
            }))
            .on_action(cx.listener(|this, _: &CloseActivePane, window, cx| {
                this.close_active_pane_or_tab(window, cx);
            }))
            .on_mouse_move(cx.listener(|this, ev: &gpui::MouseMoveEvent, _, cx| {
                if this.split_drag.is_some() {
                    if ev.pressed_button != Some(gpui::MouseButton::Left) {
                        this.split_drag = None;
                        cx.notify();
                        return;
                    }
                    this.update_split_drag(ev.position, cx);
                }
            }))
            .on_mouse_up(
                gpui::MouseButton::Left,
                cx.listener(|this, _, _, cx| {
                    if this.split_drag.take().is_some() {
                        cx.notify();
                    }
                }),
            )
            .on_mouse_up_out(
                gpui::MouseButton::Left,
                cx.listener(|this, _, _, cx| {
                    if this.split_drag.take().is_some() {
                        cx.notify();
                    }
                }),
            )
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
