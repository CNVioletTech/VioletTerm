//! 快捷命令：终端下面那一排（支持分组筛选与 `{}` 变量模板徽标）、新建/编辑弹窗及 `{{变量名=默认值}}` 实时预览弹窗。
//! 点一下或确认填入只安全填进终端命令行，绝不替用户按回车。

use super::{
    dialogs::{field, problem, title},
    *,
};
use crate::{
    copy,
    i18n::{self, Lang},
    store::{self, Shortcut},
    term_assist::{self, TemplateVar},
    theme,
};
use gpui::{ClickEvent, Div, FontWeight, MouseButton, MouseDownEvent, point};
use gpui_component::{input::Input, tooltip::Tooltip};

pub(super) struct AskShortcut {
    /// 正在改的那条的编号，0 是新建。
    pub id: u64,
    pub name: Entity<InputState>,
    pub group: Entity<InputState>,
    pub command: Entity<InputState>,
    pub error: Option<SharedString>,
    _enter: [Subscription; 3],
}

pub(super) struct FillShortcutVars {
    pub session: usize,
    pub shortcut: Shortcut,
    pub vars: Vec<TemplateVar>,
    pub inputs: Vec<(String, Entity<InputState>)>,
    pub error: Option<SharedString>,
    _subs: Vec<Subscription>,
}

impl AppView {
    /// 不给就是新建。
    pub(super) fn ask_shortcut(
        &mut self,
        old: Option<Shortcut>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let (id, name, group, command) = old
            .map_or_else(Default::default, |old| (old.id, old.name, old.group, old.command));
        let c = copy::get();
        let name = Self::input(c.shortcut_name, &name, false, window, cx);
        let group = Self::input(
            i18n::tr("可选，如 系统排障 / Docker", "Optional, e.g. Diagnostics / Docker"),
            &group,
            false,
            window,
            cx,
        );
        let command = Self::input(
            i18n::tr("比如 journalctl -u {{服务=nginx}} -n {{行数=100}}", "e.g. journalctl -u {{service=nginx}} -n {{lines=100}}"),
            &command,
            false,
            window,
            cx,
        );
        name.update(cx, |input, cx| input.focus(window, cx));
        let _enter = [&name, &group, &command].map(|input| {
            cx.subscribe_in(input, window, |this, _, event: &InputEvent, window, cx| {
                if matches!(event, InputEvent::PressEnter { .. }) {
                    this.submit_shortcut(window, cx);
                }
            })
        });
        self.dialog = Some(Dialog::Shortcut(AskShortcut {
            id,
            name,
            group,
            command,
            error: None,
            _enter,
        }));
        cx.notify();
    }

    pub(super) fn submit_shortcut(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(Dialog::Shortcut(ask)) = &mut self.dialog else {
            return;
        };
        let read = |input: &Entity<InputState>| input.read(cx).value().trim().to_string();
        let (name, group, command) = (
            read(&ask.name),
            store::sanitize_shortcut_group(&read(&ask.group)),
            read(&ask.command),
        );
        let problem = if command.is_empty() {
            i18n::tr("命令没填", "Command is required").to_string()
        } else if command.contains(char::is_control) {
            i18n::tr("命令只能写一行", "Command must be a single line").to_string()
        } else {
            match self.shortcuts.put(Shortcut {
                id: ask.id,
                name,
                command,
                group,
            }) {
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
        let existing_groups = self.shortcuts.groups();
        let group_input = ask.group.clone();
        dialog(p, 480.)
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
            .child(
                col()
                    .flex_none()
                    .gap(px(6.))
                    .child(field(p, i18n::tr("分组（可选）", "Group (optional)"), &ask.group, false).flex_none())
                    .when(!existing_groups.is_empty(), |this| {
                        let hover = p.active;
                        this.child(
                            row()
                                .flex_wrap()
                                .gap(px(5.))
                                .children(existing_groups.into_iter().enumerate().map(|(idx, g)| {
                                    let target = group_input.clone();
                                    let set_val = g.clone();
                                    row()
                                        .id(("sc-group-pick", idx))
                                        .h(px(22.))
                                        .px(px(8.))
                                        .rounded(px(5.))
                                        .bg(rgb(p.tile))
                                        .border_1()
                                        .border_color(rgb(p.line))
                                        .cursor_pointer()
                                        .hover(move |s| s.bg(rgb(hover)))
                                        .child(text(g, 11., p.text_2))
                                        .on_click(cx.listener(move |_, _, window, cx| {
                                            let val = set_val.clone();
                                            target.update(cx, |s, cx| s.set_value(val, window, cx));
                                            cx.notify();
                                        }))
                                })),
                        )
                    }),
            )
            .child(field(p, i18n::tr("命令", "Command"), &ask.command, false).flex_none())
            .child(
                col()
                    .gap(px(3.))
                    .child(text(
                        i18n::tr(
                            "支持 {{变量名=默认值}} 模板（如 journalctl -u {{服务=nginx}} -f）；Docker 的 {{.ID}} 会原样保留。",
                            "Supports {{var=default}} templates (e.g. journalctl -u {{service=nginx}} -f); Docker {{.ID}} stays literal.",
                        ),
                        11.5,
                        p.text_3,
                    ))
                    .child(text(c.shortcut_note, 12., p.text_3))
                    .child(text(c.shortcut_plain, 12., p.text_3)),
            )
            .children(problem(p, &ask.error))
            .child(self.answers(button("go", i18n::tr("保存", "Save")).primary(), cx, Self::submit_shortcut))
    }

    /// 弹出 `{{变量名=默认值}}` 快捷命令参数填写与实时预览弹窗。
    pub(super) fn open_shortcut_vars(
        &mut self,
        session: usize,
        shortcut: Shortcut,
        vars: Vec<TemplateVar>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let mut inputs = Vec::with_capacity(vars.len());
        let mut subs = Vec::with_capacity(vars.len());
        for var in &vars {
            let def = var.default_value.clone();
            let input = cx.new(|cx| {
                InputState::new(window, cx)
                    .default_value(def.clone())
                    .placeholder(if def.is_empty() {
                        i18n::tr("输入参数值…", "Enter value…").to_string()
                    } else {
                        def
                    })
            });
            let sub = cx.subscribe_in(&input, window, |this, _, event: &InputEvent, window, cx| match event {
                InputEvent::Change => cx.notify(),
                InputEvent::PressEnter { .. } => this.submit_shortcut_vars(window, cx),
                _ => {}
            });
            inputs.push((var.name.clone(), input));
            subs.push(sub);
        }
        if let Some((_, first)) = inputs.first() {
            first.update(cx, |s, cx| s.focus(window, cx));
        }
        self.dialog = Some(Dialog::ShortcutVars(FillShortcutVars {
            session,
            shortcut,
            vars,
            inputs,
            error: None,
            _subs: subs,
        }));
        cx.notify();
    }

    pub(super) fn submit_shortcut_vars(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(Dialog::ShortcutVars(state)) = self.dialog.take() else {
            return;
        };
        let values: Vec<(String, String)> = state
            .inputs
            .iter()
            .map(|(name, input)| (name.clone(), input.read(cx).value().to_string()))
            .collect();
        let rendered = term_assist::render_template_command(&state.shortcut.line(), &values);
        let session = state.session;
        if rendered.is_empty() {
            self.dialog = Some(Dialog::ShortcutVars(FillShortcutVars {
                error: Some(i18n::tr("生成后的命令为空", "Rendered command is empty").into()),
                ..state
            }));
            cx.notify();
            return;
        }
        self.show(self.active, window, cx);
        self.fill_rendered_line(session, &rendered, window, cx);
    }

    pub(super) fn shortcut_vars_dialog(
        &self,
        state: &FillShortcutVars,
        cx: &mut Context<Self>,
    ) -> Div {
        let p = theme::current(cx);
        let values: Vec<(String, String)> = state
            .inputs
            .iter()
            .map(|(name, input)| (name.clone(), input.read(cx).value().to_string()))
            .collect();
        let template_line = state.shortcut.line();
        let preview = term_assist::render_template_command(&template_line, &values);
        let edit_shortcut = state.shortcut.clone();

        dialog(p, 476.)
            .p(px(22.))
            .gap(px(12.))
            .child(
                row()
                    .justify_between()
                    .gap(px(8.))
                    .child(
                        row()
                            .flex_1()
                            .min_w_0()
                            .gap(px(8.))
                            .child(icon("braces", 18., p.primary))
                            .child(title(p, state.shortcut.label().to_string()).truncate())
                            .when(!state.shortcut.group.is_empty(), |r| {
                                r.child(
                                    row()
                                        .flex_none()
                                        .h(px(20.))
                                        .px(px(7.))
                                        .rounded(px(5.))
                                        .bg(rgb(p.active))
                                        .child(
                                            text(state.shortcut.group.clone(), 11., p.primary)
                                                .font_weight(FontWeight::MEDIUM),
                                        ),
                                )
                            }),
                    )
                    .child(clickable(p, icon_button(p, "close-sc-vars", "x", 16.)).on_click(
                        cx.listener(|this, _, window, cx| this.close_dialog(window, cx)),
                    )),
            )
            .child(
                col()
                    .gap(px(5.))
                    .child(text(i18n::tr("命令模板", "Command Template"), 11.5, p.text_3))
                    .child(
                        div()
                            .w_full()
                            .px(px(11.))
                            .py(px(9.))
                            .rounded(px(8.))
                            .bg(rgb(p.tile))
                            .border_1()
                            .border_color(rgb(p.line))
                            .font_family(MONO)
                            .text_size(px(12.))
                            .text_color(rgb(p.text_2))
                            .child(template_line),
                    ),
            )
            .child(
                col()
                    .id("sc-vars-fields")
                    .max_h(px(240.))
                    .overflow_y_scroll()
                    .gap(px(9.))
                    .children(state.vars.iter().zip(state.inputs.iter()).map(|(var, (_, input))| {
                        let def_hint = if var.default_value.is_empty() {
                            String::new()
                        } else {
                            match i18n::live() {
                                Lang::ZhCn => format!("默认值: {}", var.default_value),
                                Lang::En => format!("Default: {}", var.default_value),
                            }
                        };
                        col()
                            .gap(px(4.))
                            .child(
                                row()
                                    .justify_between()
                                    .child(
                                        text(var.name.clone(), 12.5, p.text)
                                            .font_weight(FontWeight::MEDIUM),
                                    )
                                    .when(!def_hint.is_empty(), |r| {
                                        r.child(text(def_hint, 11., p.text_3))
                                    }),
                            )
                            .child(
                                gpui::Styled::h(Input::new(input), px(34.))
                                    .font_family(MONO)
                                    .text_size(px(12.5)),
                            )
                    })),
            )
            .child(
                col()
                    .gap(px(5.))
                    .child(text(i18n::tr("实时生成预览", "Live Command Preview"), 11.5, p.text_3))
                    .child(
                        div()
                            .w_full()
                            .px(px(11.))
                            .py(px(9.))
                            .rounded(px(8.))
                            .bg(rgb(p.tile))
                            .border_1()
                            .border_color(rgb(p.control_line))
                            .font_family(MONO)
                            .text_size(px(12.))
                            .text_color(rgb(p.primary))
                            .child(preview),
                    ),
            )
            .child(
                row()
                    .items_start()
                    .gap(px(7.))
                    .px(px(10.))
                    .py(px(8.))
                    .rounded(px(8.))
                    .bg(rgb(p.ok_soft))
                    .child(icon("shield-check", 14.5, p.ok_text).mt(px(1.)))
                    .child(
                        text(
                            i18n::tr(
                                "仅安全填入当前终端命令行（已剥离换行与控制符），绝不自动按回车执行。",
                                "Inserts sanitized single-line command into terminal only. Never auto-presses Enter.",
                            ),
                            11.5,
                            p.ok_text,
                        )
                        .flex_1()
                        .min_w_0(),
                    ),
            )
            .children(problem(p, &state.error))
            .child(
                row()
                    .mt(px(2.))
                    .gap(px(8.))
                    .child(
                        button("edit-template", i18n::tr("编辑模板…", "Edit Template…"))
                            .icon("pencil")
                            .on_click(cx.listener(move |this, _, window, cx| {
                                this.ask_shortcut(Some(edit_shortcut.clone()), window, cx)
                            }))
                            .build(p),
                    )
                    .child(div().flex_1())
                    .child(
                        button("cancel", i18n::tr("取消", "Cancel"))
                            .on_click(cx.listener(|this, _, window, cx| {
                                this.close_dialog(window, cx)
                            }))
                            .build(p),
                    )
                    .child(
                        button("insert-vars", i18n::tr("填入终端", "Insert"))
                            .icon("square-terminal")
                            .primary()
                            .on_click(cx.listener(|this, _, window, cx| {
                                this.submit_shortcut_vars(window, cx)
                            }))
                            .build(p),
                    ),
            )
    }

    /// 点击快捷命令：无变量命令直接填入；含 `{{变量=默认值}}` 模板先弹参数填写框。
    pub(super) fn fill(&mut self, session: usize, id: u64, window: &mut Window, cx: &mut Context<Self>) {
        let Some(shortcut) = self.shortcuts.get(id).cloned() else {
            return;
        };
        let line = shortcut.line();
        let vars = term_assist::parse_template_vars(&line);
        if !vars.is_empty() {
            self.open_shortcut_vars(session, shortcut, vars, window, cx);
            return;
        }
        self.fill_rendered_line(session, &line, window, cx);
    }

    /// 把已渲染清洗的单行命令填入焦点终端（若开启多执行同步键盘且在目标内，则同步填入全部选中窗格），绝不按回车。
    pub(super) fn fill_rendered_line(
        &mut self,
        session: usize,
        line: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.broadcast.open
            && self.broadcast.sync_keys
            && self.broadcast.targets.contains(&session)
        {
            let source_ready = self.active_terminal_session_id() == Some(session)
                && self.session(session).is_some_and(|s| {
                    s.supports_terminal()
                        && matches!(s.status, Status::Connected)
                        && !s.view.read(cx).is_busy_for_inject()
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
                if view.update(cx, |view, cx| view.fill_shortcut(line, cx)) {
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
            let filled = view.update(cx, |view, cx| view.fill_shortcut(line, cx));
            window.focus(&view.focus_handle(cx), cx);
            if !filled {
                self.warn(copy::get().shortcut_busy, window, cx);
            }
        }
    }

    pub(super) fn shortcut_bar(&self, session: usize, cx: &mut Context<Self>) -> Div {
        let p = theme::current(cx);
        let groups = self.shortcuts.groups();
        let active_group = self
            .shortcut_group_filter
            .as_ref()
            .filter(|g| groups.iter().any(|existing| existing == *g))
            .cloned();

        let all = clickable(
            p,
            row()
                .id("shortcuts")
                .flex_none()
                .h(px(26.))
                .px(px(6.))
                .gap(px(4.))
                .rounded(px(6.)),
        )
        .child(text(i18n::tr("快捷命令", "Snippets"), 12., p.text_3))
        .child(icon("chevron-down", 13., p.text_3))
        .on_click(cx.listener(move |this, event: &ClickEvent, window, cx| {
            let at = At::Above(event.position() - point(px(12.), px(16.)));
            this.open_menu(Owner::Shortcuts(session), at, window, cx)
        }));

        let group_pill = |idx: usize, label: String, target: Option<String>| {
            let on = active_group == target;
            let hover = p.active;
            row()
                .id(("sc-filter", idx))
                .flex_none()
                .h(px(24.))
                .px(px(8.))
                .rounded(px(5.))
                .cursor_pointer()
                .map(|r| {
                    if on {
                        r.bg(rgb(p.active))
                    } else {
                        r.hover(move |s| s.bg(rgb(hover)))
                    }
                })
                .child(
                    text(label, 11.5, if on { p.primary } else { p.text_3 })
                        .font_weight(if on { FontWeight::SEMIBOLD } else { FontWeight::MEDIUM }),
                )
                .on_click(cx.listener(move |this, _, _, cx| {
                    this.shortcut_group_filter = target.clone();
                    cx.notify();
                }))
        };

        let one = |shortcut: &Shortcut| {
            let id = shortcut.id;
            let whole: SharedString = shortcut.line().into();
            let has_vars = !term_assist::parse_template_vars(&whole).is_empty();
            clickable(
                p,
                row()
                    .id(("shortcut", id))
                    .flex_none()
                    .h(px(26.))
                    .px(px(9.))
                    .gap(px(5.))
                    .rounded(px(6.))
                    .when(has_vars, |r| {
                        r.border_1()
                            .border_color(gpui::rgba((p.primary & 0x00ff_ffff) << 8 | 0x44))
                            .bg(rgb(p.tile))
                    }),
            )
            .max_w(px(220.))
            .when(has_vars, |r| {
                r.child(
                    text("{}", 10.5, p.primary)
                        .font_family(MONO)
                        .font_weight(FontWeight::BOLD),
                )
            })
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
                            .child(text(
                                if has_vars {
                                    i18n::tr("点击填写模板参数（不自动回车）", "Click to fill template variables (no auto-Enter)")
                                } else {
                                    copy::get().shortcut_hint
                                },
                                11.5,
                                p.text_3,
                            ))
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

        let visible_shortcuts: Vec<&Shortcut> = self
            .shortcuts
            .list()
            .iter()
            .filter(|s| match active_group.as_deref() {
                None => true,
                Some(g) => s.group == g,
            })
            .collect();

        row()
            .flex_none()
            .h(px(38.))
            .px(px(10.))
            .gap(px(4.))
            .border_t_1()
            .border_color(rgb(p.line))
            .child(all)
            .when(!groups.is_empty(), |r| {
                r.child(group_pill(0, i18n::tr("全部", "All").into(), None))
                    .children(
                        groups
                            .iter()
                            .enumerate()
                            .map(|(i, g)| group_pill(i + 1, g.clone(), Some(g.clone()))),
                    )
                    .child(div().flex_none().w(px(1.)).h(px(16.)).mx(px(2.)).bg(rgb(p.line)))
            })
            .child(
                // 太多放不下时，这一段可以左右滚。
                row()
                    .id("shortcut-row")
                    .min_w_0()
                    .gap(px(4.))
                    .overflow_x_scroll()
                    .children(visible_shortcuts.into_iter().map(one)),
            )
            .child(clickable(p, icon_button(p, "add-command", "plus", 15.)).on_click(
                cx.listener(|this, _, window, cx| this.ask_shortcut(None, window, cx)),
            ))
    }
}
