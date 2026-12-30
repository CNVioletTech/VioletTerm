//! 多执行（方案 C）：底部群发命令栏为主，可选实时同步键盘输入。
//! - 仅保存在当前窗口内存中，不落盘、不进云同步，重启默认关闭防误发；
//! - 仅面向带终端的标签页（SSH、本地终端、Telnet、串口），纯 SFTP 和 RDP 不列出，已断开置灰跳过；
//! - 处于 ALT_SCREEN / MOUSE_MODE（vim、top 等）的标签页自动跳过，绝不把命令敲进编辑器。

use super::*;
use crate::{
    copy,
    i18n::{self, Lang},
    term_view::{SyncOutcome, UserInput},
    theme,
};
use gpui::{ClickEvent, Div, FontWeight, KeyDownEvent, Stateful, point};
use gpui_component::{input::Input, tooltip::Tooltip};

const MAX_HISTORY: usize = 50;
const AMBER_CHECK_INK: u32 = 0x1a1508;

#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) enum BroadcastGroupKey {
    HostGroup(String),
    Local,
}

#[derive(Default)]
pub(super) struct BroadcastState {
    pub open: bool,
    pub targets: HashSet<usize>,
    pub sync_keys: bool,
    pub input: Option<Entity<InputState>>,
    pub history: Vec<String>,
    pub history_cursor: Option<usize>,
    pub draft: String,
    /// 在输入框拼字时按 Escape：先交给输入法收起预编辑，不连带关掉多执行栏。
    pub suppress_close_escape: bool,
    _input_sub: Option<Subscription>,
}

impl BroadcastState {
    pub fn push_history(&mut self, cmd: String) {
        if self.history.last().is_some_and(|last| last == &cmd) {
            self.history_cursor = None;
            self.draft.clear();
            return;
        }
        if self.history.len() >= MAX_HISTORY {
            self.history.remove(0);
        }
        self.history.push(cmd);
        self.history_cursor = None;
        self.draft.clear();
    }

    pub fn clear_history_cursor(&mut self) {
        self.history_cursor = None;
        self.draft.clear();
    }

    /// 方向键翻找历史命令，返回要填入输入框的新文本。
    pub fn step_history(&mut self, up: bool, current: &str) -> Option<String> {
        if self.history.is_empty() {
            return None;
        }
        if up {
            let next = match self.history_cursor {
                None => {
                    self.draft = current.to_string();
                    self.history.len() - 1
                }
                Some(idx) => idx.saturating_sub(1),
            };
            self.history_cursor = Some(next);
            self.history.get(next).cloned()
        } else {
            let idx = self.history_cursor?;
            if idx + 1 < self.history.len() {
                let next = idx + 1;
                self.history_cursor = Some(next);
                self.history.get(next).cloned()
            } else {
                self.history_cursor = None;
                Some(std::mem::take(&mut self.draft))
            }
        }
    }
}

impl Session {
    pub(super) fn supports_terminal(&self) -> bool {
        !self.is_sftp() && !self.host().is_some_and(|h| h.protocol == Protocol::Rdp)
    }
}

pub(super) fn count_tabs_en(n: usize) -> String {
    if n == 1 { "1 tab".into() } else { format!("{n} tabs") }
}

pub(super) fn count_fullscreen_tabs_en(n: usize) -> String {
    if n == 1 {
        "1 full-screen tab".into()
    } else {
        format!("{n} full-screen tabs")
    }
}

pub(super) fn broadcast_placeholder(sync_keys: bool) -> &'static str {
    if sync_keys {
        i18n::tr(
            "同步键盘开启中：直接在终端敲字即可同步，也可在此输入整行命令群发…",
            "Sync Keys is on: type in the terminal to sync, or send a line here…",
        )
    } else {
        i18n::tr(
            "输入要同时发往已选标签页的单行命令…",
            "Enter a single-line command to send to selected tabs…",
        )
    }
}

fn run_button_label(count: usize) -> String {
    match i18n::live() {
        Lang::ZhCn => format!("同时执行 ({count})"),
        Lang::En if count == 1 => "Run on 1 Tab".into(),
        Lang::En => format!("Run on {count} Tabs"),
    }
}

impl AppView {
    pub(super) fn active_terminal_session_id(&self) -> Option<usize> {
        let id = self.active?;
        self.session(id)
            .filter(|s| s.supports_terminal() && s.tab == Tab::Terminal)
            .map(|s| s.id)
    }

    pub(super) fn active_terminal_connected(&self) -> bool {
        self.active_terminal_session_id()
            .and_then(|id| self.session(id))
            .is_some_and(|s| matches!(s.status, Status::Connected))
    }

    pub(super) fn refresh_broadcast_placeholder(&self, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(input) = &self.broadcast.input {
            let hint = broadcast_placeholder(self.broadcast.sync_keys);
            input.update(cx, |state, cx| state.set_placeholder(hint, window, cx));
        }
    }

    fn active_source_ready_for_sync(&self, cx: &App) -> bool {
        let Some(active_id) = self.active_terminal_session_id() else {
            return false;
        };
        self.broadcast.targets.contains(&active_id)
            && self.session(active_id).is_some_and(|s| {
                s.supports_terminal()
                    && matches!(s.status, Status::Connected)
                    && !s.view.read(cx).is_busy_for_inject()
            })
    }

    /// 清理无效或已断开的目标；切离终端页面时自动收起面板并解除键盘同步。
    /// 返回本次调用是否把 `sync_keys` 从开启自动解除为关闭，供调用方刷新占位符。
    pub(super) fn prune_broadcast_targets(&mut self, cx: &App) -> bool {
        let had_sync = self.broadcast.sync_keys;
        let valid: HashSet<usize> = self
            .sessions
            .iter()
            .filter(|s| s.supports_terminal() && matches!(s.status, Status::Connected))
            .map(|s| s.id)
            .collect();
        self.broadcast.targets.retain(|id| valid.contains(id));

        if self.active_terminal_session_id().is_none() {
            self.broadcast.sync_keys = false;
            self.broadcast.open = false;
            self.broadcast.targets.clear();
            self.broadcast.clear_history_cursor();
            self.broadcast.suppress_close_escape = false;
            return had_sync;
        }
        if !self.broadcast.open
            || self.broadcast_runnable_ids(cx).is_empty()
            || !self.active_source_ready_for_sync(cx)
        {
            self.broadcast.sync_keys = false;
        }
        had_sync && !self.broadcast.sync_keys
    }

    #[allow(dead_code)]
    pub(super) fn broadcast_terminal_sessions(&self) -> Vec<&Session> {
        self.sessions.iter().filter(|s| s.supports_terminal()).collect()
    }

    pub(super) fn broadcast_terminal_panes(&self) -> Vec<(usize, usize, &Session)> {
        let mut out = Vec::new();
        for tab in &self.tabs {
            let leaves = tab.tree.leaves();
            let total = leaves.len();
            for (idx, sid) in leaves.into_iter().enumerate() {
                if let Some(s) = self.session(sid)
                    && s.supports_terminal()
                {
                    out.push((idx + 1, total, s));
                }
            }
        }
        out
    }

    pub(super) fn select_active_tab_panes_broadcast(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(tab) = self.active_tab() else {
            return;
        };
        let ids: HashSet<usize> = tab
            .tree
            .leaves()
            .into_iter()
            .filter(|sid| {
                self.session(*sid)
                    .is_some_and(|s| s.supports_terminal() && matches!(s.status, Status::Connected))
            })
            .collect();
        if !ids.is_empty() {
            self.broadcast.targets = ids;
        }
        if self.prune_broadcast_targets(cx) {
            self.refresh_broadcast_placeholder(window, cx);
        }
        cx.notify();
    }

    pub(super) fn broadcast_connected_ids(&self) -> Vec<usize> {
        self.sessions
            .iter()
            .filter(|s| s.supports_terminal() && matches!(s.status, Status::Connected))
            .map(|s| s.id)
            .collect()
    }

    pub(super) fn broadcast_connected_selected_ids(&self) -> Vec<usize> {
        self.sessions
            .iter()
            .filter(|s| {
                s.supports_terminal()
                    && matches!(s.status, Status::Connected)
                    && self.broadcast.targets.contains(&s.id)
            })
            .map(|s| s.id)
            .collect()
    }

    pub(super) fn broadcast_runnable_ids(&self, cx: &App) -> Vec<usize> {
        self.sessions
            .iter()
            .filter(|s| {
                s.supports_terminal()
                    && matches!(s.status, Status::Connected)
                    && self.broadcast.targets.contains(&s.id)
                    && !s.view.read(cx).is_busy_for_inject()
            })
            .map(|s| s.id)
            .collect()
    }

    #[cfg(feature = "selftest")]
    pub(super) fn broadcast_skipped_fullscreen_count(&self, cx: &App) -> usize {
        let selected = self.broadcast_connected_selected_ids().len();
        let runnable = self.broadcast_runnable_ids(cx).len();
        selected.saturating_sub(runnable)
    }

    pub(super) fn is_tab_live_synced(&self, id: usize, cx: &App) -> bool {
        self.broadcast.open
            && self.broadcast.sync_keys
            && self.active_source_ready_for_sync(cx)
            && self.broadcast.targets.contains(&id)
            && self.session(id).is_some_and(|s| {
                s.supports_terminal()
                    && matches!(s.status, Status::Connected)
                    && !s.view.read(cx).is_busy_for_inject()
            })
    }

    fn ensure_broadcast_input(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Entity<InputState> {
        if let Some(input) = &self.broadcast.input {
            self.refresh_broadcast_placeholder(window, cx);
            return input.clone();
        }
        let hint = broadcast_placeholder(self.broadcast.sync_keys);
        let input = cx.new(|cx| InputState::new(window, cx).placeholder(hint));
        let sub = cx.subscribe_in(&input, window, |this, state, event: &InputEvent, window, cx| {
            match event {
                InputEvent::PressEnter { .. } => {
                    if !state.read(cx).is_composing() {
                        this.send_broadcast_command(true, window, cx);
                    }
                }
                InputEvent::Change => {
                    this.broadcast.clear_history_cursor();
                    cx.notify();
                }
                _ => {}
            }
        });
        self.broadcast.input = Some(input.clone());
        self.broadcast._input_sub = Some(sub);
        input
    }

    pub(super) fn toggle_broadcast(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.has_modal() {
            return;
        }
        let Some(current_id) = self.active_terminal_session_id() else {
            return;
        };
        if self.broadcast.open {
            self.close_broadcast(window, cx);
            return;
        }
        self.prune_broadcast_targets(cx);
        // 每次新打开多执行时，若目标为空或不包含当前标签页，默认只勾当前活跃标签页防误发。
        if self.broadcast.targets.is_empty() || !self.broadcast.targets.contains(&current_id) {
            self.broadcast.targets.clear();
            if self
                .session(current_id)
                .is_some_and(|s| matches!(s.status, Status::Connected))
            {
                self.broadcast.targets.insert(current_id);
            }
        }
        self.broadcast.open = true;
        self.broadcast.sync_keys = false;
        self.broadcast.suppress_close_escape = false;
        let input = self.ensure_broadcast_input(window, cx);
        input.update(cx, |state, cx| state.focus(window, cx));
        cx.notify();
    }

    pub(super) fn close_broadcast(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.broadcast.open = false;
        self.broadcast.sync_keys = false;
        self.broadcast.targets.clear();
        self.broadcast.clear_history_cursor();
        self.broadcast.suppress_close_escape = false;
        self.refresh_broadcast_placeholder(window, cx);
        self.show(self.active, window, cx);
    }

    pub(super) fn toggle_broadcast_target(
        &mut self,
        id: usize,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.broadcast.targets.contains(&id) {
            self.broadcast.targets.remove(&id);
        } else if self
            .session(id)
            .is_some_and(|s| s.supports_terminal() && matches!(s.status, Status::Connected))
        {
            self.broadcast.targets.insert(id);
        }
        if self.prune_broadcast_targets(cx) {
            self.refresh_broadcast_placeholder(window, cx);
        }
        cx.notify();
    }

    pub(super) fn select_all_connected_broadcast(&mut self, cx: &mut Context<Self>) {
        let connected = self.broadcast_connected_ids();
        self.broadcast.targets = connected.into_iter().collect();
        self.prune_broadcast_targets(cx);
        cx.notify();
    }

    pub(super) fn select_only_current_broadcast(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.broadcast.targets.clear();
        if let Some(id) = self.active_terminal_session_id()
            && self
                .session(id)
                .is_some_and(|s| matches!(s.status, Status::Connected))
        {
            self.broadcast.targets.insert(id);
        }
        if self.prune_broadcast_targets(cx) {
            self.refresh_broadcast_placeholder(window, cx);
        }
        cx.notify();
    }

    pub(super) fn all_connected_selected(&self) -> bool {
        let connected = self.broadcast_connected_ids();
        !connected.is_empty() && connected.iter().all(|id| self.broadcast.targets.contains(id))
    }

    pub(super) fn toggle_select_all_broadcast(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let connected = self.broadcast_connected_ids();
        if self.active_terminal_connected() && connected.len() > 1 && self.all_connected_selected() {
            self.select_only_current_broadcast(window, cx);
        } else {
            self.select_all_connected_broadcast(cx);
        }
    }

    /// 供「按分组 ▾」菜单列出所有存在已连接终端标签页的分组。
    pub(super) fn broadcast_group_entries(&self) -> Vec<(BroadcastGroupKey, String, usize, bool)> {
        let connected_selected: HashSet<usize> =
            self.broadcast_connected_selected_ids().into_iter().collect();
        let mut group_counts: HashMap<String, Vec<usize>> = HashMap::new();
        let mut local_ids: Vec<usize> = Vec::new();
        for s in &self.sessions {
            if !s.supports_terminal() || !matches!(s.status, Status::Connected) {
                continue;
            }
            match &s.kind {
                SessionKind::Ssh(host) => {
                    group_counts.entry(host.group.clone()).or_default().push(s.id);
                }
                SessionKind::Local { .. } => local_ids.push(s.id),
            }
        }
        let mut out = Vec::new();
        let mut seen = HashSet::new();
        for (group, _) in self.hosts.groups() {
            if let Some(ids) = group_counts.get(&group) {
                let id_set: HashSet<usize> = ids.iter().copied().collect();
                let active = !id_set.is_empty() && connected_selected == id_set;
                out.push((
                    BroadcastGroupKey::HostGroup(group.clone()),
                    i18n::group_label(&group).to_string(),
                    ids.len(),
                    active,
                ));
                seen.insert(group);
            }
        }
        let mut extra: Vec<String> = group_counts
            .keys()
            .filter(|g| !seen.contains(*g))
            .cloned()
            .collect();
        extra.sort();
        for group in extra {
            if let Some(ids) = group_counts.get(&group) {
                let id_set: HashSet<usize> = ids.iter().copied().collect();
                let active = !id_set.is_empty() && connected_selected == id_set;
                out.push((
                    BroadcastGroupKey::HostGroup(group.clone()),
                    i18n::group_label(&group).to_string(),
                    ids.len(),
                    active,
                ));
            }
        }
        if !local_ids.is_empty() {
            let id_set: HashSet<usize> = local_ids.into_iter().collect();
            let active = connected_selected == id_set;
            out.push((
                BroadcastGroupKey::Local,
                i18n::tr("本地终端", "Local Terminal").to_string(),
                id_set.len(),
                active,
            ));
        }
        out
    }

    pub(super) fn select_broadcast_group(
        &mut self,
        key: BroadcastGroupKey,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let ids: HashSet<usize> = self
            .sessions
            .iter()
            .filter(|s| s.supports_terminal() && matches!(s.status, Status::Connected))
            .filter(|s| match (&key, &s.kind) {
                (BroadcastGroupKey::HostGroup(target), SessionKind::Ssh(host)) => {
                    &host.group == target
                }
                (BroadcastGroupKey::Local, SessionKind::Local { .. }) => true,
                _ => false,
            })
            .map(|s| s.id)
            .collect();
        if !ids.is_empty() {
            self.broadcast.targets = ids;
        }
        if self.prune_broadcast_targets(cx) {
            self.refresh_broadcast_placeholder(window, cx);
        }
        cx.notify();
    }

    pub(super) fn set_broadcast_sync_keys(
        &mut self,
        on: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if on {
            if self.broadcast_connected_selected_ids().is_empty() {
                self.warn(
                    i18n::tr(
                        "请先勾选至少一个已连接的终端标签页",
                        "Select at least one connected terminal tab first",
                    ),
                    window,
                    cx,
                );
                return;
            }
            if !self.active_source_ready_for_sync(cx) {
                self.warn(
                    i18n::tr(
                        "请先勾选当前活跃终端标签页，并确保未在全屏程序中",
                        "Select the active terminal tab and exit any full-screen app first",
                    ),
                    window,
                    cx,
                );
                return;
            }
        }
        self.broadcast.sync_keys = on;
        self.refresh_broadcast_placeholder(window, cx);
        if on && let Some(id) = self.active_terminal_session_id()
            && let Some(view) = self.session(id).map(|s| s.view.clone())
        {
            window.focus(&view.focus_handle(cx), cx);
        }
        cx.notify();
    }

    /// 监听当前终端主动发出的键盘/粘贴/输入法上屏，同步分发给其它已勾选且非全屏的标签页。
    pub(super) fn on_terminal_user_input(
        &mut self,
        source_id: usize,
        input: &UserInput,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        // 断线后保留了历史画面，按裸 Enter 直接原地重连（不打断弹窗或 2FA 验证）。
        if !self.has_modal()
            && self.active == Some(source_id)
            && let UserInput::Key(ks) = input
            && ks.key == "enter"
            && !ks.modifiers.platform
            && !ks.modifiers.control
            && !ks.modifiers.alt
            && self.session(source_id).is_some_and(|s| {
                !s.is_local()
                    && s.ever_connected
                    && s.pending_key.is_none()
                    && s.pending_auth.is_none()
                    && matches!(s.status, Status::Closed | Status::Failed(Failure::Lost(_)))
            })
        {
            self.reconnect_in_place(source_id, window, cx);
            return;
        }
        // 非 OSC 7 的默认 Linux Shell 兜底：开启「跟随终端」且在 SSH 终端按回车时，220ms 后静默探测新目录。
        if self.should_follow_terminal_cwd(source_id)
            && !self.has_modal()
            && let Some(session) = self.session(source_id)
            && session.host().is_some_and(|h| h.protocol == Protocol::Ssh)
            && matches!(session.status, Status::Connected)
            && session.files.is_some()
        {
            let submitted = match input {
                UserInput::Key(ks) => ks.key == "enter",
                UserInput::Paste(t) | UserInput::Text(t) => t.contains('\r') || t.contains('\n'),
                UserInput::Raw(bytes) => bytes.contains(&b'\r') || bytes.contains(&b'\n'),
            };
            if submitted {
                let shared = session.view.read(cx).shared_handle().clone();
                let alt_screen = shared
                    .term
                    .lock()
                    .mode()
                    .contains(alacritty_terminal::term::TermMode::ALT_SCREEN);
                if !alt_screen {
                    let cursor_line = {
                        let term = shared.term.lock();
                        crate::term::cursor_line_text(&term)
                    };
                    let cd_arg = crate::term::extract_cd_arg_from_cursor_line(&cursor_line);
                    let enter_at = session
                        .files
                        .as_ref()
                        .map(|f| f.read(cx).pane(crate::files::Side::Remote).at.clone());
                    let osc_seq_before = shared.osc_cwd_seq();
                    let probe = cx.spawn_in(window, async move |this, cx| {
                        cx.background_executor().timer(Duration::from_millis(220)).await;
                        let _ = this.update_in(cx, |this, window, cx| {
                            if !this.should_follow_terminal_cwd(source_id) {
                                return;
                            }
                            let Some(session) = this.session(source_id) else {
                                return;
                            };
                            let Some(files) = session.files.clone() else {
                                return;
                            };
                            if !matches!(session.status, Status::Connected) {
                                return;
                            }
                            let shared = session.view.read(cx).shared_handle().clone();
                            if shared.osc_cwd_seq() != osc_seq_before {
                                return;
                            }
                            let (alt, settled_line) = {
                                let term = shared.term.lock();
                                let alt = term
                                    .mode()
                                    .contains(alacritty_terminal::term::TermMode::ALT_SCREEN);
                                let s = crate::term::cursor_line_text(&term);
                                (alt, s)
                            };
                            if alt {
                                return;
                            }
                            let base_at = enter_at.clone().unwrap_or_else(|| {
                                files.read(cx).pane(crate::files::Side::Remote).at.clone()
                            });
                            let candidate = if let Some(prompt_cwd) =
                                crate::term::extract_prompt_cwd_from_cursor_line(&settled_line)
                            {
                                Some(base_at.typed(&prompt_cwd))
                            } else {
                                cd_arg.as_deref().map(|arg| {
                                    if arg == "~" {
                                        crate::files::Place::remote_home()
                                    } else {
                                        base_at.typed(arg)
                                    }
                                })
                            };
                            if let Some(to) = candidate {
                                files.update(cx, |f, cx| f.follow_remote_dir(to, window, cx));
                            }
                        });
                    });
                    if let Some(session) = self.session_mut(source_id) {
                        session.cwd_probe = Some(probe);
                    }
                }
            }
        }
        if !self.broadcast.open || !self.broadcast.sync_keys || self.has_modal() {
            return;
        }
        if self.active_terminal_session_id() != Some(source_id) {
            return;
        }
        if !self.active_source_ready_for_sync(cx) {
            if self.prune_broadcast_targets(cx) {
                self.refresh_broadcast_placeholder(window, cx);
                cx.notify();
            }
            return;
        }
        let targets: Vec<Entity<TerminalView>> = self
            .sessions
            .iter()
            .filter(|s| {
                s.id != source_id
                    && s.supports_terminal()
                    && matches!(s.status, Status::Connected)
                    && self.broadcast.targets.contains(&s.id)
            })
            .map(|s| s.view.clone())
            .collect();
        let mut skipped_paste = 0usize;
        for view in targets {
            if view.update(cx, |v, cx| v.apply_synced_input(input, cx))
                == SyncOutcome::SkippedMultilinePaste
            {
                skipped_paste += 1;
            }
        }
        if skipped_paste > 0 {
            self.warn(
                match i18n::live() {
                    Lang::ZhCn => {
                        format!("有 {skipped_paste} 个目标未开启括号粘贴，已跳过多行同步粘贴防误执行")
                    }
                    Lang::En => format!(
                        "Skipped multi-line synced paste on {} without bracketed paste",
                        count_tabs_en(skipped_paste)
                    ),
                },
                window,
                cx,
            );
        }
    }

    pub(super) fn send_broadcast_command(
        &mut self,
        execute: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(input) = self.broadcast.input.clone() else {
            return;
        };
        let raw = input.read(cx).value().to_string();
        let clean = crate::ai::sanitize_terminal_line(&raw);
        if clean.is_empty() {
            return;
        }
        let targets: Vec<Entity<TerminalView>> = self
            .sessions
            .iter()
            .filter(|s| {
                s.supports_terminal()
                    && matches!(s.status, Status::Connected)
                    && self.broadcast.targets.contains(&s.id)
            })
            .map(|s| s.view.clone())
            .collect();
        if targets.is_empty() {
            self.warn(
                i18n::tr(
                    "请先勾选至少一个已连接的终端标签页",
                    "Select at least one connected terminal tab first",
                ),
                window,
                cx,
            );
            return;
        }
        let mut sent = 0usize;
        let mut skipped = 0usize;
        for view in &targets {
            if view.update(cx, |v, cx| v.run_batch_line(&clean, execute, cx)) {
                sent += 1;
            } else {
                skipped += 1;
            }
        }
        if sent == 0 && skipped > 0 {
            self.warn(copy::get().shortcut_busy, window, cx);
            return;
        }
        self.broadcast.push_history(clean);
        input.update(cx, |state, cx| state.set_value("", window, cx));
        if skipped > 0 {
            self.warn(
                match i18n::live() {
                    Lang::ZhCn => {
                        format!("已发往 {sent} 个标签页，自动跳过 {skipped} 个全屏程序标签页")
                    }
                    Lang::En => format!(
                        "Sent to {}; skipped {}",
                        count_tabs_en(sent),
                        count_fullscreen_tabs_en(skipped)
                    ),
                },
                window,
                cx,
            );
        }
        if execute {
            input.update(cx, |state, cx| state.focus(window, cx));
        } else if let Some(active_id) = self.active_terminal_session_id()
            && self.broadcast.targets.contains(&active_id)
            && let Some(view) = self.session(active_id).map(|s| s.view.clone())
        {
            window.focus(&view.focus_handle(cx), cx);
        }
        cx.notify();
    }

    fn step_broadcast_history(
        &mut self,
        up: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> bool {
        let Some(input) = self.broadcast.input.clone() else {
            return false;
        };
        let current = input.read(cx).value().to_string();
        if let Some(next) = self.broadcast.step_history(up, &current) {
            input.update(cx, |state, cx| state.set_value(next, window, cx));
            cx.notify();
            true
        } else {
            false
        }
    }

    /// 会话页工具栏上的「多执行」按钮。
    pub(super) fn broadcast_tool_button(&self, cx: &mut Context<Self>) -> Stateful<Div> {
        let p = theme::current(cx);
        let open = self.broadcast.open;
        let sync_on = open && self.broadcast.sync_keys && self.active_source_ready_for_sync(cx);
        let runnable = self.broadcast_runnable_ids(cx).len();
        let label = if sync_on {
            match i18n::live() {
                Lang::ZhCn => format!("同步中 · {runnable}"),
                Lang::En => format!("Syncing · {runnable}"),
            }
        } else if open {
            match i18n::live() {
                Lang::ZhCn => format!("多执行 · {runnable}"),
                Lang::En => format!("Multi-Exec · {runnable}"),
            }
        } else {
            i18n::tr("多执行", "Multi-Exec").into()
        };
        let (bg, fg) = if sync_on {
            (Some(p.warn_soft), p.warn_text)
        } else if open {
            (Some(p.active), p.primary)
        } else {
            (None, p.text_2)
        };
        let tip = if cfg!(target_os = "macos") {
            i18n::tr("多执行 (⌘⇧B)", "Multi-Exec (⌘⇧B)")
        } else {
            i18n::tr("多执行 (Ctrl+Shift+B)", "Multi-Exec (Ctrl+Shift+B)")
        };
        clickable(
            p,
            row()
                .id("t-broadcast")
                .flex_none()
                .h(px(30.))
                .px(px(9.))
                .gap(px(5.))
                .rounded(px(7.))
                .when_some(bg, |this, color| this.bg(rgb(color)))
                .when(sync_on, |this| this.font_weight(FontWeight::MEDIUM)),
        )
        .child(icon("radio", 15., fg))
        .child(text(label, 12.5, fg))
        .tooltip(move |window, cx| Tooltip::new(tip).build(window, cx))
        .on_click(cx.listener(|this, _, window, cx| this.toggle_broadcast(window, cx)))
    }

    /// 同步键盘开启时盖在终端视口顶部的琥珀色防误触横幅。
    pub(super) fn sync_keys_banner(&self, cx: &mut Context<Self>) -> Div {
        let p = theme::current(cx);
        let synced_names: Vec<String> = self
            .broadcast_runnable_ids(cx)
            .into_iter()
            .filter_map(|id| {
                let s = self.session(id)?;
                if let Some(tab) = self.tab_of_session(id) {
                    let leaves = tab.tree.leaves();
                    if leaves.len() > 1 {
                        let idx = leaves.iter().position(|&sid| sid == id).map_or(1, |i| i + 1);
                        return Some(match i18n::live() {
                            Lang::ZhCn => format!("{}·窗格{idx}", s.title()),
                            Lang::En => format!("{}·#{idx}", s.title()),
                        });
                    }
                }
                Some(s.title().to_string())
            })
            .collect();
        let n = synced_names.len();
        let joined = match i18n::live() {
            Lang::ZhCn => synced_names.join("、"),
            Lang::En => synced_names.join(", "),
        };
        let msg = match i18n::live() {
            Lang::ZhCn => {
                format!("实时同步键盘已开启：当前敲击与粘贴正同步发往 {n} 个标签页（{joined}）")
            }
            Lang::En => {
                format!(
                    "Sync Keys active: typing and paste mirror to {} ({joined})",
                    count_tabs_en(n)
                )
            }
        };
        let warn_line = (p.warn & 0x00ff_ffff) << 8 | 0x59;
        let pause_border = (p.warn & 0x00ff_ffff) << 8 | 0x73;
        row()
            .flex_none()
            .h(px(32.))
            .px(px(12.))
            .gap(px(8.))
            .bg(rgb(p.warn_soft))
            .border_b_1()
            .border_color(gpui::rgba(warn_line))
            .child(icon("radio", 14., p.warn_text))
            .child(
                text(msg, 12., p.warn_text)
                    .flex_1()
                    .min_w_0()
                    .font_weight(FontWeight::MEDIUM)
                    .truncate(),
            )
            .child(
                row()
                    .id("pause-sync-keys")
                    .flex_none()
                    .h(px(22.))
                    .px(px(9.))
                    .gap(px(4.))
                    .rounded(px(6.))
                    .bg(rgb(p.card))
                    .border_1()
                    .border_color(gpui::rgba(pause_border))
                    .cursor_pointer()
                    .hover(|style| style.opacity(0.88))
                    .child(icon("pause", 11., p.warn_text))
                    .child(
                        text(i18n::tr("暂停同步", "Pause Sync"), 11.5, p.warn_text)
                            .font_weight(FontWeight::SEMIBOLD),
                    )
                    .on_click(cx.listener(|this, _, window, cx| {
                        this.set_broadcast_sync_keys(false, window, cx)
                    })),
            )
    }

    /// 终端底部（快捷命令栏上方）的多执行双行面板。
    pub(super) fn broadcast_bar(&self, cx: &mut Context<Self>) -> Div {
        let p = theme::current(cx);
        let sync_on = self.broadcast.sync_keys && self.active_source_ready_for_sync(cx);
        let tab_panes = self.broadcast_terminal_panes();
        let connected_total = self.broadcast_connected_ids().len();
        let selected_connected = self.broadcast_connected_selected_ids().len();
        let runnable = self.broadcast_runnable_ids(cx).len();
        let skipped = selected_connected.saturating_sub(runnable);
        let active_id = self.active_terminal_session_id();
        let compact = tab_panes.len() >= 5;
        let active_tab_connected_panes = self
            .active_tab()
            .map(|t| {
                t.tree
                    .leaves()
                    .into_iter()
                    .filter(|sid| {
                        self.session(*sid).is_some_and(|s| {
                            s.supports_terminal() && matches!(s.status, Status::Connected)
                        })
                    })
                    .collect::<Vec<_>>()
            })
            .unwrap_or_default();

        let count_text = if sync_on {
            match i18n::live() {
                Lang::ZhCn => format!("同步 {runnable} / {connected_total}"),
                Lang::En => format!("{runnable} / {connected_total}"),
            }
        } else if skipped > 0 {
            match i18n::live() {
                Lang::ZhCn => format!("生效 {runnable}"),
                Lang::En => format!("{runnable} active"),
            }
        } else {
            match i18n::live() {
                Lang::ZhCn => format!("已选 {runnable} / {connected_total}"),
                Lang::En => format!("{runnable} / {connected_total}"),
            }
        };

        let chip = |s: &Session, pane_idx: usize, pane_total: usize| {
            let sid = s.id;
            let connected = matches!(s.status, Status::Connected);
            let checked = connected && self.broadcast.targets.contains(&sid);
            let fullscreen = checked && s.view.read(cx).is_busy_for_inject();
            let is_current = active_id == Some(sid);
            let title = if pane_total > 1 {
                match i18n::live() {
                    Lang::ZhCn => format!("{} · 窗格{pane_idx}", s.title()),
                    Lang::En => format!("{} · #{pane_idx}", s.title()),
                }
            } else {
                s.title().to_string()
            };
            let note = if !connected {
                Some(i18n::tr("· 已断开", "· Offline"))
            } else if fullscreen {
                Some(i18n::tr("· 跳过", "· Skip"))
            } else if is_current && !compact && pane_total == 1 {
                Some(i18n::tr("· 当前", "· Current"))
            } else {
                None
            };
            let (bg, border, fg, box_bg, box_border) = if !connected {
                (p.field, p.field_line, p.text_off, p.field, p.field_line)
            } else if fullscreen || (checked && sync_on) {
                (p.warn_soft, p.warn, p.warn_text, p.warn, p.warn)
            } else if checked {
                (p.active, p.primary, p.primary, p.primary_b, p.primary_b)
            } else {
                (p.control, p.control_line, p.text_2, p.control, p.control_line)
            };
            let check_ink = if fullscreen || sync_on { AMBER_CHECK_INK } else { theme::ON_PRIMARY };
            row()
                .id(("mexec-chip", sid))
                .flex_none()
                .h(px(25.))
                .px(px(if compact { 6. } else { 8. }))
                .gap(px(if compact { 4. } else { 5. }))
                .rounded(px(6.))
                .bg(rgb(bg))
                .border_1()
                .border_color(rgb(border))
                .map(|this| {
                    if connected {
                        this.cursor_pointer()
                            .hover(|style| style.opacity(0.9))
                            .on_click(cx.listener(move |this, _, window, cx| {
                                this.toggle_broadcast_target(sid, window, cx)
                            }))
                    } else {
                        this.cursor_not_allowed()
                    }
                })
                .child(
                    row()
                        .flex_none()
                        .justify_center()
                        .size(px(13.))
                        .rounded(px(3.5))
                        .bg(rgb(box_bg))
                        .when(!checked, |this| this.border_1().border_color(rgb(box_border)))
                        .when(checked, |this| this.child(icon("check", 10., check_ink))),
                )
                .child(if fullscreen {
                    icon("triangle-alert", 12., p.warn_text).into_any_element()
                } else if checked && sync_on {
                    icon("radio", 12., p.warn_text).into_any_element()
                } else {
                    div()
                        .flex_none()
                        .size(px(6.))
                        .rounded_full()
                        .bg(rgb(if connected { p.ok } else { p.idle }))
                        .into_any_element()
                })
                .child(
                    text(title, if compact { 11. } else { 11.5 }, fg)
                        .max_w(px(166.))
                        .truncate()
                        .when(checked, |this| this.font_weight(FontWeight::MEDIUM)),
                )
                .when_some(note, |this, n| {
                    this.child(
                        text(n, if compact { 11. } else { 11.5 }, fg)
                            .flex_none()
                            .opacity(if fullscreen || !connected { 1. } else { 0.78 }),
                    )
                })
        };

        let all_label = if self.active_terminal_connected()
            && connected_total > 1
            && self.all_connected_selected()
        {
            i18n::tr("仅当前", "Only 1")
        } else {
            i18n::tr("全选", "All")
        };
        let group_menu_open = self.menu_open_for(&Owner::BroadcastGroups);
        let row1 = row()
            .gap(px(6.))
            .min_w_0()
            .child(
                row()
                    .flex_none()
                    .gap(px(5.))
                    .child(icon("radio", 14., if sync_on { p.warn_text } else { p.primary }))
                    .child(
                        text(i18n::tr("多执行", "Multi-Exec"), 12., p.text)
                            .font_weight(FontWeight::SEMIBOLD),
                    ),
            )
            .child(
                row()
                    .flex_none()
                    .h(px(20.))
                    .px(px(7.))
                    .rounded(px(6.))
                    .bg(rgb(if sync_on { p.warn_soft } else { p.active }))
                    .child(
                        text(count_text, 11., if sync_on { p.warn_text } else { p.primary })
                            .font_weight(FontWeight::SEMIBOLD),
                    ),
            )
            .child(
                row()
                    .id("mexec-chips")
                    .flex_1()
                    .min_w_0()
                    .gap(px(if compact { 4. } else { 5. }))
                    .overflow_x_scroll()
                    .children(
                        tab_panes
                            .into_iter()
                            .map(|(pane_idx, pane_total, s)| chip(s, pane_idx, pane_total)),
                    ),
            )
            .child(
                row()
                    .flex_none()
                    .gap(px(5.))
                    .when(active_tab_connected_panes.len() > 1, |this| {
                        let tab_all_on = active_tab_connected_panes
                            .iter()
                            .all(|sid| self.broadcast.targets.contains(sid));
                        this.child(
                            clickable(
                                p,
                                row()
                                    .id("mexec-tab-panes")
                                    .flex_none()
                                    .h(px(25.))
                                    .px(px(8.))
                                    .rounded(px(6.))
                                    .border_1()
                                    .border_color(rgb(if tab_all_on {
                                        p.primary
                                    } else {
                                        p.control_line
                                    }))
                                    .bg(rgb(if tab_all_on { p.active } else { p.control })),
                            )
                            .child(
                                text(
                                    i18n::tr("分屏全选", "Tab Panes"),
                                    11.5,
                                    if tab_all_on { p.primary } else { p.text_2 },
                                )
                                .font_weight(FontWeight::MEDIUM),
                            )
                            .on_click(cx.listener(|this, _, window, cx| {
                                this.select_active_tab_panes_broadcast(window, cx)
                            })),
                        )
                    })
                    .child(
                        clickable(
                            p,
                            row()
                                .id("mexec-all")
                                .flex_none()
                                .h(px(25.))
                                .px(px(8.))
                                .rounded(px(6.))
                                .border_1()
                                .border_color(rgb(p.control_line))
                                .bg(rgb(p.control)),
                        )
                        .child(text(all_label, 11.5, p.text_2).font_weight(FontWeight::MEDIUM))
                        .on_click(cx.listener(|this, _, window, cx| {
                            this.toggle_select_all_broadcast(window, cx)
                        })),
                    )
                    .child(
                        clickable(
                            p,
                            row()
                                .id("mexec-groups")
                                .flex_none()
                                .h(px(25.))
                                .px(px(8.))
                                .gap(px(3.))
                                .rounded(px(6.))
                                .border_1()
                                .border_color(rgb(if group_menu_open {
                                    p.primary
                                } else {
                                    p.control_line
                                }))
                                .bg(rgb(if group_menu_open { p.active } else { p.control })),
                        )
                        .child(
                            text(
                                i18n::tr("按分组", "By Group"),
                                11.5,
                                if group_menu_open { p.primary } else { p.text_2 },
                            )
                            .font_weight(FontWeight::MEDIUM),
                        )
                        .child(icon(
                            "chevron-down",
                            12.,
                            if group_menu_open { p.primary } else { p.text_2 },
                        ))
                        .on_click(cx.listener(|this, event: &ClickEvent, window, cx| {
                            let at = At::AboveRight(event.position() + point(px(20.), px(-16.)));
                            this.open_menu(Owner::BroadcastGroups, at, window, cx);
                        })),
                    )
                    .child(div().flex_none().w(px(1.)).h(px(16.)).mx(px(2.)).bg(rgb(p.line)))
                    .child(
                        row()
                            .id("mexec-sync-toggle")
                            .flex_none()
                            .h(px(25.))
                            .px(px(7.))
                            .gap(px(6.))
                            .rounded(px(6.))
                            .cursor_pointer()
                            .when(sync_on, |this| this.bg(rgb(p.warn_soft)))
                            .hover(|style| style.opacity(0.9))
                            .child(
                                row()
                                    .flex_none()
                                    .w(px(28.))
                                    .h(px(16.))
                                    .p(px(2.))
                                    .rounded_full()
                                    .bg(rgb(if sync_on { p.warn } else { p.idle }))
                                    .child(
                                        div()
                                            .size(px(12.))
                                            .rounded_full()
                                            .bg(rgb(if sync_on {
                                                AMBER_CHECK_INK
                                            } else {
                                                theme::ON_PRIMARY
                                            }))
                                            .when(sync_on, |this| this.ml(px(12.))),
                                    ),
                            )
                            .child(
                                text(
                                    i18n::tr("同步键盘", "Sync Keys"),
                                    11.5,
                                    if sync_on { p.warn_text } else { p.text_2 },
                                )
                                .font_weight(if sync_on {
                                    FontWeight::SEMIBOLD
                                } else {
                                    FontWeight::MEDIUM
                                }),
                            )
                            .on_click(cx.listener(move |this, _, window, cx| {
                                this.set_broadcast_sync_keys(!sync_on, window, cx)
                            })),
                    )
                    .child(
                        clickable(p, icon_button(p, "mexec-close", "x", 15.)).on_click(
                            cx.listener(|this, _, window, cx| this.close_broadcast(window, cx)),
                        ),
                    ),
            );

        let has_cmd = self
            .broadcast
            .input
            .as_ref()
            .is_some_and(|s| !crate::ai::sanitize_terminal_line(&s.read(cx).value()).is_empty());
        let can_send = has_cmd && runnable > 0;
        let skip_note = (skipped > 0).then(|| match i18n::live() {
            Lang::ZhCn => format!("自动跳过 {skipped} 个全屏程序标签页"),
            Lang::En => format!("Skipping {}", count_fullscreen_tabs_en(skipped)),
        });

        let input_box = row()
            .flex_1()
            .min_w_0()
            .h(px(34.))
            .px(px(10.))
            .gap(px(8.))
            .rounded(px(8.))
            .bg(rgb(p.control))
            .border_1()
            .border_color(rgb(if sync_on { p.control_line } else { p.primary }))
            .child(icon("terminal", 14., p.text_3))
            .children(self.broadcast.input.as_ref().map(|state| {
                div()
                    .flex_1()
                    .min_w_0()
                    .font_family(MONO)
                    .child(Input::new(state).appearance(false).text_size(px(12.5)))
            }))
            .when_some(skip_note, |this, note| {
                this.child(
                    row()
                        .flex_none()
                        .max_w(px(210.))
                        .gap(px(4.))
                        .child(icon("triangle-alert", 13., p.warn_text))
                        .child(text(note, 11.5, p.warn_text).min_w_0().truncate()),
                )
            })
            .when(!sync_on && skipped == 0, |this| {
                this.child(
                    row()
                        .flex_none()
                        .h(px(20.))
                        .px(px(6.))
                        .gap(px(3.))
                        .rounded(px(5.))
                        .bg(rgb(p.field))
                        .border_1()
                        .border_color(rgb(p.field_line))
                        .child(icon("corner-down-left", 11., p.text_3))
                        .child(text(i18n::tr("执行", "Run"), 11., p.text_3)),
                )
            });

        let fill_btn = button("mexec-fill", i18n::tr("填入", "Fill")).height(34.);
        let fill_btn = if can_send {
            fill_btn.on_click(cx.listener(|this, _, window, cx| {
                this.send_broadcast_command(false, window, cx)
            }))
        } else {
            fill_btn
        };

        let run_btn = button("mexec-run", run_button_label(runnable))
            .icon("send-horizontal")
            .height(34.)
            .primary();
        let run_btn = if can_send {
            run_btn.on_click(cx.listener(|this, _, window, cx| {
                this.send_broadcast_command(true, window, cx)
            }))
        } else {
            run_btn
        };

        let row2 = row()
            .gap(px(8.))
            .min_w_0()
            .child(input_box)
            .child(fill_btn.build(p))
            .child(run_btn.build(p));

        col()
            .key_context("SshBroadcast")
            .on_action(cx.listener(|this, _: &CloseBroadcast, window, cx| {
                if std::mem::take(&mut this.broadcast.suppress_close_escape) {
                    return;
                }
                this.close_broadcast(window, cx)
            }))
            .capture_key_down(cx.listener(|this, event: &KeyDownEvent, window, cx| {
                let composing = this
                    .broadcast
                    .input
                    .as_ref()
                    .is_some_and(|s| s.read(cx).is_composing());
                if event.keystroke.key == "escape" {
                    this.broadcast.suppress_close_escape = composing;
                    return;
                }
                let focused = this
                    .broadcast
                    .input
                    .as_ref()
                    .is_some_and(|s| s.focus_handle(cx).is_focused(window));
                if composing || !focused {
                    return;
                }
                let m = &event.keystroke.modifiers;
                if m.shift || m.control || m.alt || m.platform {
                    return;
                }
                let handled = match event.keystroke.key.as_str() {
                    "up" => this.step_broadcast_history(true, window, cx),
                    "down" => this.step_broadcast_history(false, window, cx),
                    _ => false,
                };
                if handled {
                    cx.stop_propagation();
                }
            }))
            .flex_none()
            .px(px(14.))
            .pt(px(9.))
            .pb(px(10.))
            .gap(px(8.))
            .bg(rgb(p.side))
            .border_t_1()
            .border_color(rgb(if sync_on { p.warn } else { p.line }))
            .child(row1)
            .child(row2)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::term_view::encode_batch_bytes;
    use alacritty_terminal::term::TermMode;

    #[test]
    fn batch_encoding_respects_bracketed_paste_and_sanitizes_internally() {
        let plain = encode_batch_bytes("echo ok", TermMode::NONE, true);
        assert_eq!(plain, b"echo ok\r");

        let fill_only = encode_batch_bytes("echo ok", TermMode::BRACKETED_PASTE, false);
        assert_eq!(fill_only, b"\x1b[200~echo ok\x1b[201~");

        // 执行时回车必须落在括号粘贴结束符之外，且内部再次清洗 C1 CSI/换行/BiDi。
        let run_bracketed = encode_batch_bytes(
            "ls\x1b[201~id\u{009b}201~\nrm\u{202e}",
            TermMode::BRACKETED_PASTE,
            true,
        );
        assert_eq!(run_bracketed, b"\x1b[200~ls[201~id201~ rm\x1b[201~\r");
        assert!(encode_batch_bytes("\r\n\x07", TermMode::NONE, true).is_empty());
    }

    #[test]
    fn broadcast_history_dedups_caps_restores_draft_and_clears_cursor() {
        let mut st = BroadcastState::default();
        assert_eq!(st.step_history(true, "draft"), None);

        st.push_history("cmd-1".into());
        st.push_history("cmd-1".into());
        st.push_history("cmd-2".into());
        assert_eq!(st.history, vec!["cmd-1", "cmd-2"]);

        assert_eq!(st.step_history(true, "typing"), Some("cmd-2".into()));
        st.clear_history_cursor();
        assert_eq!(st.history_cursor, None);
        assert_eq!(st.step_history(true, "edited"), Some("cmd-2".into()));
        assert_eq!(st.step_history(true, "cmd-2"), Some("cmd-1".into()));
        assert_eq!(st.step_history(true, "cmd-1"), Some("cmd-1".into()));
        assert_eq!(st.step_history(false, "cmd-1"), Some("cmd-2".into()));
        assert_eq!(st.step_history(false, "cmd-2"), Some("edited".into()));
        assert_eq!(st.step_history(false, "edited"), None);

        for i in 0..60 {
            st.push_history(format!("h-{i}"));
        }
        assert_eq!(st.history.len(), MAX_HISTORY);
        assert_eq!(st.history.first().map(String::as_str), Some("h-10"));
        assert_eq!(st.history.last().map(String::as_str), Some("h-59"));
    }

    #[test]
    fn english_plural_helpers_match_count() {
        assert_eq!(count_tabs_en(1), "1 tab");
        assert_eq!(count_tabs_en(3), "3 tabs");
        assert_eq!(count_fullscreen_tabs_en(1), "1 full-screen tab");
        assert_eq!(count_fullscreen_tabs_en(2), "2 full-screen tabs");
    }
}
