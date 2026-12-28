//! 快捷命令：终端下面那一排，和新建、编辑它们的弹窗。点一下只填进终端，不替用户按回车。

use super::{
    dialogs::{field, problem, title},
    *,
};
use crate::{copy, i18n::{self, Lang}, store::Shortcut, theme};
use gpui::{ClickEvent, Div, MouseButton, MouseDownEvent, point};
use gpui_component::tooltip::Tooltip;

pub(super) struct AskShortcut {
    /// 正在改的那条的编号，0 是新建。
    pub id: u64,
    pub name: Entity<InputState>,
    pub command: Entity<InputState>,
    pub error: Option<SharedString>,
    _enter: [Subscription; 2],
}

impl AppView {
    /// 不给就是新建。
    pub(super) fn ask_shortcut(
        &mut self,
        old: Option<Shortcut>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let (id, name, command) =
            old.map_or_else(Default::default, |old| (old.id, old.name, old.command));
        let c = copy::get();
        let name = Self::input(c.shortcut_name, &name, false, window, cx);
        let command = Self::input(i18n::tr("比如 df -h", "e.g. df -h"), &command, false, window, cx);
        name.update(cx, |input, cx| input.focus(window, cx));
        let _enter = [&name, &command].map(|input| {
            cx.subscribe_in(input, window, |this, _, event: &InputEvent, window, cx| {
                if matches!(event, InputEvent::PressEnter { .. }) {
                    this.submit_shortcut(window, cx);
                }
            })
        });
        self.dialog = Some(Dialog::Shortcut(AskShortcut { id, name, command, error: None, _enter }));
        cx.notify();
    }

    pub(super) fn submit_shortcut(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(Dialog::Shortcut(ask)) = &mut self.dialog else {
            return;
        };
        let read = |input: &Entity<InputState>| input.read(cx).value().trim().to_string();
        let (name, command) = (read(&ask.name), read(&ask.command));
        let problem = if command.is_empty() {
            i18n::tr("命令没填", "Command is required").to_string()
        } else if command.contains(char::is_control) {
            i18n::tr("命令只能写一行", "Command must be a single line").to_string()
        } else {
            match self.shortcuts.put(Shortcut { id: ask.id, name, command }) {
                Ok(()) => return self.close_dialog(window, cx),
                Err(err) => match i18n::live() {
                    Lang::ZhCn => format!("没存下来：{err:#}"),
                    Lang::En => format!("Failed to save: {err:#}"),
                },
            }
        };
        ask.error = Some(problem.into());
        cx.notify();
    }

    pub(super) fn shortcut_dialog(&self, ask: &AskShortcut, cx: &mut Context<Self>) -> Div {
        let p = theme::current(cx);
        let c = copy::get();
        dialog(p, 460.)
            .p(px(24.))
            .gap(px(14.))
            .child(title(
                p,
                if ask.id == 0 {
                    i18n::tr("新建快捷命令", "New Snippet")
                } else {
                    i18n::tr("编辑快捷命令", "Edit Snippet")
                },
            ))
            .child(field(p, i18n::tr("名称", "Name"), &ask.name, false).flex_none())
            .child(field(p, i18n::tr("命令", "Command"), &ask.command, false).flex_none())
            .child(
                col()
                    .gap(px(2.))
                    .child(text(c.shortcut_note, 12., p.text_3))
                    .child(text(c.shortcut_plain, 12., p.text_3)),
            )
            .children(problem(p, &ask.error))
            .child(self.answers(button("go", i18n::tr("保存", "Save")).primary(), cx, Self::submit_shortcut))
    }

    /// 填进这个会话的终端，光标也跟过去，看一眼就能按回车。
    /// 若已开启多执行“同步键盘”且当前标签在目标集合内，则同步填入全部已选终端（仍不自动回车）。
    pub(super) fn fill(&mut self, session: usize, id: u64, window: &mut Window, cx: &mut Context<Self>) {
        let Some(line) = self.shortcuts.get(id).map(Shortcut::line) else {
            return;
        };
        if self.broadcast.open
            && self.broadcast.sync_keys
            && self.broadcast.targets.contains(&session)
        {
            let source_ready = self.active_terminal_session_id() == Some(session)
                && self.session(session).is_some_and(|s| {
                    s.supports_terminal()
                        && matches!(s.status, Status::Connected)
                        && !s.view.read(cx).is_fullscreen_or_mouse()
                });
            if !source_ready {
                self.warn(copy::get().shortcut_busy, window, cx);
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
            let mut filled = 0usize;
            let mut skipped = 0usize;
            for view in &targets {
                if view.update(cx, |view, cx| view.fill_shortcut(&line, cx)) {
                    filled += 1;
                } else {
                    skipped += 1;
                }
            }
            if let Some(view) = self.session(session).map(|s| s.view.clone()) {
                window.focus(&view.focus_handle(cx), cx);
            }
            if filled == 0 && skipped > 0 {
                self.warn(copy::get().shortcut_busy, window, cx);
            } else if skipped > 0 {
                self.warn(
                    match i18n::live() {
                        Lang::ZhCn => {
                            format!("已填入 {filled} 个标签页，自动跳过 {skipped} 个全屏程序标签页")
                        }
                        Lang::En => format!(
                            "Inserted into {}; skipped {}",
                            super::broadcast::count_tabs_en(filled),
                            super::broadcast::count_fullscreen_tabs_en(skipped)
                        ),
                    },
                    window,
                    cx,
                );
            }
            return;
        }
        if let Some(session) = self.session(session) {
            let view = session.view.clone();
            let filled = view.update(cx, |view, cx| view.fill_shortcut(&line, cx));
            window.focus(&view.focus_handle(cx), cx);
            if !filled {
                self.warn(copy::get().shortcut_busy, window, cx);
            }
        }
    }

    pub(super) fn shortcut_bar(&self, session: usize, cx: &mut Context<Self>) -> Div {
        let p = theme::current(cx);
        let all = clickable(p, row().id("shortcuts").flex_none().h(px(26.)).px(px(6.)).gap(px(4.)).rounded(px(6.)))
            .child(text(i18n::tr("快捷命令", "Snippets"), 12., p.text_3))
            .child(icon("chevron-down", 13., p.text_3))
            .on_click(cx.listener(move |this, event: &ClickEvent, window, cx| {
                let at = At::Above(event.position() - point(px(12.), px(16.)));
                this.open_menu(Owner::Shortcuts(session), at, window, cx)
            }));
        let one = |shortcut: &Shortcut| {
            let id = shortcut.id;
            let whole: SharedString = shortcut.line().into();
            clickable(p, row().id(("shortcut", id)).flex_none().h(px(26.)).px(px(9.)).rounded(px(6.)))
                .max_w(px(200.))
                .child(text(shortcut.label().to_string(), 12., p.text_2).font_family(MONO).truncate())
                // 菜单开着就不提示，免得盖住菜单。
                .when(self.menu.is_none(), |this| {
                    this.tooltip(move |window, cx| {
                        let whole = whole.clone();
                        Tooltip::element(move |_, cx| {
                            let p = theme::current(cx);
                            col()
                                .max_w(px(420.))
                                .gap(px(2.))
                                .child(text(whole.clone(), 12., p.text).font_family(MONO))
                                .child(text(copy::get().shortcut_hint, 11.5, p.text_3))
                        })
                        .build(window, cx)
                    })
                })
                .on_click(cx.listener(move |this, _, window, cx| this.fill(session, id, window, cx)))
                .on_mouse_down(
                    MouseButton::Right,
                    cx.listener(move |this, event: &MouseDownEvent, window, cx| {
                        cx.stop_propagation();
                        let at = At::Above(event.position - point(px(12.), px(16.)));
                        this.open_menu(Owner::Shortcut(id), at, window, cx)
                    }),
                )
        };
        row()
            .flex_none()
            .h(px(38.))
            .px(px(10.))
            .gap(px(4.))
            .border_t_1()
            .border_color(rgb(p.line))
            .child(all)
            .child(
                // 太多放不下时，这一段可以左右滚。
                row()
                    .id("shortcut-row")
                    .min_w_0()
                    .gap(px(4.))
                    .overflow_x_scroll()
                    .children(self.shortcuts.list().iter().map(one)),
            )
            .child(clickable(p, icon_button(p, "add-command", "plus", 15.)).on_click(
                cx.listener(|this, _, window, cx| this.ask_shortcut(None, window, cx)),
            ))
    }
}
