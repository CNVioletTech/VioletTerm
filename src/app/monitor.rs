//! 监控页：CPU、内存、网络、磁盘四块。每个会话一份，第一次点开才开始读，
//! 之后一直读到断开，切去别的页签再回来，最近 5 分钟还是连着的。

use super::*;
use crate::{
    copy,
    i18n::{self, Lang},
    monitor::{self, Disk, EVERY, News, Reading, Trouble},
    ssh::Link,
    theme::{self, Palette},
};
use files::{amount, size};
use gpui::{
    Bounds, Div, FontWeight, LineCap, LineJoin, PathBuilder, PathStyle, Pixels, StrokeOptions,
    TextAlign, TextRun, canvas, fill, point, rgba, size as area,
};
use gpui_component::{Sizable as _, spinner::Spinner};
use std::collections::VecDeque;

/// 图上画多长时间，单位秒。
const SPAN: f64 = 300.;
/// 磁盘用到百分之几就提醒。
const NEARLY_FULL: u8 = 80;
/// 读着读着没回应了，自己再试几次。
const RETRIES: usize = 3;
/// 两次相隔超过这么多秒，曲线就断开，中间那段没读到，不能连成直线。
const GAP: f64 = 15.;

/// 曲线上的一个点。时间用服务器的开机秒数，网络慢也不会把图拉歪。
struct Dot {
    at: f64,
    cpu: Option<f32>,
    memory: f32,
    speed: Option<[u64; 2]>,
}

pub(super) struct Monitor {
    /// 没连上时是 None。
    link: Option<Arc<Link>>,
    system: SharedString,
    now: Option<Reading>,
    past: VecDeque<Dot>,
    trouble: Option<Trouble>,
    /// 服务器没回应，正在自己重试，图上是旧的。
    stale: bool,
    watching: Option<Task<()>>,
}

impl Monitor {
    pub fn new() -> Self {
        Self {
            link: None,
            system: "".into(),
            now: None,
            past: VecDeque::new(),
            trouble: None,
            stale: false,
            watching: None,
        }
    }

    pub fn connected(&mut self, link: Arc<Link>) {
        if self
            .link
            .as_ref()
            .is_some_and(|cur| Arc::ptr_eq(cur, &link))
        {
            return;
        }
        self.link = Some(link);
    }

    /// 放手，连接才断得开。图留着给人看。
    pub fn disconnected(&mut self) {
        self.link = None;
        self.watching = None;
        self.trouble = None;
        self.stale = false;
    }

    /// 页面露出来了：还没开始读就开始。
    pub fn shown(&mut self, cx: &mut Context<Self>) {
        if self.watching.is_none() && self.trouble.is_none() {
            self.start(cx);
        }
    }

    pub fn start(&mut self, cx: &mut Context<Self>) {
        let Some(link) = self.link.clone() else {
            return;
        };
        self.trouble = None;
        self.watching = Some(cx.spawn(async move |this, cx| {
            // 一次都没读到过的不重试，直接说。
            let mut left = 0;
            loop {
                let (tell, mut news) = ui_mpsc::unbounded();
                let watching = monitor::watch(link.clone(), tell);
                while let Some(news) = news.next().await {
                    if matches!(news, News::Reading(_)) {
                        left = RETRIES;
                    }
                    if this.update(cx, |this, cx| this.heard(news, cx)).is_err() {
                        return;
                    }
                }
                let why = watching.await.unwrap_or(Trouble::Lost);
                let again = why == Trouble::Silent && left > 0;
                let told = this.update(cx, |this, cx| {
                    this.stale = again;
                    if !again {
                        this.trouble = Some(why).filter(|why| *why != Trouble::Lost);
                        this.watching = None;
                    }
                    cx.notify();
                });
                if told.is_err() || !again {
                    return;
                }
                left -= 1;
                cx.background_executor().timer(EVERY).await;
            }
        }));
        cx.notify();
    }

    fn heard(&mut self, news: News, cx: &mut Context<Self>) {
        match news {
            News::System(name) => self.system = name.into(),
            News::Reading(now) => {
                self.stale = false;
                self.add(now)
            }
        }
        cx.notify();
    }

    fn add(&mut self, now: Reading) {
        // 时间倒着走，说明服务器重启过，前面的接不上了。
        if self.past.back().is_some_and(|last| last.at > now.uptime) {
            self.past.clear();
        }
        self.past.push_back(Dot {
            at: now.uptime,
            cpu: now.cpu,
            memory: now.memory.part(),
            speed: now.net.as_ref().and_then(|net| net.speed),
        });
        while self.past.front().is_some_and(|dot| now.uptime - dot.at > SPAN) {
            self.past.pop_front();
        }
        self.now = Some(now);
    }

    pub fn trouble(&self) -> Option<Trouble> {
        self.trouble
    }

    /// 一条曲线：离现在多少秒、多高（0 到 1）。空着的地方断开。
    fn line(&self, height: impl Fn(&Dot) -> Option<f32>) -> Vec<Vec<(f32, f32)>> {
        let end = self.past.back().map_or(0., |dot| dot.at);
        let mut pieces = vec![Vec::new()];
        let mut before = end;
        for dot in &self.past {
            if dot.at - before > GAP {
                pieces.push(Vec::new());
            }
            before = dot.at;
            match height(dot) {
                Some(height) => {
                    let piece = pieces.last_mut().expect("至少有一段");
                    piece.push(((1. - (end - dot.at) / SPAN) as f32, height.clamp(0., 1.)));
                }
                None if pieces.last().is_some_and(Vec::is_empty) => {}
                None => pieces.push(Vec::new()),
            }
        }
        pieces.retain(|piece| !piece.is_empty());
        pieces
    }

    fn cpu(&self, p: &'static Palette, now: &Reading) -> Div {
        let about = match i18n::live() {
            Lang::ZhCn => format!("{} 核 · 负载 {}", now.cores, now.load.join(" / ")),
            Lang::En => format!("{} cores · Load {}", now.cores, now.load.join(" / ")),
        };
        let line = Line { color: p.chart_cpu, filled: true, pieces: self.line(|dot| dot.cpu) };
        block(p, "cpu", "CPU", about, big(p, now.cpu)).child(chart(p, PERCENT.map(Into::into), vec![line]))
    }

    fn memory(&self, p: &'static Palette, now: &Reading) -> Div {
        let about = match i18n::live() {
            Lang::ZhCn => format!("已用 {}，共 {}", size(now.memory.used), size(now.memory.total)),
            Lang::En => format!("{} / {}", size(now.memory.used), size(now.memory.total)),
        };
        let pieces = self.line(|dot| Some(dot.memory));
        let line = Line { color: p.chart_mem, filled: true, pieces };
        block(p, "memory-stick", i18n::tr("内存", "Memory"), about, big(p, Some(now.memory.part())))
            .child(chart(p, PERCENT.map(Into::into), vec![line]))
    }

    fn network(&self, p: &'static Palette, now: &Reading) -> Div {
        let most = self.past.iter().filter_map(|dot| dot.speed).flatten().max();
        let top = ceiling(most.unwrap_or(0));
        let line = |which: usize, color, filled| Line {
            color,
            filled,
            pieces: self.line(|dot| Some((dot.speed?[which] as f64 / top as f64) as f32)),
        };
        let speed = now.net.as_ref().and_then(|net| net.speed);
        let value = |label: &'static str, which: usize, color: u32| {
            let speed = speed.map_or("—".into(), |speed| format!("{}/s", size(speed[which])));
            row()
                .flex_none()
                .gap(px(6.))
                .child(div().w(px(12.)).h(px(3.)).rounded(px(2.)).bg(rgb(color)))
                .child(text(label, 12., p.text_2))
                .child(text(speed, 13., p.text).font_weight(FontWeight::SEMIBOLD))
        };
        let right = row()
            .flex_none()
            .gap(px(18.))
            .child(value(i18n::tr("收", "Rx"), 0, p.chart_rx))
            .child(value(i18n::tr("发", "Tx"), 1, p.chart_tx));
        let name = now
            .net
            .as_ref()
            .map_or_else(|| i18n::tr("没找到网卡", "No NIC found").into(), |net| net.name.clone());
        block(p, "network", i18n::tr("网络", "Network"), name, right).child(chart(
            p,
            [format!("{}/s", round(top)).into(), format!("{}/s", round(top / 2)).into(), "0".into()],
            vec![line(0, p.chart_rx, true), line(1, p.chart_tx, false)],
        ))
    }

    fn disks(&self, p: &'static Palette, now: &Reading) -> Div {
        let about = match i18n::live() {
            Lang::ZhCn => format!("{} 个挂载点", now.disks.len()),
            Lang::En => {
                let n = now.disks.len();
                if n == 1 { "1 mount".into() } else { format!("{n} mounts") }
            }
        };
        block(p, "hard-drive", i18n::tr("磁盘", "Disks"), about, div()).child(
            col()
                .id("disks")
                .flex_1()
                .min_h_0()
                .overflow_y_scroll()
                .pt(px(18.))
                .gap(px(22.))
                .children(now.disks.iter().map(|d| disk(p, d))),
        )
    }
}

impl Render for Monitor {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let p = theme::current(cx);
        let c = copy::get();
        let page = col().size_full().bg(rgb(p.page));
        let Some(now) = &self.now else {
            let page = page.items_center().justify_center();
            if self.link.is_none() {
                return page.child(text(c.monitor_needs_host, 13., p.text_2));
            }
            return page.child(
                row()
                    .gap(px(8.))
                    .child(Spinner::new().small())
                    .child(text(i18n::tr("正在读取", "Loading…"), 13., p.text_2)),
            );
        };
        let about = match i18n::live() {
            Lang::ZhCn => format!("{} · 已运行 {}", self.system, lasted(now.uptime)),
            Lang::En => format!("{} · Up {}", self.system, lasted(now.uptime)),
        };
        let pair = || row().flex_1().min_h_0().items_stretch().gap(px(12.));
        page.px(px(12.))
            .pb(px(12.))
            .child(
                row()
                    .flex_none()
                    .h(px(42.))
                    .px(px(4.))
                    .gap(px(10.))
                    .child(
                        text(i18n::tr("最近 5 分钟", "Last 5 minutes"), 13.5, p.text)
                            .flex_none()
                            .font_weight(FontWeight::SEMIBOLD),
                    )
                    .child(text(about, 12., p.text_3).flex_1().min_w_0().truncate())
                    .child(if self.stale {
                        text(c.monitor_stale, 12., p.warn_text).flex_none()
                    } else {
                        text(c.monitor_note, 12., p.text_3).flex_none()
                    }),
            )
            .child(
                col()
                    .flex_1()
                    .min_h_0()
                    .gap(px(12.))
                    .child(pair().child(self.cpu(p, now)).child(self.memory(p, now)))
                    .child(pair().child(self.network(p, now)).child(self.disks(p, now))),
            )
    }
}

fn block(
    p: &Palette,
    sign: &str,
    name: &'static str,
    about: impl Into<SharedString>,
    right: impl IntoElement,
) -> Div {
    card(p).flex_1().min_w_0().min_h_0().pt(px(14.)).px(px(16.)).pb(px(12.)).child(
        row()
            .flex_none()
            .h(px(26.))
            .gap(px(8.))
            .child(icon(sign, 17., p.text_2))
            .child(text(name, 13.5, p.text).flex_none().font_weight(FontWeight::SEMIBOLD))
            .child(text(about, 12., p.text_3).flex_1().min_w_0().pl(px(4.)).truncate())
            .child(right),
    )
}

/// 右上角的大百分比。
fn big(p: &Palette, part: Option<f32>) -> Div {
    let value = part.map_or("—".into(), |part| format!("{:.0}%", part * 100.));
    text(value, 20., p.text).flex_none().font_weight(FontWeight::SEMIBOLD)
}

fn disk(p: &Palette, disk: &Disk) -> Div {
    let full = disk.percent >= NEARLY_FULL;
    let usage = disk.usage;
    col()
        .flex_none()
        .gap(px(7.))
        .child(
            row()
                .gap(px(8.))
                .child(text(disk.at.clone(), 12.5, p.text).font_family(MONO).min_w_0().truncate())
                .child(text(disk.source.clone(), 11.5, p.text_3).flex_1().min_w_0().truncate())
                .when(full, |this| {
                    this.child(icon("triangle-alert", 14., p.warn_text))
                        .child(text(i18n::tr("快满了", "Low space"), 12., p.warn_text).flex_none())
                })
                .child(text(amount(usage.used, usage.total), 12., p.text_3).flex_none())
                .child(
                    text(format!("{}%", disk.percent), 12.5, p.text)
                        .flex_none()
                        .w(px(36.))
                        .text_right()
                        .font_weight(FontWeight::MEDIUM),
                ),
        )
        .child(
            div().h(px(6.)).rounded(px(3.)).overflow_hidden().bg(rgb(p.chart_track)).child(
                div()
                    .h_full()
                    .rounded(px(3.))
                    .w(gpui::relative(f32::from(disk.percent.min(100)) / 100.))
                    .bg(rgb(if full { p.warn } else { p.chart_cpu })),
            ),
        )
}

/// `12 天 4 小时`、`4 小时 28 分钟`、`28 分钟`。
fn lasted(seconds: f64) -> String {
    let minutes = seconds as u64 / 60;
    let (days, hours, minutes) = (minutes / 1440, minutes / 60 % 24, minutes % 60);
    match i18n::live() {
        Lang::ZhCn => match (days, hours) {
            (0, 0) => format!("{minutes} 分钟"),
            (0, _) => format!("{hours} 小时 {minutes} 分钟"),
            _ => format!("{days} 天 {hours} 小时"),
        },
        Lang::En => match (days, hours) {
            (0, 0) => format!("{minutes}m"),
            (0, _) => format!("{hours}h {minutes}m"),
            _ => format!("{days}d {hours}h"),
        },
    }
}

/// 网速图最上面那条线是多少：翻倍着往上找，刻度才总是整数。
fn ceiling(most: u64) -> u64 {
    most.clamp(1024, 1 << 50).next_power_of_two()
}

/// 整数带单位，只给 `ceiling` 出来的数用：`512 KB`、`8 MB`。
fn round(bytes: u64) -> String {
    let unit = bytes.max(1).ilog2() / 10;
    format!("{} {}", bytes >> (unit * 10), ["B", "KB", "MB", "GB", "TB", "PB"][unit as usize])
}

const PERCENT: [&str; 3] = ["100%", "50%", "0"];

struct Line {
    color: u32,
    /// 下面铺一层浅色。
    filled: bool,
    pieces: Vec<Vec<(f32, f32)>>,
}

/// 5 分钟的曲线图。marks 是最上、中间、最下三条线的刻度。
fn chart(p: &'static Palette, marks: [SharedString; 3], lines: Vec<Line>) -> Div {
    let paint = move |bounds: Bounds<Pixels>, _, window: &mut Window, cx: &mut App| {
        let font = window.text_style().font();
        let mut label = |content: SharedString| {
            let run = TextRun {
                len: content.len(),
                font: font.clone(),
                color: rgb(p.text_3).into(),
                background_color: None,
                underline: None,
                strikethrough: None,
            };
            window.text_system().shape_line(content, px(11.), &[run], None)
        };
        let marks = marks.map(&mut label);
        let times = [
            i18n::tr("5 分钟前", "5m ago"),
            "4",
            "3",
            "2",
            "1",
            i18n::tr("现在", "Now"),
        ]
        .map(|time| label(time.into()));

        let widest = marks.iter().map(|mark| mark.width).fold(px(38.), Pixels::max);
        let (left, right) = (bounds.left() + widest + px(8.), bounds.right() - px(6.));
        let (top, bottom) = (bounds.top() + px(8.), bounds.bottom() - px(22.));
        let (width, height) = (right - left, bottom - top);
        if width <= px(0.) || height <= px(0.) {
            return;
        }
        let tall = px(16.);
        for (index, mark) in marks.iter().enumerate() {
            let y = top + height * (index as f32 / 2.);
            let line = Bounds::new(point(left, y - px(0.5)), area(width, px(1.)));
            window.paint_quad(fill(line, rgb(p.chart_grid)));
            let at = point(left - px(8.) - mark.width, y - tall / 2.);
            let _ = mark.paint(at, tall, TextAlign::Left, None, window, cx);
        }
        for (index, time) in times.iter().enumerate() {
            // 头尾两个字贴着边，中间的居中对着刻度。
            let back = [0., 0.5, 0.5, 0.5, 0.5, 1.][index];
            let x = left + width * (index as f32 / 5.) - time.width * back;
            let _ = time.paint(point(x, bottom + px(6.)), tall, TextAlign::Left, None, window, cx);
        }

        let place = |&(x, y): &(f32, f32)| point(left + width * x, bottom - height * y);
        for line in &lines {
            for piece in &line.pieces {
                draw(piece.iter().map(place).collect(), line, bottom, window);
            }
        }
        // 圆点最后画，不被另一条线压住。
        for line in &lines {
            if let Some(end) = line.pieces.last().and_then(|piece| piece.last()).filter(|end| end.0 >= 1.) {
                dot(place(end), line.color, p.card, window);
            }
        }
    };
    div().flex_1().min_h_0().pt(px(8.)).child(canvas(|_, _, _| (), paint).size_full())
}

fn draw(points: Vec<gpui::Point<Pixels>>, line: &Line, bottom: Pixels, window: &mut Window) {
    let [first, .., last] = points[..] else {
        return;
    };
    let trace = |path: &mut PathBuilder| {
        path.move_to(first);
        points[1..].iter().for_each(|at| path.line_to(*at));
    };
    if line.filled {
        let mut under = PathBuilder::fill();
        trace(&mut under);
        under.line_to(point(last.x, bottom));
        under.line_to(point(first.x, bottom));
        under.close();
        if let Ok(under) = under.build() {
            window.paint_path(under, rgba(line.color << 8 | 0x1f));
        }
    }
    let mut path = PathBuilder::stroke(px(2.)).with_style(PathStyle::Stroke(StrokeOptions {
        line_width: 2.,
        line_cap: LineCap::Round,
        line_join: LineJoin::Round,
        ..Default::default()
    }));
    trace(&mut path);
    if let Ok(path) = path.build() {
        window.paint_path(path, rgb(line.color));
    }
}

/// 最新的那个点，外面留一圈卡片底色。
fn dot(at: gpui::Point<Pixels>, color: u32, ring: u32, window: &mut Window) {
    for (radius, color) in [(5., ring), (3., color)] {
        let corner = point(at.x - px(radius), at.y - px(radius));
        let circle = Bounds::new(corner, area(px(radius * 2.), px(radius * 2.)));
        window.paint_quad(fill(circle, rgb(color)).corner_radii(px(radius)));
    }
}

/// 给验收用：不连服务器，直接塞进 5 分钟的数。
#[cfg(feature = "selftest")]
impl Monitor {
    pub fn pretend(&mut self, system: &str, readings: Vec<Reading>) {
        self.system = system.to_string().into();
        readings.into_iter().for_each(|reading| self.add(reading));
    }

    pub fn now(&self) -> Option<&Reading> {
        self.now.as_ref()
    }

    pub fn dots(&self) -> usize {
        self.past.len()
    }

    /// 不再读了，画面停在现在的样子。
    pub fn freeze(&mut self) {
        self.watching = None;
    }

    pub fn is_stale(&self) -> bool {
        self.stale
    }

    pub fn is_watching(&self) -> bool {
        self.watching.is_some()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::monitor::{Net, Usage};

    fn reading(at: f64, cpu: Option<f32>) -> Reading {
        let net = Net { name: "eth0".into(), speed: cpu.map(|_| [1, 2]) };
        let memory = Usage { used: 1, total: 4 };
        Reading { uptime: at, cpu, memory, net: Some(net), ..Default::default() }
    }

    #[test]
    fn only_the_last_five_minutes_are_kept() {
        let mut monitor = Monitor::new();
        monitor.add(reading(1000., None));
        for beat in 1..=150 {
            monitor.add(reading(1000. + beat as f64 * 3., Some(0.5)));
        }
        assert_eq!(monitor.past.len(), 101);
        let line = monitor.line(|dot| dot.cpu);
        assert_eq!(line.len(), 1);
        assert_eq!((line[0][0], line[0][100]), ((0., 0.5), (1., 0.5)));

        // 重启以后从头画。
        monitor.add(reading(5., None));
        assert_eq!(monitor.past.len(), 1);
        assert!(monitor.line(|dot| dot.cpu).is_empty());
    }

    #[test]
    fn missing_numbers_leave_a_gap() {
        let mut monitor = Monitor::new();
        for (at, cpu) in [(0., None), (3., Some(0.1)), (6., None), (9., None), (12., Some(0.2))] {
            monitor.add(reading(at, cpu));
        }
        let lengths: Vec<_> = monitor.line(|dot| dot.cpu).iter().map(Vec::len).collect();
        assert_eq!(lengths, [1, 1]);
        assert_eq!(monitor.line(|dot| Some(dot.memory))[0].len(), 5);

        // 服务器卡了一阵，那段没读到，内存也不能连成一条直线。
        monitor.add(reading(60., None));
        monitor.add(reading(63., Some(0.3)));
        let lengths: Vec<_> = monitor.line(|dot| Some(dot.memory)).iter().map(Vec::len).collect();
        assert_eq!(lengths, [5, 2]);
    }

    #[test]
    fn numbers_read_like_the_drafts() {
        assert_eq!(lasted(1_052_880.5), "12 天 4 小时");
        assert_eq!(lasted(16_100.), "4 小时 28 分钟");
        assert_eq!(lasted(59.), "0 分钟");
        let mark = |most| (round(ceiling(most)), round(ceiling(most) / 2));
        assert_eq!(mark(6_500_000), ("8 MB".into(), "4 MB".into()));
        assert_eq!(mark(1_000_000), ("1 MB".into(), "512 KB".into()));
        assert_eq!(mark(0), ("1 KB".into(), "512 B".into()));
        assert_eq!(round(ceiling(u64::MAX)), "1 PB");
    }
}
