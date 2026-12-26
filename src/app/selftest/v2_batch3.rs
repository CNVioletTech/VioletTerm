//! 第二版第三批自动验收：内置真端口转发（本地 -L、远程 -R、动态 SOCKS5 -D、复制命令、后台连接与退出先问）。

use super::*;
use crate::{
    app::forward::{ForwardManager, ForwardModal, ForwardState},
    store::{ForwardKind, ForwardRule, HostStore},
};
use std::net::TcpListener as StdTcpListener;
use tokio::{
    io::{AsyncReadExt as _, AsyncWriteExt as _},
    net::{TcpListener, TcpStream},
    sync::oneshot,
};

fn free_local_port() -> anyhow::Result<u16> {
    let listener = StdTcpListener::bind("127.0.0.1:0")?;
    Ok(listener.local_addr()?.port())
}

struct EchoServer {
    port: u16,
    stop: Option<oneshot::Sender<()>>,
    thread: Option<std::thread::JoinHandle<()>>,
}

impl Drop for EchoServer {
    fn drop(&mut self) {
        if let Some(tx) = self.stop.take() {
            let _ = tx.send(());
        }
        if let Some(handle) = self.thread.take() {
            let _ = handle.join();
        }
    }
}

fn spawn_local_echo() -> anyhow::Result<EchoServer> {
    let (ready_tx, ready_rx) = std::sync::mpsc::sync_channel::<anyhow::Result<u16>>(1);
    let (stop_tx, mut stop_rx) = oneshot::channel::<()>();
    let thread = std::thread::Builder::new()
        .name("selftest-r-echo".into())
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
                            let Ok((mut s, _)) = accepted else { break };
                            tokio::spawn(async move {
                                let mut buf = [0u8; 256];
                                if let Ok(n) = s.read(&mut buf).await
                                    && n > 0
                                {
                                    let mut out = b"REMOTE-OK:".to_vec();
                                    out.extend_from_slice(&buf[..n]);
                                    let _ = s.write_all(&out).await;
                                    let _ = s.shutdown().await;
                                }
                            });
                        }
                    }
                }
            });
        })?;
    let port = ready_rx.recv()??;
    Ok(EchoServer { port, stop: Some(stop_tx), thread: Some(thread) })
}

async fn wait_forward_started(app: &App_, cx: &mut Cx, rule_id: u64) -> anyhow::Result<()> {
    wait(cx, "端口转发启动完成", 20, |cx| {
        app.update(cx, |app, _| match app.forwards.get(&rule_id) {
            Some(ForwardState::Running { started: true, .. }) => Some(Ok(())),
            Some(ForwardState::Failed(why)) => Some(Err(anyhow::anyhow!("转发启动失败：{why}"))),
            _ => None,
        })
        .ok()?
    })
    .await?
}

async fn wait_forward_failed(app: &App_, cx: &mut Cx, rule_id: u64) -> anyhow::Result<String> {
    wait(cx, "端口转发报错", 15, |cx| {
        app.update(cx, |app, _| match app.forwards.get(&rule_id) {
            Some(ForwardState::Failed(why)) => Some(why.to_string()),
            _ => None,
        })
        .ok()?
    })
    .await
}

async fn read_ssh_banner_direct(port: u16) -> anyhow::Result<String> {
    let mut s = TcpStream::connect(("127.0.0.1", port)).await?;
    let mut buf = [0u8; 64];
    let n = tokio::time::timeout(Duration::from_secs(8), s.read(&mut buf)).await??;
    Ok(String::from_utf8_lossy(&buf[..n]).to_string())
}

async fn read_ssh_banner_via_socks5(socks_port: u16, target_host: &str, target_port: u16) -> anyhow::Result<String> {
    let mut s = TcpStream::connect(("127.0.0.1", socks_port)).await?;
    s.write_all(&[0x05, 0x01, 0x00]).await?;
    let mut g = [0u8; 2];
    s.read_exact(&mut g).await?;
    anyhow::ensure!(g == [0x05, 0x00], "SOCKS5 认证协商不对：{g:?}");

    let mut req = vec![0x05, 0x01, 0x00];
    if let Ok(ip) = target_host.parse::<std::net::Ipv4Addr>() {
        req.push(0x01);
        req.extend_from_slice(&ip.octets());
    } else {
        req.push(0x03);
        req.push(target_host.len() as u8);
        req.extend_from_slice(target_host.as_bytes());
    }
    req.extend_from_slice(&target_port.to_be_bytes());
    s.write_all(&req).await?;

    let mut rep = [0u8; 10];
    s.read_exact(&mut rep).await?;
    anyhow::ensure!(rep[0] == 0x05 && rep[1] == 0x00, "SOCKS5 CONNECT 被拒：{rep:?}");

    let mut buf = [0u8; 64];
    let n = tokio::time::timeout(Duration::from_secs(8), s.read(&mut buf)).await??;
    Ok(String::from_utf8_lossy(&buf[..n]).to_string())
}

pub async fn check(
    app: &App_,
    cx: &mut Cx,
    id: usize,
    host: &Host,
    password: &str,
) -> anyhow::Result<()> {
    forward_local_and_conflict(app, cx, host).await?;
    forward_dynamic_socks5(app, cx, host).await?;
    forward_remote_and_quit(app, cx, id, host, password).await
}

async fn forward_local_and_conflict(app: &App_, cx: &mut Cx, host: &Host) -> anyhow::Result<()> {
    let local_port = free_local_port()?;

    // 1. 打开端口转发弹窗 -> 打开新建规则子弹窗 -> 填本地转发 -L -> 保存并启动。
    app.update_in(cx, |app, window, cx| {
        app.open_forwards(Some(host.id), window, cx);
        app.open_forward_form(None, window, cx);
    })?;
    let inputs = app.update(cx, |app, _| match &app.dialog {
        Some(Dialog::Forwards(ForwardManager { modal: Some(ForwardModal::Edit(ff)), .. })) => [
            ff.name.clone(),
            ff.bind_addr.clone(),
            ff.bind_port.clone(),
            ff.target_addr.clone(),
            ff.target_port.clone(),
        ],
        _ => unreachable!(),
    })?;
    let port_str = local_port.to_string();
    for (input, val) in inputs.iter().zip(["验收本地转发", "127.0.0.1", &port_str, "127.0.0.1", "22"]) {
        set(cx, input, val)?;
    }
    app.update_in(cx, |app, window, cx| app.submit_forward_form(true, window, cx))?;

    let rule = app.update(cx, |app, _| {
        anyhow::ensure!(
            matches!(&app.dialog, Some(Dialog::Forwards(mgr)) if mgr.modal.is_none()),
            "保存转发规则后子弹窗没关"
        );
        app.hosts
            .forwards()
            .iter()
            .find(|r| r.name == "验收本地转发")
            .cloned()
            .ok_or_else(|| anyhow::anyhow!("转发规则没存下来"))
    })??;
    wait_forward_started(app, cx, rule.id).await?;

    // 验证落盘持久化。
    let reopened = HostStore::open(&store::data_dir())?;
    anyhow::ensure!(reopened.forward(rule.id) == Some(&rule), "转发规则重开后对不上");

    // 2. 通过本地转发端口真实读到容器里 sshd 的 SSH-2.0 横幅。
    let banner = cx
        .background_executor()
        .spawn(async move {
            let rt = tokio::runtime::Builder::new_current_thread().enable_all().build()?;
            rt.block_on(read_ssh_banner_direct(local_port))
        })
        .await?;
    anyhow::ensure!(banner.starts_with("SSH-2.0-"), "经本地转发没收到 SSH 横幅：{banner:?}");

    // 3. 验证复制等效 ssh 命令到剪贴板。
    let expected_spec = format!("-L 127.0.0.1:{local_port}:127.0.0.1:22");
    app.update_in(cx, |app, window, cx| app.copy_forward_command(&rule, window, cx))?;
    let copied = cx.update(|_, cx| cx.read_from_clipboard().and_then(|c| c.text()))?;
    anyhow::ensure!(
        copied.as_deref().is_some_and(|s| s.contains(&expected_spec) && s.starts_with("ssh -N")),
        "复制的 ssh 命令不对：{copied:?}"
    );

    // 4. 停止转发后端口立即释放。
    app.update(cx, |app, cx| app.stop_forward(rule.id, cx))?;
    pause(cx, 150).await;
    anyhow::ensure!(app.update(cx, |app, _| app.active_forwards_count() == 0)?, "停止后仍有活跃转发");
    // 确认端口释放，可以立刻重新绑定。
    let occupant = StdTcpListener::bind(("127.0.0.1", local_port))?;

    // 5. 端口已被占用时启动必须给出明确报错。
    app.update_in(cx, |app, window, cx| app.start_forward(rule.id, window, cx))?;
    let err = wait_forward_failed(app, cx, rule.id).await?;
    anyhow::ensure!(err.contains("占用"), "端口冲突报错不够清楚：{err}");
    drop(occupant);

    // 清理临时规则。
    app.update_in(cx, |app, window, cx| {
        app.ask_delete_forward(rule.id, window, cx);
        app.confirm_delete_forward(window, cx);
        app.close_dialog(window, cx);
    })?;
    pass("forward-local", "本地转发 -L 真实通流、复制 ssh 命令、停止释放端口和端口冲突提示全过");
    Ok(())
}

async fn forward_dynamic_socks5(app: &App_, cx: &mut Cx, host: &Host) -> anyhow::Result<()> {
    let dyn_port = free_local_port()?;
    let rule = app.update(cx, |app, _| {
        app.hosts.put_forward(ForwardRule {
            id: 0,
            name: "验收动态代理".into(),
            host_id: host.id,
            kind: ForwardKind::Dynamic,
            bind_addr: "127.0.0.1".into(),
            bind_port: dyn_port,
            target_addr: String::new(),
            target_port: 0,
        })
    })??;

    app.update_in(cx, |app, window, cx| app.start_forward(rule.id, window, cx))?;
    wait_forward_started(app, cx, rule.id).await?;

    // 既测 IPv4，也测域名（localhost 交给服务器解析），确认真实 SOCKS5 通道打通。
    let (b1, b2) = cx
        .background_executor()
        .spawn(async move {
            let rt = tokio::runtime::Builder::new_current_thread().enable_all().build()?;
            rt.block_on(async {
                let a = read_ssh_banner_via_socks5(dyn_port, "127.0.0.1", 22).await?;
                let b = read_ssh_banner_via_socks5(dyn_port, "localhost", 22).await?;
                anyhow::Ok((a, b))
            })
        })
        .await?;
    anyhow::ensure!(b1.starts_with("SSH-2.0-") && b2.starts_with("SSH-2.0-"), "动态 SOCKS5 转发失败：{b1:?} / {b2:?}");

    app.update(cx, |app, cx| {
        app.stop_forward(rule.id, cx);
        app.hosts.remove_forward(rule.id)
    })??;
    pass("forward-dynamic", "动态代理 -D（SOCKS5 IPv4 与远端域名解析）真实通流并干净停止");
    Ok(())
}

async fn forward_remote_and_quit(
    app: &App_,
    cx: &mut Cx,
    id: usize,
    host: &Host,
    password: &str,
) -> anyhow::Result<()> {
    let echo = spawn_local_echo()?;
    // 容器内部挑一个高位端口做远程监听（与本机无关，不会撞容器外端口）。
    let remote_port = 19876u16;
    let rule = app.update(cx, |app, _| {
        app.hosts.put_forward(ForwardRule {
            id: 0,
            name: "验收远程转发".into(),
            host_id: host.id,
            kind: ForwardKind::Remote,
            bind_addr: "127.0.0.1".into(),
            bind_port: remote_port,
            target_addr: "127.0.0.1".into(),
            target_port: echo.port,
        })
    })??;

    app.update_in(cx, |app, window, cx| app.start_forward(rule.id, window, cx))?;
    wait_forward_started(app, cx, rule.id).await?;

    // 在容器端连 127.0.0.1:remote_port，发 ping-r，确认经 -R 隧道打到本机 echo 服务并收到回包。
    // 注意：全量验收中 filing::check 的断线测试会换掉最初的会话编号，这里取当前在线的 SSH 会话并切回终端页签。
    let _ = id;
    let sid = app.update(cx, |app, _| {
        app.sessions
            .iter()
            .rfind(|s| {
                s.host().is_some_and(|h| h.id == host.id && h.protocol == Protocol::Ssh)
                    && matches!(s.status, Status::Connected)
            })
            .map(|s| s.id)
    })?;
    let sid = match sid {
        Some(s) => s,
        None => {
            let s = connect(app, cx, host, password)?;
            connected(app, cx, s).await?;
            s
        }
    };
    let view = app.update(cx, |app, _| app.session(sid).unwrap().view.clone())?;
    let shared = view.read_with(cx, |view, _| view.shared().clone());
    app.update_in(cx, |app, window, cx| app.switch(sid, Tab::Terminal, window, cx))?;
    pause(cx, 250).await;
    type_line(
        cx,
        &format!(
            "bash -c 'exec 3<>/dev/tcp/127.0.0.1/{remote_port}; printf \"ping-r\" >&3; cat <&3; echo'"
        ),
    )?;
    wait(cx, "远程转发 -R 收到本机回包", 15, |_| {
        (count(&shared, "REMOTE-OK:ping-r") > 0).then_some(())
    })
    .await?;

    // 验证有活跃转发时关窗口/退出会被拦下，取消后转发继续保持运行。
    let allowed = app.update_in(cx, |app, window, cx| app.may_close_window(window, cx))?;
    anyhow::ensure!(!allowed, "还有活跃端口转发时不该直接关窗口");
    anyhow::ensure!(
        app.update(cx, |app, _| app.quitting == Some(false))?,
        "退出确认弹窗没有弹出来"
    );
    app.update_in(cx, |app, window, cx| app.close_quit_dialog(window, cx))?;
    anyhow::ensure!(
        app.update(cx, |app, _| app.quitting.is_none() && app.active_forwards_count() == 1)?,
        "取消退出后转发不该被停掉"
    );

    // 停掉远程转发并清理规则。
    app.update(cx, |app, cx| {
        app.stop_forward(rule.id, cx);
        app.hosts.remove_forward(rule.id)
    })??;
    drop(echo);

    // 验证：没有打开终端会话时，后台自动建立 SSH 隧道启动本地转发也能跑通。
    let bg_host = app.update(cx, |app, _| {
        app.hosts.put(Host {
            id: 0,
            name: "后台隧道测试机".into(),
            remember: true,
            ..host.clone()
        })
    })??;
    let slot = Slot::of(&bg_host);
    {
        let (slot, pw) = (slot.clone(), password.to_string());
        cx.background_executor().spawn(async move { slot.write(&pw) }).await?;
    }
    let bg_port = free_local_port()?;
    let bg_rule = app.update(cx, |app, _| {
        app.hosts.put_forward(ForwardRule {
            id: 0,
            name: "后台自动隧道".into(),
            host_id: bg_host.id,
            kind: ForwardKind::Local,
            bind_addr: "127.0.0.1".into(),
            bind_port: bg_port,
            target_addr: "127.0.0.1".into(),
            target_port: 22,
        })
    })??;
    app.update_in(cx, |app, window, cx| app.start_forward(bg_rule.id, window, cx))?;
    wait_forward_started(app, cx, bg_rule.id).await?;
    let banner = cx
        .background_executor()
        .spawn(async move {
            let rt = tokio::runtime::Builder::new_current_thread().enable_all().build()?;
            rt.block_on(read_ssh_banner_direct(bg_port))
        })
        .await?;
    anyhow::ensure!(banner.starts_with("SSH-2.0-"), "后台无终端自动拉起的隧道不通：{banner:?}");
    app.update(cx, |app, cx| {
        app.stop_forward(bg_rule.id, cx);
        app.hosts.remove(bg_host.id)
    })??;
    erase(cx, &slot).await?;

    pass(
        "forward-remote-bg-quit",
        "远程转发 -R 双向通流、无终端后台自动拉隧道、退出拦截保护全过",
    );
    Ok(())
}

/// 停在第二版第三批的指定画面给人截图看。
pub async fn pose(app: &App_, cx: &mut Cx, hold: &str, host: &Host) -> anyhow::Result<()> {
    let p_local = free_local_port()?;
    let p_dyn = free_local_port()?;
    let p_busy = free_local_port()?;
    // 故意占着一个端口让“启动失败”状态真实画出来（挂在后台线程里保活）。
    let _busy_guard = StdTcpListener::bind(("127.0.0.1", p_busy))?;

    let (r_local, r_dyn, r_busy) = app.update(cx, |app, _| {
        let r1 = app.hosts.put_forward(ForwardRule {
            id: 0,
            name: "生产 MySQL".into(),
            host_id: host.id,
            kind: ForwardKind::Local,
            bind_addr: "127.0.0.1".into(),
            bind_port: p_local,
            target_addr: "127.0.0.1".into(),
            target_port: 22,
        })?;
        let r2 = app.hosts.put_forward(ForwardRule {
            id: 0,
            name: "内网 SOCKS5 出口".into(),
            host_id: host.id,
            kind: ForwardKind::Dynamic,
            bind_addr: "127.0.0.1".into(),
            bind_port: p_dyn,
            target_addr: String::new(),
            target_port: 0,
        })?;
        let _r3 = app.hosts.put_forward(ForwardRule {
            id: 0,
            name: "本地 Webhook 调试".into(),
            host_id: host.id,
            kind: ForwardKind::Remote,
            bind_addr: "127.0.0.1".into(),
            bind_port: 9000,
            target_addr: "127.0.0.1".into(),
            target_port: 3000,
        })?;
        let r4 = app.hosts.put_forward(ForwardRule {
            id: 0,
            name: "Redis 隧道".into(),
            host_id: host.id,
            kind: ForwardKind::Local,
            bind_addr: "127.0.0.1".into(),
            bind_port: p_busy,
            target_addr: "127.0.0.1".into(),
            target_port: 6379,
        })?;
        anyhow::Ok((r1, r2, r4))
    })??;

    app.update_in(cx, |app, window, cx| {
        app.start_forward(r_local.id, window, cx);
        app.start_forward(r_dyn.id, window, cx);
        app.start_forward(r_busy.id, window, cx);
    })?;
    wait_forward_started(app, cx, r_local.id).await?;
    wait_forward_started(app, cx, r_dyn.id).await?;
    let _ = wait_forward_failed(app, cx, r_busy.id).await?;

    match hold {
        "v2-fwd-home" => {
            app.update_in(cx, |app, window, cx| app.filter(Filter::All, window, cx))?;
        }
        "v2-fwd-list" => {
            app.update_in(cx, |app, window, cx| {
                app.filter(Filter::All, window, cx);
                app.open_forwards(Some(host.id), window, cx);
            })?;
        }
        "v2-fwd-new" => {
            app.update_in(cx, |app, window, cx| {
                app.filter(Filter::All, window, cx);
                app.open_forwards(Some(host.id), window, cx);
                app.open_forward_form(None, window, cx);
            })?;
            let inputs = app.update(cx, |app, _| match &app.dialog {
                Some(Dialog::Forwards(ForwardManager {
                    modal: Some(ForwardModal::Edit(ff)),
                    ..
                })) => [ff.name.clone(), ff.bind_port.clone(), ff.target_port.clone()],
                _ => unreachable!(),
            })?;
            for (input, val) in inputs.iter().zip(["报表库隧道", "15432", "5432"]) {
                set(cx, input, val)?;
            }
        }
        "v2-fwd-quit" => {
            app.update_in(cx, |app, window, cx| {
                app.filter(Filter::All, window, cx);
                app.request_quit(window, cx);
            })?;
        }
        _ => {}
    }
    Ok(())
}
