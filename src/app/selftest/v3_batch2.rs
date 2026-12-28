//! 第三版第二批自动验收：RDP 远程桌面表单、X.224 连通性测试、安全 `.rdp` 文件生成、系统钥匙串隔离/保留/清除与最近连接记录。

use super::*;
use crate::store::{Protocol, RdpConfig, RdpDisplay};
use gpui_component::IndexPath;
use std::path::PathBuf;
use tokio::{
    io::{AsyncReadExt as _, AsyncWriteExt as _},
    net::TcpListener,
    sync::oneshot,
};

struct MockRdpServer {
    port: u16,
    stop: Option<oneshot::Sender<()>>,
    thread: Option<std::thread::JoinHandle<()>>,
}

impl Drop for MockRdpServer {
    fn drop(&mut self) {
        if let Some(tx) = self.stop.take() {
            let _ = tx.send(());
        }
        if let Some(h) = self.thread.take() {
            let _ = h.join();
        }
    }
}

fn spawn_mock_rdp() -> anyhow::Result<MockRdpServer> {
    let (ready_tx, ready_rx) = std::sync::mpsc::sync_channel::<anyhow::Result<u16>>(1);
    let (stop_tx, mut stop_rx) = oneshot::channel::<()>();
    let thread = std::thread::Builder::new()
        .name("selftest-rdp".into())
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
                            tokio::spawn(async move {
                                let mut buf = [0u8; 64];
                                let Ok(n) = sock.read(&mut buf).await else { return };
                                if n >= 11 && buf[0] == 0x03 && buf[1] == 0x00 && (buf[5] & 0xf0) == 0xe0 {
                                    let resp: [u8; 19] = [
                                        0x03, 0x00, 0x00, 0x13,
                                        0x0e, 0xd0,
                                        0x00, 0x00, 0x12, 0x34, 0x00,
                                        0x02, 0x00, 0x08, 0x00,
                                        0x02, 0x00, 0x00, 0x00,
                                    ];
                                    let _ = sock.write_all(&resp).await;
                                }
                            });
                        }
                    }
                }
            });
        })?;
    let port = ready_rx.recv()??;
    Ok(MockRdpServer {
        port,
        stop: Some(stop_tx),
        thread: Some(thread),
    })
}

struct RecordGuard {
    record: PathBuf,
    slots: Vec<Slot>,
}

impl Drop for RecordGuard {
    fn drop(&mut self) {
        crate::rdp::set_selftest_record(None);
        let _ = std::fs::remove_file(&self.record);
        let _ = std::fs::remove_file(self.record.with_extension("tmp"));
        let rdp_dir = store::data_dir().join("rdp-launch");
        if let Ok(entries) = std::fs::read_dir(&rdp_dir) {
            for entry in entries.flatten() {
                let _ = std::fs::remove_file(entry.path());
            }
        }
        for slot in &self.slots {
            let _ = slot.delete();
        }
    }
}

fn contains_secret_utf8_or_utf16le(bytes: &[u8], secret: &str) -> bool {
    if bytes.windows(secret.len()).any(|w| w == secret.as_bytes()) {
        return true;
    }
    let utf16: Vec<u8> = secret
        .encode_utf16()
        .flat_map(|u| u.to_le_bytes())
        .collect();
    !utf16.is_empty() && bytes.windows(utf16.len()).any(|w| w == utf16.as_slice())
}

pub async fn check(app: &App_, cx: &mut Cx, ssh_port: u16) -> anyhow::Result<()> {
    let mock = spawn_mock_rdp()?;
    let record = store::data_dir().join("rdp-launch-record.txt");
    let _ = std::fs::remove_file(&record);
    crate::rdp::set_selftest_record(Some(record.clone()));
    let mut guard = RecordGuard {
        record: record.clone(),
        slots: Vec::new(),
    };

    let secret_1 = "rdp-selftest-secret-99";
    let secret_2 = "rdp-selftest-secret-2";

    // 1. 新建连接切换 RDP：默认端口 3389、拦截非法地址、识别非 RDP 端口并测通模拟 RDP 服务
    app.update_in(cx, |app, window, cx| {
        app.open_form(None, window, cx);
        app.switch_form_protocol(Protocol::Rdp, window, cx);
        let Some(Dialog::Form(form)) = &app.dialog else {
            anyhow::bail!("RDP 表单没打开");
        };
        anyhow::ensure!(
            form.port.read(cx).value().trim() == "3389",
            "切换到 RDP 后默认端口不是 3389"
        );
        // 拦截带换行/注入字符的地址
        form.addr
            .update(cx, |s, cx| s.set_value("127.0.0.1\nredirectdrives:i:1", window, cx));
        app.submit_form(false, window, cx);
        let err = match &app.dialog {
            Some(Dialog::Form(f)) => f.error.clone(),
            _ => None,
        };
        anyhow::ensure!(err.is_some(), "非法 RDP 地址没有被拦下");

        // 拿本地 SSH 端口测试 RDP，必须报错说明不是远程桌面
        let Some(Dialog::Form(form)) = &app.dialog else {
            anyhow::bail!("RDP 表单没保持打开");
        };
        form.addr.update(cx, |s, cx| s.set_value("127.0.0.1", window, cx));
        form.port
            .update(cx, |s, cx| s.set_value(ssh_port.to_string(), window, cx));
        app.run_test(window, cx);
        Ok(())
    })??;

    let non_rdp_err = wait(cx, "SSH 端口被 RDP 测试拒绝", 10, |cx| {
        app.update(cx, |app, _| match &app.dialog {
            Some(Dialog::Form(f)) => match f.test.as_ref().map(|t| &t.state) {
                Some(TestState::Failed(why)) => Some(why.to_string()),
                Some(TestState::Passed(_)) => Some("UNEXPECTED_PASS".into()),
                _ => None,
            },
            _ => None,
        })
        .ok()?
    })
    .await?;
    anyhow::ensure!(
        non_rdp_err.contains("不是远程桌面"),
        "测 SSH 端口的报错不对：{non_rdp_err}"
    );

    // 改填 Mock RDP 端口：X.224 握手测试应通过
    app.update_in(cx, |app, window, cx| {
        let Some(Dialog::Form(form)) = &mut app.dialog else {
            anyhow::bail!("RDP 表单没保持打开");
        };
        form.name.update(cx, |s, cx| s.set_value("Windows 测试机", window, cx));
        form.addr.update(cx, |s, cx| s.set_value("127.0.0.1", window, cx));
        form.port
            .update(cx, |s, cx| s.set_value(mock.port.to_string(), window, cx));
        form.rdp_user
            .update(cx, |s, cx| s.set_value(r"CORP\Alice", window, cx));
        form.rdp_password
            .update(cx, |s, cx| s.set_value(secret_1, window, cx));
        form.remember = true;
        form.rdp_display.update(cx, |s, cx| {
            s.set_selected_index(Some(IndexPath::new(1)), window, cx)
        });
        form.rdp_clipboard = true;
        form.rdp_admin = true;
        app.run_test(window, cx);
        Ok(())
    })??;

    wait(cx, "RDP X.224 测试通过", 10, |cx| {
        app.update(cx, |app, _| match &app.dialog {
            Some(Dialog::Form(f)) => match f.test.as_ref().map(|t| &t.state) {
                Some(TestState::Passed(_)) => Some(Ok(())),
                Some(TestState::Failed(why)) => Some(Err(anyhow::anyhow!("RDP 测试失败：{why}"))),
                _ => None,
            },
            _ => None,
        })
        .ok()?
    })
    .await??;

    // 2. 保存并连接：不新开终端标签、生成安全 .rdp 文件、记入最近连接、密码只在钥匙串里
    let tabs_before = app.update(cx, |app, _| app.sessions.len())?;
    app.update_in(cx, |app, window, cx| {
        app.submit_form(true, window, cx);
        anyhow::ensure!(app.dialog.is_none(), "RDP 保存并连接后弹窗没关");
        Ok(())
    })??;

    let report = wait(cx, "RDP 启动记录落盘", 10, |_| {
        std::fs::read_to_string(&record).ok().filter(|s| !s.is_empty())
    })
    .await?;

    let saved = wait(cx, "RDP 记入最近连接", 10, |cx| {
        app.update(cx, |app, _| {
            app.hosts
                .hosts()
                .iter()
                .find(|h| h.protocol == Protocol::Rdp && h.name == "Windows 测试机")
                .filter(|h| h.last.is_some())
                .cloned()
        })
        .ok()?
    })
    .await?;

    let tabs_after = app.update(cx, |app, _| app.sessions.len())?;
    anyhow::ensure!(tabs_before == tabs_after, "RDP 不应该在软件里多开终端标签");
    anyhow::ensure!(saved.remember, "勾选记住密码后 remember 应为 true");
    anyhow::ensure!(
        saved.rdp == Some(RdpConfig {
            display: RdpDisplay::Fit1920x1080,
            clipboard: true,
            admin_session: true,
        }),
        "保存的 RDP 参数不对：{:?}",
        saved.rdp
    );

    // 核对生成的 .rdp 文件内容与安全性
    let expect_addr = format!("full address:s:127.0.0.1:{}", mock.port);
    anyhow::ensure!(report.contains(&expect_addr), "缺少地址：{report}");
    anyhow::ensure!(report.contains("username:s:CORP\\Alice"), "缺少用户名：{report}");
    anyhow::ensure!(report.contains("screen mode id:i:1"), "缺少窗口模式：{report}");
    anyhow::ensure!(report.contains("desktopwidth:i:1920"), "缺少宽度：{report}");
    anyhow::ensure!(report.contains("desktopheight:i:1080"), "缺少高度：{report}");
    anyhow::ensure!(report.contains("redirectclipboard:i:1"), "缺少剪贴板开关：{report}");
    anyhow::ensure!(report.contains("administrative session:i:1"), "缺少管理员会话：{report}");
    anyhow::ensure!(report.contains("authentication level:i:2"), "缺少证书告警级别：{report}");
    anyhow::ensure!(!report.contains(secret_1), ".rdp 文件里绝不能出现明文密码！");
    #[cfg(windows)]
    {
        anyhow::ensure!(report.contains("password 51:b:"), "Windows 未写入 DPAPI 加密凭据");
        anyhow::ensure!(report.contains("prompt for credentials:i:0"), "Windows 应免重复输入凭据");
    }
    #[cfg(not(windows))]
    {
        anyhow::ensure!(!report.contains("password 51:b:"), "macOS 不应写入 password 51");
        anyhow::ensure!(report.contains("prompt for credentials:i:1"), "macOS 应保留凭据提示");
    }

    // 核对磁盘所有文件（含 rdp-launch 目录，同时检查 UTF-8 与 UTF-16LE）无明文密码，并核对 Unix 权限
    no_secret_on_disk(secret_1)?;
    let rdp_dir = store::data_dir().join("rdp-launch");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        let dir_mode = std::fs::symlink_metadata(&rdp_dir)?.permissions().mode() & 0o777;
        anyhow::ensure!(dir_mode == 0o700, "rdp-launch 目录权限不是 0700：{dir_mode:o}");
    }
    if let Ok(entries) = std::fs::read_dir(&rdp_dir) {
        for entry in entries.flatten() {
            let p = entry.path();
            if p.is_file() {
                #[cfg(unix)]
                {
                    use std::os::unix::fs::PermissionsExt as _;
                    let mode = std::fs::symlink_metadata(&p)?.permissions().mode() & 0o777;
                    anyhow::ensure!(mode == 0o600, "临时 .rdp 文件权限不是 0600：{mode:o}");
                }
                let bytes = std::fs::read(&p)?;
                anyhow::ensure!(
                    !contains_secret_utf8_or_utf16le(&bytes, secret_1),
                    "临时 .rdp 文件出现明文密码：{}",
                    p.display()
                );
                let _ = std::fs::remove_file(p);
            }
        }
    }

    // 核对密码确实存进了系统钥匙串，且与同端点 SSH 槽位严格隔离
    let slot = Slot::of(&saved);
    guard.slots.push(slot.clone());
    let ssh_same_endpoint = Host {
        protocol: Protocol::Ssh,
        ..saved.clone()
    };
    anyhow::ensure!(
        slot != Slot::of(&ssh_same_endpoint),
        "RDP 钥匙串槽位与 SSH 发生碰撞"
    );
    let mut got_pw = None;
    for _ in 0..40 {
        got_pw = stored(cx, &slot).await?;
        if got_pw.as_deref() == Some(secret_1) {
            break;
        }
        pause(cx, 50).await;
    }
    anyhow::ensure!(
        got_pw.as_deref() == Some(secret_1),
        "系统钥匙串里没有保存 RDP 密码：{got_pw:?}"
    );

    // 2.5 从首页直接点击连接（不带表单内联密码，验证 Windows 走钥匙串读出 + DPAPI 加密路径）
    let _ = std::fs::remove_file(&record);
    app.update_in(cx, |app, window, cx| app.start(saved.clone(), window, cx))?;
    let report2 = wait(cx, "首页启动 RDP 记录落盘", 10, |_| {
        std::fs::read_to_string(&record).ok().filter(|s| !s.is_empty())
    })
    .await?;
    anyhow::ensure!(!report2.contains(secret_1), "二次启动 .rdp 出现明文密码");
    #[cfg(windows)]
    {
        anyhow::ensure!(report2.contains("password 51:b:"), "Windows 从钥匙串读密码后未写入 DPAPI 凭据");
        anyhow::ensure!(report2.contains("prompt for credentials:i:0"), "Windows 钥匙串启动未设免重复提示");
    }
    if let Ok(entries) = std::fs::read_dir(&rdp_dir) {
        for entry in entries.flatten() {
            let p = entry.path();
            if p.is_file() {
                let bytes = std::fs::read(&p)?;
                anyhow::ensure!(
                    !contains_secret_utf8_or_utf16le(&bytes, secret_1),
                    "二次启动临时 .rdp 出现明文密码：{}",
                    p.display()
                );
                let _ = std::fs::remove_file(p);
            }
        }
    }

    // 3. 编辑并留空密码：保留已保存密码；再点「清除已保存密码」：从钥匙串删掉
    app.update_in(cx, |app, window, cx| {
        app.open_form(Some(saved.clone()), window, cx);
        let Some(Dialog::Form(form)) = &app.dialog else {
            anyhow::bail!("编辑 RDP 表单没打开");
        };
        anyhow::ensure!(form.rdp_has_saved_pw, "编辑页未识别已保存密码");
        anyhow::ensure!(form.advanced, "非默认分辨率/管理员会话应自动展开高级设置");
        form.name.update(cx, |s, cx| s.set_value("Windows 测试机-已改", window, cx));
        app.submit_form(false, window, cx);
        Ok(())
    })??;

    let edited = app.update(cx, |app, _| app.hosts.get(saved.id).cloned())?
        .ok_or_else(|| anyhow::anyhow!("编辑后主机丢失"))?;
    anyhow::ensure!(edited.name == "Windows 测试机-已改" && edited.remember, "留空密码应保留已保存标记");
    anyhow::ensure!(
        stored(cx, &slot).await?.as_deref() == Some(secret_1),
        "留空编辑把钥匙串里的 RDP 密码删掉了"
    );

    // 点击清除已保存密码并保存
    app.update_in(cx, |app, window, cx| {
        app.open_form(Some(edited.clone()), window, cx);
        app.clear_rdp_saved_password(window, cx);
        app.submit_form(false, window, cx);
    })?;
    let cleared = app.update(cx, |app, _| app.hosts.get(saved.id).cloned())?
        .ok_or_else(|| anyhow::anyhow!("清除密码后主机丢失"))?;
    anyhow::ensure!(!cleared.remember, "清除已保存密码后 remember 应为 false");
    for _ in 0..40 {
        if stored(cx, &slot).await?.is_none() {
            break;
        }
        pause(cx, 50).await;
    }
    anyhow::ensure!(stored(cx, &slot).await?.is_none(), "清除后钥匙串里还留着旧密码");

    // 4. 再存一次新密码，然后删掉主机：钥匙串里的密码也要一并清干净
    app.update_in(cx, |app, window, cx| {
        app.open_form(Some(cleared.clone()), window, cx);
        if let Some(Dialog::Form(form)) = &mut app.dialog {
            form.rdp_password
                .update(cx, |s, cx| s.set_value(secret_2, window, cx));
            form.remember = true;
        }
        app.submit_form(false, window, cx);
    })?;
    for _ in 0..40 {
        if stored(cx, &slot).await?.as_deref() == Some(secret_2) {
            break;
        }
        pause(cx, 50).await;
    }
    anyhow::ensure!(
        stored(cx, &slot).await?.as_deref() == Some(secret_2),
        "重新保存 RDP 密码没进钥匙串"
    );

    let to_del = app.update(cx, |app, _| app.hosts.get(saved.id).cloned())?
        .ok_or_else(|| anyhow::anyhow!("待删 RDP 主机丢失"))?;
    app.update_in(cx, |app, window, cx| {
        app.ask_delete(Doomed::Host(to_del), window, cx);
        app.delete(window, cx);
    })?;
    for _ in 0..40 {
        if stored(cx, &slot).await?.is_none() {
            break;
        }
        pause(cx, 50).await;
    }
    anyhow::ensure!(stored(cx, &slot).await?.is_none(), "删除 RDP 主机后钥匙串里还留着密码");

    drop(mock);
    pass(
        "rdp-connect",
        "RDP 表单、X.224 握手测试、安全 .rdp 生成、钥匙串隔离/保留/清除与最近连接全通过",
    );
    Ok(())
}

/// 摆拍第三版第二批（RDP）实物图。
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
                serial: Some(crate::store::SerialConfig::default()),
                rdp: None,
                ssh: None,
                remember: false,
                last: None,
            });
            let _ = app.hosts.put(Host {
                id: 0,
                name: "Windows 研发机".into(),
                addr: "192.168.10.20".into(),
                port: 3389,
                user: r"CORP\Administrator".into(),
                group: "办公桌面".into(),
                protocol: Protocol::Rdp,
                proxy_id: None,
                auth: Auth::Password,
                serial: None,
                rdp: Some(RdpConfig {
                    display: RdpDisplay::FullScreen,
                    clipboard: true,
                    admin_session: false,
                }),
                ssh: None,
                remember: true,
                last: None,
            });
            let _ = app.hosts.put(Host {
                id: 0,
                name: "财务跳板机".into(),
                addr: "192.168.10.25".into(),
                port: 3390,
                user: "Administrator".into(),
                group: "办公桌面".into(),
                protocol: Protocol::Rdp,
                proxy_id: None,
                auth: Auth::Password,
                serial: None,
                rdp: Some(RdpConfig {
                    display: RdpDisplay::Fit1920x1080,
                    clipboard: true,
                    admin_session: true,
                }),
                ssh: None,
                remember: false,
                last: None,
            });
        })
    };

    match hold {
        "v3-rdp-form" => {
            let _ = seed(cx);
            app.update_in(cx, |app, window, cx| {
                app.show(None, window, cx);
                app.open_form(None, window, cx);
                app.switch_form_protocol(Protocol::Rdp, window, cx);
                if let Some(Dialog::Form(f)) = &mut app.dialog {
                    f.name.update(cx, |s, cx| s.set_value("Windows 研发机", window, cx));
                    f.addr.update(cx, |s, cx| s.set_value("192.168.10.20", window, cx));
                    f.rdp_user
                        .update(cx, |s, cx| s.set_value(r"CORP\Administrator", window, cx));
                    f.rdp_password
                        .update(cx, |s, cx| s.set_value("demo-password", window, cx));
                    f.remember = true;
                    f.advanced = false;
                }
            })?;
        }
        "v3-rdp-advanced" => {
            let mock = spawn_mock_rdp()?;
            let _ = seed(cx);
            app.update_in(cx, |app, window, cx| {
                app.show(None, window, cx);
                app.open_form(None, window, cx);
                app.switch_form_protocol(Protocol::Rdp, window, cx);
                if let Some(Dialog::Form(f)) = &mut app.dialog {
                    f.name.update(cx, |s, cx| s.set_value("财务跳板机", window, cx));
                    f.addr.update(cx, |s, cx| s.set_value("127.0.0.1", window, cx));
                    f.port
                        .update(cx, |s, cx| s.set_value(mock.port.to_string(), window, cx));
                    f.rdp_user
                        .update(cx, |s, cx| s.set_value("Administrator", window, cx));
                    f.rdp_display.update(cx, |s, cx| {
                        s.set_selected_index(Some(IndexPath::new(1)), window, cx)
                    });
                    f.rdp_clipboard = true;
                    f.rdp_admin = true;
                    f.advanced = true;
                    f.scroll.scroll_to_bottom();
                }
                app.run_test(window, cx);
            })?;
            wait(cx, "RDP 摆拍测试完成", 8, |cx| {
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
                    f.addr.update(cx, |s, cx| s.set_value("192.168.10.25", window, cx));
                    f.port.update(cx, |s, cx| s.set_value("3390", window, cx));
                    f.test = prev_test;
                    f.scroll.scroll_to_bottom();
                    cx.notify();
                }
            })?;
            drop(mock);
        }
        "v3-rdp-home" => {
            let _ = seed(cx);
            let _ = host;
            app.update_in(cx, |app, window, cx| {
                app.fold("网络设备", cx);
                app.fold("办公桌面", cx);
                app.filter(Filter::Group("办公桌面".into()), window, cx);
                app.show(None, window, cx);
            })?;
        }
        _ => {}
    }
    pause(cx, 400).await;
    Ok(())
}
