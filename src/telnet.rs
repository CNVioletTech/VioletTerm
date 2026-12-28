//! Telnet 协议客户端（RFC 854 / 855 / 857 / 858 / 1073 NAWS / 1091 TTYPE / 1143）。
//! 复用现有 `tokio` 异步 TCP 与 SOCKS5 / HTTP CONNECT 代理层，零新增外部依赖。
//! 对界面暴露与 SSH 相同的 Command / Event / Shared 终端通道。

use crate::{
    i18n::{self, Lang},
    proxy::{self, ProxyError, ProxyTarget},
    ssh::{Command, Event, Failure, runtime},
    store::normalize_addr,
    term::{Shared, TermSize},
};
use alacritty_terminal::vte::ansi::{Processor, StdSyncHandler};
use futures::channel::mpsc as ui_mpsc;
use std::{collections::VecDeque, sync::Arc, time::Duration};
use tokio::{
    io::{AsyncReadExt as _, AsyncWriteExt as _},
    net::{TcpStream, tcp::OwnedWriteHalf},
    sync::mpsc,
};

const PATIENCE: u64 = if cfg!(test) { 2 } else { 15 };
const WRITE_TIMEOUT: Duration = Duration::from_secs(10);
const MAX_SUBNEG: usize = 1024;

// RFC 854 命令字节
const SE: u8 = 240;
const SB: u8 = 250;
const WILL: u8 = 251;
const WONT: u8 = 252;
const DO: u8 = 253;
const DONT: u8 = 254;
const IAC: u8 = 255;

// 常用选项
const OPT_BINARY: u8 = 0;
const OPT_ECHO: u8 = 1;
const OPT_SGA: u8 = 3;
const OPT_TTYPE: u8 = 24;
const OPT_NAWS: u8 = 31;

// TTYPE 子协商字节
const TTYPE_IS: u8 = 0;
const TTYPE_SEND: u8 = 1;

#[derive(Clone)]
pub struct TelnetTarget {
    pub addr: String,
    pub port: u16,
    pub proxy: Option<ProxyTarget>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum OptState {
    Inactive,
    /// 本端已主动发起协商，等待对方确认；收到确认后直接转 Active 不重复回包（RFC 1143）。
    Offered,
    Active,
    Refused,
}

#[derive(Debug)]
enum ParseState {
    Data,
    /// 非二进制模式下刚收到 `\r`，若紧跟 `0x00` 则按 RFC 854 吞掉填充 NUL。
    Cr,
    Iac,
    Will,
    Wont,
    Do,
    Dont,
    /// 刚收到 `IAC SB`，等待子协商选项字节（避免与 `OPT_BINARY == 0` 混淆）。
    SubnegOpt,
    Subneg { opt: u8, buf: Vec<u8>, overflow: bool },
    SubnegIac { opt: u8, buf: Vec<u8>, overflow: bool },
}

/// 有状态的 RFC 854/855/1143 Telnet 协商与字节流解析器：
/// - 正确处理跨 TCP 分包的 IAC 指令与子协商；
/// - 跟踪每个选项状态（含 Offered）避免重复回包和协商死循环；
/// - 响应 NAWS（终端宽高同步）、TTYPE（xterm-256color）、ECHO、SGA 与 BINARY。
pub struct TelnetParser {
    state: ParseState,
    remote: [OptState; 256],
    local: [OptState; 256],
    size: TermSize,
}

impl TelnetParser {
    pub fn new(size: TermSize) -> Self {
        Self {
            state: ParseState::Data,
            remote: [OptState::Inactive; 256],
            local: [OptState::Inactive; 256],
            size,
        }
    }

    /// 生成连接建立后本端主动发起的初始协商，并同步记入状态机，防止收到对方确认后再重复回包。
    pub fn init_negotiation(&mut self) -> Vec<u8> {
        let mut out = Vec::with_capacity(12);
        if self.remote[OPT_SGA as usize] == OptState::Inactive {
            self.remote[OPT_SGA as usize] = OptState::Offered;
            out.extend_from_slice(&[IAC, DO, OPT_SGA]);
        }
        for opt in [OPT_SGA, OPT_NAWS, OPT_TTYPE] {
            if self.local[opt as usize] == OptState::Inactive {
                self.local[opt as usize] = OptState::Offered;
                out.extend_from_slice(&[IAC, WILL, opt]);
            }
        }
        out
    }

    pub fn naws_enabled(&self) -> bool {
        self.local[OPT_NAWS as usize] == OptState::Active
    }

    pub fn binary_tx(&self) -> bool {
        self.local[OPT_BINARY as usize] == OptState::Active
    }

    pub fn remote_binary(&self) -> bool {
        self.remote[OPT_BINARY as usize] == OptState::Active
    }

    pub fn remote_sga(&self) -> bool {
        self.remote[OPT_SGA as usize] == OptState::Active
    }

    pub fn set_size(&mut self, size: TermSize) -> Option<Vec<u8>> {
        self.size = size;
        self.naws_enabled().then(|| encode_naws(size))
    }

    /// 喂入从网络读到的原始字节，返回 `(给终端显示的数据字节, 需要回给服务器的协商指令字节)`。
    pub fn feed(&mut self, incoming: &[u8]) -> (Vec<u8>, Vec<u8>) {
        let mut display = Vec::with_capacity(incoming.len());
        let mut reply = Vec::new();

        for &b in incoming {
            let next = match std::mem::replace(&mut self.state, ParseState::Data) {
                ParseState::Data => {
                    if b == IAC {
                        ParseState::Iac
                    } else if b == b'\r' && !self.remote_binary() {
                        display.push(b'\r');
                        ParseState::Cr
                    } else {
                        display.push(b);
                        ParseState::Data
                    }
                }
                ParseState::Cr => {
                    if b == 0 {
                        // RFC 854: NVT 模式下 CR NUL 表示单个 CR，吞掉 NUL。
                        ParseState::Data
                    } else if b == IAC {
                        ParseState::Iac
                    } else if b == b'\r' && !self.remote_binary() {
                        display.push(b'\r');
                        ParseState::Cr
                    } else {
                        display.push(b);
                        ParseState::Data
                    }
                }
                ParseState::Iac => match b {
                    IAC => {
                        display.push(IAC);
                        ParseState::Data
                    }
                    WILL => ParseState::Will,
                    WONT => ParseState::Wont,
                    DO => ParseState::Do,
                    DONT => ParseState::Dont,
                    SB => ParseState::SubnegOpt,
                    _ => ParseState::Data,
                },
                ParseState::Will => {
                    self.handle_will(b, &mut reply);
                    ParseState::Data
                }
                ParseState::Wont => {
                    self.handle_wont(b, &mut reply);
                    ParseState::Data
                }
                ParseState::Do => {
                    self.handle_do(b, &mut reply);
                    ParseState::Data
                }
                ParseState::Dont => {
                    self.handle_dont(b, &mut reply);
                    ParseState::Data
                }
                ParseState::SubnegOpt => match b {
                    IAC => ParseState::Iac,
                    opt => ParseState::Subneg {
                        opt,
                        buf: Vec::new(),
                        overflow: false,
                    },
                },
                ParseState::Subneg { opt, mut buf, mut overflow } => {
                    if b == IAC {
                        ParseState::SubnegIac { opt, buf, overflow }
                    } else {
                        if buf.len() < MAX_SUBNEG {
                            buf.push(b);
                        } else {
                            overflow = true;
                        }
                        ParseState::Subneg { opt, buf, overflow }
                    }
                }
                ParseState::SubnegIac { opt, mut buf, mut overflow } => match b {
                    SE => {
                        if !overflow {
                            self.handle_subneg(opt, &buf, &mut reply);
                        }
                        ParseState::Data
                    }
                    IAC => {
                        if buf.len() < MAX_SUBNEG {
                            buf.push(IAC);
                        } else {
                            overflow = true;
                        }
                        ParseState::Subneg { opt, buf, overflow }
                    }
                    // 对端在子协商中途插入新命令时正确转入对应协商状态，不把选项字节漏进终端。
                    WILL => ParseState::Will,
                    WONT => ParseState::Wont,
                    DO => ParseState::Do,
                    DONT => ParseState::Dont,
                    SB => ParseState::SubnegOpt,
                    _ => ParseState::Data,
                },
            };
            self.state = next;
        }

        (display, reply)
    }

    fn handle_will(&mut self, opt: u8, reply: &mut Vec<u8>) {
        let slot = &mut self.remote[opt as usize];
        let want = matches!(opt, OPT_ECHO | OPT_SGA | OPT_BINARY);
        if want {
            match *slot {
                OptState::Offered => *slot = OptState::Active,
                OptState::Active => {}
                OptState::Inactive | OptState::Refused => {
                    *slot = OptState::Active;
                    reply.extend_from_slice(&[IAC, DO, opt]);
                }
            }
        } else if *slot != OptState::Refused {
            *slot = OptState::Refused;
            reply.extend_from_slice(&[IAC, DONT, opt]);
        }
    }

    fn handle_wont(&mut self, opt: u8, reply: &mut Vec<u8>) {
        let slot = &mut self.remote[opt as usize];
        if *slot == OptState::Active {
            *slot = OptState::Inactive;
            reply.extend_from_slice(&[IAC, DONT, opt]);
        } else {
            *slot = OptState::Inactive;
        }
    }

    fn handle_do(&mut self, opt: u8, reply: &mut Vec<u8>) {
        let slot = &mut self.local[opt as usize];
        let supported = matches!(opt, OPT_SGA | OPT_BINARY | OPT_TTYPE | OPT_NAWS);
        if supported {
            let entering = match *slot {
                OptState::Offered => {
                    *slot = OptState::Active;
                    true
                }
                OptState::Active => false,
                OptState::Inactive | OptState::Refused => {
                    *slot = OptState::Active;
                    reply.extend_from_slice(&[IAC, WILL, opt]);
                    true
                }
            };
            if entering && opt == OPT_NAWS {
                reply.extend_from_slice(&encode_naws(self.size));
            }
        } else if *slot != OptState::Refused {
            *slot = OptState::Refused;
            reply.extend_from_slice(&[IAC, WONT, opt]);
        }
    }

    fn handle_dont(&mut self, opt: u8, reply: &mut Vec<u8>) {
        let slot = &mut self.local[opt as usize];
        if *slot == OptState::Active {
            *slot = OptState::Inactive;
            reply.extend_from_slice(&[IAC, WONT, opt]);
        } else {
            *slot = OptState::Inactive;
        }
    }

    fn handle_subneg(&self, opt: u8, buf: &[u8], reply: &mut Vec<u8>) {
        if opt == OPT_TTYPE
            && self.local[OPT_TTYPE as usize] == OptState::Active
            && buf == [TTYPE_SEND]
        {
            reply.extend_from_slice(&[IAC, SB, OPT_TTYPE, TTYPE_IS]);
            reply.extend_from_slice(b"xterm-256color");
            reply.extend_from_slice(&[IAC, SE]);
        }
    }
}

/// 编码 RFC 1073 NAWS 子协商帧，并对宽高里的 0xFF 做 IAC 双写转义。
pub fn encode_naws(size: TermSize) -> Vec<u8> {
    let cols = size.cols.clamp(1, u16::MAX as usize) as u16;
    let rows = size.rows.clamp(1, u16::MAX as usize) as u16;
    let mut out = Vec::with_capacity(13);
    out.extend_from_slice(&[IAC, SB, OPT_NAWS]);
    for b in cols.to_be_bytes().into_iter().chain(rows.to_be_bytes()) {
        out.push(b);
        if b == IAC {
            out.push(IAC);
        }
    }
    out.extend_from_slice(&[IAC, SE]);
    out
}

/// 编码用户发往 Telnet 服务器的按键字节（RFC 854 / RFC 1123 §3.3.1）：
/// - 所有 0xFF 双写转义为 IAC IAC；
/// - 字符交互模式（SGA 激活且非二进制）下裸 `\r` 编成 `CR NUL` (`\r\0`)，避免交换机/telnetd 误判双回车；
/// - NVT 行模式（SGA 未激活且非二进制）下裸 `\r` 编成 `CR LF` (`\r\n`)；
/// - 二进制模式下原样透传 `\r`。
pub fn escape_telnet_input(bytes: &[u8], binary: bool, sga: bool) -> Vec<u8> {
    let mut out = Vec::with_capacity(bytes.len() + 4);
    for (i, &b) in bytes.iter().enumerate() {
        if b == IAC {
            out.push(IAC);
            out.push(IAC);
        } else if !binary && b == b'\r' {
            out.push(b'\r');
            let next = bytes.get(i + 1).copied();
            if next != Some(b'\n') && next != Some(0) {
                out.push(if sga { 0 } else { b'\n' });
            }
        } else {
            out.push(b);
        }
    }
    out
}

fn map_proxy_error(err: ProxyError) -> Failure {
    match err {
        ProxyError::Auth => Failure::ProxyAuth,
        other => Failure::Proxy(other.to_string()),
    }
}

async fn dial_tcp(target: &TelnetTarget) -> Result<TcpStream, Failure> {
    let addr = normalize_addr(&target.addr);
    let timeout = Duration::from_secs(PATIENCE);
    let stream = if let Some(proxy_cfg) = &target.proxy {
        let proxy_cfg = proxy_cfg.clone();
        match tokio::time::timeout(timeout, proxy::connect(&proxy_cfg, &addr, target.port)).await {
            Ok(Ok(stream)) => stream,
            Ok(Err(err)) => return Err(map_proxy_error(err)),
            Err(_) => {
                return Err(Failure::Proxy(match i18n::live() {
                    Lang::ZhCn => format!("通过代理连接超时（等了 {PATIENCE} 秒没有回应）"),
                    Lang::En => format!("Connection via proxy timed out after {PATIENCE} seconds"),
                }));
            }
        }
    } else {
        match tokio::time::timeout(timeout, TcpStream::connect((addr.as_str(), target.port))).await
        {
            Ok(Ok(stream)) => stream,
            Ok(Err(err)) => return Err(Failure::Connect(err.to_string())),
            Err(_) => {
                return Err(Failure::Connect(match i18n::live() {
                    Lang::ZhCn => format!("等了 {PATIENCE} 秒没有回应"),
                    Lang::En => format!("Timed out after {PATIENCE} seconds with no response"),
                }));
            }
        }
    };
    let _ = stream.set_nodelay(true);
    Ok(stream)
}

enum WriteOutcome {
    Ok,
    Closed,
    Err(String),
}

/// 带超时且可被 Command::Close 中断的写入，防止半开连接或恶意发包把会话永远卡死。
/// 写入期间到达的输入或缩放命令会暂存进 `pending`，写完后按序继续处理，绝不静默丢弃。
async fn write_bounded(
    writer: &mut OwnedWriteHalf,
    data: &[u8],
    commands_rx: &mut mpsc::UnboundedReceiver<Command>,
    pending: &mut VecDeque<Command>,
) -> WriteOutcome {
    if data.is_empty() {
        return WriteOutcome::Ok;
    }
    tokio::select! {
        res = tokio::time::timeout(WRITE_TIMEOUT, writer.write_all(data)) => match res {
            Ok(Ok(())) => WriteOutcome::Ok,
            Ok(Err(err)) => WriteOutcome::Err(err.to_string()),
            Err(_) => WriteOutcome::Err(
                i18n::tr("发送超时，连接可能已中断", "Send timed out; connection may have been lost")
                    .into(),
            ),
        },
        _ = wait_close(commands_rx, pending) => WriteOutcome::Closed,
    }
}

/// 启动一条 Telnet 会话。
pub fn connect(
    target: TelnetTarget,
    shared: Arc<Shared>,
    mut commands_rx: mpsc::UnboundedReceiver<Command>,
    ui: ui_mpsc::UnboundedSender<Event>,
) {
    runtime().spawn(async move {
        let mut pending: VecDeque<Command> = VecDeque::new();
        let stream = tokio::select! {
            res = dial_tcp(&target) => match res {
                Ok(stream) => stream,
                Err(why) => {
                    let _ = ui.unbounded_send(Event::Failed(why));
                    return;
                }
            },
            _ = wait_close(&mut commands_rx, &mut pending) => {
                let _ = ui.unbounded_send(Event::Closed);
                return;
            }
        };

        let _ = ui.unbounded_send(Event::StreamConnected);
        let initial_size = shared.size();
        let mut parser = TelnetParser::new(initial_size);
        let (mut reader, mut writer) = stream.into_split();

        let init = parser.init_negotiation();
        match write_bounded(&mut writer, &init, &mut commands_rx, &mut pending).await {
            WriteOutcome::Ok => {}
            WriteOutcome::Closed => {
                let _ = tokio::time::timeout(Duration::from_millis(300), writer.shutdown()).await;
                let _ = ui.unbounded_send(Event::Closed);
                return;
            }
            WriteOutcome::Err(why) => {
                let _ = ui.unbounded_send(Event::Failed(Failure::Lost(why)));
                return;
            }
        }

        let mut processor: Processor<StdSyncHandler> = Processor::new();
        let mut buf = [0u8; 4096];

        loop {
            tokio::select! {
                read_res = reader.read(&mut buf) => {
                    match read_res {
                        Ok(0) => {
                            let _ = ui.unbounded_send(Event::Closed);
                            break;
                        }
                        Ok(n) => {
                            let (display, reply) = parser.feed(&buf[..n]);
                            if !reply.is_empty() {
                                match write_bounded(&mut writer, &reply, &mut commands_rx, &mut pending).await {
                                    WriteOutcome::Ok => {}
                                    WriteOutcome::Closed => {
                                        let _ = tokio::time::timeout(Duration::from_millis(300), writer.shutdown()).await;
                                        let _ = ui.unbounded_send(Event::Closed);
                                        break;
                                    }
                                    WriteOutcome::Err(why) => {
                                        let _ = ui.unbounded_send(Event::Failed(Failure::Lost(why)));
                                        break;
                                    }
                                }
                            }
                            if !display.is_empty() {
                                {
                                    let mut term = shared.term.lock();
                                    processor.advance(&mut *term, &display);
                                }
                                shared.wake();
                            }
                        }
                        Err(err) => {
                            let _ = ui.unbounded_send(Event::Failed(Failure::Lost(err.to_string())));
                            break;
                        }
                    }
                }
                cmd = next_command(&mut pending, &mut commands_rx) => {
                    match cmd {
                        Some(Command::Input(bytes)) => {
                            let out = escape_telnet_input(&bytes, parser.binary_tx(), parser.remote_sga());
                            match write_bounded(&mut writer, &out, &mut commands_rx, &mut pending).await {
                                WriteOutcome::Ok => {}
                                WriteOutcome::Closed => {
                                    let _ = tokio::time::timeout(Duration::from_millis(300), writer.shutdown()).await;
                                    let _ = ui.unbounded_send(Event::Closed);
                                    break;
                                }
                                WriteOutcome::Err(why) => {
                                    let _ = ui.unbounded_send(Event::Failed(Failure::Lost(why)));
                                    break;
                                }
                            }
                        }
                        Some(Command::Resize(size)) => {
                            if let Some(frame) = parser.set_size(size) {
                                match write_bounded(&mut writer, &frame, &mut commands_rx, &mut pending).await {
                                    WriteOutcome::Ok => {}
                                    WriteOutcome::Closed => {
                                        let _ = tokio::time::timeout(Duration::from_millis(300), writer.shutdown()).await;
                                        let _ = ui.unbounded_send(Event::Closed);
                                        break;
                                    }
                                    WriteOutcome::Err(why) => {
                                        let _ = ui.unbounded_send(Event::Failed(Failure::Lost(why)));
                                        break;
                                    }
                                }
                            }
                        }
                        Some(Command::Close) | None => {
                            let _ = tokio::time::timeout(Duration::from_millis(300), writer.shutdown()).await;
                            let _ = ui.unbounded_send(Event::Closed);
                            break;
                        }
                    }
                }
            }
        }
    });
}

const MAX_PENDING_COMMANDS: usize = 4096;

async fn next_command(
    pending: &mut VecDeque<Command>,
    rx: &mut mpsc::UnboundedReceiver<Command>,
) -> Option<Command> {
    if let Some(cmd) = pending.pop_front() {
        return Some(cmd);
    }
    rx.recv().await
}

async fn wait_close(
    rx: &mut mpsc::UnboundedReceiver<Command>,
    pending: &mut VecDeque<Command>,
) {
    while let Some(cmd) = rx.recv().await {
        if matches!(cmd, Command::Close) {
            return;
        }
        if matches!(cmd, Command::Resize(_)) && matches!(pending.back(), Some(Command::Resize(_))) {
            *pending.back_mut().unwrap() = cmd;
            continue;
        }
        if pending.len() < MAX_PENDING_COMMANDS {
            pending.push_back(cmd);
        }
    }
}

/// 测试 Telnet TCP（或经代理）连通性，不保存配置、不启动终端。
pub fn test(target: TelnetTarget, ui: ui_mpsc::UnboundedSender<Event>) {
    runtime().spawn(async move {
        match dial_tcp(&target).await {
            Ok(mut stream) => {
                let _ = tokio::time::timeout(Duration::from_millis(300), stream.shutdown()).await;
                let _ = ui.unbounded_send(Event::StreamConnected);
            }
            Err(why) => {
                let _ = ui.unbounded_send(Event::Failed(why));
            }
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::net::TcpListener;

    #[test]
    fn parser_handles_offered_state_opt_binary_subneg_cr_nul_and_no_loops() {
        let mut p = TelnetParser::new(TermSize { cols: 255, rows: 40 });
        let init = p.init_negotiation();
        assert!(init.windows(3).any(|w| w == [IAC, WILL, OPT_NAWS]));
        assert!(init.windows(3).any(|w| w == [IAC, WILL, OPT_TTYPE]));

        // 对方确认我们已 Offered 的选项：不应再发重复 WILL NAWS / WILL TTYPE，但必须发 NAWS 尺寸帧。
        // 同时夹杂 OPT_BINARY(0) 子协商，验证不会误把字节 24 当成 OPT_TTYPE 触发。
        let wire: Vec<u8> = vec![
            IAC, WILL, OPT_ECHO,
            IAC, DO, OPT_NAWS,
            IAC, DO, OPT_TTYPE,
            IAC, SB, OPT_BINARY, OPT_TTYPE, TTYPE_SEND, IAC, SE,
            IAC, DO, 99,
            IAC, DO, 99,
            IAC, SB, OPT_TTYPE, TTYPE_SEND, IAC, SE,
            b'a', b'\r', 0, b'b',
            IAC, IAC,
            b'o', b'k',
        ];
        let mut disp = Vec::new();
        let mut replies = Vec::new();
        for b in wire {
            let (d, r) = p.feed(&[b]);
            disp.extend_from_slice(&d);
            replies.extend_from_slice(&r);
        }
        // CR NUL 里的 NUL 已被剥离。
        assert_eq!(disp, vec![b'a', b'\r', b'b', IAC, b'o', b'k']);
        assert!(p.naws_enabled());
        assert!(replies.windows(3).any(|w| w == [IAC, DO, OPT_ECHO]));
        // 已经 Offered 过，所以不再重复发送 WILL NAWS / WILL TTYPE。
        assert!(!replies.windows(3).any(|w| w == [IAC, WILL, OPT_NAWS]));
        assert!(!replies.windows(3).any(|w| w == [IAC, WILL, OPT_TTYPE]));
        // NAWS 尺寸帧仍正确发出（含 255 双写转义）。
        assert!(replies.windows(7).any(|w| w == [IAC, SB, OPT_NAWS, 0, 255, 255, 0]));
        assert_eq!(replies.windows(3).filter(|w| *w == [IAC, WONT, 99]).count(), 1);
        let mut expected_ttype = vec![IAC, SB, OPT_TTYPE, TTYPE_IS];
        expected_ttype.extend_from_slice(b"xterm-256color");
        expected_ttype.extend_from_slice(&[IAC, SE]);
        // 只因真正的 OPT_TTYPE 子协商发一次，不被 OPT_BINARY(0) 误触发。
        assert_eq!(
            replies
                .windows(expected_ttype.len())
                .filter(|w| *w == expected_ttype.as_slice())
                .count(),
            1
        );
    }

    #[test]
    fn input_escaping_handles_iac_sga_and_nvt_modes() {
        assert_eq!(escape_telnet_input(b"ls\r", false, false), b"ls\r\n");
        assert_eq!(escape_telnet_input(b"ls\r", false, true), b"ls\r\0");
        assert_eq!(escape_telnet_input(b"ls\r\n", false, true), b"ls\r\n");
        assert_eq!(
            escape_telnet_input(&[0xFF, b'a', b'\r'], true, true),
            vec![0xFF, 0xFF, b'a', b'\r']
        );
    }

    #[tokio::test]
    async fn telnet_connect_negotiates_and_echoes() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let server = tokio::spawn(async move {
            let (mut sock, _) = listener.accept().await.unwrap();
            sock.write_all(&[IAC, WILL, OPT_ECHO, IAC, WILL, OPT_SGA, IAC, DO, OPT_NAWS])
                .await
                .unwrap();
            sock.write_all(b"Welcome Switch> ").await.unwrap();
            let mut buf = [0u8; 512];
            let mut got = Vec::new();
            for _ in 0..16 {
                let n = tokio::time::timeout(Duration::from_secs(5), sock.read(&mut buf))
                    .await
                    .unwrap()
                    .unwrap();
                if n == 0 {
                    break;
                }
                got.extend_from_slice(&buf[..n]);
                if got.windows(7).any(|w| w == b"version")
                    && got.windows(3).any(|w| w == [IAC, SB, OPT_NAWS])
                {
                    sock.write_all(b"IOS-MOCK 1.0\r\n").await.unwrap();
                    let _ = sock.shutdown().await;
                    // 等客户端读完回显并关闭连接，避免内核因残留未读数据发 RST 冲掉输出。
                    let _ = tokio::time::timeout(Duration::from_secs(3), async {
                        while let Ok(n) = sock.read(&mut buf).await {
                            if n == 0 {
                                break;
                            }
                        }
                    })
                    .await;
                    break;
                }
            }
            // 只在 init_negotiation 发一次 WILL NAWS，确认后不重复发送。
            assert_eq!(got.windows(3).filter(|w| *w == [IAC, WILL, OPT_NAWS]).count(), 1);
            assert!(got.windows(3).any(|w| w == [IAC, SB, OPT_NAWS]));
        });

        let (cmd_tx, cmd_rx) = mpsc::unbounded_channel();
        let (ui_tx, mut ui_rx) = ui_mpsc::unbounded();
        let shared = Arc::new(Shared::new(TermSize { cols: 80, rows: 24 }, cmd_tx.clone(), ui_tx.clone()));
        connect(
            TelnetTarget {
                addr: "127.0.0.1".into(),
                port,
                proxy: None,
            },
            shared.clone(),
            cmd_rx,
            ui_tx,
        );

        use futures::StreamExt as _;
        let ev = tokio::time::timeout(Duration::from_secs(3), ui_rx.next())
            .await
            .unwrap()
            .unwrap();
        assert!(matches!(ev, Event::StreamConnected));

        cmd_tx.send(Command::Input(b"show version\r".to_vec())).unwrap();

        let mut ok = false;
        let deadline = tokio::time::Instant::now() + Duration::from_secs(3);
        while tokio::time::Instant::now() < deadline {
            let text = {
                let term = shared.term.lock();
                use alacritty_terminal::grid::Dimensions as _;
                use alacritty_terminal::index::{Column, Line};
                let g = term.grid();
                (0..g.screen_lines())
                    .map(|r| {
                        (0..g.columns())
                            .map(|c| g[Line(r as i32)][Column(c)].c)
                            .collect::<String>()
                    })
                    .collect::<Vec<_>>()
                    .join("\n")
            };
            if text.contains("IOS-MOCK 1.0") {
                ok = true;
                break;
            }
            tokio::time::sleep(Duration::from_millis(30)).await;
        }
        assert!(ok, "Telnet 终端没有收到服务器回显");
        let _ = cmd_tx.send(Command::Close);
        server.await.unwrap();
    }

    #[tokio::test]
    async fn wait_close_preserves_input_and_coalesces_resizes() {
        let (tx, mut rx) = mpsc::unbounded_channel();
        tx.send(Command::Input(b"first".to_vec())).unwrap();
        tx.send(Command::Resize(TermSize { cols: 90, rows: 30 })).unwrap();
        tx.send(Command::Resize(TermSize { cols: 120, rows: 40 })).unwrap();
        tx.send(Command::Input(b"second".to_vec())).unwrap();
        tx.send(Command::Close).unwrap();

        let mut pending = VecDeque::new();
        wait_close(&mut rx, &mut pending).await;

        assert_eq!(pending.len(), 3);
        assert!(matches!(next_command(&mut pending, &mut rx).await, Some(Command::Input(b)) if b == b"first"));
        assert!(matches!(
            next_command(&mut pending, &mut rx).await,
            Some(Command::Resize(TermSize { cols: 120, rows: 40 }))
        ));
        assert!(matches!(next_command(&mut pending, &mut rx).await, Some(Command::Input(b)) if b == b"second"));
    }
}
