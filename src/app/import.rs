//! 导入 OpenSSH 配置弹窗：让用户自己选一个配置文件，列出可导入主机并勾选导入。
//! 只读用户选中的配置文件，不私自碰 ~/.ssh/，也不会读私钥内容。

use super::{
    dialogs::{problem, title},
    form::Choice,
    *,
};
use crate::{
    copy,
    ssh_config::{self, ParsedHost},
    store::Auth,
    theme,
};
use gpui::{Div, FontWeight, PathPromptOptions};
use gpui_component::{
    Sizable as _, WindowExt as _,
    checkbox::Checkbox,
    notification::{Notification, NotificationType},
    select::Select,
};
use std::path::PathBuf;

pub(super) struct ImportItem {
    pub host: ParsedHost,
    pub selected: bool,
}

pub(super) struct ImportState {
    pub file: Option<SharedString>,
    pub items: Vec<ImportItem>,
    pub group: Choice,
    pub skipped_wildcards: usize,
    pub skipped_includes: usize,
    pub truncated: bool,
    pub error: Option<SharedString>,
    pub loading: bool,
    pick_task: Option<Task<()>>,
    load_task: Option<Task<()>>,
}

impl ImportState {
    pub fn selected_count(&self) -> usize {
        self.items.iter().filter(|item| item.selected).count()
    }
}

impl AppView {
    pub(super) fn open_import(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.has_modal() {
            return;
        }
        self.menu = None;
        self.unlocking = None;
        let groups: Vec<SharedString> =
            self.hosts.groups().into_iter().map(|(name, _)| name.into()).collect();
        let current = match &self.filter {
            Filter::Group(name) => groups.iter().position(|g| g == name).unwrap_or(0),
            _ => 0,
        };
        let group = Self::choice(groups, current, window, cx);
        self.dialog = Some(Dialog::Import(ImportState {
            file: None,
            items: Vec::new(),
            group,
            skipped_wildcards: 0,
            skipped_includes: 0,
            truncated: false,
            error: None,
            loading: false,
            pick_task: None,
            load_task: None,
        }));
        window.focus(&self.dialog_focus, cx);
        cx.notify();
    }

    pub(super) fn choose_import_file(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let chosen = cx.prompt_for_paths(PathPromptOptions {
            files: true,
            directories: false,
            multiple: false,
            prompt: None,
        });
        let task = cx.spawn_in(window, async move |this, cx| {
            let Ok(Ok(Some(paths))) = chosen.await else {
                return;
            };
            let Some(path) = paths.into_iter().next() else {
                return;
            };
            let _ = this.update_in(cx, |this, window, cx| this.load_import_path(path, window, cx));
        });
        if let Some(Dialog::Import(state)) = &mut self.dialog {
            state.pick_task = Some(task);
        }
    }

    pub(super) fn load_import_path(
        &mut self,
        path: PathBuf,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(Dialog::Import(state)) = &mut self.dialog else {
            return;
        };
        let name = path
            .file_name()
            .and_then(|s| s.to_str())
            .map(ToString::to_string)
            .unwrap_or_else(|| path.display().to_string());
        // 切文件时先把旧列表清掉，并取消上一次还没解析完的任务。
        state.file = Some(name.into());
        state.items.clear();
        state.skipped_wildcards = 0;
        state.skipped_includes = 0;
        state.truncated = false;
        state.loading = true;
        state.error = None;
        state.load_task = None;
        cx.notify();

        let existing = self.hosts.hosts().to_vec();
        let bg = cx
            .background_executor()
            .spawn(async move { ssh_config::load_file(&path, &existing) });
        let load_task = cx.spawn_in(window, async move |this, cx| {
            let result = bg.await;
            let _ = this.update(cx, |this, cx| {
                let Some(Dialog::Import(state)) = &mut this.dialog else {
                    return;
                };
                state.loading = false;
                state.load_task = None;
                match result {
                    Ok(outcome) => {
                        state.skipped_wildcards = outcome.skipped_wildcards;
                        state.skipped_includes = outcome.skipped_includes;
                        state.truncated = outcome.truncated;
                        state.items = outcome
                            .hosts
                            .into_iter()
                            .map(|host| {
                                let selected = !host.duplicate;
                                ImportItem { host, selected }
                            })
                            .collect();
                        state.error = if state.items.is_empty() {
                            Some(copy::IMPORT_EMPTY.into())
                        } else {
                            None
                        };
                    }
                    Err(err) => {
                        state.items.clear();
                        state.skipped_wildcards = 0;
                        state.skipped_includes = 0;
                        state.truncated = false;
                        state.error = Some(format!("{err:#}").into());
                    }
                }
                cx.notify();
            });
        });
        if let Some(Dialog::Import(state)) = &mut self.dialog {
            state.load_task = Some(load_task);
        }
    }

    pub(super) fn toggle_import_item(&mut self, index: usize, cx: &mut Context<Self>) {
        if let Some(Dialog::Import(state)) = &mut self.dialog
            && let Some(item) = state.items.get_mut(index)
        {
            item.selected = !item.selected;
            cx.notify();
        }
    }

    pub(super) fn toggle_import_all(&mut self, cx: &mut Context<Self>) {
        if let Some(Dialog::Import(state)) = &mut self.dialog {
            let select_all = state.selected_count() < state.items.len();
            for item in &mut state.items {
                item.selected = select_all;
            }
            cx.notify();
        }
    }

    pub(super) fn submit_import(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(Dialog::Import(state)) = &mut self.dialog else {
            return;
        };
        if state.loading {
            return;
        }
        if let Some(why) = &self.broken {
            state.error = Some(format!("现在不能保存：{why}").into());
            cx.notify();
            return;
        }
        let target_group = state
            .group
            .read(cx)
            .selected_value()
            .map(|s| s.to_string())
            .unwrap_or_else(|| DEFAULT_GROUP.into());
        let picked: Vec<Host> = state
            .items
            .iter()
            .filter(|item| item.selected)
            .map(|item| item.host.clone().into_host(target_group.clone()))
            .collect();
        if picked.is_empty() {
            state.error = Some("先勾选至少一台要导入的主机".into());
            cx.notify();
            return;
        }
        let count = picked.len();
        if let Err(err) = self.hosts.put_many(picked) {
            state.error = Some(format!("没存下来：{err}").into());
            cx.notify();
            return;
        }
        self.dialog = None;
        self.filter = if target_group == DEFAULT_GROUP {
            Filter::All
        } else {
            Filter::Group(target_group)
        };
        let note = Notification::new()
            .message(format!("已导入 {count} 台主机"))
            .with_type(NotificationType::Success);
        window.push_notification(note, cx);
        self.show(None, window, cx);
    }

    pub(super) fn import_dialog(&self, state: &ImportState, cx: &mut Context<Self>) -> Div {
        let p = theme::current(cx);
        let picked = state.selected_count();
        let total = state.items.len();
        let all_on = total > 0 && picked == total;
        let hover = p.active;
        let picker_label = match &state.file {
            Some(name) if state.loading => format!("正在读取 {name}…"),
            Some(name) => format!("已选文件：{name}"),
            None => "选择 SSH 配置文件".into(),
        };

        dialog(p, 540.)
            .p(px(24.))
            .gap(px(14.))
            .child(
                row()
                    .justify_between()
                    .child(title(p, "导入 SSH 配置"))
                    .child(clickable(p, icon_button(p, "close-import", "x", 17.)).on_click(
                        cx.listener(|this, _, window, cx| this.close_dialog(window, cx)),
                    )),
            )
            .child(text(copy::IMPORT_NOTE, 12.5, p.text_2))
            .child(
                row()
                    .id("choose-ssh-config")
                    .h(px(46.))
                    .px(px(16.))
                    .gap(px(10.))
                    .rounded(px(9.))
                    .border_1()
                    .border_color(rgb(p.control_line))
                    .bg(rgb(p.tile))
                    .cursor_pointer()
                    .hover(move |style| style.bg(rgb(hover)))
                    .child(icon("upload", 17., p.primary))
                    .child(
                        text(picker_label, 13., p.primary)
                            .flex_1()
                            .truncate()
                            .font_weight(FontWeight::MEDIUM),
                    )
                    .when(state.file.is_some() && !state.loading, |this| {
                        this.child(text("换一个", 12., p.text_2))
                    })
                    .on_click(cx.listener(|this, _, window, cx| this.choose_import_file(window, cx))),
            )
            .children(problem(p, &state.error))
            .when(!state.items.is_empty(), |this| {
                this.child(
                    row()
                        .gap(px(10.))
                        .child(text(format!("找到 {total} 台，已选 {picked} 台"), 12.5, p.text_2))
                        .child(
                            row()
                                .id("import-toggle-all")
                                .px(px(7.))
                                .py(px(3.))
                                .rounded(px(6.))
                                .cursor_pointer()
                                .hover(move |style| style.bg(rgb(hover)))
                                .child(text(if all_on { "全不选" } else { "全选" }, 12., p.primary))
                                .on_click(cx.listener(|this, _, _, cx| this.toggle_import_all(cx))),
                        )
                        .child(div().flex_1())
                        .child(text("放入分组", 12., p.text_3))
                        .child(
                            div()
                                .w(px(140.))
                                .h(px(30.))
                                .child(Select::new(&state.group).h(px(30.)).text_size(px(12.5))),
                        ),
                )
                .child(
                    col()
                        .id("import-list")
                        .max_h(px(250.))
                        .overflow_y_scroll()
                        .rounded(px(9.))
                        .border_1()
                        .border_color(rgb(p.line))
                        .bg(rgb(p.control))
                        .children(state.items.iter().enumerate().map(|(index, item)| {
                            let h = &item.host;
                            let is_key = matches!(h.auth, Auth::Key(_));
                            let row_bg = if index % 2 == 0 { p.row_alt } else { p.control };
                            row()
                                .id(("import-row", index))
                                .flex_none()
                                .h(px(46.))
                                .px(px(12.))
                                .gap(px(10.))
                                .bg(rgb(row_bg))
                                .cursor_pointer()
                                .on_click(cx.listener(move |this, _, _, cx| {
                                    this.toggle_import_item(index, cx)
                                }))
                                .child(
                                    Checkbox::new(("import-cb", index))
                                        .checked(item.selected)
                                        .small()
                                        .on_click(cx.listener(move |this, _, _, cx| {
                                            cx.stop_propagation();
                                            this.toggle_import_item(index, cx)
                                        })),
                                )
                                .child(
                                    col()
                                        .flex_1()
                                        .min_w_0()
                                        .child(
                                            row()
                                                .gap(px(6.))
                                                .child(
                                                    text(h.name.clone(), 13., p.text)
                                                        .font_weight(FontWeight::MEDIUM)
                                                        .truncate(),
                                                )
                                                .when(h.duplicate, |this| {
                                                    this.child(
                                                        row()
                                                            .h(px(18.))
                                                            .px(px(6.))
                                                            .rounded(px(5.))
                                                            .bg(rgb(p.warn_soft))
                                                            .child(text("已存在", 11., p.warn_text)),
                                                    )
                                                }),
                                        )
                                        .child(
                                            text(
                                                format!("{}@{}:{}", h.user, h.addr, h.port),
                                                11.5,
                                                p.text_3,
                                            )
                                            .truncate(),
                                        ),
                                )
                                .child(
                                    row()
                                        .h(px(20.))
                                        .px(px(7.))
                                        .rounded(px(5.))
                                        .bg(rgb(p.badge))
                                        .gap(px(4.))
                                        .child(icon(
                                            if is_key { "key-round" } else { "lock" },
                                            11.,
                                            p.text_2,
                                        ))
                                        .child(text(
                                            if is_key { "密钥" } else { "密码" },
                                            11.,
                                            p.text_2,
                                        )),
                                )
                        })),
                )
                .when(state.truncated, |this| {
                    this.child(text(copy::IMPORT_TRUNCATED, 12., p.warn_text))
                })
                .when(state.skipped_wildcards > 0, |this| {
                    this.child(text(
                        format!("已跳过 {} 条带通配符（* 或 ?）的规则段，里面的默认设置已合并到对应主机。", state.skipped_wildcards),
                        11.5,
                        p.text_3,
                    ))
                })
            })
            .when(state.skipped_includes > 0, |this| {
                this.child(text(
                    format!("文件里包含 {} 条 Include 引用，导入时不会自动读取外部文件，如需导入请单独选择对应文件。", state.skipped_includes),
                    11.5,
                    p.text_3,
                ))
            })
            .child(
                row()
                    .mt(px(4.))
                    .justify_end()
                    .gap(px(10.))
                    .child(
                        button("import-cancel", "取消")
                            .on_click(cx.listener(|this, _, window, cx| this.close_dialog(window, cx)))
                            .build(p),
                    )
                    .child(
                        if picked > 0 && !state.loading {
                            button("import-submit", format!("导入所选主机（{picked}）"))
                                .primary()
                                .on_click(cx.listener(|this, _, window, cx| {
                                    this.submit_import(window, cx)
                                }))
                                .build(p)
                        } else {
                            button("import-submit", "导入所选主机").build(p)
                        },
                    ),
            )
    }
}
