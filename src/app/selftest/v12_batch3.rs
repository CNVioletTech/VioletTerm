//! v1.2 第 3 批真窗口自检与截图摆拍：
//! - `v12-import-openssh-include-jump`：安全 Include 展开、越界/私钥拦截与 ProxyJump 自动补全绑定
//! - `v12-import-multi-apps`：FinalShell / Xshell UTF-16LE / MobaXterm 网关 / CSV（密码与 TOTP 仅进钥匙串）
//! - `v12-vtbak-roundtrip`：本地 `.vtbak` 加密导出、头部校验、覆盖恢复与合并恢复（含凭据与快照）

use super::*;
use crate::{
    app::import::{BackupMode, ImportTab, RestoreStrategy},
    backup,
    i18n::Lang,
    migrate::ImportSource,
    secret,
    store::{self, DEFAULT_GROUP, ForwardKind, ForwardRule, Protocol, Proxy, ProxyKind, SshOptions},
    theme::ThemeId,
};
use std::fs;

const POSE_PASSPHRASE: &str = "PoseBackup!2026";

pub async fn check(app: &App_, cx: &mut Cx, _id: usize, host: &Host) -> anyhow::Result<()> {
    check_openssh_include_jump(app, cx, host).await?;
    check_multi_apps(app, cx, host).await?;
    check_vtbak_roundtrip(app, cx, host).await?;
    Ok(())
}

async fn check_openssh_include_jump(app: &App_, cx: &mut Cx, _host: &Host) -> anyhow::Result<()> {
    let root = std::env::temp_dir().join(format!("vt-st3-ssh-{}", std::process::id()));
    let outside = std::env::temp_dir().join(format!("vt-st3-out-{}", std::process::id()));
    let _ = fs::remove_dir_all(&root);
    let _ = fs::remove_dir_all(&outside);
    fs::create_dir_all(root.join("conf.d"))?;
    fs::create_dir_all(&outside)?;
    fs::write(outside.join("leak.conf"), "Host evil\n  HostName 198.51.100.99\n")?;
    fs::write(
        root.join("conf.d/01-jump.conf"),
        "Host st-bastion\n  HostName 203.0.113.20\n  User ops\n  ForwardAgent yes\n  ServerAliveInterval 60\n",
    )?;
    fs::write(
        root.join("conf.d/02-key.conf"),
        "-----BEGIN OPENSSH PRIVATE KEY-----\nHost fake-key\n  HostName 192.0.2.99\n",
    )?;
    let cfg = format!(
        "Include conf.d/*\nInclude ../vt-st3-out-{}/leak.conf\n\
         Host st-app\n  HostName 192.0.2.201\n  User deploy\n  ProxyJump st-bastion\n",
        std::process::id()
    );
    let cfg_path = root.join("config");
    fs::write(&cfg_path, cfg)?;

    let before_ids: Vec<u64> =
        app.update(cx, |app, _| app.hosts.hosts().iter().map(|h| h.id).collect())?;

    app.update_in(cx, |app, window, cx| {
        app.open_import(window, cx);
        app.load_import_path(cfg_path, window, cx);
    })?;
    wait(cx, "解析 OpenSSH Include 配置", 10, |cx| {
        app.update(cx, |app, _| match &app.dialog {
            Some(Dialog::Import(st)) if !st.loading && !st.items.is_empty() => Some(()),
            _ => None,
        })
        .ok()?
    })
    .await?;

    app.update(cx, |app, _| {
        let Some(Dialog::Import(st)) = &app.dialog else {
            anyhow::bail!("导入弹窗未打开");
        };
        let names: Vec<&str> = st.items.iter().map(|i| i.candidate.name.as_str()).collect();
        anyhow::ensure!(names.contains(&"st-bastion"), "未展开 Include 跳板: {names:?}");
        anyhow::ensure!(names.contains(&"st-app"), "未解析目标主机: {names:?}");
        anyhow::ensure!(!names.contains(&"evil"), "不应越界读取父目录");
        anyhow::ensure!(!names.contains(&"fake-key"), "不应读取 PEM 私钥头");
        anyhow::ensure!(st.expanded_includes == 1, "expanded_includes 不对: {}", st.expanded_includes);
        anyhow::ensure!(st.skipped_includes >= 2, "skipped_includes 不对: {}", st.skipped_includes);
        anyhow::Ok(())
    })??;

    app.update_in(cx, |app, window, cx| app.submit_import(window, cx))?;
    app.update(cx, |app, _| {
        let bastion = app
            .hosts
            .hosts()
            .iter()
            .find(|h| h.name == "st-bastion")
            .cloned()
            .ok_or_else(|| anyhow::anyhow!("缺少 st-bastion"))?;
        let app_host = app
            .hosts
            .hosts()
            .iter()
            .find(|h| h.name == "st-app")
            .cloned()
            .ok_or_else(|| anyhow::anyhow!("缺少 st-app"))?;
        anyhow::ensure!(
            app_host.ssh_opts().jump_id == Some(bastion.id),
            "ProxyJump 未正确绑定到 st-bastion"
        );
        anyhow::ensure!(bastion.ssh_opts().forward_agent, "ForwardAgent 未导入");
        anyhow::ensure!(bastion.ssh_opts().keepalive_secs == Some(60), "ServerAliveInterval 未导入");

        let remove_ids: Vec<u64> = app
            .hosts
            .hosts()
            .iter()
            .filter(|h| !before_ids.contains(&h.id))
            .map(|h| h.id)
            .collect();
        for rid in remove_ids {
            app.hosts.remove(rid)?;
        }
        anyhow::Ok(())
    })??;

    let _ = fs::remove_dir_all(&root);
    let _ = fs::remove_dir_all(&outside);
    pass(
        "v12-import-openssh-include-jump",
        "安全 Include 展开、越界/私钥拦截与 ProxyJump 自动绑定全部通过",
    );
    Ok(())
}

async fn check_multi_apps(app: &App_, cx: &mut Cx, _host: &Host) -> anyhow::Result<()> {
    let dir = std::env::temp_dir().join(format!("vt-st3-multi-{}", std::process::id()));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(dir.join("Sessions/网络组"))?;

    // 1. FinalShell 目录
    let fs_dir = dir.join("finalshell");
    fs::create_dir_all(&fs_dir)?;
    fs::write(
        fs_dir.join("f1_folder_config.json"),
        r#"{"id":"f1","name":"迁移组-FS","parent_id":""}"#,
    )?;
    fs::write(
        fs_dir.join("c1_connect_config.json"),
        r#"{"name":"fs-node","host":"192.0.2.210","port":22,"user_name":"ops","parent_id":"f1"}"#,
    )?;

    // 2. Xshell UTF-16LE
    let xsh = "[CONNECTION]\r\nProtocol=SSH\r\nHost=192.0.2.211\r\nPort=2222\r\n\
               [CONNECTION:AUTHENTICATION]\r\nUserName=alice\r\nMethod=PublicKey\r\nUserKey=id_ed25519\r\n";
    let mut utf16 = vec![0xFFu8, 0xFEu8];
    for u in xsh.encode_utf16() {
        utf16.extend_from_slice(&u.to_le_bytes());
    }
    fs::write(dir.join("Sessions/网络组/xs-node.xsh"), utf16)?;

    // 3. MobaXterm .mxtsessions
    let mxt = dir.join("demo.mxtsessions");
    fs::write(
        &mxt,
        "[Bookmarks]\nSubRep=迁移组-MXT\n\
         mxt-node=#109#0%192.0.2.212%22%deploy%%%%%%203.0.113.30%2222%ops%%%%~/.ssh/id_ed25519\n\
         mxt-rdp=#91#4%198.51.100.30%3389%Admin\n",
    )?;

    // 4. CSV（带密码、TOTP 与跳板）
    let csv = dir.join("hosts.csv");
    fs::write(
        &csv,
        "名称,地址,端口,用户,分组,跳板机,密码,二步验证\n\
         csv-node,192.0.2.213,22,ops,迁移组-CSV,csv-jump.example.com,St3TestPw!,JBSWY3DPEHPK3PXP\n",
    )?;

    let before_ids: Vec<u64> =
        app.update(cx, |app, _| app.hosts.hosts().iter().map(|h| h.id).collect())?;

    // 通过弹窗依次加载并验证 4 种来源
    for (src, paths) in [
        (ImportSource::FinalShell, vec![fs_dir]),
        (ImportSource::Xshell, vec![dir.join("Sessions")]),
        (ImportSource::MobaXterm, vec![mxt]),
    ] {
        app.update_in(cx, |app, window, cx| {
            app.open_import(window, cx);
            app.switch_import_source(src, cx);
            app.load_import_paths(paths, window, cx);
        })?;
        wait(cx, src.label(), 10, |cx| {
            app.update(cx, |app, _| match &app.dialog {
                Some(Dialog::Import(st)) if !st.loading && !st.items.is_empty() => Some(()),
                _ => None,
            })
            .ok()?
        })
        .await?;
        app.update_in(cx, |app, window, cx| app.close_dialog(window, cx))?;
    }

    // CSV 实际执行一次导入，验证密码与 TOTP 写入系统钥匙串且 JSON 中无明文
    app.update_in(cx, |app, window, cx| {
        app.open_import(window, cx);
        app.switch_import_source(ImportSource::Csv, cx);
        app.load_import_path(csv, window, cx);
    })?;
    wait(cx, "解析 CSV", 10, |cx| {
        app.update(cx, |app, _| match &app.dialog {
            Some(Dialog::Import(st)) if !st.loading && st.items.len() == 2 => Some(()),
            _ => None,
        })
        .ok()?
    })
    .await?;
    app.update_in(cx, |app, window, cx| app.submit_import(window, cx))?;

    let added_csv = app.update(cx, |app, _| {
        app.hosts
            .hosts()
            .iter()
            .find(|h| h.name == "csv-node")
            .cloned()
            .ok_or_else(|| anyhow::anyhow!("CSV 主机未落盘"))
    })??;
    let jump_csv = app.update(cx, |app, _| {
        app.hosts
            .hosts()
            .iter()
            .find(|h| h.name == "csv-jump.example.com")
            .cloned()
            .ok_or_else(|| anyhow::anyhow!("CSV 自动补全跳板未落盘"))
    })??;
    anyhow::ensure!(added_csv.ssh_opts().jump_id == Some(jump_csv.id), "CSV 跳板未绑定");
    anyhow::ensure!(added_csv.ssh_opts().has_totp, "CSV TOTP 标记未置位");

    // 确认钥匙串已写入（FIFO 队列保证排在 submit_import 的写入之后执行）
    let pw_slot = Slot::of(&added_csv);
    let totp_slot = Slot::of_totp(&added_csv);
    let read_res = secret::enqueue(move || (pw_slot.read(), totp_slot.read())).await?;
    let pw_val = read_res.0?.ok_or_else(|| anyhow::anyhow!("钥匙串未存导入密码"))?;
    let totp_val = read_res.1?.ok_or_else(|| anyhow::anyhow!("钥匙串未存导入 TOTP"))?;
    anyhow::ensure!(pw_val == "St3TestPw!" && totp_val == "JBSWY3DPEHPK3PXP");

    // 检查 hosts.json 中绝不包含明文密码或 TOTP 密钥
    let hosts_json = fs::read_to_string(store::data_dir().join("hosts.json"))?;
    anyhow::ensure!(!hosts_json.contains("St3TestPw!"), "hosts.json 泄露了明文密码");
    anyhow::ensure!(!hosts_json.contains("JBSWY3DPEHPK3PXP"), "hosts.json 泄露了 TOTP 密钥");

    // 清理测试凭据与主机
    let del_pw = Slot::of(&added_csv);
    let del_totp = Slot::of_totp(&added_csv);
    let _ = secret::enqueue(move || {
        let _ = del_pw.delete();
        let _ = del_totp.delete();
    })
    .await;
    app.update(cx, |app, _| {
        let remove_ids: Vec<u64> = app
            .hosts
            .hosts()
            .iter()
            .filter(|h| !before_ids.contains(&h.id))
            .map(|h| h.id)
            .collect();
        for rid in remove_ids {
            app.hosts.remove(rid)?;
        }
        let _ = app.hosts.remove_group("迁移组-CSV");
        anyhow::Ok(())
    })??;
    let _ = fs::remove_dir_all(&dir);
    pass(
        "v12-import-multi-apps",
        "FinalShell/Xshell/MobaXterm/CSV 解析、跳板绑定与凭据仅进钥匙串全部通过",
    );
    Ok(())
}

async fn check_vtbak_roundtrip(app: &App_, cx: &mut Cx, host: &Host) -> anyhow::Result<()> {
    let dir = std::env::temp_dir().join(format!("vt-st3-bak-{}", std::process::id()));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir)?;
    let bak_path = dir.join("roundtrip.vtbak");

    // 备份测试前已有主机与偏好设置以便收尾恢复
    let orig_backup = app.update(cx, |app, _| app.hosts.export_sync())?;
    let orig_copy_on_select = app.update(cx, |app, _| app.settings.copy_on_select)?;

    let saved = app.update(cx, |app, _| {
        app.settings.copy_on_select = false;
        let _ = app.settings.save(&store::data_dir());
        app.hosts.put(Host {
            id: 0,
            name: "bak-origin".into(),
            addr: "192.0.2.230".into(),
            port: 22,
            user: "ops".into(),
            group: "备份测试组".into(),
            remember: true,
            ..host.clone()
        })
    })??;
    let pw_slot = Slot::of(&saved);
    let pw_slot_w = pw_slot.clone();
    secret::enqueue(move || pw_slot_w.write("BakPw!2026")).await??;

    // 1. 通过弹窗导出 .vtbak（含凭据）
    app.update_in(cx, |app, window, cx| {
        app.open_import(window, cx);
        app.switch_import_tab(ImportTab::Backup, window, cx);
        if let Some(Dialog::Import(st)) = &mut app.dialog {
            st.include_secrets = true;
            st.export_pass.update(cx, |i, cx| i.set_value("BackupPass!2026", window, cx));
            st.export_pass_confirm
                .update(cx, |i, cx| i.set_value("BackupPass!2026", window, cx));
        }
        app.export_vtbak_to_path(bak_path.clone(), window, cx);
    })?;
    wait(cx, "导出 .vtbak 备份包", 15, |cx| {
        app.update(cx, |app, _| app.dialog.is_none().then_some(())).ok()?
    })
    .await?;
    anyhow::ensure!(bak_path.is_file(), "备份文件未生成");

    // 确认备份文件不含明文口令或明文主机密码
    let raw_bak = fs::read_to_string(&bak_path)?;
    anyhow::ensure!(!raw_bak.contains("BakPw!2026"), "备份包泄露明文密码");
    anyhow::ensure!(!raw_bak.contains("bak-origin"), "备份包泄露明文主机名");

    // 2. 删除主机与钥匙串条目并改掉设置，再用「覆盖替换」恢复，验证配置与 settings.json 均落盘
    let pw_slot_d = pw_slot.clone();
    let _ = secret::enqueue(move || pw_slot_d.delete()).await;
    app.update(cx, |app, _| {
        app.settings.copy_on_select = true;
        let _ = app.settings.save(&store::data_dir());
        app.hosts.remove(saved.id)?;
        let _ = app.hosts.remove_group("备份测试组");
        anyhow::Ok(())
    })??;

    app.update_in(cx, |app, window, cx| {
        app.open_import(window, cx);
        app.switch_import_tab(ImportTab::Backup, window, cx);
        app.switch_backup_mode(BackupMode::Restore, window, cx);
        app.load_restore_backup_path(bak_path.clone(), window, cx);
    })?;
    wait(cx, "读取 .vtbak 摘要", 10, |cx| {
        app.update(cx, |app, _| match &app.dialog {
            Some(Dialog::Import(st)) if st.restore_summary.is_some() => Some(()),
            _ => None,
        })
        .ok()?
    })
    .await?;

    app.update_in(cx, |app, window, cx| {
        if let Some(Dialog::Import(st)) = &mut app.dialog {
            st.restore_strategy = RestoreStrategy::Replace;
            st.restore_secrets = true;
            st.restore_pass.update(cx, |i, cx| i.set_value("BackupPass!2026", window, cx));
        }
        app.submit_restore_backup(window, cx);
    })?;
    wait(cx, "覆盖恢复 .vtbak", 15, |cx| {
        app.update(cx, |app, _| app.dialog.is_none().then_some(())).ok()?
    })
    .await?;

    let restored = app.update(cx, |app, _| {
        app.hosts
            .hosts()
            .iter()
            .find(|h| h.name == "bak-origin")
            .cloned()
            .ok_or_else(|| anyhow::anyhow!("覆盖恢复后缺少 bak-origin"))
    })??;
    let pw_slot_r = Slot::of(&restored);
    let got_pw = secret::enqueue(move || pw_slot_r.read()).await??;
    anyhow::ensure!(got_pw.as_deref() == Some("BakPw!2026"), "恢复后钥匙串密码丢失");
    let mem_copy = app.update(cx, |app, _| app.settings.copy_on_select)?;
    let disk_copy = store::Settings::open(&store::data_dir()).copy_on_select;
    anyhow::ensure!(!mem_copy && !disk_copy, "恢复后的偏好设置未持久化到 settings.json");

    // 3. 验证「合并」模式保留新加的本地主机
    app.update(cx, |app, _| {
        app.hosts.remove(restored.id)?;
        app.hosts.put(Host {
            id: 0,
            name: "local-new".into(),
            addr: "192.0.2.231".into(),
            port: 22,
            user: "ops".into(),
            group: DEFAULT_GROUP.into(),
            ..host.clone()
        })?;
        anyhow::Ok(())
    })??;

    app.update_in(cx, |app, window, cx| {
        app.open_import(window, cx);
        app.switch_import_tab(ImportTab::Backup, window, cx);
        app.switch_backup_mode(BackupMode::Restore, window, cx);
        app.load_restore_backup_path(bak_path.clone(), window, cx);
    })?;
    wait(cx, "读取 .vtbak 摘要（合并）", 10, |cx| {
        app.update(cx, |app, _| match &app.dialog {
            Some(Dialog::Import(st)) if st.restore_summary.is_some() => Some(()),
            _ => None,
        })
        .ok()?
    })
    .await?;
    app.update_in(cx, |app, window, cx| {
        if let Some(Dialog::Import(st)) = &mut app.dialog {
            st.restore_strategy = RestoreStrategy::Merge;
            st.restore_pass.update(cx, |i, cx| i.set_value("BackupPass!2026", window, cx));
        }
        app.submit_restore_backup(window, cx);
    })?;
    wait(cx, "合并恢复 .vtbak", 15, |cx| {
        app.update(cx, |app, _| app.dialog.is_none().then_some(())).ok()?
    })
    .await?;

    app.update(cx, |app, _| {
        let names: Vec<&str> = app.hosts.hosts().iter().map(|h| h.name.as_str()).collect();
        anyhow::ensure!(names.contains(&"bak-origin"), "合并恢复丢了备份主机: {names:?}");
        anyhow::ensure!(names.contains(&"local-new"), "合并恢复丢了本地新增主机: {names:?}");
        anyhow::Ok(())
    })??;

    // 还原测试前主机、设置与清理临时密钥
    let pw_slot_clean = Slot::of(&restored);
    let _ = secret::enqueue(move || pw_slot_clean.delete()).await;
    app.update(cx, |app, _| {
        app.settings.copy_on_select = orig_copy_on_select;
        let _ = app.settings.save(&store::data_dir());
        let (groups, hosts, proxies, forwards) = orig_backup;
        app.hosts.replace_all(groups, hosts, proxies, forwards)?;
        anyhow::Ok(())
    })??;
    let _ = fs::remove_dir_all(&dir);
    pass(
        "v12-vtbak-roundtrip",
        "本地 .vtbak 加密导出、摘要校验、覆盖恢复与合并恢复全部通过",
    );
    Ok(())
}

/// 停在 v1.2 第 3 批的指定画面给人截图审查。
pub async fn pose(app: &App_, cx: &mut Cx, hold: &str, _id: usize, host: &Host) -> anyhow::Result<()> {
    let dir = std::env::temp_dir().join(format!("vt-st3-pose-{}", std::process::id()));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir)?;

    let seed_sample_workspace = |cx: &mut Cx| -> anyhow::Result<()> {
        app.update(cx, |app, _| {
            let bastion = app.hosts.put(Host {
                id: 0,
                name: "生产跳板机".into(),
                addr: "bastion.example.com".into(),
                port: 22,
                user: "ops".into(),
                group: "生产环境".into(),
                protocol: Protocol::Ssh,
                ..host.clone()
            })?;
            app.hosts.put(Host {
                id: 0,
                name: "Web 服务器".into(),
                addr: "web.example.com".into(),
                port: 22,
                user: "ops".into(),
                group: "生产环境".into(),
                protocol: Protocol::Ssh,
                ..host.clone()
            })?;
            app.hosts.put(Host {
                id: 0,
                name: "核心库主节点".into(),
                addr: "10.0.24.15".into(),
                port: 22,
                user: "ops".into(),
                group: "生产环境".into(),
                protocol: Protocol::Ssh,
                ssh: Some(SshOptions {
                    jump_id: Some(bastion.id),
                    ..Default::default()
                }),
                ..host.clone()
            })?;
            app.hosts.put(Host {
                id: 0,
                name: "测试网关".into(),
                addr: "198.51.100.18".into(),
                port: 2222,
                user: "dev".into(),
                group: "测试环境".into(),
                protocol: Protocol::Ssh,
                ..host.clone()
            })?;
            app.hosts.put(Host {
                id: 0,
                name: "办公交换机".into(),
                addr: "192.0.2.88".into(),
                port: 23,
                user: String::new(),
                group: "网络设备".into(),
                protocol: Protocol::Telnet,
                ..host.clone()
            })?;
            app.hosts.put_proxy(Proxy {
                id: 0,
                name: "内网 SOCKS5".into(),
                kind: ProxyKind::Socks5,
                addr: "192.0.2.2".into(),
                port: 1080,
                user: "ops".into(),
                has_password: false,
            })?;
            app.hosts.put_forward(ForwardRule {
                id: 0,
                name: "MySQL 隧道".into(),
                host_id: bastion.id,
                kind: ForwardKind::Local,
                bind_addr: "127.0.0.1".into(),
                bind_port: 13306,
                target_addr: "10.0.24.15".into(),
                target_port: 3306,
            })?;
            anyhow::Ok(())
        })?
    };

    let write_pose_csv = || -> anyhow::Result<std::path::PathBuf> {
        let p = dir.join("migration_export.csv");
        fs::write(
            &p,
            "名称,地址,端口,用户,分组,认证,密钥路径,跳板机,密码\n\
             堡垒机节点,gateway.example.com,22,ops,生产环境,password,,,ExamplePw#1\n\
             业务库主节点,10.0.24.25,22,ops,生产环境,password,,生产跳板机,\n\
             缓存节点-01,192.0.2.31,22,app,生产环境,key,~/.ssh/id_ed25519,,\n\
             灰度网关,198.51.100.28,2222,dev,测试环境,password,,,ExamplePw#2\n\
             Web 服务器,web.example.com,22,ops,生产环境,password,,,\n",
        )?;
        Ok(p)
    };

    match hold {
        "v12-batch3-import-zh" | "v12-batch3-win" => {
            seed_sample_workspace(cx)?;
            let csv = write_pose_csv()?;
            app.update_in(cx, |app, window, cx| {
                crate::i18n::apply_language(Lang::ZhCn, cx);
                apply_theme(ThemeId::Cloud, cx);
                app.show(None, window, cx);
                app.open_import(window, cx);
                app.switch_import_source(ImportSource::Csv, cx);
                app.load_import_path(csv, window, cx);
            })?;
            wait(cx, "等待导入预览", 10, |cx| {
                app.update(cx, |app, _| match &app.dialog {
                    Some(Dialog::Import(st)) if !st.loading && !st.items.is_empty() => Some(()),
                    _ => None,
                })
                .ok()?
            })
            .await?;
        }
        "v12-batch3-backup-dark" => {
            seed_sample_workspace(cx)?;
            app.update_in(cx, |app, window, cx| {
                crate::i18n::apply_language(Lang::ZhCn, cx);
                apply_theme(ThemeId::Deepsea, cx);
                app.show(None, window, cx);
                app.open_import(window, cx);
                app.switch_import_tab(ImportTab::Backup, window, cx);
                if let Some(Dialog::Import(st)) = &mut app.dialog {
                    st.export_pass.update(cx, |i, cx| i.set_value(POSE_PASSPHRASE, window, cx));
                    st.export_pass_confirm
                        .update(cx, |i, cx| i.set_value(POSE_PASSPHRASE, window, cx));
                }
            })?;
        }
        "v12-batch3-restore-dark" => {
            seed_sample_workspace(cx)?;
            let (payload, _) = app.update(cx, |app, _| app.snapshot_local_for_export(false))?;
            let bak = dir.join("violetterm-2026-12.vtbak");
            let env = backup::seal_vtbak(&payload, POSE_PASSPHRASE, true)
                .map_err(|e| anyhow::anyhow!(e))?;
            backup::write_vtbak_atomic(&bak, &env).map_err(|e| anyhow::anyhow!(e))?;
            app.update_in(cx, |app, window, cx| {
                crate::i18n::apply_language(Lang::ZhCn, cx);
                apply_theme(ThemeId::Deepsea, cx);
                app.show(None, window, cx);
                app.open_import(window, cx);
                app.switch_import_tab(ImportTab::Backup, window, cx);
                app.switch_backup_mode(BackupMode::Restore, window, cx);
                app.load_restore_backup_path(bak, window, cx);
                if let Some(Dialog::Import(st)) = &mut app.dialog {
                    st.restore_pass.update(cx, |i, cx| i.set_value(POSE_PASSPHRASE, window, cx));
                }
            })?;
            wait(cx, "等待备份摘要", 10, |cx| {
                app.update(cx, |app, _| match &app.dialog {
                    Some(Dialog::Import(st)) if st.restore_summary.is_some() => Some(()),
                    _ => None,
                })
                .ok()?
            })
            .await?;
        }
        "v12-batch3-import-en" => {
            seed_sample_workspace(cx)?;
            let ssh_dir = dir.join("ssh");
            fs::create_dir_all(ssh_dir.join("conf.d"))?;
            fs::write(
                ssh_dir.join("conf.d/jump.conf"),
                "Host bastion\n  HostName bastion.example.com\n  User ops\n  ForwardAgent yes\n",
            )?;
            let cfg = ssh_dir.join("config");
            fs::write(
                &cfg,
                "Include conf.d/*.conf\n\
                 Host prod-db-2\n  HostName 10.0.24.25\n  User ops\n  ProxyJump bastion\n\
                 Host cache-01\n  HostName 192.0.2.31\n  User app\n  IdentityFile ~/.ssh/id_ed25519\n\
                 Host web-server\n  HostName web.example.com\n  User ops\n",
            )?;
            app.update_in(cx, |app, window, cx| {
                crate::i18n::apply_language(Lang::En, cx);
                apply_theme(ThemeId::Cloud, cx);
                app.show(None, window, cx);
                app.open_import(window, cx);
                app.load_import_path(cfg, window, cx);
            })?;
            wait(cx, "wait EN import preview", 10, |cx| {
                app.update(cx, |app, _| match &app.dialog {
                    Some(Dialog::Import(st)) if !st.loading && !st.items.is_empty() => Some(()),
                    _ => None,
                })
                .ok()?
            })
            .await?;
        }
        _ => {}
    }
    pause(cx, 600).await;
    Ok(())
}
