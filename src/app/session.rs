//! 会话页：终端（支持单标签最多 4 个自由分屏窗格）、文件管理、监控三个页签，右上角工具和状态栏。快捷命令那一排在 shortcuts 里。

use super::{
    tabs::{SplitAxis, SplitDrag, SplitNode},
    *,
};
use crate::{copy, i18n::{self, Lang}, monitor::Trouble, term_assist, theme};
use gpui::{AnyElement, CursorStyle, Div, FontWeight, MouseButton, Stateful, canvas};
use gpui_component::tooltip::Tooltip;

fn disabled_tab(this: Stateful<Div>, note: &'static str) -> Stateful<Div> {
    this.cursor_not_allowed()
        .opacity(0.45)
        .tooltip(move |window, cx| Tooltip::new(note).build(window, cx))
}

impl AppView {
    pub(super) fn session_page(
        &self,
        session: &Session,
        window: &Window,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let p = theme::current(cx);
        let id = session.id;
        let view = session.view.clone();
        let finding = session.find.is_some();
        let in_terminal = session.tab == Tab::Terminal;
        let tab_entry = self.tab_of_session(id);
        let leaves = tab_entry
            .map(|t| t.tree.leaves())
            .unwrap_or_else(|| vec![id]);
        let is_split = leaves.len() > 1;
        let tab_id = tab_entry.map(|t| t.tab_id).unwrap_or(0);
        let can_split = leaves.len() < MAX_SPLIT_PANES;

        let any_term = leaves
            .iter()
            .any(|&sid| self.session(sid).is_some_and(|s| !s.is_sftp()));
        let any_files = leaves
            .iter()
            .any(|&sid| self.session(sid).is_some_and(|s| s.supports_files()));
        let any_monitor = leaves
            .iter()
            .any(|&sid| self.session(sid).is_some_and(|s| s.supports_monitor()));

        let tab = |id: &'static str, name: &str, label: &'static str, active: bool| {
            let tone = if active { p.primary } else { p.text_2 };
            row()
                .id(id)
                .flex_none()
                .h(px(30.))
                .px(px(10.))
                .gap(px(6.))
                .rounded(px(7.))
                .when(active, |this| this.bg(rgb(p.active)))
                .child(icon(name, 16., tone))
                .child(text(label, 13., tone))
        };
        let local = session.is_local();
        let sftp = session.is_sftp();
        let telnet = session.is_telnet();
        let serial = session.is_serial();
        let c = copy::get();
        let files_tip = if any_files {
            None
        } else if local {
            Some(c.local_no_files)
        } else if telnet {
            Some(c.telnet_no_files)
        } else if serial {
            Some(c.serial_no_files)
        } else {
            None
        };
        let monitor_tip = if any_monitor {
            None
        } else if local {
            Some(c.local_no_monitor)
        } else if sftp {
            Some(c.sftp_no_monitor)
        } else if telnet {
            Some(c.telnet_no_monitor)
        } else if serial {
            Some(c.serial_no_monitor)
        } else {
            None
        };
        let split_right_tip = if cfg!(target_os = "macos") {
            i18n::tr("向右分屏 (⌘D)", "Split Right (⌘D)")
        } else {
            i18n::tr("向右分屏 (Ctrl+Shift+D)", "Split Right (Ctrl+Shift+D)")
        };
        let split_down_tip = if cfg!(target_os = "macos") {
            i18n::tr("向下分屏 (⌘⇧D)", "Split Down (⌘⇧D)")
        } else {
            i18n::tr("向下分屏 (Alt+Shift+D)", "Split Down (Alt+Shift+D)")
        };
        let tools = row()
            .h(px(48.))
            .flex_none()
            .min_w_0()
            .overflow_x_hidden()
            .px(px(14.))
            .gap(px(5.))
            .border_b_1()
            .border_color(rgb(p.line))
            .child(if !any_term {
                disabled_tab(tab("t-term", "square-terminal", i18n::tr("终端", "Terminal"), false), c.sftp_no_term)
            } else {
                clickable(p, tab("t-term", "square-terminal", i18n::tr("终端", "Terminal"), in_terminal)).on_click(
                    cx.listener(move |this, _, window, cx| {
                        this.switch(id, Tab::Terminal, window, cx)
                    }),
                )
            })
            .child(if let Some(note) = files_tip {
                disabled_tab(tab("t-files", "folder", i18n::tr("文件管理", "Files"), false), note)
            } else {
                clickable(p, tab("t-files", "folder", i18n::tr("文件管理", "Files"), session.tab == Tab::Files))
                    .on_click(cx.listener(move |this, _, window, cx| {
                        this.switch(id, Tab::Files, window, cx)
                    }))
            })
            .child(if let Some(note) = monitor_tip {
                disabled_tab(tab("t-monitor", "activity", i18n::tr("监控", "Monitor"), false), note)
            } else {
                clickable(p, tab("t-monitor", "activity", i18n::tr("监控", "Monitor"), session.tab == Tab::Monitor))
                    .on_click(cx.listener(move |this, _, window, cx| {
                        this.switch(id, Tab::Monitor, window, cx)
                    }))
            })
            .child(div().flex_1())
            // 这几个是终端的工具，在别的页签里收起来。
            .when(in_terminal, |this| {
                this.child(
                    clickable(
                        p,
                        icon_button_in(p, "t-split-h", "columns-2", 15.5, is_split),
                    )
                    .when(!can_split, |b| b.opacity(0.45).cursor_not_allowed())
                    .tooltip(move |window, cx| Tooltip::new(split_right_tip).build(window, cx))
                    .on_click(cx.listener(move |this, _, window, cx| {
                        this.split_pane_same(id, SplitAxis::Horizontal, window, cx)
                    })),
                )
                .child(
                    clickable(p, icon_button(p, "t-split-v", "rows-2", 15.5))
                        .when(!can_split, |b| b.opacity(0.45).cursor_not_allowed())
                        .tooltip(move |window, cx| Tooltip::new(split_down_tip).build(window, cx))
                        .on_click(cx.listener(move |this, _, window, cx| {
                            this.split_pane_same(id, SplitAxis::Vertical, window, cx)
                        })),
                )
                .child(
                    clickable(p, icon_button(p, "t-split-pick", "split", 15.5))
                        .when(!can_split, |b| b.opacity(0.45).cursor_not_allowed())
                        .tooltip(|window, cx| {
                            Tooltip::new(i18n::tr("在分屏打开其他主机…", "Split with Host…")).build(window, cx)
                        })
                        .on_click(cx.listener(move |this, event: &ClickEvent, window, cx| {
                            if !can_split {
                                return;
                            }
                            this.open_menu(
                                Owner::SplitPicker {
                                    tab_id,
                                    target_sid: id,
                                    axis: SplitAxis::Horizontal,
                                },
                                At::Button(event.position()),
                                window,
                                cx,
                            );
                        })),
                )
                .children(self.terminal_tools(id, finding, &view, cx))
                .child(self.broadcast_tool_button(cx))
            })
            .when(session.supports_forwards(), |this| {
                let host_id = session.host().map(|h| h.id);
                let active_on = host_id.is_some_and(|hid| self.active_forwards_for_host(hid) > 0);
                this.child(
                    clickable(p, icon_button_in(p, "t-forward", "waypoints", 16., active_on))
                        .tooltip(|window, cx| Tooltip::new(i18n::tr("端口转发", "Port Forwarding")).build(window, cx))
                        .on_click(cx.listener(move |this, _, window, cx| {
                            this.open_forwards(host_id, window, cx)
                        })),
                )
            })
            .child(
                clickable(p, tab("ai", "sparkles", i18n::tr("AI 助手", "AI Assistant"), session.ai.open)).on_click(
                    cx.listener(move |this, _, window, cx| this.toggle_ai(id, window, cx)),
                ),
            )
            .child(clickable(p, icon_button(p, "full", "maximize", 16.)).on_click(cx.listener(
                |this, _, _, cx| {
                    this.sidebar = !this.sidebar;
                    cx.notify();
                },
            )));

        let transfer_snap = session
            .view
            .read(cx)
            .shared_handle()
            .transfer_state()
            .snapshot()
            .filter(|s| s.id != session.transfer_card_dismissed_id);
        let log_snap = session.view.read(cx).shared_handle().log_snapshot();
        let hl_active = session.view.read(cx).is_highlight_active();
        let hl_count = term_assist::active_rule_count();
        let ghost_active = session.view.read(cx).shared_handle().has_ghost_suggestion();
        let transferring = transfer_snap.as_ref().is_some_and(|s| s.phase.is_active());
        let (state, tone, back) = if transferring {
            (
                i18n::tr("传输中", "Transferring"),
                p.ok_text,
                p.ok_soft,
            )
        } else if session
            .reconnect
            .as_ref()
            .is_some_and(|rc| !rc.paused && rc.remaining_secs > 0)
        {
            (
                i18n::tr("等待重连", "Reconnecting"),
                p.warn_text,
                p.warn_soft,
            )
        } else {
            match &session.status {
                Status::Connected => (
                    if local { i18n::tr("运行中", "Running") } else { i18n::tr("已连接", "Connected") },
                    p.ok_text,
                    p.ok_soft,
                ),
                Status::Connecting => (
                    if local { i18n::tr("正在打开", "Starting") } else { i18n::tr("正在连接", "Connecting") },
                    p.warn_text,
                    p.warn_soft,
                ),
                Status::Closed => (
                    if local { i18n::tr("已结束", "Exited") } else { i18n::tr("已断开", "Disconnected") },
                    p.text_3,
                    p.badge,
                ),
                Status::Failed(_) => (
                    if local { i18n::tr("打不开", "Failed") } else { i18n::tr("没连上", "Failed") },
                    p.danger_text,
                    p.danger_soft,
                ),
            }
        };
        let jump_suffix = session
            .host()
            .and_then(|h| self.hosts.get(h.id).unwrap_or(h).ssh_opts().jump_id)
            .and_then(|jid| self.hosts.get(jid))
            .map(|jh| match i18n::live() {
                Lang::ZhCn => format!(" · 经 {}", jh.name),
                Lang::En => format!(" · via {}", jh.name),
            })
            .unwrap_or_default();
        let pane_pos = leaves.iter().position(|&sid| sid == id).map_or(1, |i| i + 1);
        let hl_suffix = if in_terminal && hl_active && hl_count > 0 {
            match i18n::live() {
                Lang::ZhCn => format!(" · 正则高亮 {hl_count} 条生效"),
                Lang::En => format!(" · Highlight ({hl_count})"),
            }
        } else {
            String::new()
        };
        let subtitle = if in_terminal && is_split {
            match i18n::live() {
                Lang::ZhCn => format!(
                    "焦点窗格 {pane_pos}/{}：{}{}（上限 {MAX_SPLIT_PANES} 窗格）",
                    leaves.len(),
                    session.subtitle(),
                    jump_suffix
                ),
                Lang::En => format!(
                    "Pane {pane_pos}/{}: {}{} (max {MAX_SPLIT_PANES})",
                    leaves.len(),
                    session.subtitle(),
                    jump_suffix
                ),
            }
        } else {
            format!("{}{jump_suffix}{hl_suffix}", session.subtitle())
        };
        let size = view.read(cx).size();
        let small = |content: String| text(content, 11.5, p.text_3);
        let status = row()
            .flex_none()
            .h(px(28.))
            .px(px(16.))
            .gap(px(14.))
            .border_t_1()
            .border_color(rgb(p.line))
            .bg(rgb(p.side))
            .child(
                row()
                    .h(px(18.))
                    .px(px(7.))
                    .rounded(px(5.))
                    .bg(rgb(back))
                    .child(text(state, 11., tone)),
            )
            .child(small(subtitle).flex_1().min_w_0().truncate())
            .when(in_terminal, |this| {
                this.when_some(log_snap.as_ref(), |row, snap| {
                    let lbl = match i18n::live() {
                        Lang::ZhCn => format!("日志 {}", term_assist::format_log_bytes(snap.bytes)),
                        Lang::En => format!("Log {}", term_assist::format_log_bytes(snap.bytes)),
                    };
                    row.child(small(lbl))
                })
                .child(small(format!("{} × {}", size.cols, size.rows)))
                .child(small("UTF-8".into()))
                .child(small("xterm-256color".into()))
            })
            .when(session.tab == Tab::Files && !sftp && self.settings.sftp_follow_terminal, |this| {
                let remote_path = session
                    .files
                    .as_ref()
                    .map(|f| f.read(cx).pane(crate::files::Side::Remote).at.shown())
                    .unwrap_or_default();
                let lbl = match i18n::live() {
                    Lang::ZhCn => format!("跟随终端：{remote_path}"),
                    Lang::En => format!("Following: {remote_path}"),
                };
                this.child(small(lbl).max_w(px(320.)).truncate())
            })
            .when(session.tab == Tab::Monitor, |this| {
                if let Some(m) = &session.monitor {
                    let m = m.read(cx);
                    let rtt_lbl = m.rtt_ms().map(|ms| format!("RTT {ms} ms"));
                    let swap_lbl = m.swap().filter(|sw| sw.total > 0).map(|sw| {
                        format!("Swap {}/{}", files::size(sw.used), files::size(sw.total))
                    });
                    let io_lbl = m.disk_io().map(|[r, w]| {
                        match i18n::live() {
                            Lang::ZhCn => format!("磁盘读 {}/s · 写 {}/s", files::size(r), files::size(w)),
                            Lang::En => format!("Disk R {}/s · W {}/s", files::size(r), files::size(w)),
                        }
                    });
                    let mode_lbl = if m.is_deep_polling() {
                        i18n::tr("深度轮询中 · 切走即停", "Deep polling · stops on switch")
                    } else {
                        i18n::tr("概览 3s 采集", "Overview 3s")
                    };
                    this.when_some(rtt_lbl, |r, s| r.child(small(s)))
                        .when_some(swap_lbl, |r, s| r.child(small(s)))
                        .when_some(io_lbl, |r, s| r.child(small(s)))
                        .child(small(mode_lbl.into()))
                } else {
                    this
                }
            });

        let any_synced = in_terminal
            && leaves
                .iter()
                .any(|&sid| self.is_tab_live_synced(sid, cx));

        let notice_el = self.notice(session, cx);
        let show_ghost_pill = in_terminal
            && ghost_active
            && notice_el.is_none()
            && session.pending_drop.is_none()
            && transfer_snap.is_none();
        let body = match session.tab {
            Tab::Terminal if is_split => {
                let tree_el = tab_entry
                    .map(|entry| {
                        self.render_split_node(
                            tab_id,
                            &entry.tree,
                            &leaves,
                            entry.focused,
                            can_split,
                            cx,
                        )
                    })
                    .unwrap_or_else(|| div().flex_1().into_any_element());
                col()
                    .relative()
                    .flex_1()
                    .min_h_0()
                    .bg(rgb(p.page))
                    .when(any_synced, |this| this.child(self.sync_keys_banner(cx)))
                    .child(
                        div()
                            .flex()
                            .flex_1()
                            .w_full()
                            .min_w_0()
                            .min_h_0()
                            .p(px(6.))
                            .child(tree_el),
                    )
                    .when(show_ghost_pill, |this| this.child(self.ghost_hint_pill(p)))
                    .into_any_element()
            }
            Tab::Terminal => {
                let synced_here = self.is_tab_live_synced(id, cx);
                let drop_card = session
                    .pending_drop
                    .as_ref()
                    .map(|drop| self.render_term_drop_menu(session, drop, cx));
                let transfer_card = transfer_snap
                    .as_ref()
                    .map(|snap| self.render_term_transfer_card(session, snap, cx));
                let base = div().relative().flex_1().min_h_0();
                if synced_here {
                    base.on_drop::<gpui::ExternalPaths>(cx.listener(
                        move |this, paths: &gpui::ExternalPaths, window, cx| {
                            this.on_terminal_external_drop(id, paths.paths().to_vec(), window, cx);
                        },
                    ))
                    .child(
                        col()
                            .size_full()
                            .child(self.sync_keys_banner(cx))
                            .child(
                                div()
                                    .relative()
                                    .flex_1()
                                    .min_h_0()
                                    .bg(rgb(p.term_bg))
                                    .pt(px(8.))
                                    .pl(px(14.))
                                    .pr(px(6.))
                                    .child(view)
                                    .children(self.find_bar(session, cx))
                                    .children(drop_card)
                                    .children(transfer_card)
                                    .when(show_ghost_pill, |this| {
                                        this.child(self.ghost_hint_pill(p))
                                    }),
                            ),
                    )
                    // 用浮层描边，避免切换同步时改变终端像素尺寸触发多余 SIGWINCH。
                    .child(div().absolute().inset_0().border_2().border_color(rgb(p.warn)))
                    .children(notice_el)
                    .into_any_element()
                } else {
                    base.bg(rgb(p.term_bg))
                        .pt(px(8.))
                        .pl(px(14.))
                        .pr(px(6.))
                        .on_drop::<gpui::ExternalPaths>(cx.listener(
                            move |this, paths: &gpui::ExternalPaths, window, cx| {
                                this.on_terminal_external_drop(id, paths.paths().to_vec(), window, cx);
                            },
                        ))
                        .child(view)
                        .children(self.find_bar(session, cx))
                        .children(drop_card)
                        .children(transfer_card)
                        .when(show_ghost_pill, |this| this.child(self.ghost_hint_pill(p)))
                        .children(notice_el)
                        .into_any_element()
                }
            }
            Tab::Files => div()
                .relative()
                .flex_1()
                .min_h_0()
                .children(session.files.clone())
                .children(self.notice(session, cx))
                .into_any_element(),
            Tab::Monitor => {
                let inner = match session.monitor.as_ref() {
                    Some(monitor) => match monitor.read(cx).trouble() {
                        Some(why) => Some(self.no_monitor(session, why, cx).into_any_element()),
                        None => Some(monitor.clone().into_any_element()),
                    },
                    None => None,
                };
                div()
                    .relative()
                    .flex_1()
                    .min_h_0()
                    .children(inner)
                    .children(self.notice(session, cx))
                    .into_any_element()
            }
        };

        let main_col = col()
            .flex_1()
            .min_w_0()
            .min_h_0()
            .bg(rgb(p.card))
            .child(tools)
            .when_some(
                log_snap.as_ref().filter(|_| in_terminal),
                |this, snap| this.child(self.recording_banner(id, snap, p, cx)),
            )
            .child(body)
            .when(in_terminal && self.broadcast.open, |this| {
                this.child(self.broadcast_bar(cx))
            })
            .when(in_terminal, |this| this.child(self.shortcut_bar(id, cx)))
            .child(status);

        // 任一分屏窗格在后台握手时触发指纹确认或 2FA 弹窗，优先展示当前焦点窗格。
        let modal_session = {
            let mut order = vec![id];
            for &sid in &leaves {
                if sid != id {
                    order.push(sid);
                }
            }
            order.into_iter().find_map(|sid| {
                self.session(sid)
                    .filter(|s| s.pending_key.is_some() || s.pending_auth.is_some())
            })
        };

        div()
            .relative()
            .flex()
            .flex_1()
            .min_h_0()
            .bg(rgb(p.card))
            .child(main_col)
            .when(session.ai.open, |this| this.child(self.ai_drawer(session, window, cx)))
            .children(modal_session.and_then(|ms| {
                let mid = ms.id;
                let pending = ms.pending_key.as_ref()?;
                let server = if !pending.server.is_empty() {
                    pending.server.clone()
                } else {
                    let host = ms.host()?;
                    format!("{}:{}", host.addr, host.port)
                };
                Some(self.key_dialog(server, pending, cx, move |this, trust, cx| {
                    this.answer_key(mid, trust, cx)
                }))
            }))
            .children(modal_session.and_then(|ms| {
                let mid = ms.id;
                let auth = ms.pending_auth.as_ref()?;
                Some(self.auth_dialog(
                    auth,
                    cx,
                    move |this, window, cx| this.submit_session_auth(mid, window, cx),
                    move |this, window, cx| this.cancel_session_auth(mid, window, cx),
                ))
            }))
    }

    fn render_split_node(
        &self,
        tab_id: usize,
        node: &SplitNode,
        leaves: &[usize],
        focused_sid: usize,
        can_split: bool,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let p = theme::current(cx);
        match node {
            SplitNode::Leaf(pane_id) => {
                self.render_split_pane(tab_id, *pane_id, leaves, focused_sid, can_split, cx)
            }
            SplitNode::Branch {
                id: branch_id,
                axis,
                ratio,
                first,
                second,
            } => {
                let branch_id = *branch_id;
                let axis = *axis;
                let ratio = *ratio;
                let first_el =
                    self.render_split_node(tab_id, first, leaves, focused_sid, can_split, cx);
                let second_el =
                    self.render_split_node(tab_id, second, leaves, focused_sid, can_split, cx);
                let bounds_map = self.branch_bounds.clone();
                let dragging = self
                    .split_drag
                    .is_some_and(|d| d.tab_id == tab_id && d.branch_id == branch_id);
                let pill_rest = if dragging { p.primary } else { p.control_line };
                let pill_hover = p.primary;

                let divider = match axis {
                    SplitAxis::Horizontal => row()
                        .id(("split-div", branch_id))
                        .flex_none()
                        .w(px(7.))
                        .h_full()
                        .justify_center()
                        .cursor(CursorStyle::ResizeColumn)
                        .hover(move |s| s.bg(gpui::rgba((pill_hover & 0x00ff_ffff) << 8 | 0x20)))
                        .child(div().w(px(3.)).h(px(38.)).rounded(px(2.)).bg(rgb(pill_rest)))
                        .on_mouse_down(
                            MouseButton::Left,
                            cx.listener(move |this, ev: &gpui::MouseDownEvent, _, cx| {
                                cx.stop_propagation();
                                if ev.click_count >= 2 {
                                    this.reset_split_ratio(tab_id, branch_id, cx);
                                } else {
                                    this.split_drag = Some(SplitDrag {
                                        tab_id,
                                        branch_id,
                                        axis,
                                    });
                                    cx.notify();
                                }
                            }),
                        ),
                    SplitAxis::Vertical => col()
                        .id(("split-div", branch_id))
                        .flex_none()
                        .h(px(7.))
                        .w_full()
                        .items_center()
                        .justify_center()
                        .cursor(CursorStyle::ResizeRow)
                        .hover(move |s| s.bg(gpui::rgba((pill_hover & 0x00ff_ffff) << 8 | 0x20)))
                        .child(div().h(px(3.)).w(px(44.)).rounded(px(2.)).bg(rgb(pill_rest)))
                        .on_mouse_down(
                            MouseButton::Left,
                            cx.listener(move |this, ev: &gpui::MouseDownEvent, _, cx| {
                                cx.stop_propagation();
                                if ev.click_count >= 2 {
                                    this.reset_split_ratio(tab_id, branch_id, cx);
                                } else {
                                    this.split_drag = Some(SplitDrag {
                                        tab_id,
                                        branch_id,
                                        axis,
                                    });
                                    cx.notify();
                                }
                            }),
                        ),
                };

                let first_wrap = div()
                    .flex()
                    .when(axis == SplitAxis::Horizontal, |d| d.h_full())
                    .when(axis == SplitAxis::Vertical, |d| d.w_full())
                    .flex_basis(px(0.))
                    .flex_grow(ratio)
                    .flex_shrink_1()
                    .min_w_0()
                    .min_h_0()
                    .child(first_el);
                let second_wrap = div()
                    .flex()
                    .when(axis == SplitAxis::Horizontal, |d| d.h_full())
                    .when(axis == SplitAxis::Vertical, |d| d.w_full())
                    .flex_basis(px(0.))
                    .flex_grow((1.0 - ratio).max(0.05))
                    .flex_shrink_1()
                    .min_w_0()
                    .min_h_0()
                    .child(second_el);

                let container = match axis {
                    // 不能用 row()：row() 自带 items_center()，会把左右分屏窗格的高度压扁成标题栏高度！
                    SplitAxis::Horizontal => div().flex().flex_1().size_full().min_w_0().min_h_0(),
                    SplitAxis::Vertical => {
                        div().flex().flex_col().flex_1().size_full().min_w_0().min_h_0()
                    }
                };
                container
                    .relative()
                    .child(
                        canvas(
                            move |bounds, _, _| {
                                bounds_map.borrow_mut().insert(branch_id, bounds);
                            },
                            |_, _, _, _| {},
                        )
                        .absolute()
                        .inset_0(),
                    )
                    .child(first_wrap)
                    .child(divider)
                    .child(second_wrap)
                    .into_any_element()
            }
        }
    }

    fn render_split_pane(
        &self,
        _tab_id: usize,
        pane_id: usize,
        leaves: &[usize],
        focused_sid: usize,
        can_split: bool,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let p = theme::current(cx);
        let Some(pane) = self.session(pane_id) else {
            return div().flex_1().into_any_element();
        };
        let is_focused = pane_id == focused_sid;
        let synced_here = self.is_tab_live_synced(pane_id, cx);
        let checked_broadcast = self.broadcast.open
            && matches!(pane.status, Status::Connected)
            && self.broadcast.targets.contains(&pane_id);
        let idx_1 = leaves.iter().position(|&sid| sid == pane_id).map_or(1, |i| i + 1);
        let transfer_snap = pane
            .view
            .read(cx)
            .shared_handle()
            .transfer_state()
            .snapshot()
            .filter(|s| s.id != pane.transfer_card_dismissed_id);
        let drop_card = pane
            .pending_drop
            .as_ref()
            .map(|drop| self.render_term_drop_menu(pane, drop, cx));
        let transfer_card = transfer_snap
            .as_ref()
            .map(|snap| self.render_term_transfer_card(pane, snap, cx));
        let bounds_map = self.pane_bounds.clone();

        let status_dot = match pane.status {
            Status::Connected => p.ok,
            Status::Connecting => p.warn,
            Status::Closed => p.idle,
            Status::Failed(_) => p.danger,
        };
        let pane_label = if pane.is_local() {
            pane.subtitle()
        } else if let Some(badge) = &pane.pane_badge {
            let addr = pane.host().map(|h| h.addr.as_str()).unwrap_or("");
            match i18n::live() {
                Lang::ZhCn => format!("容器 {badge} · {addr}"),
                Lang::En => format!("Container {badge} · {addr}"),
            }
        } else {
            match pane.host() {
                Some(h) => format!("{} · {}", h.name, h.addr),
                None => pane.title().to_string(),
            }
        };
        let close_hover = p.active_hover;
        let header_bg = if is_focused { p.active } else { p.side };
        let header_line = if is_focused { p.primary } else { p.line };
        let header = row()
            .flex_none()
            .w_full()
            .h(px(26.))
            .px(px(7.))
            .gap(px(5.))
            .overflow_hidden()
            .bg(rgb(header_bg))
            .border_b_1()
            .border_color(if is_focused {
                gpui::rgba((header_line & 0x00ff_ffff) << 8 | 0x48)
            } else {
                gpui::rgb(header_line).into()
            })
            .child(
                row()
                    .flex_none()
                    .justify_center()
                    .size(px(16.))
                    .rounded(px(4.))
                    .bg(rgb(if is_focused { p.primary_b } else { p.badge }))
                    .child(
                        text(
                            idx_1.to_string(),
                            10.,
                            if is_focused { ON_PRIMARY } else { p.text_2 },
                        )
                        .font_weight(FontWeight::BOLD),
                    ),
            )
            .child(div().flex_none().size(px(6.)).rounded_full().bg(rgb(status_dot)))
            .child(
                text(pane_label, 11., if is_focused { p.text } else { p.text_2 })
                    .font_weight(if is_focused {
                        FontWeight::SEMIBOLD
                    } else {
                        FontWeight::MEDIUM
                    })
                    .flex_shrink_1()
                    .min_w_0()
                    .max_w(px(210.))
                    .truncate(),
            )
            .when(is_focused, |this| {
                this.child(
                    row()
                        .flex_none()
                        .h(px(16.))
                        .px(px(5.))
                        .rounded(px(4.))
                        .bg(rgb(p.card))
                        .child(text(i18n::tr("焦点", "Focused"), 9.5, p.primary).font_weight(FontWeight::SEMIBOLD)),
                )
            })
            .when(synced_here, |this| {
                this.child(
                    row()
                        .flex_none()
                        .h(px(16.))
                        .px(px(5.))
                        .rounded(px(4.))
                        .bg(rgb(p.warn_soft))
                        .child(text(i18n::tr("同步中", "Synced"), 9.5, p.warn_text).font_weight(FontWeight::SEMIBOLD)),
                )
            })
            .when(!synced_here && checked_broadcast, |this| {
                this.child(
                    row()
                        .flex_none()
                        .h(px(16.))
                        .px(px(5.))
                        .rounded(px(4.))
                        .bg(rgb(p.warn_soft))
                        .child(text(i18n::tr("已选群发", "In Batch"), 9.5, p.warn_text)),
                )
            })
            .child(div().flex_1().min_w(px(2.)))
            .when(can_split && pane.supports_terminal(), |this| {
                this.child(
                    row()
                        .id(("pane-split-h", pane_id))
                        .flex_none()
                        .justify_center()
                        .size(px(18.))
                        .rounded(px(4.))
                        .cursor_pointer()
                        .hover(move |s| s.bg(rgb(close_hover)))
                        .child(icon("columns-2", 11.5, p.text_3))
                        .on_click(cx.listener(move |this, _, window, cx| {
                            cx.stop_propagation();
                            this.split_pane_same(pane_id, SplitAxis::Horizontal, window, cx);
                        })),
                )
                .child(
                    row()
                        .id(("pane-split-v", pane_id))
                        .flex_none()
                        .justify_center()
                        .size(px(18.))
                        .rounded(px(4.))
                        .cursor_pointer()
                        .hover(move |s| s.bg(rgb(close_hover)))
                        .child(icon("rows-2", 11.5, p.text_3))
                        .on_click(cx.listener(move |this, _, window, cx| {
                            cx.stop_propagation();
                            this.split_pane_same(pane_id, SplitAxis::Vertical, window, cx);
                        })),
                )
            })
            .child(
                row()
                    .id(("pane-close", pane_id))
                    .flex_none()
                    .justify_center()
                    .size(px(18.))
                    .rounded(px(4.))
                    .cursor_pointer()
                    .hover(move |s| s.bg(rgb(close_hover)))
                    .child(icon("x", 11.5, p.text_3))
                    .on_click(cx.listener(move |this, _, window, cx| {
                        cx.stop_propagation();
                        this.ask_close_pane(pane_id, window, cx);
                    })),
            );

        col()
            .id(("split-pane", pane_id))
            .relative()
            .flex_1()
            .size_full()
            .min_w_0()
            .min_h_0()
            .rounded(px(7.))
            .overflow_hidden()
            .bg(rgb(p.term_bg))
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(move |this, _, window, cx| {
                    this.focus_pane(pane_id, window, cx);
                }),
            )
            .on_mouse_down(
                MouseButton::Right,
                cx.listener(move |this, _, window, cx| {
                    this.focus_pane(pane_id, window, cx);
                }),
            )
            .child(
                canvas(
                    move |bounds, _, _| {
                        bounds_map.borrow_mut().insert(pane_id, bounds);
                    },
                    |_, _, _, _| {},
                )
                .absolute()
                .inset_0(),
            )
            .child(header)
            .child(
                div()
                    .relative()
                    .flex_1()
                    .w_full()
                    .min_w_0()
                    .min_h_0()
                    .bg(rgb(p.term_bg))
                    .pt(px(5.))
                    .pl(px(9.))
                    .pr(px(5.))
                    .on_drop::<gpui::ExternalPaths>(cx.listener(
                        move |this, paths: &gpui::ExternalPaths, window, cx| {
                            this.on_terminal_external_drop(pane_id, paths.paths().to_vec(), window, cx);
                        },
                    ))
                    .child(pane.view.clone())
                    .children(self.find_bar(pane, cx))
                    .children(drop_card)
                    .children(transfer_card)
                    .children(self.notice(pane, cx)),
            )
            // 浮层描边，避免切换焦点或同步时触发多余 SIGWINCH。
            .child(
                div()
                    .absolute()
                    .inset_0()
                    .rounded(px(7.))
                    .map(|this| {
                        if synced_here {
                            this.border_2().border_color(rgb(p.warn))
                        } else if is_focused {
                            this.border_2().border_color(gpui::rgba((p.primary & 0x00ff_ffff) << 8 | 0xcc))
                        } else {
                            this.border_1().border_color(rgb(p.line))
                        }
                    }),
            )
            .into_any_element()
    }

    /// 看不了监控时的说明。
    fn no_monitor(&self, session: &Session, why: Trouble, cx: &mut Context<Self>) -> Div {
        let p = theme::current(cx);
        let c = copy::get();
        let id = session.id;
        let (title, detail) = match why {
            Trouble::NotLinux => (c.not_linux_title, c.not_linux_body),
            _ => (c.monitor_silent_title, c.monitor_silent_body),
        };
        let back = button(("back", id), i18n::tr("回到终端", "Back to Terminal")).icon("square-terminal").on_click(cx.listener(
            move |this, _, window, cx| this.switch(id, Tab::Terminal, window, cx),
        ));
        let monitor = session.monitor.clone();
        let again = button(("again", id), i18n::tr("重试", "Retry")).icon("refresh-cw").on_click(move |_, _, cx| {
            if let Some(monitor) = &monitor {
                monitor.update(cx, |monitor, cx| monitor.start(cx));
            }
        });
        col().size_full().items_center().justify_center().child(
            col()
                .w(px(470.))
                .items_center()
                .gap(px(8.))
                .pb(px(30.))
                .child(icon("monitor-off", 38., p.empty_icon))
                .child(text(title, 16., p.text).mt(px(6.)).font_weight(FontWeight::SEMIBOLD))
                .child(text(detail, 13., p.text_2).w_full().text_center())
                .child(
                    row()
                        .mt(px(10.))
                        .gap(px(10.))
                        .when(why != Trouble::NotLinux, |this| this.child(again.build(p)))
                        .child(back.build(p)),
                ),
        )
    }

    pub(super) fn start_session_logging(
        &mut self,
        id: usize,
        quiet_ok: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some((shared, stem)) = self.session(id).map(|s| {
            let stem = match &s.kind {
                SessionKind::Ssh(h) => h.name.clone(),
                SessionKind::Local { .. } => "local".into(),
            };
            (s.view.read(cx).shared_handle().clone(), stem)
        }) else {
            return;
        };
        if shared.is_logging() {
            return;
        }
        let log_dir = self.settings.effective_term_log_dir();
        match shared.start_logging(&log_dir, &stem, id) {
            Ok(_) => {
                self.ensure_log_ticker(window, cx);
                if !quiet_ok {
                    cx.notify();
                }
            }
            Err(err) => {
                self.warn(
                    match i18n::live() {
                        Lang::ZhCn => format!("无法启动会话日志录制：{err}"),
                        Lang::En => format!("Failed to start session log: {err}"),
                    },
                    window,
                    cx,
                );
            }
        }
        cx.notify();
    }

    pub(super) fn stop_session_logging(&mut self, id: usize, cx: &mut Context<Self>) {
        if let Some(session) = self.session(id) {
            session.view.read(cx).shared_handle().stop_logging();
        }
        cx.notify();
    }

    pub(super) fn toggle_session_logging(
        &mut self,
        id: usize,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let active = self
            .session(id)
            .is_some_and(|s| s.view.read(cx).shared_handle().is_logging());
        if active {
            self.stop_session_logging(id, cx);
        } else {
            self.start_session_logging(id, false, window, cx);
        }
    }

    pub(super) fn open_session_log_folder(&self, id: usize, cx: &mut Context<Self>) {
        let Some(dir) = self
            .session(id)
            .and_then(|s| s.view.read(cx).shared_handle().log_snapshot())
            .and_then(|snap| snap.path.parent().map(std::path::Path::to_path_buf))
            .or_else(|| Some(self.settings.effective_term_log_dir()))
        else {
            return;
        };
        #[cfg(feature = "selftest")]
        {
            let _ = dir;
        }
        #[cfg(not(feature = "selftest"))]
        {
            cx.reveal_path(&dir);
        }
    }

    fn ensure_log_ticker(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.log_ticker.is_some() {
            return;
        }
        self.log_ticker = Some(cx.spawn_in(window, async move |this, cx| {
            loop {
                cx.background_executor()
                    .timer(Duration::from_secs(1))
                    .await;
                let keep = this
                    .update(cx, |this, cx| {
                        let any = this
                            .sessions
                            .iter()
                            .any(|s| s.view.read(cx).shared_handle().is_logging());
                        if any {
                            cx.notify();
                        } else {
                            this.log_ticker = None;
                        }
                        any
                    })
                    .unwrap_or(false);
                if !keep {
                    break;
                }
            }
        }));
    }

    fn recording_banner(
        &self,
        id: usize,
        snap: &term_assist::LogSnapshot,
        p: &theme::Palette,
        cx: &mut Context<Self>,
    ) -> Div {
        let short_path = term_assist::shorten_display_path(&snap.path);
        let pill = |label: &'static str, bg_hex: u32, fg_hex: u32| {
            row()
                .flex_none()
                .h(px(18.))
                .px(px(6.))
                .rounded(px(4.))
                .bg(rgb(bg_hex))
                .child(text(label, 10.5, fg_hex).font_weight(FontWeight::MEDIUM))
        };
        row()
            .flex_none()
            .h(px(30.))
            .px(px(14.))
            .gap(px(8.))
            .bg(rgb(p.tile))
            .border_b_1()
            .border_color(rgb(p.line))
            .child(icon("scroll-text", 13.5, p.warn_text))
            .child(
                text(
                    match i18n::live() {
                        Lang::ZhCn => format!("日志落盘中：{short_path}"),
                        Lang::En => format!("Recording: {short_path}"),
                    },
                    11.5,
                    p.text_2,
                )
                .font_family(MONO)
                .flex_shrink_1()
                .min_w_0()
                .truncate(),
            )
            .child(pill(
                if cfg!(unix) {
                    i18n::tr("0600 仅本机", "0600 Local")
                } else {
                    i18n::tr("仅本机", "Local only")
                },
                p.ok_soft,
                p.ok_text,
            ))
            .child(pill(i18n::tr("已去 ANSI", "ANSI Stripped"), p.badge, p.text_2))
            .child(pill(i18n::tr("50 MiB 轮转", "50 MiB Rotate"), p.badge, p.text_2))
            .child(div().flex_1())
            .child(
                button(("log-open-dir", id), i18n::tr("打开目录", "Open Folder"))
                    .small()
                    .on_click(cx.listener(move |this, _, _, cx| {
                        this.open_session_log_folder(id, cx)
                    }))
                    .build(p),
            )
            .child(
                row()
                    .id(("log-stop", id))
                    .flex_none()
                    .h(px(22.))
                    .px(px(8.))
                    .rounded(px(5.))
                    .bg(rgb(p.danger_soft))
                    .cursor_pointer()
                    .child(
                        text(i18n::tr("停止录制", "Stop"), 11., p.danger_text)
                            .font_weight(FontWeight::MEDIUM),
                    )
                    .on_click(cx.listener(move |this, _, _, cx| {
                        this.stop_session_logging(id, cx)
                    })),
            )
    }

    fn ghost_hint_pill(&self, p: &theme::Palette) -> Div {
        let keycap = |label: &'static str| {
            row()
                .flex_none()
                .h(px(17.))
                .px(px(5.))
                .rounded(px(4.))
                .border_1()
                .border_color(rgb(p.control_line))
                .bg(rgb(p.control))
                .child(text(label, 10., p.text_2).font_family(MONO))
        };
        row()
            .absolute()
            .right(px(14.))
            .bottom(px(10.))
            .h(px(28.))
            .px(px(10.))
            .gap(px(5.))
            .rounded(px(8.))
            .bg(rgb(p.pop))
            .border_1()
            .border_color(rgb(p.pop_line))
            .shadow(shadow(p.shadow_menu, 2., 10.))
            .child(icon("sparkles", 12.5, p.primary))
            .child(text(
                i18n::tr("本地历史补全", "Local History"),
                11.,
                p.primary,
            ))
            .child(keycap("→"))
            .child(text("/", 10.5, p.text_3))
            .child(keycap("End"))
            .child(text(i18n::tr("整条", "Full"), 10.5, p.text_3))
            .child(keycap("Alt+→"))
            .child(text(i18n::tr("下一词", "Word"), 10.5, p.text_3))
            .child(keycap("Tab"))
            .child(text(i18n::tr("留给远端", "Shell"), 10.5, p.text_3))
            .child(icon("shield-check", 11.5, p.ok_text))
            .child(text(
                i18n::tr("已滤敏感词", "Secrets filtered"),
                10.5,
                p.ok_text,
            ))
    }

    fn terminal_tools(
        &self,
        id: usize,
        finding: bool,
        view: &Entity<TerminalView>,
        cx: &mut Context<Self>,
    ) -> [AnyElement; 5] {
        let p = theme::current(cx);
        let hl_on = view.read(cx).is_highlight_active();
        let hl_view = view.clone();
        let hl_tip = i18n::tr(
            "切换日志关键字正则高亮（全屏程序自动暂停）",
            "Toggle regex log highlighting (auto-paused in full-screen apps)",
        );
        let highlight_btn = if hl_on {
            row()
                .id(("hl", id))
                .flex_none()
                .h(px(28.))
                .px(px(8.))
                .gap(px(4.))
                .rounded(px(7.))
                .bg(rgb(p.active))
                .cursor_pointer()
                .tooltip(move |window, cx| Tooltip::new(hl_tip).build(window, cx))
                .child(icon("highlighter", 14., p.primary))
                .child(
                    text(i18n::tr("高亮已开", "Highlight"), 11.5, p.primary)
                        .font_weight(FontWeight::MEDIUM),
                )
                .on_click(cx.listener(move |_, _, _, cx| {
                    hl_view.update(cx, |v, cx| {
                        v.toggle_highlight(cx);
                    });
                }))
                .into_any_element()
        } else {
            clickable(p, icon_button(p, ("hl", id), "highlighter", 15.5))
                .tooltip(move |window, cx| Tooltip::new(hl_tip).build(window, cx))
                .on_click(cx.listener(move |_, _, _, cx| {
                    hl_view.update(cx, |v, cx| {
                        v.toggle_highlight(cx);
                    });
                }))
                .into_any_element()
        };

        let log_snap = view.read(cx).shared_handle().log_snapshot();
        let log_tip = i18n::tr(
            "录制当前会话纯文本日志（去 ANSI、带时间戳、仅存本机 0600）",
            "Record session log (ANSI-stripped, timestamped, local 0600 only)",
        );
        let log_btn = if let Some(snap) = log_snap {
            let elapsed = term_assist::format_log_elapsed(snap.elapsed);
            let label = match i18n::live() {
                Lang::ZhCn => format!("录制中 {elapsed}"),
                Lang::En => format!("Rec {elapsed}"),
            };
            row()
                .id(("log", id))
                .flex_none()
                .h(px(28.))
                .px(px(8.))
                .gap(px(5.))
                .rounded(px(7.))
                .bg(rgb(p.danger_soft))
                .cursor_pointer()
                .tooltip(move |window, cx| Tooltip::new(log_tip).build(window, cx))
                .child(div().flex_none().size(px(7.)).rounded_full().bg(rgb(p.danger)))
                .child(
                    text(label, 11.5, p.danger_text)
                        .font_family(MONO)
                        .font_weight(FontWeight::MEDIUM),
                )
                .on_click(cx.listener(move |this, _, window, cx| {
                    this.toggle_session_logging(id, window, cx)
                }))
                .into_any_element()
        } else {
            clickable(p, icon_button(p, ("log", id), "scroll-text", 15.5))
                .tooltip(move |window, cx| Tooltip::new(log_tip).build(window, cx))
                .on_click(cx.listener(move |this, _, window, cx| {
                    this.toggle_session_logging(id, window, cx)
                }))
                .into_any_element()
        };

        let find = clickable(p, icon_button_in(p, ("find", id), "search", 16., finding))
            .on_click(cx.listener(move |this, _, window, cx| {
                if finding {
                    this.close_find_for(id, window, cx)
                } else {
                    this.open_find(window, cx)
                }
            }))
            .into_any_element();
        let from = view.clone();
        let copy = clickable(p, icon_button(p, ("copy", id), "copy", 16.))
            .on_click(cx.listener(move |_, _, _, cx| {
                from.update(cx, |view, cx| view.copy_selection(cx));
            }))
            .into_any_element();
        let from = view.clone();
        let clear = clickable(p, icon_button(p, ("clear", id), "eraser", 16.))
            .on_click(cx.listener(move |_, _, _, cx| from.update(cx, |view, cx| view.clear(cx))))
            .into_any_element();
        [highlight_btn, log_btn, find, copy, clear]
    }

    /// 没连上或断开时，盖在终端上的说明。断开后的屏幕内容还看得见。
    fn notice(&self, session: &Session, cx: &mut Context<Self>) -> Option<AnyElement> {
        let p = theme::current(cx);
        let c = copy::get();
        let id = session.id;
        let local = session.is_local();
        let retry_label = if session.ever_connected && !local {
            i18n::tr("立即重连", "Reconnect Now")
        } else if local {
            i18n::tr("重新打开", "Reopen")
        } else {
            i18n::tr("重新连接", "Reconnect")
        };
        let retry = button(("retry", id), retry_label)
            .icon("rotate-ccw")
            .primary()
            .on_click(cx.listener(move |this, _, window, cx| {
                this.retry(id, window, cx)
            }))
            .build(p);
        let bottom = |content: String, warn_style: bool, show_stop: bool, retry_btn: gpui::Stateful<gpui::Div>| {
            let stop_btn = show_stop.then(|| {
                button(("stop-reconnect", id), i18n::tr("停止重试", "Stop Retry"))
                    .on_click(cx.listener(move |this, _, _, cx| {
                        this.stop_auto_reconnect(id, cx)
                    }))
                    .build(p)
            });
            row()
                .absolute()
                .left(px(14.))
                .right(px(14.))
                .bottom(px(10.))
                .px(px(14.))
                .py(px(10.))
                .gap(px(10.))
                .rounded(px(10.))
                .bg(rgb(if warn_style { p.warn_soft } else { p.pop }))
                .border_1()
                .border_color(rgb(if warn_style { p.warn } else { p.pop_line }))
                .shadow(shadow(p.shadow_menu, 3., 14.))
                .child(icon(
                    if warn_style {
                        "triangle-alert"
                    } else if local {
                        "square-terminal"
                    } else {
                        "unplug"
                    },
                    16.,
                    if warn_style { p.warn_text } else { p.text_2 },
                ))
                .child(
                    text(content, 12.5, if warn_style { p.warn_text } else { p.text })
                        .flex_1()
                        .min_w_0(),
                )
                .child(retry_btn)
                .children(stop_btn)
                .into_any_element()
        };
        let in_terminal = session.tab == Tab::Terminal;
        let rc_counting = session
            .reconnect
            .as_ref()
            .filter(|rc| !rc.paused && rc.remaining_secs > 0)
            .map(|rc| rc.remaining_secs);
        let (title, detail, retry) = match &session.status {
            Status::Connected => return None,
            Status::Closed => {
                let msg = if local {
                    c.local_ended.into()
                } else {
                    i18n::tr(
                        "会话已结束（屏幕与历史输出已保留）· 按 Enter 立即原地重连",
                        "Session ended (scrollback preserved) · Press Enter to reconnect in place",
                    )
                    .into()
                };
                return Some(bottom(msg, false, false, retry));
            }
            Status::Failed(Failure::Lost(why)) => {
                let msg = match (i18n::live(), rc_counting) {
                    (Lang::ZhCn, Some(secs)) => format!(
                        "网络连接已中断（屏幕与历史输出已保留）· 按 Enter 立即原地重连，或等待自动重试 ({secs}s)"
                    ),
                    (Lang::En, Some(secs)) => format!(
                        "Connection lost (scrollback preserved) · Press Enter to reconnect, or retrying in {secs}s"
                    ),
                    (Lang::ZhCn, None) => format!(
                        "连接断开了（{why}）· 屏幕与历史输出已保留，按 Enter 立即原地重连"
                    ),
                    (Lang::En, None) => format!(
                        "Connection lost ({why}) · Scrollback preserved, press Enter to reconnect"
                    ),
                };
                return Some(bottom(msg, true, rc_counting.is_some(), retry));
            }
            Status::Connecting if session.ever_connected && !local && in_terminal => {
                return Some(
                    row()
                        .absolute()
                        .left(px(14.))
                        .right(px(14.))
                        .bottom(px(10.))
                        .px(px(14.))
                        .py(px(10.))
                        .gap(px(10.))
                        .rounded(px(10.))
                        .bg(rgb(p.pop))
                        .border_1()
                        .border_color(rgb(p.pop_line))
                        .shadow(shadow(p.shadow_menu, 3., 14.))
                        .child(icon("rotate-ccw", 15., p.primary))
                        .child(
                            text(
                                i18n::tr("正在原地重新连接…（历史输出已保留）", "Reconnecting in place… (scrollback preserved)"),
                                12.5,
                                p.text,
                            )
                            .flex_1()
                            .min_w_0(),
                        )
                        .into_any_element(),
                );
            }
            Status::Connecting => (
                if local {
                    i18n::tr("正在打开本地终端", "Starting Local Terminal")
                } else {
                    i18n::tr("正在连接", "Connecting")
                },
                session.host().map_or_else(|| "localhost".into(), |h| h.addr.clone()),
                None,
            ),
            Status::Failed(why) => {
                let (title, detail) = connect::explain(why);
                let changed = matches!(why, Failure::KeyChanged { .. })
                    || matches!(why, Failure::Jump { cause, .. } if matches!(cause.as_ref(), Failure::KeyChanged { .. }));
                if session.ever_connected && !local && in_terminal && !changed {
                    return Some(bottom(
                        match i18n::live() {
                            Lang::ZhCn => format!("{title}：{detail}"),
                            Lang::En => format!("{title}: {detail}"),
                        },
                        true,
                        false,
                        retry,
                    ));
                }
                // 指纹变了：故意不给“仍然连接”的按钮。
                (title, detail, (!changed).then_some(retry))
            }
        };
        let danger = matches!(session.status, Status::Failed(_));
        Some(
            col()
                .absolute()
                .inset_0()
                .items_center()
                .justify_center()
                .bg(rgb(p.card))
                .child(
                    col()
                        .w(px(470.))
                        .items_center()
                        .gap(px(8.))
                        .child(icon(
                            if danger {
                                "triangle-alert"
                            } else if local {
                                "square-terminal"
                            } else {
                                "cable"
                            },
                            34.,
                            if danger { p.danger } else { p.primary },
                        ))
                        .child(text(title, 17., p.text).font_weight(FontWeight::SEMIBOLD))
                        .child(text(detail, 13., p.text_2).w_full().text_center())
                        .children(retry.map(|retry| div().mt(px(10.)).child(retry))),
                )
                .into_any_element(),
        )
    }
}
