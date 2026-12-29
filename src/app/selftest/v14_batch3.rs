//! v1.4 第 3 批（终端内联 `rz`/`sz` Zmodem、`trzsz` `trz`/`tsz`、取消恢复与拖拽路由）自动验收。

use super::*;
use crate::{
    app::term_transfer::PendingTermDrop,
    i18n::{Lang, LanguagePref},
    term_transfer::{
        self, TransferDir, TransferPhase, TransferProto, TransferSnapshot,
    },
    theme::ThemeId,
};
use std::{
    fs,
    path::PathBuf,
    sync::atomic::{AtomicU64, Ordering},
};

static NEXT_CMD_SEQ: AtomicU64 = AtomicU64::new(1);

async fn run_cmd(
    shared: &Shared,
    cx: &mut Cx,
    cmd: &str,
    marker: &str,
) -> anyhow::Result<()> {
    let seq = NEXT_CMD_SEQ.fetch_add(1, Ordering::Relaxed);
    let done_tok = format!("{marker}_{seq}_42");
    type_line(cx, &format!("{cmd}; echo {marker}_{seq}_$((20+22))"))?;
    wait(cx, marker, 20, |_| (count(shared, &done_tok) > 0).then_some(())).await?;
    Ok(())
}

async fn sync_shell(
    app: &App_,
    view: &Entity<TerminalView>,
    shared: &Shared,
    cx: &mut Cx,
) -> anyhow::Result<()> {
    pause(cx, 80).await;
    app.update_in(cx, |_, window, cx| window.focus(&view.focus_handle(cx), cx))?;
    run_cmd(shared, cx, ":", "V14B3_SYNC").await
}

async fn wait_transfer_done(
    shared: &Shared,
    cx: &mut Cx,
    prev_id: u64,
    what: &str,
    secs: u64,
) -> anyhow::Result<TransferSnapshot> {
    let st = shared.transfer_state();
    wait(cx, what, secs, |_| {
        let snap = st.snapshot()?;
        (snap.id != prev_id && !snap.phase.is_active() && !shared.has_active_transfer())
            .then_some(snap)
    })
    .await
}

fn binary_payload(size: usize) -> Vec<u8> {
    // 覆盖 ZDLE 转义敏感字节（0x00, 0x10, 0x11, 0x13, 0x18, 0x7f, 0x8a, 0x90, 0x91, 0x93, 0xff）。
    let specials = [0x00u8, 0x0d, 0x10, 0x11, 0x13, 0x18, 0x40, 0x7f, 0x8d, 0x90, 0x91, 0x93, 0x98, 0xc0, 0xff];
    let mut out = Vec::with_capacity(size);
    for i in 0..size {
        if i % 16 == 0 {
            out.push(specials[(i / 16) % specials.len()]);
        } else {
            out.push(((i * 37 + 13) & 0xff) as u8);
        }
    }
    out
}

pub async fn check(
    app: &App_,
    cx: &mut Cx,
    _id: usize,
    host: &Host,
    password: &str,
) -> anyhow::Result<()> {
    let run_dir = format!("v14-b3-{}", std::process::id());
    let remote_base = format!("/home/tester/{run_dir}");
    let local_base = store::data_dir().join(&run_dir);
    let dl_dir = local_base.join("downloads");
    let up_dir = local_base.join("uploads");
    let nested_dir = up_dir.join("bundle");
    fs::create_dir_all(&dl_dir)?;
    fs::create_dir_all(nested_dir.join("sub"))?;

    let z_bin = binary_payload(4096);
    let t_bin = binary_payload(3072);
    let up_trz_file = up_dir.join("trz-single.bin");
    let up_rz_file = up_dir.join("rz-single.bin");
    let drop_file = up_dir.join("drop me's file.txt");
    fs::write(&up_trz_file, &t_bin)?;
    fs::write(&up_rz_file, &z_bin)?;
    fs::write(&drop_file, b"dropped-via-menu\n")?;
    fs::write(nested_dir.join("root.txt"), b"root-ok\n")?;
    fs::write(nested_dir.join("sub/nested.txt"), b"nested-ok\n")?;

    let live_host = app.update(cx, |app, _| {
        if let Some(h) = app.hosts.get(host.id).cloned() {
            anyhow::Ok(h)
        } else {
            app.hosts.put(Host { id: 0, ..host.clone() })
        }
    })??;
    let id = match app.update(cx, |app, _| {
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
    })? {
        Some(id) => id,
        None => {
            let fresh = connect(app, cx, &live_host, password)?;
            connected(app, cx, fresh).await?;
            fresh
        }
    };

    let view = app.update(cx, |app, _| app.session(id).unwrap().view.clone())?;
    let shared = view.read_with(cx, |v, _| v.shared().clone());
    app.update_in(cx, |app, window, cx| {
        app.switch(id, Tab::Terminal, window, cx);
        window.focus(&view.focus_handle(cx), cx);
    })?;
    pause(cx, 150).await;

    let setup = format!(
        "mkdir -p ~/{run_dir}/up ~/{run_dir}/down && cd ~/{run_dir}"
    );
    run_cmd(&shared, cx, &setup, "V14B3_SETUP").await?;

    term_transfer::set_selftest_download_dir(Some(dl_dir.clone()));

    let res: anyhow::Result<()> = async {
        // 1. trzsz: 单文件上传、下载（含同名不覆盖与 0600 权限）以及目录上传（trz -d）和下载（tsz -d）。
        press(cx, "ctrl-l")?;
        pause(cx, 80).await;
        let prev = shared.transfer_state().current_id().unwrap_or(0);
        term_transfer::set_selftest_upload_paths(Some(vec![up_trz_file.clone()]));
        type_line(cx, &format!("cd {remote_base}/up && trz"))?;
        let snap = wait_transfer_done(&shared, cx, prev, "trz 单文件上传完成", 25).await?;
        anyhow::ensure!(
            matches!(snap.phase, TransferPhase::Done { .. }),
            "trz 上传未成功：{:?}",
            snap.phase
        );
        // 用 tsz 拉回刚上传的文件，比对内容完全一致（同时验证 MD5）。
        sync_shell(&app, &view, &shared, cx).await?;
        let prev = snap.id;
        type_line(cx, "tsz trz-single.bin")?;
        let snap = wait_transfer_done(&shared, cx, prev, "tsz 单文件下载完成", 25).await?;
        anyhow::ensure!(
            matches!(snap.phase, TransferPhase::Done { .. }),
            "tsz 下载未成功：{:?}",
            snap.phase
        );
        let dl_trz = dl_dir.join("trz-single.bin");
        anyhow::ensure!(
            fs::read(&dl_trz).map_err(|e| anyhow::anyhow!("读取 {} 失败：{e}", dl_trz.display()))? == t_bin,
            "tsz 下载文件内容与上传不一致"
        );
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            let mode = fs::symlink_metadata(&dl_trz)?.permissions().mode() & 0o777;
            anyhow::ensure!(mode == 0o600, "下载文件权限应为 0600，实际 {mode:o}");
        }
        // 同名再下载一次 -> 必须生成 `trz-single (1).bin` 不覆盖原文件。
        sync_shell(&app, &view, &shared, cx).await?;
        let prev = snap.id;
        type_line(cx, "tsz trz-single.bin")?;
        let snap = wait_transfer_done(&shared, cx, prev, "tsz 同名下载完成", 25).await?;
        anyhow::ensure!(
            matches!(snap.phase, TransferPhase::Done { .. }),
            "tsz 第二次下载未成功：{:?}",
            snap.phase
        );
        let dl_trz_dup = dl_dir.join("trz-single (1).bin");
        anyhow::ensure!(
            dl_trz_dup.exists()
                && fs::read(&dl_trz_dup)
                    .map_err(|e| anyhow::anyhow!("读取 {} 失败：{e}", dl_trz_dup.display()))?
                    == t_bin,
            "未生成非覆盖副本 trz-single (1).bin"
        );

        // 目录上传 trz -d 与下载 tsz -d。
        sync_shell(&app, &view, &shared, cx).await?;
        let prev = snap.id;
        term_transfer::set_selftest_upload_paths(Some(vec![nested_dir.clone()]));
        type_line(cx, "trz -d")?;
        let snap = wait_transfer_done(&shared, cx, prev, "trz -d 目录上传完成", 25).await?;
        anyhow::ensure!(
            matches!(snap.phase, TransferPhase::Done { .. }),
            "trz -d 上传未成功：{:?}",
            snap.phase
        );
        sync_shell(&app, &view, &shared, cx).await?;
        run_cmd(
            &shared,
            cx,
            "test \"$(cat bundle/root.txt)\" = 'root-ok' && test \"$(cat bundle/sub/nested.txt)\" = 'nested-ok'",
            "V14B3_TRZ_DIR",
        )
        .await?;
        let prev = snap.id;
        type_line(cx, "tsz -d bundle")?;
        let snap = wait_transfer_done(&shared, cx, prev, "tsz -d 目录下载完成", 25).await?;
        anyhow::ensure!(
            matches!(snap.phase, TransferPhase::Done { .. }),
            "tsz -d 下载未成功：{:?}",
            snap.phase
        );
        anyhow::ensure!(
            fs::read(dl_dir.join("bundle/root.txt"))
                .map_err(|e| anyhow::anyhow!("读取 bundle/root.txt 失败：{e}"))?
                == b"root-ok\n"
                && fs::read(dl_dir.join("bundle/sub/nested.txt"))
                    .map_err(|e| anyhow::anyhow!("读取 bundle/sub/nested.txt 失败：{e}"))?
                    == b"nested-ok\n",
            "tsz -d 下载目录内容不完整"
        );
        let grid_text = screen(&shared).join("\n");
        anyhow::ensure!(
            !grid_text.contains("::TRZSZ:TRANSFER:") && !grid_text.contains("#ACT:") && !grid_text.contains("#DATA:"),
            "终端画面泄露了 trzsz 协议帧"
        );
        pass("v14-trzsz-upload-download-and-dir", "trz/tsz 单文件、同名不覆盖、0600 权限与目录双向传输均通过且无协议帧泄露");

        // 2. Zmodem: 二进制 ZDLE 全敏感字节上传/下载 + `../../` 路径穿越拦截。
        sync_shell(&app, &view, &shared, cx).await?;
        press(cx, "ctrl-l")?;
        pause(cx, 80).await;
        let prev = snap.id;
        term_transfer::set_selftest_upload_paths(Some(vec![up_rz_file.clone()]));
        type_line(cx, &format!("cd {remote_base}/down && rz -be"))?;
        let snap = wait_transfer_done(&shared, cx, prev, "rz 二进制上传完成", 25).await?;
        anyhow::ensure!(
            matches!(snap.phase, TransferPhase::Done { .. }),
            "rz 上传未成功：{:?}",
            snap.phase
        );
        sync_shell(&app, &view, &shared, cx).await?;
        let prev = snap.id;
        type_line(cx, "sz rz-single.bin")?;
        let snap = wait_transfer_done(&shared, cx, prev, "sz 二进制下载完成", 25).await?;
        anyhow::ensure!(
            matches!(snap.phase, TransferPhase::Done { .. }),
            "sz 下载未成功：{:?}",
            snap.phase
        );
        let dl_rz = dl_dir.join("rz-single.bin");
        anyhow::ensure!(
            fs::read(&dl_rz).map_err(|e| anyhow::anyhow!("读取 {} 失败：{e}", dl_rz.display()))? == z_bin,
            "Zmodem 往返二进制内容不一致"
        );
        // 恶意 `../../evil-escape.txt` 必须被清洗到下载目录内，绝不越界。
        sync_shell(&app, &view, &shared, cx).await?;
        let prev = snap.id;
        type_line(cx, "sz --evil-traversal")?;
        let snap = wait_transfer_done(&shared, cx, prev, "sz 路径穿越防护测试完成", 25).await?;
        anyhow::ensure!(
            matches!(snap.phase, TransferPhase::Done { .. }),
            "sz --evil-traversal 未正常收敛：{:?}",
            snap.phase
        );
        anyhow::ensure!(
            !local_base.join("evil-escape.txt").exists()
                && !store::data_dir().join("evil-escape.txt").exists()
                && dl_dir.join("evil-escape.txt").exists(),
            "路径穿越未被清洗到下载目录内"
        );
        pass("v14-zmodem-rz-sz-and-traversal-guard", "rz/sz 敏感字节无损往返且 ../../ 穿越文件名被安全限制在下载目录内");

        // 3. 传输中按 Esc 取消并恢复 Shell，无残留 `.part` 文件。
        sync_shell(&app, &view, &shared, cx).await?;
        press(cx, "ctrl-l")?;
        pause(cx, 80).await;
        let prev = snap.id;
        type_line(cx, "sz --slow-cancel")?;
        wait(cx, "慢速传输已启动", 15, |_| {
            let st = shared.transfer_state();
            let snap = st.snapshot()?;
            (snap.id != prev
                && shared.has_active_transfer()
                && snap.phase == TransferPhase::Running
                && !snap.current_name.is_empty()
                && snap.file_done > 0)
                .then_some(())
        })
        .await?;
        press(cx, "escape")?;
        let snap = wait_transfer_done(&shared, cx, prev, "Esc 取消传输完成", 15).await?;
        anyhow::ensure!(
            snap.phase == TransferPhase::Cancelled,
            "按 Esc 后状态应为 Cancelled，实际 {:?}",
            snap.phase
        );
        let leftover_parts = fs::read_dir(&dl_dir)?
            .filter_map(Result::ok)
            .filter(|e| e.file_name().to_string_lossy().ends_with(".part"))
            .count();
        anyhow::ensure!(leftover_parts == 0, "取消后仍有 {leftover_parts} 个 .part 残留");
        sync_shell(&app, &view, &shared, cx).await?;
        run_cmd(&shared, cx, "echo ok", "V14B3_AFTER_CANCEL").await?;
        pass("v14-transfer-cancel-restores-shell", "Esc 立即发送取消序列、清理 .part 并恢复 Shell 可继续输入");

        // 4. 终端拖拽路由：空闲弹菜单 -> 仅填入转义路径（不回车）-> 用 trz 上传 -> 全屏 vim 下自动拦截。
        press(cx, "ctrl-l")?;
        pause(cx, 80).await;
        app.update_in(cx, |app, window, cx| {
            app.on_terminal_external_drop(id, vec![drop_file.clone()], window, cx);
        })?;
        wait(cx, "拖拽三项动作卡片弹出", 10, |cx| {
            app.update(cx, |app, _| app.session(id)?.pending_drop.is_some().then_some(())).ok()?
        })
        .await?;
        app.update_in(cx, |app, window, cx| {
            app.drop_action_path(id, window, cx);
        })?;
        wait(cx, "转义路径填入终端命令行", 10, |cx| {
            let joined = screen(&shared).join("");
            (joined.contains("drop me")
                && app
                    .update(cx, |app, _| app.session(id).is_none_or(|s| s.pending_drop.is_none()))
                    .unwrap_or(false))
            .then_some(())
        })
        .await?;
        press(cx, "ctrl-c")?;
        pause(cx, 150).await;
        // 再拖一次，直接点「用 trz 上传」自动消耗暂存路径完成上传。
        let prev = snap.id;
        app.update_in(cx, |app, window, cx| {
            app.on_terminal_external_drop(id, vec![drop_file.clone()], window, cx);
        })?;
        wait(cx, "第二次拖拽卡片弹出", 10, |cx| {
            app.update(cx, |app, _| app.session(id)?.pending_drop.is_some().then_some(())).ok()?
        })
        .await?;
        app.update_in(cx, |app, window, cx| {
            app.drop_action_trz(id, window, cx);
        })?;
        let snap = wait_transfer_done(&shared, cx, prev, "拖拽菜单 trz 上传完成", 25).await?;
        anyhow::ensure!(
            matches!(snap.phase, TransferPhase::Done { .. }),
            "拖拽 trz 上传未成功：{:?}",
            snap.phase
        );
        sync_shell(&app, &view, &shared, cx).await?;
        run_cmd(
            &shared,
            cx,
            "test \"$(cat \"drop me's file.txt\")\" = 'dropped-via-menu'",
            "V14B3_DROP_TRZ",
        )
        .await?;
        // 全屏程序 vim 运行中拖拽必须被拦截。
        type_line(cx, "vim -u NONE -N /etc/hostname")?;
        wait(cx, "进入 vim 全屏", 10, |cx| {
            view.read_with(cx, |v, _| v.is_fullscreen_or_mouse().then_some(()))
        })
        .await?;
        app.update_in(cx, |app, window, cx| {
            app.on_terminal_external_drop(id, vec![drop_file.clone()], window, cx);
        })?;
        pause(cx, 250).await;
        anyhow::ensure!(
            app.update(cx, |app, _| app.session(id).is_none_or(|s| s.pending_drop.is_none()))?,
            "vim 全屏运行中拖拽未被拦截"
        );
        press(cx, "escape")?;
        type_line(cx, ":q!")?;
        wait(cx, "退出 vim", 10, |cx| {
            view.read_with(cx, |v, _| (!v.is_fullscreen_or_mouse()).then_some(()))
        })
        .await?;
        pass("v14-term-drop-routing-and-alt-screen-guard", "拖拽三项菜单、转义路径不回车、trz 直传与 vim 全屏拦截全部通过");
        Ok(())
    }
    .await;

    term_transfer::set_selftest_download_dir(None);
    term_transfer::set_selftest_upload_paths(None);
    let _ = run_cmd(&shared, cx, &format!("cd ~ && rm -rf ~/{run_dir}"), "V14B3_CLEAN").await;
    let _ = fs::remove_dir_all(&local_base);
    res
}

/// 供截取真窗口实物图：`v14-batch3-trzsz-dark`、`v14-batch3-zmodem-zh`、`v14-batch3-en`、`v14-batch3-win`。
pub async fn pose(
    app: &App_,
    cx: &mut Cx,
    hold: &str,
    id: usize,
    _host: &Host,
) -> anyhow::Result<()> {
    let view = app.update(cx, |app, _| app.session(id).unwrap().view.clone())?;
    let shared = view.read_with(cx, |v, _| v.shared().clone());
    app.update_in(cx, |app, window, cx| {
        cx.activate(true);
        window.activate_window();
        app.switch(id, Tab::Terminal, window, cx);
        match hold {
            "v14-batch3-trzsz-dark" | "v14-batch3-win" => {
                app.settings.language = LanguagePref::ZhCn;
                app.apply_active_language(Lang::ZhCn, window, cx);
                app.settings.follow_system = false;
                app.settings.theme = ThemeId::Deepsea;
                apply_theme(ThemeId::Deepsea, cx);
            }
            "v14-batch3-zmodem-zh" => {
                app.settings.language = LanguagePref::ZhCn;
                app.apply_active_language(Lang::ZhCn, window, cx);
                app.settings.follow_system = false;
                app.settings.theme = ThemeId::Cloud;
                apply_theme(ThemeId::Cloud, cx);
            }
            "v14-batch3-en" => {
                app.settings.language = LanguagePref::En;
                app.apply_active_language(Lang::En, window, cx);
                app.settings.follow_system = false;
                app.settings.theme = ThemeId::Deepsea;
                apply_theme(ThemeId::Deepsea, cx);
            }
            _ => {}
        }
        window.refresh();
    })?;
    pause(cx, 120).await;
    press(cx, "ctrl-l")?;
    pause(cx, 80).await;

    match hold {
        "v14-batch3-trzsz-dark" | "v14-batch3-win" => {
            type_line(cx, "printf 'ops@prod-01:~/backups$ tsz nginx.conf prod-backup-20261229.tar.zst\\n[tmux session: deploy] 已检测到 trzsz 1.1.8 协议头\\n'")?;
            pause(cx, 180).await;
            shared.transfer_state().set_pose_snapshot(TransferSnapshot {
                id: 9101,
                proto: TransferProto::Trzsz,
                dir: TransferDir::Download,
                in_tmux: true,
                target_label: "~/Downloads".into(),
                dest_dir: Some(dirs::download_dir().unwrap_or_else(store::data_dir)),
                file_index: 2,
                file_total: 2,
                current_name: "prod-backup-20261229.tar.zst".into(),
                file_done: 132_400_000,
                file_size: 184_000_000,
                batch_done: 132_400_000,
                batch_total: 184_000_000,
                speed_bps: 18_400_000,
                eta_secs: Some(3),
                last_verified: Some("上一项已校验：nginx.conf（MD5 一致，已安全落盘）".into()),
                phase: TransferPhase::Running,
            });
            app.update(cx, |app, cx| {
                if let Some(s) = app.session_mut(id) {
                    s.transfer_card_dismissed_id = 0;
                    s.pending_drop = Some(PendingTermDrop {
                        paths: vec![PathBuf::from("/tmp/api-gateway-v1.4.tar.gz")],
                        summary: "api-gateway-v1.4.tar.gz (14.2 MB)".into(),
                        has_dir: false,
                    });
                }
                cx.notify();
            })?;
        }
        "v14-batch3-zmodem-zh" => {
            type_line(cx, "printf 'ops@db-01:/var/backups$ sz db-dump-1229.sql.gz\\nrz waiting to receive. / ZMODEM CRC-32 verified\\n'")?;
            pause(cx, 180).await;
            shared.transfer_state().set_pose_snapshot(TransferSnapshot {
                id: 9102,
                proto: TransferProto::Zmodem,
                dir: TransferDir::Download,
                in_tmux: false,
                target_label: "~/Downloads".into(),
                dest_dir: Some(dirs::download_dir().unwrap_or_else(store::data_dir)),
                file_index: 1,
                file_total: 1,
                current_name: "db-dump-1229.sql.gz".into(),
                file_done: 64_800_000,
                file_size: 64_800_000,
                batch_done: 64_800_000,
                batch_total: 64_800_000,
                speed_bps: 0,
                eta_secs: None,
                last_verified: Some("CRC-32 校验通过，已保存为 db-dump-1229.sql.gz（0600，未覆盖同名）".into()),
                phase: TransferPhase::Done {
                    summary: "已通过 ZMODEM 下载 1 个文件".into(),
                },
            });
            app.update(cx, |app, cx| {
                if let Some(s) = app.session_mut(id) {
                    s.transfer_card_dismissed_id = 0;
                    s.pending_drop = None;
                }
                cx.notify();
            })?;
        }
        "v14-batch3-en" => {
            type_line(cx, "printf 'ops@prod-01:~/backups$ tsz nginx.conf prod-backup-20261229.tar.zst\\n[tmux session: deploy] Detected trzsz 1.1.8 transfer header\\n'")?;
            pause(cx, 180).await;
            shared.transfer_state().set_pose_snapshot(TransferSnapshot {
                id: 9103,
                proto: TransferProto::Trzsz,
                dir: TransferDir::Download,
                in_tmux: true,
                target_label: "~/Downloads".into(),
                dest_dir: Some(dirs::download_dir().unwrap_or_else(store::data_dir)),
                file_index: 2,
                file_total: 2,
                current_name: "prod-backup-20261229.tar.zst".into(),
                file_done: 132_400_000,
                file_size: 184_000_000,
                batch_done: 132_400_000,
                batch_total: 184_000_000,
                speed_bps: 18_400_000,
                eta_secs: Some(3),
                last_verified: Some("Verified: nginx.conf (MD5 match, saved safely)".into()),
                phase: TransferPhase::Running,
            });
            app.update(cx, |app, cx| {
                if let Some(s) = app.session_mut(id) {
                    s.transfer_card_dismissed_id = 0;
                    s.pending_drop = Some(PendingTermDrop {
                        paths: vec![PathBuf::from("/tmp/api-gateway-v1.4.tar.gz")],
                        summary: "api-gateway-v1.4.tar.gz (14.2 MB)".into(),
                        has_dir: false,
                    });
                }
                cx.notify();
            })?;
        }
        _ => {}
    }
    pause(cx, 200).await;
    Ok(())
}
