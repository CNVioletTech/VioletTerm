//! 主机和分组的“⋯”菜单，还有菜单里的复制和删除。编辑和改名的弹窗在 form 里。

use super::*;
use crate::{
    files::Side,
    i18n::{self, Lang},
    secret::Slot,
    store::Shortcut,
    theme::{self, ThemeId},
};
use files::Wish;
use gpui::{Anchor, AnyElement, Pixels, Point, WeakEntity, anchored, point};
use gpui_component::{
    Icon, Sizable as _, WindowExt as _,
    menu::{PopupMenu, PopupMenuItem},
    notification::{Notification, NotificationType},
};

/// 菜单是给谁开的。
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) enum Owner {
    Host(u64),
    Group(String),
    /// 文件管理里的一栏，管的是选中的那些。
    Files(Entity<Files>, Side),
    /// 文件管理路径书签弹窗。
    Bookmarks(Entity<Files>, Side),
    /// 一条快捷命令。
    Shortcut(u64),
    /// 全部快捷命令，点了填进这个会话的终端。
    Shortcuts(usize),
    /// 顶栏的主题快切菜单。
    Theme,
    /// AI 助手抽屉底部的模式切换菜单。
    AiMode(usize),
    /// 多执行栏的“按分组”快选菜单。
    BroadcastGroups,
    /// 顶部标签页右键菜单。
    Tab(usize),
    /// 分屏选择要打开的主机（或本地终端）。
    SplitPicker {
        tab_id: usize,
        target_sid: usize,
        axis: tabs::SplitAxis,
    },
    /// 终端鼠标右键快捷菜单。
    Terminal { session: usize, url: Option<String> },
}

pub(super) struct OpenMenu {
    pub owner: Owner,
    at: Point<Pixels>,
    corner: Anchor,
    view: Entity<PopupMenu>,
    _closed: Subscription,
}

/// 从哪里打开：点了“⋯”，还是按了右键。
#[derive(Clone, Copy)]
pub(super) enum At {
    Button(Point<Pixels>),
    Pointer(Point<Pixels>),
    /// 窗口最下面的东西，菜单往上开。
    Above(Point<Pixels>),
    /// 窗口右下侧按钮，菜单向左上展开避免裁切。
    AboveRight(Point<Pixels>),
}

/// 等用户确认要删的东西。
pub(super) enum Doomed {
    Host(Host),
    Group(String),
    Shortcut(Shortcut),
}

fn item(
    app: &WeakEntity<AppView>,
    icon: &'static str,
    label: impl Into<SharedString>,
    danger: bool,
    go: impl Fn(&mut AppView, &mut Window, &mut Context<AppView>) + 'static,
) -> PopupMenuItem {
    item_with_key(app, icon, label, None, danger, go)
}

fn item_with_key(
    app: &WeakEntity<AppView>,
    icon: &'static str,
    label: impl Into<SharedString>,
    shortcut: Option<&'static str>,
    danger: bool,
    go: impl Fn(&mut AppView, &mut Window, &mut Context<AppView>) + 'static,
) -> PopupMenuItem {
    let app = app.clone();
    let label: SharedString = label.into();
    let shown = label.clone();
    PopupMenuItem::element(move |_, cx| {
        let p = theme::current(cx);
        // 图标不写颜色，跟着这一行的字变。
        row()
            .w_full()
            .h(px(30.))
            .gap(px(10.))
            .text_size(px(13.))
            .when(danger, |this| this.text_color(rgb(p.danger_text)))
            .child(Icon::empty().path(format!("icons/{icon}.svg")).with_size(px(15.)))
            .child(div().flex_1().max_w(px(260.)).truncate().child(shown.clone()))
            .when_some(shortcut, |this, key| {
                this.child(div().text_size(px(11.)).text_color(rgb(p.text_3)).child(key))
            })
    })
    .accessibility_label(label)
    .on_click(move |_, window, cx| {
        let _ = app.update(cx, |app, cx| go(app, window, cx));
    })
}

impl AppView {
    pub(super) fn open_menu(
        &mut self,
        owner: Owner,
        from: At,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let app = cx.weak_entity();
        let view = match &owner {
            Owner::Host(id) => {
                let Some(host) = self.hosts.get(*id).cloned() else {
                    return;
                };
                let split_target = self
                    .active_tab()
                    .filter(|_| {
                        self.can_split_active_terminal_tab()
                            && matches!(host.protocol, Protocol::Ssh | Protocol::Telnet | Protocol::Serial)
                    })
                    .map(|t| (t.tab_id, t.focused));
                PopupMenu::build(window, cx, |menu, _, _| {
                    let [connect, edit, doomed] = [(); 3].map(|_| host.clone());
                    let conn_icon = if host.protocol == Protocol::Rdp { "monitor" } else { "terminal" };
                    let mut menu = menu
                        .min_w(px(184.))
                        .item(item(
                            &app,
                            conn_icon,
                            i18n::tr("连接", "Connect"),
                            false,
                            move |this, window, cx| this.start(connect.clone(), window, cx),
                        ))
                        .item(item(&app, "pencil", i18n::tr("编辑", "Edit"), false, move |this, window, cx| {
                            this.open_form(Some(edit.clone()), window, cx)
                        }))
                        .item(item(&app, "copy-plus", i18n::tr("复制一份", "Duplicate"), false, move |this, window, cx| {
                            this.copy_host(host.id, window, cx)
                        }));
                    if let Some((tab_id, target_sid)) = split_target {
                        let split_host = host.clone();
                        menu = menu.item(item(
                            &app,
                            "columns-2",
                            i18n::tr("在当前标签分屏打开", "Open in Split Pane"),
                            false,
                            move |this, window, cx| {
                                this.split_with_target(
                                    tab_id,
                                    target_sid,
                                    tabs::SplitAxis::Horizontal,
                                    Some(split_host.clone()),
                                    window,
                                    cx,
                                )
                            },
                        ));
                    }
                    menu.separator().item(item(
                        &app,
                        "trash",
                        i18n::tr("删除", "Delete"),
                        true,
                        move |this, window, cx| {
                            this.ask_delete(Doomed::Host(doomed.clone()), window, cx)
                        },
                    ))
                })
            }
            // 默认分组不能改名也不能删，没有菜单。
            Owner::Group(name) if name == DEFAULT_GROUP => return,
            Owner::Group(name) => {
                let [old, doomed] = [(); 2].map(|_| name.clone());
                PopupMenu::build(window, cx, |menu, _, _| {
                    menu.min_w(px(156.))
                        .item(item(&app, "pencil", i18n::tr("改名", "Rename"), false, move |this, window, cx| {
                            this.ask_group(Some(old.clone()), window, cx)
                        }))
                        .separator()
                        .item(item(&app, "trash", i18n::tr("删除分组", "Delete Group"), true, move |this, window, cx| {
                            this.ask_delete(Doomed::Group(doomed.clone()), window, cx)
                        }))
                })
            }
            Owner::Shortcut(id) => {
                let Some(shortcut) = self.shortcuts.get(*id).cloned() else {
                    return;
                };
                PopupMenu::build(window, cx, |menu, _, _| {
                    let doomed = shortcut.clone();
                    menu.min_w(px(148.))
                        .item(item(&app, "pencil", i18n::tr("编辑", "Edit"), false, move |this, window, cx| {
                            this.ask_shortcut(Some(shortcut.clone()), window, cx)
                        }))
                        .separator()
                        .item(item(&app, "trash", i18n::tr("删除", "Delete"), true, move |this, window, cx| {
                            this.ask_delete(Doomed::Shortcut(doomed.clone()), window, cx)
                        }))
                })
            }
            Owner::Shortcuts(session) => {
                let session = *session;
                let all: Vec<_> = self
                    .shortcuts
                    .list()
                    .iter()
                    .map(|one| {
                        let label = if one.group.is_empty() {
                            one.label().to_string()
                        } else {
                            format!("{} · {}", one.label(), one.group)
                        };
                        (one.id, label)
                    })
                    .collect();
                PopupMenu::build(window, cx, |menu, _, _| {
                    let menu = all.into_iter().fold(
                        menu.min_w(px(210.)).max_h(px(420.)).scrollable(true),
                        |menu, (id, label)| {
                            menu.item(item(&app, "terminal", label, false, move |this, window, cx| {
                                this.fill(session, id, window, cx)
                            }))
                        },
                    );
                    menu.separator().item(item(&app, "plus", i18n::tr("新建快捷命令", "New Snippet"), false, |this, window, cx| {
                        this.ask_shortcut(None, window, cx)
                    }))
                })
            }
            Owner::Theme => {
                let follow = self.settings.follow_system;
                let active = self.settings.resolved_theme(self.system_dark);
                PopupMenu::build(window, cx, |menu, _, _| {
                    let follow_app = app.clone();
                    let follow_label = i18n::tr("跟随系统", "Follow System");
                    let follow_item = PopupMenuItem::element(move |_, cx| {
                        let p = theme::current(cx);
                        row()
                            .w_full()
                            .h(px(30.))
                            .gap(px(10.))
                            .text_size(px(13.))
                            .child(Icon::empty().path("icons/monitor-cog.svg").with_size(px(15.)))
                            .child(div().flex_1().child(follow_label))
                            .when(follow, |this| this.child(icon("check", 14., p.primary)))
                    })
                    .accessibility_label(follow_label)
                    .on_click(move |_, window, cx| {
                        let _ = follow_app.update(cx, |this, cx| this.quick_follow_system(window, cx));
                    });
                    let mut menu = menu.min_w(px(192.)).item(follow_item).separator();
                    for id in ThemeId::ALL {
                        let on = !follow && active == id;
                        let pick_app = app.clone();
                        let label = id.label();
                        menu = menu.item(
                            PopupMenuItem::element(move |_, cx| {
                                let p = theme::current(cx);
                                row()
                                    .w_full()
                                    .h(px(30.))
                                    .gap(px(10.))
                                    .text_size(px(13.))
                                    .child(swatch(id, 24., 16.))
                                    .child(div().flex_1().child(label))
                                    .when(on, |this| this.child(icon("check", 14., p.primary)))
                            })
                            .accessibility_label(label)
                            .on_click(move |_, window, cx| {
                                let _ = pick_app.update(cx, |this, cx| this.quick_theme(id, window, cx));
                            }),
                        );
                    }
                    menu.separator().item(item(&app, "settings", i18n::tr("偏好设置…", "Preferences…"), false, |this, window, cx| {
                        this.open_settings(window, cx)
                    }))
                })
            }
            Owner::AiMode(_) => {
                let is_custom = self.settings.ai.mode == crate::store::AiMode::Custom
                    && self.settings.ai.is_custom_ready();
                let is_cloud = self.settings.ai.mode == crate::store::AiMode::Cloud
                    && self.settings.sync.is_logged_in();
                let is_local = !is_custom && !is_cloud;
                let custom_ready = self.settings.ai.is_custom_ready();
                let custom_label = if custom_ready {
                    self.settings.ai.display_model()
                } else {
                    i18n::tr("配置自定义模型…", "Configure custom model…").to_string()
                };
                let logged_in = self.settings.sync.is_logged_in();
                let cloud_quota = self.sync_session.as_ref().and_then(|s| s.ai_quota.as_ref());
                let cloud_model = cloud_quota
                    .map(|q| q.active_model(&self.settings.ai.cloud_model))
                    .or_else(|| {
                        let m = self.settings.ai.cloud_model.trim();
                        (!m.is_empty()).then(|| m.to_string())
                    });
                let cloud_label = if !logged_in {
                    i18n::tr("云端 AI（去登录）", "Cloud AI (Sign in)").to_string()
                } else if let Some(m) = cloud_model {
                    format!("{} · {m}", i18n::tr("云端 AI", "Cloud AI"))
                } else {
                    i18n::tr("云端 AI（免配 Key）", "Cloud AI (No API key)").to_string()
                };
                let cloud_remain = cloud_quota
                    .filter(|q| q.enabled)
                    .map(|q| match i18n::live() {
                        Lang::ZhCn => format!("剩 {} 次", q.quota_remaining),
                        Lang::En => format!("{} left", q.quota_remaining),
                    });
                let local_label = i18n::tr("本地指南（离线）", "Local Guide (Offline)");
                PopupMenu::build(window, cx, |menu, _, _| {
                    let local_app = app.clone();
                    let local_item = PopupMenuItem::element(move |_, cx| {
                        let p = theme::current(cx);
                        row()
                            .w_full()
                            .h(px(30.))
                            .gap(px(10.))
                            .text_size(px(13.))
                            .child(Icon::empty().path("icons/book-open.svg").with_size(px(15.)))
                            .child(div().flex_1().child(local_label))
                            .when(is_local, |this| this.child(icon("check", 14., p.primary)))
                    })
                    .accessibility_label(local_label)
                    .on_click(move |_, window, cx| {
                        let _ = local_app.update(cx, |this, cx| {
                            this.switch_ai_mode(crate::store::AiMode::Local, window, cx)
                        });
                    });

                    let custom_app = app.clone();
                    let shown_custom = custom_label.clone();
                    let custom_item = PopupMenuItem::element(move |_, cx| {
                        let p = theme::current(cx);
                        row()
                            .w_full()
                            .h(px(30.))
                            .gap(px(10.))
                            .text_size(px(13.))
                            .child(Icon::empty().path("icons/globe.svg").with_size(px(15.)))
                            .child(div().flex_1().max_w(px(220.)).truncate().child(shown_custom.clone()))
                            .when(is_custom, |this| this.child(icon("check", 14., p.primary)))
                    })
                    .accessibility_label(custom_label)
                    .on_click(move |_, window, cx| {
                        let _ = custom_app.update(cx, |this, cx| {
                            this.switch_ai_mode(crate::store::AiMode::Custom, window, cx)
                        });
                    });

                    let cloud_app = app.clone();
                    let shown_cloud = cloud_label.clone();
                    let remain_badge = cloud_remain.clone();
                    let cloud_item = PopupMenuItem::element(move |_, cx| {
                        let p = theme::current(cx);
                        row()
                            .w_full()
                            .h(px(30.))
                            .gap(px(8.))
                            .text_size(px(13.))
                            .child(Icon::empty().path("icons/cloud.svg").with_size(px(15.)))
                            .child(div().flex_1().max_w(px(190.)).truncate().child(shown_cloud.clone()))
                            .when_some(remain_badge.clone(), |this, r| {
                                this.child(text(r, 11., p.text_3).flex_none())
                            })
                            .when(is_cloud, |this| this.child(icon("check", 14., p.primary)))
                    })
                    .accessibility_label(cloud_label)
                    .on_click(move |_, window, cx| {
                        let _ = cloud_app.update(cx, |this, cx| {
                            this.switch_ai_mode(crate::store::AiMode::Cloud, window, cx)
                        });
                    });

                    menu.min_w(px(288.))
                        .item(local_item)
                        .item(custom_item)
                        .item(cloud_item)
                        .separator()
                        .item(item(
                            &app,
                            "sliders-horizontal",
                            i18n::tr("模型设置与额度…", "Model Settings & Quota…"),
                            false,
                            |this, window, cx| this.open_ai_settings(None, window, cx),
                        ))
                })
            }
            Owner::BroadcastGroups => {
                let connected_total = self.broadcast_connected_ids().len();
                let all_on = self.all_connected_selected();
                let active_connected = self.active_terminal_connected();
                let groups = self.broadcast_group_entries();
                PopupMenu::build(window, cx, |menu, _, _| {
                    let all_app = app.clone();
                    let all_label = i18n::tr("全选已连接", "Select All Connected");
                    let all_item = PopupMenuItem::element(move |_, cx| {
                        let p = theme::current(cx);
                        row()
                            .w_full()
                            .h(px(30.))
                            .gap(px(8.))
                            .text_size(px(12.5))
                            .when(all_on, |this| this.text_color(rgb(p.primary)))
                            .child(if all_on {
                                icon("check", 14., p.primary).into_any_element()
                            } else {
                                Icon::empty()
                                    .path("icons/list-checks.svg")
                                    .with_size(px(14.))
                                    .into_any_element()
                            })
                            .child(div().flex_1().child(all_label))
                            .child(text(
                                connected_total.to_string(),
                                11.,
                                if all_on { p.primary } else { p.text_3 },
                            ))
                    })
                    .accessibility_label(all_label)
                    .disabled(connected_total == 0)
                    .on_click(move |_, _, cx| {
                        let _ = all_app.update(cx, |this, cx| {
                            this.select_all_connected_broadcast(cx)
                        });
                    });

                    let solo_app = app.clone();
                    let solo_label = i18n::tr("仅当前标签页", "Current Tab Only");
                    let solo_item = PopupMenuItem::element(move |_, cx| {
                        let p = theme::current(cx);
                        row()
                            .w_full()
                            .h(px(30.))
                            .gap(px(8.))
                            .text_size(px(12.5))
                            .child(
                                Icon::empty()
                                    .path("icons/square-terminal.svg")
                                    .with_size(px(14.)),
                            )
                            .child(div().flex_1().child(solo_label))
                            .child(text(if active_connected { "1" } else { "0" }, 11., p.text_3))
                    })
                    .accessibility_label(solo_label)
                    .disabled(!active_connected)
                    .on_click(move |_, window, cx| {
                        let _ = solo_app.update(cx, |this, cx| {
                            this.select_only_current_broadcast(window, cx)
                        });
                    });

                    let mut menu = menu
                        .min_w(px(204.))
                        .max_h(px(360.))
                        .scrollable(true)
                        .item(all_item)
                        .item(solo_item);
                    if !groups.is_empty() {
                        menu = menu.separator();
                        for (key, label, count, on) in groups {
                            let group_app = app.clone();
                            let shown = label.clone();
                            let group_item = PopupMenuItem::element(move |_, cx| {
                                let p = theme::current(cx);
                                row()
                                    .w_full()
                                    .h(px(30.))
                                    .gap(px(8.))
                                    .text_size(px(12.5))
                                    .when(on, |this| this.text_color(rgb(p.primary)))
                                    .child(if on {
                                        icon("check", 14., p.primary).into_any_element()
                                    } else {
                                        div().flex_none().w(px(14.)).into_any_element()
                                    })
                                    .child(div().flex_1().max_w(px(180.)).truncate().child(shown.clone()))
                                    .child(text(
                                        count.to_string(),
                                        11.,
                                        if on { p.primary } else { p.text_3 },
                                    ))
                            })
                            .accessibility_label(label)
                            .on_click(move |_, window, cx| {
                                let key = key.clone();
                                let _ = group_app.update(cx, |this, cx| {
                                    this.select_broadcast_group(key, window, cx)
                                });
                            });
                            menu = menu.item(group_item);
                        }
                    }
                    menu
                })
            }
            Owner::Files(files, side) => {
                let side = *side;
                let state = files.read(cx);
                let chosen_entries = state.pane(side).chosen();
                let chosen = chosen_entries.len();
                let (some, one) = (state.can_send(side), chosen == 1);
                let (send, sign) = match side {
                    Side::Local => (i18n::tr("上传", "Upload"), "upload"),
                    Side::Remote => (i18n::tr("下载", "Download"), "download"),
                };
                let ask = |icon, label, danger, wish: fn(Side) -> Wish| {
                    let files = files.clone();
                    item(&app, icon, label, danger, move |this, window, cx| {
                        this.grant(&files, &wish(side), window, cx)
                    })
                };
                let sending = files.clone();
                let sending = item(&app, sign, send, false, move |_, window, cx| {
                    sending.update(cx, |files, cx| files.send(side, window, cx))
                });
                let usable = state.pane(side).is_usable();
                let make = ask("folder-plus", i18n::tr("新建文件夹", "New Folder"), false, Wish::NewFolder);
                let rename = ask("pencil", i18n::tr("改名", "Rename"), false, Wish::Rename);
                let can_edit_file = one
                    && usable
                    && chosen_entries[0].kind == crate::files::Kind::File
                    && !chosen_entries[0].broken_link;
                let edit_builtin = ask(
                    "file-pen",
                    i18n::tr("内置编辑…", "Edit (Built-in)…"),
                    false,
                    Wish::EditBuiltin,
                );
                let edit_ext = ask(
                    "external-link",
                    i18n::tr("用外部编辑器打开", "Open in External Editor"),
                    false,
                    Wish::EditExternal,
                );
                let new_file = ask("file-plus", i18n::tr("新建空白文件…", "New Empty File…"), false, Wish::NewFile);
                let chmod_badge = match chosen_entries.as_slice() {
                    [only] if !only.link => only.mode.map(crate::files::format_octal_mode),
                    _ => None,
                };
                let can_chmod = usable
                    && chosen > 0
                    && !(cfg!(windows) && side == Side::Local)
                    && chosen_entries.iter().any(|e| !e.link);
                let chmod_files = files.clone();
                let chmod_label = i18n::tr("修改权限 (chmod)…", "Permissions (chmod)…");
                let chmod_item = PopupMenuItem::element(move |_, cx| {
                    let p = theme::current(cx);
                    row()
                        .w_full()
                        .h(px(30.))
                        .gap(px(10.))
                        .text_size(px(13.))
                        .child(Icon::empty().path("icons/lock.svg").with_size(px(15.)))
                        .child(div().flex_1().max_w(px(220.)).truncate().child(chmod_label))
                        .when_some(chmod_badge.clone(), |this, badge| {
                            this.child(
                                div()
                                    .font_family(MONO)
                                    .text_size(px(11.))
                                    .text_color(rgb(p.text_3))
                                    .child(badge),
                            )
                        })
                })
                .accessibility_label(chmod_label)
                .disabled(!can_chmod)
                .on_click({
                    let app = app.clone();
                    move |_, window, cx| {
                        let files = chmod_files.clone();
                        let _ = app.update(cx, |this, cx| this.grant(&files, &Wish::Chmod(side), window, cx));
                    }
                });
                let copy_path = ask("copy", i18n::tr("复制完整路径", "Copy Full Path"), false, Wish::CopyPath);
                let can_copy = !state.pane(side).at.is_drives() && state.pane(side).loaded;
                let delete = ask("trash", i18n::tr("删除", "Delete"), chosen > 0 && usable, Wish::Delete);
                PopupMenu::build(window, cx, move |menu, _, _| {
                    menu.min_w(px(224.))
                        .item(sending.disabled(!some))
                        .separator()
                        .item(make.disabled(!usable))
                        .item(rename.disabled(!one || !usable))
                        .item(edit_builtin.disabled(!can_edit_file))
                        .item(edit_ext.disabled(!can_edit_file))
                        .item(new_file.disabled(!usable))
                        .item(chmod_item)
                        .item(copy_path.disabled(!can_copy))
                        .separator()
                        .item(delete.disabled(chosen == 0 || !usable))
                })
            }
            Owner::Bookmarks(files, side) => {
                let side = *side;
                let state = files.read(cx);
                let cur_path = state.pane(side).at.shown();
                let is_drives = state.pane(side).at.is_drives();
                let local_bms = state.local_bookmarks.clone();
                let remote_bms = state.remote_bookmarks.clone();
                let already_saved = match side {
                    Side::Local => local_bms.iter().any(|b| b == &cur_path),
                    Side::Remote => remote_bms.iter().any(|b| b == &cur_path),
                };
                let can_bookmark = !is_drives
                    && state.pane(side).loaded
                    && state.pane(side).trouble.is_none()
                    && (side == Side::Local || state.host_id.is_some());
                let bm_app = app.clone();
                let bm_files = files.clone();
                let bm_item = move |target_side: Side, path: String, scope_lbl: &'static str, active: bool| {
                    let app = bm_app.clone();
                    let files = bm_files.clone();
                    let shown = path.clone();
                    let scope = scope_lbl;
                    PopupMenuItem::element(move |_, cx| {
                        let p = theme::current(cx);
                        row()
                            .w_full()
                            .h(px(30.))
                            .gap(px(8.))
                            .text_size(px(12.))
                            .when(active, |this| this.text_color(rgb(p.primary)))
                            .child(
                                Icon::empty()
                                    .path(if active { "icons/star.svg" } else { "icons/bookmark.svg" })
                                    .with_size(px(13.)),
                            )
                            .child(
                                div()
                                    .flex_1()
                                    .max_w(px(210.))
                                    .font_family(MONO)
                                    .truncate()
                                    .child(shown.clone()),
                            )
                            .child(
                                row()
                                    .flex_none()
                                    .h(px(18.))
                                    .px(px(5.))
                                    .rounded(px(4.))
                                    .bg(rgb(if active { p.active } else { p.badge }))
                                    .child(text(scope, 10., if active { p.primary } else { p.text_3 })),
                            )
                    })
                    .accessibility_label(path.clone())
                    .on_click(move |_, window, cx| {
                        let place = match target_side {
                            Side::Local => crate::files::Place::Local(path.clone().into()),
                            Side::Remote => crate::files::Place::Remote(path.clone().into()),
                        };
                        let files = files.clone();
                        let _ = app.update(cx, |_, cx| {
                            files.update(cx, |f, cx| f.go(target_side, place, window, cx));
                        });
                    })
                };
                let toggle_files = files.clone();
                let toggle_lbl = if already_saved {
                    i18n::tr("取消收藏当前目录", "Remove Current Bookmark")
                } else {
                    i18n::tr("收藏当前目录", "Bookmark Current Folder")
                };
                let toggle_icon = if already_saved { "trash" } else { "plus" };
                PopupMenu::build(window, cx, move |menu, _, _| {
                    let mut menu = menu.min_w(px(292.)).max_h(px(360.)).scrollable(true);
                    let (list, scope_lbl) = match side {
                        Side::Local => (&local_bms, i18n::tr("本地", "Local")),
                        Side::Remote => (&remote_bms, i18n::tr("此主机", "This Host")),
                    };
                    if list.is_empty() {
                        menu = menu.item(
                            PopupMenuItem::element(|_, cx| {
                                let p = theme::current(cx);
                                row()
                                    .w_full()
                                    .h(px(28.))
                                    .child(text(i18n::tr("暂无收藏路径", "No bookmarks yet"), 12., p.text_3))
                            })
                            .disabled(true),
                        );
                    } else {
                        for p in list {
                            let active = *p == cur_path;
                            menu = menu.item(bm_item(side, p.clone(), scope_lbl, active));
                        }
                    }
                    menu.separator().item(
                        item(&app, toggle_icon, toggle_lbl, false, move |this, window, cx| {
                            this.toggle_sftp_bookmark(&toggle_files, side, window, cx)
                        })
                        .disabled(!can_bookmark),
                    )
                })
            }
            Owner::Tab(tab_id) => {
                let tab_id = *tab_id;
                let Some(tab) = self.tab(tab_id) else {
                    return;
                };
                let focused_sid = tab.focused;
                let leaf_count = tab.tree.leaf_count();
                let locked = tab.locked;
                let cur_color = tab.color;
                let supports_term = self
                    .session(focused_sid)
                    .is_some_and(|s| s.supports_terminal());
                let can_split = supports_term && leaf_count < MAX_SPLIT_PANES;
                let has_other_unlocked = self.has_unlocked_other_tabs(tab_id);
                let has_right_unlocked = self.has_unlocked_right_tabs(tab_id);
                let mac = cfg!(target_os = "macos");
                let k_h = if mac { "⌘D" } else { "Ctrl+Shift+D" };
                let k_v = if mac { "⌘⇧D" } else { "Alt+Shift+D" };
                let picker_pos = match from {
                    At::Pointer(p) | At::Button(p) | At::Above(p) | At::AboveRight(p) => p,
                };
                let color_app = app.clone();
                let color_row = PopupMenuItem::element(move |_, cx| {
                    let p = theme::current(cx);
                    let pick = |opt: Option<TabColor>, id_suffix: &'static str, title: &'static str| {
                        let a = color_app.clone();
                        let active = cur_color == opt;
                        div()
                            .id((id_suffix, tab_id))
                            .cursor_pointer()
                            .p(px(2.))
                            .rounded_full()
                            .tooltip(move |window, cx| {
                                gpui_component::tooltip::Tooltip::new(title).build(window, cx)
                            })
                            .child(tabs::tab_color_swatch(opt, active, p))
                            .on_mouse_down(gpui::MouseButton::Left, move |_, window, cx| {
                                cx.stop_propagation();
                                let _ = a.update(cx, |this, cx| {
                                    this.set_tab_color(tab_id, opt, cx);
                                    this.menu = None;
                                    this.show(this.active, window, cx);
                                });
                            })
                    };
                    row()
                        .w_full()
                        .h(px(32.))
                        .gap(px(5.))
                        .text_size(px(12.5))
                        .child(
                            div()
                                .flex_1()
                                .text_color(rgb(p.text_2))
                                .child(i18n::tr("颜色标记", "Color Tag")),
                        )
                        .child(pick(None, "tab-color-none", i18n::tr("无颜色", "None")))
                        .child(pick(Some(TabColor::Red), "tab-color-red", TabColor::Red.label()))
                        .child(pick(Some(TabColor::Amber), "tab-color-amber", TabColor::Amber.label()))
                        .child(pick(Some(TabColor::Green), "tab-color-green", TabColor::Green.label()))
                        .child(pick(Some(TabColor::Blue), "tab-color-blue", TabColor::Blue.label()))
                        .child(pick(Some(TabColor::Purple), "tab-color-purple", TabColor::Purple.label()))
                })
                .accessibility_label(i18n::tr("颜色标记", "Color Tag"));

                PopupMenu::build(window, cx, |menu, _, _| {
                    menu.min_w(px(248.))
                        .item(item_with_key(
                            &app,
                            "copy",
                            i18n::tr("克隆当前会话", "Duplicate Tab"),
                            None,
                            false,
                            move |this, window, cx| this.duplicate_tab(tab_id, window, cx),
                        ))
                        .item(
                            item_with_key(
                                &app,
                                "columns-2",
                                i18n::tr("向右分屏", "Split Right"),
                                Some(k_h),
                                false,
                                move |this, window, cx| {
                                    this.split_pane_same(focused_sid, SplitAxis::Horizontal, window, cx)
                                },
                            )
                            .disabled(!can_split),
                        )
                        .item(
                            item_with_key(
                                &app,
                                "rows-2",
                                i18n::tr("向下分屏", "Split Down"),
                                Some(k_v),
                                false,
                                move |this, window, cx| {
                                    this.split_pane_same(focused_sid, SplitAxis::Vertical, window, cx)
                                },
                            )
                            .disabled(!can_split),
                        )
                        .item(
                            item_with_key(
                                &app,
                                "server",
                                i18n::tr("在分屏打开其他主机…", "Split with Host…"),
                                Some("▸"),
                                false,
                                move |_, window, cx| {
                                    let weak = cx.weak_entity();
                                    window.defer(cx, move |window, cx| {
                                        let _ = weak.update(cx, |this, cx| {
                                            this.open_menu(
                                                Owner::SplitPicker {
                                                    tab_id,
                                                    target_sid: focused_sid,
                                                    axis: SplitAxis::Horizontal,
                                                },
                                                At::Pointer(picker_pos + point(px(12.), px(12.))),
                                                window,
                                                cx,
                                            );
                                        });
                                    });
                                },
                            )
                            .disabled(!can_split),
                        )
                        .separator()
                        .item(color_row)
                        .item(item_with_key(
                            &app,
                            if locked { "lock-open" } else { "lock" },
                            if locked {
                                i18n::tr("解锁此标签页", "Unlock Tab")
                            } else {
                                i18n::tr("锁定标签页（防误关）", "Lock Tab (Prevent Close)")
                            },
                            if locked {
                                Some(i18n::tr("已防误关", "Protected"))
                            } else {
                                None
                            },
                            false,
                            move |this, window, cx| this.toggle_tab_lock(tab_id, window, cx),
                        ))
                        .separator()
                        .item(
                            item_with_key(
                                &app,
                                "x",
                                i18n::tr("关闭标签页", "Close Tab"),
                                None,
                                false,
                                move |this, window, cx| this.ask_close_tab(tab_id, window, cx),
                            )
                            .disabled(locked),
                        )
                        .item(
                            item_with_key(
                                &app,
                                "x",
                                i18n::tr("关闭其他标签页", "Close Other Tabs"),
                                Some(i18n::tr("跳过已锁", "Skips locked")),
                                false,
                                move |this, window, cx| this.ask_close_other_tabs(tab_id, window, cx),
                            )
                            .disabled(!has_other_unlocked),
                        )
                        .item(
                            item_with_key(
                                &app,
                                "x",
                                i18n::tr("关闭右侧标签页", "Close Tabs to Right"),
                                None,
                                false,
                                move |this, window, cx| {
                                    this.ask_close_tabs_to_right(tab_id, window, cx)
                                },
                            )
                            .disabled(!has_right_unlocked),
                        )
                })
            }
            Owner::SplitPicker {
                tab_id,
                target_sid,
                axis,
            } => {
                let (tab_id, target_sid, axis) = (*tab_id, *target_sid, *axis);
                let candidates: Vec<Host> = self
                    .hosts
                    .hosts()
                    .iter()
                    .filter(|h| matches!(h.protocol, Protocol::Ssh | Protocol::Telnet | Protocol::Serial))
                    .cloned()
                    .collect();
                PopupMenu::build(window, cx, |menu, _, _| {
                    let mut menu = menu
                        .min_w(px(220.))
                        .max_h(px(360.))
                        .scrollable(true)
                        .item(item(
                            &app,
                            "square-terminal",
                            i18n::tr("本地终端", "Local Terminal"),
                            false,
                            move |this, window, cx| {
                                this.split_with_target(tab_id, target_sid, axis, None, window, cx)
                            },
                        ));
                    if !candidates.is_empty() {
                        menu = menu.separator();
                    }
                    for host in candidates {
                        let icon_name = match host.protocol {
                            Protocol::Ssh => "server",
                            Protocol::Telnet => "square-terminal",
                            Protocol::Serial => "cable",
                            _ => "server",
                        };
                        let label = format!("{} · {}", host.name, host.addr);
                        let chosen = host.clone();
                        menu = menu.item(item(&app, icon_name, label, false, move |this, window, cx| {
                            this.split_with_target(
                                tab_id,
                                target_sid,
                                axis,
                                Some(chosen.clone()),
                                window,
                                cx,
                            )
                        }));
                    }
                    menu
                })
            }
            Owner::Terminal { session: sid, url } => {
                let sid = *sid;
                let Some(sess) = self.session(sid) else {
                    return;
                };
                let has_sel = sess.view.read(cx).has_selection();
                let connected = matches!(sess.status, Status::Connected);
                let leaf_count = self
                    .tab_of_session(sid)
                    .map_or(1, |t| t.tree.leaf_count());
                let can_split = sess.supports_terminal() && leaf_count < MAX_SPLIT_PANES;
                let url = url.clone();
                let mac = cfg!(target_os = "macos");
                let (k_copy, k_paste, k_all, k_find, k_clear, k_sh, k_sv) = if mac {
                    ("⌘C", "⌘V", "⌘A", "⌘F", "⌘L", "⌘D", "⌘⇧D")
                } else {
                    ("Ctrl+Shift+C", "Ctrl+Shift+V", "Ctrl+Shift+A", "Ctrl+Shift+F", "Ctrl+L", "Ctrl+Shift+D", "Alt+Shift+D")
                };
                PopupMenu::build(window, cx, |menu, _, _| {
                    let mut menu = menu
                        .min_w(px(238.))
                        .item(
                            item_with_key(
                                &app,
                                "copy",
                                i18n::tr("复制", "Copy"),
                                Some(k_copy),
                                false,
                                move |this, _, cx| {
                                    if let Some(s) = this.session(sid) {
                                        let view = s.view.clone();
                                        view.update(cx, |v, cx| {
                                            v.copy_selection(cx);
                                        });
                                    }
                                },
                            )
                            .disabled(!has_sel),
                        )
                        .item(
                            item_with_key(
                                &app,
                                "clipboard-paste",
                                i18n::tr("粘贴", "Paste"),
                                Some(k_paste),
                                false,
                                move |this, _, cx| {
                                    if let Some(s) = this.session(sid) {
                                        let view = s.view.clone();
                                        view.update(cx, |v, cx| v.paste_from_clipboard(cx));
                                    }
                                },
                            )
                            .disabled(!connected),
                        );
                    if let Some(ref target_url) = url {
                        let open_url = target_url.clone();
                        let host_lbl = crate::term::url_host_label(target_url)
                            .unwrap_or_else(|| target_url.clone());
                        let label = match i18n::live() {
                            Lang::ZhCn => format!("打开链接 {host_lbl}"),
                            Lang::En => format!("Open Link {host_lbl}"),
                        };
                        menu = menu.item(item_with_key(
                            &app,
                            "external-link",
                            label,
                            None,
                            false,
                            move |_, _, cx| {
                                let _ = crate::term::open_external_url(&open_url, cx);
                            },
                        ));
                    }
                    menu = menu
                        .separator()
                        .item(item_with_key(
                            &app,
                            "check",
                            i18n::tr("全选输出", "Select All"),
                            Some(k_all),
                            false,
                            move |this, _, cx| {
                                if let Some(s) = this.session(sid) {
                                    let view = s.view.clone();
                                    view.update(cx, |v, cx| v.select_all(cx));
                                }
                            },
                        ))
                        .item(item_with_key(
                            &app,
                            "search",
                            i18n::tr("查找…", "Find…"),
                            Some(k_find),
                            false,
                            move |this, window, cx| {
                                this.focus_pane(sid, window, cx);
                                this.open_find(window, cx);
                            },
                        ))
                        .item(
                            item_with_key(
                                &app,
                                "eraser",
                                i18n::tr("清空屏幕", "Clear Screen"),
                                Some(k_clear),
                                false,
                                move |this, _, cx| {
                                    if let Some(s) = this.session(sid) {
                                        let view = s.view.clone();
                                        view.update(cx, |v, cx| v.clear(cx));
                                    }
                                },
                            )
                            .disabled(!connected),
                        )
                        .separator()
                        .item(
                            item_with_key(
                                &app,
                                "columns-2",
                                i18n::tr("向右分屏", "Split Right"),
                                Some(k_sh),
                                false,
                                move |this, window, cx| {
                                    this.split_pane_same(sid, SplitAxis::Horizontal, window, cx)
                                },
                            )
                            .disabled(!can_split),
                        )
                        .item(
                            item_with_key(
                                &app,
                                "rows-2",
                                i18n::tr("向下分屏", "Split Down"),
                                Some(k_sv),
                                false,
                                move |this, window, cx| {
                                    this.split_pane_same(sid, SplitAxis::Vertical, window, cx)
                                },
                            )
                            .disabled(!can_split),
                        );
                    if leaf_count > 1 {
                        menu = menu.item(item_with_key(
                            &app,
                            "x",
                            i18n::tr("关闭当前分屏", "Close Pane"),
                            None,
                            false,
                            move |this, window, cx| this.ask_close_pane(sid, window, cx),
                        ));
                    }
                    menu
                })
            }
        };
        let _closed = cx.subscribe_in(&view, window, |this, view, _: &DismissEvent, window, cx| {
            this.menu = None;
            // 菜单里点的事自己会挪走焦点；没挪走就还给原来的画面。
            if view.focus_handle(cx).is_focused(window) {
                this.show(this.active, window, cx);
            }
            cx.notify();
        });
        window.focus(&view.focus_handle(cx), cx);
        let (at, corner) = match from {
            At::Button(at) => (at + point(px(14.), px(14.)), Anchor::TopRight),
            At::Pointer(at) => (at, Anchor::TopLeft),
            At::Above(at) => (at, Anchor::BottomLeft),
            At::AboveRight(at) => (at, Anchor::BottomRight),
        };
        self.menu = Some(OpenMenu { owner, at, corner, view, _closed });
        cx.notify();
    }

    pub(super) fn menu_open_for(&self, owner: &Owner) -> bool {
        self.menu.as_ref().is_some_and(|menu| menu.owner == *owner)
    }

    /// 菜单开着时，点别处只关菜单，不会顺手点到下面的东西。
    pub(super) fn render_menu(&self) -> Option<AnyElement> {
        let menu = self.menu.as_ref()?;
        Some(
            div()
                .absolute()
                .inset_0()
                .occlude()
                .child(
                    anchored()
                        .position(menu.at)
                        .anchor(menu.corner)
                        .snap_to_window_with_margin(px(8.))
                        .child(menu.view.clone()),
                )
                .into_any_element(),
        )
    }

    pub(super) fn copy_host(&mut self, id: u64, window: &mut Window, cx: &mut Context<Self>) {
        match self.hosts.duplicate(id) {
            Ok(Some(copy)) => {
                let note = Notification::new()
                    .message(match i18n::live() {
                        Lang::ZhCn => format!("已复制：{}", copy.name),
                        Lang::En => format!("Duplicated: {}", copy.name),
                    })
                    .with_type(NotificationType::Success);
                window.push_notification(note, cx);
            }
            Ok(None) => {}
            Err(err) => self.warn(
                match i18n::live() {
                    Lang::ZhCn => format!("没存下来：{err}"),
                    Lang::En => format!("Failed to save: {err}"),
                },
                window,
                cx,
            ),
        }
        cx.notify();
    }

    pub(super) fn ask_delete(&mut self, what: Doomed, window: &mut Window, cx: &mut Context<Self>) {
        self.dialog = Some(Dialog::Delete(what));
        window.focus(&self.dialog_focus, cx);
        cx.notify();
    }

    /// 确认了才走到这里。正开着的会话不受影响，只是记录没了。
    pub(super) fn delete(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(Dialog::Delete(what)) = self.dialog.take() else {
            return;
        };
        let doomed_host_forwards: Vec<u64> = match &what {
            Doomed::Host(host) => self
                .hosts
                .forwards()
                .iter()
                .filter(|r| r.host_id == host.id)
                .map(|r| r.id)
                .collect(),
            _ => Vec::new(),
        };
        let done = match &what {
            Doomed::Host(host) => self.hosts.remove(host.id),
            Doomed::Group(name) => self.hosts.remove_group(name),
            Doomed::Shortcut(shortcut) => self.shortcuts.remove(shortcut.id),
        };
        match (done, what) {
            (Err(err), _) => self.warn(
                match i18n::live() {
                    Lang::ZhCn => format!("没删掉：{err:#}"),
                    Lang::En => format!("Failed to delete: {err:#}"),
                },
                window,
                cx,
            ),
            (Ok(()), Doomed::Shortcut(_)) => {}
            (Ok(()), Doomed::Host(host)) => {
                for rule_id in doomed_host_forwards {
                    self.forwards.remove(&rule_id);
                }
                // 主机没了，正在连的那次就算成功也不再存密码（含把它作为跳板机的会话）。
                let doomed_slot = Slot::of(&host);
                for session in self.sessions.iter_mut() {
                    if host.auth != crate::store::Auth::Agent {
                        session.keep_all.retain(|(slot, _)| *slot != doomed_slot);
                    }
                    if let SessionKind::Ssh(h) = &mut session.kind
                        && h.id == host.id
                    {
                        h.remember = false;
                        session.keep_all.clear();
                    }
                }
                if host.remember && host.auth != crate::store::Auth::Agent {
                    self.forget(Slot::of(&host), window, cx);
                }
                if host.ssh_opts().has_totp {
                    self.forget_totp(Slot::of_totp(&host), window, cx);
                }
            }
            (Ok(()), Doomed::Group(name)) => {
                self.unfolded.remove(&name);
                if self.filter == Filter::Group(name) {
                    self.filter = Filter::All;
                }
            }
        }
        self.show(self.active, window, cx);
    }
}
