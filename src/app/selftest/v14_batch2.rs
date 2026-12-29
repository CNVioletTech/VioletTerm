//! v1.4 第 2 批（内置轻量编辑器、外部编辑器保存自动回传与冲突保护、外部与双栏拖拽传文件）自动验收。

use super::*;
use crate::{
    app::{
        editor_dialog::{EditorModal, EditorPhase},
        files::{Files, WatchStatus, WatchedFile},
    },
    editor,
    files::{Place, Side, background},
    i18n::{Lang, LanguagePref},
    theme::ThemeId,
    transfer::Answer,
};
use std::{
    fs,
    sync::atomic::{AtomicU64, Ordering},
};

static NEXT_CMD_SEQ: AtomicU64 = AtomicU64::new(1);

async fn settle_files(files: &Entity<Files>, cx: &mut Cx) -> anyhow::Result<()> {
    wait(cx, "SFTP 列表刷新完成", 15, |cx| {
        files.read_with(cx, |f, _| {
            f.panes.iter().all(|p| p.is_settled()).then_some(())
        })
    })
    .await?;
    pause(cx, 100).await;
    Ok(())
}

async fn run_remote_cmd(
    app: &App_,
    cx: &mut Cx,
    id: usize,
    cmd: &str,
    marker: &str,
) -> anyhow::Result<()> {
    app.update_in(cx, |app, window, cx| app.switch(id, Tab::Terminal, window, cx))?;
    pause(cx, 150).await;
    let shared = app.update(cx, |app, cx| app.session(id).unwrap().view.read(cx).shared().clone())?;
    press(cx, "ctrl-l")?;
    pause(cx, 80).await;
    let seq = NEXT_CMD_SEQ.fetch_add(1, Ordering::Relaxed);
    let done_tok = format!("{marker}_{seq}_42");
    type_line(cx, &format!("{cmd}; echo {marker}_{seq}_$((30+12))"))?;
    wait(cx, "远端命令执行完成", 15, |_| (count(&shared, &done_tok) > 0).then_some(())).await?;
    app.update_in(cx, |app, window, cx| app.switch(id, Tab::Files, window, cx))?;
    pause(cx, 150).await;
    Ok(())
}

fn find_entry(files: &Entity<Files>, side: Side, name: &str, cx: &mut Cx) -> anyhow::Result<crate::files::Entry> {
    files.read_with(cx, |f, _| {
        f.pane(side)
            .entries
            .iter()
            .find(|e| e.name == name)
            .cloned()
            .ok_or_else(|| anyhow::anyhow!("找不到条目 {name}"))
    })
}

async fn wait_transfers_idle(files: &Entity<Files>, cx: &mut Cx) -> anyhow::Result<()> {
    wait(cx, "拖拽传输完成", 20, |cx| {
        files.read_with(cx, |f, _| (f.unfinished() == 0).then_some(()))
    })
    .await?;
    pause(cx, 120).await;
    Ok(())
}

pub async fn check(
    app: &App_,
    cx: &mut Cx,
    _id: usize,
    host: &Host,
    password: &str,
) -> anyhow::Result<()> {
    let run_dir = format!("v14-b2-{}", std::process::id());
    let remote_base = format!("/home/tester/{run_dir}");
    let local_base = store::data_dir().join(&run_dir);
    let drag_dir = local_base.join("drag-local");
    fs::create_dir_all(drag_dir.join("nested"))?;
    fs::write(drag_dir.join("hello.txt"), "hello drag\n")?;
    fs::write(drag_dir.join("nested/sub.txt"), "nested drag\n")?;
    fs::write(local_base.join("same.conf"), "local-old\n")?;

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
                    && s.files.is_some()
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

    let files = app.update(cx, |app, _| app.session(id).unwrap().files.clone().unwrap())?;
    let prev_ext = app.update(cx, |app, _| app.settings.external_editor.clone())?;
    app.update_in(cx, |app, window, cx| {
        files.update(cx, |f, _| f.host_id = Some(live_host.id));
        app.switch(id, Tab::Files, window, cx);
    })?;
    files.update_in(cx, |f, window, cx| {
        f.go(Side::Local, Place::Local(local_base.clone()), window, cx);
    })?;
    settle_files(&files, cx).await?;

    let setup = format!(
        "mkdir -p ~/{run_dir} && \
         printf '#!/bin/sh\\r\\necho v1\\r\\necho done\\r\\n' > ~/{run_dir}/deploy-v14.sh && chmod 750 ~/{run_dir}/deploy-v14.sh && \
         printf 'local all all scram-sha-256\\n' > ~/{run_dir}/pg_hba.conf && chmod 640 ~/{run_dir}/pg_hba.conf && \
         printf 'remote-new\\n' > ~/{run_dir}/same.conf && \
         printf 'ELF\\000bin\\000data' > ~/{run_dir}/bin.dat && \
         printf '\\377\\376\\200bad' > ~/{run_dir}/bad-utf8.txt && \
         dd if=/dev/zero bs=1024 count=2100 2>/dev/null | tr '\\000' 'a' > ~/{run_dir}/huge.txt"
    );
    run_remote_cmd(app, cx, id, &setup, "V14B2_SETUP_OK").await?;
    files.update_in(cx, |f, window, cx| {
        f.go(Side::Remote, Place::Remote(remote_base.as_str().into()), window, cx);
    })?;
    settle_files(&files, cx).await?;

    // 1. 内置编辑器安全拦截：二进制（含 \0）、非法 UTF-8 与 > 2 MiB 超大文件。
    for blocked in ["bin.dat", "bad-utf8.txt", "huge.txt"] {
        let entry = find_entry(&files, Side::Remote, blocked, cx)?;
        app.update_in(cx, |app, window, cx| {
            app.open_builtin_editor(&files, Side::Remote, entry, window, cx);
        })?;
        let msg = wait(cx, "内置编辑器拦截不安全文件", 15, |cx| {
            app.update(cx, |app, _| match &app.dialog {
                Some(Dialog::Editor(EditorModal {
                    phase: EditorPhase::Rejected { message, .. },
                    ..
                })) => Some(message.to_string()),
                _ => None,
            })
            .ok()?
        })
        .await?;
        if blocked == "huge.txt" {
            anyhow::ensure!(!msg.contains("0 B"), "超大文件拦截文案错误显示了 0 B：{msg}");
        }
        app.update_in(cx, |app, window, cx| app.close_dialog(window, cx))?;
    }
    pass("v14-editor-guards", "二进制、非法 UTF-8 与超大（>2 MB）文件均被内置编辑器安全拦截");

    // 2. 内置编辑器：打开 CRLF + 0750 文件、查找、未保存 Esc 二次确认、保存保留权限与冲突拦截。
    let deploy_entry = find_entry(&files, Side::Remote, "deploy-v14.sh", cx)?;
    app.update_in(cx, |app, window, cx| {
        app.open_builtin_editor(&files, Side::Remote, deploy_entry, window, cx);
    })?;
    let (editor_ent, find_ent) = wait(cx, "内置编辑器加载完成", 15, |cx| {
        app.update(cx, |app, _| match &app.dialog {
            Some(Dialog::Editor(EditorModal {
                phase: EditorPhase::Ready(r),
                ..
            })) => Some((r.editor.clone(), r.find_input.clone())),
            _ => None,
        })
        .ok()?
    })
    .await?;
    app.update_in(cx, |app, window, cx| app.toggle_editor_find(true, window, cx))?;
    pause(cx, 60).await;
    cx.update(|window, cx| {
        find_ent.update(cx, |i, cx| i.focus(window, cx));
    })?;
    type_text(cx, "ECHO")?;
    pause(cx, 80).await;
    app.update(cx, |app, _| match &app.dialog {
        Some(Dialog::Editor(EditorModal {
            phase: EditorPhase::Ready(r),
            ..
        })) => {
            anyhow::ensure!(r.matches.len() == 2, "内置大小写不敏感查找命中数异常：{}", r.matches.len());
            anyhow::Ok(())
        }
        _ => anyhow::bail!("编辑器已意外关闭"),
    })??;
    app.update_in(cx, |app, window, cx| app.step_editor_match(1, window, cx))?;
    app.update(cx, |app, _| match &app.dialog {
        Some(Dialog::Editor(EditorModal {
            phase: EditorPhase::Ready(r),
            ..
        })) => {
            anyhow::ensure!(r.active_match == 1, "查找跳下一处未生效：{}", r.active_match);
            anyhow::Ok(())
        }
        _ => anyhow::bail!("编辑器已意外关闭"),
    })??;
    press(cx, "escape")?;
    pause(cx, 60).await;
    cx.update(|window, cx| {
        editor_ent.update(cx, |st, cx| {
            st.focus(window, cx);
        });
    })?;
    type_text(cx, "# edit\n")?;
    pause(cx, 80).await;
    press(cx, "escape")?;
    pause(cx, 60).await;
    app.update(cx, |app, _| match &app.dialog {
        Some(Dialog::Editor(EditorModal {
            phase: EditorPhase::Ready(r),
            ..
        })) => {
            anyhow::ensure!(r.dirty && r.confirm_discard, "未保存按 Esc 应弹出放弃确认");
            anyhow::Ok(())
        }
        _ => anyhow::bail!("未保存按 Esc 直接丢弃关闭了编辑器"),
    })??;
    press(cx, "escape")?;
    pause(cx, 60).await;
    app.update(cx, |app, _| match &app.dialog {
        Some(Dialog::Editor(EditorModal {
            phase: EditorPhase::Ready(r),
            ..
        })) => {
            anyhow::ensure!(r.dirty && !r.confirm_discard, "二次按 Esc 应取消放弃确认并留在编辑框");
            anyhow::Ok(())
        }
        _ => anyhow::bail!("二次按 Esc 意外关闭了编辑器"),
    })??;
    app.update_in(cx, |app, window, cx| app.save_builtin_editor(false, window, cx))?;
    wait(cx, "内置编辑器原子保存回传", 15, |cx| {
        app.update(cx, |app, _| match &app.dialog {
            Some(Dialog::Editor(EditorModal {
                phase: EditorPhase::Ready(r),
                ..
            })) => (!r.dirty && r.saving.is_none()).then_some(()),
            _ => None,
        })
        .ok()?
    })
    .await?;
    let lane = files.read_with(cx, |f, _| f.lane()).unwrap();
    let check_path = Place::Remote(format!("{remote_base}/deploy-v14.sh").as_str().into());
    let (saved_bytes, saved_stamp) = background(async move {
        editor::read_raw_for_edit(&lane, &check_path, editor::MAX_BUILTIN_EDIT_BYTES)
            .await
            .map_err(|e| crate::files::Trouble::Other(format!("{e:?}")))
    })
    .await
    .map_err(|e| anyhow::anyhow!("{e:?}"))?;
    anyhow::ensure!(
        saved_bytes.windows(2).any(|w| w == b"\r\n") && saved_bytes.windows(6).any(|w| w == b"# edit"),
        "保存内容未保留 CRLF 或缺少改动：{:?}",
        String::from_utf8_lossy(&saved_bytes)
    );
    anyhow::ensure!(
        saved_stamp.mode.map(|m| m & 0o777) == Some(0o750),
        "保存后权限未保留 0750：{:?}",
        saved_stamp.mode
    );

    // 模拟远端被他人修改 -> 触发冲突拦截
    run_remote_cmd(
        app,
        cx,
        id,
        &format!("sleep 1; printf 'other-change-longer\\r\\n' > ~/{run_dir}/deploy-v14.sh"),
        "V14B2_OTHER_OK",
    )
    .await?;
    app.update_in(cx, |app, window, cx| app.save_builtin_editor(false, window, cx))?;
    wait(cx, "内置编辑器检测远端冲突", 15, |cx| {
        app.update(cx, |app, _| match &app.dialog {
            Some(Dialog::Editor(EditorModal {
                phase: EditorPhase::Ready(r),
                ..
            })) => r.conflict.then_some(()),
            _ => None,
        })
        .ok()?
    })
    .await?;
    app.update_in(cx, |app, window, cx| app.save_builtin_editor(true, window, cx))?;
    wait(cx, "内置编辑器强制覆盖保存", 15, |cx| {
        app.update(cx, |app, _| match &app.dialog {
            Some(Dialog::Editor(EditorModal {
                phase: EditorPhase::Ready(r),
                ..
            })) => (!r.conflict && r.saving.is_none()).then_some(()),
            _ => None,
        })
        .ok()?
    })
    .await?;
    let lane_after = files.read_with(cx, |f, _| f.lane()).unwrap();
    let check_after = Place::Remote(format!("{remote_base}/deploy-v14.sh").as_str().into());
    let (overwritten, _) = background(async move {
        editor::read_raw_for_edit(&lane_after, &check_after, editor::MAX_BUILTIN_EDIT_BYTES)
            .await
            .map_err(|e| crate::files::Trouble::Other(format!("{e:?}")))
    })
    .await
    .map_err(|e| anyhow::anyhow!("{e:?}"))?;
    anyhow::ensure!(
        overwritten.windows(6).any(|w| w == b"# edit"),
        "强制覆盖后远端文件缺少本地修改内容"
    );
    app.update_in(cx, |app, window, cx| app.close_dialog(window, cx))?;
    pass("v14-editor-find-save-conflict", "内置编辑大小写不敏感查找、双击 Esc、CRLF/0750 保留与冲突覆盖全过");

    // 3. 外部编辑器自动回传、冲突保护与 0700/0600 临时目录退出清理。
    let noop_editor = if cfg!(windows) {
        r"C:\Windows\System32\attrib.exe"
    } else if std::path::Path::new("/usr/bin/true").exists() {
        "/usr/bin/true"
    } else {
        "/bin/true"
    };
    app.update(cx, |app, _| app.settings.external_editor = noop_editor.into())?;
    let pg_entry = find_entry(&files, Side::Remote, "pg_hba.conf", cx)?;
    app.update_in(cx, |app, window, cx| {
        app.open_external_editor(&files, Side::Remote, pg_entry, window, cx);
    })?;
    let (watch_dir, local_temp) = wait(cx, "外部监听登记成功", 15, |cx| {
        files.read_with(cx, |f, _| {
            f.watches.first().map(|w| (w.watch_dir.clone(), w.local_path.clone()))
        })
    })
    .await?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        anyhow::ensure!(
            fs::symlink_metadata(&watch_dir)?.permissions().mode() & 0o777 == 0o700,
            "临时监听目录应为 0700"
        );
        anyhow::ensure!(
            fs::symlink_metadata(&local_temp)?.permissions().mode() & 0o777 == 0o600,
            "临时监听文件应为 0600"
        );
    }
    // 模拟 VS Code / Vim 原子重命名保存
    let swap = watch_dir.join(".pg_hba.conf.swp");
    fs::write(&swap, "host all all 10.0.24.0/24 scram-sha-256\n")?;
    fs::rename(&swap, &local_temp)?;
    wait(cx, "外部编辑器自动回传完成", 15, |cx| {
        files.read_with(cx, |f, _| {
            f.watches
                .first()
                .is_some_and(|w| matches!(w.status, WatchStatus::Synced(_)))
                .then_some(())
        })
    })
    .await?;
    let lane = files.read_with(cx, |f, _| f.lane()).unwrap();
    let pg_remote = Place::Remote(format!("{remote_base}/pg_hba.conf").as_str().into());
    let (pg_bytes, pg_stamp) = background(async move {
        editor::read_raw_for_edit(&lane, &pg_remote, editor::MAX_BUILTIN_EDIT_BYTES)
            .await
            .map_err(|e| crate::files::Trouble::Other(format!("{e:?}")))
    })
    .await
    .map_err(|e| anyhow::anyhow!("{e:?}"))?;
    anyhow::ensure!(
        pg_bytes == b"host all all 10.0.24.0/24 scram-sha-256\n",
        "外部保存未同步到远端"
    );
    anyhow::ensure!(
        pg_stamp.mode.map(|m| m & 0o777) == Some(0o640),
        "外部回传未保留 0640 权限：{:?}",
        pg_stamp.mode
    );
    // 并发冲突拦截
    run_remote_cmd(
        app,
        cx,
        id,
        &format!("sleep 1; printf 'remote-concurrent-modification\\n' > ~/{run_dir}/pg_hba.conf"),
        "V14B2_PG_OTHER",
    )
    .await?;
    fs::write(&local_temp, "local-wants-to-overwrite-after-conflict\n")?;
    wait(cx, "外部监听触发远端冲突拦截", 15, |cx| {
        files.read_with(cx, |f, _| {
            f.watches
                .first()
                .is_some_and(|w| w.status == WatchStatus::Conflict)
                .then_some(())
        })
    })
    .await?;
    files.update_in(cx, |f, window, cx| f.resolve_watch_conflicts(window, cx))?;
    wait(cx, "外部冲突确认覆盖同步", 15, |cx| {
        files.read_with(cx, |f, _| {
            f.watches
                .first()
                .is_some_and(|w| matches!(w.status, WatchStatus::Synced(_)))
                .then_some(())
        })
    })
    .await?;
    files.update(cx, |f, cx| f.stop_all_watches(cx));
    anyhow::ensure!(!watch_dir.exists(), "停止监听后临时目录未清理");
    app.update(cx, |app, _| app.settings.external_editor = prev_ext)?;
    pass("v14-external-watch-sync-conflict-cleanup", "外部监听原子回传、0700/0600 隔离、冲突保护与清理全过");

    // 4. 外部拖拽上传（含目录）+ 双栏互拖下载（同名选保留两者）。
    let (drop_entries, truncated) = cx
        .background_executor()
        .spawn(async move {
            crate::files::Lane::entries_from_local_paths(vec![
                drag_dir.join("hello.txt"),
                drag_dir.join("nested"),
            ])
            .await
        })
        .await;
    anyhow::ensure!(!truncated && drop_entries.len() == 2, "外部路径转换条目数异常：{}", drop_entries.len());
    files.update_in(cx, |f, window, cx| {
        f.send_entries(drop_entries, Side::Remote, window, cx);
    })?;
    wait_transfers_idle(&files, cx).await?;
    files.update_in(cx, |f, window, cx| {
        f.go(Side::Remote, Place::Remote(remote_base.as_str().into()), window, cx);
    })?;
    settle_files(&files, cx).await?;
    let remote_same = find_entry(&files, Side::Remote, "same.conf", cx)?;
    files.update_in(cx, |f, window, cx| {
        f.send_entries(vec![remote_same], Side::Local, window, cx);
    })?;
    let q_num = wait(cx, "双栏拖放同名询问", 15, |cx| {
        files.read_with(cx, |f, _| f.asking_about().map(|(a, _)| a.number))
    })
    .await?;
    files.update(cx, |f, cx| f.answer(q_num, Answer::KeepBoth, cx));
    wait_transfers_idle(&files, cx).await?;
    anyhow::ensure!(
        local_base.join("same.conf").exists() && local_base.join("same (1).conf").exists(),
        "保留两者未生成 same (1).conf"
    );
    let lane = files.read_with(cx, |f, _| f.lane()).unwrap();
    let nested_remote = Place::Remote(format!("{remote_base}/nested/sub.txt").as_str().into());
    let exists_nested = background(async move { lane.info(&nested_remote).await })
        .await
        .map_err(|e| anyhow::anyhow!("{e:?}"))?;
    anyhow::ensure!(exists_nested.is_some(), "拖入的文件夹 nested/sub.txt 未上传到远端");

    run_remote_cmd(app, cx, id, &format!("rm -rf ~/{run_dir}"), "V14B2_CLEAN_OK").await?;
    let _ = fs::remove_dir_all(&local_base);
    app.update_in(cx, |app, window, cx| app.switch(id, Tab::Terminal, window, cx))?;
    pass("v14-drag-drop-external-and-panes", "外部拖拽上传（含目录）与双栏互拖冲突处理全过");
    Ok(())
}

/// 供截取真窗口实物图：`v14-batch2-editor-dark`、`v14-batch2-watch-drop-zh`、`v14-batch2-editor-en`、`v14-batch2-win`。
pub async fn pose(
    app: &App_,
    cx: &mut Cx,
    hold: &str,
    id: usize,
    _host: &Host,
) -> anyhow::Result<()> {
    let run_dir = "v14-b2-pose";
    let remote_base = format!("/home/tester/{run_dir}");
    let local_base = store::data_dir().join("releases-v1.4");
    fs::create_dir_all(local_base.join("migrations"))?;
    fs::write(local_base.join("violetterm-worker.tar.gz"), "demo")?;
    fs::write(local_base.join("migrate.sh"), "#!/bin/sh\necho ok\n")?;

    let files = app.update(cx, |app, _| app.session(id).unwrap().files.clone().unwrap())?;
    app.update_in(cx, |app, window, cx| {
        cx.activate(true);
        window.activate_window();
        app.switch(id, Tab::Files, window, cx);
    })?;
    files.update_in(cx, |f, window, cx| {
        f.go(Side::Local, Place::Local(local_base.clone()), window, cx);
    })?;
    settle_files(&files, cx).await?;

    let setup = format!(
        "mkdir -p ~/{run_dir}/conf.d && \
         printf '# VioletTerm API 反向代理配置（测试示例）\\nupstream violet_api {{\\n    server 127.0.0.1:8787 max_fails=3;\\n    keepalive 16;\\n}}\\n\\nserver {{\\n    listen 443 ssl http2;\\n    server_name api.example.com;\\n\\n    location /v1/ai/ {{\\n        proxy_read_timeout 120s;\\n        proxy_buffering off;\\n        proxy_pass http://violet_api;\\n    }}\\n\\n    location /v1/sync/ {{\\n        proxy_read_timeout 60s;\\n        proxy_pass http://violet_api;\\n    }}\\n}}\\n' > ~/{run_dir}/conf.d/api.example.com.conf && \
         chmod 644 ~/{run_dir}/conf.d/api.example.com.conf && \
         printf 'local all all scram-sha-256\\n' > ~/{run_dir}/pg_hba.conf && chmod 640 ~/{run_dir}/pg_hba.conf && \
         printf 'max_connections = 200\\n' > ~/{run_dir}/postgresql.conf && chmod 640 ~/{run_dir}/postgresql.conf"
    );
    run_remote_cmd(app, cx, id, &setup, "V14B2_POSE_OK").await?;
    let target_dir = if matches!(hold, "v14-batch2-watch-drop-zh") {
        remote_base.clone()
    } else {
        format!("{remote_base}/conf.d")
    };
    files.update_in(cx, |f, window, cx| {
        f.go(Side::Remote, Place::Remote(target_dir.as_str().into()), window, cx);
    })?;
    settle_files(&files, cx).await?;

    app.update_in(cx, |app, window, cx| {
        match hold {
            "v14-batch2-editor-dark" => {
                app.settings.language = LanguagePref::ZhCn;
                app.apply_active_language(Lang::ZhCn, window, cx);
                app.settings.follow_system = false;
                app.settings.theme = ThemeId::Deepsea;
                apply_theme(ThemeId::Deepsea, cx);
            }
            "v14-batch2-watch-drop-zh" | "v14-batch2-win" => {
                app.settings.language = LanguagePref::ZhCn;
                app.apply_active_language(Lang::ZhCn, window, cx);
                app.settings.follow_system = false;
                app.settings.theme = ThemeId::Cloud;
                apply_theme(ThemeId::Cloud, cx);
            }
            "v14-batch2-editor-en" => {
                app.settings.language = LanguagePref::En;
                app.apply_active_language(Lang::En, window, cx);
                app.settings.follow_system = false;
                app.settings.theme = ThemeId::Cloud;
                apply_theme(ThemeId::Cloud, cx);
            }
            _ => {}
        }
        window.refresh();
    })?;
    pause(cx, 120).await;

    match hold {
        "v14-batch2-editor-dark" | "v14-batch2-editor-en" | "v14-batch2-win" => {
            let entry = find_entry(&files, Side::Remote, "api.example.com.conf", cx)?;
            app.update_in(cx, |app, window, cx| {
                app.open_builtin_editor(&files, Side::Remote, entry, window, cx);
            })?;
            let (ed_ent, find_ent) = wait(cx, "摆拍编辑器加载完成", 15, |cx| {
                app.update(cx, |app, _| match &app.dialog {
                    Some(Dialog::Editor(EditorModal {
                        phase: EditorPhase::Ready(r),
                        ..
                    })) => Some((r.editor.clone(), r.find_input.clone())),
                    _ => None,
                })
                .ok()?
            })
            .await?;
            app.update_in(cx, |app, window, cx| {
                app.toggle_editor_find(true, window, cx);
            })?;
            pause(cx, 60).await;
            cx.update(|window, cx| find_ent.update(cx, |i, cx| i.focus(window, cx)))?;
            type_text(cx, "proxy_read_timeout")?;
            pause(cx, 80).await;
            app.update(cx, |app, _| {
                if let Some(Dialog::Editor(EditorModal {
                    phase: EditorPhase::Ready(r),
                    ..
                })) = &mut app.dialog
                {
                    r.dirty = true;
                }
            })?;
            let _ = ed_ent;
        }
        "v14-batch2-watch-drop-zh" => {
            let dummy_stamp = editor::FileStamp {
                size: 0,
                modified: None,
                mode: Some(0o640),
                sha256: [0u8; 32],
            };
            files.update(cx, |f, cx| {
                f.watches.push(WatchedFile {
                    id: 901,
                    name: "pg_hba.conf".into(),
                    remote_place: Place::Remote(format!("{remote_base}/pg_hba.conf").as_str().into()),
                    watch_dir: local_base.join("pose-noop-1"),
                    local_path: local_base.join("pose-noop-1/pg_hba.conf"),
                    editor_label: "VS Code".into(),
                    last_seen_len: 0,
                    last_seen_mtime: None,
                    remote_stamp: dummy_stamp,
                    uploading: false,
                    upload_task: None,
                    conflict_bytes: None,
                    status: WatchStatus::Synced("21:41".into()),
                });
                f.watches.push(WatchedFile {
                    id: 902,
                    name: "postgresql.conf".into(),
                    remote_place: Place::Remote(format!("{remote_base}/postgresql.conf").as_str().into()),
                    watch_dir: local_base.join("pose-noop-2"),
                    local_path: local_base.join("pose-noop-2/postgresql.conf"),
                    editor_label: "VS Code".into(),
                    last_seen_len: 0,
                    last_seen_mtime: None,
                    remote_stamp: dummy_stamp,
                    uploading: false,
                    upload_task: None,
                    conflict_bytes: Some((Vec::new(), [1u8; 32])),
                    status: WatchStatus::Conflict,
                });
                f.pose_drop_veil = Some((Side::Remote, 2));
                cx.notify();
            });
        }
        _ => {}
    }
    pause(cx, 150).await;
    Ok(())
}
