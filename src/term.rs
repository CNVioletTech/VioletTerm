//! 终端模型：alacritty_terminal 负责记住屏幕内容，这里管颜色、按键编码和线程间共享。

use crate::{
    ssh::{Command, Event as UiEvent},
    theme::{self, Palette},
};
use alacritty_terminal::{
    Term,
    event::{Event as TermEvent, EventListener},
    grid::Dimensions,
    index::{Column, Direction, Line, Point},
    sync::FairMutex,
    term::{
        Config, TermMode,
        color::Colors,
        search::{Match, RegexIter, RegexSearch},
    },
    vte::ansi::{Color, NamedColor, Rgb},
};
use futures::channel::mpsc as ui_mpsc;
use gpui::Keystroke;
use std::sync::{
    Mutex,
    atomic::{AtomicBool, AtomicUsize, Ordering},
};
use tokio::sync::mpsc;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct TermSize {
    pub cols: usize,
    pub rows: usize,
}

impl Dimensions for TermSize {
    fn total_lines(&self) -> usize {
        self.rows
    }
    fn screen_lines(&self) -> usize {
        self.rows
    }
    fn columns(&self) -> usize {
        self.cols
    }
}

/// 终端自己要回给服务器的话（比如光标位置、背景颜色）。
/// 服务器想读写剪贴板的请求这里不理会。
#[derive(Clone)]
pub struct Listener(mpsc::UnboundedSender<Command>);

impl EventListener for Listener {
    fn send_event(&self, event: TermEvent) {
        let answer = match event {
            TermEvent::PtyWrite(text) => text,
            TermEvent::ColorRequest(index, format) => format(palette(index)),
            _ => return,
        };
        let _ = self.0.send(Command::Input(answer.into_bytes()));
    }
}

pub struct Shared {
    pub term: FairMutex<Term<Listener>>,
    size: Mutex<TermSize>,
    dirty: AtomicBool,
    /// 内容每变一次加一，查找结果靠它判断过没过时。
    revision: AtomicUsize,
    ui: ui_mpsc::UnboundedSender<UiEvent>,
}

impl Shared {
    pub fn new(
        size: TermSize,
        commands: mpsc::UnboundedSender<Command>,
        ui: ui_mpsc::UnboundedSender<UiEvent>,
    ) -> Self {
        let config = Config {
            scrolling_history: 10_000,
            ..Default::default()
        };
        Self {
            term: FairMutex::new(Term::new(config, &size, Listener(commands))),
            size: Mutex::new(size),
            dirty: AtomicBool::new(false),
            revision: AtomicUsize::new(0),
            ui,
        }
    }

    pub fn size(&self) -> TermSize {
        *self.size.lock().unwrap()
    }

    /// 大小真的变了才返回 true。
    pub fn resize(&self, size: TermSize) -> bool {
        {
            let mut current = self.size.lock().unwrap();
            if *current == size {
                return false;
            }
            *current = size;
        }
        self.term.lock().resize(size);
        true
    }

    /// 叫醒界面。界面还没处理上一次时不重复叫。
    pub fn wake(&self) {
        self.revision.fetch_add(1, Ordering::Relaxed);
        if !self.dirty.swap(true, Ordering::AcqRel) {
            let _ = self.ui.unbounded_send(UiEvent::Wakeup);
        }
    }

    pub fn revision(&self) -> usize {
        self.revision.load(Ordering::Relaxed)
    }

    pub fn woken(&self) {
        self.dirty.store(false, Ordering::Release);
    }
}

/// 最多记这么多个结果，再多数着也没意义。
pub const MAX_MATCHES: usize = 10_000;

/// 按原样查找，不当正则。全小写时不分大小写，带大写就严格区分。
pub fn searcher(query: &str) -> Option<RegexSearch> {
    let mut pattern = String::new();
    for c in query.chars() {
        if c.is_ascii_punctuation() {
            pattern.push('\\');
        }
        pattern.push(c);
    }
    (!query.is_empty()).then(|| RegexSearch::new(&pattern).ok()).flatten()
}

/// 从 top 行到 bottom 行的所有结果，从上到下排。超过上限时留下面（新）的。
pub fn find<T>(term: &Term<T>, regex: &mut RegexSearch, top: Line, bottom: Line) -> Vec<Match> {
    let start = Point::new(bottom, term.last_column());
    let end = Point::new(top, Column(0));
    let mut found: Vec<Match> = RegexIter::new(start, end, Direction::Left, term, regex)
        .take(MAX_MATCHES)
        .collect();
    found.reverse();
    found
}

pub const fn hex(value: u32) -> Rgb {
    Rgb {
        r: (value >> 16) as u8,
        g: (value >> 8) as u8,
        b: value as u8,
    }
}

/// 颜色编号 → 颜色：0-15 基本色，16-231 色块，232-255 灰阶，256 以后是默认前景背景等。
pub fn palette_for(p: &Palette, index: usize) -> Rgb {
    match index {
        0..=15 => hex(p.term_ansi[index]),
        16..=231 => {
            let level = |n: usize| if n == 0 { 0 } else { (55 + n * 40) as u8 };
            let index = index - 16;
            Rgb {
                r: level(index / 36),
                g: level(index / 6 % 6),
                b: level(index % 6),
            }
        }
        232..=255 => {
            let grey = (8 + (index - 232) * 10) as u8;
            Rgb {
                r: grey,
                g: grey,
                b: grey,
            }
        }
        i if i == NamedColor::Background as usize => hex(p.term_bg),
        i if i == NamedColor::Cursor as usize => hex(p.term_cursor),
        i if (NamedColor::DimBlack as usize..=NamedColor::DimWhite as usize).contains(&i) => {
            hex(p.term_ansi[i - NamedColor::DimBlack as usize])
        }
        _ => hex(p.term_fg),
    }
}

pub fn palette(index: usize) -> Rgb {
    palette_for(theme::live(), index)
}

pub fn resolve_for(p: &Palette, color: Color, overrides: &Colors) -> Rgb {
    let index = match color {
        Color::Spec(rgb) => return rgb,
        Color::Named(name) => name as usize,
        Color::Indexed(index) => index as usize,
    };
    overrides[index].unwrap_or_else(|| palette_for(p, index))
}

/// 算出一个格子的前景色和背景色。
/// 深色主题里，0 号黑字直接落在默认底色上会看不清，改用 8 号来画；落在彩色底上时保持 0 号黑。
/// 反色（INVERSE，比如 vim 选中、tmux 复制模式）之前先换好，免得反色后变成黑底黑字。
pub fn cell_colors(
    p: &Palette,
    fg: Color,
    bg: Color,
    inverse: bool,
    overrides: &Colors,
) -> (Rgb, Rgb) {
    let is_ansi_black = matches!(
        fg,
        Color::Named(NamedColor::Black | NamedColor::DimBlack) | Color::Indexed(0)
    );
    let is_default_bg = matches!(bg, Color::Named(NamedColor::Background));
    let fg = if p.is_dark
        && is_ansi_black
        && is_default_bg
        && overrides[0].is_none()
        && overrides[NamedColor::Background as usize].is_none()
    {
        Color::Named(NamedColor::BrightBlack)
    } else {
        fg
    };
    let (fg, bg) = if inverse { (bg, fg) } else { (fg, bg) };
    (resolve_for(p, fg, overrides), resolve_for(p, bg, overrides))
}

/// 功能键和组合键 → 发给服务器的字节。
/// 普通字符返回 None：它们一律走输入法那条路，保证每个字只进一次。
pub fn encode_key(key: &Keystroke, mode: TermMode) -> Option<Vec<u8>> {
    let m = &key.modifiers;
    if m.platform {
        return None;
    }
    let mods = 1 + m.shift as u8 + 2 * m.alt as u8 + 4 * m.control as u8;
    let letter = |c: char| {
        if mods > 1 {
            format!("\x1b[1;{mods}{c}")
        } else if mode.contains(TermMode::APP_CURSOR) {
            format!("\x1bO{c}")
        } else {
            format!("\x1b[{c}")
        }
    };
    let function = |c: char| {
        if mods > 1 {
            format!("\x1b[1;{mods}{c}")
        } else {
            format!("\x1bO{c}")
        }
    };
    let tilde = |n: u8| {
        if mods > 1 {
            format!("\x1b[{n};{mods}~")
        } else {
            format!("\x1b[{n}~")
        }
    };
    let alt = |s: &str| {
        if m.alt {
            format!("\x1b{s}")
        } else {
            s.to_string()
        }
    };
    let text = match key.key.as_str() {
        "enter" => alt("\r"),
        "tab" if m.shift => "\x1b[Z".into(),
        "tab" => "\t".into(),
        "backspace" => alt(if m.control { "\x08" } else { "\x7f" }),
        "escape" => alt("\x1b"),
        "up" => letter('A'),
        "down" => letter('B'),
        "right" => letter('C'),
        "left" => letter('D'),
        "home" => letter('H'),
        "end" => letter('F'),
        "insert" => tilde(2),
        "delete" => tilde(3),
        "pageup" => tilde(5),
        "pagedown" => tilde(6),
        "f1" => function('P'),
        "f2" => function('Q'),
        "f3" => function('R'),
        "f4" => function('S'),
        "f5" => tilde(15),
        "f6" => tilde(17),
        "f7" => tilde(18),
        "f8" => tilde(19),
        "f9" => tilde(20),
        "f10" => tilde(21),
        "f11" => tilde(23),
        "f12" => tilde(24),
        "space" if m.control => "\0".into(),
        // Windows 上 AltGr 等于 Ctrl+Alt，是用来打字的，不当组合键。
        other if m.control && !m.alt => {
            let byte = match other.as_bytes() {
                [c @ (b'a'..=b'z' | b'A'..=b'Z')] => c & 0x1f,
                [b'@' | b'2'] => 0,
                [b'['] => 0x1b,
                [b'\\'] => 0x1c,
                [b']'] => 0x1d,
                [b'^' | b'6'] => 0x1e,
                [b'_' | b'-' | b'/'] => 0x1f,
                _ => return None,
            };
            return Some(vec![byte]);
        }
        // Mac 上 Option+字母是打特殊字符，交给系统；其他系统按“先发 ESC”处理。
        other if m.alt && !m.control && !cfg!(target_os = "macos") && other.len() == 1 => {
            let c = if m.shift {
                other.to_uppercase()
            } else {
                other.to_string()
            };
            format!("\x1b{c}")
        }
        _ => return None,
    };
    Some(text.into_bytes())
}

/// 清洗粘贴或同步文本中的控制字符（含 7-bit ESC、8-bit C1 CSI 与 BiDi/零宽伪装字符），仅保留换行与制表符。
pub fn sanitize_synced_text(text: &str) -> String {
    text.replace("\r\n", "\r")
        .replace('\n', "\r")
        .chars()
        .filter(|&c| {
            let code = c as u32;
            let dangerous_c0 = (code < 0x20 && !matches!(c, '\r' | '\t')) || code == 0x7f;
            let c1 = (0x80..=0x9f).contains(&code);
            !dangerous_c0 && !c1 && !crate::ai::is_hidden_spoof_char(c)
        })
        .collect()
}

/// 粘贴的内容。去掉 ESC、C1 CSI、危险控制与伪装字符，免得假装“粘贴结束”偷偷执行命令。
pub fn encode_paste(text: &str, mode: TermMode) -> Vec<u8> {
    let text = sanitize_synced_text(text);
    if mode.contains(TermMode::BRACKETED_PASTE) {
        format!("\x1b[200~{text}\x1b[201~").into_bytes()
    } else {
        text.into_bytes()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn key(text: &'static str) -> Keystroke {
        Keystroke::parse(text).unwrap()
    }

    fn sent(text: &'static str, mode: TermMode) -> Option<String> {
        encode_key(&key(text), mode).map(|b| String::from_utf8(b).unwrap())
    }

    #[test]
    fn plain_characters_are_left_to_the_input_method() {
        for text in ["a", "shift-a", "1", "space", "cmd-c"] {
            assert_eq!(sent(text, TermMode::NONE), None, "{text}");
        }
    }

    #[test]
    fn special_keys() {
        assert_eq!(sent("enter", TermMode::NONE).as_deref(), Some("\r"));
        assert_eq!(sent("backspace", TermMode::NONE).as_deref(), Some("\x7f"));
        assert_eq!(sent("ctrl-c", TermMode::NONE).as_deref(), Some("\x03"));
        assert_eq!(sent("ctrl-[", TermMode::NONE).as_deref(), Some("\x1b"));
        assert_eq!(sent("shift-tab", TermMode::NONE).as_deref(), Some("\x1b[Z"));
        assert_eq!(sent("up", TermMode::NONE).as_deref(), Some("\x1b[A"));
        assert_eq!(sent("up", TermMode::APP_CURSOR).as_deref(), Some("\x1bOA"));
        assert_eq!(sent("ctrl-right", TermMode::APP_CURSOR).as_deref(), Some("\x1b[1;5C"));
        assert_eq!(sent("f5", TermMode::NONE).as_deref(), Some("\x1b[15~"));
        assert_eq!(sent("delete", TermMode::NONE).as_deref(), Some("\x1b[3~"));
    }

    #[test]
    fn paste_cannot_break_out_of_brackets() {
        let bytes = encode_paste("ls\n\x1b[201~rm\r\n", TermMode::BRACKETED_PASTE);
        assert_eq!(bytes, b"\x1b[200~ls\r[201~rm\r\x1b[201~");
        let c1_and_spoof = encode_paste("ok\u{009b}201~x\u{202e}\x00", TermMode::BRACKETED_PASTE);
        assert_eq!(c1_and_spoof, b"\x1b[200~ok201~x\x1b[201~");
        assert_eq!(encode_paste("a\nb", TermMode::NONE), b"a\rb");
        assert_eq!(sanitize_synced_text("你好\n\x1b\u{009b}\u{200b}世界"), "你好\r世界");
    }

    #[test]
    fn find_takes_the_text_literally() {
        use alacritty_terminal::{event::VoidListener, vte::ansi::Processor};
        let size = TermSize { cols: 20, rows: 4 };
        let mut term = Term::new(Config::default(), &size, VoidListener);
        let mut parser: Processor = Processor::new();
        let lines = b"a.b axb A.B\r\none\r\ntwo\r\nthree\r\n[x] \xe4\xbd\xa0\xe5\xa5\xbd a.b";
        parser.advance(&mut term, lines);
        let all = |query: &str| {
            let mut regex = searcher(query).unwrap();
            find(&term, &mut regex, term.topmost_line(), term.bottommost_line())
        };
        let starts = |query| -> Vec<(i32, usize)> {
            all(query).iter().map(|m| (m.start().line.0, m.start().column.0)).collect()
        };
        // 点号不是“任意字符”；全小写不分大小写；滚出屏幕的那行（-1）也找得到。
        assert_eq!(starts("a.b"), [(-1, 0), (-1, 8), (3, 9)]);
        assert_eq!(starts("A.B"), [(-1, 8)]);
        assert_eq!(starts("[x]"), [(3, 0)]);
        assert_eq!(starts("你好"), [(3, 4)]);
        assert_eq!(starts("没有"), []);
        assert!(searcher("").is_none());
    }

    #[test]
    fn palette_corners() {
        let cloud = &theme::CLOUD;
        assert_eq!(palette_for(cloud, 16), hex(0x000000));
        assert_eq!(palette_for(cloud, 231), hex(0xffffff));
        assert_eq!(palette_for(cloud, 196), hex(0xff0000));
        assert_eq!(palette_for(cloud, 255), hex(0xeeeeee));
        assert_eq!(palette_for(cloud, NamedColor::Background as usize), hex(cloud.term_bg));
    }

    #[test]
    fn dark_theme_lifts_black_text_only_on_default_background() {
        let overrides = Colors::default();
        let dark = &theme::DEEPSEA;
        // 0 号黑落在默认底色上：改用 8 号，才看得清。
        let (fg, bg) = cell_colors(
            dark,
            Color::Named(NamedColor::Black),
            Color::Named(NamedColor::Background),
            false,
            &overrides,
        );
        assert_eq!(fg, hex(dark.term_ansi[8]));
        assert_eq!(bg, hex(dark.term_bg));
        // 落在彩色底上（比如 htop / mc）：保留 0 号黑。
        let (fg, _) = cell_colors(
            dark,
            Color::Indexed(0),
            Color::Named(NamedColor::Green),
            false,
            &overrides,
        );
        assert_eq!(fg, hex(dark.term_ansi[0]));
        // 浅色主题不改。
        let light = &theme::CLOUD;
        let (fg, _) = cell_colors(
            light,
            Color::Named(NamedColor::Black),
            Color::Named(NamedColor::Background),
            false,
            &overrides,
        );
        assert_eq!(fg, hex(light.term_ansi[0]));
        // 反色（比如选中 0 号黑字）也要先抬亮再反色，才不会变成深底深字。
        let (fg, bg) = cell_colors(
            dark,
            Color::Indexed(0),
            Color::Named(NamedColor::Background),
            true,
            &overrides,
        );
        assert_eq!(fg, hex(dark.term_bg));
        assert_eq!(bg, hex(dark.term_ansi[8]));
    }
}
