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
    Arc, Mutex,
    atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering},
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

/// 单次 OSC 52 远端写入剪贴板的字节上限（1 MiB），防恶意输出刷爆内存。
pub const MAX_OSC52_BYTES: usize = 1_048_576;

/// 终端交互开关（供跨线程 Listener 与鼠标事件无锁读取，启动、预览、取消与保存时由主界面同步）。
static COPY_ON_SELECT: AtomicBool = AtomicBool::new(true);
static OSC52_CLIPBOARD: AtomicBool = AtomicBool::new(true);
static CLICK_OPEN_URL: AtomicBool = AtomicBool::new(true);

pub fn set_live_prefs(copy_on_select: bool, osc52_clipboard: bool, click_open_url: bool) {
    COPY_ON_SELECT.store(copy_on_select, Ordering::Relaxed);
    OSC52_CLIPBOARD.store(osc52_clipboard, Ordering::Relaxed);
    CLICK_OPEN_URL.store(click_open_url, Ordering::Relaxed);
}

pub fn copy_on_select_enabled() -> bool {
    COPY_ON_SELECT.load(Ordering::Relaxed)
}

pub fn osc52_enabled() -> bool {
    OSC52_CLIPBOARD.load(Ordering::Relaxed)
}

pub fn click_open_url_enabled() -> bool {
    CLICK_OPEN_URL.load(Ordering::Relaxed)
}

#[cfg(feature = "selftest")]
static LAST_OPENED_URL: Mutex<Option<String>> = Mutex::new(None);

#[cfg(feature = "selftest")]
pub fn take_last_opened_url() -> Option<String> {
    LAST_OPENED_URL.lock().unwrap_or_else(|e| e.into_inner()).take()
}

/// 严格校验外部链接仅允许 `http://` 或 `https://` 且带有效主机名（拦截 `file://`、`javascript:` 等）。
pub fn validate_external_http_url(raw: &str) -> Result<String, String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed.len() > 2048 || trimmed.chars().any(|c| c.is_control()) {
        return Err("无效的网址".into());
    }
    let parsed = reqwest::Url::parse(trimmed).map_err(|_| "无效的网址".to_string())?;
    if !matches!(parsed.scheme(), "http" | "https")
        || parsed.host_str().is_none()
        || !parsed.username().is_empty()
        || parsed.password().is_some()
    {
        return Err("仅支持打开 http 或 https 链接".into());
    }
    Ok(parsed.to_string())
}

/// 安全打开外部 http(s) 链接。自动验收模式下只记录到内存钩子，不弹系统浏览器抢焦点。
pub fn open_external_url(raw: &str, cx: &gpui::App) -> Result<String, String> {
    let valid = validate_external_http_url(raw)?;
    #[cfg(feature = "selftest")]
    {
        let _ = cx;
        *LAST_OPENED_URL.lock().unwrap_or_else(|e| e.into_inner()) = Some(valid.clone());
    }
    #[cfg(not(feature = "selftest"))]
    {
        cx.open_url(&valid);
    }
    Ok(valid)
}

/// 仅用于菜单展示的简短主机名。
pub fn url_host_label(raw: &str) -> Option<String> {
    let parsed = reqwest::Url::parse(raw).ok()?;
    if !matches!(parsed.scheme(), "http" | "https") {
        return None;
    }
    parsed.host_str().map(ToString::to_string)
}

/// 终端自己要回给服务器的话（比如光标位置、背景颜色），以及单向 OSC 52 写入本机剪贴板。
/// 严禁响应 `ClipboardLoad`，绝不允许远端偷读用户本机剪贴板。
#[derive(Clone)]
pub struct Listener {
    commands: Arc<Mutex<mpsc::UnboundedSender<Command>>>,
    osc52: Arc<Mutex<Option<String>>>,
    ui: Arc<Mutex<ui_mpsc::UnboundedSender<UiEvent>>>,
}

impl EventListener for Listener {
    fn send_event(&self, event: TermEvent) {
        match event {
            TermEvent::PtyWrite(text) => {
                let _ = self
                    .commands
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .send(Command::Input(text.into_bytes()));
            }
            TermEvent::ColorRequest(index, format) => {
                let _ = self
                    .commands
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .send(Command::Input(format(palette(index)).into_bytes()));
            }
            TermEvent::ClipboardStore(_, text) => {
                if osc52_enabled() && !text.is_empty() && text.len() <= MAX_OSC52_BYTES {
                    let was_empty = self
                        .osc52
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .replace(text)
                        .is_none();
                    if was_empty {
                        let _ = self
                            .ui
                            .lock()
                            .unwrap_or_else(|e| e.into_inner())
                            .unbounded_send(UiEvent::Wakeup);
                    }
                }
            }
            _ => {}
        }
    }
}

pub struct Shared {
    pub term: FairMutex<Term<Listener>>,
    size: Mutex<TermSize>,
    dirty: Arc<AtomicBool>,
    /// 内容每变一次加一，查找结果靠它判断过没过时。
    revision: Arc<AtomicUsize>,
    osc52: Arc<Mutex<Option<String>>>,
    osc_cwd: Mutex<Option<String>>,
    osc_cwd_seq: AtomicU64,
    transfer_router: crate::term_transfer::StreamRouter,
    transfer_state: Arc<crate::term_transfer::TransferState>,
    logger: Mutex<Option<crate::term_assist::SessionLogger>>,
    ghost_active: AtomicBool,
    commands: Arc<Mutex<mpsc::UnboundedSender<Command>>>,
    ui: Arc<Mutex<ui_mpsc::UnboundedSender<UiEvent>>>,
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
        let osc52 = Arc::new(Mutex::new(None));
        let commands = Arc::new(Mutex::new(commands));
        let ui = Arc::new(Mutex::new(ui));
        let dirty = Arc::new(AtomicBool::new(false));
        let revision = Arc::new(AtomicUsize::new(0));
        let transfer_state = Arc::new(crate::term_transfer::TransferState::new());
        {
            let ui_w = ui.clone();
            let dirty_w = dirty.clone();
            let rev_w = revision.clone();
            transfer_state.set_wake(move || {
                rev_w.fetch_add(1, Ordering::Relaxed);
                if !dirty_w.swap(true, Ordering::AcqRel) {
                    let _ = ui_w
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .unbounded_send(UiEvent::Wakeup);
                }
            });
        }
        let listener = Listener {
            commands: commands.clone(),
            osc52: osc52.clone(),
            ui: ui.clone(),
        };
        Self {
            term: FairMutex::new(Term::new(config, &size, listener)),
            size: Mutex::new(size),
            dirty,
            revision,
            osc52,
            osc_cwd: Mutex::new(None),
            osc_cwd_seq: AtomicU64::new(0),
            transfer_router: crate::term_transfer::StreamRouter::new(),
            transfer_state,
            logger: Mutex::new(None),
            ghost_active: AtomicBool::new(false),
            commands,
            ui,
        }
    }

    /// 将远端原始字节流送入协议嗅探器：普通字节直通终端，命中 `rz`/`sz`/`trz`/`tsz` 后分流至管道。
    pub fn ingest_output(
        &self,
        parser: &mut alacritty_terminal::vte::ansi::Processor<
            alacritty_terminal::vte::ansi::StdSyncHandler,
        >,
        bytes: &[u8],
    ) {
        let mut wrote_term = false;
        let triggered = self.transfer_router.ingest(bytes, |plain| {
            if !plain.is_empty() {
                let was_alt = {
                    let mut term = self.term.lock();
                    let alt = term.mode().contains(TermMode::ALT_SCREEN);
                    parser.advance(&mut *term, plain);
                    alt
                };
                if let Some(logger) = self
                    .logger
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .as_ref()
                {
                    logger.write_chunk(plain, was_alt);
                }
                wrote_term = true;
            }
        });
        if triggered || wrote_term {
            self.wake();
        }
    }

    /// 传输结束或取消后，把协议末尾残余的普通文本安全写回终端屏幕。
    pub fn ingest_plain_tail(&self, bytes: &[u8]) {
        if bytes.is_empty() {
            return;
        }
        use alacritty_terminal::vte::ansi::{Processor, StdSyncHandler};
        let mut parser: Processor<StdSyncHandler> = Processor::new();
        let was_alt = {
            let mut term = self.term.lock();
            let alt = term.mode().contains(TermMode::ALT_SCREEN);
            parser.advance(&mut *term, bytes);
            alt
        };
        if let Some(logger) = self
            .logger
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .as_ref()
        {
            logger.write_chunk(bytes, was_alt);
        }
        self.wake();
    }

    pub fn start_logging(
        &self,
        base_dir: &std::path::Path,
        stem: &str,
        sid: usize,
    ) -> anyhow::Result<std::path::PathBuf> {
        let mut slot = self.logger.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(existing) = slot.as_ref() {
            return Ok(existing.snapshot().path);
        }
        let logger = crate::term_assist::SessionLogger::start(base_dir, stem, sid)?;
        let path = logger.snapshot().path;
        *slot = Some(logger);
        Ok(path)
    }

    pub fn stop_logging(&self) {
        let taken = self.logger.lock().unwrap_or_else(|e| e.into_inner()).take();
        if let Some(logger) = taken {
            logger.stop();
        }
    }

    pub fn is_logging(&self) -> bool {
        self.logger
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .is_some()
    }

    pub fn log_snapshot(&self) -> Option<crate::term_assist::LogSnapshot> {
        self.logger
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .as_ref()
            .map(crate::term_assist::SessionLogger::snapshot)
    }

    pub fn set_ghost_active(&self, on: bool) {
        self.ghost_active.store(on, Ordering::Relaxed);
    }

    pub fn has_ghost_suggestion(&self) -> bool {
        self.ghost_active.load(Ordering::Relaxed)
    }

    pub fn transfer_state(&self) -> Arc<crate::term_transfer::TransferState> {
        self.transfer_state.clone()
    }

    pub fn has_active_transfer(&self) -> bool {
        self.transfer_state.is_active() || self.transfer_router.has_active_pipe()
    }

    pub fn release_transfer_pipe_for(&self, tid: u64) {
        if self.transfer_state.current_id().is_none_or(|cur| cur == tid) {
            self.transfer_router.release_pipe();
        }
    }

    pub fn cancel_active_transfer(&self) {
        self.transfer_state.request_cancel();
    }

    pub fn abort_transfer_on_disconnect(&self) {
        self.transfer_router.release_pipe();
        self.transfer_state.abort_on_disconnect();
    }

    pub fn send_raw_bytes(&self, bytes: Vec<u8>) {
        if !bytes.is_empty() {
            let _ = self
                .commands
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .send(Command::Input(bytes));
        }
    }

    /// 取出新检测到的内联传输请求及其有界双向管道。
    pub fn take_pending_transfer(
        &self,
    ) -> Option<(
        crate::term_transfer::TransferTrigger,
        crate::term_transfer::WireChannel,
    )> {
        let (trigger, rx, queued, overflow) = self.transfer_router.take_pending()?;
        let (out_tx, mut out_rx) = mpsc::unbounded_channel::<Vec<u8>>();
        let cmds = self.commands.clone();
        crate::ssh::runtime().spawn(async move {
            while let Some(chunk) = out_rx.recv().await {
                if cmds
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .send(Command::Input(chunk))
                    .is_err()
                {
                    break;
                }
            }
        });
        let mut wire = crate::term_transfer::WireChannel::from_parts(rx, out_tx, queued, overflow);
        wire.set_cancel_rx(self.transfer_state.cancel_rx());
        Some((trigger, wire))
    }

    pub fn set_osc_cwd(&self, path: String) {
        *self.osc_cwd.lock().unwrap_or_else(|e| e.into_inner()) = Some(path);
        self.osc_cwd_seq.fetch_add(1, Ordering::Release);
        self.wake();
    }

    pub fn take_osc_cwd(&self) -> Option<String> {
        self.osc_cwd.lock().unwrap_or_else(|e| e.into_inner()).take()
    }

    pub fn osc_cwd_seq(&self) -> u64 {
        self.osc_cwd_seq.load(Ordering::Acquire)
    }

    /// 原地重连时重新绑定底层输入/事件通道，保留终端滚屏历史不丢失。
    pub fn rebind(
        &self,
        commands: mpsc::UnboundedSender<Command>,
        ui: ui_mpsc::UnboundedSender<UiEvent>,
    ) {
        *self.commands.lock().unwrap_or_else(|e| e.into_inner()) = commands;
        *self.ui.lock().unwrap_or_else(|e| e.into_inner()) = ui;
        self.abort_transfer_on_disconnect();
        self.dirty.store(false, Ordering::Release);
    }

    /// 原地重连时先软复位远端遗留模式（备用屏/鼠标追踪/括号粘贴），再追加一行淡色分隔提示。
    pub fn append_notice_line(&self, text: &str) {
        use alacritty_terminal::vte::ansi::{Processor, StdSyncHandler};
        let mut parser: Processor<StdSyncHandler> = Processor::new();
        let reset = b"\x1b[?1049l\x1b[?1000l\x1b[?1002l\x1b[?1003l\x1b[?1006l\x1b[?2004l\x1b[?25h\x1b[?1l\x1b[0m";
        let safe: String = text.chars().filter(|c| !c.is_control()).collect();
        let line = format!("\r\n\x1b[2m─── {safe} ───\x1b[0m\r\n");
        let mut term = self.term.lock();
        parser.advance(&mut *term, reset);
        parser.advance(&mut *term, line.as_bytes());
        drop(term);
        self.wake();
    }

    pub fn take_osc52(&self) -> Option<String> {
        self.osc52.lock().unwrap_or_else(|e| e.into_inner()).take()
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
            let _ = self
                .ui
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .unbounded_send(UiEvent::Wakeup);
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

/// 从逻辑行文本中提取覆盖 `byte_offset` 的 `http://` 或 `https://` 网址，自动剥离末尾未配对标点。
pub fn url_in_line_at(line: &str, byte_offset: usize) -> Option<String> {
    if byte_offset >= line.len() {
        return None;
    }
    let bytes = line.as_bytes();
    let mut i = 0usize;
    while i < bytes.len() {
        let is_http = bytes[i..].starts_with(b"http://");
        let is_https = bytes[i..].starts_with(b"https://");
        if !is_http && !is_https {
            i += 1;
            continue;
        }
        // 避免把 `foohttps://...` 的半截拼成网址。
        if i > 0 {
            let prev = bytes[i - 1];
            if prev.is_ascii_alphanumeric() || matches!(prev, b'_' | b'-') {
                i += 1;
                continue;
            }
        }
        let mut end = i;
        while end < bytes.len() {
            let b = bytes[end];
            if b <= 0x20 || b >= 0x7f || matches!(b, b'<' | b'>' | b'"' | b'\'' | b'`') {
                break;
            }
            end += 1;
        }
        let mut raw = &line[i..end];
        // 剥离末尾常见标点，但保留成对的 `()` / `[]`。
        loop {
            let Some(last) = raw.chars().next_back() else {
                break;
            };
            let drop_it = match last {
                '.' | ',' | ';' | ':' | '!' | '?' => true,
                ')' => raw.matches(')').count() > raw.matches('(').count(),
                ']' => raw.matches(']').count() > raw.matches('[').count(),
                '}' => raw.matches('}').count() > raw.matches('{').count(),
                _ => false,
            };
            if drop_it {
                raw = &raw[..raw.len() - last.len_utf8()];
            } else {
                break;
            }
        }
        let real_end = i + raw.len();
        if byte_offset >= i && byte_offset < real_end {
            return validate_external_http_url(raw).ok();
        }
        i = end.max(i + 1);
    }
    None
}

/// 在终端网格里查找指定坐标所处的完整 http(s) 网址（支持 `WRAPLINE` 软换行拼接）。
pub fn url_at_point<T>(term: &Term<T>, target: Point) -> Option<String> {
    use alacritty_terminal::term::cell::Flags;
    let grid = term.grid();
    let top = term.topmost_line().0;
    let bottom = term.bottommost_line().0;
    let cols = grid.columns();
    if cols == 0 || target.line.0 < top || target.line.0 > bottom {
        return None;
    }
    let last_col = Column(cols - 1);
    let mut start = target.line.0;
    let mut hops = 0usize;
    while start > top && hops < 8 {
        if grid[Line(start - 1)][last_col].flags.contains(Flags::WRAPLINE) {
            start -= 1;
            hops += 1;
        } else {
            break;
        }
    }
    let mut end = target.line.0;
    hops = 0;
    while end < bottom && hops < 8 {
        if grid[Line(end)][last_col].flags.contains(Flags::WRAPLINE) {
            end += 1;
            hops += 1;
        } else {
            break;
        }
    }

    let mut text = String::new();
    let mut target_offset = None;
    for l in start..=end {
        let row = &grid[Line(l)];
        for col in 0..cols {
            let cell = &row[Column(col)];
            if cell
                .flags
                .intersects(Flags::WIDE_CHAR_SPACER | Flags::LEADING_WIDE_CHAR_SPACER)
            {
                continue;
            }
            if l == target.line.0 && col == target.column.0 {
                target_offset = Some(text.len());
            } else if l == target.line.0
                && cell.flags.contains(Flags::WIDE_CHAR)
                && col + 1 == target.column.0
            {
                target_offset = Some(text.len());
            }
            text.push(if cell.c == '\0' { ' ' } else { cell.c });
        }
    }
    let offset = target_offset?;
    url_in_line_at(&text, offset)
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

/// 有界流式 OSC 7 / OSC 1337 工作目录嗅探器（单条缓存上限 4 KiB，零外部依赖）。
const MAX_OSC_CWD_BYTES: usize = 4096;

#[derive(Default)]
enum OscState {
    #[default]
    Idle,
    Esc,
    Body,
    BodyEsc,
}

#[derive(Default)]
pub struct OscCwdScanner {
    state: OscState,
    buf: Vec<u8>,
    overflow: bool,
    locked_host: Option<String>,
}

impl OscCwdScanner {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn feed(&mut self, bytes: &[u8], mut on_cwd: impl FnMut(String)) {
        for &b in bytes {
            match self.state {
                OscState::Idle => {
                    if b == 0x1b {
                        self.state = OscState::Esc;
                    }
                }
                OscState::Esc => {
                    if b == b']' {
                        self.buf.clear();
                        self.overflow = false;
                        self.state = OscState::Body;
                    } else if b == 0x1b {
                        self.state = OscState::Esc;
                    } else {
                        self.state = OscState::Idle;
                    }
                }
                OscState::Body => {
                    if b == 0x07 {
                        self.finish(&mut on_cwd);
                        self.state = OscState::Idle;
                    } else if b == 0x18 || b == 0x1a {
                        // CAN / SUB 终止当前控制序列，丢弃缓存。
                        self.buf.clear();
                        self.overflow = false;
                        self.state = OscState::Idle;
                    } else if b == 0x1b {
                        self.state = OscState::BodyEsc;
                    } else if !self.overflow {
                        if self.buf.len() < MAX_OSC_CWD_BYTES {
                            self.buf.push(b);
                        } else {
                            self.overflow = true;
                            self.buf.clear();
                        }
                    }
                }
                OscState::BodyEsc => {
                    if b == b'\\' {
                        self.finish(&mut on_cwd);
                        self.state = OscState::Idle;
                    } else if b == 0x18 || b == 0x1a {
                        self.buf.clear();
                        self.overflow = false;
                        self.state = OscState::Idle;
                    } else if b == b']' {
                        // 上一条 OSC 未闭合就被新 OSC 接管。
                        self.buf.clear();
                        self.overflow = false;
                        self.state = OscState::Body;
                    } else if b == 0x1b {
                        self.state = OscState::Esc;
                    } else {
                        self.state = OscState::Idle;
                    }
                }
            }
        }
    }

    fn finish(&mut self, on_cwd: &mut impl FnMut(String)) {
        if self.overflow {
            self.overflow = false;
            self.buf.clear();
            return;
        }
        let parsed = parse_osc_cwd_payload(&self.buf, &mut self.locked_host);
        self.buf.clear();
        if let Some(cwd) = parsed {
            on_cwd(cwd);
        }
    }
}

fn valid_osc7_authority(authority: &str) -> bool {
    if authority.len() > 255 {
        return false;
    }
    if authority.is_empty() {
        return true;
    }
    if authority.contains('@') {
        return false;
    }
    if let Some(inner) = authority.strip_prefix('[').and_then(|s| s.strip_suffix(']')) {
        return !inner.is_empty()
            && inner
                .bytes()
                .all(|b| b.is_ascii_hexdigit() || b == b':' || b == b'.');
    }
    authority
        .bytes()
        .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'.' | b'_'))
}

fn parse_osc_cwd_payload(payload: &[u8], locked_host: &mut Option<String>) -> Option<String> {
    let text = std::str::from_utf8(payload).ok()?;
    let raw_path = if let Some(rest) = text.strip_prefix("7;") {
        let after_scheme = rest
            .strip_prefix("file://")
            .or_else(|| rest.strip_prefix("FILE://"))?;
        let slash = after_scheme.find('/')?;
        let authority = &after_scheme[..slash];
        if !valid_osc7_authority(authority) {
            return None;
        }
        let auth_lower = authority.to_ascii_lowercase();
        if !auth_lower.is_empty() && auth_lower != "localhost" {
            match locked_host {
                None => *locked_host = Some(auth_lower),
                Some(locked) if locked != &auth_lower => return None,
                Some(_) => {}
            }
        }
        percent_decode_utf8(&after_scheme[slash..])?
    } else if let Some(rest) = text.strip_prefix("1337;CurrentDir=") {
        rest.to_string()
    } else {
        return None;
    };
    normalize_osc_cwd(&raw_path)
}

fn hex_val(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}

fn percent_decode_utf8(input: &str) -> Option<String> {
    let bytes = input.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' && i + 2 < bytes.len() {
            let hi = hex_val(bytes[i + 1])?;
            let lo = hex_val(bytes[i + 2])?;
            out.push((hi << 4) | lo);
            i += 3;
        } else {
            out.push(bytes[i]);
            i += 1;
        }
    }
    String::from_utf8(out).ok()
}

fn normalize_osc_cwd(raw: &str) -> Option<String> {
    if !raw.starts_with('/') || raw.len() > 2048 || raw.chars().any(|c| c.is_control()) {
        return None;
    }
    let trimmed = if raw.len() > 1 {
        raw.trim_end_matches('/')
    } else {
        raw
    };
    if trimmed.is_empty() {
        Some("/".into())
    } else {
        Some(trimmed.to_string())
    }
}

/// 读取光标所在行文本，跳过宽字符占位格（否则中文目录会变成 `"日 志"`）。
pub fn cursor_line_text<T: alacritty_terminal::event::EventListener>(term: &Term<T>) -> String {
    let row = term.grid().cursor.point.line;
    let cols = alacritty_terminal::grid::Dimensions::columns(term);
    let mut out = String::with_capacity(cols);
    for c in 0..cols {
        let cell = &term.grid()[row][alacritty_terminal::index::Column(c)];
        if cell.flags.intersects(
            alacritty_terminal::term::cell::Flags::WIDE_CHAR_SPACER
                | alacritty_terminal::term::cell::Flags::LEADING_WIDE_CHAR_SPACER,
        ) {
            continue;
        }
        out.push(cell.c);
    }
    out
}

/// 从回车前光标所在行提取纯 `cd` 参数（未配 OSC 7 的 Linux Shell 兜底用）。
pub fn extract_cd_arg_from_cursor_line(line: &str) -> Option<String> {
    let after_prompt = ["$ ", "# ", "% ", "> "]
        .iter()
        .filter_map(|delim| line.rfind(delim).map(|idx| &line[idx + delim.len()..]))
        .max_by_key(|tail| line.len() - tail.len());
    let cmd = after_prompt.unwrap_or(line).trim();
    if cmd.is_empty()
        || cmd.contains([';', '&', '|', '`', '>', '<'])
        || cmd.contains("$(")
    {
        return None;
    }
    if cmd == "cd" {
        return Some("~".into());
    }
    let rest = cmd.strip_prefix("cd")?.strip_prefix(char::is_whitespace)?.trim();
    if rest.is_empty() {
        return Some("~".into());
    }
    if rest == "-" {
        return None;
    }
    let was_quoted = rest.starts_with('\'') || rest.starts_with('"');
    let arg = unquote_single_shell_arg(rest)?;
    if arg.is_empty() || arg.contains('$') || arg.chars().any(|c| c.is_control()) {
        return None;
    }
    if was_quoted && (arg == "~" || arg.starts_with("~/")) {
        // 引号内的 `~/...` 在 shell 中是字面路径，加 `./` 防止被 Place::typed 当作主目录展开。
        return Some(format!("./{arg}"));
    }
    if !was_quoted && arg.starts_with('~') && arg != "~" && !arg.starts_with("~/") {
        // 不支持 `cd ~otheruser`。
        return None;
    }
    Some(arg)
}

fn unquote_single_shell_arg(raw: &str) -> Option<String> {
    let mut out = String::new();
    let mut chars = raw.chars();
    let mut quote: Option<char> = None;
    while let Some(c) = chars.next() {
        match quote {
            Some('\'') => {
                if c == '\'' {
                    quote = None;
                } else {
                    out.push(c);
                }
            }
            Some('"') => {
                if c == '"' {
                    quote = None;
                } else if c == '\\' {
                    let next = chars.next()?;
                    if matches!(next, '$' | '`' | '"' | '\\') {
                        out.push(next);
                    } else {
                        out.push('\\');
                        out.push(next);
                    }
                } else {
                    out.push(c);
                }
            }
            None => match c {
                '\'' | '"' => quote = Some(c),
                '\\' => out.push(chars.next()?),
                c if c.is_whitespace() => return None,
                _ => out.push(c),
            },
            _ => return None,
        }
    }
    if quote.is_some() {
        return None;
    }
    Some(out)
}

/// 从常见 Linux 提示符行提取当前绝对路径或 `~` 相对路径（如 `user@host:/etc$`、`[user@host /var/log]#`）。
pub fn extract_prompt_cwd_from_cursor_line(line: &str) -> Option<String> {
    let trimmed = line.trim_end();
    let body = trimmed
        .strip_suffix('$')
        .or_else(|| trimmed.strip_suffix('#'))
        .or_else(|| trimmed.strip_suffix('%'))?
        .trim_end();
    if body.is_empty() {
        return None;
    }
    let candidate = if let Some(inner) = body.strip_suffix(']') {
        let open = inner.rfind('[')?;
        let bracket = &inner[open + 1..];
        let idx = bracket.rfind(' ')?;
        &bracket[idx + 1..]
    } else if let Some(colon) = body.rfind(':') {
        let before = &body[..colon];
        let token = before.rsplit(char::is_whitespace).next().unwrap_or("");
        if !token.contains('@') {
            return None;
        }
        &body[colon + 1..]
    } else {
        return None;
    };
    let candidate = candidate.trim();
    if candidate.is_empty()
        || candidate.len() > 1024
        || candidate.chars().any(|c| c.is_control() || c.is_whitespace())
    {
        return None;
    }
    if candidate == "~" || candidate.starts_with("~/") || candidate.starts_with('/') {
        Some(candidate.to_string())
    } else {
        None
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

    #[test]
    fn url_extraction_trims_punctuation_and_blocks_unsafe_schemes() {
        let s = "查看 https://status.example.com/api_(v1)?ok=1)，以及 http://127.0.0.1:8080/health。";
        let at_https = s.find("status").unwrap();
        assert_eq!(
            url_in_line_at(s, at_https).as_deref(),
            Some("https://status.example.com/api_(v1)?ok=1")
        );
        let at_http = s.find("127.0.0.1").unwrap();
        assert_eq!(
            url_in_line_at(s, at_http).as_deref(),
            Some("http://127.0.0.1:8080/health")
        );
        assert!(url_in_line_at(s, 0).is_none());
        assert!(url_in_line_at("file:///etc/passwd", 3).is_none());
        assert!(url_in_line_at("javascript:alert(1)", 4).is_none());
        assert!(url_in_line_at("prefixhttps://example.com", 10).is_none());
        assert!(validate_external_http_url("https://example.com\n--flag").is_err());
    }

    #[test]
    fn url_at_point_joins_wrapped_lines() {
        let (cmd_tx, _cmd_rx) = mpsc::unbounded_channel();
        let (ui_tx, _ui_rx) = ui_mpsc::unbounded();
        let shared = Shared::new(TermSize { cols: 24, rows: 6 }, cmd_tx, ui_tx);
        let mut parser = alacritty_terminal::vte::ansi::Processor::<
            alacritty_terminal::vte::ansi::StdSyncHandler,
        >::new();
        let mut term = shared.term.lock();
        parser.advance(&mut *term, b"https://status.example.com/very/long/path");
        let found = url_at_point(&term, Point::new(Line(1), Column(2)));
        assert_eq!(
            found.as_deref(),
            Some("https://status.example.com/very/long/path")
        );
    }

    #[test]
    fn osc52_store_respects_toggle_and_size_limit() {
        let (cmd_tx, _cmd_rx) = mpsc::unbounded_channel();
        let (ui_tx, mut ui_rx) = ui_mpsc::unbounded();
        let shared = Shared::new(TermSize { cols: 40, rows: 10 }, cmd_tx.clone(), ui_tx);
        let listener = Listener {
            commands: Arc::new(Mutex::new(cmd_tx)),
            osc52: shared.osc52.clone(),
            ui: shared.ui.clone(),
        };
        set_live_prefs(true, false, true);
        listener.send_event(TermEvent::ClipboardStore(
            alacritty_terminal::term::ClipboardType::Clipboard,
            "blocked".into(),
        ));
        assert!(shared.take_osc52().is_none());

        set_live_prefs(true, true, true);
        listener.send_event(TermEvent::ClipboardStore(
            alacritty_terminal::term::ClipboardType::Clipboard,
            "x".repeat(MAX_OSC52_BYTES + 1),
        ));
        assert!(shared.take_osc52().is_none());

        listener.send_event(TermEvent::ClipboardStore(
            alacritty_terminal::term::ClipboardType::Clipboard,
            "hello-osc52".into(),
        ));
        assert_eq!(shared.take_osc52().as_deref(), Some("hello-osc52"));
        assert!(ui_rx.try_recv().is_ok());

        // ClipboardLoad 必须被彻底忽略，不能给远端回传任何本机剪贴板内容。
        listener.send_event(TermEvent::ClipboardLoad(
            alacritty_terminal::term::ClipboardType::Clipboard,
            Arc::new(|s: &str| s.to_string()),
        ));
        assert!(shared.take_osc52().is_none());
    }

    #[test]
    fn osc_cwd_scanner_parses_split_bel_st_utf8_and_caps_size() {
        let mut scanner = OscCwdScanner::new();
        let mut found = Vec::new();
        let mut push = |p: String| found.push(p);

        scanner.feed(b"hi\x1b]7;file://host", &mut push);
        scanner.feed(b".example.com/opt/%E6%97%A5%E5%BF%97/\x07ok", &mut push);
        scanner.feed(b"\x1b]1337;CurrentDir=/var/log\x1b\\", &mut push);
        // 超长 OSC 必须被丢弃且不影响后续正常解析。
        scanner.feed(b"\x1b]7;file://host.example.com/", &mut push);
        scanner.feed(&vec![b'a'; MAX_OSC_CWD_BYTES + 64], &mut push);
        scanner.feed(b"\x07\x1b]7;file://host.example.com/etc\x07", &mut push);
        // 含控制字符、非法 authority 或非绝对路径必须拦截。
        scanner.feed(b"\x1b]7;file://host.example.com/bad%00path\x07", &mut push);
        scanner.feed(b"\x1b]1337;CurrentDir=relative/dir\x07", &mut push);
        scanner.feed(b"\x1b]7;file://user@evil/tmp\x07", &mut push);
        scanner.feed(b"\x1b]7;file://host.example.com:22/tmp\x07", &mut push);
        // CAN / SUB 终止半截 OSC，不误吞后续正常序列。
        scanner.feed(b"\x1b]7;file://host.example.com/nope\x18\x1b]7;file://host.example.com/srv\x07", &mut push);
        // 嵌套 SSH 来自不同远端主机名的 OSC 7 应被拒绝，localhost 仍兼容。
        scanner.feed(b"\x1b]7;file://inner-other.example.com/tmp\x07", &mut push);
        scanner.feed(b"\x1b]7;file://localhost/opt\x07", &mut push);

        assert_eq!(found, vec!["/opt/日志", "/var/log", "/etc", "/srv", "/opt"]);
    }

    #[test]
    fn cursor_line_cd_and_prompt_helpers_stay_safe() {
        assert_eq!(
            extract_cd_arg_from_cursor_line("ops@web:/home/ops$ cd /etc/nginx"),
            Some("/etc/nginx".into())
        );
        assert_eq!(
            extract_cd_arg_from_cursor_line("ops@web:~$ cd"),
            Some("~".into())
        );
        assert_eq!(
            extract_cd_arg_from_cursor_line("ops@web:~$ cd 'my folder'"),
            Some("my folder".into())
        );
        assert_eq!(
            extract_cd_arg_from_cursor_line("ops@web:~$ cd '~/logs'"),
            Some("./~/logs".into())
        );
        assert_eq!(
            extract_cd_arg_from_cursor_line("ops@web:~$ cd ~other"),
            None
        );
        assert_eq!(
            extract_cd_arg_from_cursor_line("ops@web:~$ cd \"a\\nb\""),
            Some("a\\nb".into())
        );
        assert_eq!(
            extract_cd_arg_from_cursor_line("ops@web:~$ cd 日志目录"),
            Some("日志目录".into())
        );
        assert_eq!(
            extract_cd_arg_from_cursor_line("ops@web:~$ cd my\\ dir"),
            Some("my dir".into())
        );
        assert_eq!(extract_cd_arg_from_cursor_line("ops@web:~$ cd -"), None);
        assert_eq!(extract_cd_arg_from_cursor_line("ops@web:~$ cd /etc; rm -rf /tmp/x"), None);
        assert_eq!(extract_cd_arg_from_cursor_line("ops@web:~$ cd $HOME"), None);

        assert_eq!(
            extract_prompt_cwd_from_cursor_line("ops@web:/etc/nginx$ "),
            Some("/etc/nginx".into())
        );
        assert_eq!(
            extract_prompt_cwd_from_cursor_line("[ops@web /var/log]#"),
            Some("/var/log".into())
        );
        assert_eq!(
            extract_prompt_cwd_from_cursor_line("tester@box:~/run-42$"),
            Some("~/run-42".into())
        );
        assert_eq!(extract_prompt_cwd_from_cursor_line("error: /etc/nginx$"), None);
        assert_eq!(extract_prompt_cwd_from_cursor_line("plain text$"), None);
    }
}
