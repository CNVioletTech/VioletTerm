//! 会话页：终端、文件管理、监控三个页签，右上角工具和状态栏。快捷命令那一排在 shortcuts 里。

use super::*;
use crate::{copy, i18n::{self, Lang}, monitor::Trouble, theme};
use gpui::{AnyElement, Div, FontWeight, Stateful};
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
        let files_tip = if local {
            Some(c.local_no_files)
        } else if telnet {
            Some(c.telnet_no_files)
        } else if serial {
            Some(c.serial_no_files)
        } else {
            None
        };
        let monitor_tip = if local {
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
        let tools = row()
            .h(px(48.))
            .flex_none()
            .min_w_0()
            .overflow_x_hidden()
            .px(px(14.))
            .gap(px(6.))
            .border_b_1()
            .border_color(rgb(p.line))
            .child(if sftp {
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
                this.children(self.terminal_tools(id, finding, &view, cx))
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

        let (state, tone, back) = match &session.status {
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
        };
        let subtitle = session.subtitle();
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
                this.child(small(format!("{} × {}", size.cols, size.rows)))
                    .child(small("UTF-8".into()))
                    .child(small("xterm-256color".into()))
            });
        let synced_here = in_terminal && self.is_tab_live_synced(id, cx);
        let body = div().relative().flex_1().min_h_0();
        let body = match session.tab {
            Tab::Terminal if synced_here => body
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
                                .children(self.find_bar(session, cx)),
                        ),
                )
                // 用浮层描边，避免切换同步时改变终端像素尺寸触发多余 SIGWINCH。
                .child(
                    div()
                        .absolute()
                        .inset_0()
                        .border_2()
                        .border_color(rgb(p.warn)),
                ),
            Tab::Terminal => body
                .bg(rgb(p.term_bg))
                .pt(px(8.))
                .pl(px(14.))
                .pr(px(6.))
                .child(view)
                .children(self.find_bar(session, cx)),
            Tab::Files => body.children(session.files.clone()),
            Tab::Monitor => match session.monitor.as_ref() {
                Some(monitor) => match monitor.read(cx).trouble() {
                    Some(why) => body.child(self.no_monitor(session, why, cx)),
                    None => body.child(monitor.clone()),
                },
                None => body,
            },
        };

        let main_col = col()
            .flex_1()
            .min_w_0()
            .min_h_0()
            .bg(rgb(p.card))
            .child(tools)
            .child(body.children(self.notice(session, cx)))
            .when(in_terminal && self.broadcast.open, |this| {
                this.child(self.broadcast_bar(cx))
            })
            .when(in_terminal, |this| this.child(self.shortcut_bar(id, cx)))
            .child(status);

        div()
            .relative()
            .flex()
            .flex_1()
            .min_h_0()
            .bg(rgb(p.card))
            .child(main_col)
            .when(session.ai.open, |this| this.child(self.ai_drawer(session, window, cx)))
            .children(session.pending_key.as_ref().and_then(|pending| {
                let host = session.host()?;
                let server = format!("{}:{}", host.addr, host.port);
                Some(self.key_dialog(server, pending, cx, move |this, trust, cx| {
                    this.answer_key(id, trust, cx)
                }))
            }))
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
        let back = button("back", i18n::tr("回到终端", "Back to Terminal")).icon("square-terminal").on_click(cx.listener(
            move |this, _, window, cx| this.switch(id, Tab::Terminal, window, cx),
        ));
        let monitor = session.monitor.clone();
        let again = button("again", i18n::tr("重试", "Retry")).icon("refresh-cw").on_click(move |_, _, cx| {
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

    fn terminal_tools(
        &self,
        id: usize,
        finding: bool,
        view: &Entity<TerminalView>,
        cx: &mut Context<Self>,
    ) -> [Stateful<Div>; 3] {
        let p = theme::current(cx);
        let find = clickable(p, icon_button_in(p, "find", "search", 16., finding)).on_click(cx.listener(
            move |this, _, window, cx| {
                if finding {
                    this.close_find(window, cx)
                } else {
                    this.open_find(window, cx)
                }
            },
        ));
        let from = view.clone();
        let copy = clickable(p, icon_button(p, ("copy", id), "copy", 16.)).on_click(cx.listener(
            move |_, _, _, cx| {
                from.update(cx, |view, cx| view.copy_selection(cx));
            },
        ));
        let from = view.clone();
        let clear = clickable(p, icon_button(p, ("clear", id), "eraser", 16.)).on_click(cx.listener(
            move |_, _, _, cx| from.update(cx, |view, cx| view.clear(cx)),
        ));
        [find, copy, clear]
    }

    /// 没连上或断开时，盖在终端上的说明。断开后的屏幕内容还看得见。
    fn notice(&self, session: &Session, cx: &mut Context<Self>) -> Option<AnyElement> {
        let p = theme::current(cx);
        let c = copy::get();
        let id = session.id;
        let local = session.is_local();
        let retry = button(
            "retry",
            if local {
                i18n::tr("重新打开", "Reopen")
            } else {
                i18n::tr("重新连接", "Reconnect")
            },
        )
            .icon("terminal")
            .primary()
            .on_click(cx.listener(move |this, _, window, cx| {
                this.retry(id, window, cx)
            }))
            .build(p);
        let bottom = |content: String, retry: gpui::Stateful<gpui::Div>| {
            row()
                .absolute()
                .left(px(14.))
                .right(px(14.))
                .bottom(px(10.))
                .p(px(12.))
                .gap(px(10.))
                .rounded(px(10.))
                .bg(rgb(p.pop))
                .border_1()
                .border_color(rgb(p.pop_line))
                .shadow(shadow(p.shadow_menu, 3., 14.))
                .child(icon(if local { "square-terminal" } else { "cable" }, 17., p.text_2))
                .child(text(content, 13., p.text).flex_1())
                .child(retry)
                .into_any_element()
        };
        let (title, detail, retry) = match &session.status {
            Status::Connected => return None,
            Status::Closed => {
                return Some(bottom(
                    if local {
                        c.local_ended
                    } else {
                        i18n::tr("会话已经结束。", "Session ended.")
                    }
                    .into(),
                    retry,
                ));
            }
            Status::Failed(Failure::Lost(why)) => {
                return Some(bottom(
                    match i18n::live() {
                        Lang::ZhCn => format!("连接断开了：{why}"),
                        Lang::En => format!("Connection lost: {why}"),
                    },
                    retry,
                ));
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
                // 指纹变了：故意不给“仍然连接”的按钮。
                let changed = matches!(why, Failure::KeyChanged { .. });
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
