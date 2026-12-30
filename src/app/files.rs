//! 文件管理页：左边本地，右边服务器，下面是传输列表。
//! Files 是每个会话一份的状态和画面；弹窗和菜单盖在整个窗口上，在 file_dialogs 和 menu 里。

use super::*;
use crate::{
    copy,
    editor::{self, FileStamp, SaveError},
    files::{self, Entry, Kind, Lane, Leftover, Place, Side, Trouble},
    i18n::{self, Lang},
    ssh::Link,
    theme::{self, Palette},
    transfer::{self, Answer, Claimed, Job, Meter, Question, Report, Stage},
};
use gpui::{
    AnyElement, ClickEvent, Div, EventEmitter, ExternalPaths, FontWeight, MouseButton,
    MouseDownEvent, Pixels, Point, ScrollStrategy, Stateful, UniformListScrollHandle, uniform_list,
};
use gpui_component::{
    Sizable as _, WindowExt as _,
    input::Input,
    notification::{Notification, NotificationType},
    scroll::Scrollbar,
    spinner::Spinner,
};
use std::{
    cell::{Cell, RefCell},
    collections::VecDeque,
    path::PathBuf,
    rc::Rc,
    time::{Instant, SystemTime},
};
use tokio::sync::Semaphore;

/// 同时传几个，其余排队。
const AT_ONCE: usize = 2;
/// 多久更新一次进度。
const TICK: Duration = Duration::from_millis(250);
/// 外部编辑器监听轮询间隔（仅在有外部文件打开时启动）。
const WATCH_TICK: Duration = Duration::from_millis(750);
/// 速度按最近这么长时间算，不会一跳一跳的。
const PACE: Duration = Duration::from_secs(3);
const ROW: f32 = 30.;

/// 要外面帮忙做的事。
pub(super) enum Wish {
    Menu(Side, Point<Pixels>),
    OpenDefault(Side, Entry),
    EditBuiltin(Side),
    EditExternal(Side),
    NewFolder(Side),
    NewFile(Side),
    Rename(Side),
    Chmod(Side),
    CopyPath(Side),
    Delete(Side),
    ToggleHidden,
    ToggleFollowTerminal,
    Bookmarks(Side, Point<Pixels>),
}

/// 单会话同时监听的外部编辑文件上限（全部直接显示在监听条中，避免隐藏项被误覆盖）。
pub(super) const MAX_WATCHES: usize = 6;

/// 内部双栏互拖携带的条目清单。
#[derive(Clone)]
pub(super) struct PaneDrag {
    pub files_id: gpui::EntityId,
    pub from_side: Side,
    pub entries: Arc<[Entry]>,
}

struct DragGhostView {
    label: SharedString,
    count: usize,
    icon_name: &'static str,
}

impl DragGhostView {
    fn new(drag: &PaneDrag) -> Self {
        let count = drag.entries.len();
        let (icon_name, first) = match drag.entries.first() {
            Some(e) if e.kind == Kind::Folder => ("folder", e.name.as_str()),
            Some(e) => ("file", e.name.as_str()),
            None => ("file", ""),
        };
        let label = if count <= 1 {
            first.to_string()
        } else {
            match i18n::live() {
                Lang::ZhCn => format!("{first} 等 {count} 项"),
                Lang::En => format!("{first} +{} more", count - 1),
            }
        };
        Self { label: label.into(), count, icon_name }
    }
}

impl Render for DragGhostView {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let p = theme::current(cx);
        row()
            .h(px(34.))
            .px(px(11.))
            .gap(px(8.))
            .rounded(px(8.))
            .bg(rgb(p.card))
            .border_1()
            .border_color(rgb(p.primary))
            .shadow(shadow(p.shadow_dialog, 4., 14.))
            .child(
                row()
                    .flex_none()
                    .min_w(px(19.))
                    .h(px(19.))
                    .px(px(5.))
                    .rounded(px(10.))
                    .bg(rgb(p.primary_b))
                    .justify_center()
                    .child(text(self.count.to_string(), 11., ON_PRIMARY).font_weight(FontWeight::BOLD)),
            )
            .child(icon(self.icon_name, 14., p.primary))
            .child(text(self.label.clone(), 12., p.text).font_weight(FontWeight::MEDIUM).max_w(px(220.)).truncate())
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) enum WatchStatus {
    Watching,
    Syncing,
    Synced(String),
    Conflict,
    Failed(String),
}

pub(super) struct WatchedFile {
    pub id: usize,
    pub name: String,
    pub remote_place: Place,
    pub watch_dir: PathBuf,
    pub local_path: PathBuf,
    pub editor_label: String,
    pub last_seen_len: u64,
    pub last_seen_mtime: Option<SystemTime>,
    pub remote_stamp: FileStamp,
    pub uploading: bool,
    pub upload_task: Option<Task<()>>,
    pub conflict_bytes: Option<(Vec<u8>, [u8; 32])>,
    pub status: WatchStatus,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Column {
    Name,
    Size,
    Permissions,
    Modified,
}

pub(super) struct Pane {
    pub at: Place,
    /// 排序后的完整目录条目。
    all_entries: Vec<Entry>,
    /// 当前可见条目（根据 `show_hidden` 过滤后）。
    pub entries: Vec<Entry>,
    picked: HashSet<Place>,
    /// 按住 Shift 连选时从哪个算起。
    anchor: Option<Place>,
    /// 按哪列排，是不是倒过来。
    sort: (Column, bool),
    pub path: Entity<InputState>,
    pub trouble: Option<Trouble>,
    pub loaded: bool,
    /// 用户要去别的文件夹，还没列出来。这时候列表里的还是原来那个文件夹的，不能动。
    leaving: bool,
    pub loading: Option<Task<()>>,
    deleting: Option<Task<()>>,
    /// 里面的东西变了，等着重新列一次。
    stale: bool,
    /// 列出来以后要选中并滚到的那个。
    reveal: Option<Place>,
    pub scroll: UniformListScrollHandle,
    _path: Subscription,
}

pub(super) enum State {
    Active,
    Done(Report),
    /// note 是要多说一句的：服务器上还留着没收拾的东西。
    Failed { why: Trouble, note: Option<String> },
}

#[derive(Default)]
struct Pace(VecDeque<(Instant, u64)>);

impl Pace {
    fn mark(&mut self, now: Instant, done: u64) {
        self.0.push_back((now, done));
        while self.0.len() > 2 && now - self.0[1].0 > PACE {
            self.0.pop_front();
        }
    }

    /// 每秒多少字节。
    fn speed(&self) -> Option<u64> {
        let (from, to) = (self.0.front()?, self.0.back()?);
        let took = (to.0 - from.0).as_secs_f64();
        (took > 0.).then(|| ((to.1 - from.1) as f64 / took) as u64)
    }
}

pub(super) struct Row {
    pub id: usize,
    pub from: Entry,
    to: Place,
    pub meter: Arc<Meter>,
    pub state: State,
    pace: Pace,
    /// 点一次“上传”的那一批共用：遇到同名的都怎么办。
    policy: Rc<Cell<Option<Answer>>>,
    /// 也是一批共用：已经用掉的名字。
    claimed: Arc<Claimed>,
}

/// 从列表里去掉、关掉标签，都会停下来。
impl Drop for Row {
    fn drop(&mut self) {
        self.meter.stop();
    }
}

impl Row {
    fn is_up(&self) -> bool {
        self.from.place.side() == Side::Local
    }

    fn is_active(&self) -> bool {
        matches!(self.state, State::Active)
    }

    fn is_done(&self) -> bool {
        matches!(&self.state, State::Done(report) if report.failed == 0)
    }

    /// 列表里先放正在传的，再放失败的、排队的、传完的。
    fn rank(&self) -> u8 {
        match &self.state {
            State::Active if self.meter.stage() != Stage::Waiting => 0,
            State::Active => 2,
            State::Done(report) if report.failed == 0 => 3,
            State::Done(_) | State::Failed { .. } => 1,
        }
    }
}

/// 一个同名询问。编号用来认准按的是哪一个，手快连点两下也不会把下一个也答了。
pub(super) struct Asked {
    pub number: usize,
    row: usize,
    pub question: Question,
}

/// 没来得及收拾、留在某一台服务器上的。那台的标签共用一份，标签关了也还记着，
/// 下次连上就收拾。
pub(super) type Leftovers = Rc<RefCell<Vec<Leftover>>>;

pub(super) struct Files {
    focus: FocusHandle,
    /// 服务器那一栏的标题。
    pub title: SharedString,
    /// 关联的保存主机编号（用于持久化远端路径书签）。
    pub host_id: Option<u64>,
    /// 是否带有终端标签（纯 SFTP 会话为 `false`，不展示「跟随终端」开关）。
    pub has_terminal: bool,
    pub show_hidden: bool,
    pub follow_terminal: bool,
    pub local_bookmarks: Vec<String>,
    pub remote_bookmarks: Vec<String>,
    /// 没连上时是 None。浏览和传输各走一条。
    current_link: Option<Arc<Link>>,
    browse: Option<Arc<Lane>>,
    moving: Option<Arc<Lane>>,
    pub panes: [Pane; 2],
    pub rows: Vec<Row>,
    next_row: usize,
    /// 最后点的是哪一栏，全选时用。
    last: Side,
    turn: Arc<Semaphore>,
    ask: ui_mpsc::UnboundedSender<(usize, Question)>,
    /// 等用户回答的同名文件，一个一个问。
    pub questions: VecDeque<Asked>,
    next_question: usize,
    /// “后面都这样处理”勾在了哪个询问上。
    pub same_for_all: Option<usize>,
    left: Leftovers,
    ticking: bool,
    list: UniformListScrollHandle,
    follow_task: Option<Task<()>>,
    pub watches: Vec<WatchedFile>,
    next_watch_id: usize,
    watch_poller: Option<Task<()>>,
    hover_drop: Option<(Side, usize)>,
    #[cfg(feature = "selftest")]
    pub pose_drop_veil: Option<(Side, usize)>,
    _questions: Task<()>,
}

impl Drop for Files {
    fn drop(&mut self) {
        for w in self.watches.drain(..) {
            editor::cleanup_watch_dir(&w.watch_dir);
        }
    }
}

impl EventEmitter<Wish> for Files {}

/// 有东西留在服务器上时，跟用户怎么说。
fn left_note(left: &[Leftover]) -> Option<String> {
    let c = copy::get();
    let old = left.iter().find_map(|left| match left {
        Leftover::Old { aside, .. } => {
            let name = Place::Remote(aside.clone()).shown();
            let name = name.rsplit('/').next().unwrap_or_default().to_string();
            Some(c.transfer_aside.replace("{name}", &name))
        }
        Leftover::Part(_) => None,
    });
    old.or_else(|| (!left.is_empty()).then(|| c.transfer_left.into()))
}

/// 出错原因换成人话。reading 表示是在读那边的东西，不是写。
pub(super) fn explain(why: &Trouble, reading: bool) -> String {
    let c = copy::get();
    match why {
        Trouble::Denied(Side::Remote) if reading => c.remote_unreadable.into(),
        Trouble::Denied(Side::Remote) => c.remote_unwritable.into(),
        Trouble::Denied(Side::Local) => c.local_denied.into(),
        Trouble::Missing(Side::Remote) => c.remote_missing.into(),
        Trouble::Missing(Side::Local) => c.local_missing.into(),
        Trouble::Taken => c.name_taken.into(),
        Trouble::Clash => c.name_clash.into(),
        Trouble::Full => c.local_full.into(),
        Trouble::Odd => c.file_odd.into(),
        Trouble::NoSftp => c.no_sftp.into(),
        Trouble::Refused => c.remote_refused.into(),
        Trouble::Short => c.file_short.into(),
        Trouble::Huge => c.folder_huge.into(),
        Trouble::Lost => c.transfer_lost.into(),
        Trouble::Stopped => i18n::tr("已取消", "Cancelled").into(),
        Trouble::Other(why) => why.clone(),
    }
}

/// `2.0 KB`、`36 KB`、`48.6 MB`、`312 MB`。
pub(super) fn size(bytes: u64) -> String {
    let unit = unit_of(bytes);
    format!("{} {}", in_unit(bytes, unit), UNITS[unit])
}

const UNITS: [&str; 5] = ["B", "KB", "MB", "GB", "TB"];

fn unit_of(bytes: u64) -> usize {
    // 999.5 起就换大一级的单位，不出现 1000 KB。
    let mut unit = 0;
    let mut value = bytes as f64;
    while value >= 999.5 && unit + 1 < UNITS.len() {
        value /= 1024.;
        unit += 1;
    }
    unit
}

fn in_unit(bytes: u64, unit: usize) -> String {
    let value = bytes as f64 / 1024_f64.powi(unit as i32);
    let tenth = (value * 10.).round() / 10.;
    if unit == 0 || value >= 99.95 || tenth >= 10. && tenth.fract() == 0. {
        format!("{value:.0}")
    } else {
        format!("{tenth:.1}")
    }
}

/// 传了多少，用总大小的单位：`22.8 / 48.6 MB`。
pub(super) fn amount(done: u64, total: u64) -> String {
    let unit = unit_of(total);
    format!("{} / {} {}", in_unit(done.min(total), unit), in_unit(total, unit), UNITS[unit])
}

/// 今年的写 `12-23 10:12`，别的年份写 `2025-12-23`。
pub(super) fn time(seconds: Option<i64>) -> String {
    let zone = jiff::tz::TimeZone::system();
    let at = seconds.and_then(|seconds| jiff::Timestamp::from_second(seconds).ok());
    let Some(at) = at.map(|at| at.to_zoned_datetime(zone.clone())) else {
        return "—".into();
    };
    let now = jiff::Timestamp::now().to_zoned_datetime(zone);
    let form = if at.year() == now.year() { "%m-%d %H:%M" } else { "%Y-%m-%d" };
    at.strftime(form).to_string()
}

/// 按后缀挑图标。
pub(super) fn picture(p: &Palette, entry: &Entry) -> (&'static str, u32) {
    let ending = entry.name.rsplit_once('.').map(|(_, ending)| ending.to_ascii_lowercase());
    let name = match (entry.kind, entry.link) {
        (Kind::Folder, true) => return ("folder-symlink", p.primary),
        (Kind::Folder, false) => return ("folder", p.primary),
        (_, true) => "file-symlink",
        _ => match ending.as_deref().unwrap_or_default() {
            "zip" | "tar" | "gz" | "tgz" | "bz2" | "xz" | "zst" | "7z" | "rar" => "file-archive",
            "png" | "jpg" | "jpeg" | "gif" | "webp" | "svg" | "ico" | "bmp" | "heic" => "file-image",
            "html" | "htm" | "css" | "js" | "ts" | "jsx" | "tsx" | "vue" | "json" | "xml" | "yml"
            | "yaml" | "toml" | "sh" | "bash" | "zsh" | "bat" | "ps1" | "py" | "rb" | "go" | "rs"
            | "c" | "h" | "cpp" | "java" | "php" | "lua" | "sql" => "file-code",
            "txt" | "md" | "log" | "conf" | "cfg" | "cnf" | "ini" | "env" | "csv" | "pdf" | "doc"
            | "docx" => "file-text",
            _ => "file",
        },
    };
    (name, p.text_3)
}

fn find(rows: &[Row], id: usize) -> Option<usize> {
    rows.binary_search_by_key(&id, |row| row.id).ok()
}

/// 文件夹在前，隐藏的（点开头的 / Windows 隐藏）在后，各自再按选的那列排。
fn arrange(entries: &mut [Entry], (by, down): (Column, bool)) {
    entries.sort_by_cached_key(|entry| entry.name.to_lowercase());
    match by {
        Column::Name => {}
        Column::Size => entries.sort_by_key(|entry| entry.size),
        Column::Permissions => entries.sort_by_key(|entry| entry.mode.map_or(0, |m| m & 0o7777)),
        Column::Modified => entries.sort_by_key(|entry| entry.modified),
    }
    if down {
        entries.reverse();
    }
    entries.sort_by_key(|entry| (entry.kind != Kind::Folder, entry.is_hidden()));
}

impl Pane {
    fn new(side: Side, window: &mut Window, cx: &mut Context<Files>) -> Self {
        let at = match side {
            Side::Local => Place::local_home(),
            Side::Remote => Place::remote_home(),
        };
        let shown = at.shown();
        let path = cx.new(|cx| InputState::new(window, cx).default_value(shown));
        let _path = cx.subscribe_in(&path, window, move |this, path, event: &InputEvent, window, cx| {
            if matches!(event, InputEvent::PressEnter { .. }) {
                let typed = path.read(cx).value().trim().to_string();
                let to = this.panes[side as usize].at.typed(&typed);
                this.go(side, to, window, cx);
            }
        });
        Self {
            at,
            all_entries: Vec::new(),
            entries: Vec::new(),
            picked: HashSet::new(),
            anchor: None,
            sort: (Column::Name, false),
            path,
            trouble: None,
            loaded: false,
            leaving: false,
            loading: None,
            deleting: None,
            stale: false,
            reveal: None,
            scroll: UniformListScrollHandle::new(),
            _path,
        }
    }

    pub(super) fn refresh_visible(&mut self, show_hidden: bool) {
        self.entries = if show_hidden {
            self.all_entries.clone()
        } else {
            self.all_entries
                .iter()
                .filter(|entry| !entry.is_hidden())
                .cloned()
                .collect()
        };
        if !self.picked.is_empty() {
            let visible: HashSet<_> = self.entries.iter().map(|entry| &entry.place).collect();
            self.picked.retain(|place| visible.contains(place));
        }
        if let Some(ref anchor) = self.anchor
            && !self.entries.iter().any(|e| &e.place == anchor)
        {
            self.anchor = None;
        }
    }

    /// 列完了，也没有等着重新列的。
    #[cfg(feature = "selftest")]
    pub fn is_settled(&self) -> bool {
        self.loaded && !self.stale && self.loading.is_none() && self.deleting.is_none()
    }

    /// 列表里的就是 at 这个文件夹里的，没有正要去别处。
    fn is_open(&self) -> bool {
        self.loaded && !self.leaving && self.trouble.is_none()
    }

    /// 能不能在这里新建、改名、删除。
    pub fn is_usable(&self) -> bool {
        self.is_open() && self.deleting.is_none() && !self.at.is_drives()
    }

    /// 选中的，按列表里的顺序。
    pub fn chosen(&self) -> Vec<Entry> {
        self.entries.iter().filter(|entry| self.picked.contains(&entry.place)).cloned().collect()
    }

    fn pick(&mut self, index: usize, shift: bool, add: bool) {
        let Some(place) = self.entries.get(index).map(|entry| entry.place.clone()) else {
            return;
        };
        let anchor = self.anchor.as_ref();
        let from = anchor.and_then(|a| self.entries.iter().position(|entry| entry.place == *a));
        if let (true, Some(from)) = (shift, from) {
            let range = from.min(index)..=from.max(index);
            self.picked = self.entries[range].iter().map(|entry| entry.place.clone()).collect();
            return;
        }
        if !add {
            self.picked.clear();
        }
        if !self.picked.remove(&place) {
            self.picked.insert(place.clone());
        }
        self.anchor = Some(place);
    }

    fn pick_all(&mut self) {
        self.picked = self.entries.iter().map(|entry| entry.place.clone()).collect();
    }
}

impl Files {
    pub fn new(
        title: SharedString,
        left: Leftovers,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let (ask, mut asked) = ui_mpsc::unbounded();
        let _questions = cx.spawn(async move |this, cx| {
            while let Some((row, question)) = asked.next().await {
                if this.update(cx, |this, cx| this.asked(row, question, cx)).is_err() {
                    break;
                }
            }
        });
        Self {
            focus: cx.focus_handle(),
            title,
            host_id: None,
            has_terminal: false,
            show_hidden: true,
            follow_terminal: false,
            local_bookmarks: Vec::new(),
            remote_bookmarks: Vec::new(),
            current_link: None,
            browse: None,
            moving: None,
            panes: [Pane::new(Side::Local, window, cx), Pane::new(Side::Remote, window, cx)],
            rows: Vec::new(),
            next_row: 0,
            last: Side::Local,
            turn: Arc::new(Semaphore::new(AT_ONCE)),
            ask,
            questions: VecDeque::new(),
            next_question: 0,
            same_for_all: None,
            left,
            ticking: false,
            list: UniformListScrollHandle::new(),
            follow_task: None,
            watches: Vec::new(),
            next_watch_id: 0,
            watch_poller: None,
            hover_drop: None,
            #[cfg(feature = "selftest")]
            pose_drop_veil: None,
            _questions,
        }
    }

    pub fn stash_leftovers(&self, items: Vec<Leftover>) {
        self.left.borrow_mut().extend(items);
    }

    pub fn has_watch_slot(&self, remote_place: &Place) -> bool {
        self.watches.len() < MAX_WATCHES
            || self.watches.iter().any(|w| {
                &w.remote_place == remote_place || (!w.uploading && w.conflict_bytes.is_none())
            })
    }

    pub fn refresh_pane_soft(&mut self, side: Side, window: &mut Window, cx: &mut Context<Self>) {
        self.pane_mut(side).stale = true;
        self.tick(window, cx);
    }

    /// 登记一个外部编辑器监听任务（`0700`/`0600` 临时文件），并启动 750ms 轻量轮询。
    #[allow(clippy::too_many_arguments)]
    pub fn start_watch(
        &mut self,
        name: String,
        remote_place: Place,
        watch_dir: PathBuf,
        local_path: PathBuf,
        editor_label: String,
        last_seen_mtime: Option<SystemTime>,
        remote_stamp: FileStamp,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        // 同一远端文件若已在监听，先清理旧临时目录再替换，避免重复回传。
        if let Some(pos) = self.watches.iter().position(|w| w.remote_place == remote_place) {
            let old = self.watches.remove(pos);
            editor::cleanup_watch_dir(&old.watch_dir);
        }
        if self.watches.len() >= MAX_WATCHES {
            if let Some(pos) = self
                .watches
                .iter()
                .position(|w| !w.uploading && w.conflict_bytes.is_none())
            {
                let old = self.watches.remove(pos);
                editor::cleanup_watch_dir(&old.watch_dir);
            } else {
                editor::cleanup_watch_dir(&watch_dir);
                window.push_notification(
                    Notification::new()
                        .message(i18n::tr(
                            "同时监听的外部编辑文件已满（最多 6 个），请先停止空闲监听或处理冲突",
                            "External watch limit reached (max 6). Stop an active watch or resolve conflicts first",
                        ))
                        .with_type(NotificationType::Warning),
                    cx,
                );
                return;
            }
        }
        let id = self.next_watch_id;
        self.next_watch_id += 1;
        self.watches.push(WatchedFile {
            id,
            name,
            remote_place,
            watch_dir,
            local_path,
            editor_label,
            last_seen_len: remote_stamp.size,
            last_seen_mtime,
            remote_stamp,
            uploading: false,
            upload_task: None,
            conflict_bytes: None,
            status: WatchStatus::Watching,
        });
        self.ensure_watch_poller(window, cx);
        cx.notify();
    }

    pub fn stop_watch(&mut self, id: usize, cx: &mut Context<Self>) {
        if let Some(pos) = self.watches.iter().position(|w| w.id == id) {
            let old = self.watches.remove(pos);
            editor::cleanup_watch_dir(&old.watch_dir);
        }
        if self.watches.is_empty() {
            self.watch_poller = None;
        }
        cx.notify();
    }

    pub fn stop_all_watches(&mut self, cx: &mut Context<Self>) {
        self.watch_poller = None;
        for old in self.watches.drain(..) {
            editor::cleanup_watch_dir(&old.watch_dir);
        }
        cx.notify();
    }

    pub fn resolve_watch_conflicts(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let pending: Vec<(usize, Place, String, Vec<u8>, [u8; 32], FileStamp)> = self
            .watches
            .iter_mut()
            .filter_map(|w| {
                let (bytes, sha) = w.conflict_bytes.take()?;
                w.uploading = true;
                w.status = WatchStatus::Syncing;
                Some((
                    w.id,
                    w.remote_place.clone(),
                    w.name.clone(),
                    bytes,
                    sha,
                    w.remote_stamp,
                ))
            })
            .collect();
        for (id, place, name, bytes, _sha, stamp) in pending {
            self.upload_watched_bytes(id, place, name, bytes, stamp, true, window, cx);
        }
        cx.notify();
    }

    fn ensure_watch_poller(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.watch_poller.is_some() || self.watches.is_empty() || self.browse.is_none() {
            return;
        }
        self.watch_poller = Some(cx.spawn_in(window, async move |this, cx| {
            loop {
                cx.background_executor().timer(WATCH_TICK).await;
                let checks = this.update(cx, |this, _| {
                    if this.watches.is_empty() || this.browse.is_none() {
                        this.watch_poller = None;
                        return None;
                    }
                    let items: Vec<_> = this
                        .watches
                        .iter()
                        .filter(|w| !w.uploading)
                        .map(|w| {
                            let base_sha = w
                                .conflict_bytes
                                .as_ref()
                                .map(|(_, s)| *s)
                                .unwrap_or(w.remote_stamp.sha256);
                            (
                                w.id,
                                w.local_path.clone(),
                                w.last_seen_len,
                                w.last_seen_mtime,
                                base_sha,
                            )
                        })
                        .collect();
                    Some(items)
                });
                let Ok(Some(items)) = checks else {
                    break;
                };
                if items.is_empty() {
                    continue;
                }
                let changed = files::background(async move {
                    let mut out = Vec::new();
                    for (id, path, old_len, old_mtime, base_sha) in items {
                        let res = editor::poll_read_watch_file(&path, old_len, old_mtime, base_sha);
                        if !matches!(res, editor::PollRead::Unchanged | editor::PollRead::Skip) {
                            out.push((id, res));
                        }
                    }
                    Ok(out)
                })
                .await;
                let Ok(updates) = changed else {
                    continue;
                };
                if updates.is_empty() {
                    continue;
                }
                let alive = this.update_in(cx, |this, window, cx| {
                    for (id, res) in updates {
                        let Some(w) = this.watches.iter_mut().find(|w| w.id == id) else {
                            continue;
                        };
                        match res {
                            editor::PollRead::Unchanged | editor::PollRead::Skip => {}
                            editor::PollRead::TooLarge(sz) => {
                                w.last_seen_len = sz;
                                let why = match i18n::live() {
                                    Lang::ZhCn => format!("超过 32 MB 上限（{}）", size(sz)),
                                    Lang::En => format!("exceeds 32 MB ({})", size(sz)),
                                };
                                let msg = format!("{} · {why}", w.name);
                                w.status = WatchStatus::Failed(why);
                                window.push_notification(
                                    Notification::new()
                                        .message(msg)
                                        .with_type(NotificationType::Warning),
                                    cx,
                                );
                            }
                            editor::PollRead::SameHash { len, mtime } => {
                                w.last_seen_len = len;
                                w.last_seen_mtime = mtime;
                            }
                            editor::PollRead::Updated {
                                len,
                                mtime,
                                bytes,
                                sha,
                            } => {
                                w.last_seen_len = len;
                                w.last_seen_mtime = mtime;
                                if w.uploading {
                                    continue;
                                }
                                if sha == w.remote_stamp.sha256 {
                                    w.conflict_bytes = None;
                                    w.status = WatchStatus::Watching;
                                    continue;
                                }
                                if w.status == WatchStatus::Conflict {
                                    w.conflict_bytes = Some((bytes, sha));
                                    continue;
                                }
                                w.uploading = true;
                                w.status = WatchStatus::Syncing;
                                let (place, name, stamp) =
                                    (w.remote_place.clone(), w.name.clone(), w.remote_stamp);
                                this.upload_watched_bytes(
                                    id, place, name, bytes, stamp, false, window, cx,
                                );
                            }
                        }
                    }
                    cx.notify();
                });
                if alive.is_err() {
                    break;
                }
            }
        }));
    }

    #[allow(clippy::too_many_arguments)]
    fn upload_watched_bytes(
        &mut self,
        watch_id: usize,
        place: Place,
        name: String,
        bytes: Vec<u8>,
        expected: FileStamp,
        force: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(lane) = self.browse.clone() else {
            if let Some(w) = self.watches.iter_mut().find(|w| w.id == watch_id) {
                w.uploading = false;
                w.upload_task = None;
                w.status = WatchStatus::Failed(i18n::tr("连接已断开", "Disconnected").into());
            }
            return;
        };
        let left_bag = Arc::new(std::sync::Mutex::new(Vec::new()));
        let left_bg = left_bag.clone();
        let bytes_arc: Arc<[u8]> = Arc::from(bytes);
        let bytes_for_job = bytes_arc.clone();
        let job = files::background(async move {
            Ok(editor::write_atomic_for_edit(
                &lane,
                &place,
                bytes_for_job,
                Some(expected),
                force,
                &left_bg,
            )
            .await)
        });
        let task = cx.spawn_in(window, async move |this, cx| {
            let outcome = job.await;
            let _ = this.update_in(cx, |this, window, cx| {
                let leftovers =
                    std::mem::take(&mut *left_bag.lock().unwrap_or_else(|e| e.into_inner()));
                if !leftovers.is_empty() {
                    this.left.borrow_mut().extend(leftovers);
                }
                let hh_mm = {
                    let zone = jiff::tz::TimeZone::system();
                    jiff::Timestamp::now()
                        .to_zoned_datetime(zone)
                        .strftime("%H:%M")
                        .to_string()
                };
                let mut parent_to_reload = None;
                if let Some(w) = this.watches.iter_mut().find(|w| w.id == watch_id) {
                    w.uploading = false;
                    w.upload_task = None;
                    match outcome {
                        Ok(Ok(new_stamp)) => {
                            w.remote_stamp = new_stamp;
                            w.conflict_bytes = None;
                            w.status = WatchStatus::Synced(hh_mm);
                            if let Some(parent) = w.remote_place.parent()
                                && this.pane(Side::Remote).at == parent
                            {
                                parent_to_reload = Some(parent);
                            }
                            let msg = match i18n::live() {
                                Lang::ZhCn => format!("已自动回传：{name}"),
                                Lang::En => format!("Auto-synced to server: {name}"),
                            };
                            window.push_notification(
                                Notification::new()
                                    .message(msg)
                                    .with_type(NotificationType::Success),
                                cx,
                            );
                        }
                        Ok(Err(SaveError::RemoteChanged)) => {
                            let sha = editor::sha256_bytes(&bytes_arc);
                            w.conflict_bytes = Some((bytes_arc.as_ref().to_vec(), sha));
                            w.status = WatchStatus::Conflict;
                            let msg = match i18n::live() {
                                Lang::ZhCn => format!("远端文件已被改动，暂停回传：{name}"),
                                Lang::En => {
                                    format!("Remote file changed, auto-sync paused: {name}")
                                }
                            };
                            window.push_notification(
                                Notification::new()
                                    .message(msg)
                                    .with_type(NotificationType::Warning),
                                cx,
                            );
                        }
                        Ok(Err(SaveError::Trouble(why))) => {
                            w.status = WatchStatus::Failed(explain(&why, false));
                        }
                        Err(_) => {
                            w.status =
                                WatchStatus::Failed(i18n::tr("回传失败", "Sync failed").into());
                        }
                    }
                }
                if let Some(parent) = parent_to_reload {
                    this.pane_mut(Side::Remote).stale = true;
                    this.tick(window, cx);
                    let _ = parent;
                }
                cx.notify();
            });
        });
        if let Some(w) = self.watches.iter_mut().find(|w| w.id == watch_id) {
            w.upload_task = Some(task);
        }
    }

    pub fn set_show_hidden(&mut self, show: bool, cx: &mut Context<Self>) {
        if self.show_hidden != show {
            self.show_hidden = show;
            for pane in &mut self.panes {
                pane.refresh_visible(show);
            }
            cx.notify();
        }
    }

    pub fn set_follow_terminal(&mut self, on: bool, cx: &mut Context<Self>) {
        self.follow_terminal = on;
        if !on {
            self.follow_task = None;
        }
        cx.notify();
    }

    pub fn set_bookmarks(
        &mut self,
        local: Vec<String>,
        remote: Vec<String>,
        cx: &mut Context<Self>,
    ) {
        self.local_bookmarks = local;
        self.remote_bookmarks = remote;
        cx.notify();
    }

    /// 静默跟随终端工作目录：仅在目标目录可达且用户未在编辑远端路径栏时更新远端列表，失败绝不打扰界面。
    pub fn follow_remote_dir(
        &mut self,
        to: Place,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if !self.follow_terminal || !self.has_terminal {
            return;
        }
        let Some(lane) = self.browse.clone() else {
            return;
        };
        let pane = self.pane(Side::Remote);
        if pane.loading.is_some()
            || pane.leaving
            || pane.deleting.is_some()
            || pane.path.read(cx).focus_handle(cx).is_focused(window)
            || pane.at == to
        {
            return;
        }
        let sort = pane.sort;
        let lane_check = lane.clone();
        let probing = files::background(async move {
            let (at, mut entries) = lane.open(to).await?;
            arrange(&mut entries, sort);
            Ok((at, entries))
        });
        self.follow_task = Some(cx.spawn_in(window, async move |this, cx| {
            let res = probing.await;
            let _ = this.update_in(cx, |this, window, cx| {
                this.follow_task = None;
                let Ok((at, mut entries)) = res else {
                    return;
                };
                if !this.follow_terminal
                    || !this
                        .browse
                        .as_ref()
                        .is_some_and(|cur| Arc::ptr_eq(cur, &lane_check))
                {
                    return;
                }
                let show_hidden = this.show_hidden;
                let pane = this.pane_mut(Side::Remote);
                if pane.loading.is_some()
                    || pane.leaving
                    || pane.deleting.is_some()
                    || pane.path.read(cx).focus_handle(cx).is_focused(window)
                    || pane.at == at
                {
                    return;
                }
                if pane.sort != sort {
                    arrange(&mut entries, pane.sort);
                }
                pane.loaded = true;
                pane.stale = false;
                pane.reveal = None;
                pane.trouble = None;
                pane.at = at;
                pane.all_entries = entries;
                pane.refresh_visible(show_hidden);
                pane.picked.clear();
                pane.anchor = None;
                pane.scroll.scroll_to_item(0, ScrollStrategy::Top);
                let (path, shown) = (pane.path.clone(), pane.at.shown());
                path.update(cx, |path, cx| path.set_value(shown, window, cx));
                cx.notify();
            });
        }));
    }

    pub fn focus_handle(&self) -> FocusHandle {
        self.focus.clone()
    }

    pub fn lane(&self) -> Option<Arc<Lane>> {
        self.browse.clone()
    }

    pub fn pane(&self, side: Side) -> &Pane {
        &self.panes[side as usize]
    }

    fn pane_mut(&mut self, side: Side) -> &mut Pane {
        &mut self.panes[side as usize]
    }

    #[cfg(feature = "selftest")]
    pub fn pane_mut_for_test(
        &mut self,
        side: Side,
        index: usize,
        event: &ClickEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.click(side, index, event, window, cx);
    }

    pub fn connected(&mut self, link: Arc<Link>, cx: &mut Context<Self>) {
        if self.browse.is_some()
            && self.moving.is_some()
            && self
                .current_link
                .as_ref()
                .is_some_and(|cur| Arc::ptr_eq(cur, &link))
        {
            return;
        }
        self.current_link = Some(link.clone());
        self.browse = Some(Lane::new(link.clone()));
        let moving = Lane::new(link);
        let left = self.left.take();
        if !left.is_empty() {
            let (moving, store) = (moving.clone(), self.left.clone());
            let sweeping = files::background(async move { Ok(moving.sweep(left).await) });
            cx.spawn(async move |_, _| {
                // 没收拾成的留着，下次连上再试。
                if let Ok(still) = sweeping.await {
                    store.borrow_mut().extend(still);
                }
            })
            .detach();
        }
        self.moving = Some(moving);
        self.pane_mut(Side::Remote).loaded = false;
    }

    /// 断开了。正在传的停下来，能删的半截文件会删掉，并清空外部编辑临时目录。
    pub fn disconnected(&mut self, cx: &mut Context<Self>) {
        self.current_link = None;
        self.browse = None;
        self.moving = None;
        self.follow_task = None;
        self.hover_drop = None;
        self.stop_all_watches(cx);
        self.questions.clear();
        for pane in &mut self.panes {
            pane.loading = None;
            pane.deleting = None;
            // 走到一半断了，重新连上后再列一次。
            pane.loaded &= !std::mem::take(&mut pane.leaving);
        }
        for row in self.rows.iter().filter(|row| row.is_active()) {
            row.meter.stop();
        }
        cx.notify();
    }

    /// 切到这一页。没列过的才列，来回切不会重新加载。
    pub fn shown(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        for side in [Side::Local, Side::Remote] {
            let pane = self.pane(side);
            if !pane.loaded && pane.loading.is_none() {
                let to = pane.at.clone();
                self.go(side, to, window, cx);
            }
        }
    }

    pub fn go(&mut self, side: Side, to: Place, window: &mut Window, cx: &mut Context<Self>) {
        self.load(side, to, true, window, cx);
    }

    fn reload(&mut self, side: Side, window: &mut Window, cx: &mut Context<Self>) {
        let pane = self.pane_mut(side);
        if pane.loading.is_some() {
            // 用户可能正要去别的文件夹，不能抢了。等列完再说。
            pane.stale = true;
            return self.tick(window, cx);
        }
        let at = pane.at.clone();
        self.load(side, at, false, window, cx);
    }

    fn up(&mut self, side: Side, window: &mut Window, cx: &mut Context<Self>) {
        let pane = self.pane_mut(side);
        if let Some(up) = pane.at.parent() {
            pane.reveal = Some(pane.at.clone());
            self.go(side, up, window, cx);
        }
    }

    /// travel 表示是用户要去的，路径栏跟着变；自己刷新的不动路径栏，免得冲掉正在打的字。
    fn load(
        &mut self,
        side: Side,
        to: Place,
        travel: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(lane) = self.browse.clone() else {
            return;
        };
        if side == Side::Remote {
            self.follow_task = None;
        }
        let wanted = to.clone();
        let pane = self.pane_mut(side);
        let sort = pane.sort;
        // 几万个文件排一次要一会儿，也在后台做。
        let opening = files::background(async move {
            let (at, mut entries) = lane.open(to).await?;
            arrange(&mut entries, sort);
            Ok((at, entries))
        });
        pane.stale = false;
        pane.leaving = travel;
        pane.loading = Some(cx.spawn_in(window, async move |this, cx| {
            let found = opening.await;
            let _ = this.update_in(cx, |this, window, cx| {
                let pane = this.pane_mut(side);
                pane.loading = None;
                pane.leaving = false;
                // 列的时候又换了一种排法。
                let resort = pane.sort != sort;
                this.arrived(side, wanted, found, travel, window, cx);
                if resort {
                    let show_hidden = this.show_hidden;
                    let pane = this.pane_mut(side);
                    arrange(&mut pane.all_entries, pane.sort);
                    pane.refresh_visible(show_hidden);
                }
            });
        }));
        cx.notify();
    }

    fn arrived(
        &mut self,
        side: Side,
        wanted: Place,
        found: Result<(Place, Vec<Entry>), Trouble>,
        travel: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let show_hidden = self.show_hidden;
        let pane = self.pane_mut(side);
        pane.loaded = true;
        let at = match found {
            Ok((at, entries)) => {
                pane.all_entries = entries;
                pane.trouble = None;
                at
            }
            Err(why) => {
                pane.all_entries.clear();
                pane.trouble = Some(why);
                wanted
            }
        };
        if at != pane.at {
            pane.picked.clear();
            pane.anchor = None;
            pane.scroll.scroll_to_item(0, ScrollStrategy::Top);
            pane.at = at;
        }
        pane.refresh_visible(show_hidden);
        if let Some(place) = pane.reveal.take()
            && let Some(index) = pane.entries.iter().position(|entry| entry.place == place)
        {
            pane.picked = HashSet::from([place.clone()]);
            pane.anchor = Some(place);
            pane.scroll.scroll_to_item(index, ScrollStrategy::Center);
        }
        if travel {
            let (path, shown) = (pane.path.clone(), pane.at.shown());
            path.update(cx, |path, cx| path.set_value(shown, window, cx));
        }
        cx.notify();
    }

    /// 新建或改名以后：重新列一次，选中那个。
    pub fn reveal(&mut self, side: Side, place: Place, window: &mut Window, cx: &mut Context<Self>) {
        self.pane_mut(side).reveal = Some(place);
        self.reload(side, window, cx);
    }

    pub fn delete(
        &mut self,
        side: Side,
        what: Vec<Entry>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(lane) = self.browse.clone() else {
            return;
        };
        let deleting = files::background(async move { lane.delete(what).await });
        self.pane_mut(side).deleting = Some(cx.spawn_in(window, async move |this, cx| {
            let end = deleting.await;
            let _ = this.update_in(cx, |this, window, cx| {
                this.pane_mut(side).deleting = None;
                if let Err(why) = end {
                    let detail = explain(&why, false);
                    let note = Notification::new()
                        .message(match i18n::live() {
                            Lang::ZhCn => format!("没删掉：{detail}"),
                            Lang::En => format!("Delete failed: {detail}"),
                        })
                        .with_type(NotificationType::Warning);
                    window.push_notification(note, cx);
                }
                this.reload(side, window, cx);
            });
        }));
        cx.notify();
    }

    /// 还有几项在传或者在排队。
    pub fn unfinished(&self) -> usize {
        self.rows.iter().filter(|row| row.is_active()).count()
    }

    pub fn can_send(&self, side: Side) -> bool {
        let other = if side == Side::Local { Side::Remote } else { Side::Local };
        let (from, to) = (self.pane(side), self.pane(other));
        // “此电脑”那一层只有盘符，放不了文件。
        // 正在删东西时也不行：新传上去的可能正好同名，会跟着被删掉。
        !from.picked.is_empty() && from.is_usable() && to.is_usable()
    }

    /// 把这一栏选中的传到另一栏正开着的文件夹里。
    pub fn send(&mut self, side: Side, window: &mut Window, cx: &mut Context<Self>) {
        if !self.can_send(side) {
            return;
        }
        let other = if side == Side::Local { Side::Remote } else { Side::Local };
        let entries = self.pane(side).chosen();
        self.send_entries(entries, other, window, cx);
    }

    /// 把给定条目（支持外部拖入与双栏互拖）传到目标栏当前打开的文件夹。
    pub fn send_entries(
        &mut self,
        entries: Vec<Entry>,
        to_side: Side,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if entries.is_empty() || !self.pane(to_side).is_usable() {
            return;
        }
        let capped = entries.len() > files::Lane::MAX_DROP_ITEMS;
        let to = self.pane(to_side).at.clone();
        let policy = Rc::new(Cell::new(None));
        let claimed = Arc::<Claimed>::default();
        for from in entries.into_iter().take(files::Lane::MAX_DROP_ITEMS) {
            if from.place.side() == to_side {
                continue;
            }
            let id = self.next_row;
            self.next_row += 1;
            self.rows.push(Row {
                id,
                from,
                to: to.clone(),
                meter: Meter::new(0),
                state: State::Active,
                pace: Pace::default(),
                policy: policy.clone(),
                claimed: claimed.clone(),
            });
            self.begin(self.rows.len() - 1, window, cx);
        }
        if capped {
            window.push_notification(
                Notification::new()
                    .message(match i18n::live() {
                        Lang::ZhCn => format!("单次最多拖入 {} 项，超出部分已忽略", files::Lane::MAX_DROP_ITEMS),
                        Lang::En => format!("Up to {} items per drop; extra items were skipped", files::Lane::MAX_DROP_ITEMS),
                    })
                    .with_type(NotificationType::Warning),
                cx,
            );
        }
    }

    /// 编号越来越大，去掉几行也不会乱，所以能很快找到。
    fn find(&self, id: usize) -> Option<usize> {
        find(&self.rows, id)
    }

    fn begin(&mut self, index: usize, window: &mut Window, cx: &mut Context<Self>) {
        let lane = self.moving.clone();
        let row = &mut self.rows[index];
        let id = row.id;
        let Some(lane) = lane else {
            row.state = State::Failed { why: Trouble::Lost, note: None };
            return;
        };
        let meter = Meter::new(row.from.size);
        row.meter = meter.clone();
        row.state = State::Active;
        row.pace = Pace::default();
        let to = row.to.clone();
        let end = transfer::start(Job {
            lane,
            turn: self.turn.clone(),
            from: row.from.clone(),
            to: to.clone(),
            meter: meter.clone(),
            row: id,
            claimed: row.claimed.clone(),
            ask: self.ask.clone(),
        });
        let store = self.left.clone();
        cx.spawn_in(window, async move |this, cx| {
            let end = end.await.unwrap_or(Err(Trouble::Lost));
            // 标签可能已经关了，也要先记下来。
            let left = meter.take_left();
            let note = left_note(&left);
            store.borrow_mut().extend(left);
            let _ = this.update_in(cx, |this, window, cx| {
                this.finished(id, to, end, note, window, cx)
            });
        })
        .detach();
        self.tick(window, cx);
        cx.notify();
    }

    fn finished(
        &mut self,
        id: usize,
        to: Place,
        end: Result<Report, Trouble>,
        note: Option<String>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let lost = self.moving.is_none();
        self.questions.retain(|asked| asked.row != id);
        // 提问时没断，回答前断了的，也算断线。
        if let Some(index) = self.find(id) {
            self.rows[index].state = match end {
                Ok(report) => State::Done(report),
                Err(why) => {
                    let why = if lost && why == Trouble::Stopped { Trouble::Lost } else { why };
                    State::Failed { why, note }
                }
            };
        }
        // 目标文件夹正开着就重新列一次。很多个一起传完时，合成一次。
        let pane = self.pane_mut(to.side());
        pane.stale |= pane.at == to;
        self.tick(window, cx);
        cx.notify();
    }

    pub fn retry(&mut self, id: usize, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(index) = self.find(id) {
            self.rows[index].policy = Rc::default();
            self.begin(index, window, cx);
        }
    }

    pub fn remove(&mut self, id: usize, cx: &mut Context<Self>) {
        self.questions.retain(|asked| asked.row != id);
        self.rows.retain(|row| row.id != id);
        cx.notify();
    }

    /// 有东西在传时，每隔一会儿更新一次画面。都停了就不再动，不费电。
    fn tick(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if std::mem::replace(&mut self.ticking, true) {
            return;
        }
        cx.spawn_in(window, async move |this, cx| {
            loop {
                cx.background_executor().timer(TICK).await;
                let more = this.update_in(cx, |this, window, cx| {
                    let now = Instant::now();
                    for row in this.rows.iter_mut().filter(|row| row.is_active()) {
                        if row.meter.stage() == Stage::Moving {
                            row.pace.mark(now, row.meter.done());
                        }
                    }
                    for side in [Side::Local, Side::Remote] {
                        if this.pane(side).stale && this.pane(side).loading.is_none() {
                            this.reload(side, window, cx);
                        }
                    }
                    cx.notify();
                    this.ticking = this.rows.iter().any(Row::is_active)
                        || this.browse.is_some() && this.panes.iter().any(|pane| pane.stale);
                    this.ticking
                });
                if !matches!(more, Ok(true)) {
                    break;
                }
            }
        })
        .detach();
    }

    fn asked(&mut self, id: usize, question: Question, cx: &mut Context<Self>) {
        // 这一行已经被去掉的，不回答就等于取消。
        let Some(index) = self.find(id) else {
            return;
        };
        match self.rows[index].policy.get() {
            Some(answer) => _ = question.reply.send(answer),
            None => {
                let number = self.next_question;
                self.next_question += 1;
                self.questions.push_back(Asked { number, row: id, question });
            }
        }
        cx.notify();
    }

    /// 回答最前面那个，number 对不上就不理。勾了“都这样处理”，同一批里排着的也一起答了。
    pub fn answer(&mut self, number: usize, answer: Answer, cx: &mut Context<Self>) {
        let Some(asked) = self.questions.pop_front_if(|asked| asked.number == number) else {
            return;
        };
        let _ = asked.question.reply.send(answer);
        let rows = &self.rows;
        let policy = |id: usize| find(rows, id).map(|index| rows[index].policy.clone());
        if self.same_for_all.take() == Some(number)
            && let Some(ours) = policy(asked.row)
        {
            ours.set(Some(answer));
            let (same, rest): (Vec<_>, Vec<_>) = std::mem::take(&mut self.questions)
                .into_iter()
                .partition(|next| policy(next.row).is_some_and(|theirs| Rc::ptr_eq(&theirs, &ours)));
            for next in same {
                let _ = next.question.reply.send(answer);
            }
            self.questions = rest.into();
        }
        cx.notify();
    }

    /// 同名的那个是在上传还是下载时碰到的。
    pub fn asking_about(&self) -> Option<(&Asked, bool)> {
        let asked = self.questions.front()?;
        Some((asked, self.rows[self.find(asked.row)?].is_up()))
    }

    fn click(
        &mut self,
        side: Side,
        index: usize,
        event: &ClickEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        window.focus(&self.focus, cx);
        self.last = side;
        let modifiers = event.modifiers();
        let add = modifiers.secondary(cx);
        let pane = self.pane_mut(side);
        if event.click_count() == 2 && !modifiers.shift && !add {
            if let Some(entry) = pane.entries.get(index) {
                if entry.kind == Kind::Folder {
                    let to = entry.place.clone();
                    self.go(side, to, window, cx);
                } else if entry.kind == Kind::File && !entry.broken_link {
                    cx.emit(Wish::OpenDefault(side, entry.clone()));
                }
            }
            return;
        }
        pane.pick(index, modifiers.shift, add);
        cx.notify();
    }

    /// 全选刚才点过的那一栏。
    fn pick_all(&mut self, cx: &mut Context<Self>) {
        self.pane_mut(self.last).pick_all();
        cx.notify();
    }

    fn sort_by(&mut self, side: Side, column: Column, cx: &mut Context<Self>) {
        let show_hidden = self.show_hidden;
        let pane = self.pane_mut(side);
        pane.sort = (column, pane.sort.0 == column && !pane.sort.1);
        arrange(&mut pane.all_entries, pane.sort);
        pane.refresh_visible(show_hidden);
        cx.notify();
    }

    fn render_pane(&self, side: Side, cx: &mut Context<Self>) -> Div {
        let p = theme::current(cx);
        let pane = self.pane(side);
        let chosen = pane.picked.len();
        let (sign, tone, title) = match side {
            Side::Local => ("monitor", p.text_2, i18n::tr("本地文件", "Local Files").into()),
            Side::Remote => ("server", p.primary, self.title.clone()),
        };
        let idle = pane.is_usable();
        let key = side as usize;
        let wish = |make: fn(Side) -> Wish| {
            cx.listener(move |_, _: &ClickEvent, _, cx| cx.emit(make(side)))
        };
        let cur_path = pane.at.shown();
        let bookmarked = match side {
            Side::Local => self.local_bookmarks.iter().any(|b| b == &cur_path),
            Side::Remote => self.remote_bookmarks.iter().any(|b| b == &cur_path),
        };
        let follow_on = self.follow_terminal;
        let entity_id = cx.entity_id();
        let pose_count = {
            #[cfg(feature = "selftest")]
            {
                self.pose_drop_veil.filter(|(s, _)| *s == side).map(|(_, n)| n)
            }
            #[cfg(not(feature = "selftest"))]
            {
                None
            }
        };
        let active_drop_count = pose_count.or_else(|| {
            if cx.has_active_drag() {
                self.hover_drop.filter(|(s, _)| *s == side).map(|(_, n)| n)
            } else {
                None
            }
        });
        let primary_color = p.primary;
        let card_el = card(p)
            .id(("pane-card", key))
            .relative()
            .flex_1()
            .min_w_0()
            .overflow_hidden()
            .when(active_drop_count.is_some(), |this| {
                this.border_2().border_color(rgb(p.primary))
            })
            .drag_over::<PaneDrag>(move |style, drag, _, _| {
                if drag.files_id == entity_id && drag.from_side != side && idle {
                    style.border_2().border_color(rgb(primary_color))
                } else {
                    style
                }
            })
            .on_drag_move::<PaneDrag>(cx.listener(move |this, ev: &gpui::DragMoveEvent<PaneDrag>, _, cx| {
                let drag = ev.drag(cx);
                let ok = drag.files_id == entity_id
                    && drag.from_side != side
                    && this.pane(side).is_usable();
                let inside = ev.bounds.contains(&ev.event.position);
                let next = if ok && inside {
                    Some((side, drag.entries.len()))
                } else if this.hover_drop.is_some_and(|(s, _)| s == side) {
                    None
                } else {
                    return;
                };
                if this.hover_drop != next {
                    this.hover_drop = next;
                    cx.notify();
                }
            }))
            .on_drop::<PaneDrag>(cx.listener(move |this, drag: &PaneDrag, window, cx| {
                this.hover_drop = None;
                if drag.files_id == entity_id && drag.from_side != side {
                    this.send_entries(drag.entries.to_vec(), side, window, cx);
                }
                cx.notify();
            }))
            .when(side == Side::Remote, |this| {
                this.drag_over::<ExternalPaths>(move |style, _, _, _| {
                    if idle {
                        style.border_2().border_color(rgb(primary_color))
                    } else {
                        style
                    }
                })
                .on_drag_move::<ExternalPaths>(cx.listener(
                    move |this, ev: &gpui::DragMoveEvent<ExternalPaths>, _, cx| {
                        let count = ev.drag(cx).paths().len();
                        let ok = count > 0 && this.pane(Side::Remote).is_usable();
                        let inside = ev.bounds.contains(&ev.event.position);
                        let next = if ok && inside {
                            Some((Side::Remote, count))
                        } else if this.hover_drop.is_some_and(|(s, _)| s == Side::Remote) {
                            None
                        } else {
                            return;
                        };
                        if this.hover_drop != next {
                            this.hover_drop = next;
                            cx.notify();
                        }
                    },
                ))
                .on_drop::<ExternalPaths>(cx.listener(
                    move |this, paths: &ExternalPaths, window, cx| {
                        this.hover_drop = None;
                        let list = paths.paths().to_vec();
                        if list.is_empty() || !this.pane(Side::Remote).is_usable() {
                            cx.notify();
                            return;
                        }
                        cx.spawn_in(window, async move |this, cx| {
                            let (entries, truncated) = files::Lane::entries_from_local_paths(list).await;
                            let _ = this.update_in(cx, |this, window, cx| {
                                if truncated {
                                    window.push_notification(
                                        Notification::new()
                                            .message(match i18n::live() {
                                                Lang::ZhCn => format!(
                                                    "单次最多拖入 {} 项，超出部分已忽略",
                                                    files::Lane::MAX_DROP_ITEMS
                                                ),
                                                Lang::En => format!(
                                                    "Up to {} items per drop; extra items were skipped",
                                                    files::Lane::MAX_DROP_ITEMS
                                                ),
                                            })
                                            .with_type(NotificationType::Warning),
                                        cx,
                                    );
                                }
                                this.send_entries(entries, Side::Remote, window, cx);
                            });
                        })
                        .detach();
                        cx.notify();
                    },
                ))
            })
            .when(side == Side::Local, |this| {
                this.on_drop::<ExternalPaths>(cx.listener(
                    move |this, paths: &ExternalPaths, window, cx| {
                        this.hover_drop = None;
                        if !this.pane(Side::Local).is_usable() {
                            return;
                        }
                        if let [only] = paths.paths() {
                            let only = only.clone();
                            let only_bg = only.clone();
                            cx.spawn_in(window, async move |this, cx| {
                                let is_dir = files::background(async move { Ok(only_bg.is_dir()) })
                                    .await
                                    .unwrap_or(false);
                                if is_dir {
                                    let _ = this.update_in(cx, |this, window, cx| {
                                        if this.pane(Side::Local).is_usable() {
                                            this.go(Side::Local, Place::Local(only), window, cx);
                                        }
                                    });
                                }
                            })
                            .detach();
                        }
                    },
                ))
            })
            .child(
                row()
                    .flex_none()
                    .h(px(44.))
                    .pl(px(14.))
                    .pr(px(8.))
                    .gap(px(4.))
                    .child(icon(sign, 16., tone))
                    .child(
                        text(title, 13.5, p.text)
                            .font_weight(FontWeight::SEMIBOLD)
                            .flex_1()
                            .min_w_0()
                            .truncate(),
                    )
                    .when(side == Side::Remote && self.has_terminal, |this| {
                        let fg = if follow_on { p.primary } else { p.text_2 };
                        this.child(
                            clickable(
                                p,
                                row()
                                    .id("follow-term")
                                    .flex_none()
                                    .h(px(24.))
                                    .px(px(7.))
                                    .mr(px(2.))
                                    .gap(px(4.))
                                    .rounded(px(6.))
                                    .bg(rgb(if follow_on { p.active } else { p.badge }))
                                    .child(icon("link-2", 12., fg))
                                    .child(text(
                                        i18n::tr("跟随终端", "Follow Term"),
                                        11.,
                                        fg,
                                    )),
                            )
                            .on_click(cx.listener(|_, _, _, cx| cx.emit(Wish::ToggleFollowTerminal))),
                        )
                    })
                    .child(tool(p, ("new-file", key), "file-plus", idle, wish(Wish::NewFile)))
                    .child(tool(p, ("new", key), "folder-plus", idle, wish(Wish::NewFolder)))
                    .child(
                        clickable(
                            p,
                            icon_button_in(
                                p,
                                ("hidden", key),
                                if self.show_hidden { "eye" } else { "eye-off" },
                                15.,
                                self.show_hidden,
                            ),
                        )
                        .tooltip(|window, cx| {
                            gpui_component::tooltip::Tooltip::new(i18n::tr(
                                "显示或隐藏隐藏文件（以 . 开头或 Windows 隐藏属性）",
                                "Show or hide hidden files (dotfiles & Windows hidden)",
                            ))
                            .build(window, cx)
                        })
                        .on_click(cx.listener(|_, _, _, cx| cx.emit(Wish::ToggleHidden))),
                    )
                    .child(tool(p, ("rename", key), "pencil", idle && chosen == 1, wish(Wish::Rename)))
                    .child(tool(p, ("trash", key), "trash", idle && chosen > 0, wish(Wish::Delete))),
            )
            .child(
                row()
                    .flex_none()
                    .h(px(38.))
                    .px(px(12.))
                    .pb(px(10.))
                    .gap(px(5.))
                    .child(tool(
                        p,
                        ("up", key),
                        "arrow-up",
                        pane.loaded && pane.at.parent().is_some(),
                        cx.listener(move |this, _, window, cx| this.up(side, window, cx)),
                    ))
                    .child(
                        div().flex_1().min_w_0().child(
                            gpui::Styled::h(Input::new(&pane.path).small(), px(28.))
                                .bg(rgb(p.field))
                                .font_family(MONO)
                                .text_size(px(12.))
                                .text_color(rgb(p.text_2)),
                        ),
                    )
                    .child(
                        clickable(
                            p,
                            icon_button_in(p, ("bookmark", key), "bookmark", 15., bookmarked),
                        )
                        .tooltip(|window, cx| {
                            gpui_component::tooltip::Tooltip::new(i18n::tr(
                                "路径收藏夹（书签）",
                                "Path Bookmarks",
                            ))
                            .build(window, cx)
                        })
                        .on_click(cx.listener(move |_, event: &ClickEvent, _, cx| {
                            cx.emit(Wish::Bookmarks(side, event.position()))
                        })),
                    )
                    .child(tool(
                        p,
                        ("reload", key),
                        "refresh-cw",
                        pane.loaded,
                        cx.listener(move |this, _, window, cx| {
                            let at = this.pane(side).at.clone();
                            this.go(side, at, window, cx)
                        }),
                    )),
            )
            .child(self.render_head(side, cx))
            .child(
                div()
                    .id(("body", key))
                    .relative()
                    .flex_1()
                    .min_h_0()
                    .pt(px(4.))
                    // 空白处点一下取消选择，右键是新建文件夹。
                    .on_click(cx.listener(move |this, _, window, cx| {
                        window.focus(&this.focus, cx);
                        this.last = side;
                        this.pane_mut(side).picked.clear();
                        cx.notify();
                    }))
                    .on_mouse_down(
                        MouseButton::Right,
                        cx.listener(move |this, event: &MouseDownEvent, _, cx| {
                            this.pane_mut(side).picked.clear();
                            cx.emit(Wish::Menu(side, event.position));
                            cx.notify();
                        }),
                    )
                    .child(self.render_body(side, cx)),
            )
            .child(self.render_foot(side, cx))
            .when_some(active_drop_count, |this, count| {
                let (ico, heading, sub) = match side {
                    Side::Remote => (
                        "upload",
                        match i18n::live() {
                            Lang::ZhCn => format!("松开鼠标上传至 {cur_path}"),
                            Lang::En => format!("Drop to upload to {cur_path}"),
                        },
                        match i18n::live() {
                            Lang::ZhCn => format!("待传 {count} 项 · 支持访达 / 资源管理器直拖与双栏互拖"),
                            Lang::En => format!("{count} item(s) · OS file drop & cross-pane drag supported"),
                        },
                    ),
                    Side::Local => (
                        "download",
                        match i18n::live() {
                            Lang::ZhCn => format!("松开鼠标下载至 {cur_path}"),
                            Lang::En => format!("Drop to download to {cur_path}"),
                        },
                        match i18n::live() {
                            Lang::ZhCn => format!("待传 {count} 项 · 同名冲突按策略询问"),
                            Lang::En => format!("{count} item(s) · prompts on name conflicts"),
                        },
                    ),
                };
                this.child(
                    row()
                        .absolute()
                        .left(px(10.))
                        .right(px(10.))
                        .bottom(px(50.))
                        .p(px(12.))
                        .gap(px(12.))
                        .rounded(px(10.))
                        .bg(rgb(p.active))
                        .border_1()
                        .border_color(rgb(p.primary))
                        .shadow(shadow(p.shadow_dialog, 4., 16.))
                        .child(
                            row()
                                .flex_none()
                                .size(px(36.))
                                .rounded(px(9.))
                                .bg(rgb(p.primary_b))
                                .justify_center()
                                .child(icon(ico, 18., ON_PRIMARY)),
                        )
                        .child(
                            col()
                                .flex_1()
                                .min_w_0()
                                .gap(px(2.))
                                .child(
                                    text(heading, 13., p.primary)
                                        .font_weight(FontWeight::SEMIBOLD)
                                        .truncate(),
                                )
                                .child(text(sub, 11., p.text_2).truncate()),
                        ),
                )
            });
        div().flex_1().min_w_0().flex().child(card_el)
    }

    fn render_head(&self, side: Side, cx: &mut Context<Self>) -> Div {
        let p = theme::current(cx);
        let (by, down) = self.pane(side).sort;
        let hover_text = p.text;
        let head = |key: &'static str, column: Column, label: &'static str| {
            row()
                .id((key, side as usize))
                .gap(px(3.))
                .cursor_pointer()
                .hover(move |style| style.text_color(rgb(hover_text)))
                .child(text(label, 11.5, p.text_3))
                .when(by == column && (down || column != Column::Name), |this| {
                    this.child(icon(if down { "chevron-down" } else { "chevron-up" }, 12., p.text_3))
                })
                .on_click(cx.listener(move |this, _, _, cx| this.sort_by(side, column, cx)))
        };
        columns(
            head("col-name", Column::Name, i18n::tr("名称", "Name")),
            head("col-size", Column::Size, i18n::tr("大小", "Size")).justify_end(),
            head("col-perm", Column::Permissions, i18n::tr("权限", "Perms")).justify_center(),
            head("col-mod", Column::Modified, i18n::tr("修改时间", "Modified")).justify_end(),
        )
        .flex_none()
        .h(px(26.))
        .mx(px(8.))
        .border_b_1()
        .border_color(rgb(p.line))
    }

    fn render_body(&self, side: Side, cx: &mut Context<Self>) -> AnyElement {
        let p = theme::current(cx);
        let pane = self.pane(side);
        let say = |sign: &'static str, tone: u32, what: String| {
            col()
                .size_full()
                .items_center()
                .justify_center()
                .gap(px(8.))
                .px(px(24.))
                .child(icon(sign, 26., tone))
                .child(text(what, 12.5, p.text_2).text_center())
                .into_any_element()
        };
        if let Some(why) = &pane.trouble {
            return say("triangle-alert", p.danger, explain(why, true));
        }
        if !pane.loaded {
            if side == Side::Remote && self.browse.is_none() {
                return say("wifi-off", p.text_3, i18n::tr("未连接到服务器", "Not connected to server").into());
            }
            return row()
                .size_full()
                .justify_center()
                .gap(px(8.))
                .child(Spinner::new().small())
                .child(text(i18n::tr("正在打开", "Loading…"), 12.5, p.text_2))
                .into_any_element();
        }
        if pane.entries.is_empty() {
            return say("folder-open", p.text_3, copy::get().folder_empty.into());
        }
        let list = uniform_list(
            ("list", side as usize),
            pane.entries.len(),
            cx.processor(move |this, range: std::ops::Range<usize>, _, cx| {
                let chosen_arc: Arc<[Entry]> = if this.pane(side).picked.is_empty() {
                    Arc::from([])
                } else {
                    Arc::from(this.pane(side).chosen())
                };
                range
                    .map(|index| this.render_entry(side, index, &chosen_arc, cx))
                    .collect()
            }),
        )
        .size_full()
        .track_scroll(&pane.scroll);
        div()
            .size_full()
            .child(list)
            .child(Scrollbar::vertical(&pane.scroll).viewport_from_layout())
            .into_any_element()
    }

    fn render_entry(
        &self,
        side: Side,
        index: usize,
        chosen_arc: &Arc<[Entry]>,
        cx: &mut Context<Self>,
    ) -> Div {
        let p = theme::current(cx);
        let pane = self.pane(side);
        let entry = &pane.entries[index];
        let on = |index: Option<usize>| {
            index
                .and_then(|index| pane.entries.get(index))
                .is_some_and(|entry| pane.picked.contains(&entry.place))
        };
        let picked = on(Some(index));
        let tone = if picked { p.text_2 } else { p.text_3 };
        let (sign, color) = if entry.broken_link {
            ("file-symlink", p.danger)
        } else {
            picture(p, entry)
        };
        let bytes = if entry.kind == Kind::File { size(entry.size) } else { "—".into() };
        let perm_text = files::format_mode(entry.mode, entry.broken_link);
        let perm_color = if entry.broken_link { p.danger_text } else { tone };
        let link_target = entry.link_target.clone();
        let tooltip_text = link_target
            .as_ref()
            .map(|target| format!("{} → {target}", entry.name));
        let tile_hover = p.tile;
        let has_sym = entry.broken_link || link_target.is_some();
        let line = columns(
            row()
                .gap(px(6.))
                .min_w_0()
                .overflow_hidden()
                .child(icon(sign, 15., color))
                .child(
                    text(entry.name.clone(), 12.5, p.text)
                        .when(has_sym, |this| {
                            this.flex_none()
                                .max_w(px(if entry.broken_link { 108. } else { 122. }))
                        })
                        .when(!has_sym, |this| this.flex_1().min_w_0())
                        .truncate(),
                )
                .when(entry.broken_link, |this| {
                    this.child(
                        row()
                            .flex_none()
                            .h(px(16.))
                            .px(px(4.))
                            .rounded(px(4.))
                            .bg(rgb(p.danger_soft))
                            .child(text(i18n::tr("断链", "Broken"), 10., p.danger_text)),
                    )
                })
                .when_some(link_target, |this, target| {
                    this.child(
                        text(format!("→ {target}"), 10.5, p.text_3)
                            .font_family(MONO)
                            .flex_1()
                            .min_w_0()
                            .truncate(),
                    )
                }),
            text(bytes, 11.5, tone).text_right(),
            text(perm_text, 10.5, perm_color).font_family(MONO).text_center(),
            text(time(entry.modified), 11.5, tone).text_right(),
        )
        .id(("entry", index))
        .h(px(ROW))
        .when_some(tooltip_text, |this, tip| {
            this.tooltip(move |window, cx| {
                gpui_component::tooltip::Tooltip::new(tip.clone()).build(window, cx)
            })
        })
        .map(|this| match picked {
            // 连着选中的几行拼成一整块，只有两头是圆角。
            true => this
                .bg(rgb(p.active))
                .when(!on(index.checked_sub(1)), |this| this.rounded_t(px(6.)))
                .when(!on(Some(index + 1)), |this| this.rounded_b(px(6.))),
            false => this.rounded(px(6.)).hover(move |style| style.bg(rgb(tile_hover))),
        })
        .on_click(cx.listener(move |this, event: &ClickEvent, window, cx| {
            cx.stop_propagation();
            this.click(side, index, event, window, cx)
        }))
        .on_mouse_down(
            MouseButton::Right,
            cx.listener(move |this, event: &MouseDownEvent, _, cx| {
                cx.stop_propagation();
                let pane = this.pane_mut(side);
                let Some(place) = pane.entries.get(index).map(|entry| entry.place.clone()) else {
                    return;
                };
                if !pane.picked.contains(&place) {
                    pane.pick(index, false, false);
                }
                cx.emit(Wish::Menu(side, event.position));
                cx.notify();
            }),
        );
        let drag_payload = pane.is_usable().then(|| PaneDrag {
            files_id: cx.entity_id(),
            from_side: side,
            entries: if picked {
                chosen_arc.clone()
            } else {
                Arc::from([entry.clone()])
            },
        });
        let line = line
            .when_some(drag_payload, |this, payload| {
                this.on_drag(payload, |drag, _, _, cx| cx.new(|_| DragGhostView::new(drag)))
            });
        div().w_full().px(px(8.)).child(line)
    }

    fn render_foot(&self, side: Side, cx: &mut Context<Self>) -> Div {
        let p = theme::current(cx);
        let pane = self.pane(side);
        // 每次刷新都会算，只数，不把清单复制一遍。
        let (mut files, mut bytes) = (0, 0);
        if !pane.picked.is_empty() {
            for entry in &pane.entries {
                if entry.kind == Kind::File && pane.picked.contains(&entry.place) {
                    files += 1;
                    bytes += entry.size;
                }
            }
        }
        let (count, tone) = match pane.picked.len() {
            _ if pane.deleting.is_some() => (i18n::tr("正在删除", "Deleting…").into(), p.text_2),
            _ if pane.trouble.is_some() || !pane.loaded => (String::new(), p.text_3),
            0 => {
                let hidden = pane.all_entries.len().saturating_sub(pane.entries.len());
                let lbl = if hidden > 0 {
                    match i18n::live() {
                        Lang::ZhCn => format!("共 {} 项（已隐藏 {hidden}）", pane.entries.len()),
                        Lang::En => format!("{} ({hidden} hidden)", i18n::count_files_word(pane.entries.len())),
                    }
                } else {
                    match i18n::live() {
                        Lang::ZhCn => format!("共 {} 项", pane.entries.len()),
                        Lang::En => i18n::count_files_word(pane.entries.len()),
                    }
                };
                (lbl, p.text_3)
            }
            // 只选了文件夹时不知道多大，不写。
            some if files == 0 => (
                match i18n::live() {
                    Lang::ZhCn => format!("选中 {some} 项"),
                    Lang::En => format!("{some} selected"),
                },
                p.text_2,
            ),
            some => (
                match i18n::live() {
                    Lang::ZhCn => format!("选中 {some} 项，共 {}", size(bytes)),
                    Lang::En => format!("{some} selected, {}", size(bytes)),
                },
                p.text_2,
            ),
        };
        let (btn_id, label, sign) = match side {
            Side::Local => ("send-local", i18n::tr("上传", "Upload"), "upload"),
            Side::Remote => ("send-remote", i18n::tr("下载", "Download"), "download"),
        };
        let send = button(btn_id, label).icon(sign).primary().small();
        let send = match self.can_send(side) {
            true => send.on_click(cx.listener(move |this, _, window, cx| this.send(side, window, cx))),
            false => send,
        };
        row()
            .flex_none()
            .h(px(44.))
            .pl(px(18.))
            .pr(px(12.))
            .justify_between()
            .border_t_1()
            .border_color(rgb(p.line))
            .child(text(count, 12., tone))
            .child(send.build(p))
    }

    fn render_transfers(&self, cx: &mut Context<Self>) -> Div {
        let p = theme::current(cx);
        let mut order: Vec<_> = (0..self.rows.len()).collect();
        order.sort_by_key(|index| self.rows[*index].rank());
        let done = self.rows.iter().any(Row::is_done);
        let list = uniform_list(
            "transfers",
            order.len(),
            cx.processor(move |this, range: std::ops::Range<usize>, _, cx| {
                // 排好序以后列表可能又短了，取不到就不画。
                let at = |line: usize| Some((line, this.rows.get(*order.get(line)?)?));
                range.filter_map(at).map(|(line, row)| this.render_row(line, row, cx)).collect()
            }),
        )
        .size_full()
        .track_scroll(&self.list);
        card(p)
            .flex_none()
            .h(px(196.))
            .overflow_hidden()
            .child(
                row()
                    .flex_none()
                    .h(px(40.))
                    .pl(px(16.))
                    .pr(px(12.))
                    .gap(px(8.))
                    .child(icon("arrow-up-down", 16., p.primary))
                    .child(text(i18n::tr("传输列表", "Transfers"), 13.5, p.text).font_weight(FontWeight::SEMIBOLD))
                    .child(badge(p, self.rows.len().to_string(), false))
                    .child(div().flex_1())
                    .when(done, |this| {
                        this.child(
                            clickable(p, row().id("tidy").h(px(26.)).px(px(8.)).rounded(px(6.)))
                                .child(text(i18n::tr("清除已完成", "Clear Completed"), 12., p.text_2))
                                .on_click(cx.listener(|this, _, _, cx| {
                                    this.rows.retain(|row| !row.is_done());
                                    cx.notify();
                                })),
                        )
                    }),
            )
            .child(
                div()
                    .relative()
                    .flex_1()
                    .min_h_0()
                    .child(list)
                    .child(Scrollbar::vertical(&self.list).viewport_from_layout()),
            )
    }

    fn render_row(&self, line: usize, item: &Row, cx: &mut Context<Self>) -> Div {
        let p = theme::current(cx);
        let id = item.id;
        let (sign, way) = if item.is_up() {
            ("arrow-up", i18n::tr("上传", "Upload"))
        } else {
            ("arrow-down", i18n::tr("下载", "Download"))
        };
        let wide = |sign: Option<&'static str>, tone: u32, what: String| {
            row()
                .flex_1()
                .min_w_0()
                .gap(px(7.))
                .children(sign.map(|sign| icon(sign, 15., tone)))
                .child(text(what, 12., tone).flex_1().min_w_0().truncate())
        };
        let failed = |why: String| {
            wide(
                Some("triangle-alert"),
                p.danger_text,
                match i18n::live() {
                    Lang::ZhCn => format!("失败：{why}"),
                    Lang::En => format!("Failed: {why}"),
                },
            )
        };
        // 失败原因可能比较长，鼠标停上去看全。
        let mut full = None;
        let waiting = self.questions.iter().any(|asked| asked.row == id);
        let body = match &item.state {
            State::Active if waiting => wide(
                None,
                p.text_2,
                i18n::tr("有同名文件，等你选", "Name conflict — awaiting choice").into(),
            ),
            State::Active => match item.meter.stage() {
                Stage::Waiting => wide(None, p.text_3, i18n::tr("排队中", "Queued").into()),
                Stage::Counting => wide(None, p.text_3, i18n::tr("正在清点", "Scanning…").into()),
                Stage::Moving => self.render_progress(p, item),
            },
            State::Done(report) => match &report.first {
                Some((name, why)) => {
                    let why = explain(why, !item.is_up());
                    let why = match i18n::live() {
                        Lang::ZhCn => format!("{} 个没传成，{name}：{why}", report.failed),
                        Lang::En => format!("{} failed, {name}: {why}", report.failed),
                    };
                    full = Some(why.clone());
                    failed(why)
                }
                None if report.sent == 0 && report.skipped > 0 => {
                    wide(None, p.text_3, i18n::tr("已跳过", "Skipped").into())
                }
                None => {
                    let mut what = match report.odd {
                        0 => i18n::tr("已完成", "Completed").to_string(),
                        odd => copy::get().files_odd.replace("{n}", &odd.to_string()),
                    };
                    if report.skipped > 0 {
                        what += &match i18n::live() {
                            Lang::ZhCn => format!("，跳过 {} 个同名的", report.skipped),
                            Lang::En => format!(", skipped {} existing", report.skipped),
                        };
                    }
                    wide(Some("circle-check"), p.ok_text, what)
                }
            },
            State::Failed { note: Some(note), .. } => {
                full = Some(note.clone());
                failed(note.clone())
            }
            State::Failed { why, .. } => {
                let why = explain(why, !item.is_up());
                full = Some(why.clone());
                failed(why)
            }
        };
        let again = matches!(item.rank(), 1);
        let line = row()
            .id(("row", id))
            .h(px(ROW))
            .pl(px(10.))
            .pr(px(4.))
            .gap(px(12.))
            .rounded(px(6.))
            .when(line % 2 == 1, |this| this.bg(rgb(p.row_alt)))
            .when_some(full, |this, full| {
                this.tooltip(move |window, cx| {
                    gpui_component::tooltip::Tooltip::new(full.clone()).build(window, cx)
                })
            })
            .child(
                row()
                    .flex_none()
                    .w(px(92.))
                    .gap(px(5.))
                    .child(icon(sign, 14., p.primary))
                    .child(text(way, 12., p.text_2)),
            )
            .child(text(item.from.name.clone(), 12.5, p.text).flex_none().w(px(190.)).truncate())
            .child(body)
            .child(
                row()
                    .flex_none()
                    .w(px(56.))
                    .justify_end()
                    .when(again, |this| {
                        this.child(tool(
                            p,
                            ("again", id),
                            "rotate-cw",
                            // 那边正在删东西，等删完再重传。
                            self.pane(item.to.side()).deleting.is_none(),
                            cx.listener(move |this, _, window, cx| this.retry(id, window, cx)),
                        ))
                    })
                    .child(tool(
                        p,
                        ("drop", id),
                        "x",
                        true,
                        cx.listener(move |this, _, _, cx| this.remove(id, cx)),
                    )),
            );
        div().w_full().px(px(8.)).child(line)
    }

    fn render_progress(&self, p: &Palette, item: &Row) -> Div {
        let (done, total) = (item.meter.done(), item.meter.total());
        // 空文件一眨眼就传完，不用算。
        let part = if total == 0 { 1. } else { (done as f32 / total as f32).min(1.) };
        let speed = item.pace.speed().map(|speed| format!("{}/s", size(speed)));
        let number = |width: f32, what: String, tone: u32| {
            text(what, 12., tone).flex_none().w(px(width)).text_right()
        };
        row()
            .flex_1()
            .min_w_0()
            .gap(px(12.))
            .child(
                div().flex_1().h(px(6.)).rounded(px(3.)).bg(rgb(p.chart_track)).child(
                    div().h_full().rounded(px(3.)).bg(rgb(p.chart_cpu)).w(gpui::relative(part)),
                ),
            )
            // 没真传完就不写 100%。
            .child(number(44., format!("{:.0}%", (part * 100.).floor()), p.text_2))
            .child(number(124., amount(done, total), p.text_3))
            .child(number(78., speed.unwrap_or_default(), p.text_2))
    }
}


/// 四列：名字占剩下的，大小、权限和时间定宽。
fn columns(
    name: impl IntoElement,
    size: impl IntoElement,
    perms: impl IntoElement,
    time: impl IntoElement,
) -> Div {
    row()
        .px(px(8.))
        .gap(px(6.))
        .child(div().flex_1().min_w_0().child(name))
        .child(div().flex_none().w(px(58.)).child(size))
        .child(div().flex_none().w(px(78.)).child(perms))
        .child(div().flex_none().w(px(80.)).child(time))
}

/// 小图标按钮，现在不能用就变灰。
fn tool(
    p: &Palette,
    id: impl Into<gpui::ElementId>,
    name: &str,
    on: bool,
    go: impl Fn(&ClickEvent, &mut Window, &mut App) + 'static,
) -> Stateful<Div> {
    let this = icon_button(p, id, name, 16.);
    if on { clickable(p, this).on_click(go) } else { this.opacity(0.4).cursor_not_allowed() }
}

impl Files {
    fn render_watch_bar(&self, cx: &mut Context<Self>) -> Div {
        let p = theme::current(cx);
        let first_label = self.watches.first().map(|w| w.editor_label.as_str());
        let same_editor = self
            .watches
            .iter()
            .all(|w| Some(w.editor_label.as_str()) == first_label);
        let editor_label = if same_editor {
            first_label.unwrap_or("External")
        } else {
            i18n::tr("外部编辑器", "External")
        };
        let n = self.watches.len();
        let has_conflict = self.watches.iter().any(|w| w.status == WatchStatus::Conflict);
        let heading = match i18n::live() {
            Lang::ZhCn => format!("外部监听 ({editor_label} · {n})"),
            Lang::En => format!("External Watch ({editor_label} · {n})"),
        };
        card(p)
            .flex_none()
            .h(px(40.))
            .px(px(12.))
            .flex_row()
            .items_center()
            .gap(px(8.))
            .overflow_hidden()
            .child(icon("square-pen", 15., p.primary))
            .child(text(heading, 12., p.text).font_weight(FontWeight::SEMIBOLD).flex_none())
            .child(
                row()
                    .flex_1()
                    .min_w_0()
                    .gap(px(6.))
                    .overflow_hidden()
                    .children(self.watches.iter().map(|w| {
                        let (ico, bg, fg, msg) = match &w.status {
                            WatchStatus::Watching => (
                                "eye",
                                p.badge,
                                p.text_2,
                                match i18n::live() {
                                    Lang::ZhCn => format!("{} · 监听中", w.name),
                                    Lang::En => format!("{} · watching", w.name),
                                },
                            ),
                            WatchStatus::Syncing => (
                                "refresh-cw",
                                p.active,
                                p.primary,
                                match i18n::live() {
                                    Lang::ZhCn => format!("{} · 回传中", w.name),
                                    Lang::En => format!("{} · syncing", w.name),
                                },
                            ),
                            WatchStatus::Synced(t) => (
                                "circle-check",
                                p.ok_soft,
                                p.ok_text,
                                match i18n::live() {
                                    Lang::ZhCn => format!("{} · {t} 已回传", w.name),
                                    Lang::En => format!("{} · synced {t}", w.name),
                                },
                            ),
                            WatchStatus::Conflict => (
                                "triangle-alert",
                                p.warn_soft,
                                p.warn_text,
                                match i18n::live() {
                                    Lang::ZhCn => format!("{} · 远端已被修改", w.name),
                                    Lang::En => format!("{} · remote changed", w.name),
                                },
                            ),
                            WatchStatus::Failed(why) => (
                                "triangle-alert",
                                p.danger_soft,
                                p.danger_text,
                                format!("{} · {why}", w.name),
                            ),
                        };
                        let w_id = w.id;
                        row()
                            .flex_none()
                            .max_w(px(250.))
                            .h(px(22.))
                            .pl(px(7.))
                            .pr(px(3.))
                            .gap(px(4.))
                            .rounded(px(5.))
                            .bg(rgb(bg))
                            .child(icon(ico, 11., fg))
                            .child(text(msg, 11., fg).truncate())
                            .child(
                                div()
                                    .id(("watch-pill-stop", w_id))
                                    .flex_none()
                                    .size(px(15.))
                                    .rounded(px(3.))
                                    .flex()
                                    .items_center()
                                    .justify_center()
                                    .cursor_pointer()
                                    .hover(|s| s.opacity(0.65))
                                    .on_click(cx.listener(move |this, _: &ClickEvent, _, cx| {
                                        this.stop_watch(w_id, cx)
                                    }))
                                    .child(icon("x", 9.5, fg)),
                            )
                    })),
            )
            .when(has_conflict, |this| {
                this.child(
                    button("watch-overwrite", i18n::tr("确认覆盖", "Overwrite"))
                        .small()
                        .danger()
                        .on_click(cx.listener(|this, _, window, cx| {
                            this.resolve_watch_conflicts(window, cx)
                        }))
                        .build(p),
                )
            })
            .child(
                button("watch-stop", i18n::tr("停止监听", "Stop Watch"))
                    .small()
                    .on_click(cx.listener(|this, _, _, cx| this.stop_all_watches(cx)))
                    .build(p),
            )
    }
}

impl Render for Files {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let p = theme::current(cx);
        col()
            .track_focus(&self.focus)
            .key_context("SshFiles")
            .on_action(cx.listener(|this, _: &PickAll, _, cx| this.pick_all(cx)))
            .size_full()
            .gap(px(12.))
            .p(px(12.))
            .bg(rgb(p.page))
            .when(!self.watches.is_empty(), |this| this.child(self.render_watch_bar(cx)))
            .child(
                row()
                    .flex_1()
                    .min_h_0()
                    .items_stretch()
                    .gap(px(12.))
                    .child(self.render_pane(Side::Local, cx))
                    .child(self.render_pane(Side::Remote, cx)),
            )
            .when(!self.rows.is_empty(), |this| this.child(self.render_transfers(cx)))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sizes_read_like_the_drafts() {
        const KB: f64 = 1024.;
        const MB: f64 = 1024. * KB;
        for (bytes, want) in [
            (0., "0 B"),
            (999., "999 B"),
            (1023., "1.0 KB"),
            (2. * KB, "2.0 KB"),
            (8.2 * KB, "8.2 KB"),
            (36. * KB, "36 KB"),
            (999.6 * KB, "1.0 MB"),
            (48.6 * MB, "48.6 MB"),
            (99.97 * MB, "100 MB"),
            (312. * MB, "312 MB"),
            (1024. * MB, "1.0 GB"),
        ] {
            assert_eq!(size(bytes as u64), want);
        }
        assert_eq!(amount((22.8 * MB) as u64, (48.6 * MB) as u64), "22.8 / 48.6 MB");
        assert_eq!(amount((193. * MB) as u64, (312. * MB) as u64), "193 / 312 MB");
        assert_eq!(amount(9, 5), "5 / 5 B");
    }

    #[test]
    fn speed_follows_the_last_few_seconds() {
        let start = Instant::now();
        let mut pace = Pace::default();
        assert_eq!(pace.speed(), None);
        for second in 0..10 {
            // 前 5 秒每秒 100，后面停住了。
            pace.mark(start + Duration::from_secs(second), second.min(5) * 100);
        }
        assert_eq!(pace.speed(), Some(0));
    }
}
