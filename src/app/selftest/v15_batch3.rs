//! v1.5 第 3 批（深度按需监控：升级概览 RTT/Swap/多网卡/磁盘 I/O + 进程与端口 + Docker 容器与日志/分屏终端 + NVIDIA GPU）自动验收。

use super::*;
use crate::{
    app::monitor::{Monitor, MonitorSubTab},
    i18n::{Lang, LanguagePref},
    monitor::{
        Disk, DockerAction, DockerContainer, DockerProbe, GpuApp, GpuDevice, GpuProbe, KillSignal,
        ListeningPort, Net, ProcessInfo, ProcsPortsSnapshot, Reading, Usage, validate_kill_pid,
    },
    theme::ThemeId,
};

const CID_API: &str = "a1b2c3d4e5f6a1b2c3d4e5f6a1b2c3d4e5f6a1b2c3d4e5f6a1b2c3d4e5f60001";
const CID_WORKER: &str = "a1b2c3d4e5f6a1b2c3d4e5f6a1b2c3d4e5f6a1b2c3d4e5f6a1b2c3d4e5f60002";
const CID_REDIS: &str = "a1b2c3d4e5f6a1b2c3d4e5f6a1b2c3d4e5f6a1b2c3d4e5f6a1b2c3d4e5f60003";

async fn live_ssh_session(
    app: &App_,
    cx: &mut Cx,
    id: usize,
    host: &Host,
    password: &str,
) -> anyhow::Result<usize> {
    if let Some(sid) = app.update(cx, |app, _| {
        app.session(id)
            .filter(|s| s.supports_monitor() && matches!(s.status, Status::Connected))
            .map(|s| s.id)
            .or_else(|| {
                app.sessions
                    .iter()
                    .rfind(|s| {
                        s.host().is_some_and(|h| {
                            h.protocol == crate::store::Protocol::Ssh
                                && h.port == host.port
                                && h.user == "tester"
                        }) && matches!(s.status, Status::Connected)
                    })
                    .map(|s| s.id)
            })
    })? {
        return Ok(sid);
    }
    let sid = connect(app, cx, host, password)?;
    connected(app, cx, sid).await?;
    Ok(sid)
}

fn get_monitor(app: &App_, cx: &mut Cx, id: usize) -> anyhow::Result<Entity<Monitor>> {
    app.update(cx, |app, _| app.session(id).and_then(|s| s.monitor.clone()))?
        .ok_or_else(|| anyhow::anyhow!("会话缺少 Monitor 实体"))
}

async fn run_shell_marker(
    app: &App_,
    cx: &mut Cx,
    id: usize,
    cmd: &str,
    marker: &str,
) -> anyhow::Result<()> {
    let view = app.update(cx, |app, _| app.session(id).unwrap().view.clone())?;
    let shared = view.read_with(cx, |v, _| v.shared().clone());
    app.update_in(cx, |app, window, cx| {
        app.switch(id, Tab::Terminal, window, cx);
        window.focus(&view.focus_handle(cx), cx);
    })?;
    press(cx, "ctrl-l")?;
    pause(cx, 150).await;
    view.update(cx, |v, cx| v.fill_command(cmd, cx));
    press(cx, "enter")?;
    wait(cx, marker, 12, |_| (count(&shared, marker) > 0).then_some(())).await?;
    Ok(())
}

pub async fn check(
    app: &App_,
    cx: &mut Cx,
    id: usize,
    host: &Host,
    password: &str,
) -> anyhow::Result<()> {
    let id = live_ssh_session(app, cx, id, host, password).await?;
    let mon = get_monitor(app, cx, id)?;

    // 1. 升级概览：RTT / Swap / 多网卡列表 / 磁盘 IO，且概览页不启动深层轮询。
    app.update_in(cx, |app, window, cx| app.switch(id, Tab::Monitor, window, cx))?;
    let first = wait(cx, "概览双拍读数与 RTT", 15, |cx| {
        mon.read_with(cx, |m, _| {
            let now = m.now()?;
            (now.cpu.is_some() && now.rtt_ms.is_some() && !now.nets.is_empty()).then_some(now.clone())
        })
    })
    .await?;
    anyhow::ensure!(
        !mon.read_with(cx, |m, _| m.is_deep_polling()),
        "概览页不应启动深层轮询"
    );
    pass(
        "v15b3-overview-upgrades",
        format!(
            "RTT={}ms, nets={}, swap={}/{}, disk_io={:?}",
            first.rtt_ms.unwrap_or(0),
            first.nets.len(),
            first.swap.used,
            first.swap.total,
            first.disk_io
        ),
    );

    // 2. 进程与端口反查 + SIGTERM 结束进程 + 切回终端立刻停表。
    anyhow::ensure!(validate_kill_pid(1).is_err(), "PID 1 防误杀必须拦截");
    let spawn_py = "rm -f /tmp/vt_b3_py.pid; nohup python3 -m http.server 18089 --bind 127.0.0.1 >/dev/null 2>&1 & echo $! > /tmp/vt_b3_py.pid; sleep 0.3; echo PY_UP_''OK";
    run_shell_marker(app, cx, id, spawn_py, "PY_UP_OK").await?;
    app.update_in(cx, |app, window, cx| {
        app.switch(id, Tab::Monitor, window, cx);
        mon.update(cx, |m, cx| m.set_sub_tab(MonitorSubTab::ProcessesPorts, cx));
    })?;
    anyhow::ensure!(
        mon.read_with(cx, |m, _| m.is_deep_polling()),
        "切到进程与端口页后应启动按需轮询"
    );
    let py_pid = wait(cx, "探测到 18089 端口与 python3 进程", 15, |cx| {
        mon.read_with(cx, |m, _| {
            let snap = m.procs_snapshot()?;
            let on_port = snap.ports.iter().any(|p| p.port == 18089);
            let proc_row = snap
                .processes
                .iter()
                .find(|p| p.command.contains("http.server") && p.command.contains("18089"));
            (on_port && proc_row.is_some()).then(|| proc_row.unwrap().pid)
        })
    })
    .await?;
    mon.update(cx, |m, cx| m.send_kill_for_test(py_pid, KillSignal::Term, cx));
    wait(cx, "18089 端口与 python3 已退出", 15, |cx| {
        mon.read_with(cx, |m, _| {
            let snap = m.procs_snapshot()?;
            let gone_port = !snap.ports.iter().any(|p| p.port == 18089);
            let gone_proc = !snap.processes.iter().any(|p| p.pid == py_pid);
            (gone_port && gone_proc).then_some(())
        })
    })
    .await?;
    app.update_in(cx, |app, window, cx| app.switch(id, Tab::Terminal, window, cx))?;
    anyhow::ensure!(
        !mon.read_with(cx, |m, _| m.is_deep_polling()),
        "切离监控页后必须立刻停止深层轮询"
    );
    pass(
        "v15b3-procs-ports-kill",
        format!("python3(PID {py_pid}) :18089 已识别并 SIGTERM 结束，切离即停表"),
    );

    // 2b. 监控弹窗联动 has_modal() 与 Esc/dismiss_modal()（切回监控页验证可见态）。
    app.update_in(cx, |app, window, cx| app.switch(id, Tab::Monitor, window, cx))?;
    mon.update(cx, |m, _| m.open_kill_modal_for_test(99999, "tester", "demo"));
    anyhow::ensure!(
        app.update(cx, |app, _| app.has_modal())?,
        "打开结束进程弹窗后 AppView::has_modal() 必须为 true"
    );
    let dismissed = mon.update(cx, |m, cx| m.dismiss_modal(cx));
    anyhow::ensure!(dismissed, "dismiss_modal 应关闭非 busy 弹窗");
    anyhow::ensure!(
        !app.update(cx, |app, _| app.has_modal())?,
        "关闭弹窗后 AppView::has_modal() 必须回到 false"
    );

    // 3. 缺省环境（无 Docker / 无 NVIDIA GPU）优雅空状态并自动停表。
    run_shell_marker(
        app,
        cx,
        id,
        "rm -f ~/.local/bin/docker ~/.local/bin/nvidia-smi /tmp/vt_b3_py.pid /tmp/vt_b3_c1; echo CLEAN_''OK",
        "CLEAN_OK",
    )
    .await?;
    app.update_in(cx, |app, window, cx| {
        app.switch(id, Tab::Monitor, window, cx);
        mon.update(cx, |m, cx| m.set_sub_tab(MonitorSubTab::Docker, cx));
    })?;
    wait(cx, "Docker NotInstalled", 12, |cx| {
        mon.read_with(cx, |m, _| matches!(m.docker_state(), Some(DockerProbe::NotInstalled)).then_some(()))
    })
    .await?;
    anyhow::ensure!(
        !mon.read_with(cx, |m, _| m.is_deep_polling()),
        "Docker NotInstalled 后必须自动停止轮询"
    );
    mon.update(cx, |m, cx| m.set_sub_tab(MonitorSubTab::Gpu, cx));
    wait(cx, "GPU NotAvailable", 12, |cx| {
        mon.read_with(cx, |m, _| matches!(m.gpu_state(), Some(GpuProbe::NotAvailable)).then_some(()))
    })
    .await?;
    anyhow::ensure!(
        !mon.read_with(cx, |m, _| m.is_deep_polling()),
        "GPU NotAvailable 后必须自动停止轮询"
    );
    pass("v15b3-empty-autostop", "无 docker/nvidia-smi 时空状态清晰且自动停表");

    // 4. 有状态 Mock Docker（启停、日志、独立 exec 分屏通道）+ NVIDIA 双卡。
    let install_mock = format!(
        r#"mkdir -p ~/.local/bin && printf 'running\n' > /tmp/vt_b3_c1 && cat <<'EOF' > ~/.local/bin/docker
#!/bin/sh
cmd="$1"
st=$(cat /tmp/vt_b3_c1 2>/dev/null || echo running)
if [ "$cmd" = "ps" ]; then
  if [ "$st" = "running" ]; then s1="Up 4h"; else s1="Exited (0) 2s ago"; fi
  printf "{CID_API}\tapi-gateway\texample.com/api:1.5\t%s\t%s\t0.0.0.0:8080->8080/tcp\n" "$st" "$s1"
  printf "{CID_WORKER}\tworker-queue\texample.com/worker:1.5\trunning\tUp 2d\t\n"
  printf "{CID_REDIS}\tredis-cache\tredis:7.4-alpine\texited\tExited (0) 5h ago\t\n"
  exit 0
fi
if [ "$cmd" = "stats" ]; then
  if [ "$st" = "running" ]; then
    printf "{CID_API}\t14.20%%\t256MiB / 2GiB\t12.50%%\n"
  fi
  printf "{CID_WORKER}\t38.50%%\t1.2GiB / 4GiB\t30.00%%\n"
  exit 0
fi
if [ "$cmd" = "logs" ]; then
  printf "2026-12-31 09:10:01 [INFO] api-gateway listening on :8080\n"
  printf "2026-12-31 09:10:05 [WARN] upstream latency elevated 142ms\n"
  printf "2026-12-31 09:10:08 [ERROR] upstream example.com retry exhausted\n"
  exit 0
fi
if [ "$cmd" = "stop" ]; then printf 'exited\n' > /tmp/vt_b3_c1; exit 0; fi
if [ "$cmd" = "start" ]; then printf 'running\n' > /tmp/vt_b3_c1; exit 0; fi
if [ "$cmd" = "restart" ]; then printf 'running\n' > /tmp/vt_b3_c1; exit 0; fi
if [ "$cmd" = "exec" ]; then
  printf "CONTAINER_EXEC_READY\n"
  exec /bin/sh -i
fi
exit 1
EOF
cat <<'EOF' > ~/.local/bin/nvidia-smi
#!/bin/sh
case "$1" in
  --query-gpu=*)
    printf "0, GPU-v15-001, NVIDIA RTX 5090, 62, 328.5, 575.0, 88, 18432, 32607\n"
    printf "1, GPU-v15-002, NVIDIA L40S, 74, 198.0, 350.0, 56, 20480, 46068\n"
    ;;
  --query-compute-apps=*)
    printf "GPU-v15-001, 4321, python3 train.py, 16384\n"
    printf "GPU-v15-002, 5120, vllm serve, 18432\n"
    ;;
esac
EOF
chmod 755 ~/.local/bin/docker ~/.local/bin/nvidia-smi && echo MOCK_''READY"#
    );
    run_shell_marker(app, cx, id, &install_mock, "MOCK_READY").await?;
    app.update_in(cx, |app, window, cx| {
        app.switch(id, Tab::Monitor, window, cx);
        mon.update(cx, |m, cx| {
            m.set_sub_tab(MonitorSubTab::Gpu, cx);
            m.force_refresh_for_test(cx);
        });
    })?;
    wait(cx, "探测到 2 张 NVIDIA GPU", 15, |cx| {
        mon.read_with(cx, |m, _| match m.gpu_state() {
            Some(GpuProbe::Ready(devs)) if devs.len() == 2 && devs[0].apps.len() == 1 => Some(()),
            _ => None,
        })
    })
    .await?;

    mon.update(cx, |m, cx| {
        m.set_sub_tab(MonitorSubTab::Docker, cx);
        m.force_refresh_for_test(cx);
    });
    wait(cx, "探测到 3 个 Docker 容器与日志", 15, |cx| {
        mon.read_with(cx, |m, _| {
            let ok_list = matches!(m.docker_state(), Some(DockerProbe::Ready(list)) if list.len() == 3);
            let ok_logs = m.docker_logs().iter().any(|l| l.contains("[ERROR]"));
            (ok_list && ok_logs).then_some(())
        })
    })
    .await?;

    mon.update(cx, |m, cx| {
        m.run_docker_for_test(CID_API.into(), "api-gateway".into(), DockerAction::Stop, cx);
    });
    wait(cx, "api-gateway 已停止", 15, |cx| {
        mon.read_with(cx, |m, _| match m.docker_state() {
            Some(DockerProbe::Ready(list)) => list
                .iter()
                .find(|c| c.id == CID_API && c.state == "exited")
                .map(|_| ()),
            _ => None,
        })
    })
    .await?;
    mon.update(cx, |m, cx| {
        m.run_docker_for_test(CID_API.into(), "api-gateway".into(), DockerAction::Start, cx);
    });
    wait(cx, "api-gateway 已启动", 15, |cx| {
        mon.read_with(cx, |m, _| match m.docker_state() {
            Some(DockerProbe::Ready(list)) => list
                .iter()
                .find(|c| c.id == CID_API && c.state == "running")
                .map(|_| ()),
            _ => None,
        })
    })
    .await?;

    // 点“分屏终端”打开隔离 exec 通道（不干扰原窗格 1）
    let orig_tab_id = app
        .update(cx, |app, _| app.tab_id_of_session(id))?
        .ok_or_else(|| anyhow::anyhow!("找不到原会话标签"))?;
    mon.update(cx, |m, cx| {
        m.request_open_container_shell(CID_API.into(), "api-gateway".into(), cx);
    });
    let exec_sid = wait(cx, "分屏容器 exec 窗格就绪", 12, |cx| {
        app.update(cx, |app, _| {
            let tab = app.tab(orig_tab_id)?;
            if tab.tree.leaf_count() != 2 {
                return None;
            }
            let new_sid = tab.tree.leaves().into_iter().find(|&s| s != id)?;
            let sess = app.session(new_sid)?;
            matches!(sess.status, Status::Connected).then_some(new_sid)
        })
        .ok()
        .flatten()
    })
    .await?;
    let exec_view = app.update(cx, |app, _| app.session(exec_sid).unwrap().view.clone())?;
    let exec_shared = exec_view.read_with(cx, |v, _| v.shared().clone());
    wait(cx, "容器 exec 输出 ready 标记", 10, |_| {
        (count(&exec_shared, "CONTAINER_EXEC_READY") > 0).then_some(())
    })
    .await?;
    app.update_in(cx, |app, window, cx| {
        app.focus_pane(exec_sid, window, cx);
        window.focus(&exec_view.focus_handle(cx), cx);
    })?;
    type_line(cx, "echo INDEP_''EXEC_OK")?;
    wait(cx, "容器 exec 独立命令响应", 10, |_| {
        (count(&exec_shared, "INDEP_EXEC_OK") > 0).then_some(())
    })
    .await?;
    let orig_shared = app.update(cx, |app, cx| app.session(id).unwrap().view.read(cx).shared().clone())?;
    anyhow::ensure!(
        count(&orig_shared, "INDEP_EXEC_OK") == 0,
        "容器 exec 通道不应串台到原宿主机窗格"
    );

    // 关闭容器分屏窗格并清理远端 mock
    app.update_in(cx, |app, window, cx| app.ask_close_pane(exec_sid, window, cx))?;
    pause(cx, 200).await;
    run_shell_marker(
        app,
        cx,
        id,
        "rm -f ~/.local/bin/docker ~/.local/bin/nvidia-smi /tmp/vt_b3_c1 /tmp/vt_b3_py.pid; echo TEARDOWN_''OK",
        "TEARDOWN_OK",
    )
    .await?;
    pass(
        "v15b3-docker-and-gpu",
        "双卡 GPU、3 容器日志、Stop/Start、隔离 docker exec 分屏终端均实测通过并已清理",
    );
    Ok(())
}

fn demo_overview() -> Vec<Reading> {
    let mut out = Vec::new();
    for i in 0..=100 {
        let t = 1_000_000. + i as f64 * 3.;
        let wave = ((i as f64) * 0.18).sin() as f32;
        let rx_e = (18_000_000. + wave as f64 * 6_500_000.).max(2_000_000.) as u64;
        let tx_e = (6_400_000. + wave as f64 * 2_200_000.).max(800_000.) as u64;
        let rx_s = (4_200_000. - wave as f64 * 900_000.).max(400_000.) as u64;
        let tx_s = (1_800_000. + wave as f64 * 500_000.).max(200_000.) as u64;
        out.push(Reading {
            cores: 8,
            load: ["1.24".into(), "1.08".into(), "0.96".into()],
            uptime: t,
            cpu: Some((0.36 + wave * 0.14).clamp(0.08, 0.92)),
            memory: Usage {
                used: 20_615_843_020,
                total: 34_359_738_368,
            },
            swap: Usage {
                used: 3_650_722_201,
                total: 8_589_934_592,
            },
            rtt_ms: Some(14),
            net: Some(Net {
                name: "eth0".into(),
                speed: Some([rx_e, tx_e]),
            }),
            nets: vec![
                Net {
                    name: "eth0".into(),
                    speed: Some([rx_e, tx_e]),
                },
                Net {
                    name: "ens3".into(),
                    speed: Some([rx_s, tx_s]),
                },
                Net {
                    name: "docker0".into(),
                    speed: Some([840_000, 620_000]),
                },
            ],
            disk_io: Some([48_234_496, 19_922_944]),
            disks: vec![
                Disk {
                    source: "/dev/nvme0n1p1".into(),
                    at: "/".into(),
                    usage: Usage {
                        used: 58_000_000_000,
                        total: 160_000_000_000,
                    },
                    percent: 36,
                    io_speed: Some([12_582_912, 6_291_456]),
                },
                Disk {
                    source: "/dev/nvme1n1p1".into(),
                    at: "/data".into(),
                    usage: Usage {
                        used: 432_000_000_000,
                        total: 512_000_000_000,
                    },
                    percent: 84,
                    io_speed: Some([35_651_584, 13_631_488]),
                },
            ],
        });
    }
    out
}

fn demo_procs() -> ProcsPortsSnapshot {
    ProcsPortsSnapshot {
        processes: vec![
            ProcessInfo { pid: 2418, user: "app".into(), cpu: 64.2, mem: 14.8, rss_kb: 4_820_000, command: "python3 worker.py --queue=realtime --concurrency=8".into() },
            ProcessInfo { pid: 1842, user: "postgres".into(), cpu: 28.4, mem: 22.6, rss_kb: 7_340_000, command: "postgres: writer process".into() },
            ProcessInfo { pid: 1204, user: "root".into(), cpu: 12.1, mem: 3.4, rss_kb: 1_120_000, command: "/usr/sbin/nginx -g daemon off;".into() },
            ProcessInfo { pid: 3102, user: "node".into(), cpu: 8.6, mem: 6.2, rss_kb: 2_015_000, command: "node /srv/example.com/server.js --port 8080".into() },
            ProcessInfo { pid: 980, user: "redis".into(), cpu: 2.3, mem: 1.9, rss_kb: 618_000, command: "redis-server 127.0.0.1:6379".into() },
            ProcessInfo { pid: 1, user: "root".into(), cpu: 0.1, mem: 0.1, rss_kb: 18_400, command: "/sbin/init".into() },
        ],
        ports: vec![
            ListeningPort { proto: "tcp".into(), addr: "0.0.0.0".into(), port: 443, pid: Some(1204), process: "nginx".into() },
            ListeningPort { proto: "tcp".into(), addr: "127.0.0.1".into(), port: 5432, pid: Some(1842), process: "postgres".into() },
            ListeningPort { proto: "tcp".into(), addr: "127.0.0.1".into(), port: 6379, pid: Some(980), process: "redis-server".into() },
            ListeningPort { proto: "tcp".into(), addr: "0.0.0.0".into(), port: 8080, pid: Some(3102), process: "node".into() },
            ListeningPort { proto: "udp".into(), addr: "0.0.0.0".into(), port: 5353, pid: None, process: String::new() },
        ],
        is_root: false,
        port_tool: "ss".into(),
        has_hidden_pids: true,
    }
}

fn demo_docker() -> (Vec<DockerContainer>, Vec<String>) {
    let list = vec![
        DockerContainer {
            id: CID_API.into(),
            short_id: CID_API[..12].into(),
            name: "api-gateway".into(),
            image: "example.com/gateway:1.5.0".into(),
            state: "running".into(),
            status: "Up 4 days".into(),
            ports: "0.0.0.0:8080->8080/tcp, 443->8443/tcp".into(),
            cpu: Some(14.2),
            mem_usage: "256 MiB / 2 GiB".into(),
            mem_percent: Some(12.5),
        },
        DockerContainer {
            id: CID_WORKER.into(),
            short_id: CID_WORKER[..12].into(),
            name: "worker-queue".into(),
            image: "example.com/worker:1.5.0".into(),
            state: "running".into(),
            status: "Up 2 days".into(),
            ports: String::new(),
            cpu: Some(38.5),
            mem_usage: "1.2 GiB / 4 GiB".into(),
            mem_percent: Some(30.0),
        },
        DockerContainer {
            id: CID_REDIS.into(),
            short_id: CID_REDIS[..12].into(),
            name: "redis-cache".into(),
            image: "redis:7.4-alpine".into(),
            state: "exited".into(),
            status: "Exited (0) 5h ago".into(),
            ports: String::new(),
            cpu: None,
            mem_usage: String::new(),
            mem_percent: None,
        },
    ];
    let logs = vec![
        "2026-12-31 09:20:01 [INFO]  gateway listening on 0.0.0.0:8080 (tls=1.3)".into(),
        "2026-12-31 09:20:04 [INFO]  GET /v1/health from 10.24.8.12 -> HTTP 200 (3ms)".into(),
        "2026-12-31 09:20:07 [INFO]  POST /v1/sync/push example.com -> HTTP 200 (19ms)".into(),
        "2026-12-31 09:20:11 [WARN]  rate-limit burst for 172.16.4.88 -> HTTP 429".into(),
        "2026-12-31 09:20:14 [WARN]  upstream latency elevated (142ms), retry #1".into(),
        "2026-12-31 09:20:18 [ERROR] connect to 10.24.12.5:9000 failed: connection refused".into(),
        "2026-12-31 09:20:22 [INFO]  upstream pool recovered -> all workers healthy".into(),
    ];
    (list, logs)
}

fn demo_gpus() -> Vec<GpuDevice> {
    vec![
        GpuDevice {
            index: 0,
            uuid: "GPU-001".into(),
            name: "NVIDIA GeForce RTX 5090".into(),
            temp_c: Some(64),
            power_w: Some(342.),
            power_limit_w: Some(575.),
            util_pct: Some(88),
            mem_used_mib: 18_432,
            mem_total_mib: 32_607,
            apps: vec![
                GpuApp { pid: 4321, name: "python3 train.py --bf16".into(), used_mib: 15_360 },
                GpuApp { pid: 4890, name: "vllm.engine".into(), used_mib: 3_072 },
            ],
        },
        GpuDevice {
            index: 1,
            uuid: "GPU-002".into(),
            name: "NVIDIA L40S".into(),
            temp_c: Some(74),
            power_w: Some(212.),
            power_limit_w: Some(350.),
            util_pct: Some(56),
            mem_used_mib: 22_528,
            mem_total_mib: 46_068,
            apps: vec![
                GpuApp { pid: 5120, name: "python3 infer.py --model=example".into(), used_mib: 20_480 },
            ],
        },
    ]
}

/// 摆拍 5 张深度监控实物图（仅用 example.com 示例数据）。
pub async fn pose(
    app: &App_,
    cx: &mut Cx,
    hold: &str,
    id: usize,
    _host: &Host,
    _password: &str,
) -> anyhow::Result<()> {
    let mon = get_monitor(app, cx, id)?;
    let (theme_id, lang_pref, sub_tab, show_nic_menu, show_kill_modal) = match hold {
        "v15-batch3-overview-cloud" => (ThemeId::Cloud, LanguagePref::ZhCn, MonitorSubTab::Overview, true, false),
        "v15-batch3-procs-cloud" => (ThemeId::Cloud, LanguagePref::ZhCn, MonitorSubTab::ProcessesPorts, false, true),
        "v15-batch3-docker-deepsea" => (ThemeId::Deepsea, LanguagePref::ZhCn, MonitorSubTab::Docker, false, false),
        "v15-batch3-gpu-en" => (ThemeId::Deepsea, LanguagePref::En, MonitorSubTab::Gpu, false, false),
        "v15-batch3-win" => (ThemeId::Cloud, LanguagePref::ZhCn, MonitorSubTab::ProcessesPorts, false, false),
        other => anyhow::bail!("未知的 v15-batch3 摆拍场景：{other}"),
    };
    app.update_in(cx, |app, window, cx| {
        app.settings.follow_system = false;
        app.settings.theme = theme_id;
        app.settings.language = lang_pref;
        let lang = match lang_pref {
            LanguagePref::En => Lang::En,
            _ => Lang::ZhCn,
        };
        crate::ui::apply_theme(theme_id, cx);
        app.apply_active_language(lang, window, cx);
        app.switch(id, Tab::Monitor, window, cx);
        mon.update(cx, |m, cx| {
            m.freeze();
            m.pretend("Ubuntu 24.04", demo_overview());
            m.pretend_procs(demo_procs());
            let (containers, logs) = demo_docker();
            m.pretend_docker(DockerProbe::Ready(containers), Some(CID_API.into()), logs);
            m.pretend_gpus(GpuProbe::Ready(demo_gpus()));
            m.set_sub_tab(sub_tab, cx);
            m.freeze();
            m.set_nic_menu_open(show_nic_menu);
            if show_kill_modal {
                m.open_kill_modal_for_test(
                    2418,
                    "app",
                    "python3 worker.py --queue=realtime --concurrency=8",
                );
            }
            cx.notify();
        });
    })?;
    pause(cx, 500).await;
    Ok(())
}
