//! 左栏和首页。

use super::*;
use crate::copy;
use gpui::{
    AnyElement, ClickEvent, Div, FontWeight, MouseButton, MouseDownEvent, Stateful, img, relative,
};
use gpui_component::{input::Input, tooltip::Tooltip};

/// 还没做的功能：看得见、点不动，鼠标放上去有说明。
pub fn soon(this: Stateful<Div>) -> Stateful<Div> {
    this.cursor_not_allowed()
        .opacity(0.6)
        .tooltip(|window, cx| Tooltip::new(copy::COMING).build(window, cx))
}

fn title(name: &str, label: impl Into<SharedString>, color: u32) -> Div {
    row()
        .gap(px(9.))
        .child(icon(name, 18., color))
        .child(text(label, 15., TEXT).font_weight(FontWeight::SEMIBOLD))
}

fn heading(left: Div, right: impl IntoElement) -> Div {
    row()
        .flex_none()
        .h(px(52.))
        .px(px(16.))
        .justify_between()
        .child(left)
        .child(right)
}

fn more(id: &'static str, label: &'static str) -> Stateful<Div> {
    row()
        .id(id)
        .gap(px(4.))
        .px(px(6.))
        .py(px(3.))
        .rounded(px(6.))
        .child(text(label, 12., TEXT_2))
        .child(icon("chevron-right", 14., TEXT_2))
}

/// 彩色圆角小方块，里面一个白图标。
fn chip(name: &str, size: f32, from: u32, to: u32) -> Div {
    row()
        .flex_none()
        .justify_center()
        .size(px(size))
        .rounded(px(size * 0.25))
        .bg(gradient(135., from, to))
        .child(icon(name, size * 0.55, 0xffffff))
}

fn tile(id: &'static str) -> Stateful<Div> {
    row()
        .id(id)
        .flex_1()
        .min_w_0()
        .rounded(px(10.))
        .border_1()
        .border_color(rgb(0xe6edfa))
        .bg(rgb(TILE))
}

fn two_lines(top: impl Into<SharedString>, bottom: impl Into<SharedString>) -> Div {
    col()
        .min_w_0()
        .gap(px(1.))
        .child(text(top, 13., TEXT).font_weight(FontWeight::MEDIUM).truncate())
        .child(text(bottom, 11.5, TEXT_3).truncate())
}

/// 左栏里的一行。
fn line(id: SharedString) -> Stateful<Div> {
    row()
        .id(id)
        .relative()
        .flex_none()
        .h(px(36.))
        .mx(px(8.))
        .px(px(12.))
        .gap(px(9.))
        .rounded(px(8.))
}

/// 分组那一行比别的多两样：最前面的展开箭头，数字前面的“⋯”。
#[derive(Default)]
struct Extra {
    arrow: Option<AnyElement>,
    more: Option<AnyElement>,
}

fn fold_icon(open: bool) -> &'static str {
    if open { "chevron-down" } else { "chevron-right" }
}

/// 右键打开菜单。
fn open_menu(
    owner: Owner,
    cx: &mut Context<AppView>,
) -> impl Fn(&MouseDownEvent, &mut Window, &mut App) + 'static {
    cx.listener(move |this: &mut AppView, event: &MouseDownEvent, window, cx| {
        cx.stop_propagation();
        this.open_menu(owner.clone(), At::Pointer(event.position), window, cx)
    })
}

impl AppView {
    /// 首页列表里现在该显示的主机。
    pub(super) fn listed(&self, cx: &App) -> Vec<Host> {
        let query = self.search.read(cx).value().trim().to_lowercase();
        let hosts: Vec<&Host> = match &self.filter {
            Filter::All => self.hosts.hosts().iter().collect(),
            Filter::Group(name) => self.hosts.hosts().iter().filter(|h| h.group == *name).collect(),
            Filter::Recent => self.hosts.recent(),
        };
        let matches = |h: &Host| {
            let fields = [&h.name, &h.addr, &h.user, &h.group];
            query.is_empty() || fields.iter().any(|field| field.to_lowercase().contains(&query))
        };
        hosts.into_iter().filter(|h| matches(h)).cloned().collect()
    }

    /// 左栏里能点的一行：点一下就按它筛首页的列表。正在用的那行变蓝，左边多一道竖线。
    fn entry(
        &self,
        name: &str,
        label: String,
        count: usize,
        to: Filter,
        extra: Extra,
        cx: &mut Context<Self>,
    ) -> Stateful<Div> {
        let active = self.filter == to;
        let tone = |other: u32| if active { PRIMARY } else { other };
        clickable(line(format!("{name}-{label}").into()))
            .when(active, |this| {
                this.bg(rgb(ACTIVE)).child(
                    div()
                        .absolute()
                        .left(px(0.))
                        .top(px(7.))
                        .w(px(3.))
                        .h(px(22.))
                        .rounded(px(2.))
                        .bg(rgb(PRIMARY)),
                )
            })
            .children(extra.arrow)
            .child(icon(name, 17., tone(TEXT_2)))
            .child(
                text(label, 13., tone(TEXT))
                    .flex_1()
                    .truncate()
                    .when(active, |this| this.font_weight(FontWeight::MEDIUM)),
            )
            .children(extra.more)
            .child(badge(count.to_string(), active))
            .on_click(cx.listener(move |this, _, window, cx| {
                this.filter(to.clone(), window, cx)
            }))
    }

    pub(super) fn sidebar(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let mac = cfg!(target_os = "macos");
        let mut groups: Vec<AnyElement> = Vec::new();
        for (name, count) in self.hosts.groups() {
            let open = self.unfolded.contains(&name);
            let id = SharedString::from(format!("group-{name}"));
            let extra = Extra {
                arrow: Some(self.fold_button(&name, open, count == 0, cx).into_any_element()),
                more: self.group_more(&name, id.clone(), cx),
            };
            let to = Filter::Group(name.clone());
            let line = self.entry("folder", name.clone(), count, to, extra, cx);
            let owner = Owner::Group(name.clone());
            groups.push(
                line.group(id)
                    .when(self.menu_open_for(&owner), |this| this.bg(rgb(ACTIVE)))
                    .on_mouse_down(MouseButton::Right, open_menu(owner, cx))
                    .into_any_element(),
            );
            if open {
                for host in self.hosts.hosts().iter().filter(|host| host.group == name) {
                    groups.push(self.branch(host, cx).into_any_element());
                }
            }
        }
        col()
            .flex_none()
            .w(px(222.))
            .h_full()
            .bg(gradient(180., SIDE, 0xf3f7ff))
            .border_r_1()
            .border_color(rgb(LINE))
            .pt(px(if mac { 46. } else { 16. }))
            .child(
                row()
                    .px(px(16.))
                    .gap(px(9.))
                    .child(img("images/logo.svg").size(px(36.)).flex_none())
                    .child(
                        col()
                            .flex_1()
                            .min_w_0()
                            .child(text(copy::APP_NAME, 16., TEXT).font_weight(FontWeight::BOLD))
                            .child(text("开源 SSH 客户端", 11.5, TEXT_3)),
                    )
                    .child(
                        clickable(icon_button("hide-sidebar", "panel-left", 16.)).on_click(
                            cx.listener(|this, _, _, cx| {
                                this.sidebar = false;
                                cx.notify();
                            }),
                        ),
                    ),
            )
            .child(
                row()
                    .flex_none()
                    .mx(px(14.))
                    .mt(px(10.))
                    .mb(px(16.))
                    .h(px(32.))
                    .pl(px(9.))
                    .pr(px(6.))
                    .gap(px(4.))
                    .rounded(px(8.))
                    .border_1()
                    .border_color(rgb(0xdbe5f5))
                    .bg(rgb(0xf1f5fd))
                    .child(icon("search", 15., TEXT_3))
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .child(Input::new(&self.search).appearance(false).text_size(px(12.5))),
                    )
                    .when(mac, |this| this.child(badge("⌘K", false))),
            )
            .child(self.entry(
                "server",
                "全部主机".into(),
                self.hosts.hosts().len(),
                Filter::All,
                Extra::default(),
                cx,
            ))
            .child(
                line("my-groups".into())
                    .mt(px(5.))
                    .cursor_pointer()
                    .child(icon(fold_icon(!self.groups_folded), 15., TEXT_2))
                    .child(text("我的分组", 13., TEXT).flex_1().font_weight(FontWeight::MEDIUM))
                    .on_click(cx.listener(|this, _, _, cx| {
                        this.groups_folded = !this.groups_folded;
                        cx.notify();
                    }))
                    .child(clickable(icon_button("add-group", "plus", 16.)).on_click(
                        cx.listener(|this, _, window, cx| {
                            cx.stop_propagation();
                            this.ask_group(None, window, cx)
                        }),
                    )),
            )
            .when(!self.groups_folded, |this| {
                // 分组多了就在这一块里滚动，下面的按钮不会被挤出去。
                this.child(col().id("groups").min_h(px(72.)).overflow_y_scroll().children(groups))
            })
            .child(div().flex_none().mx(px(14.)).my(px(10.)).h(px(1.)).bg(rgb(LINE)))
            .child(self.entry(
                "clock",
                "最近连接".into(),
                self.hosts.recent().len(),
                Filter::Recent,
                Extra::default(),
                cx,
            ))
            .child(
                col()
                    .mt(px(16.))
                    .mx(px(17.))
                    .gap(px(10.))
                    .child(
                        button("new", "新建连接")
                            .icon("plus")
                            .height(32.)
                            .on_click(cx.listener(|this, _, window, cx| this.open_form(None, window, cx)))
                            .build(),
                    )
                    .child(soon(button("import", "导入配置").icon("upload").height(32.).build())),
            )
    }

    /// 分组前面的小箭头。空分组没东西可展开，只占个位置。
    fn fold_button(
        &self,
        name: &str,
        open: bool,
        empty: bool,
        cx: &mut Context<Self>,
    ) -> Stateful<Div> {
        let group = name.to_string();
        clickable(row().id(SharedString::from(format!("fold-{name}"))))
            .flex_none()
            .justify_center()
            .size(px(20.))
            .ml(px(-3.))
            .mr(px(-6.))
            .rounded(px(5.))
            .when(empty, |this| this.invisible())
            .child(icon(fold_icon(open), 14., TEXT_2))
            .on_click(cx.listener(move |this, _, _, cx| {
                cx.stop_propagation();
                this.fold(&group, cx);
            }))
    }

    pub(super) fn fold(&mut self, group: &str, cx: &mut Context<Self>) {
        if !self.unfolded.remove(group) {
            self.unfolded.insert(group.to_string());
        }
        cx.notify();
    }

    /// 分组行上的“⋯”，鼠标移上去才出现。默认分组没有。
    fn group_more(&self, name: &str, line: SharedString, cx: &mut Context<Self>) -> Option<AnyElement> {
        if name == DEFAULT_GROUP {
            return None;
        }
        let owner = Owner::Group(name.to_string());
        let on = self.menu_open_for(&owner);
        let id = SharedString::from(format!("more-{name}"));
        Some(
            clickable(icon_button_in(id, "ellipsis", 16., on))
                .size(px(24.))
                .when(!on, |this| this.invisible().group_hover(line, |style| style.visible()))
                .on_click(cx.listener(move |this, event: &ClickEvent, window, cx| {
                    cx.stop_propagation();
                    this.open_menu(owner.clone(), At::Button(event.position()), window, cx)
                }))
                .into_any_element(),
        )
    }

    /// 展开的分组里的一台主机。点一下就去它的终端，没连就连。
    fn branch(&self, host: &Host, cx: &mut Context<Self>) -> Stateful<Div> {
        let owner = Owner::Host(host.id);
        let on = self.menu_open_for(&owner);
        let host = host.clone();
        clickable(row().id(SharedString::from(format!("branch-{}", host.id))))
            .flex_none()
            .h(px(32.))
            .mx(px(8.))
            .pl(px(38.))
            .pr(px(12.))
            .gap(px(8.))
            .rounded(px(8.))
            .when(on, |this| this.bg(rgb(ACTIVE)))
            .child(icon("server", 15., if self.is_online(&host) { GREEN } else { TEXT_3 }))
            .child(text(host.name.clone(), 12.5, TEXT_2).flex_1().truncate())
            .on_mouse_down(MouseButton::Right, open_menu(owner, cx))
            .on_click(cx.listener(move |this, _, window, cx| this.visit(&host, window, cx)))
    }

    /// 已经连着（或正在连）就切过去，不再多开一个。
    pub(super) fn visit(&mut self, host: &Host, window: &mut Window, cx: &mut Context<Self>) {
        let alive = |s: &&Session| {
            s.host.id == host.id && matches!(s.status, Status::Connecting | Status::Connected)
        };
        match self.sessions.iter().rfind(alive).map(|s| s.id) {
            Some(id) => self.show(Some(id), window, cx),
            None => self.start(host.clone(), window, cx),
        }
    }

    pub(super) fn home_page(&self, cx: &mut Context<Self>) -> impl IntoElement {
        div()
            .id("home")
            .flex_1()
            .min_h_0()
            .overflow_y_scroll()
            .child(
                col()
                    .px(px(10.))
                    .pb(px(12.))
                    .gap(px(12.))
                    .when_some(self.broken.clone(), |this, why| {
                        this.child(
                            row()
                                .gap(px(8.))
                                .p(px(12.))
                                .rounded(px(10.))
                                .bg(rgb(0xfdecef))
                                .child(icon("triangle-alert", 16., RED))
                                .child(text(why, 12.5, RED)),
                        )
                    })
                    .child(self.banner(cx))
                    .child(
                        row()
                            .items_stretch()
                            .gap(px(12.))
                            .child(self.host_card(cx))
                            .child(self.quick_card(cx)),
                    )
                    .child(self.group_card(cx))
                    .child(self.overview_card()),
            )
    }

    fn banner(&self, cx: &mut Context<Self>) -> impl IntoElement {
        row()
            .relative()
            .flex_none()
            .h(px(207.))
            .overflow_hidden()
            .rounded(px(12.))
            .bg(gradient(100., 0xe9f2ff, 0xc5d9ff))
            .child(
                img("images/banner.svg")
                    .absolute()
                    .right(px(24.))
                    .top(px(6.))
                    .w(px(352.))
                    .h(px(196.)),
            )
            .child(
                col()
                    .pl(px(32.))
                    .child(
                        row()
                            .gap(px(9.))
                            .child(div().size(px(8.)).rounded_full().bg(rgb(GREEN)))
                            .child(text(copy::APP_NAME, 13., TEXT_2)),
                    )
                    .child(
                        text(copy::BANNER_TITLE, 26., 0x10204a)
                            .mt(px(6.))
                            .font_weight(FontWeight::BOLD),
                    )
                    .child(text(copy::BANNER_SUB, 13.5, TEXT_2).mt(px(4.)))
                    .child(
                        row()
                            .mt(px(16.))
                            .gap(px(12.))
                            .child(
                                button("connect", copy::BTN_CONNECT)
                                    .icon("terminal")
                                    .primary()
                                    .on_click(cx.listener(|this, _, window, cx| {
                                        this.open_form(None, window, cx)
                                    }))
                                    .build(),
                            )
                            .child(soon(
                                button("local", copy::BTN_LOCAL)
                                    .icon("square-terminal")
                                    .build(),
                            )),
                    )
                    .child(
                        row()
                            .mt(px(12.))
                            .gap(px(6.))
                            .child(icon("shield-check", 15., GREEN))
                            .child(text(copy::BANNER_NOTE, 12., TEXT_2)),
                    ),
            )
    }

    fn host_card(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let hosts = self.listed(cx);
        let (name, label) = match &self.filter {
            Filter::All => ("server", "全部主机".to_string()),
            Filter::Group(group) => ("folder", group.clone()),
            Filter::Recent => ("clock", "最近连接".to_string()),
        };
        let all = clickable(more("all", "查看全部")).on_click(cx.listener(|this, _, window, cx| {
            this.search.update(cx, |input, cx| input.set_value("", window, cx));
            this.filter(Filter::All, window, cx);
        }));
        let empty = hosts.is_empty();
        card()
            .w(relative(0.52))
            .h(px(217.))
            .child(heading(title(name, label, TEXT), all))
            .when(empty, |this| {
                let searching = !self.search.read(cx).value().trim().is_empty();
                let (top, bottom) = match &self.filter {
                    _ if searching => ("没有找到", "换个词再搜搜看"),
                    Filter::Recent => (copy::RECENT_EMPTY, ""),
                    Filter::Group(_) => (copy::GROUP_EMPTY, ""),
                    Filter::All => (copy::EMPTY_TITLE, copy::EMPTY_SUB),
                };
                this.child(
                    col()
                        .flex_1()
                        .items_center()
                        .justify_center()
                        .gap(px(4.))
                        .pb(px(20.))
                        .child(icon("server", 30., 0xa9bfe6))
                        .child(text(top, 13., TEXT).mt(px(6.)))
                        .child(text(bottom, 12., TEXT_3)),
                )
            })
            .when(!empty, |this| {
                this.child(
                    col()
                        .id("host-list")
                        .flex_1()
                        .min_h_0()
                        .overflow_y_scroll()
                        .px(px(12.))
                        .children(hosts.into_iter().enumerate().map(|(index, host)| {
                            let online = self.is_online(&host);
                            let state = if online { "已连接" } else { "未连接" };
                            let owner = Owner::Host(host.id);
                            let menu = self.menu_open_for(&owner);
                            row()
                                .flex_none()
                                .h(px(50.))
                                .px(px(10.))
                                .gap(px(10.))
                                .rounded(px(9.))
                                .on_mouse_down(MouseButton::Right, open_menu(owner.clone(), cx))
                                .bg(rgb(if index % 2 == 0 { 0xf6f9ff } else { 0xffffff }))
                                .child(chip("server", 28., 0x5c9bff, 0x2a62ea))
                                .child(
                                    two_lines(host.name.clone(), format!("SSH · {}", host.addr))
                                        .flex_1(),
                                )
                                .child(text(state, 12., if online { GREEN_TEXT } else { TEXT_3 }))
                                .child(
                                    row()
                                        .id(("connect-host", index))
                                        .h(px(30.))
                                        .px(px(18.))
                                        .rounded(px(8.))
                                        .bg(rgb(ACTIVE))
                                        .cursor_pointer()
                                        .hover(|style| style.bg(rgb(0xd3e3ff)))
                                        .child(
                                            text("连接", 12.5, PRIMARY)
                                                .font_weight(FontWeight::MEDIUM),
                                        )
                                        .on_click(cx.listener(move |this, _, window, cx| {
                                            this.start(host.clone(), window, cx)
                                        })),
                                )
                                .child(
                                    clickable(icon_button_in(("host-more", index), "ellipsis", 16., menu))
                                        .on_click(cx.listener(
                                            move |this, event: &ClickEvent, window, cx| {
                                                let at = At::Button(event.position());
                                                this.open_menu(owner.clone(), at, window, cx)
                                            },
                                        )),
                                )
                        })),
                )
            })
    }

    fn quick_card(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let quick = |id, name, colors: (u32, u32), label: &'static str, sub: &'static str| {
            tile(id)
                .h(px(70.))
                .px(px(16.))
                .gap(px(14.))
                .child(chip(name, 32., colors.0, colors.1))
                .child(two_lines(label, sub))
        };
        card()
            .flex_1()
            .min_w_0()
            .h(px(217.))
            .child(heading(title("zap", "快捷功能", PRIMARY), soon(more("more", "更多功能"))))
            .child(
                col()
                    .px(px(14.))
                    .gap(px(10.))
                    .child(
                        row()
                            .gap(px(10.))
                            .child(
                                quick("q-new", "terminal", (0x25c98c, 0x0a9a63), "新建连接", copy::QUICK_NEW)
                                    .cursor_pointer()
                                    .hover(|style| style.bg(rgb(ACTIVE)))
                                    .on_click(cx.listener(|this, _, window, cx| {
                                        this.open_form(None, window, cx)
                                    })),
                            )
                            .child(
                                quick("q-files", "folder", (0x4f94ff, 0x1c55f0), "文件管理", copy::QUICK_FILES)
                                    .cursor_pointer()
                                    .hover(|style| style.bg(rgb(ACTIVE)))
                                    .on_click(cx.listener(|this, _, window, cx| {
                                        this.open_files(window, cx)
                                    })),
                            ),
                    )
                    .child(
                        row()
                            .gap(px(10.))
                            .child(soon(quick(
                                "q-forward",
                                "waypoints",
                                (0xa877ff, 0x7440e6),
                                "端口转发",
                                copy::QUICK_FORWARD,
                            )))
                            .child(soon(quick(
                                "q-settings",
                                "settings",
                                (0xffb155, 0xf0831c),
                                "设置中心",
                                copy::QUICK_SETTINGS,
                            ))),
                    ),
            )
    }

    fn group_card(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let groups = self.hosts.groups().into_iter().take(3).map(|(name, count)| {
            let to = Filter::Group(name.clone());
            clickable(tile("group-tile"))
                .id(SharedString::from(format!("tile-{name}")))
                .on_click(cx.listener(move |this, _, window, cx| {
                    this.filter(to.clone(), window, cx)
                }))
                .max_w(px(216.))
                .h(px(62.))
                .px(px(16.))
                .gap(px(14.))
                .child(chip("server", 30., 0x5c9bff, 0x2a62ea))
                .child(two_lines(name, format!("{count} 台服务器")).flex_1())
                .child(icon("chevron-right", 15., TEXT_2))
        });
        card()
            .flex_none()
            .h(px(128.))
            .child(heading(title("folder", "常用分组", PRIMARY), soon(more("manage", "管理分组"))))
            .child(
                row().px(px(14.)).gap(px(10.)).children(groups.collect::<Vec<_>>()).child(
                    clickable(tile("tile-add"))
                        .max_w(px(216.))
                        .h(px(62.))
                        .px(px(16.))
                        .gap(px(14.))
                        .child(icon("plus", 20., TEXT_2))
                        .child(two_lines("添加分组", copy::GROUP_ADD))
                        .on_click(cx.listener(|this, _, window, cx| this.ask_group(None, window, cx))),
                ),
            )
    }

    fn overview_card(&self) -> impl IntoElement {
        let stat = |id, name, tint: (u32, u32), label: &'static str, value: String| {
            tile(id)
                .h(px(60.))
                .px(px(14.))
                .gap(px(12.))
                .child(
                    row()
                        .flex_none()
                        .justify_center()
                        .size(px(30.))
                        .rounded(px(8.))
                        .bg(rgb(tint.0))
                        .child(icon(name, 16., tint.1)),
                )
                .child(
                    col()
                        .child(text(label, 11., TEXT_3))
                        .child(text(value, 13.5, TEXT).font_weight(FontWeight::SEMIBOLD)),
                )
        };
        card()
            .flex_none()
            .child(
                row()
                    .h(px(38.))
                    .px(px(16.))
                    .child(title("activity", "工作区概览", PRIMARY)),
            )
            .child(
                row()
                    .px(px(14.))
                    .pb(px(12.))
                    .gap(px(10.))
                    .child(stat(
                        "s-hosts",
                        "server",
                        (0xdfeaff, PRIMARY),
                        "已保存主机",
                        format!("{} 台", self.hosts.hosts().len()),
                    ))
                    .child(stat(
                        "s-online",
                        "terminal",
                        (0xd9f5ea, 0x0d8a5d),
                        "在线会话",
                        format!("{} 个", self.online()),
                    ))
                    .child(stat(
                        "s-groups",
                        "layers",
                        (0xece3ff, 0x7440e6),
                        "主机分组",
                        format!("{} 个", self.hosts.groups().len()),
                    ))
                    .child(soon(stat(
                        "s-ai",
                        "bot",
                        (0xffecd6, 0xc96a10),
                        "AI 助手",
                        copy::COMING.to_string(),
                    ))),
            )
    }
}
