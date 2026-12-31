//! 顶部标签页与单标签自由二叉分屏树（最多 4 个窗格）：
//! - 每个窗格仍是一个独立的 `Session`（存放在 `self.sessions`），`self.tabs` 严格与 `self.sessions` 保持 1 对 1 双射；
//! - 同机 SSH 分屏直接复用现有 `Arc<Link>` 多路通道秒开（遇 `MaxSessions 1` 自动回退独立连接），并共享 `Files` / `Monitor`；
//! - 任一分屏断开或关闭时，仅当没有其它活跃窗格共享该 `Files` / `Monitor` 才通知断开，避免误伤兄弟窗格。

use super::{connect::HopOverrides, *};
use crate::{i18n, theme};
use gpui::{Bounds, Div, FontWeight, Pixels, Point, point};
use std::collections::HashSet;

pub(super) const MAX_SPLIT_PANES: usize = 4;
pub(super) const MIN_SPLIT_RATIO: f32 = 0.15;
pub(super) const MAX_SPLIT_RATIO: f32 = 0.85;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum SplitAxis {
    /// 左右分屏（Horizontal 排布：first 在左，second 在右）。
    Horizontal,
    /// 上下分屏（Vertical 排布：first 在上，second 在下）。
    Vertical,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum FocusDir {
    Left,
    Right,
    Up,
    Down,
}

/// 顶部标签页的 5 种彩色标记（加“无颜色”共 6 档）。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum TabColor {
    Red,
    Amber,
    Green,
    Blue,
    Purple,
}

impl TabColor {
    #[cfg(test)]
    pub const ALL: [Self; 5] = [
        Self::Red,
        Self::Amber,
        Self::Green,
        Self::Blue,
        Self::Purple,
    ];

    pub const fn hex(self) -> u32 {
        match self {
            Self::Red => 0xff5a72,
            Self::Amber => 0xe8b04a,
            Self::Green => 0x34c98f,
            Self::Blue => 0x5aa9ff,
            Self::Purple => 0xa877ff,
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::Red => i18n::tr("生产红", "Red"),
            Self::Amber => i18n::tr("预发琥珀", "Amber"),
            Self::Green => i18n::tr("测试绿", "Green"),
            Self::Blue => i18n::tr("开发蓝", "Blue"),
            Self::Purple => i18n::tr("紫罗兰", "Purple"),
        }
    }
}

/// 二叉分屏树节点。
#[derive(Clone, Debug, PartialEq)]
pub(super) enum SplitNode {
    Leaf(usize),
    Branch {
        id: usize,
        axis: SplitAxis,
        ratio: f32,
        first: Box<SplitNode>,
        second: Box<SplitNode>,
    },
}

impl SplitNode {
    pub fn leaves(&self) -> Vec<usize> {
        let mut out = Vec::with_capacity(MAX_SPLIT_PANES);
        self.collect_leaves(&mut out);
        out
    }

    fn collect_leaves(&self, out: &mut Vec<usize>) {
        match self {
            Self::Leaf(id) => out.push(*id),
            Self::Branch { first, second, .. } => {
                first.collect_leaves(out);
                second.collect_leaves(out);
            }
        }
    }

    pub fn leaf_count(&self) -> usize {
        match self {
            Self::Leaf(_) => 1,
            Self::Branch { first, second, .. } => first.leaf_count() + second.leaf_count(),
        }
    }

    pub fn contains(&self, sid: usize) -> bool {
        match self {
            Self::Leaf(id) => *id == sid,
            Self::Branch { first, second, .. } => first.contains(sid) || second.contains(sid),
        }
    }

    pub fn split_leaf(
        &mut self,
        target_sid: usize,
        new_sid: usize,
        branch_id: usize,
        axis: SplitAxis,
    ) -> bool {
        match self {
            Self::Leaf(id) if *id == target_sid => {
                let first = Box::new(Self::Leaf(target_sid));
                let second = Box::new(Self::Leaf(new_sid));
                *self = Self::Branch {
                    id: branch_id,
                    axis,
                    ratio: 0.5,
                    first,
                    second,
                };
                true
            }
            Self::Leaf(_) => false,
            Self::Branch { first, second, .. } => {
                first.split_leaf(target_sid, new_sid, branch_id, axis)
                    || second.split_leaf(target_sid, new_sid, branch_id, axis)
            }
        }
    }

    /// 移除指定叶子并返回 `(是否找到并移除, 剩余子树)`。
    pub fn remove_leaf(self, target_sid: usize) -> (bool, Option<Self>) {
        match self {
            Self::Leaf(id) if id == target_sid => (true, None),
            Self::Leaf(_) => (false, Some(self)),
            Self::Branch {
                id,
                axis,
                ratio,
                first,
                second,
            } => {
                let (removed_first, next_first) = first.remove_leaf(target_sid);
                if removed_first {
                    return match next_first {
                        None => (true, Some(*second)),
                        Some(f) => (
                            true,
                            Some(Self::Branch {
                                id,
                                axis,
                                ratio,
                                first: Box::new(f),
                                second,
                            }),
                        ),
                    };
                }
                let (removed_second, next_second) = second.remove_leaf(target_sid);
                if removed_second {
                    return match next_second {
                        None => (true, next_first),
                        Some(s) => (
                            true,
                            Some(Self::Branch {
                                id,
                                axis,
                                ratio,
                                first: Box::new(next_first.unwrap()),
                                second: Box::new(s),
                            }),
                        ),
                    };
                }
                (
                    false,
                    Some(Self::Branch {
                        id,
                        axis,
                        ratio,
                        first: Box::new(next_first.unwrap()),
                        second: Box::new(next_second.unwrap()),
                    }),
                )
            }
        }
    }

    pub fn set_branch_ratio(&mut self, branch_id: usize, ratio: f32) -> bool {
        let clamped = clamp_split_ratio(ratio);
        match self {
            Self::Leaf(_) => false,
            Self::Branch {
                id,
                ratio: slot,
                first,
                second,
                ..
            } => {
                if *id == branch_id {
                    *slot = clamped;
                    true
                } else {
                    first.set_branch_ratio(branch_id, clamped)
                        || second.set_branch_ratio(branch_id, clamped)
                }
            }
        }
    }
}

pub(super) fn clamp_split_ratio(ratio: f32) -> f32 {
    if !ratio.is_finite() {
        0.5
    } else {
        ratio.clamp(MIN_SPLIT_RATIO, MAX_SPLIT_RATIO)
    }
}

/// 顶栏中的一个标签页（内含 1..=4 个终端窗格）。
#[derive(Clone, Debug)]
pub(super) struct TabEntry {
    pub tab_id: usize,
    pub tree: SplitNode,
    pub focused: usize,
    pub color: Option<TabColor>,
    pub locked: bool,
}

impl TabEntry {
    pub fn single(tab_id: usize, sid: usize) -> Self {
        Self {
            tab_id,
            tree: SplitNode::Leaf(sid),
            focused: sid,
            color: None,
            locked: false,
        }
    }
}

/// 关闭确认弹窗的目标类型（单个分屏窗格，或一个/多个顶栏标签页）。
#[derive(Clone, Debug)]
pub(super) enum CloseTarget {
    Pane(usize),
    Tabs(Vec<usize>),
}

/// 正在拖拽调整分屏比例的分割线状态。
#[derive(Clone, Copy, Debug)]
pub(super) struct SplitDrag {
    pub tab_id: usize,
    pub branch_id: usize,
    pub axis: SplitAxis,
}

/// 顶部标签页拖拽重排载荷。
#[derive(Clone)]
pub(super) struct TabDrag {
    pub tab_id: usize,
    pub title: SharedString,
    pub color: Option<TabColor>,
}

pub(super) struct TabDragGhost {
    title: SharedString,
    color: Option<TabColor>,
}

impl TabDragGhost {
    pub fn new(drag: &TabDrag) -> Self {
        Self {
            title: drag.title.clone(),
            color: drag.color,
        }
    }
}

impl Render for TabDragGhost {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let p = theme::current(cx);
        let dot_color = self.color.map_or(p.ok, TabColor::hex);
        row()
            .h(px(32.))
            .px(px(12.))
            .gap(px(7.))
            .rounded(px(8.))
            .bg(rgb(p.card))
            .border_1()
            .border_color(rgb(p.primary))
            .shadow(shadow(p.shadow_dialog, 4., 14.))
            .child(div().size(px(8.)).rounded_full().bg(rgb(dot_color)))
            .child(
                text(self.title.clone(), 12.5, p.text)
                    .font_weight(FontWeight::MEDIUM)
                    .max_w(px(200.))
                    .truncate(),
            )
    }
}

/// 供 `TabDrag` 重排使用的纯函数（保持与 `TabEntry` 解耦，方便单测）。
fn reorder_before(tabs: &mut Vec<TabEntry>, dragged_id: usize, target_id: usize) -> bool {
    if dragged_id == target_id {
        return false;
    }
    let Some(from) = tabs.iter().position(|t| t.tab_id == dragged_id) else {
        return false;
    };
    if tabs.iter().position(|t| t.tab_id == target_id).is_none() {
        return false;
    }
    let item = tabs.remove(from);
    let to = tabs
        .iter()
        .position(|t| t.tab_id == target_id)
        .unwrap_or(tabs.len());
    tabs.insert(to, item);
    true
}

fn reorder_to_end(tabs: &mut Vec<TabEntry>, dragged_id: usize) -> bool {
    let Some(from) = tabs.iter().position(|t| t.tab_id == dragged_id) else {
        return false;
    };
    if from + 1 == tabs.len() {
        return false;
    }
    let item = tabs.remove(from);
    tabs.push(item);
    true
}

fn unlocked_other_tab_ids(tabs: &[TabEntry], keep_tab_id: usize) -> Vec<usize> {
    tabs.iter()
        .filter(|t| t.tab_id != keep_tab_id && !t.locked)
        .map(|t| t.tab_id)
        .collect()
}

fn unlocked_right_tab_ids(tabs: &[TabEntry], from_tab_id: usize) -> Vec<usize> {
    let Some(idx) = tabs.iter().position(|t| t.tab_id == from_tab_id) else {
        return Vec::new();
    };
    tabs.iter()
        .skip(idx + 1)
        .filter(|t| !t.locked)
        .map(|t| t.tab_id)
        .collect()
}

fn pick_neighbor_pane(
    pane_bounds: &HashMap<usize, Bounds<Pixels>>,
    leaves: &[usize],
    current: usize,
    dir: FocusDir,
) -> Option<usize> {
    if leaves.len() <= 1 {
        return None;
    }
    if let Some(cur_b) = pane_bounds.get(&current) {
        let cur_c = point(
            f32::from(cur_b.origin.x) + f32::from(cur_b.size.width) * 0.5,
            f32::from(cur_b.origin.y) + f32::from(cur_b.size.height) * 0.5,
        );
        let mut best: Option<(f32, usize)> = None;
        for &sid in leaves {
            if sid == current {
                continue;
            }
            let Some(b) = pane_bounds.get(&sid) else {
                continue;
            };
            let cx = f32::from(b.origin.x) + f32::from(b.size.width) * 0.5;
            let cy = f32::from(b.origin.y) + f32::from(b.size.height) * 0.5;
            let dx = cx - f32::from(cur_c.x);
            let dy = cy - f32::from(cur_c.y);
            let (primary, cross) = match dir {
                FocusDir::Left => (-dx, dy.abs()),
                FocusDir::Right => (dx, dy.abs()),
                FocusDir::Up => (-dy, dx.abs()),
                FocusDir::Down => (dy, dx.abs()),
            };
            if primary <= 2.0 {
                continue;
            }
            // 同向优先选最近，横向错位加权重罚。
            let score = primary + cross * 1.6;
            if best.is_none_or(|(best_s, _)| score < best_s) {
                best = Some((score, sid));
            }
        }
        if let Some((_, sid)) = best {
            return Some(sid);
        }
    }
    if leaves.len() == 2 {
        return leaves.iter().copied().find(|&id| id != current);
    }
    None
}

impl AppView {
    pub(super) fn alloc_tab_id(&mut self) -> usize {
        let id = self.next_tab_id;
        self.next_tab_id += 1;
        id
    }

    pub(super) fn alloc_branch_id(&mut self) -> usize {
        let id = self.next_branch_id;
        self.next_branch_id += 1;
        id
    }

    pub(super) fn tab(&self, tab_id: usize) -> Option<&TabEntry> {
        self.tabs.iter().find(|t| t.tab_id == tab_id)
    }

    pub(super) fn tab_mut(&mut self, tab_id: usize) -> Option<&mut TabEntry> {
        self.tabs.iter_mut().find(|t| t.tab_id == tab_id)
    }

    pub(super) fn tab_of_session(&self, sid: usize) -> Option<&TabEntry> {
        self.tabs.iter().find(|t| t.tree.contains(sid))
    }

    pub(super) fn tab_id_of_session(&self, sid: usize) -> Option<usize> {
        self.tab_of_session(sid).map(|t| t.tab_id)
    }

    pub(super) fn active_tab(&self) -> Option<&TabEntry> {
        let sid = self.active?;
        self.tab_of_session(sid)
    }

    #[cfg(feature = "selftest")]
    pub(super) fn active_tab_id(&self) -> Option<usize> {
        self.active_tab().map(|t| t.tab_id)
    }

    pub(super) fn can_split_active_terminal_tab(&self) -> bool {
        let Some(tab) = self.active_tab() else {
            return false;
        };
        if tab.tree.leaf_count() >= MAX_SPLIT_PANES {
            return false;
        }
        self.session(tab.focused)
            .is_some_and(|s| s.supports_terminal())
    }

    pub(super) fn register_new_tab(
        &mut self,
        sid: usize,
        insert_after_tab: Option<usize>,
        color: Option<TabColor>,
    ) -> usize {
        let tab_id = self.alloc_tab_id();
        let mut entry = TabEntry::single(tab_id, sid);
        entry.color = color;
        if let Some(after_id) = insert_after_tab
            && let Some(pos) = self.tabs.iter().position(|t| t.tab_id == after_id)
        {
            self.tabs.insert(pos + 1, entry);
        } else {
            self.tabs.push(entry);
        }
        tab_id
    }

    /// 供需要 `App` 上下文的安全回收版本：原子移除未锁定、单窗格、已断开且同 `host.id` 的旧标签页（复用其 `Files` 面板状态与页签）。
    /// 绝不破坏 `self.tabs` 与 `self.sessions` 的双射，也绝不动已锁定或多窗格标签。
    pub(super) fn take_reusable_dead_tab(
        &mut self,
        host: &Host,
        cx: &mut App,
    ) -> Option<(Entity<Files>, Tab)> {
        if host.id == 0 {
            return None;
        }
        let mut dead_tabs = Vec::new();
        let mut reused: Option<(Entity<Files>, Tab)> = None;
        for (idx, tab) in self.tabs.iter().enumerate() {
            if tab.locked || tab.tree.leaf_count() != 1 {
                continue;
            }
            let sid = tab.focused;
            let Some(old_sess) = self.session(sid) else {
                continue;
            };
            let Some(old_host) = old_sess.host() else {
                continue;
            };
            let is_dead = match old_sess.status {
                Status::Closed | Status::Failed(_) => true,
                Status::Connected => old_sess.link.as_ref().is_some_and(|l| l.is_closed()),
                Status::Connecting => false,
            };
            if old_host.id == host.id && is_dead {
                if (reused.is_none() || self.active == Some(sid))
                    && (&old_host.addr, old_host.port, &old_host.user, old_host.proxy_id)
                        == (&host.addr, host.port, &host.user, host.proxy_id)
                    && let Some(files) = old_sess.files.clone()
                {
                    reused = Some((files, old_sess.tab));
                }
                dead_tabs.push((idx, sid));
            }
        }
        for (_, sid) in dead_tabs.iter().rev() {
            self.release_session_resources(*sid, cx);
            self.broadcast.targets.remove(sid);
            if let Some(pos) = self.sessions.iter().position(|s| s.id == *sid) {
                let mut doomed = self.sessions.remove(pos);
                doomed.reconnect = None;
                drop(doomed);
            }
        }
        for (idx, _) in dead_tabs.into_iter().rev() {
            self.tabs.remove(idx);
            self.prune_tab_caches();
        }
        reused
    }

    /// 统计即将关闭的一组窗格里仍有几项传输未结束（按 `EntityId` 去重，排除仍被存活兄弟窗格共享的 `Files`）。
    pub(super) fn unfinished_for_sessions(&self, closing_sids: &[usize], cx: &App) -> usize {
        let closing_set: HashSet<usize> = closing_sids.iter().copied().collect();
        let mut inline_count = 0usize;
        let mut seen_files: HashSet<gpui::EntityId> = HashSet::new();
        let mut files_count = 0usize;

        for &sid in closing_sids {
            let Some(sess) = self.session(sid) else {
                continue;
            };
            if sess.view.read(cx).shared_handle().has_active_transfer() {
                inline_count += 1;
            }
            if let Some(files) = &sess.files {
                let fid = files.entity_id();
                if !seen_files.insert(fid) {
                    continue;
                }
                let shared_alive = self.sessions.iter().any(|other| {
                    !closing_set.contains(&other.id)
                        && other.files.as_ref().is_some_and(|f| f.entity_id() == fid)
                        && other.link.as_ref().is_some_and(|l| !l.is_closed())
                });
                if !shared_alive {
                    files_count += files.read(cx).unfinished();
                }
            }
        }
        inline_count + files_count
    }

    /// 安全释放某窗格的资源：若其 `Files` / `Monitor` 仍被其它带活跃 `link` 的分屏窗格共享，
    /// 则把它们重新绑定到存活兄弟的 `link`，绝不误断共享通道。
    pub(super) fn release_session_resources(&mut self, doomed_sid: usize, cx: &mut App) {
        let (files_opt, monitor_opt) = {
            let Some(doomed) = self.session_mut(doomed_sid) else {
                return;
            };
            doomed.link = None;
            doomed.pending_auth = None;
            doomed.pending_drop = None;
            doomed.staged_upload = None;
            doomed.transfer_task = None;
            doomed.view.read(cx).shared_handle().stop_logging();
            doomed.view.read(cx).shared_handle().abort_transfer_on_disconnect();
            (doomed.files.clone(), doomed.monitor.clone())
        };

        if let Some(files) = files_opt {
            let fid = files.entity_id();
            let survivor_link = self.sessions.iter().find_map(|other| {
                if other.id == doomed_sid {
                    return None;
                }
                if other.files.as_ref().is_some_and(|f| f.entity_id() == fid) {
                    other.link.clone().filter(|l| !l.is_closed())
                } else {
                    None
                }
            });
            if let Some(link) = survivor_link {
                files.update(cx, |f, cx| f.connected(link, cx));
            } else {
                files.update(cx, |f, cx| f.disconnected(cx));
            }
        }

        if let Some(monitor) = monitor_opt {
            let mid = monitor.entity_id();
            let survivor_link = self.sessions.iter().find_map(|other| {
                if other.id == doomed_sid {
                    return None;
                }
                if other.monitor.as_ref().is_some_and(|m| m.entity_id() == mid) {
                    other.link.clone().filter(|l| !l.is_closed())
                } else {
                    None
                }
            });
            if let Some(link) = survivor_link {
                monitor.update(cx, |m, _| m.connected(link));
            } else {
                monitor.update(cx, |m, _| m.disconnected());
            }
        }
    }

    pub(super) fn prune_tab_caches(&mut self) {
        let alive_sids: HashSet<usize> = self.sessions.iter().map(|s| s.id).collect();
        self.pane_bounds.borrow_mut().retain(|sid, _| alive_sids.contains(sid));
        let mut alive_branches = HashSet::new();
        for tab in &self.tabs {
            collect_branch_ids(&tab.tree, &mut alive_branches);
        }
        self.branch_bounds.borrow_mut().retain(|bid, _| alive_branches.contains(bid));
        let alive_files: HashSet<gpui::EntityId> = self
            .sessions
            .iter()
            .filter_map(|s| s.files.as_ref().map(|f| f.entity_id()))
            .collect();
        self.files_wishes.retain(|fid, _| alive_files.contains(fid));
        let alive_monitors: HashSet<gpui::EntityId> = self
            .sessions
            .iter()
            .filter_map(|s| s.monitor.as_ref().map(|m| m.entity_id()))
            .collect();
        self.monitor_wishes.retain(|mid, _| alive_monitors.contains(mid));
    }

    pub(super) fn focus_pane(&mut self, pane_id: usize, window: &mut Window, cx: &mut Context<Self>) {
        if self.session(pane_id).is_none() {
            return;
        }
        if let Some(tab_id) = self.tab_id_of_session(pane_id)
            && let Some(tab) = self.tab_mut(tab_id)
        {
            tab.focused = pane_id;
        }
        if self.active != Some(pane_id) {
            self.show(Some(pane_id), window, cx);
        }
    }

    pub(super) fn focus_pane_dir(
        &mut self,
        dir: FocusDir,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.has_modal() {
            return;
        }
        let Some(tab) = self.active_tab() else {
            return;
        };
        let leaves = tab.tree.leaves();
        let current = tab.focused;
        let next = pick_neighbor_pane(&self.pane_bounds.borrow(), &leaves, current, dir);
        if let Some(target) = next {
            self.focus_pane(target, window, cx);
        }
    }

    pub(super) fn split_pane_same(
        &mut self,
        target_sid: usize,
        axis: SplitAxis,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.has_modal() {
            return;
        }
        let Some(tab_id) = self.tab_id_of_session(target_sid) else {
            return;
        };
        let leaf_count = self.tab(tab_id).map_or(0, |t| t.tree.leaf_count());
        if leaf_count >= MAX_SPLIT_PANES {
            self.warn(
                i18n::tr(
                    "单个标签页最多支持分 4 个窗格",
                    "Up to 4 split panes per tab",
                ),
                window,
                cx,
            );
            return;
        }
        let Some((is_local, host_opt, reuse_link, shared_files, shared_monitor, supports_term)) =
            self.session(target_sid).map(|s| {
                (
                    s.is_local(),
                    s.host().cloned(),
                    s.link.clone().filter(|l| !l.is_closed()),
                    s.files.clone(),
                    s.monitor.clone(),
                    s.supports_terminal(),
                )
            })
        else {
            return;
        };
        if !supports_term {
            return;
        }
        if let Some(ref host) = host_opt
            && host.protocol == Protocol::Serial
        {
            self.warn(
                i18n::tr(
                    "串口设备独占，不支持同口双开；请在菜单中选择其他主机或本地终端分屏",
                    "Serial port is exclusive — choose Local Terminal or another host to split",
                ),
                window,
                cx,
            );
            return;
        }

        // 确保当前标签切回终端视图。
        self.set_tab_view_mode(tab_id, Tab::Terminal, cx);

        if is_local {
            let new_sid = self.spawn_local_session(window, cx);
            self.attach_split_leaf(tab_id, target_sid, new_sid, axis, window, cx);
            return;
        }

        let Some(host) = host_opt else {
            return;
        };
        let live_host = self.hosts.get(host.id).cloned().unwrap_or_else(|| host.clone());
        let same_conn = live_host.protocol == Protocol::Ssh
            && live_host.addr == host.addr
            && live_host.port == host.port
            && live_host.user == host.user
            && live_host.proxy_id == host.proxy_id
            && live_host.auth == host.auth
            && live_host.ssh_opts().jump_id == host.ssh_opts().jump_id
            && live_host.ssh_opts().forward_agent == host.ssh_opts().forward_agent;
        if same_conn && let Some(link) = reuse_link {
            let new_sid =
                self.spawn_multiplexed_ssh_session(live_host, link, shared_files, shared_monitor, window, cx);
            self.attach_split_leaf(tab_id, target_sid, new_sid, axis, window, cx);
            return;
        }

        // 未连上、连接参数已改或 Telnet：先建独立占位窗格，再发起连接。
        let new_sid = self.spawn_standalone_session_placeholder(&live_host, window, cx);
        self.attach_split_leaf(tab_id, target_sid, new_sid, axis, window, cx);
        self.start_inner(live_host, HopOverrides::new(), Some(new_sid), window, cx);
    }

    pub(super) fn split_with_target(
        &mut self,
        tab_id: usize,
        target_sid: usize,
        axis: SplitAxis,
        target: Option<Host>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.has_modal() {
            return;
        }
        let Some(tab) = self.tab(tab_id) else {
            return;
        };
        if tab.tree.leaf_count() >= MAX_SPLIT_PANES {
            self.warn(
                i18n::tr(
                    "单个标签页最多支持分 4 个窗格",
                    "Up to 4 split panes per tab",
                ),
                window,
                cx,
            );
            return;
        }
        let anchor_sid = if tab.tree.contains(target_sid) {
            target_sid
        } else {
            tab.focused
        };
        let Some(host) = target else {
            self.set_tab_view_mode(tab_id, Tab::Terminal, cx);
            let new_sid = self.spawn_local_session(window, cx);
            self.attach_split_leaf(tab_id, anchor_sid, new_sid, axis, window, cx);
            return;
        };
        if !matches!(host.protocol, Protocol::Ssh | Protocol::Telnet | Protocol::Serial) {
            self.warn(
                i18n::tr(
                    "此协议不支持在终端分屏中打开",
                    "This protocol cannot be opened in a terminal split pane",
                ),
                window,
                cx,
            );
            return;
        }
        if host.protocol == Protocol::Serial {
            let norm = crate::serial::validate_device_path(&host.addr).ok();
            let occupied = self.sessions.iter().any(|s| {
                let Some(h) = s.host() else {
                    return false;
                };
                if h.protocol != Protocol::Serial
                    || !matches!(s.status, Status::Connecting | Status::Connected)
                {
                    return false;
                }
                match (&norm, crate::serial::validate_device_path(&h.addr).ok()) {
                    (Some(a), Some(b)) => a.eq_ignore_ascii_case(&b),
                    _ => h.addr.eq_ignore_ascii_case(&host.addr),
                }
            });
            if occupied {
                self.warn(
                    i18n::tr(
                        "该串口正在另一个窗格或标签中使用，不能重复打开",
                        "This serial port is already open in another pane or tab",
                    ),
                    window,
                    cx,
                );
                return;
            }
        }
        self.set_tab_view_mode(tab_id, Tab::Terminal, cx);
        let new_sid = self.spawn_standalone_session_placeholder(&host, window, cx);
        self.attach_split_leaf(tab_id, anchor_sid, new_sid, axis, window, cx);
        self.start_inner(host, HopOverrides::new(), Some(new_sid), window, cx);
    }

    pub(super) fn attach_split_leaf(
        &mut self,
        tab_id: usize,
        anchor_sid: usize,
        new_sid: usize,
        axis: SplitAxis,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let branch_id = self.alloc_branch_id();
        let split_ok = self.tab_mut(tab_id).is_some_and(|tab| {
            if tab.tree.split_leaf(anchor_sid, new_sid, branch_id, axis) {
                tab.focused = new_sid;
                true
            } else {
                false
            }
        });
        if !split_ok {
            self.release_session_resources(new_sid, cx);
            if let Some(idx) = self.sessions.iter().position(|s| s.id == new_sid) {
                let mut doomed = self.sessions.remove(idx);
                doomed.reconnect = None;
                drop(doomed);
            }
            self.prune_tab_caches();
            return;
        }
        self.show(Some(new_sid), window, cx);
    }

    pub(super) fn set_tab_view_mode(&mut self, tab_id: usize, mode: Tab, cx: &mut App) {
        let leaves = self.tab(tab_id).map(|t| t.tree.leaves()).unwrap_or_default();
        let mut to_hide = Vec::new();
        let mut seen = HashSet::new();
        for sid in leaves {
            if let Some(s) = self.session_mut(sid) {
                s.tab = mode;
                if mode != Tab::Monitor
                    && let Some(m) = s.monitor.clone()
                    && seen.insert(m.entity_id())
                {
                    to_hide.push(m);
                }
            }
        }
        for m in to_hide {
            m.update(cx, |monitor, cx| monitor.hidden(cx));
        }
    }

    pub(super) fn duplicate_tab(
        &mut self,
        tab_id: usize,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.has_modal() {
            return;
        }
        let Some((focused_sid, color)) = self.tab(tab_id).map(|t| (t.focused, t.color)) else {
            return;
        };
        let Some((is_local, host_opt)) = self
            .session(focused_sid)
            .map(|s| (s.is_local(), s.host().cloned()))
        else {
            return;
        };
        if is_local {
            let sid = self.spawn_local_session(window, cx);
            self.register_new_tab(sid, Some(tab_id), color);
            self.show(Some(sid), window, cx);
            return;
        }
        let Some(host) = host_opt else {
            return;
        };
        if host.protocol == Protocol::Serial {
            self.warn(
                i18n::tr(
                    "串口设备独占，不支持克隆为第二个会话",
                    "Serial port is exclusive and cannot be duplicated",
                ),
                window,
                cx,
            );
            return;
        }
        let live_host = self.hosts.get(host.id).cloned().unwrap_or(host);
        let sid = self.spawn_standalone_session_placeholder(&live_host, window, cx);
        self.register_new_tab(sid, Some(tab_id), color);
        self.show(Some(sid), window, cx);
        self.start_inner(live_host, HopOverrides::new(), Some(sid), window, cx);
    }

    pub(super) fn set_tab_color(
        &mut self,
        tab_id: usize,
        color: Option<TabColor>,
        cx: &mut Context<Self>,
    ) {
        if let Some(tab) = self.tab_mut(tab_id) {
            tab.color = color;
            cx.notify();
        }
    }

    pub(super) fn toggle_tab_lock(
        &mut self,
        tab_id: usize,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(tab) = self.tab_mut(tab_id) else {
            return;
        };
        tab.locked = !tab.locked;
        let _ = window;
        cx.notify();
    }

    pub(super) fn move_tab_before(
        &mut self,
        dragged_tab_id: usize,
        target_tab_id: usize,
        cx: &mut Context<Self>,
    ) {
        if reorder_before(&mut self.tabs, dragged_tab_id, target_tab_id) {
            cx.notify();
        }
    }

    pub(super) fn move_tab_to_end(&mut self, dragged_tab_id: usize, cx: &mut Context<Self>) {
        if reorder_to_end(&mut self.tabs, dragged_tab_id) {
            cx.notify();
        }
    }

    pub(super) fn warn_tab_locked(&self, window: &mut Window, cx: &mut Context<Self>) {
        self.warn(
            i18n::tr(
                "标签页已锁定防误关，右键菜单可解锁",
                "Tab is locked to prevent closing — right-click to unlock",
            ),
            window,
            cx,
        );
    }

    pub(super) fn ask_close_tab(
        &mut self,
        tab_id: usize,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(tab) = self.tab(tab_id) else {
            return;
        };
        if tab.locked {
            self.warn_tab_locked(window, cx);
            return;
        }
        let sids = tab.tree.leaves();
        if self.unfinished_for_sessions(&sids, cx) == 0 {
            self.close_tabs_now(&[tab_id], window, cx);
            return;
        }
        self.dialog = Some(Dialog::Close(CloseTarget::Tabs(vec![tab_id])));
        window.focus(&self.dialog_focus, cx);
        cx.notify();
    }

    pub(super) fn ask_close_pane(
        &mut self,
        pane_id: usize,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(tab) = self.tab_of_session(pane_id) else {
            return;
        };
        if tab.tree.leaf_count() <= 1 {
            self.ask_close_tab(tab.tab_id, window, cx);
            return;
        }
        if self.unfinished_for_sessions(&[pane_id], cx) == 0 {
            self.close_pane_now(pane_id, window, cx);
            return;
        }
        self.dialog = Some(Dialog::Close(CloseTarget::Pane(pane_id)));
        window.focus(&self.dialog_focus, cx);
        cx.notify();
    }

    pub(super) fn close_active_pane_or_tab(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.has_modal() {
            return;
        }
        if let Some(sid) = self.active {
            self.ask_close_pane(sid, window, cx);
        }
    }

    pub(super) fn ask_close_other_tabs(
        &mut self,
        keep_tab_id: usize,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let targets = unlocked_other_tab_ids(&self.tabs, keep_tab_id);
        if targets.is_empty() {
            return;
        }
        let sids: Vec<usize> = targets
            .iter()
            .filter_map(|tid| self.tab(*tid).map(|t| t.tree.leaves()))
            .flatten()
            .collect();
        if self.unfinished_for_sessions(&sids, cx) == 0 {
            self.close_tabs_now(&targets, window, cx);
            return;
        }
        self.dialog = Some(Dialog::Close(CloseTarget::Tabs(targets)));
        window.focus(&self.dialog_focus, cx);
        cx.notify();
    }

    pub(super) fn ask_close_tabs_to_right(
        &mut self,
        from_tab_id: usize,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let targets = unlocked_right_tab_ids(&self.tabs, from_tab_id);
        if targets.is_empty() {
            return;
        }
        let sids: Vec<usize> = targets
            .iter()
            .filter_map(|tid| self.tab(*tid).map(|t| t.tree.leaves()))
            .flatten()
            .collect();
        if self.unfinished_for_sessions(&sids, cx) == 0 {
            self.close_tabs_now(&targets, window, cx);
            return;
        }
        self.dialog = Some(Dialog::Close(CloseTarget::Tabs(targets)));
        window.focus(&self.dialog_focus, cx);
        cx.notify();
    }

    pub(super) fn close_pane_now(
        &mut self,
        pane_id: usize,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.split_drag = None;
        let Some(tab_pos) = self.tabs.iter().position(|t| t.tree.contains(pane_id)) else {
            return;
        };
        self.release_session_resources(pane_id, cx);
        if let Some(idx) = self.sessions.iter().position(|s| s.id == pane_id) {
            let mut doomed = self.sessions.remove(idx);
            doomed.reconnect = None;
            drop(doomed);
        }
        self.broadcast.targets.remove(&pane_id);
        self.pane_bounds.borrow_mut().remove(&pane_id);

        let old_tree = self.tabs[tab_pos].tree.clone();
        let (_, next_tree) = old_tree.remove_leaf(pane_id);
        match next_tree {
            None => {
                self.tabs.remove(tab_pos);
                let next_sid = if self.active == Some(pane_id) {
                    self.tabs
                        .get(tab_pos)
                        .or_else(|| self.tabs.last())
                        .map(|t| t.focused)
                } else {
                    self.active
                };
                self.prune_tab_caches();
                self.show(next_sid, window, cx);
            }
            Some(tree) => {
                let fallback = tree.leaves().first().copied();
                let tab = &mut self.tabs[tab_pos];
                tab.tree = tree;
                if tab.focused == pane_id {
                    if let Some(sid) = fallback {
                        tab.focused = sid;
                    }
                }
                let next_sid = if self.active == Some(pane_id) {
                    fallback
                } else {
                    self.active
                };
                self.prune_tab_caches();
                self.show(next_sid, window, cx);
            }
        }
        cx.notify();
    }

    pub(super) fn close_tabs_now(
        &mut self,
        tab_ids: &[usize],
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.split_drag = None;
        let id_set: HashSet<usize> = tab_ids.iter().copied().collect();
        let mut sids_to_close = Vec::new();
        let mut first_removed_pos: Option<usize> = None;
        for (idx, tab) in self.tabs.iter().enumerate() {
            if id_set.contains(&tab.tab_id) {
                if first_removed_pos.is_none() {
                    first_removed_pos = Some(idx);
                }
                sids_to_close.extend(tab.tree.leaves());
            }
        }
        if sids_to_close.is_empty() {
            return;
        }
        let closing_active = self.active.is_some_and(|sid| sids_to_close.contains(&sid));
        for &sid in &sids_to_close {
            self.release_session_resources(sid, cx);
            self.broadcast.targets.remove(&sid);
        }
        let sid_set: HashSet<usize> = sids_to_close.into_iter().collect();
        self.sessions.retain_mut(|s| {
            if sid_set.contains(&s.id) {
                s.reconnect = None;
                false
            } else {
                true
            }
        });
        self.tabs.retain(|t| !id_set.contains(&t.tab_id));
        self.prune_tab_caches();
        let next_sid = if closing_active {
            let pos = first_removed_pos.unwrap_or(0);
            self.tabs
                .get(pos)
                .or_else(|| self.tabs.last())
                .map(|t| t.focused)
        } else {
            self.active
        };
        self.show(next_sid, window, cx);
        cx.notify();
    }

    pub(super) fn update_split_drag(
        &mut self,
        position: Point<Pixels>,
        cx: &mut Context<Self>,
    ) {
        let Some(drag) = self.split_drag else {
            return;
        };
        let Some(bounds) = self.branch_bounds.borrow().get(&drag.branch_id).copied() else {
            return;
        };
        let raw = match drag.axis {
            SplitAxis::Horizontal => {
                let w = f32::from(bounds.size.width).max(1.0);
                (f32::from(position.x) - f32::from(bounds.origin.x)) / w
            }
            SplitAxis::Vertical => {
                let h = f32::from(bounds.size.height).max(1.0);
                (f32::from(position.y) - f32::from(bounds.origin.y)) / h
            }
        };
        if let Some(tab) = self.tab_mut(drag.tab_id)
            && tab.tree.set_branch_ratio(drag.branch_id, raw)
        {
            cx.notify();
        }
    }

    pub(super) fn reset_split_ratio(
        &mut self,
        tab_id: usize,
        branch_id: usize,
        cx: &mut Context<Self>,
    ) {
        if let Some(tab) = self.tab_mut(tab_id)
            && tab.tree.set_branch_ratio(branch_id, 0.5)
        {
            cx.notify();
        }
    }

    pub(super) fn has_unlocked_other_tabs(&self, keep_tab_id: usize) -> bool {
        !unlocked_other_tab_ids(&self.tabs, keep_tab_id).is_empty()
    }

    pub(super) fn has_unlocked_right_tabs(&self, from_tab_id: usize) -> bool {
        !unlocked_right_tab_ids(&self.tabs, from_tab_id).is_empty()
    }

    pub(super) fn close_target_count(&self, target: &CloseTarget, cx: &App) -> usize {
        match target {
            CloseTarget::Pane(sid) => self.unfinished_for_sessions(&[*sid], cx),
            CloseTarget::Tabs(tab_ids) => {
                let sids: Vec<usize> = tab_ids
                    .iter()
                    .filter_map(|tid| self.tab(*tid).map(|t| t.tree.leaves()))
                    .flatten()
                    .collect();
                self.unfinished_for_sessions(&sids, cx)
            }
        }
    }
}

fn collect_branch_ids(node: &SplitNode, out: &mut HashSet<usize>) {
    if let SplitNode::Branch {
        id, first, second, ..
    } = node
    {
        out.insert(*id);
        collect_branch_ids(first, out);
        collect_branch_ids(second, out);
    }
}

/// 顶栏上的颜色标记小圆点与拖动把手样式辅助。
pub(super) fn tab_color_swatch(color: Option<TabColor>, active: bool, p: &theme::Palette) -> Div {
    let base = div().flex_none().size(px(15.)).rounded_full();
    match color {
        None => base
            .border_1()
            .border_color(rgb(if active { p.primary } else { p.text_3 }))
            .bg(gpui::transparent_black()),
        Some(c) => base.bg(rgb(c.hex())).when(active, |this| {
            this.border_2().border_color(rgb(p.primary))
        }),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn split_node_supports_4_way_split_ratio_clamp_and_collapse() {
        let mut root = SplitNode::Leaf(10);
        assert_eq!(root.leaf_count(), 1);
        assert!(root.split_leaf(10, 11, 100, SplitAxis::Horizontal));
        assert!(root.split_leaf(11, 12, 101, SplitAxis::Vertical));
        assert!(root.split_leaf(10, 13, 102, SplitAxis::Vertical));
        assert_eq!(root.leaves(), vec![10, 13, 11, 12]);
        assert_eq!(root.leaf_count(), 4);

        // 比例限幅在 [0.15, 0.85]，NaN 回到 0.5。
        assert!(root.set_branch_ratio(100, 0.02));
        match &root {
            SplitNode::Branch { ratio, .. } => assert!((*ratio - MIN_SPLIT_RATIO).abs() < 1e-6),
            _ => panic!("expected branch"),
        }
        assert!(root.set_branch_ratio(100, 0.99));
        match &root {
            SplitNode::Branch { ratio, .. } => assert!((*ratio - MAX_SPLIT_RATIO).abs() < 1e-6),
            _ => panic!("expected branch"),
        }
        assert!(root.set_branch_ratio(100, f32::NAN));
        match &root {
            SplitNode::Branch { ratio, .. } => assert!((*ratio - 0.5).abs() < 1e-6),
            _ => panic!("expected branch"),
        }

        // 删除叶子自动坍缩父分支。
        let (ok, after) = root.remove_leaf(13);
        assert!(ok);
        let after = after.unwrap();
        assert_eq!(after.leaves(), vec![10, 11, 12]);
        let (ok, after) = after.remove_leaf(10);
        assert!(ok);
        let after = after.unwrap();
        assert_eq!(after.leaves(), vec![11, 12]);
        let (ok, after) = after.remove_leaf(11);
        assert!(ok);
        assert_eq!(after, Some(SplitNode::Leaf(12)));
        let (ok, after) = after.unwrap().remove_leaf(12);
        assert!(ok);
        assert!(after.is_none());
    }

    #[test]
    fn tab_reorder_and_lock_filters_work() {
        let mut tabs = vec![
            TabEntry::single(1, 10),
            TabEntry::single(2, 20),
            TabEntry::single(3, 30),
            TabEntry::single(4, 40),
        ];
        tabs[2].locked = true;

        assert!(reorder_before(&mut tabs, 4, 1));
        assert_eq!(
            tabs.iter().map(|t| t.tab_id).collect::<Vec<_>>(),
            vec![4, 1, 2, 3]
        );
        assert!(reorder_to_end(&mut tabs, 4));
        assert_eq!(
            tabs.iter().map(|t| t.tab_id).collect::<Vec<_>>(),
            vec![1, 2, 3, 4]
        );
        assert!(!reorder_to_end(&mut tabs, 4));

        // 跳过已锁定标签 3。
        assert_eq!(unlocked_other_tab_ids(&tabs, 1), vec![2, 4]);
        assert_eq!(unlocked_right_tab_ids(&tabs, 1), vec![2, 4]);
        assert_eq!(unlocked_right_tab_ids(&tabs, 2), vec![4]);
        assert_eq!(unlocked_right_tab_ids(&tabs, 4), Vec::<usize>::new());
    }

    #[test]
    fn tab_color_palette_has_5_distinct_hexes() {
        let hexes: HashSet<u32> = TabColor::ALL.iter().map(|c| c.hex()).collect();
        assert_eq!(hexes.len(), 5);
    }

    #[test]
    fn neighbor_focus_uses_bounds_geometry() {
        let mut bounds = HashMap::new();
        bounds.insert(1, Bounds::new(point(px(0.), px(0.)), gpui::size(px(400.), px(400.))));
        bounds.insert(2, Bounds::new(point(px(407.), px(0.)), gpui::size(px(400.), px(200.))));
        bounds.insert(3, Bounds::new(point(px(407.), px(207.)), gpui::size(px(400.), px(200.))));
        let leaves = [1, 2, 3];
        assert_eq!(pick_neighbor_pane(&bounds, &leaves, 1, FocusDir::Right), Some(2));
        assert_eq!(pick_neighbor_pane(&bounds, &leaves, 2, FocusDir::Down), Some(3));
        assert_eq!(pick_neighbor_pane(&bounds, &leaves, 3, FocusDir::Up), Some(2));
        assert_eq!(pick_neighbor_pane(&bounds, &leaves, 2, FocusDir::Left), Some(1));
    }
}
