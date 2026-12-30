//! 终端画面：画字、画光标、接输入法和键盘鼠标。

use crate::{
    ssh::Command,
    term::{self, Shared, TermSize},
    term_assist,
    theme,
};
use alacritty_terminal::{
    grid::Scroll,
    grid::Dimensions as _,
    index::{Column, Line, Point as Cell, Side},
    selection::{Selection, SelectionType},
    term::{
        TermMode,
        cell::Flags,
        search::{Match, RegexSearch},
    },
    vte::ansi::{CursorShape, NamedColor, Rgb},
};
use gpui::{
    Action, App, Bounds, ClipboardItem, Context, ElementInputHandler, Entity, EntityInputHandler,
    FocusHandle, Focusable, Font, FontFallbacks, FontFeatures, FontStyle, FontWeight, Global, Hsla,
    KeyBinding, KeyDownEvent, KeyUpEvent, MouseButton, MouseDownEvent, MouseMoveEvent, MouseUpEvent, Pixels,
    Point, ScrollEvent, ShapedLine, StrikethroughStyle, Task, TextAlign, TextRun,
    UTF16Selection, UnderlineStyle, Window, actions, canvas, div, fill, outline, point,
    prelude::*, px, rgb, size,
};
use std::{ops::Range, sync::Arc, time::Duration};
use tokio::sync::mpsc::UnboundedSender;
use unicode_width::UnicodeWidthStr as _;

pub const CONTEXT: &str = "Terminal";

/// 所有终端共用的字号。
#[derive(Clone, Copy, PartialEq)]
pub struct FontSize(pub u8);

impl Global for FontSize {}

impl Default for FontSize {
    fn default() -> Self {
        Self(14)
    }
}

impl FontSize {
    pub fn clamped(size: u8) -> Self {
        Self(size.clamp(10, 28))
    }

    fn text(self) -> Pixels {
        px(self.0 as f32)
    }

    fn line(self) -> Pixels {
        px((self.0 as f32 * 1.5).round())
    }
}

actions!(terminal, [Copy, Paste, SelectAll]);

/// 这几个键在外层有别的用途（切换焦点、复制），在终端里要原样发给服务器。
#[derive(Clone, PartialEq, Debug, Action)]
#[action(namespace = terminal, no_json)]
struct SendBytes(&'static str);

pub fn init(cx: &mut App) {
    cx.set_global(FontSize::default());
    let here = Some(CONTEXT);
    cx.bind_keys([
        KeyBinding::new("tab", SendBytes("\t"), here),
        KeyBinding::new("shift-tab", SendBytes("\x1b[Z"), here),
    ]);
    #[cfg(target_os = "macos")]
    cx.bind_keys([
        KeyBinding::new("cmd-c", Copy, here),
        KeyBinding::new("cmd-v", Paste, here),
        KeyBinding::new("cmd-a", SelectAll, here),
    ]);
    #[cfg(not(target_os = "macos"))]
    cx.bind_keys([
        KeyBinding::new("ctrl-c", SendBytes("\x03"), here),
        KeyBinding::new("ctrl-shift-c", Copy, here),
        KeyBinding::new("ctrl-shift-v", Paste, here),
        KeyBinding::new("ctrl-shift-a", SelectAll, here),
    ]);
}

fn font(bold: bool, italic: bool) -> Font {
    #[cfg(target_os = "macos")]
    let (family, fallbacks): (&str, &[&str]) = ("Menlo", &["PingFang SC"]);
    #[cfg(target_os = "linux")]
    let (family, fallbacks): (&str, &[&str]) = (
        "Noto Sans Mono",
        &[
            "DejaVu Sans Mono",
            "Liberation Mono",
            "Ubuntu Mono",
            "Noto Sans Mono CJK SC",
            "Noto Sans CJK SC",
            "Source Han Sans SC",
            "WenQuanYi Micro Hei Mono",
        ],
    );
    #[cfg(not(any(target_os = "macos", target_os = "linux")))]
    let (family, fallbacks): (&str, &[&str]) = ("Consolas", &["Microsoft YaHei"]);
    Font {
        family: family.into(),
        features: FontFeatures::disable_ligatures(),
        fallbacks: Some(FontFallbacks::from_fonts(
            fallbacks.iter().map(|s| (*s).into()).collect(),
        )),
        weight: if bold { FontWeight::BOLD } else { FontWeight::NORMAL },
        style: if italic { FontStyle::Italic } else { FontStyle::Normal },
    }
}

fn hsla(c: Rgb) -> Hsla {
    rgb((c.r as u32) << 16 | (c.g as u32) << 8 | c.b as u32).into()
}

/// 输入法正在拼、还没上屏的字。
struct Composing {
    text: String,
    /// 输入法内部的光标，按 UTF-16 计。
    selected: Range<usize>,
}

/// 上一次画完时的位置，给输入法和鼠标换算坐标用。
#[derive(Clone, Copy)]
struct Layout {
    origin: Point<Pixels>,
    cell: gpui::Size<Pixels>,
    size: TermSize,
    /// 光标在第几列、第几行（从屏幕左上角数）。
    cursor: (usize, usize),
}

/// 正在找的词。
struct Find {
    regex: RegexSearch,
    matches: Vec<Match>,
    current: usize,
    /// 找的时候内容是第几版，对不上就说明结果过时了。
    revision: usize,
    refresh: Option<Task<()>>,
}

pub struct TerminalView {
    find: Option<Find>,
    focus: FocusHandle,
    shared: Arc<Shared>,
    commands: UnboundedSender<Command>,
    /// 回车正按着，而且是在终端里按下去的。
    enter_down: bool,
    composing: Option<Composing>,
    /// 单窗格日志高亮覆盖（`None` 跟随全局偏好 `term_assist::highlight_enabled()`）。
    highlight_override: Option<bool>,
    #[cfg(feature = "selftest")]
    pub frames: usize,
    layout: Layout,
    scroll_rest: f32,
}

/// 一帧要画的东西。先在锁里抄出来，放了锁再画。
struct Frame {
    backgrounds: Vec<(Bounds<Pixels>, Hsla)>,
    texts: Vec<(Point<Pixels>, ShapedLine)>,
    ghost_text: Option<(Point<Pixels>, ShapedLine)>,
    cursor: Option<(Bounds<Pixels>, CursorShape)>,
    cursor_text: Option<(Point<Pixels>, ShapedLine)>,
    composing: Option<(Bounds<Pixels>, ShapedLine)>,
    cursor_color: u32,
    composing_bg: u32,
}

#[derive(Clone, Copy, PartialEq)]
struct Look {
    color: Rgb,
    bold: bool,
    italic: bool,
    underline: bool,
    strike: bool,
}

/// 一段样子相同、每个字占一格的文字，可以一次画完。
struct Run {
    row: usize,
    col: usize,
    cells: usize,
    text: String,
    look: Look,
}

/// 用户拖拽/点击改变了终端里的选中文本时发出，让依赖选区摘要的界面按需刷新。
pub struct SelectionChanged;

impl gpui::EventEmitter<SelectionChanged> for TerminalView {}

/// 终端内点击鼠标右键请求弹出快捷菜单（保留现有选区不清空）。
#[derive(Clone, Debug)]
pub struct ContextMenuRequested {
    pub position: Point<Pixels>,
    pub url: Option<String>,
}

impl gpui::EventEmitter<ContextMenuRequested> for TerminalView {}

/// 用户在当前终端主动敲击或粘贴的输入，供“同步键盘”按各目标终端自身的 TermMode 独立编码分发。
#[derive(Clone, Debug)]
pub enum UserInput {
    Key(gpui::Keystroke),
    Text(String),
    Paste(String),
    Raw(&'static [u8]),
}

impl gpui::EventEmitter<UserInput> for TerminalView {}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SyncOutcome {
    Applied,
    SkippedFullscreen,
    SkippedMultilinePaste,
}

/// 按目标终端自身的 TermMode 编码整行群发命令（内部兜底清洗）；execute 为 true 时把回车放在括号粘贴结束符之外。
pub(crate) fn encode_batch_bytes(clean_line: &str, mode: TermMode, execute: bool) -> Vec<u8> {
    let safe = crate::ai::sanitize_terminal_line(clean_line);
    if safe.is_empty() {
        return Vec::new();
    }
    let mut bytes = term::encode_paste(&safe, mode);
    if execute {
        bytes.push(b'\r');
    }
    bytes
}

impl TerminalView {
    pub fn new(shared: Arc<Shared>, commands: UnboundedSender<Command>, cx: &mut Context<Self>) -> Self {
        let size = shared.size();
        Self {
            find: None,
            focus: cx.focus_handle(),
            shared,
            commands,
            enter_down: false,
            composing: None,
            highlight_override: None,
            #[cfg(feature = "selftest")]
            frames: 0,
            layout: Layout {
                origin: Point::default(),
                cell: gpui::size(px(8.), px(21.)),
                size,
                cursor: (0, 0),
            },
            scroll_rest: 0.,
        }
    }

    pub fn size(&self) -> TermSize {
        self.layout.size
    }

    pub fn is_highlight_active(&self) -> bool {
        self.highlight_override
            .unwrap_or_else(term_assist::highlight_enabled)
    }

    pub fn toggle_highlight(&mut self, cx: &mut Context<Self>) -> bool {
        let next = !self.is_highlight_active();
        self.highlight_override = Some(next);
        cx.notify();
        next
    }

    pub fn shared_handle(&self) -> &Arc<Shared> {
        &self.shared
    }

    pub fn rebind_commands(&mut self, commands: UnboundedSender<Command>) {
        self.commands = commands;
    }

    #[cfg(feature = "selftest")]
    pub fn shared(&self) -> &Arc<Shared> {
        &self.shared
    }

    #[cfg(all(feature = "selftest", target_os = "macos"))]
    pub fn cell_width(&self) -> f32 {
        self.layout.cell.width.into()
    }

    #[cfg(all(feature = "selftest", target_os = "windows"))]
    pub fn composing(&self) -> bool {
        self.composing.is_some()
    }

    /// 光标那一格的左上角。拼字的时候，就是这个词开始的地方。
    #[cfg(all(feature = "selftest", target_os = "windows"))]
    pub fn caret(&self) -> Point<Pixels> {
        let Layout { origin, cell, .. } = self.layout;
        let (col, row) = self.cursor_cell();
        origin + point(cell.width * col as f32, cell.height * row as f32)
    }

    /// 光标现在在第几列、第几行。直接问终端，不用上一次画出来的位置：
    /// 窗口被挡住或电脑很忙时画面会落后，输入法的候选框就会摆错地方。
    /// 程序把光标藏起来时，用最后一次显示的位置。
    fn cursor_cell(&self) -> (usize, usize) {
        let term = self.shared.term.lock();
        if !term.mode().contains(TermMode::SHOW_CURSOR) {
            return self.layout.cursor;
        }
        let at = term.grid().cursor.point;
        let row = at.line.0.max(0) as usize + term.grid().display_offset();
        (at.column.0, row.min(self.layout.size.rows - 1))
    }

    fn mode(&self) -> TermMode {
        *self.shared.term.lock().mode()
    }

    fn send(&self, bytes: Vec<u8>) {
        let _ = self.commands.send(Command::Input(bytes));
    }

    /// 用户主动输入：回到最底下，取消选中。
    fn type_bytes(&mut self, bytes: Vec<u8>, cx: &mut Context<Self>) {
        let had_selection;
        {
            let mut term = self.shared.term.lock();
            term.scroll_display(Scroll::Bottom);
            had_selection = term.selection.take().is_some();
        }
        if had_selection {
            cx.emit(SelectionChanged);
        }
        self.send(bytes);
        cx.notify();
    }

    pub fn clear(&mut self, cx: &mut Context<Self>) {
        if self.shared.has_active_transfer() {
            return;
        }
        // Ctrl+L：让服务器那边的程序自己重画。
        self.type_bytes(vec![0x0c], cx);
        cx.emit(UserInput::Raw(&[0x0c]));
    }

    pub fn is_fullscreen_or_mouse(&self) -> bool {
        let mode = self.mode();
        mode.contains(TermMode::ALT_SCREEN) || mode.intersects(TermMode::MOUSE_MODE)
    }

    pub fn is_busy_for_inject(&self) -> bool {
        self.is_fullscreen_or_mouse() || self.shared.has_active_transfer()
    }

    /// 填一条快捷命令或 AI 建议命令，绝不替用户运行（剥除换行、控制与 BiDi 伪装字符）。
    /// 返回填了没有：vim、top 等全屏/鼠标接管程序或内联传文件期间安全拦截。
    pub fn fill_shortcut(&mut self, line: &str, cx: &mut Context<Self>) -> bool {
        // 可能是在菜单里按回车选的，手还没松开。
        self.enter_down = false;
        let free = !self.is_busy_for_inject();
        if free {
            let safe = crate::ai::sanitize_terminal_line(line);
            if !safe.is_empty() {
                self.fill_command(&safe, cx);
            }
        }
        free
    }

    /// 把“同步键盘”收到的输入按当前目标终端自己的 TermMode 独立编码并发送。
    /// 目标处于全屏/鼠标模式，或未开启括号粘贴却收到多行同步粘贴时，安全跳过并返回原因。
    pub fn apply_synced_input(&mut self, input: &UserInput, cx: &mut Context<Self>) -> SyncOutcome {
        if self.is_busy_for_inject() {
            return SyncOutcome::SkippedFullscreen;
        }
        self.enter_down = false;
        match input {
            UserInput::Key(ks) => {
                if let Some(bytes) = term::encode_key(ks, self.mode()) {
                    self.type_bytes(bytes, cx);
                }
            }
            UserInput::Text(text) => {
                let safe = term::sanitize_synced_text(text);
                if !safe.is_empty() {
                    self.type_bytes(safe.into_bytes(), cx);
                }
            }
            UserInput::Paste(text) => {
                if text.contains(['\n', '\r']) && !self.mode().contains(TermMode::BRACKETED_PASTE) {
                    return SyncOutcome::SkippedMultilinePaste;
                }
                self.fill_command(text, cx);
            }
            UserInput::Raw(bytes) => {
                self.type_bytes(bytes.to_vec(), cx);
            }
        }
        SyncOutcome::Applied
    }

    /// 群发一条单行命令（内部再次兜底清洗）；execute 为 true 时自动追加回车执行。
    /// 若目标处于全屏/鼠标模式则跳过并返回 false。
    pub fn run_batch_line(
        &mut self,
        clean_line: &str,
        execute: bool,
        cx: &mut Context<Self>,
    ) -> bool {
        let bytes = encode_batch_bytes(clean_line, self.mode(), execute);
        if bytes.is_empty() {
            return true;
        }
        if self.is_busy_for_inject() {
            return false;
        }
        self.enter_down = false;
        self.type_bytes(bytes, cx);
        true
    }

    /// 粘贴，不替用户按回车。
    pub fn fill_command(&mut self, text: &str, cx: &mut Context<Self>) {
        let bytes = term::encode_paste(text, self.mode());
        self.type_bytes(bytes, cx);
    }

    fn user_paste(&mut self, text: &str, cx: &mut Context<Self>) {
        self.fill_command(text, cx);
        cx.emit(UserInput::Paste(text.to_string()));
    }

    /// 读取当前终端里用户手动选中的文本（不读整屏、不动剪贴板）。
    pub fn selected_text(&self) -> Option<String> {
        let text = self.shared.term.lock().selection_to_string()?;
        let trimmed = text.trim();
        (!trimmed.is_empty()).then(|| trimmed.to_string())
    }

    pub fn has_selection(&self) -> bool {
        self.shared
            .term
            .lock()
            .selection_to_string()
            .is_some_and(|s| !s.is_empty())
    }

    pub fn select_all(&mut self, cx: &mut Context<Self>) {
        {
            let mut term = self.shared.term.lock();
            let top = term.topmost_line();
            let bottom = term.bottommost_line();
            let last_col = term.last_column();
            let mut sel = Selection::new(SelectionType::Lines, Cell::new(top, Column(0)), Side::Left);
            sel.update(Cell::new(bottom, last_col), Side::Right);
            term.selection = Some(sel);
        }
        if term::copy_on_select_enabled() {
            self.copy_selection(cx);
        }
        cx.emit(SelectionChanged);
        cx.notify();
    }

    pub fn copy_selection(&mut self, cx: &mut Context<Self>) -> bool {
        let text = self.shared.term.lock().selection_to_string();
        match text {
            Some(text) if !text.is_empty() => {
                cx.write_to_clipboard(ClipboardItem::new_string(text));
                true
            }
            _ => false,
        }
    }

    pub fn paste_from_clipboard(&mut self, cx: &mut Context<Self>) {
        self.paste_clipboard(cx);
    }

    fn paste_clipboard(&mut self, cx: &mut Context<Self>) {
        if self.shared.has_active_transfer() {
            return;
        }
        if let Some(text) = cx.read_from_clipboard().and_then(|item| item.text()) {
            self.user_paste(&text, cx);
        }
    }

    fn url_at_position(&self, position: Point<Pixels>) -> Option<String> {
        let term = self.shared.term.lock();
        let (cell, _) = self.cell_at(position, term.grid().display_offset());
        term::url_at_point(&term, cell)
    }

    #[cfg(feature = "selftest")]
    pub fn debug_url_at_position(&self, position: Point<Pixels>) -> Option<String> {
        self.url_at_position(position)
    }

    #[cfg(feature = "selftest")]
    pub fn debug_point_for_cell(&self, col: usize, row: usize) -> Point<Pixels> {
        let Layout { origin, cell, .. } = self.layout;
        origin + point(cell.width * col as f32 + cell.width * 0.5, cell.height * row as f32 + cell.height * 0.5)
    }

    /// 换一个词找，先跳到离屏幕底部最近的那个。空着就是不找了。
    pub fn find(&mut self, query: &str, cx: &mut Context<Self>) {
        self.find = term::searcher(query).map(|regex| Find {
            regex,
            matches: Vec::new(),
            current: usize::MAX,
            revision: 0,
            refresh: None,
        });
        self.search();
        self.reveal();
        cx.notify();
    }

    /// 下一个（往下）或上一个（往上），到头了绕回去。
    pub fn find_step(&mut self, down: bool, cx: &mut Context<Self>) {
        self.search();
        if let Some(find) = &mut self.find
            && let count @ 1.. = find.matches.len()
        {
            find.current = (find.current + if down { 1 } else { count - 1 }) % count;
        }
        self.reveal();
        cx.notify();
    }

    /// 第几个、一共几个。没找到是 (0, 0)。
    pub fn found(&self) -> (usize, usize) {
        let count = self.find.as_ref().map_or(0, |find| find.matches.len());
        let current = self.find.as_ref().map_or(0, |find| find.current);
        (if count == 0 { 0 } else { current + 1 }, count)
    }

    /// 内容变过才重新找一遍，包括已经滚出屏幕的历史。
    fn search(&mut self) {
        let Some(find) = &mut self.find else {
            return;
        };
        let term = self.shared.term.lock();
        let revision = self.shared.revision();
        if find.current == usize::MAX || find.revision != revision {
            let (top, bottom) = (term.topmost_line(), term.bottommost_line());
            find.matches = term::find(&term, &mut find.regex, top, bottom);
            find.current = find.current.min(find.matches.len().saturating_sub(1));
            find.revision = revision;
        }
        find.refresh = None;
    }

    fn reveal(&self) {
        if let Some(find) = &self.find
            && let Some(at) = find.matches.get(find.current)
        {
            self.shared.term.lock().scroll_to_point(*at.start());
        }
    }

    fn key_down(&mut self, event: &KeyDownEvent, _: &mut Window, cx: &mut Context<Self>) {
        // 内联文件传输进行中：屏蔽普通按键防污染协议流，仅放行 Esc / Ctrl+C 取消传输。
        if self.shared.has_active_transfer() {
            let is_cancel = event.keystroke.key == "escape"
                || (event.keystroke.modifiers.control && event.keystroke.key == "c");
            if is_cancel {
                self.shared.cancel_active_transfer();
            }
            cx.stop_propagation();
            cx.notify();
            return;
        }
        // 正在拼字时，回车、退格、方向键都归输入法管。
        if self.composing.is_some() {
            return;
        }
        if event.keystroke.key == "enter" {
            // 在菜单、弹窗里按下的回车，按住不放会一直传到这里来，不能算数，
            // 不然刚填好的命令就自己跑起来了。松开重新按的才算。
            if event.is_held && !self.enter_down {
                cx.stop_propagation();
                return;
            }
            self.enter_down = true;
            if term_assist::ghost_text_enabled() && !self.is_fullscreen_or_mouse() {
                let echoed = {
                    let term = self.shared.term.lock();
                    term_assist::extract_echoed_command_for_history(&term)
                };
                if let Some(cmd) = echoed {
                    term_assist::record_echoed_command(&cmd);
                }
                self.shared.set_ghost_active(false);
            }
        }
        // 行内灰色历史补全采纳键：仅行尾命中建议时拦截 → / End（整条）与 Alt+→（下一词），绝不触碰 Tab。
        if term_assist::ghost_text_enabled() && !self.is_fullscreen_or_mouse() {
            let m = event.keystroke.modifiers;
            let plain = !m.control && !m.alt && !m.shift && !m.platform;
            let alt_only = m.alt && !m.control && !m.shift && !m.platform;
            let accept_full = plain && matches!(event.keystroke.key.as_str(), "right" | "end");
            let accept_word = alt_only && event.keystroke.key == "right";
            if accept_full || accept_word {
                let suffix = {
                    let term = self.shared.term.lock();
                    term_assist::compute_ghost_suffix(&term)
                };
                if let Some(suffix) = suffix {
                    let part = if accept_word {
                        term_assist::next_word_prefix(&suffix)
                    } else {
                        suffix.as_str()
                    };
                    let clean = crate::ai::sanitize_terminal_line(part);
                    // Preserve single leading space when the accepted suffix starts with space.
                    let to_insert = if part.starts_with(' ') && !clean.is_empty() && !clean.starts_with(' ') {
                        format!(" {clean}")
                    } else {
                        clean
                    };
                    if !to_insert.is_empty() {
                        // 不广播 Ghost Text 补全后缀给同步键盘其他窗格（各窗格前缀可能不同）。
                        self.fill_command(&to_insert, cx);
                    }
                    cx.stop_propagation();
                    return;
                }
            }
        }
        if let Some(bytes) = term::encode_key(&event.keystroke, self.mode()) {
            self.type_bytes(bytes, cx);
            cx.emit(UserInput::Key(event.keystroke.clone()));
            cx.stop_propagation();
        }
    }

    fn key_up(&mut self, event: &KeyUpEvent, _: &mut Window, _: &mut Context<Self>) {
        if event.keystroke.key == "enter" {
            self.enter_down = false;
        }
    }

    fn cell_at(&self, position: Point<Pixels>, display_offset: usize) -> (Cell, Side) {
        let Layout { origin, cell, size, .. } = self.layout;
        let x = ((position.x - origin.x) / cell.width).max(0.);
        let y = ((position.y - origin.y) / cell.height).max(0.);
        let col = (x as usize).min(size.cols - 1);
        let row = (y as usize).min(size.rows - 1);
        let side = if x - col as f32 > 0.5 { Side::Right } else { Side::Left };
        (Cell::new(Line(row as i32 - display_offset as i32), Column(col)), side)
    }

    fn mouse_down(&mut self, event: &MouseDownEvent, window: &mut Window, cx: &mut Context<Self>) {
        window.focus(&self.focus, cx);
        cx.notify();
        let open_mod = if cfg!(target_os = "macos") {
            event.modifiers.platform
        } else {
            event.modifiers.control
        };
        if event.click_count == 1 && open_mod && term::click_open_url_enabled() {
            if let Some(url) = self.url_at_position(event.position) {
                let _ = term::open_external_url(&url, cx);
                cx.stop_propagation();
                return;
            }
        }
        let shared = self.shared.clone();
        let mut term = shared.term.lock();
        let (cell, side) = self.cell_at(event.position, term.grid().display_offset());
        let kind = match event.click_count {
            2 => SelectionType::Semantic,
            3 => SelectionType::Lines,
            _ => SelectionType::Simple,
        };
        term.selection = Some(Selection::new(kind, cell, side));
        cx.notify();
    }

    fn right_mouse_down(&mut self, event: &MouseDownEvent, window: &mut Window, cx: &mut Context<Self>) {
        window.focus(&self.focus, cx);
        let url = self.url_at_position(event.position);
        cx.stop_propagation();
        cx.emit(ContextMenuRequested {
            position: event.position,
            url,
        });
    }

    fn mouse_move(&mut self, event: &MouseMoveEvent, _: &mut Window, cx: &mut Context<Self>) {
        if event.pressed_button != Some(MouseButton::Left) {
            return;
        }
        let shared = self.shared.clone();
        let mut term = shared.term.lock();
        let (cell, side) = self.cell_at(event.position, term.grid().display_offset());
        if let Some(selection) = term.selection.as_mut() {
            selection.update(cell, side);
            cx.notify();
        }
    }

    fn mouse_up(&mut self, _: &MouseUpEvent, _: &mut Window, cx: &mut Context<Self>) {
        let selected = {
            let mut term = self.shared.term.lock();
            if term.selection.as_ref().is_some_and(Selection::is_empty) {
                term.selection = None;
                None
            } else if term::copy_on_select_enabled() {
                term.selection_to_string().filter(|s| !s.is_empty())
            } else {
                None
            }
        };
        if let Some(text) = selected {
            cx.write_to_clipboard(ClipboardItem::new_string(text));
        }
        cx.emit(SelectionChanged);
        cx.notify();
    }

    fn scroll(&mut self, event: &ScrollEvent, _: &mut Window, cx: &mut Context<Self>) {
        let height = self.layout.cell.height;
        self.scroll_rest += event.delta.pixel_delta(height).y / height;
        let lines = self.scroll_rest.trunc();
        self.scroll_rest -= lines;
        let lines = lines as i32;
        if lines == 0 {
            return;
        }
        let mode = self.mode();
        let times = lines.unsigned_abs() as usize;
        if mode.contains(TermMode::SGR_MOUSE) && mode.intersects(TermMode::MOUSE_MODE) {
            if self.shared.has_active_transfer() {
                return;
            }
            let (cell, _) = self.cell_at(event.position, 0);
            let button = if lines > 0 { 64 } else { 65 };
            let report = format!("\x1b[<{button};{};{}M", cell.column.0 + 1, cell.line.0 + 1);
            self.send(report.repeat(times).into_bytes());
        } else if mode.contains(TermMode::ALT_SCREEN | TermMode::ALTERNATE_SCROLL) {
            if self.shared.has_active_transfer() {
                return;
            }
            let arrow = match (lines > 0, mode.contains(TermMode::APP_CURSOR)) {
                (true, true) => "\x1bOA",
                (true, false) => "\x1b[A",
                (false, true) => "\x1bOB",
                (false, false) => "\x1b[B",
            };
            self.send(arrow.repeat(times).into_bytes());
        } else {
            self.shared.term.lock().scroll_display(Scroll::Delta(lines));
            cx.notify();
        }
    }

    /// 量出能放几行几列，有变化就通知服务器；再把这一帧要画的抄出来。
    fn prepare(
        &mut self,
        bounds: Bounds<Pixels>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Frame {
        let font_size = cx.global::<FontSize>().text();
        let line_height = cx.global::<FontSize>().line();
        #[cfg(feature = "selftest")]
        {
            self.frames += 1;
        }
        let text_system = window.text_system().clone();
        let font_id = text_system.resolve_font(&font(false, false));
        let width = text_system
            .advance(font_id, font_size, 'm')
            .map_or(px(8.), |advance| advance.width);
        let cell = size(width, line_height);
        let fit = TermSize {
            cols: ((bounds.size.width / width) as usize).max(2),
            rows: ((bounds.size.height / line_height) as usize).max(1),
        };
        if self.shared.resize(fit) {
            let _ = self.commands.send(Command::Resize(fit));
        }
        self.layout = Layout {
            origin: bounds.origin,
            cell,
            size: fit,
            cursor: self.layout.cursor,
        };

        let at = |col: usize, row: usize| {
            bounds.origin + point(width * col as f32, line_height * row as f32)
        };
        // 左右都取整，相邻两块底色之间才不会露出细缝。
        let block = |col: usize, row: usize, cells: usize| {
            let left = at(col, row).x.floor();
            let right = at(col + cells, row).x.floor();
            Bounds::new(point(left, at(col, row).y), size(right - left, line_height))
        };
        let shape = |text: String, look: Look, force: bool| {
            let color = hsla(look.color);
            let run = TextRun {
                len: text.len(),
                font: font(look.bold, look.italic),
                color,
                background_color: None,
                underline: look.underline.then_some(UnderlineStyle {
                    thickness: px(1.),
                    color: Some(color),
                    wavy: false,
                }),
                strikethrough: look.strike.then_some(StrikethroughStyle {
                    thickness: px(1.),
                    color: Some(color),
                }),
            };
            text_system.shape_line(text.into(), font_size, &[run], force.then_some(width))
        };

        let p = theme::current(cx);
        let mut frame = Frame {
            backgrounds: Vec::new(),
            texts: Vec::new(),
            ghost_text: None,
            cursor: None,
            cursor_text: None,
            composing: None,
            cursor_color: p.term_cursor,
            composing_bg: p.active,
        };
        let mut runs: Vec<Run> = Vec::new();
        let mut boxes: Vec<(usize, usize, usize, Rgb)> = Vec::new();
        let mut under_cursor = None;
        let mut ghost_suffix: Option<String> = None;
        let mut fresh = true;
        let focused = self.focus.is_focused(window);
        let want_hl = self.is_highlight_active();
        let want_ghost = focused
            && self.composing.is_none()
            && !self.shared.has_active_transfer()
            && term_assist::ghost_text_enabled();
        let hl_set = want_hl.then(term_assist::compiled_highlight_set);
        let cursor;
        {
            let term = self.shared.term.lock();
            let in_alt = term.mode().contains(TermMode::ALT_SCREEN);
            let content = term.renderable_content();
            let offset = content.display_offset as i32;
            let page = term::palette_for(p, NamedColor::Background as usize);
            // 仅在非全屏 ALT_SCREEN 时扫描当前可视区行进行正则高亮（微秒级零远端开销）。
            let hl_grid = if !in_alt
                && let Some(set) = hl_set.as_ref()
                && !set.rules.is_empty()
            {
                let mut grid_tones = vec![None; fit.rows * fit.cols];
                let mut line_text = String::with_capacity(fit.cols + 16);
                let mut spans = Vec::with_capacity(fit.cols);
                let grid = term.grid();
                for r in 0..fit.rows {
                    line_text.clear();
                    spans.clear();
                    let row_cells = &grid[Line(r as i32 - offset)];
                    for c in 0..fit.cols {
                        let cell = &row_cells[Column(c)];
                        if cell
                            .flags
                            .intersects(Flags::WIDE_CHAR_SPACER | Flags::LEADING_WIDE_CHAR_SPACER)
                        {
                            continue;
                        }
                        let ch = if cell.flags.contains(Flags::HIDDEN) || matches!(cell.c, '\0' | '\t') {
                            ' '
                        } else {
                            cell.c
                        };
                        let w = if cell.flags.contains(Flags::WIDE_CHAR) { 2 } else { 1 };
                        let bs = line_text.len();
                        line_text.push(ch);
                        spans.push(term_assist::CharByteSpan {
                            byte_start: bs,
                            byte_end: line_text.len(),
                            col_start: c,
                            col_end: (c + w).min(fit.cols),
                        });
                    }
                    let row_slice = &mut grid_tones[r * fit.cols..(r + 1) * fit.cols];
                    set.match_line(&line_text, &spans, row_slice);
                }
                Some(grid_tones)
            } else {
                None
            };
            if want_ghost && !in_alt {
                ghost_suffix = term_assist::compute_ghost_suffix(&term);
            }
            // 屏幕上的结果每帧现找，一直是准的；总数隔一会儿才更新一次。
            let (visible, current) = match &mut self.find {
                Some(find) => {
                    fresh = find.revision == self.shared.revision();
                    let top = Line(-offset);
                    let current = find.matches.get(find.current).filter(|_| fresh).cloned();
                    (term::find(&term, &mut find.regex, top, top + fit.rows - 1), current)
                }
                None => (Vec::new(), None),
            };
            let mut visible = visible.iter().peekable();
            cursor = {
                let row = content.cursor.point.line.0 + offset;
                let shown = content.cursor.shape != CursorShape::Hidden
                    && (0..fit.rows as i32).contains(&row);
                shown.then_some((content.cursor.point.column.0, row as usize, content.cursor.shape))
            };

            for item in content.display_iter {
                let row = (item.point.line.0 + offset) as usize;
                let col = item.point.column.0;
                let flags = item.cell.flags;
                if flags.intersects(Flags::WIDE_CHAR_SPACER | Flags::LEADING_WIDE_CHAR_SPACER) {
                    continue;
                }
                let wide = flags.contains(Flags::WIDE_CHAR);
                let cells = if wide { 2 } else { 1 };
                let (mut color, mut back) = term::cell_colors(
                    p,
                    item.cell.fg,
                    item.cell.bg,
                    flags.contains(Flags::INVERSE),
                    content.colors,
                );
                if flags.contains(Flags::DIM) {
                    let mix = |a: u8, b: u8| ((a as u16 * 2 + b as u16) / 3) as u8;
                    color = Rgb {
                        r: mix(color.r, back.r),
                        g: mix(color.g, back.g),
                        b: mix(color.b, back.b),
                    };
                }
                while visible.next_if(|found| *found.end() < item.point).is_some() {}
                let selected = content.selection.is_some_and(|s| s.contains(item.point));
                let mut hl_underline = false;
                if selected {
                    back = term::hex(p.term_select);
                } else if visible.peek().is_some_and(|found| found.contains(&item.point)) {
                    let here = current.as_ref().is_some_and(|found| found.contains(&item.point));
                    back = term::hex(if here { p.term_find_on } else { p.term_find });
                    color = term::hex(if here { p.term_find_text } else { p.term_fg });
                } else if back == page
                    && let Some(tones) = hl_grid.as_ref()
                    && row < fit.rows
                    && col < fit.cols
                    && let Some(tone) = tones[row * fit.cols + col]
                {
                    let (fg_hex, bg_hex, ul) = term_assist::tone_colors(p, tone);
                    color = term::hex(fg_hex);
                    back = term::hex(bg_hex);
                    hl_underline = ul;
                }
                if back != page {
                    match boxes.last_mut() {
                        Some((r, c, n, b)) if *r == row && *c + *n == col && *b == back => *n += cells,
                        _ => boxes.push((row, col, cells, back)),
                    }
                }

                let look = Look {
                    color,
                    bold: flags.contains(Flags::BOLD),
                    italic: flags.contains(Flags::ITALIC),
                    underline: flags.intersects(Flags::ALL_UNDERLINES) || hl_underline,
                    strike: flags.contains(Flags::STRIKEOUT),
                };
                let hidden = flags.contains(Flags::HIDDEN);
                let blank = matches!(item.cell.c, ' ' | '\t' | '\0') || hidden;
                let marks = item.cell.zerowidth().filter(|_| !hidden);
                let mut text = String::from(if blank { ' ' } else { item.cell.c });
                text.extend(marks.into_iter().flatten());

                if cursor.is_some_and(|(c, r, shape)| {
                    (c, r) == (col, row) && shape == CursorShape::Block
                }) {
                    let on_cursor = term::hex(p.term_cursor_text);
                    under_cursor = Some((text.clone(), Look { color: on_cursor, ..look }, cells));
                }
                if blank && marks.is_none() && !look.underline && !look.strike {
                    continue;
                }
                // 汉字这类占两格的、带附加符号的单独画，其余连成一段画。
                let alone = wide || marks.is_some();
                match runs.last_mut() {
                    Some(run)
                        if !alone
                            && run.cells > 0
                            && run.row == row
                            && run.col + run.cells == col
                            && run.look == look =>
                    {
                        run.text.push_str(&text);
                        run.cells += 1;
                    }
                    _ => runs.push(Run {
                        row,
                        col,
                        cells: if alone { 0 } else { 1 },
                        text,
                        look,
                    }),
                }
            }
        }

        // 内容还在变：最多每 0.3 秒重新数一遍，刷屏时不拖慢画面。
        if !fresh && let Some(find) = &mut self.find && find.refresh.is_none() {
            find.refresh = Some(cx.spawn(async move |this, cx| {
                cx.background_executor().timer(Duration::from_millis(300)).await;
                let _ = this.update(cx, |this, cx| {
                    this.search();
                    cx.notify();
                });
            }));
        }

        for (row, col, cells, color) in boxes {
            frame.backgrounds.push((block(col, row, cells), hsla(color)));
        }
        for run in runs {
            let line = shape(run.text, run.look, run.cells > 0);
            frame.texts.push((at(run.col, run.row), line));
        }

        self.shared.set_ghost_active(ghost_suffix.is_some() && cursor.is_some());
        if let Some((col, row, shape_kind)) = cursor {
            self.layout.cursor = (col, row);
            let cells = under_cursor.as_ref().map_or(1, |(.., cells)| *cells);
            let mut area = block(col, row, cells);
            match shape_kind {
                CursorShape::Beam => area.size.width = px(2.),
                CursorShape::Underline => {
                    area.origin.y += line_height - px(2.);
                    area.size.height = px(2.);
                }
                _ => {}
            }
            let shape_kind = if focused { shape_kind } else { CursorShape::HollowBlock };
            if let Some(ref suffix) = ghost_suffix
                && col < fit.cols
            {
                let max_cols = fit.cols - col;
                let mut clipped = String::new();
                let mut used = 0usize;
                for ch in suffix.chars() {
                    let w = unicode_width::UnicodeWidthChar::width(ch).unwrap_or(1).max(1);
                    if used + w > max_cols {
                        break;
                    }
                    clipped.push(ch);
                    used += w;
                }
                if !clipped.is_empty() {
                    let ghost_look = Look {
                        color: term::hex(p.text_3),
                        bold: false,
                        italic: true,
                        underline: false,
                        strike: false,
                    };
                    if focused && shape_kind == CursorShape::Block {
                        let mut chars = clipped.chars();
                        if let Some(first_ch) = chars.next() {
                            let fw = unicode_width::UnicodeWidthChar::width(first_ch)
                                .unwrap_or(1)
                                .max(1);
                            let on_cursor_look = Look {
                                color: term::hex(p.term_cursor_text),
                                bold: false,
                                italic: true,
                                underline: false,
                                strike: false,
                            };
                            frame.cursor_text =
                                Some((at(col, row), shape(first_ch.to_string(), on_cursor_look, false)));
                            let rest: String = chars.collect();
                            if !rest.is_empty() {
                                frame.ghost_text =
                                    Some((at(col + fw, row), shape(rest, ghost_look, false)));
                            }
                        }
                    } else {
                        if focused && let Some((text, look, _)) = under_cursor {
                            frame.cursor_text = Some((at(col, row), shape(text, look, false)));
                        }
                        frame.ghost_text = Some((at(col, row), shape(clipped, ghost_look, false)));
                    }
                }
            } else if focused && let Some((text, look, _)) = under_cursor {
                frame.cursor_text = Some((at(col, row), shape(text, look, false)));
            }
            frame.cursor = Some((area, shape_kind));
        }

        if let Some(composing) = self.composing.as_ref().filter(|c| !c.text.is_empty()) {
            let look = Look {
                color: term::palette_for(p, NamedColor::Foreground as usize),
                bold: false,
                italic: false,
                underline: true,
                strike: false,
            };
            let line = shape(composing.text.replace('\n', " "), look, false);
            let (col, row) = self.layout.cursor;
            let mut origin = at(col, row);
            // 靠右边放不下时往左挪，保证看得到自己拼的字。
            let overflow = origin.x + line.width - bounds.right();
            if overflow > px(0.) {
                origin.x = (origin.x - overflow).max(bounds.left());
            }
            let area = Bounds::new(origin, size(line.width, line_height));
            frame.composing = Some((area, line));
        }
        frame
    }
}

impl Frame {
    fn paint(self, window: &mut Window, cx: &mut App) {
        let line_height = cx.global::<FontSize>().line();
        let mut draw = |origin: Point<Pixels>, line: &ShapedLine, window: &mut Window| {
            let _ = line.paint(origin, line_height, TextAlign::Left, None, window, cx);
        };
        for (area, color) in self.backgrounds {
            window.paint_quad(fill(area, color));
        }
        for (origin, line) in &self.texts {
            draw(*origin, line, window);
        }
        if let Some((area, line)) = self.composing {
            window.paint_quad(fill(area, rgb(self.composing_bg)));
            draw(area.origin, &line, window);
            return;
        }
        if let Some((origin, line)) = self.ghost_text {
            draw(origin, &line, window);
        }
        if let Some((area, kind)) = self.cursor {
            let color = rgb(self.cursor_color);
            if kind == CursorShape::HollowBlock {
                window.paint_quad(outline(area, color, gpui::BorderStyle::Solid));
            } else {
                window.paint_quad(fill(area, color));
            }
        }
        if let Some((origin, line)) = self.cursor_text {
            draw(origin, &line, window);
        }
    }
}

/// 按 UTF-16 的位置截出前面那一段。
fn before_utf16(text: &str, units: usize) -> &str {
    let mut seen = 0;
    for (index, c) in text.char_indices() {
        if seen >= units {
            return &text[..index];
        }
        seen += c.len_utf16();
    }
    text
}

fn utf16_len(text: &str) -> usize {
    text.encode_utf16().count()
}

impl EntityInputHandler for TerminalView {
    fn text_for_range(
        &mut self,
        range: Range<usize>,
        adjusted: &mut Option<Range<usize>>,
        _: &mut Window,
        _: &mut Context<Self>,
    ) -> Option<String> {
        let text = &self.composing.as_ref()?.text;
        let start = before_utf16(text, range.start).len();
        let end = before_utf16(text, range.end).len().max(start);
        let part = &text[start..end];
        let from = utf16_len(&text[..start]);
        *adjusted = Some(from..from + utf16_len(part));
        Some(part.to_string())
    }

    fn selected_text_range(
        &mut self,
        _: bool,
        _: &mut Window,
        _: &mut Context<Self>,
    ) -> Option<UTF16Selection> {
        Some(UTF16Selection {
            range: self.composing.as_ref().map_or(0..0, |c| c.selected.clone()),
            reversed: false,
        })
    }

    fn marked_text_range(&self, _: &mut Window, _: &mut Context<Self>) -> Option<Range<usize>> {
        self.composing.as_ref().map(|c| 0..utf16_len(&c.text))
    }

    /// 输入法被打断（比如切走窗口）：按系统习惯，拼到一半的内容直接上屏。
    fn unmark_text(&mut self, _: &mut Window, cx: &mut Context<Self>) {
        if self.shared.has_active_transfer() {
            self.composing = None;
            cx.notify();
            return;
        }
        if let Some(composing) = self.composing.take() {
            if !composing.text.is_empty() {
                let normalized = composing.text.replace("\r\n", "\r").replace('\n', "\r");
                self.type_bytes(normalized.clone().into_bytes(), cx);
                cx.emit(UserInput::Text(normalized));
            }
        }
    }

    fn paste(&mut self, item: ClipboardItem, _: &mut Window, cx: &mut Context<Self>) {
        if self.shared.has_active_transfer() {
            return;
        }
        if let Some(text) = item.text() {
            self.user_paste(&text, cx);
        }
    }

    fn replace_text_in_range(
        &mut self,
        _: Option<Range<usize>>,
        text: &str,
        _: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.composing = None;
        if self.shared.has_active_transfer() {
            cx.notify();
            return;
        }
        if text.is_empty() {
            cx.notify();
        } else {
            let normalized = text.replace('\n', "\r");
            self.type_bytes(normalized.clone().into_bytes(), cx);
            cx.emit(UserInput::Text(normalized));
        }
    }

    fn replace_and_mark_text_in_range(
        &mut self,
        _: Option<Range<usize>>,
        text: &str,
        selected: Option<Range<usize>>,
        _: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.composing = (!text.is_empty()).then(|| {
            let end = utf16_len(text);
            Composing {
                text: text.to_string(),
                selected: selected.unwrap_or(end..end),
            }
        });
        cx.notify();
    }

    /// 候选框放在哪：光标所在的格子，再往右让出已经拼好的部分。
    fn bounds_for_range(
        &mut self,
        range: Range<usize>,
        _: Bounds<Pixels>,
        _: &mut Window,
        _: &mut Context<Self>,
    ) -> Option<Bounds<Pixels>> {
        let Layout { origin, cell, size, .. } = self.layout;
        let (col, row) = self.cursor_cell();
        let ahead = self
            .composing
            .as_ref()
            .map_or(0, |c| before_utf16(&c.text, range.start).width());
        let col = (col + ahead).min(size.cols - 1);
        let corner = origin + point(cell.width * col as f32, cell.height * row as f32);
        Some(Bounds::new(corner, cell))
    }

    fn character_index_for_point(
        &mut self,
        _: Point<Pixels>,
        _: &mut Window,
        _: &mut Context<Self>,
    ) -> Option<usize> {
        None
    }
}

impl Focusable for TerminalView {
    fn focus_handle(&self, _: &App) -> FocusHandle {
        self.focus.clone()
    }
}

impl Render for TerminalView {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let p = theme::current(cx);
        let view: Entity<Self> = cx.entity();
        let painter = view.clone();
        div()
            .id("terminal")
            .key_context(CONTEXT)
            .track_focus(&self.focus)
            .size_full()
            .cursor_text()
            .bg(rgb(p.term_bg))
            .on_key_down(cx.listener(Self::key_down))
            .on_key_up(cx.listener(Self::key_up))
            .on_mouse_down(MouseButton::Left, cx.listener(Self::mouse_down))
            .on_mouse_down(MouseButton::Right, cx.listener(Self::right_mouse_down))
            .on_mouse_move(cx.listener(Self::mouse_move))
            .on_mouse_up(MouseButton::Left, cx.listener(Self::mouse_up))
            .on_scroll(cx.listener(Self::scroll))
            .on_action(cx.listener(|this, SendBytes(text): &SendBytes, _, cx| {
                if this.shared.has_active_transfer() {
                    if *text == "\x03" {
                        this.shared.cancel_active_transfer();
                    }
                    cx.notify();
                    return;
                }
                if this.composing.is_none() {
                    this.type_bytes(text.as_bytes().to_vec(), cx);
                    cx.emit(UserInput::Raw(text.as_bytes()));
                }
            }))
            .on_action(cx.listener(|this, _: &Copy, _, cx| {
                this.copy_selection(cx);
            }))
            .on_action(cx.listener(|this, _: &Paste, _, cx| this.paste_clipboard(cx)))
            .on_action(cx.listener(|this, _: &SelectAll, _, cx| this.select_all(cx)))
            .child(
                canvas(
                    move |bounds, window, cx| view.update(cx, |this, cx| this.prepare(bounds, window, cx)),
                    move |bounds, frame, window, cx| {
                        let focus = painter.read(cx).focus.clone();
                        let handler = ElementInputHandler::new(bounds, painter.clone());
                        window.handle_input(&focus, handler, cx);
                        frame.paint(window, cx);
                    },
                )
                .size_full(),
            )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn utf16_positions_never_split_a_character() {
        let text = "a你😀b";
        assert_eq!(utf16_len(text), 5);
        assert_eq!(before_utf16(text, 0), "");
        assert_eq!(before_utf16(text, 2), "a你");
        // 位置落在表情符号中间时，整个算进去。
        assert_eq!(before_utf16(text, 3), "a你😀");
        assert_eq!(before_utf16(text, 4), "a你😀");
        assert_eq!(before_utf16(text, 99), text);
    }
}
