//! 管理分组弹窗：集中查看所有分组及主机数，支持新建、原地改名和删除。

use super::{
    dialogs::{problem, title},
    *,
};
use crate::{
    copy,
    i18n::{self, Lang},
    theme,
};
use gpui::{Div, FontWeight};
use gpui_component::input::Input;

pub(super) struct EditingGroup {
    pub old: String,
    pub input: Entity<InputState>,
    _enter: Subscription,
}

pub(super) struct ManageGroups {
    pub new_name: Entity<InputState>,
    pub editing: Option<EditingGroup>,
    /// 准备删除的非空分组名；在弹窗内二次确认，确认后仍留在这个弹窗里。
    pub confirming_delete: Option<String>,
    pub error: Option<SharedString>,
    _enter: Subscription,
}

impl AppView {
    pub(super) fn open_manage_groups(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.has_modal() {
            return;
        }
        self.menu = None;
        self.unlocking = None;
        let new_name = Self::input(
            i18n::tr("输入新分组名称", "New group name"),
            "",
            false,
            window,
            cx,
        );
        let _enter = cx.subscribe_in(&new_name, window, |this, _, event: &InputEvent, window, cx| {
            if matches!(event, InputEvent::PressEnter { .. }) {
                this.add_group_in_manager(window, cx);
            }
        });
        new_name.update(cx, |input, cx| input.focus(window, cx));
        self.dialog = Some(Dialog::ManageGroups(ManageGroups {
            new_name,
            editing: None,
            confirming_delete: None,
            error: None,
            _enter,
        }));
        cx.notify();
    }

    pub(super) fn add_group_in_manager(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(Dialog::ManageGroups(mg)) = &mut self.dialog else {
            return;
        };
        let name = mg.new_name.read(cx).value().trim().to_string();
        let problem = if name.is_empty() {
            Some(i18n::tr("先填分组名称", "Enter a group name").to_string())
        } else if i18n::is_reserved_default_group(&name) {
            Some(
                i18n::tr("已经有同名的分组", "A group with this name already exists")
                    .to_string(),
            )
        } else if let Some(why) = &self.broken {
            Some(match i18n::live() {
                Lang::ZhCn => format!("现在不能保存：{why}"),
                Lang::En => format!("Cannot save right now: {why}"),
            })
        } else {
            match self.hosts.add_group(&name) {
                Ok(true) => None,
                Ok(false) => Some(
                    i18n::tr("已经有同名的分组", "A group with this name already exists")
                        .to_string(),
                ),
                Err(err) => Some(match i18n::live() {
                    Lang::ZhCn => format!("没存下来：{err}"),
                    Lang::En => format!("Failed to save: {err}"),
                }),
            }
        };
        if let Some(err) = problem {
            mg.error = Some(err.into());
        } else {
            mg.error = None;
            mg.confirming_delete = None;
            let input = mg.new_name.clone();
            input.update(cx, |input, cx| input.set_value("", window, cx));
        }
        cx.notify();
    }

    pub(super) fn start_edit_group(
        &mut self,
        old: String,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if old == DEFAULT_GROUP {
            return;
        }
        let input = Self::input(i18n::tr("分组名称", "Group name"), &old, false, window, cx);
        input.update(cx, |input, cx| {
            input.focus(window, cx);
            input.select_all(window, cx);
        });
        let _enter = cx.subscribe_in(&input, window, |this, _, event: &InputEvent, window, cx| {
            if matches!(event, InputEvent::PressEnter { .. }) {
                this.save_edit_group(window, cx);
            }
        });
        if let Some(Dialog::ManageGroups(mg)) = &mut self.dialog {
            mg.error = None;
            mg.confirming_delete = None;
            mg.editing = Some(EditingGroup { old, input, _enter });
        }
        cx.notify();
    }

    pub(super) fn cancel_edit_group(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(Dialog::ManageGroups(mg)) = &mut self.dialog {
            mg.editing = None;
            mg.confirming_delete = None;
            mg.error = None;
            window.focus(&self.dialog_focus, cx);
            cx.notify();
        }
    }

    pub(super) fn save_edit_group(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(Dialog::ManageGroups(mg)) = &mut self.dialog else {
            return;
        };
        let Some(editing) = &mg.editing else {
            return;
        };
        let old = editing.old.clone();
        let new_name = editing.input.read(cx).value().trim().to_string();
        let problem = if new_name.is_empty() {
            Some(i18n::tr("名称没填", "Enter a group name").to_string())
        } else if old == new_name {
            None
        } else if i18n::is_reserved_default_group(&new_name) {
            Some(
                i18n::tr("已经有同名的分组", "A group with this name already exists")
                    .to_string(),
            )
        } else if let Some(why) = &self.broken {
            Some(match i18n::live() {
                Lang::ZhCn => format!("现在不能保存：{why}"),
                Lang::En => format!("Cannot save right now: {why}"),
            })
        } else {
            match self.hosts.rename_group(&old, &new_name) {
                Ok(true) => {
                    if self.unfolded.remove(&old) {
                        self.unfolded.insert(new_name.clone());
                    }
                    if self.filter == Filter::Group(old) {
                        self.filter = Filter::Group(new_name);
                    }
                    None
                }
                Ok(false) => Some(
                    i18n::tr("已经有同名的分组", "A group with this name already exists")
                        .to_string(),
                ),
                Err(err) => Some(match i18n::live() {
                    Lang::ZhCn => format!("没存下来：{err}"),
                    Lang::En => format!("Failed to save: {err}"),
                }),
            }
        };
        if let Some(err) = problem {
            mg.error = Some(err.into());
        } else {
            mg.editing = None;
            mg.error = None;
            window.focus(&self.dialog_focus, cx);
        }
        cx.notify();
    }

    pub(super) fn request_delete_group_in_manager(
        &mut self,
        name: String,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if name == DEFAULT_GROUP {
            return;
        }
        let count = self.hosts.hosts().iter().filter(|h| h.group == name).count();
        if count == 0 {
            self.delete_group_in_manager(name, window, cx);
            return;
        }
        if let Some(Dialog::ManageGroups(mg)) = &mut self.dialog {
            mg.editing = None;
            mg.error = None;
            mg.confirming_delete = Some(name);
        }
        window.focus(&self.dialog_focus, cx);
        cx.notify();
    }

    pub(super) fn confirm_delete_group_in_manager(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let name = match &mut self.dialog {
            Some(Dialog::ManageGroups(mg)) => mg.confirming_delete.take(),
            _ => None,
        };
        if let Some(name) = name {
            self.delete_group_in_manager(name, window, cx);
        }
    }

    fn delete_group_in_manager(
        &mut self,
        name: String,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if let Some(why) = &self.broken {
            if let Some(Dialog::ManageGroups(mg)) = &mut self.dialog {
                mg.error = Some(
                    match i18n::live() {
                        Lang::ZhCn => format!("现在不能保存：{why}"),
                        Lang::En => format!("Cannot save right now: {why}"),
                    }
                    .into(),
                );
            }
            window.focus(&self.dialog_focus, cx);
            cx.notify();
            return;
        }
        match self.hosts.remove_group(&name) {
            Ok(()) => {
                self.unfolded.remove(&name);
                if self.filter == Filter::Group(name) {
                    self.filter = Filter::All;
                }
                if let Some(Dialog::ManageGroups(mg)) = &mut self.dialog {
                    mg.editing = None;
                    mg.error = None;
                    mg.confirming_delete = None;
                }
            }
            Err(err) => {
                if let Some(Dialog::ManageGroups(mg)) = &mut self.dialog {
                    mg.error = Some(
                        match i18n::live() {
                            Lang::ZhCn => format!("没删掉：{err}"),
                            Lang::En => format!("Failed to delete: {err}"),
                        }
                        .into(),
                    );
                }
            }
        }
        window.focus(&self.dialog_focus, cx);
        cx.notify();
    }

    pub(super) fn manage_groups_dialog(&self, mg: &ManageGroups, cx: &mut Context<Self>) -> Div {
        let p = theme::current(cx);
        let groups = self.hosts.groups();
        let confirm = mg.confirming_delete.as_ref().map(|name| {
            let count = self.hosts.hosts().iter().filter(|h| h.group == *name).count();
            (name.clone(), count)
        });

        dialog(p, 480.)
            .p(px(24.))
            .gap(px(14.))
            .child(
                row()
                    .justify_between()
                    .child(title(p, i18n::tr("管理分组", "Manage Groups")))
                    .child(clickable(p, icon_button(p, "close-manage-groups", "x", 17.)).on_click(
                        cx.listener(|this, _, window, cx| this.close_dialog(window, cx)),
                    )),
            )
            .child(text(copy::get().manage_groups_note, 12.5, p.text_2))
            .child(
                row()
                    .gap(px(10.))
                    .child(
                        div().flex_1().min_w_0().child(
                            gpui::Styled::h(Input::new(&mg.new_name), px(36.)).text_size(px(13.)),
                        ),
                    )
                    .child(
                        button("mg-add", i18n::tr("新建", "Add"))
                            .icon("plus")
                            .height(36.)
                            .primary()
                            .on_click(cx.listener(|this, _, window, cx| {
                                this.add_group_in_manager(window, cx)
                            }))
                            .build(p),
                    ),
            )
            .children(problem(p, &mg.error))
            .when_some(confirm, |this, (name, count)| {
                let default_label = i18n::group_label(DEFAULT_GROUP);
                let confirm_msg = match i18n::live() {
                    Lang::ZhCn => format!(
                        "删除分组「{name}」？里面的 {count} 台主机会移回「{default_label}」。"
                    ),
                    Lang::En => {
                        let hosts = i18n::count_hosts_word(count);
                        format!(
                            "Delete group \"{name}\"? {hosts} will be moved to \"{default_label}\"."
                        )
                    }
                };
                this.child(
                    col()
                        .gap(px(10.))
                        .p(px(12.))
                        .rounded(px(9.))
                        .border_1()
                        .border_color(rgb(p.danger))
                        .bg(rgb(p.danger_soft))
                        .child(
                            row()
                                .gap(px(8.))
                                .child(icon("folder-x", 16., p.danger))
                                .child(text(confirm_msg, 12.5, p.danger_text).flex_1().min_w_0()),
                        )
                        .child(
                            row()
                                .justify_end()
                                .gap(px(8.))
                                .child(
                                    button("mg-del-no", i18n::tr("取消", "Cancel"))
                                        .height(30.)
                                        .on_click(cx.listener(|this, _, window, cx| {
                                            this.cancel_edit_group(window, cx)
                                        }))
                                        .build(p),
                                )
                                .child(
                                    button("mg-del-yes", i18n::tr("确认删除", "Confirm Delete"))
                                        .height(30.)
                                        .danger()
                                        .on_click(cx.listener(|this, _, window, cx| {
                                            this.confirm_delete_group_in_manager(window, cx)
                                        }))
                                        .build(p),
                                ),
                        ),
                )
            })
            .child(
                col()
                    .id("manage-groups-list")
                    .max_h(px(280.))
                    .overflow_y_scroll()
                    .rounded(px(9.))
                    .border_1()
                    .border_color(rgb(p.line))
                    .bg(rgb(p.control))
                    .children(groups.into_iter().enumerate().map(|(index, (name, count))| {
                        let is_default = name == DEFAULT_GROUP;
                        let editing_here = mg
                            .editing
                            .as_ref()
                            .filter(|edit| edit.old == name)
                            .map(|edit| edit.input.clone());
                        let row_bg = if index % 2 == 0 { p.row_alt } else { p.control };
                        let edit_name = name.clone();
                        let del_name = name.clone();
                        let danger_hover = p.danger_soft;
                        row()
                            .id(("mg-row", index))
                            .flex_none()
                            .h(px(44.))
                            .px(px(12.))
                            .gap(px(10.))
                            .bg(rgb(row_bg))
                            .child(icon("folder", 16., if is_default { p.text_2 } else { p.primary }))
                            .map(|this| match editing_here {
                                Some(input) => this
                                    .child(
                                        div().flex_1().min_w_0().child(
                                            gpui::Styled::h(Input::new(&input), px(30.))
                                                .text_size(px(13.)),
                                        ),
                                    )
                                    .child(
                                        clickable(
                                            p,
                                            icon_button(p, ("mg-save", index), "check", 16.),
                                        )
                                        .on_click(cx.listener(|this, _, window, cx| {
                                            this.save_edit_group(window, cx)
                                        })),
                                    )
                                    .child(
                                        clickable(
                                            p,
                                            icon_button(p, ("mg-cancel-edit", index), "x", 15.),
                                        )
                                        .on_click(cx.listener(|this, _, window, cx| {
                                            this.cancel_edit_group(window, cx)
                                        })),
                                    ),
                                None => this
                                    .child(
                                        text(i18n::group_label(&name).to_string(), 13., p.text)
                                            .flex_1()
                                            .min_w_0()
                                            .truncate()
                                            .font_weight(FontWeight::MEDIUM),
                                    )
                                    .child(
                                        text(
                                            match i18n::live() {
                                                Lang::ZhCn => format!("{count} 台"),
                                                Lang::En => i18n::count_hosts_word(count),
                                            },
                                            12.,
                                            p.text_3,
                                        )
                                        .flex_none(),
                                    )
                                    .child(
                                        row()
                                            .flex_none()
                                            .w(px(68.))
                                            .justify_end()
                                            .gap(px(6.))
                                            .when(is_default, |this| {
                                                this.child(
                                                    row()
                                                        .flex_none()
                                                        .h(px(20.))
                                                        .px(px(7.))
                                                        .rounded(px(5.))
                                                        .bg(rgb(p.badge))
                                                        .child(text(
                                                            i18n::tr("默认", "Default"),
                                                            11.,
                                                            p.text_3,
                                                        )),
                                                )
                                            })
                                            .when(!is_default, |this| {
                                                this.child(
                                                    clickable(
                                                        p,
                                                        icon_button(
                                                            p,
                                                            ("mg-edit", index),
                                                            "pencil",
                                                            15.,
                                                        ),
                                                    )
                                                    .on_click(cx.listener(
                                                        move |this, _, window, cx| {
                                                            this.start_edit_group(
                                                                edit_name.clone(),
                                                                window,
                                                                cx,
                                                            )
                                                        },
                                                    )),
                                                )
                                                .child(
                                                    row()
                                                        .id(("mg-del", index))
                                                        .justify_center()
                                                        .size(px(28.))
                                                        .rounded(px(7.))
                                                        .cursor_pointer()
                                                        .hover(move |style| {
                                                            style.bg(rgb(danger_hover))
                                                        })
                                                        .child(icon("trash", 15., p.danger))
                                                        .on_click(cx.listener(
                                                            move |this, _, window, cx| {
                                                                this.request_delete_group_in_manager(
                                                                    del_name.clone(),
                                                                    window,
                                                                    cx,
                                                                )
                                                            },
                                                        )),
                                                )
                                            }),
                                    ),
                            })
                    })),
            )
            .child(
                row().mt(px(4.)).justify_end().child(
                    button("mg-done", i18n::tr("完成", "Done"))
                        .primary()
                        .on_click(cx.listener(|this, _, window, cx| this.close_dialog(window, cx)))
                        .build(p),
                ),
            )
    }
}
