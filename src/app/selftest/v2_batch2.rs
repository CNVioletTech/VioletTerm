//! 第二版第二批自动验收：SFTP 独立连接 + SOCKS5 / HTTP 代理连接（含代理密码钥匙串与增删改）。

use super::*;
use crate::{
    app::proxy::ProxyModal,
    files::Side,
    secret::Slot,
    store::{DEFAULT_GROUP, HostStore, Protocol, Proxy, ProxyKind},
};
use std::{
    net::SocketAddr,
    sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    },
};
use tokio::{
    io::{AsyncReadExt as _, AsyncWriteExt as _, copy_bidirectional},
    net::{TcpListener, TcpStream},
    sync::oneshot,
};

struct LocalProxy {
    port: u16,
    hits: Arc<AtomicUsize>,
    stop: Option<oneshot::Sender<()>>,
    thread: Option<std::thread::JoinHandle<()>>,
}

impl Drop for LocalProxy {
    fn drop(&mut self) {
        if let Some(tx) = self.stop.take() {
            let _ = tx.send(());
        }
        if let Some(handle) = self.thread.take() {
            let _ = handle.join();
        }
    }
}

fn spawn_socks5_relay(expected_user: &str, expected_pass: &str) -> anyhow::Result<LocalProxy> {
    let expected_user = expected_user.to_string();
    let expected_pass = expected_pass.to_string();
    let hits = Arc::new(AtomicUsize::new(0));
    let hits_bg = hits.clone();
    let (ready_tx, ready_rx) = std::sync::mpsc::sync_channel::<anyhow::Result<u16>>(1);
    let (stop_tx, mut stop_rx) = oneshot::channel::<()>();

    let thread = std::thread::Builder::new()
        .name("selftest-socks5".into())
        .spawn(move || {
            let rt = match tokio::runtime::Builder::new_current_thread().enable_all().build() {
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
                            let Ok((stream, _)) = accepted else { break };
                            let u = expected_user.clone();
                            let p = expected_pass.clone();
                            let hits = hits_bg.clone();
                            tokio::spawn(async move {
                                let _ = handle_socks5(stream, &u, &p, &hits).await;
                            });
                        }
                    }
                }
            });
        })?;

    let port = ready_rx.recv()??;
    Ok(LocalProxy { port, hits, stop: Some(stop_tx), thread: Some(thread) })
}

async fn handle_socks5(
    mut client: TcpStream,
    expected_user: &str,
    expected_pass: &str,
    hits: &AtomicUsize,
) -> anyhow::Result<()> {
    let mut head = [0u8; 2];
    client.read_exact(&mut head).await?;
    anyhow::ensure!(head[0] == 0x05);
    let mut methods = vec![0u8; head[1] as usize];
    client.read_exact(&mut methods).await?;
    if !methods.contains(&0x02) {
        let _ = client.write_all(&[0x05, 0xFF]).await;
        return Ok(());
    }
    client.write_all(&[0x05, 0x02]).await?;

    let mut ver_ulen = [0u8; 2];
    client.read_exact(&mut ver_ulen).await?;
    anyhow::ensure!(ver_ulen[0] == 0x01);
    let mut user = vec![0u8; ver_ulen[1] as usize];
    client.read_exact(&mut user).await?;
    let plen = client.read_u8().await? as usize;
    let mut pass = vec![0u8; plen];
    client.read_exact(&mut pass).await?;
    if user != expected_user.as_bytes() || pass != expected_pass.as_bytes() {
        let _ = client.write_all(&[0x01, 0x01]).await;
        return Ok(());
    }
    client.write_all(&[0x01, 0x00]).await?;

    let mut req = [0u8; 4];
    client.read_exact(&mut req).await?;
    anyhow::ensure!(req[0] == 0x05 && req[1] == 0x01);
    let target = match req[3] {
        0x01 => {
            let mut ip = [0u8; 4];
            client.read_exact(&mut ip).await?;
            let port = client.read_u16().await?;
            format!("{}.{}.{}.{}:{port}", ip[0], ip[1], ip[2], ip[3])
        }
        0x03 => {
            let len = client.read_u8().await? as usize;
            let mut host = vec![0u8; len];
            client.read_exact(&mut host).await?;
            let port = client.read_u16().await?;
            format!("{}:{port}", String::from_utf8_lossy(&host))
        }
        0x04 => {
            let mut ip = [0u8; 16];
            client.read_exact(&mut ip).await?;
            let port = client.read_u16().await?;
            let addr = std::net::Ipv6Addr::from(ip);
            format!("[{addr}]:{port}")
        }
        _ => anyhow::bail!("bad atyp"),
    };

    let mut upstream = match TcpStream::connect(&target).await {
        Ok(s) => s,
        Err(_) => {
            let _ = client.write_all(&[0x05, 0x05, 0x00, 0x01, 0, 0, 0, 0, 0, 0]).await;
            return Ok(());
        }
    };
    let bound: SocketAddr = upstream.local_addr()?;
    let port_bytes = bound.port().to_be_bytes();
    client
        .write_all(&[0x05, 0x00, 0x00, 0x01, 127, 0, 0, 1, port_bytes[0], port_bytes[1]])
        .await?;
    hits.fetch_add(1, Ordering::SeqCst);
    let _ = copy_bidirectional(&mut client, &mut upstream).await;
    Ok(())
}

fn spawn_http_relay(expected_user: &str, expected_pass: &str) -> anyhow::Result<LocalProxy> {
    let expected_auth = encode_b64(format!("{expected_user}:{expected_pass}").as_bytes());
    let hits = Arc::new(AtomicUsize::new(0));
    let hits_bg = hits.clone();
    let (ready_tx, ready_rx) = std::sync::mpsc::sync_channel::<anyhow::Result<u16>>(1);
    let (stop_tx, mut stop_rx) = oneshot::channel::<()>();

    let thread = std::thread::Builder::new()
        .name("selftest-http-proxy".into())
        .spawn(move || {
            let rt = match tokio::runtime::Builder::new_current_thread().enable_all().build() {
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
                            let Ok((stream, _)) = accepted else { break };
                            let auth = expected_auth.clone();
                            let hits = hits_bg.clone();
                            tokio::spawn(async move {
                                let _ = handle_http(stream, &auth, &hits).await;
                            });
                        }
                    }
                }
            });
        })?;

    let port = ready_rx.recv()??;
    Ok(LocalProxy { port, hits, stop: Some(stop_tx), thread: Some(thread) })
}

async fn handle_http(
    mut client: TcpStream,
    expected_b64: &str,
    hits: &AtomicUsize,
) -> anyhow::Result<()> {
    let mut raw = Vec::new();
    let mut b = [0u8; 1];
    while !raw.ends_with(b"\r\n\r\n") && raw.len() < 8192 {
        client.read_exact(&mut b).await?;
        raw.push(b[0]);
    }
    let text = String::from_utf8_lossy(&raw);
    let mut lines = text.split("\r\n");
    let first = lines.next().unwrap_or("");
    let mut parts = first.split_whitespace();
    let method = parts.next().unwrap_or("");
    let target = parts.next().unwrap_or("");
    anyhow::ensure!(method.eq_ignore_ascii_case("CONNECT") && !target.is_empty());

    let expected_hdr = format!("Basic {expected_b64}");
    let authed = lines.any(|line| {
        line.split_once(':').is_some_and(|(k, v)| {
            k.trim().eq_ignore_ascii_case("proxy-authorization") && v.trim() == expected_hdr
        })
    });
    if !authed {
        let _ = client
            .write_all(b"HTTP/1.1 407 Proxy Authentication Required\r\nContent-Length: 0\r\n\r\n")
            .await;
        return Ok(());
    }

    let mut upstream = match TcpStream::connect(target).await {
        Ok(s) => s,
        Err(_) => {
            let _ = client.write_all(b"HTTP/1.1 502 Bad Gateway\r\nContent-Length: 0\r\n\r\n").await;
            return Ok(());
        }
    };
    client.write_all(b"HTTP/1.1 200 Connection Established\r\n\r\n").await?;
    hits.fetch_add(1, Ordering::SeqCst);
    let _ = copy_bidirectional(&mut client, &mut upstream).await;
    Ok(())
}

fn encode_b64(input: &[u8]) -> String {
    const TABLE: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(input.len().div_ceil(3) * 4);
    for chunk in input.chunks(3) {
        let b0 = chunk[0] as u32;
        let b1 = *chunk.get(1).unwrap_or(&0) as u32;
        let b2 = *chunk.get(2).unwrap_or(&0) as u32;
        let n = (b0 << 16) | (b1 << 8) | b2;
        out.push(TABLE[((n >> 18) & 0x3F) as usize] as char);
        out.push(TABLE[((n >> 12) & 0x3F) as usize] as char);
        out.push(if chunk.len() > 1 { TABLE[((n >> 6) & 0x3F) as usize] as char } else { '=' });
        out.push(if chunk.len() > 2 { TABLE[(n & 0x3F) as usize] as char } else { '=' });
    }
    out
}

pub async fn check(app: &App_, cx: &mut Cx, host: &Host, password: &str) -> anyhow::Result<()> {
    sftp_only(app, cx, host, password).await?;
    proxy_connections(app, cx, host, password).await
}

async fn wait_files_settled(app: &App_, cx: &mut Cx, id: usize) -> anyhow::Result<()> {
    let files = app.update(cx, |app, _| app.session(id).unwrap().files.clone().unwrap())?;
    wait(cx, "SFTP 远端目录列完", 20, |cx| {
        files.read_with(cx, |files, _| {
            files.panes.iter().all(|pane| pane.is_settled()).then_some(())
        })
    })
    .await?;
    let trouble = files.read_with(cx, |files, _| files.pane(Side::Remote).trouble.clone());
    anyhow::ensure!(trouble.is_none(), "SFTP 远端目录报错：{trouble:?}");
    Ok(())
}

async fn sftp_only(app: &App_, cx: &mut Cx, host: &Host, password: &str) -> anyhow::Result<()> {
    // 1. 新建连接选“SFTP 连接”，先点测试连接验证 SFTP 子系统可用，再仅保存。
    fill_form(app, cx, host.port, password)?;
    app.update(cx, |app, cx| {
        app.edit_form(cx, |form| {
            form.protocol = Protocol::Sftp;
            form.remember = false;
        });
    })?;
    let name_input = app.update(cx, |app, _| match &app.dialog {
        Some(Dialog::Form(f)) => f.name.clone(),
        _ => unreachable!(),
    })?;
    set(cx, &name_input, "SFTP 验收机")?;
    let tested = form_test(app, cx).await?;
    anyhow::ensure!(tested.is_ok(), "SFTP 测试连接失败：{tested:?}");

    app.update_in(cx, |app, window, cx| app.submit_form(false, window, cx))?;
    anyhow::ensure!(app.update(cx, |app, _| app.dialog.is_none())?, "保存 SFTP 主机后弹窗没关");

    let reloaded = HostStore::open(&store::data_dir())?;
    let saved = reloaded
        .hosts()
        .iter()
        .find(|h| h.name == "SFTP 验收机")
        .cloned()
        .ok_or_else(|| anyhow::anyhow!("SFTP 主机没存进文件"))?;
    anyhow::ensure!(saved.protocol == Protocol::Sftp, "保存后的协议不是 SFTP");

    // 2. 连上后直接落到文件管理，终端和监控禁切，不启动监控，状态栏带 SFTP 标识，远端目录能列出。
    let sid = connect(app, cx, &saved, password)?;
    connected(app, cx, sid).await?;
    app.update_in(cx, |app, window, cx| {
        let s = app.session(sid).unwrap();
        anyhow::ensure!(s.is_sftp(), "会话不是 SFTP 类型");
        anyhow::ensure!(s.tab == Tab::Files, "SFTP 会话应该默认打开文件管理");
        anyhow::ensure!(s.monitor.is_none(), "SFTP 会话不该创建监控任务");
        anyhow::ensure!(s.subtitle().starts_with("SFTP · "), "状态栏没标 SFTP：{}", s.subtitle());
        app.switch(sid, Tab::Terminal, window, cx);
        app.switch(sid, Tab::Monitor, window, cx);
        anyhow::ensure!(app.session(sid).unwrap().tab == Tab::Files, "SFTP 不该切到终端或监控");
        anyhow::Ok(())
    })??;
    wait_files_settled(app, cx, sid).await?;

    close(app, cx, sid)?;
    app.update(cx, |app, _| app.hosts.remove(saved.id))??;
    pass("sftp-connect", "SFTP 独立连接测试、落盘、直达文件管理、禁切终端/监控与远端列目录都对");
    Ok(())
}

async fn wait_proxy_modal_closed(app: &App_, cx: &mut Cx) -> anyhow::Result<()> {
    wait(cx, "代理子弹窗保存/删除完成", 15, |cx| {
        app.update(cx, |app, _| match &app.dialog {
            Some(Dialog::Form(f)) if f.proxy_modal.is_none() => Some(Ok(())),
            Some(Dialog::Form(f)) => match &f.proxy_modal {
                Some(ProxyModal::Edit(pf)) if pf.error.is_some() => {
                    Some(Err(anyhow::anyhow!("保存代理报错：{:?}", pf.error)))
                }
                _ => None,
            },
            _ => Some(Err(anyhow::anyhow!("保存代理后外层表单被意外关掉了"))),
        })
        .ok()?
    })
    .await?
}

async fn proxy_connections(
    app: &App_,
    cx: &mut Cx,
    host: &Host,
    password: &str,
) -> anyhow::Result<()> {
    let socks_pw = "selftest-socks5-pw-9182";
    let http_pw = "selftest-http-pw-7364";
    let socks = spawn_socks5_relay("puser", socks_pw)?;
    let http = spawn_http_relay("huser", http_pw)?;

    // 1. 在新建连接表单上叠开“添加代理”子弹窗，新增带密码的 SOCKS5 代理。
    fill_form(app, cx, host.port, password)?;
    app.update_in(cx, |app, window, cx| {
        app.edit_form(cx, |form| form.remember = false);
        app.open_proxy_form(None, window, cx);
    })?;
    let inputs = app.update(cx, |app, _| match &app.dialog {
        Some(Dialog::Form(f)) => match &f.proxy_modal {
            Some(ProxyModal::Edit(pf)) => [
                pf.name.clone(),
                pf.addr.clone(),
                pf.port.clone(),
                pf.user.clone(),
                pf.password.clone(),
            ],
            _ => unreachable!(),
        },
        _ => unreachable!(),
    })?;
    let socks_port = socks.port.to_string();
    for (input, val) in inputs.iter().zip(["验收SOCKS5", "127.0.0.1", &socks_port, "puser", socks_pw])
    {
        set(cx, input, val)?;
    }
    app.update_in(cx, |app, window, cx| app.submit_proxy_form(window, cx))?;
    wait_proxy_modal_closed(app, cx).await?;

    let socks_proxy = app.update(cx, |app, cx| {
        let Some(Dialog::Form(f)) = &app.dialog else {
            anyhow::bail!("保存代理后不该把主机表单一起关掉");
        };
        anyhow::ensure!(f.proxy_modal.is_none(), "代理子弹窗没关");
        let pid = f.selected_proxy_id(cx).ok_or_else(|| anyhow::anyhow!("新建代理后没自动选中"))?;
        let p = app.hosts.proxy(pid).cloned().ok_or_else(|| anyhow::anyhow!("代理没存进库"))?;
        anyhow::ensure!(p.kind == ProxyKind::Socks5 && p.has_password, "代理属性不对：{p:?}");
        anyhow::Ok(p)
    })??;
    let socks_slot = Slot::of_proxy(&socks_proxy);
    // 弹窗关闭时钥匙串必须已经写完，不能存在异步竞态。
    anyhow::ensure!(
        stored(cx, &socks_slot).await?.as_deref() == Some(socks_pw),
        "保存代理关窗时钥匙串里还没写好密码"
    );
    no_secret_on_disk(socks_pw)?;

    // 验证修改端口但不重输密码时不会静默抹掉旧密码，而是明确拦截报错。
    app.update_in(cx, |app, window, cx| app.open_proxy_form(Some(socks_proxy.clone()), window, cx))?;
    let port_input = app.update(cx, |app, _| match &app.dialog {
        Some(Dialog::Form(f)) => match &f.proxy_modal {
            Some(ProxyModal::Edit(pf)) => pf.port.clone(),
            _ => unreachable!(),
        },
        _ => unreachable!(),
    })?;
    set(cx, &port_input, &(socks.port.saturating_add(1)).to_string())?;
    app.update_in(cx, |app, window, cx| app.submit_proxy_form(window, cx))?;
    anyhow::ensure!(
        app.update(cx, |app, _| matches!(
            &app.dialog,
            Some(Dialog::Form(f)) if matches!(&f.proxy_modal, Some(ProxyModal::Edit(pf)) if pf.error.is_some())
        ))?,
        "修改端口且留空密码应明确提示重输密码，不能静默删密码"
    );
    app.update_in(cx, |app, window, cx| app.close_proxy_modal(window, cx))?;
    anyhow::ensure!(
        stored(cx, &socks_slot).await?.as_deref() == Some(socks_pw),
        "取消改端口后原代理密码不应该被删"
    );

    // 保存 SSH 主机（绑定 SOCKS5 代理）并通过 SOCKS5 真实连接 + 执行命令。
    let host_name = app.update(cx, |app, _| match &app.dialog {
        Some(Dialog::Form(f)) => f.name.clone(),
        _ => unreachable!(),
    })?;
    set(cx, &host_name, "代理SSH验收机")?;
    app.update_in(cx, |app, window, cx| app.submit_form(false, window, cx))?;
    let ssh_via_socks = app
        .update(cx, |app, _| {
            app.hosts.hosts().iter().find(|h| h.name == "代理SSH验收机").cloned()
        })?
        .ok_or_else(|| anyhow::anyhow!("没找到保存的代理 SSH 主机"))?;
    anyhow::ensure!(ssh_via_socks.proxy_id == Some(socks_proxy.id));

    let sid = connect(app, cx, &ssh_via_socks, password)?;
    connected(app, cx, sid).await?;
    anyhow::ensure!(socks.hits.load(Ordering::SeqCst) >= 1, "SSH 流量没经过 SOCKS5 代理");
    let view = app.update(cx, |app, _| app.session(sid).unwrap().view.clone())?;
    let shared = view.read_with(cx, |view, _| view.shared().clone());
    pause(cx, 400).await;
    type_line(cx, "echo proxy-socks5-$((20+22))")?;
    wait(cx, "经 SOCKS5 执行命令输出", 12, |_| (count(&shared, "proxy-socks5-42") > 0).then_some(()))
        .await?;
    close(app, cx, sid)?;

    // 2. 新增带 Basic 认证的 HTTP CONNECT 代理，测试 SFTP 测试连接 + SFTP 真实经代理连接。
    fill_form(app, cx, host.port, password)?;
    app.update_in(cx, |app, window, cx| {
        app.edit_form(cx, |form| {
            form.protocol = Protocol::Sftp;
            form.remember = false;
        });
        app.open_proxy_form(None, window, cx);
    })?;
    let http_port = http.port.to_string();
    let inputs = app.update_in(cx, |app, window, cx| {
        let kind_choice = AppView::choice(vec!["SOCKS5".into(), "HTTP".into()], 1, window, cx);
        app.edit_form(cx, |f| {
            if let Some(ProxyModal::Edit(pf)) = &mut f.proxy_modal {
                pf.kind = kind_choice;
            }
        });
        match &app.dialog {
            Some(Dialog::Form(f)) => match &f.proxy_modal {
                Some(ProxyModal::Edit(pf)) => [
                    pf.name.clone(),
                    pf.addr.clone(),
                    pf.port.clone(),
                    pf.user.clone(),
                    pf.password.clone(),
                ],
                _ => unreachable!(),
            },
            _ => unreachable!(),
        }
    })?;
    for (input, val) in inputs.iter().zip(["验收HTTP", "127.0.0.1", &http_port, "huser", http_pw]) {
        set(cx, input, val)?;
    }
    app.update_in(cx, |app, window, cx| app.submit_proxy_form(window, cx))?;
    wait_proxy_modal_closed(app, cx).await?;
    let http_proxy = app.update(cx, |app, cx| {
        let Some(Dialog::Form(f)) = &app.dialog else { unreachable!() };
        let pid = f.selected_proxy_id(cx).unwrap();
        app.hosts.proxy(pid).cloned().unwrap()
    })?;
    anyhow::ensure!(http_proxy.kind == ProxyKind::Http && http_proxy.has_password);
    let http_slot = Slot::of_proxy(&http_proxy);
    anyhow::ensure!(
        stored(cx, &http_slot).await?.as_deref() == Some(http_pw),
        "保存 HTTP 代理关窗时钥匙串里还没写好密码"
    );
    no_secret_on_disk(http_pw)?;

    let tested = form_test(app, cx).await?;
    anyhow::ensure!(tested.is_ok(), "经 HTTP 代理测试 SFTP 连接失败：{tested:?}");
    anyhow::ensure!(http.hits.load(Ordering::SeqCst) >= 1, "测试连接没经过 HTTP 代理");

    app.update_in(cx, |app, window, cx| app.close_dialog(window, cx))?;
    let sftp_via_http = Host {
        id: 0,
        name: "代理SFTP验收机".into(),
        protocol: Protocol::Sftp,
        proxy_id: Some(http_proxy.id),
        remember: false,
        ..host.clone()
    };
    let sftp_via_http = app.update(cx, |app, _| app.hosts.put(sftp_via_http))??;
    let sid2 = connect(app, cx, &sftp_via_http, password)?;
    connected(app, cx, sid2).await?;
    wait_files_settled(app, cx, sid2).await?;
    anyhow::ensure!(http.hits.load(Ordering::SeqCst) >= 2, "SFTP 流量没经过 HTTP 代理");
    close(app, cx, sid2)?;

    // 3. 把 HTTP 代理改成错误密码，验证清晰报出 Failure::ProxyAuth。
    app.update_in(cx, |app, window, cx| {
        app.open_form(Some(sftp_via_http.clone()), window, cx);
        app.open_proxy_form(Some(http_proxy.clone()), window, cx);
    })?;
    let pw_input = app.update(cx, |app, _| match &app.dialog {
        Some(Dialog::Form(f)) => match &f.proxy_modal {
            Some(ProxyModal::Edit(pf)) => pf.password.clone(),
            _ => unreachable!(),
        },
        _ => unreachable!(),
    })?;
    set(cx, &pw_input, "wrong-http-pw")?;
    app.update_in(cx, |app, window, cx| app.submit_proxy_form(window, cx))?;
    wait_proxy_modal_closed(app, cx).await?;
    anyhow::ensure!(
        stored(cx, &http_slot).await?.as_deref() == Some("wrong-http-pw"),
        "改完代理密码关窗时钥匙串里还没更新"
    );
    app.update_in(cx, |app, window, cx| app.close_dialog(window, cx))?;

    let bad_id = connect(app, cx, &sftp_via_http, password)?;
    let why = wait(cx, "代理认证失败", 15, |cx| failure(app, cx, bad_id)).await?;
    anyhow::ensure!(
        matches!(why, Failure::ProxyAuth),
        "错代理密码应该报 ProxyAuth，实际是：{why:?}"
    );
    close(app, cx, bad_id)?;

    // 4. 删除代理：Esc 先只关确认框不关外层表单；确认删除后解绑主机引用并清掉钥匙串密码。
    app.update_in(cx, |app, window, cx| {
        app.open_form(Some(ssh_via_socks.clone()), window, cx);
        app.ask_delete_proxy(socks_proxy.id, window, cx);
    })?;
    anyhow::ensure!(
        app.update(cx, |app, _| matches!(
            &app.dialog,
            Some(Dialog::Form(f)) if matches!(&f.proxy_modal, Some(ProxyModal::Delete(c)) if c.used_by == 1)
        ))?,
        "删除代理确认框应显示有 1 台主机在用"
    );
    press(cx, "escape")?;
    anyhow::ensure!(
        app.update(cx, |app, _| matches!(&app.dialog, Some(Dialog::Form(f)) if f.proxy_modal.is_none()))?,
        "按 Esc 应该只关掉代理确认框，保留外层表单"
    );
    app.update_in(cx, |app, window, cx| {
        app.ask_delete_proxy(socks_proxy.id, window, cx);
        app.confirm_delete_proxy(window, cx);
    })?;
    wait_proxy_modal_closed(app, cx).await?;
    anyhow::ensure!(
        stored(cx, &socks_slot).await?.is_none(),
        "删除 SOCKS5 代理关窗时钥匙串里还留着密码"
    );
    app.update(cx, |app, _| {
        anyhow::ensure!(app.hosts.proxy(socks_proxy.id).is_none(), "SOCKS5 代理没删掉");
        anyhow::ensure!(
            app.hosts.get(ssh_via_socks.id).unwrap().proxy_id.is_none(),
            "删掉代理后主机引用没清空"
        );
        anyhow::Ok(())
    })??;

    // 顺手把 HTTP 代理和两台临时主机也清干净。
    app.update_in(cx, |app, window, cx| {
        app.ask_delete_proxy(http_proxy.id, window, cx);
        app.confirm_delete_proxy(window, cx);
    })?;
    wait_proxy_modal_closed(app, cx).await?;
    anyhow::ensure!(
        stored(cx, &http_slot).await?.is_none(),
        "删除 HTTP 代理关窗时钥匙串里还留着密码"
    );
    app.update_in(cx, |app, window, cx| {
        app.close_dialog(window, cx);
        app.hosts.remove(ssh_via_socks.id)?;
        app.hosts.remove(sftp_via_http.id)
    })??;

    pass(
        "proxy-socks5-http",
        "SOCKS5/HTTP 代理连接 SSH 与 SFTP、错密码报错、密码仅存钥匙串、删代理解绑和清钥匙串全过",
    );
    Ok(())
}

/// 停在第二版第二批的指定画面给人看图。
pub async fn pose(app: &App_, cx: &mut Cx, hold: &str, host: &Host, password: &str) -> anyhow::Result<()> {
    let seed = |cx: &mut Cx| -> anyhow::Result<Proxy> {
        app.update(cx, |app, _| {
            let proxy = app.hosts.put_proxy(Proxy {
                id: 0,
                name: "办公网络".into(),
                kind: ProxyKind::Socks5,
                addr: "127.0.0.1".into(),
                port: 1080,
                user: "ops".into(),
                has_password: false,
            })?;
            app.hosts.put(Host {
                id: 0,
                name: "生产 Web".into(),
                addr: "web.example.com".into(),
                port: 22,
                user: "deploy".into(),
                group: "生产环境".into(),
                protocol: Protocol::Ssh,
                proxy_id: Some(proxy.id),
                last: None,
                ..host.clone()
            })?;
            app.hosts.put(Host {
                id: 0,
                name: "静态资源库".into(),
                addr: "static.example.com".into(),
                port: 22,
                user: "sftp-user".into(),
                group: "生产环境".into(),
                protocol: Protocol::Sftp,
                proxy_id: Some(proxy.id),
                last: None,
                ..host.clone()
            })?;
            app.hosts.put(Host {
                id: 0,
                name: "备份文件柜".into(),
                addr: "192.0.2.50".into(),
                port: 2222,
                user: "backup".into(),
                group: DEFAULT_GROUP.into(),
                protocol: Protocol::Sftp,
                proxy_id: None,
                last: None,
                ..host.clone()
            })?;
            anyhow::Ok(proxy)
        })?
    };

    match hold {
        "v2-batch2-home" => {
            let _ = seed(cx)?;
            app.update_in(cx, |app, window, cx| {
                app.fold("生产环境", cx);
                app.filter(Filter::All, window, cx);
            })?;
        }
        "v2-sftp-form" | "v2-proxy-modal" => {
            let proxy = seed(cx)?;
            app.update_in(cx, |app, window, cx| {
                app.filter(Filter::All, window, cx);
                let sample = Host {
                    id: 0,
                    name: "静态资源库".into(),
                    addr: "static.example.com".into(),
                    port: 22,
                    user: "sftp-user".into(),
                    group: "生产环境".into(),
                    protocol: Protocol::Sftp,
                    proxy_id: Some(proxy.id),
                    auth: Auth::Password,
                    serial: None,
                    rdp: None,
                    ssh: None,
                    remember: true,
                    last: None,
                };
                app.open_form(Some(sample), window, cx);
                app.edit_form(cx, |form| {
                    form.advanced = true;
                    form.scroll.scroll_to_bottom();
                });
            })?;
            pause(cx, 120).await;
            if hold == "v2-proxy-modal" {
                app.update_in(cx, |app, window, cx| app.open_proxy_form(None, window, cx))?;
                let inputs = app.update(cx, |app, _| match &app.dialog {
                    Some(Dialog::Form(f)) => match &f.proxy_modal {
                        Some(ProxyModal::Edit(pf)) => [
                            pf.name.clone(),
                            pf.addr.clone(),
                            pf.port.clone(),
                            pf.user.clone(),
                        ],
                        _ => unreachable!(),
                    },
                    _ => unreachable!(),
                })?;
                for (input, val) in inputs.iter().zip(["公司出口代理", "10.0.0.5", "1080", "ops"]) {
                    set(cx, input, val)?;
                }
            }
        }
        "v2-sftp-session" => {
            let sample_dir = store::data_dir().join("sample-local");
            std::fs::create_dir_all(sample_dir.join("dist"))?;
            std::fs::write(sample_dir.join("README.md"), "# 静态资源发布包\n")?;
            std::fs::write(sample_dir.join("deploy.sh"), "#!/bin/sh\necho deploy\n")?;
            let sftp_host = Host {
                id: 0,
                name: "静态资源库".into(),
                protocol: Protocol::Sftp,
                proxy_id: None,
                remember: false,
                ..host.clone()
            };
            let sftp_host = app.update(cx, |app, _| app.hosts.put(sftp_host))??;
            let sid = connect(app, cx, &sftp_host, password)?;
            connected(app, cx, sid).await?;
            let files = app.update(cx, |app, _| app.session(sid).unwrap().files.clone().unwrap())?;
            files.update_in(cx, |files, window, cx| {
                files.go(Side::Local, crate::files::Place::Local(sample_dir), window, cx);
            })?;
            wait_files_settled(app, cx, sid).await?;
        }
        _ => {}
    }
    Ok(())
}
