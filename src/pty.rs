//! 本地终端：Mac 走 PTY，Windows 走系统原生 ConPTY。
//! 对界面暴露的通道（Command / Wakeup / Closed / Failed）和 SSH 保持一致，
//! 复用同一套终端画面、查找条、字号、主题、输入法和快捷命令。

use crate::{
    i18n::{self, Lang},
    ssh::{Command, Event, Failure},
    term::{Shared, TermSize},
};
use std::sync::Arc;
use futures::channel::mpsc as ui_mpsc;
use tokio::sync::mpsc;

/// 测试用的环境变量不能漏进用户的本地终端。
const STRIP_ENVS: &[&str] = &[
    "VIOLETTERM_DATA_DIR",
    "VIOLETTERM_LANG",
    "SSH_TOOL_DATA_DIR",
    "SSH_TOOL_LANG",
    #[cfg(feature = "selftest")]
    "SSH_TOOL_SELFTEST",
    #[cfg(feature = "selftest")]
    "SSH_TOOL_SELFTEST_PW",
    #[cfg(feature = "selftest")]
    "SSH_TOOL_SELFTEST_FP",
    #[cfg(feature = "selftest")]
    "SSH_TOOL_SELFTEST_HOLD",
];

/// 启动一个本地终端。收到 Command::Close 或关闭命令通道时停掉子进程树并回收资源。
pub fn spawn(
    shared: Arc<Shared>,
    commands_rx: mpsc::UnboundedReceiver<Command>,
    ui: ui_mpsc::UnboundedSender<Event>,
) {
    platform::spawn(shared, commands_rx, ui);
}

#[cfg(unix)]
mod platform {
    use super::*;
    use alacritty_terminal::vte::ansi::{Processor, StdSyncHandler};
    use std::{
        collections::VecDeque,
        fs::File,
        io::{self, Read as _, Write as _},
        os::{
            fd::{AsRawFd as _, FromRawFd as _, RawFd},
            unix::process::CommandExt as _,
        },
        path::Path,
        process::{Child, Command as ProcessCommand},
        sync::Mutex,
        thread,
        time::{Duration, Instant},
    };

    fn set_nonblock_cloexec(fd: RawFd) {
        unsafe {
            libc::fcntl(fd, libc::F_SETFD, libc::FD_CLOEXEC);
            let flags = libc::fcntl(fd, libc::F_GETFL);
            if flags >= 0 {
                libc::fcntl(fd, libc::F_SETFL, flags | libc::O_NONBLOCK);
            }
        }
    }

    fn default_shell() -> String {
        if let Ok(shell) = std::env::var("SHELL")
            && !shell.is_empty()
            && Path::new(&shell).is_file()
        {
            return shell;
        }
        for fallback in ["/bin/zsh", "/bin/bash", "/bin/sh"] {
            if Path::new(fallback).is_file() {
                return fallback.into();
            }
        }
        "/bin/sh".into()
    }

    fn shell_label(path: &str) -> String {
        Path::new(path)
            .file_name()
            .and_then(|s| s.to_str())
            .filter(|s| !s.is_empty())
            .unwrap_or("shell")
            .to_string()
    }

    fn has_nonempty_env(name: &str) -> bool {
        std::env::var_os(name).is_some_and(|v| !v.is_empty())
    }

    fn open_pty(size: TermSize) -> Result<(String, File, Child, libc::pid_t), String> {
        let mut master_fd: RawFd = -1;
        let mut slave_fd: RawFd = -1;
        let mut ws = libc::winsize {
            ws_row: size.rows.clamp(1, u16::MAX as usize) as u16,
            ws_col: size.cols.clamp(1, u16::MAX as usize) as u16,
            ws_xpixel: 0,
            ws_ypixel: 0,
        };
        let ok = unsafe {
            libc::openpty(
                &mut master_fd,
                &mut slave_fd,
                std::ptr::null_mut(),
                std::ptr::null_mut(),
                &mut ws,
            )
        };
        if ok != 0 {
            let err = io::Error::last_os_error();
            return Err(match i18n::live() {
                Lang::ZhCn => format!("打不开本地终端：{err}"),
                Lang::En => format!("Failed to open local terminal: {err}"),
            });
        }
        set_nonblock_cloexec(master_fd);
        unsafe { libc::fcntl(slave_fd, libc::F_SETFD, libc::FD_CLOEXEC) };

        let shell = default_shell();
        let label = shell_label(&shell);
        let mut cmd = ProcessCommand::new(&shell);
        // Mac 上作为登录 Shell 启动，才能读到 Homebrew 等用户的 PATH 配置。
        if matches!(label.as_str(), "zsh" | "bash" | "fish" | "ksh") {
            cmd.arg("-l");
        }
        if let Some(home) = std::env::home_dir()
            && home.is_dir()
        {
            cmd.current_dir(home);
        }
        cmd.env("TERM", "xterm-256color");
        cmd.env("COLORTERM", "truecolor");
        // 从桌面图标启动的 Mac 应用常不带 LANG，补上 UTF-8 免得中文显示乱码。
        if !has_nonempty_env("LANG") && !has_nonempty_env("LC_ALL") && !has_nonempty_env("LC_CTYPE")
        {
            let locale = if cfg!(target_os = "macos") { "UTF-8" } else { "C.UTF-8" };
            cmd.env("LC_CTYPE", locale);
        }
        for key in STRIP_ENVS {
            cmd.env_remove(key);
        }

        // pre_exec 里只调异步信号安全的系统调用。
        unsafe {
            cmd.pre_exec(move || {
                // 清掉父进程可能继承下来的信号屏蔽和忽略，免得子 Shell 收不到 SIGHUP/SIGINT。
                let mut empty: libc::sigset_t = std::mem::zeroed();
                libc::sigemptyset(&mut empty);
                libc::sigprocmask(libc::SIG_SETMASK, &empty, std::ptr::null_mut());
                for sig in [
                    libc::SIGHUP,
                    libc::SIGINT,
                    libc::SIGQUIT,
                    libc::SIGPIPE,
                    libc::SIGTSTP,
                    libc::SIGTTIN,
                    libc::SIGTTOU,
                    libc::SIGCHLD,
                ] {
                    libc::signal(sig, libc::SIG_DFL);
                }

                if libc::setsid() == -1 {
                    return Err(io::Error::last_os_error());
                }
                if libc::ioctl(slave_fd, libc::TIOCSCTTY as _, 0) == -1 {
                    return Err(io::Error::last_os_error());
                }
                for target in 0..=2 {
                    if libc::dup2(slave_fd, target) == -1 {
                        return Err(io::Error::last_os_error());
                    }
                    // 当 slave_fd 本身 <= 2 时 dup2 是空操作，会保留 FD_CLOEXEC，必须显式清掉。
                    libc::fcntl(target, libc::F_SETFD, 0);
                }
                if slave_fd > 2 {
                    libc::close(slave_fd);
                }
                if master_fd > 2 {
                    libc::close(master_fd);
                }
                Ok(())
            });
        }

        let child = match cmd.spawn() {
            Ok(child) => child,
            Err(err) => {
                unsafe {
                    libc::close(slave_fd);
                    libc::close(master_fd);
                }
                return Err(match i18n::live() {
                    Lang::ZhCn => format!("启动 {label} 失败：{err}"),
                    Lang::En => format!("Failed to start {label}: {err}"),
                });
            }
        };
        // 父进程立刻关掉从端，子进程退出时主端才会收到 EOF。
        unsafe { libc::close(slave_fd) };

        let pgid = child.id() as libc::pid_t;
        let master = unsafe { File::from_raw_fd(master_fd) };
        Ok((label, master, child, pgid))
    }

    fn resize_fd(fd: RawFd, size: TermSize) {
        let ws = libc::winsize {
            ws_row: size.rows.clamp(1, u16::MAX as usize) as u16,
            ws_col: size.cols.clamp(1, u16::MAX as usize) as u16,
            ws_xpixel: 0,
            ws_ypixel: 0,
        };
        unsafe { libc::ioctl(fd, libc::TIOCSWINSZ, &ws) };
    }

    /// 关掉主端并清理会话进程组，不等待脱离的子进程关闭从端，绝不卡死。
    fn teardown(master: Option<File>, mut child: Child, pgid: libc::pid_t) {
        let fg_pgid = master
            .as_ref()
            .map(|m| unsafe { libc::tcgetpgrp(m.as_raw_fd()) })
            .unwrap_or(-1);
        // 先关掉唯一的主端 FD，内核也会向前台进程组发 SIGHUP。
        drop(master);

        if fg_pgid > 0 && fg_pgid != pgid {
            unsafe { libc::kill(-fg_pgid, libc::SIGHUP) };
        }
        if pgid > 0 {
            unsafe { libc::kill(-pgid, libc::SIGHUP) };
            let deadline = Instant::now() + Duration::from_millis(250);
            while Instant::now() < deadline {
                if matches!(child.try_wait(), Ok(Some(_))) {
                    return;
                }
                thread::sleep(Duration::from_millis(20));
            }
            if fg_pgid > 0 && fg_pgid != pgid {
                unsafe { libc::kill(-fg_pgid, libc::SIGKILL) };
            }
            unsafe { libc::kill(-pgid, libc::SIGKILL) };
        } else {
            let _ = child.kill();
        }
        let _ = child.wait();
    }

    pub fn spawn(
        shared: Arc<Shared>,
        mut commands_rx: mpsc::UnboundedReceiver<Command>,
        ui: ui_mpsc::UnboundedSender<Event>,
    ) {
        let size = shared.size();
        let mut wake_fds: [RawFd; 2] = [-1, -1];
        if unsafe { libc::pipe(wake_fds.as_mut_ptr()) } != 0 {
            let err = io::Error::last_os_error();
            let _ = ui.unbounded_send(Event::Failed(Failure::Local(match i18n::live() {
                Lang::ZhCn => format!("准备本地终端通道失败：{err}"),
                Lang::En => format!("Failed to initialize local terminal pipe: {err}"),
            })));
            return;
        }
        set_nonblock_cloexec(wake_fds[0]);
        set_nonblock_cloexec(wake_fds[1]);
        let mut wake_rx = unsafe { File::from_raw_fd(wake_fds[0]) };
        let wake_tx = unsafe { File::from_raw_fd(wake_fds[1]) };

        let queue: Arc<Mutex<VecDeque<Command>>> = Arc::default();
        let queue_push = queue.clone();
        // 用现有的后台运行时把命令搬进队列并敲醒 poll，不再多开一条 OS 线程。
        let bridge = crate::ssh::runtime().spawn(async move {
            let mut wake_tx = wake_tx;
            while let Some(cmd) = commands_rx.recv().await {
                let stop = matches!(cmd, Command::Close);
                queue_push.lock().unwrap().push_back(cmd);
                let _ = wake_tx.write(&[1u8]);
                if stop {
                    return;
                }
            }
            queue_push.lock().unwrap().push_back(Command::Close);
            let _ = wake_tx.write(&[1u8]);
        });

        let ui_err = ui.clone();
        let started = thread::Builder::new().name("pty-io".into()).spawn(move || {
            let (label, mut master, child, pgid) = match open_pty(size) {
                Ok(opened) => opened,
                Err(why) => {
                    bridge.abort();
                    let _ = ui.unbounded_send(Event::Failed(Failure::Local(why)));
                    return;
                }
            };
            let _ = ui.unbounded_send(Event::LocalStarted(label));

            let mut parser: Processor<StdSyncHandler> = Processor::new();
            let mut pending_write: VecDeque<u8> = VecDeque::new();
            let mut write_broken = false;
            let mut closed_by_ui = false;
            let mut read_buf = [0u8; 8192];
            let mut wake_buf = [0u8; 64];

            'io: loop {
                // 把积压的命令先收完；Command::Close 随时优先生效，不会被写阻塞饿死。
                loop {
                    let next = queue.lock().unwrap().pop_front();
                    let Some(cmd) = next else { break };
                    match cmd {
                        Command::Input(bytes) => {
                            if !write_broken {
                                pending_write.extend(bytes);
                            }
                        }
                        Command::Resize(next) => resize_fd(master.as_raw_fd(), next),
                        Command::Close => {
                            closed_by_ui = true;
                            break 'io;
                        }
                    }
                }

                // 尽量非阻塞写出去，写不下时再交给 POLLOUT。
                while !write_broken && !pending_write.is_empty() {
                    let (head, _) = pending_write.as_slices();
                    match master.write(head) {
                        Ok(0) => {
                            write_broken = true;
                            pending_write.clear();
                        }
                        Ok(n) => {
                            pending_write.drain(..n);
                        }
                        Err(err) if err.kind() == io::ErrorKind::WouldBlock => break,
                        Err(err) if err.kind() == io::ErrorKind::Interrupted => continue,
                        Err(_) => {
                            // 写失败不设 closed_by_ui，继续把读端剩余内容排干再发 Event::Closed。
                            write_broken = true;
                            pending_write.clear();
                        }
                    }
                }

                let master_events = if !write_broken && !pending_write.is_empty() {
                    libc::POLLIN | libc::POLLOUT
                } else {
                    libc::POLLIN
                };
                let mut fds = [
                    libc::pollfd { fd: master.as_raw_fd(), events: master_events, revents: 0 },
                    libc::pollfd { fd: wake_rx.as_raw_fd(), events: libc::POLLIN, revents: 0 },
                ];

                // 支持 DEC 2026 同步输出超时，防止全屏程序卡死或崩掉后画面一直冻住。
                let timeout_ms = match parser.sync_timeout().sync_timeout() {
                    Some(deadline) => deadline
                        .saturating_duration_since(Instant::now())
                        .as_millis()
                        .min(i32::MAX as u128) as i32,
                    None => -1,
                };

                let ready = unsafe { libc::poll(fds.as_mut_ptr(), fds.len() as libc::nfds_t, timeout_ms) };
                if ready < 0 {
                    let err = io::Error::last_os_error();
                    if err.kind() == io::ErrorKind::Interrupted {
                        continue;
                    }
                    break;
                }
                if ready == 0 {
                    parser.stop_sync(&mut *shared.term.lock());
                    shared.wake();
                    continue;
                }

                if fds[1].revents & (libc::POLLIN | libc::POLLHUP) != 0 {
                    while wake_rx.read(&mut wake_buf).unwrap_or(0) > 0 {}
                }

                if fds[0].revents & (libc::POLLIN | libc::POLLHUP | libc::POLLERR) != 0 {
                    loop {
                        match master.read(&mut read_buf) {
                            Ok(0) => break 'io,
                            Ok(n) => {
                                parser.advance(&mut *shared.term.lock(), &read_buf[..n]);
                                shared.wake();
                            }
                            Err(err) if err.kind() == io::ErrorKind::WouldBlock => break,
                            Err(err) if err.kind() == io::ErrorKind::Interrupted => continue,
                            Err(_) => break 'io,
                        }
                    }
                }
            }

            bridge.abort();
            teardown(Some(master), child, pgid);
            if !closed_by_ui {
                let _ = ui.unbounded_send(Event::Closed);
            }
        });
        if let Err(err) = started {
            let _ = ui_err.unbounded_send(Event::Failed(Failure::Local(match i18n::live() {
                Lang::ZhCn => format!("启动本地终端失败：{err}"),
                Lang::En => format!("Failed to start local terminal: {err}"),
            })));
        }
    }
}

#[cfg(windows)]
mod platform {
    use super::*;
    use alacritty_terminal::vte::ansi::{Processor, StdSyncHandler};
    use std::{
        ffi::{OsStr, c_void},
        fs::File,
        io::{self, Read as _, Write as _},
        mem,
        os::windows::{
            ffi::OsStrExt as _,
            io::{FromRawHandle as _, RawHandle},
        },
        path::PathBuf,
        ptr,
        sync::{
            Arc, Mutex,
            atomic::{AtomicBool, Ordering},
        },
        thread,
        time::Instant,
    };
    use windows_sys::Win32::{
        Foundation::{CloseHandle, DUPLICATE_SAME_ACCESS, DuplicateHandle, HANDLE, S_OK},
        System::{
            Console::{COORD, ClosePseudoConsole, CreatePseudoConsole, HPCON, ResizePseudoConsole},
            JobObjects::{
                AssignProcessToJobObject, CreateJobObjectW, JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE,
                JOBOBJECT_EXTENDED_LIMIT_INFORMATION, JobObjectExtendedLimitInformation,
                SetInformationJobObject,
            },
            Pipes::CreatePipe,
            Threading::{
                CREATE_SUSPENDED, CREATE_UNICODE_ENVIRONMENT, CreateProcessW,
                DeleteProcThreadAttributeList, EXTENDED_STARTUPINFO_PRESENT, GetCurrentProcess,
                INFINITE, InitializeProcThreadAttributeList, LPPROC_THREAD_ATTRIBUTE_LIST,
                PROCESS_INFORMATION, PROC_THREAD_ATTRIBUTE_PSEUDOCONSOLE, ResumeThread,
                STARTF_USESTDHANDLES, STARTUPINFOEXW, TerminateProcess, UpdateProcThreadAttribute,
                WaitForSingleObject,
            },
        },
    };

    struct Session {
        hpcon: HPCON,
        job: HANDLE,
        process: HANDLE,
    }

    // 句柄都在控制线程里串行访问。
    unsafe impl Send for Session {}

    impl Session {
        fn resize(&mut self, size: TermSize) {
            if self.hpcon == 0 {
                return;
            }
            let coord = COORD {
                X: size.cols.clamp(1, i16::MAX as usize) as i16,
                Y: size.rows.clamp(1, i16::MAX as usize) as i16,
            };
            unsafe { ResizePseudoConsole(self.hpcon, coord) };
        }

        fn dup_process(&self) -> Option<HANDLE> {
            if self.process.is_null() {
                return None;
            }
            let mut copy: HANDLE = ptr::null_mut();
            let ok = unsafe {
                let me = GetCurrentProcess();
                DuplicateHandle(me, self.process, me, &mut copy, 0, 0, DUPLICATE_SAME_ACCESS) != 0
            };
            ok.then_some(copy)
        }

        fn close(&mut self) {
            // 先关 Job Object 杀掉整个子进程树，再兜底 TerminateProcess，最后关 ConPTY（读线程仍在排空，不死锁）。
            if !self.job.is_null() {
                unsafe { CloseHandle(self.job) };
                self.job = ptr::null_mut();
            }
            if !self.process.is_null() {
                unsafe { TerminateProcess(self.process, 1) };
            }
            if self.hpcon != 0 {
                unsafe { ClosePseudoConsole(self.hpcon) };
                self.hpcon = 0;
            }
        }

        fn reap(mut self) {
            if !self.process.is_null() {
                unsafe {
                    WaitForSingleObject(self.process, 2000);
                    CloseHandle(self.process);
                }
                self.process = ptr::null_mut();
            }
        }
    }

    impl Drop for Session {
        fn drop(&mut self) {
            if !self.job.is_null() {
                unsafe { CloseHandle(self.job) };
                self.job = ptr::null_mut();
            }
            if self.hpcon != 0 {
                unsafe { ClosePseudoConsole(self.hpcon) };
                self.hpcon = 0;
            }
            if !self.process.is_null() {
                unsafe { CloseHandle(self.process) };
                self.process = ptr::null_mut();
            }
        }
    }

    fn wide_nul(s: &OsStr) -> Vec<u16> {
        s.encode_wide().chain(std::iter::once(0)).collect()
    }

    /// 把路径包在双引号里转成 UTF-16，不经过有损 UTF-8 转换。
    fn quoted_wide_nul(path: &OsStr) -> Vec<u16> {
        let mut out = Vec::with_capacity(path.len() + 3);
        out.push(b'"' as u16);
        out.extend(path.encode_wide());
        out.push(b'"' as u16);
        out.push(0);
        out
    }

    fn find_on_path(exe: &str) -> Option<PathBuf> {
        let paths = std::env::var_os("PATH")?;
        for dir in std::env::split_paths(&paths) {
            if !dir.is_absolute() {
                continue;
            }
            let full = dir.join(exe);
            if full.is_file() {
                return Some(full);
            }
        }
        None
    }

    fn default_shell() -> (PathBuf, String) {
        if let Some(pwsh) = find_on_path("pwsh.exe") {
            return (pwsh, "PowerShell".into());
        }
        if let Some(ps) = find_on_path("powershell.exe") {
            return (ps, "PowerShell".into());
        }
        if let Some(comspec) = std::env::var_os("COMSPEC") {
            let trimmed = comspec.to_string_lossy();
            let clean = trimmed.trim().trim_matches('"');
            let path = PathBuf::from(clean);
            if path.is_absolute() && path.is_file() {
                let label = path
                    .file_stem()
                    .and_then(|s| s.to_str())
                    .filter(|s| !s.is_empty())
                    .unwrap_or("cmd")
                    .to_string();
                return (path, label);
            }
        }
        let sysroot = std::env::var_os("SystemRoot")
            .map(PathBuf::from)
            .filter(|p| p.is_absolute())
            .unwrap_or_else(|| PathBuf::from(r"C:\Windows"));
        (sysroot.join("System32").join("cmd.exe"), "cmd".into())
    }

    fn wide_upper_key(s: &OsStr) -> Vec<u16> {
        s.encode_wide()
            .map(|u| if (b'a' as u16..=b'z' as u16).contains(&u) { u - 32 } else { u })
            .collect()
    }

    /// 构造 Windows 的 Unicode 环境变量块（按 UTF-16 不区分大小写顺序排列，保留原始代理项，双 0 结尾）。
    fn env_block() -> Vec<u16> {
        let mut entries: Vec<(Vec<u16>, Vec<u16>, Vec<u16>)> = Vec::new();
        let drop_keys: Vec<Vec<u16>> = STRIP_ENVS
            .iter()
            .map(|s| wide_upper_key(OsStr::new(s)))
            .collect();
        let term_key = wide_upper_key(OsStr::new("TERM"));
        let color_key = wide_upper_key(OsStr::new("COLORTERM"));

        for (k, v) in std::env::vars_os() {
            let sort_key = wide_upper_key(&k);
            if drop_keys.contains(&sort_key) || sort_key == term_key || sort_key == color_key {
                continue;
            }
            entries.push((sort_key, k.encode_wide().collect(), v.encode_wide().collect()));
        }
        entries.push((
            term_key,
            OsStr::new("TERM").encode_wide().collect(),
            OsStr::new("xterm-256color").encode_wide().collect(),
        ));
        entries.push((
            color_key,
            OsStr::new("COLORTERM").encode_wide().collect(),
            OsStr::new("truecolor").encode_wide().collect(),
        ));
        entries.sort_by(|a, b| a.0.cmp(&b.0));

        let mut out = Vec::new();
        for (_, k, v) in entries {
            out.extend(k);
            out.push(b'=' as u16);
            out.extend(v);
            out.push(0);
        }
        out.push(0);
        out
    }

    fn create_kill_on_close_job() -> HANDLE {
        unsafe {
            let job = CreateJobObjectW(ptr::null(), ptr::null());
            if job.is_null() {
                return ptr::null_mut();
            }
            let mut info: JOBOBJECT_EXTENDED_LIMIT_INFORMATION = mem::zeroed();
            info.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
            let ok = SetInformationJobObject(
                job,
                JobObjectExtendedLimitInformation,
                &info as *const _ as *const c_void,
                mem::size_of::<JOBOBJECT_EXTENDED_LIMIT_INFORMATION>() as u32,
            );
            if ok == 0 {
                CloseHandle(job);
                return ptr::null_mut();
            }
            job
        }
    }

    fn open_conpty(size: TermSize) -> Result<(String, File, File, Session), String> {
        let mut in_read: HANDLE = ptr::null_mut();
        let mut in_write: HANDLE = ptr::null_mut();
        let mut out_read: HANDLE = ptr::null_mut();
        let mut out_write: HANDLE = ptr::null_mut();

        unsafe {
            if CreatePipe(&mut in_read, &mut in_write, ptr::null(), 0) == 0 {
                let err = io::Error::last_os_error();
                return Err(match i18n::live() {
                    Lang::ZhCn => format!("准备本地终端输入失败：{err}"),
                    Lang::En => format!("Failed to create local terminal input pipe: {err}"),
                });
            }
            if CreatePipe(&mut out_read, &mut out_write, ptr::null(), 0) == 0 {
                let err = io::Error::last_os_error();
                CloseHandle(in_read);
                CloseHandle(in_write);
                return Err(match i18n::live() {
                    Lang::ZhCn => format!("准备本地终端输出失败：{err}"),
                    Lang::En => format!("Failed to create local terminal output pipe: {err}"),
                });
            }
        }

        let coord = COORD {
            X: size.cols.clamp(1, i16::MAX as usize) as i16,
            Y: size.rows.clamp(1, i16::MAX as usize) as i16,
        };
        let mut hpcon: HPCON = 0;
        // flags 传 0：兼容 Windows 10 1809+ 与 Windows 11，且不会启动时卡住等光标回应。
        let hr = unsafe { CreatePseudoConsole(coord, in_read, out_write, 0, &mut hpcon) };
        unsafe {
            CloseHandle(in_read);
            CloseHandle(out_write);
        }
        if hr != S_OK {
            unsafe {
                CloseHandle(in_write);
                CloseHandle(out_read);
            }
            return Err(i18n::tr(
                "当前系统无法打开本地终端（需要 Windows 10 1809 及以上版本）",
                "Cannot open local terminal on this system (requires Windows 10 1809 or later)",
            )
            .into());
        }

        // 出错时先关管道再关 ConPTY，避免 conhost 往无人读取的管道写数据时死锁。
        let cleanup = |hpcon: HPCON, in_w: HANDLE, out_r: HANDLE| unsafe {
            CloseHandle(in_w);
            CloseHandle(out_r);
            ClosePseudoConsole(hpcon);
        };

        let mut attr_size: usize = 0;
        unsafe { InitializeProcThreadAttributeList(ptr::null_mut(), 1, 0, &mut attr_size) };
        let mut attr_buf = vec![0usize; attr_size.div_ceil(mem::size_of::<usize>())];
        let attr_list = attr_buf.as_mut_ptr() as LPPROC_THREAD_ATTRIBUTE_LIST;
        let attr_ok =
            unsafe { InitializeProcThreadAttributeList(attr_list, 1, 0, &mut attr_size) != 0 };
        if !attr_ok {
            let err = io::Error::last_os_error();
            cleanup(hpcon, in_write, out_read);
            return Err(match i18n::live() {
                Lang::ZhCn => format!("准备本地终端失败：{err}"),
                Lang::En => format!("Failed to prepare local terminal: {err}"),
            });
        }

        let set_ok = unsafe {
            UpdateProcThreadAttribute(
                attr_list,
                0,
                PROC_THREAD_ATTRIBUTE_PSEUDOCONSOLE as usize,
                hpcon as *const c_void,
                mem::size_of::<HPCON>(),
                ptr::null_mut(),
                ptr::null(),
            ) != 0
        };
        if !set_ok {
            let err = io::Error::last_os_error();
            unsafe { DeleteProcThreadAttributeList(attr_list) };
            cleanup(hpcon, in_write, out_read);
            return Err(match i18n::live() {
                Lang::ZhCn => format!("绑定本地终端失败：{err}"),
                Lang::En => format!("Failed to attach local terminal: {err}"),
            });
        }

        let mut si: STARTUPINFOEXW = unsafe { mem::zeroed() };
        si.StartupInfo.cb = mem::size_of::<STARTUPINFOEXW>() as u32;
        // 设 STARTF_USESTDHANDLES 且把三个 hStd* 留为 NULL：禁止继承父进程的重定向管道，
        // 强制子进程把标准输入输出全部接到 ConPTY 上。
        si.StartupInfo.dwFlags = STARTF_USESTDHANDLES;
        si.lpAttributeList = attr_list;

        let (shell, label) = default_shell();
        let app_name = wide_nul(shell.as_os_str());
        let mut cmdline = quoted_wide_nul(shell.as_os_str());
        let cwd = std::env::home_dir()
            .filter(|dir| dir.is_dir())
            .map(|dir| wide_nul(dir.as_os_str()));
        let env = env_block();
        let mut pi: PROCESS_INFORMATION = unsafe { mem::zeroed() };

        let spawned = unsafe {
            CreateProcessW(
                app_name.as_ptr(),
                cmdline.as_mut_ptr(),
                ptr::null(),
                ptr::null(),
                0,
                EXTENDED_STARTUPINFO_PRESENT | CREATE_UNICODE_ENVIRONMENT | CREATE_SUSPENDED,
                env.as_ptr() as *const c_void,
                cwd.as_ref().map_or(ptr::null(), |v| v.as_ptr()),
                &si.StartupInfo,
                &mut pi,
            ) != 0
        };
        let spawn_err = io::Error::last_os_error();
        unsafe { DeleteProcThreadAttributeList(attr_list) };

        if !spawned {
            cleanup(hpcon, in_write, out_read);
            return Err(match i18n::live() {
                Lang::ZhCn => format!("启动 {label} 失败：{spawn_err}"),
                Lang::En => format!("Failed to start {label}: {spawn_err}"),
            });
        }

        let mut job = create_kill_on_close_job();
        if !job.is_null() {
            let assigned = unsafe { AssignProcessToJobObject(job, pi.hProcess) != 0 };
            if !assigned {
                unsafe { CloseHandle(job) };
                job = ptr::null_mut();
            }
        }
        unsafe {
            ResumeThread(pi.hThread);
            CloseHandle(pi.hThread);
        }

        let reader = unsafe { File::from_raw_handle(out_read as RawHandle) };
        let writer = unsafe { File::from_raw_handle(in_write as RawHandle) };
        Ok((label, reader, writer, Session { hpcon, job, process: pi.hProcess }))
    }

    pub fn spawn(
        shared: Arc<Shared>,
        mut commands_rx: mpsc::UnboundedReceiver<Command>,
        ui: ui_mpsc::UnboundedSender<Event>,
    ) {
        let size = shared.size();
        let ui_err = ui.clone();
        let started = thread::Builder::new().name("pty-ctrl".into()).spawn(move || {
            let (label, mut reader, mut writer, mut session) = match open_conpty(size) {
                Ok(opened) => opened,
                Err(why) => {
                    let _ = ui.unbounded_send(Event::Failed(Failure::Local(why)));
                    return;
                }
            };

            let closed_by_ui = Arc::new(AtomicBool::new(false));
            let closed_flag = closed_by_ui.clone();
            let ui_read = ui.clone();
            let read_shared = shared.clone();

            // 单独的写线程：即使子进程暂停不读 stdin，也不会堵死控制线程响应 Command::Close。
            let (write_tx, write_rx) = std::sync::mpsc::channel::<Vec<u8>>();
            let writer_thread = thread::Builder::new().name("pty-write".into()).spawn(move || {
                while let Ok(bytes) = write_rx.recv() {
                    if writer.write_all(&bytes).is_err() || writer.flush().is_err() {
                        break;
                    }
                }
            });

            // 读线程先起成功，再向界面发 LocalStarted；带 DEC 2026 同步输出超时兜底。
            let parser: Arc<Mutex<Processor<StdSyncHandler>>> = Arc::new(Mutex::new(Processor::new()));
            let reader_thread = thread::Builder::new().name("pty-read".into()).spawn(move || {
                let mut buf = [0u8; 8192];
                let mut sync_timer: Option<tokio::task::JoinHandle<()>> = None;
                loop {
                    match reader.read(&mut buf) {
                        Ok(0) => break,
                        Ok(n) => {
                            let deadline = {
                                let mut p = parser.lock().unwrap();
                                p.advance(&mut *read_shared.term.lock(), &buf[..n]);
                                p.sync_timeout().sync_timeout()
                            };
                            read_shared.wake();
                            if let Some(prev) = sync_timer.take() {
                                prev.abort();
                            }
                            if let Some(deadline) = deadline {
                                let p_sync = parser.clone();
                                let s_sync = read_shared.clone();
                                sync_timer = Some(crate::ssh::runtime().spawn(async move {
                                    tokio::time::sleep_until(tokio::time::Instant::from_std(deadline))
                                        .await;
                                    let mut p = p_sync.lock().unwrap();
                                    if p.sync_timeout()
                                        .sync_timeout()
                                        .is_some_and(|at| Instant::now() >= at)
                                    {
                                        p.stop_sync(&mut *s_sync.term.lock());
                                        s_sync.wake();
                                    }
                                }));
                            }
                        }
                        Err(err) if err.kind() == io::ErrorKind::Interrupted => continue,
                        Err(_) => break,
                    }
                }
                if let Some(prev) = sync_timer.take() {
                    prev.abort();
                }
                if !closed_flag.load(Ordering::Acquire) {
                    let _ = ui_read.unbounded_send(Event::Closed);
                }
            });

            enum Ctrl {
                User(Command),
                ChildExited,
            }

            let (ctrl_tx, ctrl_rx) = std::sync::mpsc::channel::<Ctrl>();
            let ctrl_user = ctrl_tx.clone();
            let bridge = crate::ssh::runtime().spawn(async move {
                while let Some(cmd) = commands_rx.recv().await {
                    let stop = matches!(cmd, Command::Close);
                    if ctrl_user.send(Ctrl::User(cmd)).is_err() || stop {
                        return;
                    }
                }
                let _ = ctrl_user.send(Ctrl::User(Command::Close));
            });

            // Windows ConPTY 在子进程 exit 后不会自动关输出管道，必须盯着子进程退出再关 ConPTY。
            let wait_thread = session.dup_process().map(|proc_handle| {
                let raw = proc_handle as usize;
                let ctrl_exit = ctrl_tx.clone();
                thread::Builder::new().name("pty-wait".into()).spawn(move || {
                    let handle = raw as HANDLE;
                    unsafe {
                        WaitForSingleObject(handle, INFINITE);
                        CloseHandle(handle);
                    }
                    let _ = ctrl_exit.send(Ctrl::ChildExited);
                })
            });

            let (Ok(writer_handle), Ok(reader_handle)) = (writer_thread, reader_thread) else {
                bridge.abort();
                drop(write_tx);
                session.close();
                if let Some(Ok(h)) = wait_thread {
                    let _ = h.join();
                }
                session.reap();
                let _ = ui.unbounded_send(Event::Failed(Failure::Local(
                    i18n::tr("启动本地终端线程失败", "Failed to start local terminal threads")
                        .into(),
                )));
                return;
            };

            let _ = ui.unbounded_send(Event::LocalStarted(label));

            while let Ok(msg) = ctrl_rx.recv() {
                match msg {
                    Ctrl::User(Command::Input(bytes)) => {
                        let _ = write_tx.send(bytes);
                    }
                    Ctrl::User(Command::Resize(next)) => session.resize(next),
                    Ctrl::User(Command::Close) => {
                        closed_by_ui.store(true, Ordering::Release);
                        break;
                    }
                    // Shell 自己 exit 退出了：不设 closed_by_ui，关掉 ConPTY 让读线程排干后发 Event::Closed。
                    Ctrl::ChildExited => break,
                }
            }
            bridge.abort();
            drop(write_tx);
            session.close();
            let _ = writer_handle.join();
            let _ = reader_handle.join();
            if let Some(Ok(h)) = wait_thread {
                let _ = h.join();
            }
            session.reap();
        });
        if let Err(err) = started {
            let _ = ui_err.unbounded_send(Event::Failed(Failure::Local(match i18n::live() {
                Lang::ZhCn => format!("启动本地终端失败：{err}"),
                Lang::En => format!("Failed to start local terminal: {err}"),
            })));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use alacritty_terminal::{
        grid::Dimensions as _,
        index::{Column, Line},
    };
    use futures::StreamExt as _;
    use std::thread;
    use std::time::{Duration, Instant};

    fn screen_text(shared: &Shared) -> String {
        let term = shared.term.lock();
        let grid = term.grid();
        let mut out = String::new();
        for row in 0..grid.screen_lines() {
            let line = &grid[Line(row as i32)];
            for col in 0..grid.columns() {
                out.push(line[Column(col)].c);
            }
            out.push('\n');
        }
        out
    }

    #[test]
    fn local_shell_runs_commands_resizes_and_exits_cleanly() {
        let (commands_tx, commands_rx) = mpsc::unbounded_channel();
        let (ui, mut rx) = ui_mpsc::unbounded::<Event>();
        let shared = Arc::new(Shared::new(TermSize { cols: 80, rows: 24 }, commands_tx.clone(), ui.clone()));

        spawn(shared.clone(), commands_rx, ui);

        let started = futures::executor::block_on(rx.next());
        assert!(matches!(started, Some(Event::LocalStarted(ref s)) if !s.is_empty()));

        let line = if cfg!(windows) {
            "echo pty-test-ok; exit\r"
        } else {
            "echo pty-$((20+22)); exit\r"
        };
        let expect = if cfg!(windows) { "pty-test-ok" } else { "pty-42" };
        commands_tx.send(Command::Resize(TermSize { cols: 100, rows: 30 })).unwrap();
        commands_tx.send(Command::Input(line.as_bytes().to_vec())).unwrap();

        let deadline = Instant::now() + Duration::from_secs(12);
        let mut saw_output = false;
        let mut saw_closed = false;
        while Instant::now() < deadline && !(saw_output && saw_closed) {
            if screen_text(&shared).contains(expect) {
                saw_output = true;
            }
            while let Ok(ev) = rx.try_recv() {
                if matches!(ev, Event::Closed) {
                    saw_closed = true;
                }
            }
            thread::sleep(Duration::from_millis(50));
        }
        assert!(saw_output, "没看到本地终端输出：{:?}", screen_text(&shared));
        assert!(saw_closed, "exit 后本地终端没有正常结束");
    }

    #[test]
    fn closing_local_shell_stops_running_and_background_processes() {
        let (commands_tx, commands_rx) = mpsc::unbounded_channel();
        let (ui, mut rx) = ui_mpsc::unbounded::<Event>();
        let shared = Arc::new(Shared::new(TermSize { cols: 80, rows: 24 }, commands_tx.clone(), ui.clone()));

        spawn(shared.clone(), commands_rx, ui);
        let started = futures::executor::block_on(rx.next());
        assert!(matches!(started, Some(Event::LocalStarted(_))));

        // 起一个后台子进程占着从端，再立刻关标签，不能卡死读线程。
        let bg = if cfg!(windows) {
            "Start-Sleep -Seconds 60\r"
        } else {
            "sleep 60 &\r"
        };
        commands_tx.send(Command::Input(bg.as_bytes().to_vec())).unwrap();
        thread::sleep(Duration::from_millis(250));

        drop(shared);
        commands_tx.send(Command::Close).unwrap();
        drop(commands_tx);
        let deadline = Instant::now() + Duration::from_secs(5);
        while Instant::now() < deadline {
            match rx.try_recv() {
                Err(ui_mpsc::TryRecvError::Closed) => return,
                Ok(_) => {}
                Err(ui_mpsc::TryRecvError::Empty) => thread::sleep(Duration::from_millis(30)),
            }
        }
        panic!("发送 Close 后本地终端线程没有在 5 秒内退出");
    }
}
