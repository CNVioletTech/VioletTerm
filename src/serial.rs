//! 串口（Serial / Console）客户端：
//! - macOS / Unix 直接用原生 `libc::termios` 与 `/dev/cu.*` 枚举，配事件唤醒管道零空闲轮询；
//! - Windows 直接用系统原生 Win32 Overlapped Comm API 与注册表 `HKLM\HARDWARE\DEVICEMAP\SERIALCOMM` 枚举；
//! 零新增外部依赖，复用现有终端画面与快捷命令 / AI 助手。

use crate::{
    i18n::{self, Lang},
    ssh::{Command, Event, Failure, runtime},
    store::{SerialConfig, SerialFlow, SerialParity},
    term::Shared,
};
use futures::channel::mpsc as ui_mpsc;
use std::sync::Arc;
use tokio::sync::mpsc;

pub const BAUD_RATES: [u32; 8] = [9600, 19200, 38400, 57600, 115200, 230400, 460800, 921600];

/// 发送缓冲上限，防止硬件流控卡死时大段粘贴把内存撑爆。
const MAX_OUT_QUEUE: usize = 256 * 1024;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SerialPortInfo {
    /// 用于保存和打开的实际路径或端口名（Mac: `/dev/cu.usbserial-xxx`，Windows: `COM3`）。
    pub path: String,
    /// 下拉菜单展示文本。
    pub label: String,
}

#[cfg(unix)]
fn is_forbidden_unix_dev(path: &str) -> bool {
    matches!(
        path,
        "/dev/tty"
            | "/dev/console"
            | "/dev/ptmx"
            | "/dev/stdin"
            | "/dev/stdout"
            | "/dev/stderr"
    ) || path.starts_with("/dev/fd/")
}

/// 校验并规范化用户填写的串口设备名，禁止空值、控制字符、路径穿越和系统控制终端/普通文件。
pub fn validate_device_path(raw: &str) -> Result<String, String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err(i18n::tr("请选择或填写串口设备", "Please select or enter a serial device").into());
    }
    if trimmed.chars().any(|c| c.is_control() || c == '\0') {
        return Err(i18n::tr(
            "串口设备名不能包含控制字符",
            "Serial device name cannot contain control characters",
        )
        .into());
    }
    if trimmed.contains("..") {
        return Err(i18n::tr("串口设备路径不合法", "Invalid serial device path").into());
    }
    #[cfg(unix)]
    {
        if !trimmed.starts_with("/dev/") || trimmed.len() <= 5 {
            return Err(i18n::tr(
                "串口设备路径必须以 /dev/ 开头（如 /dev/cu.usbserial-1410）",
                "Serial device path must start with /dev/ (e.g. /dev/cu.usbserial-1410)",
            )
            .into());
        }
        if is_forbidden_unix_dev(trimmed) {
            return Err(i18n::tr(
                "不允许打开这个系统终端设备，请选择真正的串口设备",
                "Cannot open this system terminal device; please choose a real serial port",
            )
            .into());
        }
        Ok(trimmed.to_string())
    }
    #[cfg(windows)]
    {
        let bare = trimmed
            .strip_prefix(r"\\.\")
            .unwrap_or(trimmed)
            .to_ascii_uppercase();
        let num = bare
            .strip_prefix("COM")
            .and_then(|rest| rest.parse::<u16>().ok())
            .filter(|&n| (1..=256).contains(&n))
            .ok_or_else(|| {
                i18n::tr(
                    "Windows 串口名格式应为 COM1 ~ COM256",
                    "Windows serial port must be in the format COM1–COM256",
                )
                .to_string()
            })?;
        Ok(format!("COM{num}"))
    }
}

/// 列出本机当前检测到的串口设备（USB 转串口适配器优先排在前面）。
pub fn list_ports() -> Vec<SerialPortInfo> {
    platform::list_ports()
}

/// 启动串口终端会话。
pub fn connect(
    device: String,
    config: SerialConfig,
    shared: Arc<Shared>,
    commands_rx: mpsc::UnboundedReceiver<Command>,
    ui: ui_mpsc::UnboundedSender<Event>,
) {
    platform::connect(device, config, shared, commands_rx, ui);
}

/// 测试串口是否能正常打开并应用参数，成功后立即关闭释放。
pub fn test(device: String, config: SerialConfig) -> Result<(), String> {
    let device = validate_device_path(&device)?;
    let mut config = config;
    config.sanitize();
    platform::test(&device, &config)
}

#[cfg(unix)]
mod platform {
    use super::*;
    use alacritty_terminal::vte::ansi::{Processor, StdSyncHandler};
    use std::{
        collections::VecDeque,
        ffi::CString,
        fs, io,
        os::fd::RawFd,
        sync::Mutex,
        thread,
        time::{Duration, Instant},
    };

    /// 按当前平台 `sizeof(speed_t)` 生成正确的 macOS `IOSSIOSPEED = _IOW('T', 2, speed_t)` 常量
    /// （64 位 macOS 上为 `0x8008_5402`）。
    #[cfg(target_os = "macos")]
    const IOSSIOSPEED: libc::c_ulong = 0x8000_0000
        | ((std::mem::size_of::<libc::speed_t>() as libc::c_ulong) << 16)
        | ((b'T' as libc::c_ulong) << 8)
        | 2;

    struct OwnedFd(RawFd, bool);
    impl Drop for OwnedFd {
        fn drop(&mut self) {
            if self.0 >= 0 {
                if self.1 {
                    unsafe {
                        // Linux 下关闭 tty 时若对端仍持有 fd，TIOCEXCL 不会自动解除，需显式 TIOCNXCL。
                        let _ = libc::ioctl(self.0, libc::TIOCNXCL as _);
                    }
                }
                unsafe {
                    libc::close(self.0);
                }
            }
        }
    }

    fn set_nonblock_cloexec(fd: RawFd) {
        unsafe {
            libc::fcntl(fd, libc::F_SETFD, libc::FD_CLOEXEC);
            let flags = libc::fcntl(fd, libc::F_GETFL);
            if flags >= 0 {
                libc::fcntl(fd, libc::F_SETFL, flags | libc::O_NONBLOCK);
            }
        }
    }

    fn make_wake_pipe() -> io::Result<(OwnedFd, OwnedFd)> {
        let mut fds = [-1 as RawFd; 2];
        if unsafe { libc::pipe(fds.as_mut_ptr()) } != 0 {
            return Err(io::Error::last_os_error());
        }
        set_nonblock_cloexec(fds[0]);
        set_nonblock_cloexec(fds[1]);
        Ok((OwnedFd(fds[0], false), OwnedFd(fds[1], false)))
    }

    pub fn list_ports() -> Vec<SerialPortInfo> {
        let Ok(entries) = fs::read_dir("/dev") else {
            return Vec::new();
        };
        let mut ports: Vec<(u8, SerialPortInfo)> = Vec::new();
        for entry in entries.flatten() {
            let name = entry.file_name().to_string_lossy().into_owned();
            #[cfg(target_os = "macos")]
            let matched = name.starts_with("cu.");
            #[cfg(not(target_os = "macos"))]
            let matched = {
                if name.starts_with("ttyS") {
                    // Linux 内核默认暴露大量未接硬件的 ttyS* 占位节点，只保留真正有设备节点的串口。
                    std::path::Path::new(&format!("/sys/class/tty/{name}/device")).exists()
                } else {
                    name.starts_with("ttyUSB")
                        || name.starts_with("ttyACM")
                        || name.starts_with("ttyAMA")
                        || name.starts_with("rfcomm")
                }
            };
            if !matched {
                continue;
            }
            let lower = name.to_ascii_lowercase();
            let priority = if lower.contains("usb")
                || lower.contains("acm")
                || lower.contains("slab")
                || lower.contains("wch")
                || lower.contains("pl2303")
                || lower.contains("ftdi")
            {
                0
            } else if lower.contains("bluetooth") || lower.contains("rfcomm") {
                2
            } else {
                1
            };
            let path = format!("/dev/{name}");
            ports.push((
                priority,
                SerialPortInfo {
                    label: path.clone(),
                    path,
                },
            ));
        }
        ports.sort_by(|a, b| a.0.cmp(&b.0).then_with(|| a.1.path.cmp(&b.1.path)));
        ports.into_iter().map(|(_, p)| p).collect()
    }

    fn map_open_error(err: io::Error) -> String {
        match err.raw_os_error() {
            Some(libc::ENOENT) => i18n::tr(
                "找不到这个串口设备，请检查串口线是否插好并点刷新",
                "Serial device not found. Check the cable and click Refresh.",
            )
            .into(),
            Some(libc::EACCES) | Some(libc::EPERM) => {
                #[cfg(target_os = "macos")]
                let msg = i18n::tr(
                    "没有权限打开这个串口设备",
                    "Permission denied opening serial device",
                );
                #[cfg(not(target_os = "macos"))]
                let msg = i18n::tr(
                    "没有权限打开串口设备（Linux 请将当前用户加入 dialout 或 uucp 组后重新登录：sudo usermod -aG dialout $USER）",
                    "Permission denied opening serial device (on Linux, add your user to dialout or uucp and re-login: sudo usermod -aG dialout $USER)",
                );
                msg.into()
            }
            Some(libc::EBUSY) => i18n::tr(
                "串口已被其他程序占用，请先关闭占用的软件",
                "Serial port is in use by another application. Close it and try again.",
            )
            .into(),
            _ => match i18n::live() {
                Lang::ZhCn => format!("打不开串口：{err}"),
                Lang::En => format!("Failed to open serial port: {err}"),
            },
        }
    }

    fn posix_baud(baud: u32) -> Option<libc::speed_t> {
        Some(match baud {
            9600 => libc::B9600,
            19200 => libc::B19200,
            38400 => libc::B38400,
            57600 => libc::B57600,
            115200 => libc::B115200,
            230400 => libc::B230400,
            #[cfg(not(target_os = "macos"))]
            460800 => libc::B460800,
            #[cfg(not(target_os = "macos"))]
            921600 => libc::B921600,
            _ => return None,
        })
    }

    fn open_and_configure(device: &str, cfg: &SerialConfig) -> Result<OwnedFd, String> {
        // 先解析符号链接，确保真实目标仍在 /dev/ 下且不是 /dev/tty、/dev/fd/* 等系统控制终端。
        let resolved = fs::canonicalize(device).map_err(map_open_error)?;
        let resolved_str = resolved
            .to_str()
            .ok_or_else(|| i18n::tr("串口设备路径不合法", "Invalid serial device path").to_string())?;
        if !resolved_str.starts_with("/dev/") || is_forbidden_unix_dev(resolved_str) {
            return Err(i18n::tr(
                "这不是允许打开的串口设备",
                "This device is not an allowed serial port",
            )
            .into());
        }

        let c_path = CString::new(resolved_str)
            .map_err(|_| i18n::tr("串口设备路径不合法", "Invalid serial device path").to_string())?;
        let raw = unsafe {
            libc::open(
                c_path.as_ptr(),
                libc::O_RDWR | libc::O_NOCTTY | libc::O_NONBLOCK | libc::O_CLOEXEC,
            )
        };
        if raw < 0 {
            return Err(map_open_error(io::Error::last_os_error()));
        }
        let mut fd = OwnedFd(raw, false);

        // 确认是字符设备且是 TTY，绝不打开普通文件或命名管道。
        let mut st: libc::stat = unsafe { std::mem::zeroed() };
        if unsafe { libc::fstat(fd.0, &mut st) } != 0
            || (st.st_mode & libc::S_IFMT) != libc::S_IFCHR
            || unsafe { libc::isatty(fd.0) } != 1
        {
            return Err(i18n::tr(
                "这不是可用的串口或终端设备",
                "Not a valid serial or TTY device",
            )
            .into());
        }

        // 获取独占访问，防止两个会话/进程同时读写同一个串口。
        if unsafe { libc::ioctl(fd.0, libc::TIOCEXCL as _) } == 0 {
            fd.1 = true;
        }

        let mut tio: libc::termios = unsafe { std::mem::zeroed() };
        if unsafe { libc::tcgetattr(fd.0, &mut tio) } != 0 {
            let err = io::Error::last_os_error();
            return Err(match i18n::live() {
                Lang::ZhCn => format!("读取串口参数失败：{err}"),
                Lang::En => format!("Failed to read serial settings: {err}"),
            });
        }
        unsafe { libc::cfmakeraw(&mut tio) };
        tio.c_cflag |= libc::CLOCAL | libc::CREAD;
        tio.c_cflag &= !libc::CSIZE;
        tio.c_cflag |= if cfg.data_bits == 7 { libc::CS7 } else { libc::CS8 };

        match cfg.parity {
            SerialParity::None => tio.c_cflag &= !(libc::PARENB | libc::PARODD),
            SerialParity::Even => {
                tio.c_cflag |= libc::PARENB;
                tio.c_cflag &= !libc::PARODD;
            }
            SerialParity::Odd => {
                tio.c_cflag |= libc::PARENB | libc::PARODD;
            }
        }
        if cfg.stop_bits == 2 {
            tio.c_cflag |= libc::CSTOPB;
        } else {
            tio.c_cflag &= !libc::CSTOPB;
        }
        match cfg.flow {
            SerialFlow::None => {
                tio.c_cflag &= !libc::CRTSCTS;
                tio.c_iflag &= !(libc::IXON | libc::IXOFF | libc::IXANY);
            }
            SerialFlow::RtsCts => {
                tio.c_cflag |= libc::CRTSCTS;
                tio.c_iflag &= !(libc::IXON | libc::IXOFF | libc::IXANY);
            }
            SerialFlow::XonXoff => {
                tio.c_cflag &= !libc::CRTSCTS;
                tio.c_iflag |= libc::IXON | libc::IXOFF;
            }
        }
        // VMIN = 1 配合 O_NONBLOCK：无数据时 read() 返回 EAGAIN，返回 0 才代表真正的 EOF/断线。
        tio.c_cc[libc::VMIN] = 1;
        tio.c_cc[libc::VTIME] = 0;

        let need_custom_speed = if let Some(speed) = posix_baud(cfg.baud) {
            if unsafe { libc::cfsetspeed(&mut tio, speed) } != 0 {
                return Err(match i18n::live() {
                    Lang::ZhCn => format!("不支持波特率 {} bps", cfg.baud),
                    Lang::En => format!("Unsupported baud rate: {} bps", cfg.baud),
                });
            }
            false
        } else {
            // 先填基线速度让 tcsetattr 顺利通过，再调用 IOSSIOSPEED 切高波特率。
            let _ = unsafe { libc::cfsetspeed(&mut tio, libc::B9600) };
            true
        };

        if unsafe { libc::tcsetattr(fd.0, libc::TCSANOW, &tio) } != 0 {
            let err = io::Error::last_os_error();
            return Err(match i18n::live() {
                Lang::ZhCn => format!("设置串口参数失败：{err}"),
                Lang::En => format!("Failed to apply serial settings: {err}"),
            });
        }

        if need_custom_speed {
            #[cfg(target_os = "macos")]
            {
                let speed: libc::speed_t = cfg.baud as libc::speed_t;
                if unsafe { libc::ioctl(fd.0, IOSSIOSPEED, &speed) } != 0 {
                    let err = io::Error::last_os_error();
                    return Err(match i18n::live() {
                        Lang::ZhCn => format!("串口驱动不支持波特率 {} bps：{err}", cfg.baud),
                        Lang::En => format!("Serial driver does not support {} bps: {err}", cfg.baud),
                    });
                }
            }
            #[cfg(not(target_os = "macos"))]
            {
                return Err(match i18n::live() {
                    Lang::ZhCn => format!("当前系统不支持波特率 {} bps", cfg.baud),
                    Lang::En => format!("Baud rate {} bps is not supported on this platform", cfg.baud),
                });
            }
        }

        unsafe {
            libc::tcflush(fd.0, libc::TCIOFLUSH);
        }
        Ok(fd)
    }

    pub fn test(device: &str, cfg: &SerialConfig) -> Result<(), String> {
        let _fd = open_and_configure(device, cfg)?;
        Ok(())
    }

    pub fn connect(
        device: String,
        mut config: SerialConfig,
        shared: Arc<Shared>,
        mut commands_rx: mpsc::UnboundedReceiver<Command>,
        ui: ui_mpsc::UnboundedSender<Event>,
    ) {
        let ui_err = ui.clone();
        let spawned = thread::Builder::new().name("serial".into()).spawn(move || {
            let device = match validate_device_path(&device) {
                Ok(d) => d,
                Err(why) => {
                    let _ = ui.unbounded_send(Event::Failed(Failure::Serial(why)));
                    return;
                }
            };
            config.sanitize();
            let fd = match open_and_configure(&device, &config) {
                Ok(fd) => fd,
                Err(why) => {
                    let _ = ui.unbounded_send(Event::Failed(Failure::Serial(why)));
                    return;
                }
            };
            let (wake_r, wake_w) = match make_wake_pipe() {
                Ok(pair) => pair,
                Err(err) => {
                    let _ = ui.unbounded_send(Event::Failed(Failure::Serial(match i18n::live() {
                        Lang::ZhCn => format!("初始化串口事件通道失败：{err}"),
                        Lang::En => format!("Failed to initialize serial event pipe: {err}"),
                    })));
                    return;
                }
            };
            let _ = ui.unbounded_send(Event::StreamConnected);

            // 把异步 Command 通道桥接到唤醒管道，串口线程空闲时零 CPU 唤醒，按键零延迟送出。
            let inbox = Arc::new(Mutex::new((VecDeque::<Vec<u8>>::new(), false)));
            let inbox_bridge = inbox.clone();
            let bridge = runtime().spawn(async move {
                let wake_fd = wake_w.0;
                let ping = |fd: RawFd| {
                    let b = [1u8];
                    unsafe {
                        let _ = libc::write(fd, b.as_ptr().cast(), 1);
                    }
                };
                while let Some(cmd) = commands_rx.recv().await {
                    match cmd {
                        Command::Input(bytes) => {
                            let mut g = inbox_bridge.lock().unwrap();
                            let queued: usize = g.0.iter().map(Vec::len).sum();
                            if queued.saturating_add(bytes.len()) <= MAX_OUT_QUEUE {
                                g.0.push_back(bytes);
                            }
                            drop(g);
                            ping(wake_fd);
                        }
                        Command::Resize(_) => {}
                        Command::Close => {
                            inbox_bridge.lock().unwrap().1 = true;
                            ping(wake_fd);
                            return;
                        }
                    }
                }
                inbox_bridge.lock().unwrap().1 = true;
                ping(wake_fd);
            });

            let mut processor: Processor<StdSyncHandler> = Processor::new();
            let mut out_queue: VecDeque<u8> = VecDeque::new();
            let mut read_buf = [0u8; 4096];
            let mut tx_backoff_until: Option<Instant> = None;

            loop {
                let closed = {
                    let mut g = inbox.lock().unwrap();
                    while let Some(chunk) = g.0.pop_front() {
                        let remain = MAX_OUT_QUEUE.saturating_sub(out_queue.len());
                        if remain > 0 {
                            let take = chunk.len().min(remain);
                            out_queue.extend(&chunk[..take]);
                        }
                    }
                    g.1
                };
                if closed {
                    let _ = ui.unbounded_send(Event::Closed);
                    break;
                }

                let now = Instant::now();
                let (want_out, timeout_ms) = match (out_queue.is_empty(), tx_backoff_until) {
                    (true, _) => (false, -1),
                    (false, Some(until)) if until > now => {
                        let ms = until.saturating_duration_since(now).as_millis().clamp(1, 50) as i32;
                        (false, ms)
                    }
                    (false, _) => {
                        tx_backoff_until = None;
                        (true, -1)
                    }
                };

                let mut pfds = [
                    libc::pollfd {
                        fd: fd.0,
                        events: libc::POLLIN | if want_out { libc::POLLOUT } else { 0 },
                        revents: 0,
                    },
                    libc::pollfd {
                        fd: wake_r.0,
                        events: libc::POLLIN,
                        revents: 0,
                    },
                ];
                let ready = unsafe { libc::poll(pfds.as_mut_ptr(), 2, timeout_ms) };
                if ready < 0 {
                    let err = io::Error::last_os_error();
                    if err.kind() == io::ErrorKind::Interrupted {
                        continue;
                    }
                    let _ = ui.unbounded_send(Event::Failed(Failure::Lost(match i18n::live() {
                        Lang::ZhCn => format!("串口读写出错：{err}"),
                        Lang::En => format!("Serial I/O error: {err}"),
                    })));
                    break;
                }
                if ready == 0 {
                    continue;
                }

                if pfds[1].revents & libc::POLLIN != 0 {
                    let mut drain = [0u8; 64];
                    while unsafe { libc::read(wake_r.0, drain.as_mut_ptr().cast(), drain.len()) }
                        > 0
                    {}
                }

                if pfds[0].revents & libc::POLLIN != 0 {
                    let n = unsafe {
                        libc::read(fd.0, read_buf.as_mut_ptr().cast(), read_buf.len())
                    };
                    if n > 0 {
                        shared.ingest_output(&mut processor, &read_buf[..n as usize]);
                    } else if n == 0 {
                        let _ = ui.unbounded_send(Event::Failed(Failure::Lost(
                            i18n::tr("串口已断开", "Serial port disconnected").into(),
                        )));
                        break;
                    } else {
                        let err = io::Error::last_os_error();
                        if err.kind() != io::ErrorKind::WouldBlock
                            && err.kind() != io::ErrorKind::Interrupted
                        {
                            let _ = ui.unbounded_send(Event::Failed(Failure::Lost(
                                match i18n::live() {
                                    Lang::ZhCn => format!("串口已断开：{err}"),
                                    Lang::En => format!("Serial port disconnected: {err}"),
                                },
                            )));
                            break;
                        }
                    }
                }

                if pfds[0].revents & libc::POLLOUT != 0 && !out_queue.is_empty() {
                    let (head, _) = out_queue.as_slices();
                    let n = unsafe { libc::write(fd.0, head.as_ptr().cast(), head.len()) };
                    if n > 0 {
                        out_queue.drain(..n as usize);
                        tx_backoff_until = None;
                    } else if n == 0 {
                        // 驱动返回 0 时短暂退避，防止 POLLOUT 100% CPU 空转。
                        tx_backoff_until = Some(Instant::now() + Duration::from_millis(15));
                    } else {
                        let err = io::Error::last_os_error();
                        if err.kind() == io::ErrorKind::WouldBlock {
                            tx_backoff_until = Some(Instant::now() + Duration::from_millis(15));
                        } else if err.kind() != io::ErrorKind::Interrupted {
                            let _ = ui.unbounded_send(Event::Failed(Failure::Lost(
                                match i18n::live() {
                                    Lang::ZhCn => format!("串口发送失败：{err}"),
                                    Lang::En => format!("Serial write failed: {err}"),
                                },
                            )));
                            break;
                        }
                    }
                }

                if pfds[0].revents & (libc::POLLHUP | libc::POLLERR | libc::POLLNVAL) != 0 {
                    let _ = ui.unbounded_send(Event::Failed(Failure::Lost(
                        i18n::tr(
                            "串口设备已拔出或断开",
                            "Serial device was unplugged or disconnected",
                        )
                        .into(),
                    )));
                    break;
                }
            }
            bridge.abort();
        });
        if let Err(err) = spawned {
            let _ = ui_err.unbounded_send(Event::Failed(Failure::Serial(match i18n::live() {
                Lang::ZhCn => format!("启动串口线程失败：{err}"),
                Lang::En => format!("Failed to start serial thread: {err}"),
            })));
        }
    }
}

#[cfg(windows)]
mod platform {
    use super::*;
    use alacritty_terminal::vte::ansi::{Processor, StdSyncHandler};
    use std::{collections::VecDeque, io, ptr, sync::Mutex, thread};
    use windows_sys::Win32::{
        Devices::Communication::{
            COMMTIMEOUTS, DCB, EVENPARITY, GetCommState, NOPARITY, ODDPARITY, ONESTOPBIT,
            PURGE_RXCLEAR, PURGE_TXCLEAR, PurgeComm, SetCommState, SetCommTimeouts, TWOSTOPBITS,
        },
        Foundation::{
            CloseHandle, ERROR_ACCESS_DENIED, ERROR_FILE_NOT_FOUND, ERROR_IO_PENDING,
            ERROR_MORE_DATA, ERROR_NO_MORE_ITEMS, ERROR_SUCCESS, GENERIC_READ, GENERIC_WRITE,
            HANDLE, INVALID_HANDLE_VALUE, WAIT_OBJECT_0,
        },
        Storage::FileSystem::{
            CreateFileW, FILE_ATTRIBUTE_NORMAL, FILE_FLAG_OVERLAPPED, OPEN_EXISTING, ReadFile,
            WriteFile,
        },
        System::{
            IO::{CancelIoEx, GetOverlappedResult, OVERLAPPED},
            Registry::{
                HKEY, HKEY_LOCAL_MACHINE, KEY_READ, REG_SZ, RegCloseKey, RegEnumValueW,
                RegOpenKeyExW,
            },
            Threading::{CreateEventW, INFINITE, ResetEvent, SetEvent, WaitForMultipleObjects},
        },
    };

    struct OwnedHandle(HANDLE);
    impl Drop for OwnedHandle {
        fn drop(&mut self) {
            if !self.0.is_null() && self.0 != INVALID_HANDLE_VALUE {
                unsafe {
                    CloseHandle(self.0);
                }
            }
        }
    }

    struct OwnedHkey(HKEY);
    impl Drop for OwnedHkey {
        fn drop(&mut self) {
            if !self.0.is_null() {
                unsafe {
                    RegCloseKey(self.0);
                }
            }
        }
    }

    fn to_wide(s: &str) -> Vec<u16> {
        s.encode_utf16().chain(std::iter::once(0)).collect()
    }

    fn com_sort_key(com: &str) -> u32 {
        com.strip_prefix("COM")
            .and_then(|s| s.parse::<u32>().ok())
            .unwrap_or(u32::MAX)
    }

    pub fn list_ports() -> Vec<SerialPortInfo> {
        let subkey = to_wide(r"HARDWARE\DEVICEMAP\SERIALCOMM");
        let mut raw_key: HKEY = ptr::null_mut();
        let rc = unsafe {
            RegOpenKeyExW(HKEY_LOCAL_MACHINE, subkey.as_ptr(), 0, KEY_READ, &mut raw_key)
        };
        if rc != ERROR_SUCCESS {
            return Vec::new();
        }
        let hkey = OwnedHkey(raw_key);
        let mut ports = Vec::new();
        let mut index = 0u32;
        let mut name_buf = vec![0u16; 256];
        let mut data_buf = vec![0u16; 256];

        loop {
            let mut name_len = name_buf.len() as u32;
            let mut data_bytes = (data_buf.len() * 2) as u32;
            let mut value_type = 0u32;
            let rc = unsafe {
                RegEnumValueW(
                    hkey.0,
                    index,
                    name_buf.as_mut_ptr(),
                    &mut name_len,
                    ptr::null(),
                    &mut value_type,
                    data_buf.as_mut_ptr().cast(),
                    &mut data_bytes,
                )
            };
            if rc == ERROR_MORE_DATA {
                if name_buf.len() < 4096 {
                    name_buf.resize(name_buf.len() * 2, 0);
                    data_buf.resize(data_buf.len() * 2, 0);
                    continue;
                }
                index += 1;
                continue;
            }
            if rc == ERROR_NO_MORE_ITEMS || rc != ERROR_SUCCESS {
                break;
            }
            index += 1;
            if value_type != REG_SZ {
                continue;
            }
            let dev_name = String::from_utf16_lossy(&name_buf[..name_len as usize]);
            let u16_len = (data_bytes as usize) / 2;
            let raw_val = String::from_utf16_lossy(&data_buf[..u16_len]);
            let raw_com = raw_val.trim_end_matches('\0').trim();
            if let Ok(com) = validate_device_path(raw_com) {
                let short_dev = dev_name.rsplit('\\').next().unwrap_or(&dev_name);
                let label = if short_dev.is_empty() {
                    com.clone()
                } else {
                    match i18n::live() {
                        Lang::ZhCn => format!("{com}（{short_dev}）"),
                        Lang::En => format!("{com} ({short_dev})"),
                    }
                };
                ports.push(SerialPortInfo { path: com, label });
            }
        }
        ports.sort_by_key(|p| com_sort_key(&p.path));
        ports
    }

    fn open_and_configure(
        com_name: &str,
        cfg: &SerialConfig,
        overlapped: bool,
    ) -> Result<OwnedHandle, String> {
        let win_path = to_wide(&format!(r"\\.\{com_name}"));
        let flags = if overlapped {
            FILE_ATTRIBUTE_NORMAL | FILE_FLAG_OVERLAPPED
        } else {
            FILE_ATTRIBUTE_NORMAL
        };
        let raw = unsafe {
            CreateFileW(
                win_path.as_ptr(),
                GENERIC_READ | GENERIC_WRITE,
                0,
                ptr::null(),
                OPEN_EXISTING,
                flags,
                ptr::null_mut(),
            )
        };
        if raw == INVALID_HANDLE_VALUE {
            let err = io::Error::last_os_error();
            let msg = match err.raw_os_error().map(|c| c as u32) {
                Some(ERROR_FILE_NOT_FOUND) => match i18n::live() {
                    Lang::ZhCn => format!("找不到串口 {com_name}，请检查串口线是否插好并点刷新"),
                    Lang::En => format!(
                        "Serial port {com_name} not found. Check the cable and click Refresh."
                    ),
                },
                Some(ERROR_ACCESS_DENIED) => match i18n::live() {
                    Lang::ZhCn => format!("串口 {com_name} 已被其他程序占用，或没有权限访问"),
                    Lang::En => format!(
                        "Serial port {com_name} is in use by another application or access was denied"
                    ),
                },
                _ => match i18n::live() {
                    Lang::ZhCn => format!("打不开串口 {com_name}：{err}"),
                    Lang::En => format!("Failed to open serial port {com_name}: {err}"),
                },
            };
            return Err(msg);
        }
        let handle = OwnedHandle(raw);

        let mut dcb: DCB = unsafe { std::mem::zeroed() };
        dcb.DCBlength = std::mem::size_of::<DCB>() as u32;
        if unsafe { GetCommState(handle.0, &mut dcb) } == 0 {
            let err = io::Error::last_os_error();
            return Err(match i18n::live() {
                Lang::ZhCn => format!("读取串口参数失败：{err}"),
                Lang::En => format!("Failed to read serial settings: {err}"),
            });
        }
        dcb.BaudRate = cfg.baud;
        dcb.ByteSize = cfg.data_bits;
        dcb.Parity = match cfg.parity {
            SerialParity::None => NOPARITY,
            SerialParity::Odd => ODDPARITY,
            SerialParity::Even => EVENPARITY,
        };
        dcb.StopBits = if cfg.stop_bits == 2 { TWOSTOPBITS } else { ONESTOPBIT };
        // 部分 USB 串口驱动默认 XonChar == XoffChar == 0，会导致 SetCommState 报 INVALID_PARAMETER。
        dcb.XonChar = 0x11;
        dcb.XoffChar = 0x13;
        if dcb.XonLim == 0 {
            dcb.XonLim = 2048;
        }
        if dcb.XoffLim == 0 {
            dcb.XoffLim = 512;
        }

        // Win32 DCB 位域：fBinary(0)=1, fParity(1), fOutxCtsFlow(2), fDtrControl(4..5)=ENABLE(1),
        // fOutX(8), fInX(9), fRtsControl(12..13)=ENABLE(1) 或 HANDSHAKE(2)。
        let mut bits: u32 = 1 << 0; // fBinary
        if cfg.parity != SerialParity::None {
            bits |= 1 << 1; // fParity
        }
        bits |= 1 << 4; // DTR_CONTROL_ENABLE
        match cfg.flow {
            SerialFlow::None => {
                bits |= 1 << 12; // RTS_CONTROL_ENABLE
            }
            SerialFlow::RtsCts => {
                bits |= 1 << 2; // fOutxCtsFlow
                bits |= 2 << 12; // RTS_CONTROL_HANDSHAKE
            }
            SerialFlow::XonXoff => {
                bits |= (1 << 8) | (1 << 9); // fOutX | fInX
                bits |= 1 << 12; // RTS_CONTROL_ENABLE
            }
        }
        dcb._bitfield = bits;

        if unsafe { SetCommState(handle.0, &dcb) } == 0 {
            let err = io::Error::last_os_error();
            return Err(match i18n::live() {
                Lang::ZhCn => format!("应用串口参数失败（检查波特率是否受支持）：{err}"),
                Lang::En => {
                    format!("Failed to apply serial settings (check if baud rate is supported): {err}")
                }
            });
        }

        // Overlapped 读：有字节立刻返回（MAXDWORD + 0 + 0）；写：不设 0 字节静默超时，改由事件并发处理。
        let timeouts = COMMTIMEOUTS {
            ReadIntervalTimeout: u32::MAX,
            ReadTotalTimeoutMultiplier: 0,
            ReadTotalTimeoutConstant: 0,
            WriteTotalTimeoutMultiplier: 0,
            WriteTotalTimeoutConstant: 0,
        };
        if unsafe { SetCommTimeouts(handle.0, &timeouts) } == 0 {
            let err = io::Error::last_os_error();
            return Err(match i18n::live() {
                Lang::ZhCn => format!("设置串口超时失败：{err}"),
                Lang::En => format!("Failed to configure serial timeouts: {err}"),
            });
        }
        unsafe {
            PurgeComm(handle.0, PURGE_RXCLEAR | PURGE_TXCLEAR);
        }
        Ok(handle)
    }

    pub fn test(device: &str, cfg: &SerialConfig) -> Result<(), String> {
        let _handle = open_and_configure(device, cfg, false)?;
        Ok(())
    }

    fn make_event() -> Result<OwnedHandle, String> {
        let h = unsafe { CreateEventW(ptr::null(), 1, 0, ptr::null()) };
        if h.is_null() {
            let err = io::Error::last_os_error();
            return Err(match i18n::live() {
                Lang::ZhCn => format!("创建事件句柄失败：{err}"),
                Lang::En => format!("Failed to create event handle: {err}"),
            });
        }
        Ok(OwnedHandle(h))
    }

    /// 跨线程传递 Win32 事件句柄（仅用于 SetEvent 唤醒串口 I/O 线程）。
    #[derive(Clone, Copy)]
    struct SendHandle(isize);
    impl SendHandle {
        fn from_raw(h: HANDLE) -> Self {
            Self(h as isize)
        }
        fn as_raw(self) -> HANDLE {
            self.0 as HANDLE
        }
    }

    pub fn connect(
        device: String,
        mut config: SerialConfig,
        shared: Arc<Shared>,
        mut commands_rx: mpsc::UnboundedReceiver<Command>,
        ui: ui_mpsc::UnboundedSender<Event>,
    ) {
        let ui_err = ui.clone();
        let spawned = thread::Builder::new().name("serial".into()).spawn(move || {
            let com = match validate_device_path(&device) {
                Ok(c) => c,
                Err(why) => {
                    let _ = ui.unbounded_send(Event::Failed(Failure::Serial(why)));
                    return;
                }
            };
            config.sanitize();
            let handle = match open_and_configure(&com, &config, true) {
                Ok(h) => h,
                Err(why) => {
                    let _ = ui.unbounded_send(Event::Failed(Failure::Serial(why)));
                    return;
                }
            };
            let (read_ev, write_ev, wake_ev) = match (make_event(), make_event(), make_event()) {
                (Ok(r), Ok(w), Ok(k)) => (r, w, k),
                (Err(e), _, _) | (_, Err(e), _) | (_, _, Err(e)) => {
                    let _ = ui.unbounded_send(Event::Failed(Failure::Serial(e)));
                    return;
                }
            };
            let _ = ui.unbounded_send(Event::StreamConnected);

            let inbox = Arc::new(Mutex::new((VecDeque::<Vec<u8>>::new(), false)));
            let inbox_bridge = inbox.clone();
            let wake_send = SendHandle::from_raw(wake_ev.0);
            let bridge = runtime().spawn(async move {
                while let Some(cmd) = commands_rx.recv().await {
                    match cmd {
                        Command::Input(bytes) => {
                            let mut g = inbox_bridge.lock().unwrap();
                            let queued: usize = g.0.iter().map(Vec::len).sum();
                            if queued.saturating_add(bytes.len()) <= MAX_OUT_QUEUE {
                                g.0.push_back(bytes);
                            }
                            drop(g);
                            unsafe {
                                SetEvent(wake_send.as_raw());
                            }
                        }
                        Command::Resize(_) => {}
                        Command::Close => {
                            inbox_bridge.lock().unwrap().1 = true;
                            unsafe {
                                SetEvent(wake_send.as_raw());
                            }
                            return;
                        }
                    }
                }
                inbox_bridge.lock().unwrap().1 = true;
                unsafe {
                    SetEvent(wake_send.as_raw());
                }
            });

            let mut processor: Processor<StdSyncHandler> = Processor::new();
            let mut read_buf = [0u8; 4096];
            let mut read_ov = OVERLAPPED::default();
            read_ov.hEvent = read_ev.0;
            let mut read_pending = false;

            let mut write_queue: VecDeque<u8> = VecDeque::new();
            let mut write_inflight: Vec<u8> = Vec::new();
            let mut write_ov = OVERLAPPED::default();
            write_ov.hEvent = write_ev.0;
            let mut write_pending = false;

            loop {
                // 1. 取出所有待发字节并检查是否要求关闭
                let closed = {
                    let mut g = inbox.lock().unwrap();
                    while let Some(chunk) = g.0.pop_front() {
                        let remain = MAX_OUT_QUEUE.saturating_sub(write_queue.len());
                        if remain > 0 {
                            let take = chunk.len().min(remain);
                            write_queue.extend(&chunk[..take]);
                        }
                    }
                    g.1
                };
                if closed {
                    unsafe {
                        CancelIoEx(handle.0, ptr::null());
                    }
                    let _ = ui.unbounded_send(Event::Closed);
                    break;
                }

                // 2. 若当前没有挂起的异步读，发起下一次 Overlapped ReadFile
                if !read_pending {
                    unsafe {
                        ResetEvent(read_ev.0);
                    }
                    read_ov = OVERLAPPED::default();
                    read_ov.hEvent = read_ev.0;
                    let mut got = 0u32;
                    let ok = unsafe {
                        ReadFile(
                            handle.0,
                            read_buf.as_mut_ptr(),
                            read_buf.len() as u32,
                            &mut got,
                            &mut read_ov,
                        )
                    };
                    if ok != 0 {
                        if got > 0 {
                            shared.ingest_output(&mut processor, &read_buf[..got as usize]);
                            continue;
                        }
                        // ReadIntervalTimeout = MAXDWORD 下缓冲区为空会立刻返回 0 字节，改等 1 字节触发事件。
                        let mut got1 = 0u32;
                        read_ov = OVERLAPPED::default();
                        read_ov.hEvent = read_ev.0;
                        let ok1 = unsafe {
                            ReadFile(handle.0, read_buf.as_mut_ptr(), 1, &mut got1, &mut read_ov)
                        };
                        if ok1 != 0 {
                            if got1 > 0 {
                                shared.ingest_output(&mut processor, &read_buf[..got1 as usize]);
                            }
                            continue;
                        }
                        let err = io::Error::last_os_error();
                        if err.raw_os_error().map(|c| c as u32) == Some(ERROR_IO_PENDING) {
                            read_pending = true;
                        } else {
                            let _ = ui.unbounded_send(Event::Failed(Failure::Lost(
                                match i18n::live() {
                                    Lang::ZhCn => format!("串口设备已断开：{err}"),
                                    Lang::En => format!("Serial device disconnected: {err}"),
                                },
                            )));
                            break;
                        }
                    } else {
                        let err = io::Error::last_os_error();
                        if err.raw_os_error().map(|c| c as u32) == Some(ERROR_IO_PENDING) {
                            read_pending = true;
                        } else {
                            let _ = ui.unbounded_send(Event::Failed(Failure::Lost(
                                match i18n::live() {
                                    Lang::ZhCn => format!("串口设备已断开：{err}"),
                                    Lang::En => format!("Serial device disconnected: {err}"),
                                },
                            )));
                            break;
                        }
                    }
                }

                // 3. 若当前没有挂起的异步写且队列非空，发起 Overlapped WriteFile
                if !write_pending && !write_queue.is_empty() {
                    let take = write_queue.len().min(4096);
                    write_inflight.clear();
                    write_inflight.extend(write_queue.drain(..take));
                    unsafe {
                        ResetEvent(write_ev.0);
                    }
                    write_ov = OVERLAPPED::default();
                    write_ov.hEvent = write_ev.0;
                    let mut sent = 0u32;
                    let ok = unsafe {
                        WriteFile(
                            handle.0,
                            write_inflight.as_ptr(),
                            write_inflight.len() as u32,
                            &mut sent,
                            &mut write_ov,
                        )
                    };
                    if ok != 0 {
                        if (sent as usize) < write_inflight.len() {
                            for &b in write_inflight[sent as usize..].iter().rev() {
                                write_queue.push_front(b);
                            }
                        }
                        write_inflight.clear();
                        continue;
                    }
                    let err = io::Error::last_os_error();
                    if err.raw_os_error().map(|c| c as u32) == Some(ERROR_IO_PENDING) {
                        write_pending = true;
                    } else {
                        let _ = ui.unbounded_send(Event::Failed(Failure::Lost(match i18n::live() {
                            Lang::ZhCn => format!("串口发送失败：{err}"),
                            Lang::En => format!("Serial write failed: {err}"),
                        })));
                        break;
                    }
                }

                // 4. 零 CPU 阻塞等待：任一事件（读完成 / 写完成 / 新按键或关闭）到达立即醒来
                let mut waits = [ptr::null_mut(); 3];
                let mut count = 0u32;
                let wake_idx = count;
                waits[count as usize] = wake_ev.0;
                count += 1;
                let read_idx = if read_pending {
                    let i = count;
                    waits[count as usize] = read_ev.0;
                    count += 1;
                    Some(i)
                } else {
                    None
                };
                let write_idx = if write_pending {
                    let i = count;
                    waits[count as usize] = write_ev.0;
                    count += 1;
                    Some(i)
                } else {
                    None
                };

                let res = unsafe { WaitForMultipleObjects(count, waits.as_ptr(), 0, INFINITE) };
                if res == WAIT_OBJECT_0 + wake_idx {
                    unsafe {
                        ResetEvent(wake_ev.0);
                    }
                } else if read_idx.is_some_and(|i| res == WAIT_OBJECT_0 + i) {
                    read_pending = false;
                    let mut got = 0u32;
                    let ok = unsafe { GetOverlappedResult(handle.0, &read_ov, &mut got, 0) };
                    if ok == 0 {
                        let err = io::Error::last_os_error();
                        let _ = ui.unbounded_send(Event::Failed(Failure::Lost(match i18n::live() {
                            Lang::ZhCn => format!("串口设备已断开：{err}"),
                            Lang::En => format!("Serial device disconnected: {err}"),
                        })));
                        break;
                    }
                    if got > 0 {
                        shared.ingest_output(&mut processor, &read_buf[..got as usize]);
                    }
                } else if write_idx.is_some_and(|i| res == WAIT_OBJECT_0 + i) {
                    write_pending = false;
                    let mut sent = 0u32;
                    let ok = unsafe { GetOverlappedResult(handle.0, &write_ov, &mut sent, 0) };
                    if ok == 0 {
                        let err = io::Error::last_os_error();
                        let _ = ui.unbounded_send(Event::Failed(Failure::Lost(match i18n::live() {
                            Lang::ZhCn => format!("串口发送失败：{err}"),
                            Lang::En => format!("Serial write failed: {err}"),
                        })));
                        break;
                    }
                    if (sent as usize) < write_inflight.len() {
                        for &b in write_inflight[sent as usize..].iter().rev() {
                            write_queue.push_front(b);
                        }
                    }
                    write_inflight.clear();
                } else {
                    let _ = ui.unbounded_send(Event::Failed(Failure::Lost(
                        i18n::tr("串口等待异常中断", "Serial wait interrupted unexpectedly").into(),
                    )));
                    break;
                }
            }

            bridge.abort();
            unsafe {
                CancelIoEx(handle.0, ptr::null());
            }
        });
        if let Err(err) = spawned {
            let _ = ui_err.unbounded_send(Event::Failed(Failure::Serial(match i18n::live() {
                Lang::ZhCn => format!("启动串口线程失败：{err}"),
                Lang::En => format!("Failed to start serial thread: {err}"),
            })));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn device_path_validation_rejects_bad_and_control_tty_paths() {
        assert!(validate_device_path("").is_err());
        assert!(validate_device_path("   ").is_err());
        assert!(validate_device_path("/etc/passwd").is_err());
        assert!(validate_device_path("/dev/../etc/passwd").is_err());
        #[cfg(unix)]
        {
            assert!(validate_device_path("/dev/tty").is_err());
            assert!(validate_device_path("/dev/console").is_err());
            assert!(validate_device_path("/dev/ptmx").is_err());
            assert!(validate_device_path("/dev/fd/0").is_err());
            assert!(validate_device_path("/dev/stdin").is_err());
            assert_eq!(
                validate_device_path(" /dev/cu.usbserial-1410 ").unwrap(),
                "/dev/cu.usbserial-1410"
            );
            assert!(test("/dev/null".into(), SerialConfig::default()).is_err());
        }
        #[cfg(windows)]
        {
            assert_eq!(validate_device_path("com3").unwrap(), "COM3");
            assert_eq!(validate_device_path(r"\\.\COM12").unwrap(), "COM12");
            assert!(validate_device_path("COM0").is_err());
            assert!(validate_device_path("COM999").is_err());
        }
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn serial_roundtrips_over_virtual_pty_and_closes_cleanly() {
        use std::ffi::CStr;
        use std::os::fd::RawFd;
        let mut master: RawFd = -1;
        let mut slave: RawFd = -1;
        let mut name_buf = [0 as libc::c_char; 256];
        let rc = unsafe {
            libc::openpty(
                &mut master,
                &mut slave,
                name_buf.as_mut_ptr(),
                std::ptr::null_mut(),
                std::ptr::null_mut(),
            )
        };
        assert_eq!(rc, 0, "openpty failed");
        let slave_path = unsafe { CStr::from_ptr(name_buf.as_ptr()) }
            .to_str()
            .unwrap()
            .to_string();
        unsafe {
            libc::close(slave);
        }

        // 测试串口打开/参数配置
        test(slave_path.clone(), SerialConfig { baud: 115200, ..Default::default() }).unwrap();

        let (cmd_tx, cmd_rx) = mpsc::unbounded_channel();
        let (ui_tx, mut ui_rx) = ui_mpsc::unbounded();
        let shared = Arc::new(Shared::new(
            crate::term::TermSize { cols: 80, rows: 24 },
            cmd_tx.clone(),
            ui_tx.clone(),
        ));
        connect(
            slave_path,
            SerialConfig { baud: 115200, ..Default::default() },
            shared.clone(),
            cmd_rx,
            ui_tx,
        );

        use futures::StreamExt as _;
        let ev = tokio::time::timeout(std::time::Duration::from_secs(3), ui_rx.next())
            .await
            .unwrap()
            .unwrap();
        assert!(matches!(ev, Event::StreamConnected));

        // 模拟交换机 Console 往串口发横幅，验证终端收到
        let banner = b"Switch-Console# ";
        let wrote = unsafe { libc::write(master, banner.as_ptr().cast(), banner.len()) };
        assert_eq!(wrote as usize, banner.len());

        // 从终端往串口发命令，验证 master 收到
        cmd_tx.send(Command::Input(b"show int\r".to_vec())).unwrap();
        let mut got = [0u8; 64];
        let read_n = unsafe { libc::read(master, got.as_mut_ptr().cast(), got.len()) };
        assert!(read_n > 0);
        assert!(std::str::from_utf8(&got[..read_n as usize]).unwrap().contains("show int"));

        let mut saw_banner = false;
        for _ in 0..40 {
            let line: String = {
                let term = shared.term.lock();
                use alacritty_terminal::grid::Dimensions as _;
                use alacritty_terminal::index::{Column, Line};
                let g = term.grid();
                (0..g.columns()).map(|c| g[Line(0)][Column(c)].c).collect()
            };
            if line.contains("Switch-Console#") {
                saw_banner = true;
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(25)).await;
        }
        assert!(saw_banner, "串口终端没收到横幅");

        let _ = cmd_tx.send(Command::Close);
        unsafe {
            libc::close(master);
        }
    }
}
