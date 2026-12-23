//! 颜色、图标和几个反复用到的小部件。现在只有一套浅色主题。

use gpui::{
    AnyElement, App, AssetSource, BoxShadow, ClickEvent, Div, ElementId, Hsla, Pixels, Result,
    SharedString, Stateful, Window, div, linear_color_stop, linear_gradient, point, prelude::*, px,
    rgb, rgba, svg,
};
use std::borrow::Cow;

pub const TEXT: u32 = 0x1b2540;
pub const TEXT_2: u32 = 0x4a5a7a;
pub const TEXT_3: u32 = 0x5a6882;
pub const PRIMARY: u32 = 0x1858e4;
pub const LINE: u32 = 0xdfe7f5;
pub const PAGE: u32 = 0xf7f9ff;
pub const SIDE: u32 = 0xf9fbff;
pub const TILE: u32 = 0xf2f6ff;
pub const ACTIVE: u32 = 0xe4eeff;
pub const GREEN: u32 = 0x12a873;
/// 绿色的字。圆点和图标用上面那个亮一点的。
pub const GREEN_TEXT: u32 = 0x107b57;
pub const RED: u32 = 0xc92a42;
/// 提醒用的黄色：条子，和上面的字。
pub const WARN: u32 = 0xe0a020;
pub const WARN_TEXT: u32 = 0x8a5b00;

/// 监控的曲线、格子线和磁盘条的底。
pub const CHART_CPU: u32 = 0x2f74f6;
pub const CHART_MEMORY: u32 = 0x12a873;
pub const CHART_IN: u32 = 0x7a54ea;
pub const CHART_OUT: u32 = 0xd9760b;
pub const CHART_GRID: u32 = 0xe8eef8;
pub const CHART_TRACK: u32 = 0xdfeaff;

/// 命令、路径这些要一个字一个字对得上的，用等宽字体。
pub const MONO: &str = if cfg!(target_os = "macos") { "Menlo" } else { "Consolas" };

gpui_kit_assets::icon_assets!(
    Icons,
    [
        Server, Zap, House, Plus, Search, Folder, FolderOpen, Clock, Upload, Settings, User,
        SquareTerminal, ChevronDown, ChevronRight, Ellipsis, ShieldCheck, Activity, Bot, Lock, X,
        Copy, Eraser, MessageSquare, Maximize, Palette, PanelLeft, Monitor, Cable, Waypoints,
        Terminal, HardDrive, TriangleAlert, KeyRound, Layers, FolderPlus, ChevronUp, RefreshCw,
        CircleCheck, Pencil, CopyPlus, Trash, FolderX, ArrowUp, ArrowDown, ArrowUpDown, RotateCw,
        Download, File, FileText, FileCode, FileArchive, FileImage, FileSymlink, FolderSymlink,
        Files, Cpu, MemoryStick, Network, MonitorOff
    ]
);

/// 组件库里的输入框、下拉框、勾选框也用我们的颜色。
pub fn paint_library(cx: &mut App) {
    gpui_component::Theme::update(cx, |theme| {
        let c = |color: u32| Hsla::from(rgb(color));
        theme.colors.primary = c(PRIMARY);
        theme.colors.primary_hover = c(0x144bc4);
        theme.colors.primary_active = c(0x144bc4);
        theme.colors.ring = c(PRIMARY);
        theme.colors.caret = c(PRIMARY);
        theme.colors.foreground = c(TEXT);
        theme.colors.muted_foreground = c(TEXT_3);
        theme.colors.border = c(LINE);
        theme.colors.input = c(0xd5dff0);
        theme.colors.accent = c(ACTIVE);
        theme.colors.accent_foreground = c(PRIMARY);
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

pub fn card() -> Div {
    col()
        .bg(rgb(0xffffff))
        .rounded(px(12.))
        .border_1()
        .border_color(rgb(0xe9eff9))
        .shadow(shadow(0x2b51960d, 2., 10.))
}

pub fn gradient(angle: f32, from: u32, to: u32) -> gpui::Background {
    let stop = |color: u32, at: f32| linear_color_stop(Hsla::from(rgb(color)), at);
    linear_gradient(angle, stop(from, 0.), stop(to, 1.))
}

pub fn badge(content: impl Into<SharedString>, active: bool) -> Div {
    let (back, front) = if active { (0xd3e3ff, PRIMARY) } else { (0xedf2fb, TEXT_3) };
    row()
        .justify_center()
        .h(px(20.))
        .min_w(px(20.))
        .px(px(6.))
        .rounded(px(6.))
        .bg(rgb(back))
        .child(text(content, 11.5, front))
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

    pub fn build(self) -> Stateful<Div> {
        let enabled = self.click.is_some();
        let kind = if enabled { self.kind } else { Kind::Plain };
        let front = match kind {
            _ if !enabled => 0x8592a8,
            Kind::Plain => TEXT,
            Kind::Primary | Kind::Danger => 0xffffff,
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
                    .bg(gradient(90., 0x2b6df2, 0x1c55f0))
                    .shadow(shadow(0x1c55f040, 3., 8.)),
                Kind::Danger => this.bg(rgb(RED)),
                Kind::Plain => this.bg(rgb(0xffffff)).border_1().border_color(rgb(0xd9e3f3)),
            })
            .when_some(self.icon, |this, name| this.child(icon(name, 16., front)))
            .child(text(self.label, if self.small { 12.5 } else { 13. }, front).font_weight(gpui::FontWeight::MEDIUM))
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
pub fn icon_button(id: impl Into<ElementId>, name: &str, size: f32) -> Stateful<Div> {
    icon_button_in(id, name, size, false)
}

/// 同上；on 表示它管的东西正开着，变蓝。
pub fn icon_button_in(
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
        .when(on, |this| this.bg(rgb(ACTIVE)))
        .child(icon(name, size, if on { PRIMARY } else { TEXT_2 }))
}

pub fn clickable(this: Stateful<Div>) -> Stateful<Div> {
    this.cursor_pointer().hover(|style| style.bg(rgb(ACTIVE)))
}

/// 盖住整个窗口的弹层，里面放一个白色对话框。
pub fn overlay(content: impl IntoElement) -> AnyElement {
    div()
        .absolute()
        .inset_0()
        .occlude()
        .flex()
        .items_center()
        .justify_center()
        .bg(rgba(0x3a4a6a66))
        .child(content)
        .into_any_element()
}

pub fn dialog(width: f32) -> Div {
    col()
        .w(px(width))
        .overflow_hidden()
        .bg(rgb(0xffffff))
        .rounded(px(12.))
        .shadow(shadow(0x14274d47, 16., 48.))
}
