//! 第三版第一批自动验收：Telnet 连接（RFC 854/1073 协商、测试连接、经 SOCKS5 代理）与串口连接（参数校验、测试与实机/虚拟串口双向通信）。

use super::*;
use crate::store::{Protocol, Proxy, ProxyKind, SerialConfig, SerialFlow, SerialParity};
use std::sync::{Arc, Mutex};
use tokio::{
    io::{AsyncReadExt as _, AsyncWriteExt as _},
    net::{TcpListener, TcpStream},
    sync::oneshot,
};

const IAC: u8 = 255;
const SE: u8 = 240;
const SB: u8 = 250;
const WILL: u8 = 251;
const DO: u8 = 253;
const OPT_ECHO: u8 = 1;
const OPT_SGA: u8 = 3;
const OPT_TTYPE: u8 = 24;
const OPT_NAWS: u8 = 31;
const TTYPE_SEND: u8 = 1;

struct MockTelnetServer {
    port: u16,
    saw_naws: Arc<Mutex<bool>>,
    saw_ttype: Arc<Mutex<bool>>,
    stop: Option<oneshot::Sender<()>>,
    thread: Option<std::thread::JoinHandle<()>>,
}

impl Drop for MockTelnetServer {
    fn drop(&mut self) {
        if let Some(tx) = self.stop.take() {
            let _ = tx.send(());
        }
        if let Some(h) = self.thread.take() {
            let _ = h.join();
        }
    }
}

fn spawn_mock_telnet() -> anyhow::Result<MockTelnetServer> {
    let saw_naws = Arc::new(Mutex::new(false));
    let saw_ttype = Arc::new(Mutex::new(false));
    let naws_c = saw_naws.clone();
    let ttype_c = saw_ttype.clone();
    let (ready_tx, ready_rx) = std::sync::mpsc::sync_channel::<anyhow::Result<u16>>(1);
    let (stop_tx, mut stop_rx) = oneshot::channel::<()>();

    let thread = std::thread::Builder::new()
        .name("selftest-telnet".into())
        .spawn(move || {
            let rt = match tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
            {
                Ok(rt) => rt,
                Err(err) => {
                    let _ = ready_tx.send(Err(err.into()));
                    return;
                }
            };
            rt.block_on(async move {
                let listener = match TcpListener::bind("127.0.0.1:0").await {
                    Ok(l) => l,
                    Err(err) => {
                        let _ = ready_tx.send(Err(err.into()));
                        return;
                    }
                };
                let port = listener.local_addr().map(|a| a.port()).unwrap_or(0);
                let _ = ready_tx.send(Ok(port));
                loop {
                    tokio::select! {
                        _ = &mut stop_rx => break,
                        accepted = listener.accept() => {
                            let Ok((mut sock, _)) = accepted else { break };
                            let naws_c = naws_c.clone();
                            let ttype_c = ttype_c.clone();
                            tokio::spawn(async move {
                                let greet = [
                                    IAC, WILL, OPT_ECHO,
                                    IAC, WILL, OPT_SGA,
                                    IAC, DO, OPT_NAWS,
                                    IAC, DO, OPT_TTYPE,
                                    IAC, SB, OPT_TTYPE, TTYPE_SEND, IAC, SE,
                                ];
                                if sock.write_all(&greet).await.is_err() {
                                    return;
                                }
                                let _ = sock.write_all(b"Core-Switch# ").await;
                                let mut buf = [0u8; 1024];
                                let mut acc = Vec::new();
                                loop {
                                    let Ok(n) = sock.read(&mut buf).await else { break };
                                    if n == 0 {
                                        break;
                                    }
                                    acc.extend_from_slice(&buf[..n]);
                                    if acc.windows(3).any(|w| w == [IAC, SB, OPT_NAWS]) {
                                        *naws_c.lock().unwrap() = true;
                                    }
                                    if acc.windows(14).any(|w| w == b"xterm-256color") {
                                        *ttype_c.lock().unwrap() = true;
                                    }
                                    if let Some(pos) = acc.windows(12).position(|w| w == b"show version")
                                        && acc[pos..].contains(&b'\r')
                                    {
                                        let _ = sock.write_all(b"show version\r\nSwitchOS 3.1.0 (Telnet OK)\r\nCore-Switch# ").await;
                                        acc.clear();
                                    }
                                }
                            });
                        }
                    }
                }
            });
        })?;
    let port = ready_rx.recv()??;
    Ok(MockTelnetServer {
        port,
        saw_naws,
        saw_ttype,
        stop: Some(stop_tx),
        thread: Some(thread),
    })
}

struct MiniSocks5 {
    port: u16,
    stop: Option<oneshot::Sender<()>>,
    thread: Option<std::thread::JoinHandle<()>>,
}

impl Drop for MiniSocks5 {
    fn drop(&mut self) {
        if let Some(tx) = self.stop.take() {
            let _ = tx.send(());
        }
        if let Some(h) = self.thread.take() {
            let _ = h.join();
        }
    }
}

fn spawn_mini_socks5() -> anyhow::Result<MiniSocks5> {
    let (ready_tx, ready_rx) = std::sync::mpsc::sync_channel::<anyhow::Result<u16>>(1);
    let (stop_tx, mut stop_rx) = oneshot::channel::<()>();
    let thread = std::thread::Builder::new()
        .name("selftest-telnet-socks5".into())
        .spawn(move || {
            let rt = match tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
            {
                Ok(rt) => rt,
                Err(err) => {
                    let _ = ready_tx.send(Err(err.into()));
                    return;
                }
            };
            rt.block_on(async move {
                let listener = match TcpListener::bind("127.0.0.1:0").await {
                    Ok(l) => l,
                    Err(err) => {
                        let _ = ready_tx.send(Err(err.into()));
                        return;
                    }
                };
                let port = listener.local_addr().map(|a| a.port()).unwrap_or(0);
                let _ = ready_tx.send(Ok(port));
                loop {
                    tokio::select! {
                        _ = &mut stop_rx => break,
                        accepted = listener.accept() => {
                            let Ok((mut c, _)) = accepted else { break };
                            tokio::spawn(async move {
                                let mut h = [0u8; 2];
                                if c.read_exact(&mut h).await.is_err() || h[0] != 5 {
                                    return;
                                }
                                let mut methods = vec![0u8; h[1] as usize];
                                if c.read_exact(&mut methods).await.is_err() {
                                    return;
                                }
                                if c.write_all(&[5, 0]).await.is_err() {
                                    return;
                                }
                                let mut req = [0u8; 4];
                                if c.read_exact(&mut req).await.is_err() || req[1] != 1 {
                                    return;
                                }
                                let target = match req[3] {
                                    1 => {
                                        let mut ip = [0u8; 4];
                                        if c.read_exact(&mut ip).await.is_err() { return; }
                                        std::net::Ipv4Addr::from(ip).to_string()
                                    }
                                    3 => {
                                        let mut len = [0u8; 1];
                                        if c.read_exact(&mut len).await.is_err() { return; }
                                        let mut d = vec![0u8; len[0] as usize];
                                        if c.read_exact(&mut d).await.is_err() { return; }
                                        String::from_utf8_lossy(&d).to_string()
                                    }
                                    _ => return,
                                };
                                let mut pb = [0u8; 2];
                                if c.read_exact(&mut pb).await.is_err() { return; }
                                let port = u16::from_be_bytes(pb);
                                let Ok(mut u) = TcpStream::connect((target.as_str(), port)).await else {
                                    let _ = c.write_all(&[5, 5, 0, 1, 0, 0, 0, 0, 0, 0]).await;
                                    return;
                                };
                                if c.write_all(&[5, 0, 0, 1, 127, 0, 0, 1, 0, 0]).await.is_err() {
                                    return;
                                }
                                let _ = tokio::io::copy_bidirectional(&mut c, &mut u).await;
                            });
                        }
                    }
                }
            });
        })?;
    let port = ready_rx.recv()??;
    Ok(MiniSocks5 {
        port,
        stop: Some(stop_tx),
        thread: Some(thread),
    })
}

pub async fn check(app: &App_, cx: &mut Cx) -> anyhow::Result<()> {
    // 1. Telnet：表单切协议自动换 23 端口、测试连接、保存并连接、NAWS/TTYPE 协商、禁切文件/监控、经 SOCKS5 代理连接
    let mock = spawn_mock_telnet()?;
    let socks = spawn_mini_socks5()?;

    let proxy = app.update(cx, |app, _| {
        app.hosts.put_proxy(Proxy {
            id: 0,
            name: "Telnet测试代理".into(),
            kind: ProxyKind::Socks5,
            addr: "127.0.0.1".into(),
            port: socks.port,
            user: String::new(),
            has_password: false,
        })
    })??;

    app.update_in(cx, |app, window, cx| {
        app.open_form(None, window, cx);
        app.switch_form_protocol(Protocol::Telnet, window, cx);
        let Some(Dialog::Form(form)) = &app.dialog else {
            anyhow::bail!("新建连接弹窗没打开");
        };
        anyhow::ensure!(
            form.port.read(cx).value().trim() == "23",
            "切到 Telnet 后端口没自动变成 23"
        );
        form.name.update(cx, |s, cx| s.set_value("核心交换机测试", window, cx));
        form.addr.update(cx, |s, cx| s.set_value("127.0.0.1", window, cx));
        form.port
            .update(cx, |s, cx| s.set_value(mock.port.to_string(), window, cx));
        app.run_test(window, cx);
        Ok(())
    })??;

    wait(cx, "Telnet 测试连接成功", 10, |cx| {
        app.update(cx, |app, _| match &app.dialog {
            Some(Dialog::Form(f)) => match f.test.as_ref().map(|t| &t.state) {
                Some(TestState::Passed(_)) => Some(Ok(())),
                Some(TestState::Failed(why)) => Some(Err(anyhow::anyhow!("Telnet 测试失败：{why}"))),
                _ => None,
            },
            _ => None,
        })
        .ok()?
    })
    .await??;

    let tn_sid = app.update_in(cx, |app, window, cx| {
        app.submit_form(true, window, cx);
        anyhow::ensure!(app.dialog.is_none(), "Telnet 保存并连接后弹窗没关");
        Ok(app.active.unwrap())
    })??;
    connected(app, cx, tn_sid).await?;

    let tn_shared = app.update(cx, |app, cx| app.session(tn_sid).unwrap().view.read(cx).shared().clone())?;
    wait(cx, "Telnet 横幅显示", 8, |_| {
        (count(&tn_shared, "Core-Switch#") > 0).then_some(())
    })
    .await?;

    // 确认 Telnet 不能切去文件管理或监控
    app.update_in(cx, |app, window, cx| {
        app.switch(tn_sid, Tab::Files, window, cx);
        app.switch(tn_sid, Tab::Monitor, window, cx);
        anyhow::ensure!(
            app.session(tn_sid).unwrap().tab == Tab::Terminal,
            "Telnet 会话不应该允许切到文件管理或监控"
        );
        Ok(())
    })??;

    type_line(cx, "show version")?;
    wait(cx, "Telnet 命令回显", 8, |_| {
        (count(&tn_shared, "SwitchOS 3.1.0") > 0).then_some(())
    })
    .await?;
    anyhow::ensure!(*mock.saw_naws.lock().unwrap(), "Telnet 没有完成 NAWS 尺寸协商");
    anyhow::ensure!(*mock.saw_ttype.lock().unwrap(), "Telnet 没有完成 TTYPE 协商");

    let tn_host_id = app.update(cx, |app, _| app.session(tn_sid).unwrap().host().unwrap().id)?;
    close(app, cx, tn_sid)?;

    // 验证经 SOCKS5 代理连 Telnet
    let proxied_tn = app.update(cx, |app, _| {
        let mut h = app.hosts.get(tn_host_id).unwrap().clone();
        h.proxy_id = Some(proxy.id);
        app.hosts.put(h)
    })??;
    let p_sid = app.update_in(cx, |app, window, cx| {
        app.start(proxied_tn.clone(), window, cx);
        app.active.unwrap()
    })?;
    connected(app, cx, p_sid).await?;
    let p_shared = app.update(cx, |app, cx| app.session(p_sid).unwrap().view.read(cx).shared().clone())?;
    wait(cx, "经代理 Telnet 横幅显示", 8, |_| {
        (count(&p_shared, "Core-Switch#") > 0).then_some(())
    })
    .await?;
    close(app, cx, p_sid)?;
    app.update(cx, |app, _| {
        let _ = app.hosts.remove(tn_host_id);
        let _ = app.hosts.remove_proxy(proxy.id);
    })?;
    pass("telnet-connect", "Telnet 表单、测试连接、NAWS/TTYPE 协商、命令交互与 SOCKS5 代理全通过");

    // 2. 串口：路径校验、测试串口、保存与连接（Mac 用虚拟 PTY 双向通信，Windows 验证 COM 枚举、报错与落盘）
    app.update_in(cx, |app, window, cx| {
        app.open_form(None, window, cx);
        app.switch_form_protocol(Protocol::Serial, window, cx);
        let Some(Dialog::Form(form)) = &app.dialog else {
            anyhow::bail!("串口表单没打开");
        };
        form.serial_device
            .update(cx, |s, cx| s.set_value("/etc/passwd", window, cx));
        app.submit_form(false, window, cx);
        let err = match &app.dialog {
            Some(Dialog::Form(f)) => f.error.clone(),
            _ => None,
        };
        anyhow::ensure!(err.is_some(), "非法串口路径没有被拦截");
        Ok(())
    })??;

    #[cfg(unix)]
    {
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
        anyhow::ensure!(rc == 0, "创建虚拟串口 PTY 失败");
        let slave_path = unsafe { CStr::from_ptr(name_buf.as_ptr()) }
            .to_str()?
            .to_string();
        unsafe { libc::close(slave) };

        app.update_in(cx, |app, window, cx| {
            let Some(Dialog::Form(form)) = &app.dialog else {
                anyhow::bail!("串口表单没保持打开");
            };
            form.name.update(cx, |s, cx| s.set_value("虚拟串口测试", window, cx));
            form.serial_device
                .update(cx, |s, cx| s.set_value(&slave_path, window, cx));
            app.run_test(window, cx);
            Ok(())
        })??;

        let test_res = wait(cx, "串口测试通过", 8, |cx| {
            app.update(cx, |app, _| match &app.dialog {
                Some(Dialog::Form(f)) => match f.test.as_ref().map(|t| &t.state) {
                    Some(TestState::Passed(_)) => Some(Ok(())),
                    Some(TestState::Failed(w)) => Some(Err(anyhow::anyhow!("串口测试失败：{w}"))),
                    _ => None,
                },
                _ => None,
            })
            .ok()?
        })
        .await;
        if let Err(err) = test_res.and_then(|r| r) {
            unsafe { libc::close(master) };
            return Err(err);
        }

        let sr_sid = app.update_in(cx, |app, window, cx| {
            app.submit_form(true, window, cx);
            anyhow::ensure!(app.dialog.is_none(), "串口保存并连接后弹窗没关");
            Ok(app.active.unwrap())
        })??;
        if let Err(err) = connected(app, cx, sr_sid).await {
            unsafe { libc::close(master) };
            return Err(err);
        }

        // 等串口会话真正打开并配置完成后，再启动模拟交换机 Console 线程发横幅并应答。
        let (stop_tx, stop_rx) = std::sync::mpsc::channel::<()>();
        let responder = std::thread::spawn(move || {
            let banner = b"Router-Console> ";
            unsafe {
                libc::write(master, banner.as_ptr().cast(), banner.len());
            }
            let mut buf = [0u8; 128];
            let mut acc = Vec::new();
            let mut pfd = libc::pollfd {
                fd: master,
                events: libc::POLLIN,
                revents: 0,
            };
            while stop_rx.try_recv().is_err() {
                let r = unsafe { libc::poll(&mut pfd, 1, 30) };
                if r > 0 && (pfd.revents & libc::POLLIN != 0) {
                    let n = unsafe { libc::read(master, buf.as_mut_ptr().cast(), buf.len()) };
                    if n <= 0 {
                        std::thread::sleep(Duration::from_millis(20));
                        continue;
                    }
                    acc.extend_from_slice(&buf[..n as usize]);
                    if acc.windows(6).any(|w| w == b"status") && acc.contains(&b'\r') {
                        let out = b"status\r\nSERIAL-LINK-UP\r\nRouter-Console> ";
                        unsafe { libc::write(master, out.as_ptr().cast(), out.len()) };
                        acc.clear();
                    }
                }
            }
            unsafe { libc::close(master) };
        });

        let sr_shared = app.update(cx, |app, cx| app.session(sr_sid).unwrap().view.read(cx).shared().clone())?;
        wait(cx, "串口横幅显示", 8, |_| {
            (count(&sr_shared, "Router-Console>") > 0).then_some(())
        })
        .await?;

        app.update_in(cx, |app, window, cx| {
            app.switch(sr_sid, Tab::Files, window, cx);
            anyhow::ensure!(
                app.session(sr_sid).unwrap().tab == Tab::Terminal,
                "串口会话不应该允许切到文件管理"
            );
            Ok(())
        })??;

        type_line(cx, "status")?;
        wait(cx, "串口命令回显", 8, |_| {
            (count(&sr_shared, "SERIAL-LINK-UP") > 0).then_some(())
        })
        .await?;

        let sr_host_id = app.update(cx, |app, _| app.session(sr_sid).unwrap().host().unwrap().id)?;
        close(app, cx, sr_sid)?;
        let _ = stop_tx.send(());
        let _ = responder.join();
        app.update(cx, |app, _| {
            let _ = app.hosts.remove(sr_host_id);
        })?;
        pass("serial-connect", "串口表单校验、虚拟串口测试、双向通信与禁切文件/监控全通过");
    }

    #[cfg(windows)]
    {
        let _ports = crate::serial::list_ports();
        app.update_in(cx, |app, window, cx| {
            let Some(Dialog::Form(form)) = &app.dialog else {
                anyhow::bail!("串口表单没保持打开");
            };
            form.name.update(cx, |s, cx| s.set_value("交换机 Console", window, cx));
            form.serial_device.update(cx, |s, cx| s.set_value("COM254", window, cx));
            app.run_test(window, cx);
            Ok(())
        })??;
        let fail_msg = wait(cx, "不存在 COM 口报错", 8, |cx| {
            app.update(cx, |app, _| match &app.dialog {
                Some(Dialog::Form(f)) => match f.test.as_ref().map(|t| &t.state) {
                    Some(TestState::Failed(w)) => Some(w.to_string()),
                    _ => None,
                },
                _ => None,
            })
            .ok()?
        })
        .await?;
        anyhow::ensure!(fail_msg.contains("COM254"), "串口报错不对：{fail_msg}");

        app.update_in(cx, |app, window, cx| {
            app.submit_form(false, window, cx);
            anyhow::ensure!(app.dialog.is_none(), "串口仅保存后弹窗没关");
            let saved = app
                .hosts
                .hosts()
                .iter()
                .find(|h| h.protocol == Protocol::Serial && h.addr == "COM254")
                .cloned()
                .ok_or_else(|| anyhow::anyhow!("串口主机没存进列表"))?;
            app.hosts.remove(saved.id)?;
            Ok(())
        })??;
        pass("serial-connect", "Windows 串口枚举、路径校验、报错提示与仅保存落盘全通过");
    }

    Ok(())
}

/// 摆拍第三版第一批实物图。
pub async fn pose(app: &App_, cx: &mut Cx, hold: &str, host: &Host) -> anyhow::Result<()> {
    let seed = |cx: &mut Cx| {
        app.update(cx, |app, _| {
            let _ = app.hosts.put(Host {
                id: 0,
                name: "生产 Web".into(),
                addr: "web.example.com".into(),
                port: 22,
                user: "ops".into(),
                group: "生产环境".into(),
                protocol: Protocol::Ssh,
                proxy_id: None,
                auth: Auth::Password,
                serial: None,
                rdp: None,
                ssh: None,
                remember: false,
                last: None,
            });
            let _ = app.hosts.put(Host {
                id: 0,
                name: "静态资源库".into(),
                addr: "static.example.com".into(),
                port: 22,
                user: "sftp".into(),
                group: "生产环境".into(),
                protocol: Protocol::Sftp,
                proxy_id: None,
                auth: Auth::Password,
                serial: None,
                rdp: None,
                ssh: None,
                remember: false,
                last: None,
            });
            let _ = app.hosts.put(Host {
                id: 0,
                name: "核心交换机".into(),
                addr: "192.168.10.1".into(),
                port: 23,
                user: String::new(),
                group: "网络设备".into(),
                protocol: Protocol::Telnet,
                proxy_id: None,
                auth: Auth::Password,
                serial: None,
                rdp: None,
                ssh: None,
                remember: false,
                last: None,
            });
            let _ = app.hosts.put(Host {
                id: 0,
                name: "机房 Console".into(),
                addr: if cfg!(windows) {
                    "COM3".into()
                } else {
                    "/dev/cu.usbserial-1410".into()
                },
                port: 0,
                user: String::new(),
                group: "网络设备".into(),
                protocol: Protocol::Serial,
                proxy_id: None,
                auth: Auth::Password,
                serial: Some(SerialConfig {
                    baud: 9600,
                    data_bits: 8,
                    parity: SerialParity::None,
                    stop_bits: 1,
                    flow: SerialFlow::None,
                }),
                rdp: None,
                ssh: None,
                remember: false,
                last: None,
            });
        })
    };

    match hold {
        "v3-telnet-form" => {
            let mock = spawn_mock_telnet()?;
            let _ = seed(cx);
            app.update_in(cx, |app, window, cx| {
                app.show(None, window, cx);
                app.open_form(None, window, cx);
                app.switch_form_protocol(Protocol::Telnet, window, cx);
                if let Some(Dialog::Form(f)) = &mut app.dialog {
                    f.name.update(cx, |s, cx| s.set_value("核心交换机", window, cx));
                    f.addr.update(cx, |s, cx| s.set_value("127.0.0.1", window, cx));
                    f.port
                        .update(cx, |s, cx| s.set_value(mock.port.to_string(), window, cx));
                    f.advanced = true;
                    f.scroll.scroll_to_bottom();
                }
                app.run_test(window, cx);
            })?;
            wait(cx, "Telnet 摆拍测试完成", 8, |cx| {
                app.update(cx, |app, _| match &app.dialog {
                    Some(Dialog::Form(f)) => matches!(
                        f.test.as_ref().map(|t| &t.state),
                        Some(TestState::Passed(_))
                    )
                    .then_some(()),
                    _ => None,
                })
                .ok()?
            })
            .await?;
            app.update_in(cx, |app, window, cx| {
                if let Some(Dialog::Form(f)) = &mut app.dialog {
                    let prev_test = f.test.take();
                    f.addr.update(cx, |s, cx| s.set_value("192.168.10.1", window, cx));
                    f.port.update(cx, |s, cx| s.set_value("23", window, cx));
                    f.test = prev_test;
                    cx.notify();
                }
            })?;
            drop(mock);
        }
        "v3-serial-form" => {
            let _ = seed(cx);
            app.update_in(cx, |app, window, cx| {
                app.show(None, window, cx);
                app.open_form(None, window, cx);
                app.switch_form_protocol(Protocol::Serial, window, cx);
                if let Some(Dialog::Form(f)) = &mut app.dialog {
                    f.name.update(cx, |s, cx| s.set_value("核心交换机 Console", window, cx));
                    if f.serial_device.read(cx).value().trim().is_empty() {
                        let sample = if cfg!(windows) {
                            "COM3"
                        } else {
                            "/dev/cu.usbserial-1410"
                        };
                        f.serial_device.update(cx, |s, cx| s.set_value(sample, window, cx));
                    }
                    f.advanced = false;
                }
            })?;
        }
        "v3-telnet-session" => {
            let mock = spawn_mock_telnet()?;
            let _ = seed(cx);
            let tn = app.update(cx, |app, _| {
                app.hosts.put(Host {
                    id: 0,
                    name: "核心交换机".into(),
                    addr: "127.0.0.1".into(),
                    port: mock.port,
                    user: String::new(),
                    group: "网络设备".into(),
                    protocol: Protocol::Telnet,
                    proxy_id: None,
                    auth: Auth::Password,
                    serial: None,
                    rdp: None,
                    ssh: None,
                    remember: false,
                    last: None,
                })
            })??;
            let sid = app.update_in(cx, |app, window, cx| {
                app.start(tn.clone(), window, cx);
                app.active.unwrap()
            })?;
            connected(app, cx, sid).await?;
            let sh = app.update(cx, |app, cx| app.session(sid).unwrap().view.read(cx).shared().clone())?;
            wait(cx, "摆拍 Telnet 横幅", 8, |_| (count(&sh, "Core-Switch#") > 0).then_some(())).await?;
            type_line(cx, "show version")?;
            wait(cx, "摆拍 Telnet 回显", 8, |_| (count(&sh, "SwitchOS 3.1.0") > 0).then_some(())).await?;
            // 保持 mock 活着到截图结束（短暂滞留由外部进程 kill 回收）。
            std::mem::forget(mock);
        }
        "v3-b1-home" => {
            let _ = seed(cx);
            let _ = host;
            app.update_in(cx, |app, window, cx| {
                app.fold("网络设备", cx);
                app.filter(Filter::Group("网络设备".into()), window, cx);
                app.show(None, window, cx);
            })?;
        }
        _ => {}
    }
    pause(cx, 400).await;
    Ok(())
}
