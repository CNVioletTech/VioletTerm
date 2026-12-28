//! 左栏和首页。

use super::*;
use crate::{
    copy,
    i18n::{self, Lang},
    theme::{self, CHIP_BLUE, CHIP_FOLDER, CHIP_GREEN, CHIP_ORANGE, CHIP_PURPLE, ON_PRIMARY, Palette},
};
use gpui::{
    AnyElement, ClickEvent, Div, FontWeight, MouseButton, MouseDownEvent, Stateful,
    WindowControlArea, img, relative,
};
use gpui_component::input::Input;

fn title(p: &Palette, name: &str, label: impl Into<SharedString>, color: u32) -> Div {
    row()
        .gap(px(9.))
        .child(icon(name, 18., color))
        .child(text(label, 15., p.text).font_weight(FontWeight::SEMIBOLD))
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

fn more_color(_p: &Palette, id: &'static str, label: &'static str, color: u32) -> Stateful<Div> {
    row()
        .id(id)
        .gap(px(4.))
        .px(px(6.))
        .py(px(3.))
        .rounded(px(6.))
        .child(text(label, 12., color))
        .child(icon("chevron-right", 14., color))
}

fn more(p: &Palette, id: &'static str, label: &'static str) -> Stateful<Div> {
    more_color(p, id, label, p.text_2)
}

/// 彩色圆角小方块，里面一个白图标。
fn chip(name: &str, size: f32, colors: (u32, u32)) -> Div {
    row()
        .flex_none()
        .justify_center()
        .size(px(size))
        .rounded(px(size * 0.25))
        .bg(gradient(135., colors.0, colors.1))
        .child(icon(name, size * 0.55, ON_PRIMARY))
}

fn tile(p: &Palette, id: &'static str) -> Stateful<Div> {
    row()
        .id(id)
        .flex_1()
        .min_w_0()
        .rounded(px(10.))
        .border_1()
        .border_color(rgb(p.tile_line))
        .bg(rgb(p.tile))
}

fn two_lines(p: &Palette, top: impl Into<SharedString>, bottom: impl Into<SharedString>) -> Div {
    col()
        .min_w_0()
        .gap(px(1.))
        .child(text(top, 13., p.text).font_weight(FontWeight::MEDIUM).truncate())
        .child(text(bottom, 11.5, p.text_3).truncate())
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
            let group_shown = i18n::group_label(&h.group);
            let fields = [h.name.as_str(), h.addr.as_str(), h.user.as_str(), h.group.as_str(), group_shown];
            query.is_empty() || fields.iter().any(|field| field.to_lowercase().contains(&query))
        };
        hosts.into_iter().filter(|h| matches(h)).cloned().collect()
    }

    /// 左栏里能点的一行：点一下就按它筛首页的列表。正在用的那行变蓝，左边多一道竖线。
    fn entry(
        &self,
        id: SharedString,
        name: &str,
        label: String,
        count: usize,
        to: Filter,
        extra: Extra,
        cx: &mut Context<Self>,
    ) -> Stateful<Div> {
        let p = theme::current(cx);
        let active = self.filter == to;
        let tone = |other: u32| if active { p.primary } else { other };
        clickable(p, line(id))
            .when(active, |this| {
                this.bg(rgb(p.active)).child(
                    div()
                        .absolute()
                        .left(px(0.))
                        .top(px(7.))
                        .w(px(3.))
                        .h(px(22.))
                        .rounded(px(2.))
                        .bg(rgb(p.primary)),
                )
            })
            .children(extra.arrow)
            .child(icon(name, 17., tone(p.text_2)))
            .child(
                text(label, 13., tone(p.text))
                    .flex_1()
                    .truncate()
                    .when(active, |this| this.font_weight(FontWeight::MEDIUM)),
            )
            .children(extra.more)
            .child(badge(p, count.to_string(), active))
            .on_click(cx.listener(move |this, _, window, cx| {
                this.filter(to.clone(), window, cx)
            }))
    }

    pub(super) fn sidebar(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let p = theme::current(cx);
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
            let line = self.entry(
                format!("nav-group-{name}").into(),
                "folder",
                i18n::group_label(&name).to_string(),
                count,
                to,
                extra,
                cx,
            );
            let owner = Owner::Group(name.clone());
            groups.push(
                line.group(id)
                    .when(self.menu_open_for(&owner), |this| this.bg(rgb(p.active)))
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
            .bg(gradient(180., p.side, p.side_end))
            .border_r_1()
            .border_color(rgb(p.line))
            .child(
                // 顶部留空，在 Windows 上也能按住这里拖窗口。
                div()
                    .flex_none()
                    .h(px(if mac { 46. } else { 16. }))
                    .window_control_area(WindowControlArea::Drag),
            )
            .child(
                row()
                    .px(px(16.))
                    .gap(px(9.))
                    .child(
                        row()
                            .flex_1()
                            .min_w_0()
                            .gap(px(9.))
                            .window_control_area(WindowControlArea::Drag)
                            .child(img("images/logo.svg").size(px(36.)).flex_none())
                            .child(
                                col()
                                    .flex_1()
                                    .min_w_0()
                                    .child(text(copy::app_name(), 16., p.text).font_weight(FontWeight::BOLD))
                                    .child(text(i18n::tr("VioletTerm", "Open-Source Ops"), 11.5, p.text_3).truncate()),
                            ),
                    )
                    .child(
                        clickable(p, icon_button(p, "hide-sidebar", "panel-left", 16.)).on_click(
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
                    .border_color(rgb(p.field_line))
                    .bg(rgb(p.field))
                    .child(icon("search", 15., p.text_3))
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .child(Input::new(&self.search).appearance(false).text_size(px(12.5))),
                    )
                    .when(mac, |this| this.child(badge(p, "⌘K", false))),
            )
            .child(self.entry(
                "nav-all".into(),
                "server",
                i18n::tr("全部主机", "All Hosts").into(),
                self.hosts.hosts().len(),
                Filter::All,
                Extra::default(),
                cx,
            ))
            .child(
                line("my-groups".into())
                    .mt(px(5.))
                    .cursor_pointer()
                    .child(icon(fold_icon(!self.groups_folded), 15., p.text_2))
                    .child(text(i18n::tr("我的分组", "Groups"), 13., p.text).flex_1().font_weight(FontWeight::MEDIUM))
                    .on_click(cx.listener(|this, _, _, cx| {
                        this.groups_folded = !this.groups_folded;
                        cx.notify();
                    }))
                    .child(clickable(p, icon_button(p, "add-group", "plus", 16.)).on_click(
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
            .child(div().flex_none().mx(px(14.)).my(px(10.)).h(px(1.)).bg(rgb(p.line)))
            .child(self.entry(
                "nav-recent".into(),
                "clock",
                i18n::tr("最近连接", "Recent").into(),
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
                        button("new", i18n::tr("新建连接", "New Connection"))
                            .icon("plus")
                            .height(32.)
                            .on_click(cx.listener(|this, _, window, cx| this.open_form(None, window, cx)))
                            .build(p),
                    )
                    .child(
                        button("import", i18n::tr("导入与备份", "Import & Backup"))
                            .icon("upload")
                            .height(32.)
                            .on_click(cx.listener(|this, _, window, cx| {
                                this.open_import(window, cx)
                            }))
                            .build(p),
                    ),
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
        let p = theme::current(cx);
        let group = name.to_string();
        clickable(p, row().id(SharedString::from(format!("fold-{name}"))))
            .flex_none()
            .justify_center()
            .size(px(20.))
            .ml(px(-3.))
            .mr(px(-6.))
            .rounded(px(5.))
            .when(empty, |this| this.invisible())
            .child(icon(fold_icon(open), 14., p.text_2))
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
        let p = theme::current(cx);
        let owner = Owner::Group(name.to_string());
        let on = self.menu_open_for(&owner);
        let id = SharedString::from(format!("more-{name}"));
        Some(
            clickable(p, icon_button_in(p, id, "ellipsis", 16., on))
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
        let p = theme::current(cx);
        let owner = Owner::Host(host.id);
        let on = self.menu_open_for(&owner);
        let host = host.clone();
        clickable(p, row().id(SharedString::from(format!("branch-{}", host.id))))
            .flex_none()
            .h(px(32.))
            .mx(px(8.))
            .pl(px(38.))
            .pr(px(12.))
            .gap(px(8.))
            .rounded(px(8.))
            .when(on, |this| this.bg(rgb(p.active)))
            .child(icon(
                match host.protocol {
                    Protocol::Ssh => "server",
                    Protocol::Sftp => "folder",
                    Protocol::Telnet => "square-terminal",
                    Protocol::Serial => "cable",
                    Protocol::Rdp => "monitor",
                },
                15.,
                if self.is_online(&host) { p.ok } else { p.text_3 },
            ))
            .child(text(host.name.clone(), 12.5, p.text_2).flex_1().truncate())
            .on_mouse_down(MouseButton::Right, open_menu(owner, cx))
            .on_click(cx.listener(move |this, _, window, cx| this.visit(&host, window, cx)))
    }

    /// 已经连着（或正在连）就切过去，不再多开一个；RDP 总是唤起系统外部客户端。
    pub(super) fn visit(&mut self, host: &Host, window: &mut Window, cx: &mut Context<Self>) {
        if host.protocol == Protocol::Rdp {
            self.start(host.clone(), window, cx);
            return;
        }
        let alive = |s: &&Session| {
            s.host()
                .is_some_and(|h| h.id == host.id && h.protocol == host.protocol)
                && matches!(s.status, Status::Connecting | Status::Connected)
        };
        match self.sessions.iter().rfind(alive).map(|s| s.id) {
            Some(id) => self.show(Some(id), window, cx),
            None => self.start(host.clone(), window, cx),
        }
    }

    pub(super) fn home_page(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let p = theme::current(cx);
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
                                .bg(rgb(p.danger_soft))
                                .child(icon("triangle-alert", 16., p.danger))
                                .child(text(why, 12.5, p.danger_text)),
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
                    .child(self.overview_card(cx)),
            )
    }

    fn banner(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let p = theme::current(cx);
        let c = copy::get();
        row()
            .relative()
            .flex_none()
            .h(px(207.))
            .overflow_hidden()
            .rounded(px(12.))
            .bg(gradient(100., p.banner_a, p.banner_b))
            .child(
                img("images/banner.svg")
                    .absolute()
                    .right(px(24.))
                    .top(px(6.))
                    .w(px(352.))
                    .h(px(196.))
                    .opacity(p.banner_art),
            )
            .child(
                col()
                    .pl(px(32.))
                    .child(
                        row()
                            .gap(px(9.))
                            .child(div().size(px(8.)).rounded_full().bg(rgb(p.ok)))
                            .child(text(i18n::tr("紫薇终端 · VioletTerm", "VioletTerm"), 13., p.text_2)),
                    )
                    .child(
                        text(c.banner_title, 26., p.banner_title)
                            .mt(px(6.))
                            .font_weight(FontWeight::BOLD),
                    )
                    .child(text(c.banner_sub, 13.5, p.text_2).mt(px(4.)))
                    .child(
                        row()
                            .mt(px(16.))
                            .gap(px(12.))
                            .child(
                                button("connect", c.btn_connect)
                                    .icon("terminal")
                                    .primary()
                                    .on_click(cx.listener(|this, _, window, cx| {
                                        this.open_form(None, window, cx)
                                    }))
                                    .build(p),
                            )
                            .child(
                                button("local", c.btn_local)
                                    .icon("square-terminal")
                                    .on_click(cx.listener(|this, _, window, cx| {
                                        this.open_local(window, cx)
                                    }))
                                    .build(p),
                            ),
                    )
                    .child(
                        row()
                            .mt(px(12.))
                            .gap(px(6.))
                            .child(icon("shield-check", 15., p.ok))
                            .child(text(c.banner_note, 12., p.text_2)),
                    ),
            )
    }

    fn host_card(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let p = theme::current(cx);
        let c = copy::get();
        let hosts = self.listed(cx);
        let (name, label) = match &self.filter {
            Filter::All => ("server", i18n::tr("全部主机", "All Hosts").to_string()),
            Filter::Group(group) => ("folder", i18n::group_label(group).to_string()),
            Filter::Recent => ("clock", i18n::tr("最近连接", "Recent").to_string()),
        };
        let all = clickable(p, more(p, "all", i18n::tr("查看全部", "View All"))).on_click(cx.listener(|this, _, window, cx| {
            this.search.update(cx, |input, cx| input.set_value("", window, cx));
            this.filter(Filter::All, window, cx);
        }));
        let empty = hosts.is_empty();
        card(p)
            .w(relative(0.52))
            .h(px(217.))
            .child(heading(title(p, name, label, p.text), all))
            .when(empty, |this| {
                let searching = !self.search.read(cx).value().trim().is_empty();
                let (top, bottom) = match &self.filter {
                    _ if searching => (i18n::tr("没有找到", "No results"), i18n::tr("换个词再搜搜看", "Try a different keyword")),
                    Filter::Recent => (c.recent_empty, ""),
                    Filter::Group(_) => (c.group_empty, ""),
                    Filter::All => (c.empty_title, c.empty_sub),
                };
                this.child(
                    col()
                        .flex_1()
                        .items_center()
                        .justify_center()
                        .gap(px(4.))
                        .pb(px(20.))
                        .child(icon("server", 30., p.empty_icon))
                        .child(text(top, 13., p.text).mt(px(6.)))
                        .child(text(bottom, 12., p.text_3)),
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
                            let state = if host.protocol == Protocol::Rdp {
                                i18n::tr("外部客户端", "External App")
                            } else if online {
                                i18n::tr("已连接", "Connected")
                            } else {
                                i18n::tr("未连接", "Offline")
                            };
                            let owner = Owner::Host(host.id);
                            let menu = self.menu_open_for(&owner);
                            let hover = p.active_hover;
                            let sub = match host.protocol {
                                Protocol::Serial => {
                                    let cfg = host.serial.clone().unwrap_or_default();
                                    format!("{} · {} · {} bps", Protocol::Serial.label(), host.addr, cfg.baud)
                                }
                                Protocol::Rdp => {
                                    let cfg = host.rdp.clone().unwrap_or_default();
                                    let ep = crate::rdp::format_full_address(&host.addr, host.port);
                                    format!("RDP · {ep} · {}", cfg.display.summary())
                                }
                                _ => match host.proxy_id.and_then(|pid| self.hosts.proxy(pid)) {
                                    Some(proxy) => match i18n::live() {
                                        Lang::ZhCn => format!(
                                            "{} · {} · 经 {}",
                                            host.protocol.label(),
                                            host.addr,
                                            proxy.name
                                        ),
                                        Lang::En => format!(
                                            "{} · {} · via {}",
                                            host.protocol.label(),
                                            host.addr,
                                            proxy.name
                                        ),
                                    },
                                    None => format!("{} · {}", host.protocol.label(), host.addr),
                                },
                            };
                            let badge_chip = match host.protocol {
                                Protocol::Ssh => chip("server", 28., CHIP_BLUE),
                                Protocol::Sftp => chip("folder", 28., CHIP_FOLDER),
                                Protocol::Telnet => chip("square-terminal", 28., CHIP_ORANGE),
                                Protocol::Serial => chip("cable", 28., CHIP_GREEN),
                                Protocol::Rdp => chip("monitor", 28., CHIP_PURPLE),
                            };
                            row()
                                .flex_none()
                                .h(px(50.))
                                .px(px(10.))
                                .gap(px(10.))
                                .rounded(px(9.))
                                .on_mouse_down(MouseButton::Right, open_menu(owner.clone(), cx))
                                .bg(rgb(if index % 2 == 0 { p.row_alt } else { p.card }))
                                .child(badge_chip)
                                .child(two_lines(p, host.name.clone(), sub).flex_1())
                                .child(text(state, 12., if online { p.ok_text } else { p.text_3 }).flex_none())
                                .child(
                                    row()
                                        .id(("connect-host", index))
                                        .flex_none()
                                        .h(px(30.))
                                        .px(px(14.))
                                        .rounded(px(8.))
                                        .bg(rgb(p.active))
                                        .cursor_pointer()
                                        .hover(move |style| style.bg(rgb(hover)))
                                        .child(
                                            text(i18n::tr("连接", "Connect"), 12.5, p.primary)
                                                .font_weight(FontWeight::MEDIUM),
                                        )
                                        .on_click(cx.listener(move |this, _, window, cx| {
                                            this.start(host.clone(), window, cx)
                                        })),
                                )
                                .child(
                                    clickable(p, icon_button_in(p, ("host-more", index), "ellipsis", 16., menu))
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
        let p = theme::current(cx);
        let c = copy::get();
        let quick = |id, name, colors: (u32, u32), label: &'static str, sub: &'static str| {
            tile(p, id)
                .h(px(70.))
                .px(px(14.))
                .gap(px(12.))
                .child(chip(name, 32., colors))
                .child(two_lines(p, label, sub).flex_1())
        };
        card(p)
            .flex_1()
            .min_w_0()
            .h(px(217.))
            .child(heading(
                title(p, "zap", i18n::tr("快捷功能", "Quick Actions"), p.primary),
                clickable(
                    p,
                    more_color(p, "import-more", i18n::tr("导入与备份", "Import & Backup"), p.primary),
                )
                .on_click(cx.listener(|this, _, window, cx| this.open_import(window, cx))),
            ))
            .child(
                col()
                    .px(px(14.))
                    .gap(px(10.))
                    .child(
                        row()
                            .gap(px(10.))
                            .child(
                                clickable(p, quick("q-new", "terminal", CHIP_GREEN, i18n::tr("新建连接", "New Connection"), c.quick_new))
                                    .on_click(cx.listener(|this, _, window, cx| {
                                        this.open_form(None, window, cx)
                                    })),
                            )
                            .child(
                                clickable(p, quick("q-files", "folder", CHIP_FOLDER, i18n::tr("文件管理", "File Manager"), c.quick_files))
                                    .on_click(cx.listener(|this, _, window, cx| {
                                        this.open_files(window, cx)
                                    })),
                            ),
                    )
                    .child(
                        row()
                            .gap(px(10.))
                            .child({
                                let active = self.active_forwards_count();
                                let sub_text: SharedString = if active > 0 {
                                    match i18n::live() {
                                        Lang::ZhCn => format!("{active} 条转发运行中").into(),
                                        Lang::En => format!("{active} active").into(),
                                    }
                                } else {
                                    c.quick_forward.into()
                                };
                                clickable(
                                    p,
                                    tile(p, "q-forward")
                                        .h(px(70.))
                                        .px(px(14.))
                                        .gap(px(12.))
                                        .when(active > 0, |this| this.border_color(rgb(p.primary)))
                                        .child(chip("waypoints", 32., CHIP_PURPLE))
                                        .child(
                                            col()
                                                .flex_1()
                                                .min_w_0()
                                                .gap(px(1.))
                                                .child(
                                                    text(i18n::tr("端口转发", "Port Forwarding"), 13., p.text)
                                                        .font_weight(FontWeight::MEDIUM)
                                                        .truncate(),
                                                )
                                                .child(
                                                    text(
                                                        sub_text,
                                                        11.5,
                                                        if active > 0 { p.ok_text } else { p.text_3 },
                                                    )
                                                    .truncate(),
                                                ),
                                        ),
                                )
                                .on_click(cx.listener(|this, _, window, cx| {
                                    this.open_forwards(None, window, cx)
                                }))
                            })
                            .child(
                                clickable(p, quick(
                                    "q-settings",
                                    "settings",
                                    CHIP_ORANGE,
                                    i18n::tr("设置中心", "Preferences"),
                                    c.quick_settings,
                                ))
                                .on_click(cx.listener(|this, _, window, cx| {
                                    this.open_settings(window, cx)
                                })),
                            ),
                    ),
            )
    }

    fn group_card(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let p = theme::current(cx);
        let c = copy::get();
        let groups = self.hosts.groups().into_iter().take(3).map(|(name, count)| {
            let to = Filter::Group(name.clone());
            let display = i18n::group_label(&name).to_string();
            clickable(p, tile(p, "group-tile"))
                .id(SharedString::from(format!("tile-{name}")))
                .on_click(cx.listener(move |this, _, window, cx| {
                    this.filter(to.clone(), window, cx)
                }))
                .max_w(px(216.))
                .h(px(62.))
                .px(px(16.))
                .gap(px(14.))
                .child(chip("server", 30., CHIP_BLUE))
                .child(two_lines(p, display, i18n::count_servers(count)).flex_1())
                .child(icon("chevron-right", 15., p.text_2))
        });
        card(p)
            .flex_none()
            .h(px(128.))
            .child(heading(
                title(p, "folder", i18n::tr("常用分组", "Frequent Groups"), p.primary),
                clickable(p, more(p, "manage", i18n::tr("管理分组", "Manage Groups"))).on_click(cx.listener(
                    |this, _, window, cx| this.open_manage_groups(window, cx),
                )),
            ))
            .child(
                row().px(px(14.)).gap(px(10.)).children(groups.collect::<Vec<_>>()).child(
                    clickable(p, tile(p, "tile-add"))
                        .max_w(px(216.))
                        .h(px(62.))
                        .px(px(16.))
                        .gap(px(14.))
                        .child(icon("plus", 20., p.text_2))
                        .child(two_lines(p, i18n::tr("添加分组", "Add Group"), c.group_add).flex_1())
                        .on_click(cx.listener(|this, _, window, cx| this.ask_group(None, window, cx))),
                ),
            )
    }

    fn overview_card(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let p = theme::current(cx);
        let stat = |id, name, tint: (u32, u32), label: &'static str, value: String| {
            tile(p, id)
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
                        .flex_1()
                        .min_w_0()
                        .child(text(label, 11., p.text_3).truncate())
                        .child(
                            text(value, 13.5, p.text)
                                .font_weight(FontWeight::SEMIBOLD)
                                .truncate(),
                        ),
                )
        };
        card(p)
            .flex_none()
            .child(
                row()
                    .h(px(38.))
                    .px(px(16.))
                    .child(title(p, "activity", i18n::tr("工作区概览", "Workspace Overview"), p.primary)),
            )
            .child(
                row()
                    .px(px(14.))
                    .pb(px(12.))
                    .gap(px(10.))
                    .child(stat(
                        "s-hosts",
                        "server",
                        p.tint_blue,
                        i18n::tr("已保存主机", "Saved Hosts"),
                        i18n::count_hosts_short(self.hosts.hosts().len()),
                    ))
                    .child(stat(
                        "s-online",
                        "terminal",
                        p.tint_green,
                        i18n::tr("在线会话", "Active Sessions"),
                        i18n::count_units_short(self.online()),
                    ))
                    .child(stat(
                        "s-groups",
                        "layers",
                        p.tint_purple,
                        i18n::tr("主机分组", "Host Groups"),
                        i18n::count_units_short(self.hosts.groups().len()),
                    ))
                    .child(
                        clickable(
                            p,
                            stat(
                                "s-ai",
                                if self.settings.ai.mode == crate::store::AiMode::Cloud
                                    && self.settings.sync.is_logged_in()
                                {
                                    "cloud"
                                } else {
                                    "bot"
                                },
                                p.tint_orange,
                                i18n::tr("AI 助手", "AI Assistant"),
                                self.ai_home_label(),
                            )
                            .child(icon("chevron-right", 14., p.text_3)),
                        )
                        .on_click(cx.listener(|this, _, window, cx| {
                            this.open_ai_settings(None, window, cx)
                        })),
                    ),
            )
    }
}
