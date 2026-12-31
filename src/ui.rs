//! 图标、主题应用和几个反复用到的小部件。

use crate::theme::{self, ActiveTheme, ON_PRIMARY, Palette, ThemeId};
use gpui::{
    AnyElement, App, AssetSource, BoxShadow, ClickEvent, Div, ElementId, Hsla, Pixels, Result,
    SharedString, Stateful, Window, div, linear_color_stop, linear_gradient, point, prelude::*, px,
    rgb, rgba, svg,
};
use gpui_component::ThemeMode;
use std::borrow::Cow;

/// 命令、路径这些要一个字一个字对得上的，用等宽字体。
pub const MONO: &str = if cfg!(target_os = "macos") {
    "Menlo"
} else if cfg!(target_os = "linux") {
    "DejaVu Sans Mono"
} else {
    "Consolas"
};

gpui_kit_assets::icon_assets!(
    Icons,
    [
        Server, Zap, House, Plus, Search, Folder, FolderOpen, Clock, Upload, Settings, User,
        SquareTerminal, ChevronDown, ChevronRight, Ellipsis, ShieldCheck, Activity, Bot, Lock, X,
        Copy, Eraser, MessageSquare, Maximize, Palette, PanelLeft, Monitor, Cable, Waypoints,
        Terminal, HardDrive, TriangleAlert, KeyRound, Layers, FolderPlus, ChevronUp, RefreshCw,
        CircleCheck, Pencil, CopyPlus, Trash, FolderX, ArrowUp, ArrowDown, ArrowUpDown, RotateCw,
        Download, File, FileText, FileCode, FileArchive, FileImage, FileSymlink, FolderSymlink,
        Files, Cpu, MemoryStick, Network, MonitorOff, MonitorCog, Check, Sparkles, BookOpen,
        Globe, Cloud, CloudUpload, CloudDownload, LogOut, GitMerge, SlidersHorizontal,
        CornerDownLeft, ArrowUpRight, Square, Play, Radio, SendHorizontal, ListChecks, Pause,
        ClipboardPaste, ExternalLink, FingerprintPattern, Archive,
        GitFork, ArrowRight, Eye, EyeOff, ShieldAlert, RotateCcw, Unplug, Route,
        FileLock, ArchiveRestore, Table, FilePlus, Link2, Bookmark, Star, Save, SquarePen, FilePen,
        Columns2, Rows2, LockOpen, GripVertical, Split, Highlighter, ScrollText, Braces, ListFilter,
        CircleDot, Tag, Gauge, Box, Container, Thermometer, Power, Microchip, CircleStop, Ban
    ]
);

/// 切一套主题：同时更新我们自己的色板、SSH 线程用的色板，和组件库里的全部颜色。
pub fn apply_theme(id: ThemeId, cx: &mut App) {
    let p = id.palette();
    theme::set_live(id);
    cx.set_global(ActiveTheme(id));
    let mode = if p.is_dark { ThemeMode::Dark } else { ThemeMode::Light };
    gpui_component::Theme::change(mode, None, cx);
    gpui_component::Theme::update(cx, |theme| {
        let c = |color: u32| Hsla::from(rgb(color));
        theme.colors.background = c(p.control);
        theme.colors.foreground = c(p.text);
        theme.colors.muted = c(p.tile);
        theme.colors.muted_foreground = c(p.text_3);
        theme.colors.border = c(p.line);
        theme.colors.input = c(p.control_line);
        theme.colors.ring = c(p.primary);
        theme.colors.caret = c(p.primary);
        theme.colors.primary = c(p.primary_b);
        theme.colors.primary_hover = c(p.primary_a);
        theme.colors.primary_active = c(p.primary_b);
        theme.colors.primary_foreground = c(ON_PRIMARY);
        theme.colors.accent = c(p.active);
        theme.colors.accent_foreground = c(p.primary);
        theme.colors.popover = c(p.pop);
        theme.colors.popover_foreground = c(p.text);
        theme.colors.list = c(p.pop);
        theme.colors.list_hover = c(p.active);
        theme.colors.list_active = c(p.active);
        theme.colors.list_active_border = c(p.primary);
        theme.colors.list_even = c(p.row_alt);
        theme.colors.secondary = c(p.tile);
        theme.colors.secondary_hover = c(p.active);
        theme.colors.secondary_active = c(p.active_hover);
        theme.colors.secondary_foreground = c(p.text);
        theme.colors.selection = c(p.active_hover);
        theme.colors.switch = c(p.idle);
        theme.colors.switch_thumb = c(ON_PRIMARY);
        theme.colors.slider_bar = c(p.primary);
        theme.colors.slider_thumb = c(ON_PRIMARY);
        theme.colors.scrollbar = Hsla::transparent_black();
        theme.colors.scrollbar_thumb = c(p.control_line);
        theme.colors.scrollbar_thumb_hover = c(p.text_off);
        theme.colors.danger = c(p.danger_fill);
        theme.colors.danger_hover = c(p.danger);
        theme.colors.danger_active = c(p.danger_fill);
        theme.colors.danger_foreground = c(ON_PRIMARY);
        theme.colors.warning = c(p.warn);
        theme.colors.warning_foreground = c(p.warn_text);
        theme.colors.success = c(p.ok);
        theme.colors.success_foreground = c(p.ok_text);
        theme.colors.overlay = rgba(p.overlay).into();
        theme.radius = px(8.);
    });
}

/// 自己画的图 → 挑出来的开源图标 → 组件库自带图标，按这个顺序找。
pub struct Assets;

impl AssetSource for Assets {
    fn load(&self, path: &str) -> Result<Option<Cow<'static, [u8]>>> {
        let own: Option<&'static [u8]> = match path {
            "images/logo.svg" => Some(include_bytes!("../assets/images/logo.svg")),
            "images/banner.svg" => Some(include_bytes!("../assets/images/banner.svg")),
            _ => None,
        };
        if let Some(bytes) = own {
            return Ok(Some(Cow::Borrowed(bytes)));
        }
        match Icons.load(path)? {
            Some(bytes) => Ok(Some(bytes)),
            None => gpui_kit_assets::Assets.load(path),
        }
    }

    fn list(&self, path: &str) -> Result<Vec<SharedString>> {
        let mut all = Icons.list(path)?;
        all.extend(gpui_kit_assets::Assets.list(path)?);
        Ok(all)
    }
}

pub fn icon(name: &str, size: f32, color: u32) -> gpui::Svg {
    svg()
        .flex_none()
        .path(format!("icons/{name}.svg"))
        .size(px(size))
        .text_color(rgb(color))
}

pub fn row() -> Div {
    div().flex().items_center()
}

pub fn col() -> Div {
    div().flex().flex_col()
}

pub fn text(content: impl Into<SharedString>, size: f32, color: u32) -> Div {
    div()
        .text_size(px(size))
        .line_height(px((size * 1.45).round()))
        .text_color(rgb(color))
        .child(content.into())
}

pub fn shadow(color: u32, y: f32, blur: f32) -> Vec<BoxShadow> {
    vec![BoxShadow {
        color: rgba(color).into(),
        offset: point(px(0.), px(y)),
        blur_radius: px(blur),
        spread_radius: px(0.),
        inset: false,
    }]
}

pub fn card(p: &Palette) -> Div {
    col()
        .bg(rgb(p.card))
        .rounded(px(12.))
        .border_1()
        .border_color(rgb(p.card_line))
        .shadow(shadow(p.shadow_card, 2., 10.))
}

pub fn gradient(angle: f32, from: u32, to: u32) -> gpui::Background {
    let stop = |color: u32, at: f32| linear_color_stop(Hsla::from(rgb(color)), at);
    linear_gradient(angle, stop(from, 0.), stop(to, 1.))
}

pub fn badge(p: &Palette, content: impl Into<SharedString>, active: bool) -> Div {
    let (back, front) = if active { (p.active_hover, p.primary) } else { (p.badge, p.text_3) };
    row()
        .justify_center()
        .h(px(20.))
        .min_w(px(20.))
        .px(px(6.))
        .rounded(px(6.))
        .bg(rgb(back))
        .child(text(content, 11.5, front))
}

/// 主题色卡缩略图（偏好设置和顶栏快切共用）。
pub fn swatch(id: ThemeId, width: f32, height: f32) -> Div {
    let t = id.palette();
    let side = (width * 0.29).round();
    let left = side + 4.;
    div()
        .relative()
        .flex_none()
        .w(px(width))
        .h(px(height))
        .rounded(px(5.))
        .overflow_hidden()
        .bg(rgb(t.page))
        .border_1()
        .border_color(rgb(t.control_line))
        .child(div().absolute().left_0().top_0().bottom_0().w(px(side)).bg(rgb(t.active)))
        .child(
            div()
                .absolute()
                .left(px(left))
                .right(px(4.))
                .top(px(4.))
                .h(px((height * 0.16).max(3.).round()))
                .rounded(px(2.))
                .bg(rgb(t.primary_a)),
        )
        .child(
            div()
                .absolute()
                .left(px(left))
                .right(px(4.))
                .top(px((height * 0.44).round()))
                .bottom(px(3.))
                .rounded(px(2.))
                .bg(rgb(t.card))
                .border_1()
                .border_color(rgb(t.card_line)),
        )
}

type Click = Box<dyn Fn(&ClickEvent, &mut Window, &mut App)>;

#[derive(Clone, Copy, PartialEq)]
enum Kind {
    Plain,
    Primary,
    /// 删东西用的红按钮。
    Danger,
}

/// 按钮。没给点击动作就是灰的、点不动。
pub struct Button {
    id: ElementId,
    label: SharedString,
    icon: Option<&'static str>,
    kind: Kind,
    height: Pixels,
    small: bool,
    click: Option<Click>,
}

pub fn button(id: impl Into<ElementId>, label: impl Into<SharedString>) -> Button {
    Button {
        id: id.into(),
        label: label.into(),
        icon: None,
        kind: Kind::Plain,
        height: px(36.),
        small: false,
        click: None,
    }
}

impl Button {
    pub fn icon(mut self, name: &'static str) -> Self {
        self.icon = Some(name);
        self
    }
    pub fn primary(mut self) -> Self {
        self.kind = Kind::Primary;
        self
    }
    pub fn danger(mut self) -> Self {
        self.kind = Kind::Danger;
        self
    }
    pub fn height(mut self, height: f32) -> Self {
        self.height = px(height);
        self
    }
    /// 放在列表下面的小号按钮。
    pub fn small(mut self) -> Self {
        self.height = px(28.);
        self.small = true;
        self
    }
    pub fn on_click(mut self, f: impl Fn(&ClickEvent, &mut Window, &mut App) + 'static) -> Self {
        self.click = Some(Box::new(f));
        self
    }

    pub fn build(self, p: &Palette) -> Stateful<Div> {
        let enabled = self.click.is_some();
        let kind = if enabled { self.kind } else { Kind::Plain };
        let front = match kind {
            _ if !enabled => p.text_off,
            Kind::Plain => p.text,
            Kind::Primary | Kind::Danger => ON_PRIMARY,
        };
        row()
            .id(self.id)
            .flex_none()
            .justify_center()
            .gap(px(if self.small { 6. } else { 8. }))
            .h(self.height)
            .px(px(if self.small { 12. } else { 16. }))
            .rounded(px(if self.small { 7. } else { 8. }))
            .map(|this| match kind {
                Kind::Primary => this
                    .bg(gradient(90., p.primary_a, p.primary_b))
                    .shadow(shadow(p.shadow_primary, 3., 8.)),
                Kind::Danger => this.bg(rgb(p.danger_fill)),
                Kind::Plain => this.bg(rgb(p.control)).border_1().border_color(rgb(p.control_line)),
            })
            .when_some(self.icon, |this, name| this.child(icon(name, 16., front)))
            .child(
                text(self.label, if self.small { 12.5 } else { 13. }, front)
                    .font_weight(gpui::FontWeight::MEDIUM),
            )
            .map(|this| match self.click {
                Some(click) => this
                    .cursor_pointer()
                    .hover(|style| style.opacity(0.88))
                    .active(|style| style.opacity(0.75))
                    .on_click(click),
                None => this.cursor_not_allowed(),
            })
    }
}

/// 只有图标的小按钮。
pub fn icon_button(p: &Palette, id: impl Into<ElementId>, name: &str, size: f32) -> Stateful<Div> {
    icon_button_in(p, id, name, size, false)
}

/// 同上；on 表示它管的东西正开着，高亮。
pub fn icon_button_in(
    p: &Palette,
    id: impl Into<ElementId>,
    name: &str,
    size: f32,
    on: bool,
) -> Stateful<Div> {
    row()
        .id(id.into())
        .flex_none()
        .justify_center()
        .size(px(28.))
        .rounded(px(7.))
        .when(on, |this| this.bg(rgb(p.active)))
        .child(icon(name, size, if on { p.primary } else { p.text_2 }))
}

pub fn clickable(p: &Palette, this: Stateful<Div>) -> Stateful<Div> {
    let active = p.active;
    this.cursor_pointer().hover(move |style| style.bg(rgb(active)))
}

/// 盖住整个窗口的弹层，里面放一个对话框。
pub fn overlay(p: &Palette, content: impl IntoElement) -> AnyElement {
    div()
        .absolute()
        .inset_0()
        .occlude()
        .flex()
        .items_center()
        .justify_center()
        .bg(rgba(p.overlay))
        .child(content)
        .into_any_element()
}

pub fn dialog(p: &Palette, width: f32) -> Div {
    col()
        .w(px(width))
        .overflow_hidden()
        .bg(rgb(p.card))
        .rounded(px(12.))
        .border_1()
        .border_color(rgb(p.card_line))
        .shadow(shadow(p.shadow_dialog, 16., 48.))
}
