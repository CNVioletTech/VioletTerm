//! 统一「导入与本地备份」向导弹窗：
//! - 标签 1：多软件一键搬家（OpenSSH 安全 Include/ProxyJump、FinalShell、Xshell、MobaXterm、标准 CSV），
//!   只读用户主动选定的文件/目录，解析出的密码和 TOTP 只进系统钥匙串，绝不落盘 JSON 或打印日志。
//! - 标签 2：本地端到端加密备份与恢复（`.vtbak`，Argon2id + AES-256-GCM，无需登录即可离线跨机迁移）。

use super::{
    dialogs::{field, problem, title},
    form::Choice,
    *,
};
use crate::{
    backup::{self, VtbakEnvelope, VtbakSummary},
    copy,
    i18n::{self, Lang},
    migrate::{self, ImportBatch, ImportCandidate, ImportSource, JumpSpec},
    secret::{self, Slot},
    ssh_config::ParsedHost,
    store::{self, Auth, DEFAULT_GROUP, Host, Protocol},
    sync_crypto::{self, SyncedSecret},
    theme::{self, Palette},
};
use gpui::{Div, FontWeight, PathPromptOptions};
use gpui_component::{
    Sizable as _, WindowExt as _,
    checkbox::Checkbox,
    notification::{Notification, NotificationType},
    select::Select,
};
use std::{
    collections::HashSet,
    path::PathBuf,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
};
use zeroize::Zeroizing;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(super) enum ImportTab {
    #[default]
    Migrate,
    Backup,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(super) enum BackupMode {
    #[default]
    Export,
    Restore,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(super) enum RestoreStrategy {
    #[default]
    Merge,
    Replace,
}

pub(super) struct ImportItem {
    /// 与既有 selftest 和 OpenSSH 预览兼容的字段视图。
    #[cfg_attr(not(feature = "selftest"), allow(dead_code))]
    pub host: ParsedHost,
    pub candidate: ImportCandidate,
    pub selected: bool,
}

pub(super) struct ImportState {
    pub tab: ImportTab,
    pub source: ImportSource,
    pub file: Option<SharedString>,
    pub items: Vec<ImportItem>,
    pub group: Choice,
    /// `None` 表示「保持原分组」（无源分组时落回 `fallback_group`）。
    pub group_keys: Vec<Option<String>>,
    pub fallback_group: String,
    pub skipped_wildcards: usize,
    pub skipped_includes: usize,
    pub expanded_includes: usize,
    pub skipped_unsupported: usize,
    pub decrypted_passwords: usize,
    pub failed_passwords: usize,
    pub notes: Vec<SharedString>,
    pub truncated: bool,
    pub error: Option<SharedString>,
    pub loading: bool,

    // 本地加密备份（.vtbak）
    pub backup_mode: BackupMode,
    pub include_secrets: bool,
    pub export_pass: Entity<InputState>,
    pub export_pass_confirm: Entity<InputState>,
    pub export_error: Option<SharedString>,
    pub exporting: bool,
    pub restore_summary: Option<VtbakSummary>,
    pub restore_env: Option<VtbakEnvelope>,
    pub restore_strategy: RestoreStrategy,
    pub restore_secrets: bool,
    pub restore_pass: Entity<InputState>,
    pub restore_error: Option<SharedString>,
    pub restore_loading: bool,
    pub restoring: bool,
    pub cancel_flag: Arc<AtomicBool>,

    pick_task: Option<Task<()>>,
    load_task: Option<Task<()>>,
    restore_load_task: Option<Task<()>>,
    backup_task: Option<Task<()>>,
}

impl ImportState {
    pub fn clear_sensitive(&mut self, window: &mut Window, cx: &mut App) {
        self.cancel_flag.store(true, Ordering::Relaxed);
        self.export_pass.update(cx, |i, cx| i.set_value("", window, cx));
        self.export_pass_confirm
            .update(cx, |i, cx| i.set_value("", window, cx));
        self.restore_pass.update(cx, |i, cx| i.set_value("", window, cx));
    }

    pub fn is_backup_busy(&self) -> bool {
        self.exporting || self.restoring || self.restore_loading
    }

    pub fn selected_count(&self) -> usize {
        self.items.iter().filter(|item| item.selected).count()
    }

    pub fn new_group_count(&self, existing_groups: &[(String, usize)]) -> usize {
        let existing: HashSet<&str> = existing_groups.iter().map(|(g, _)| g.as_str()).collect();
        let mut added = HashSet::new();
        for item in &self.items {
            if !item.selected {
                continue;
            }
            if let Some(g) = item.candidate.source_group.as_deref()
                && !existing.contains(g)
            {
                added.insert(g);
            }
        }
        added.len()
    }
}

impl AppView {
    pub(super) fn open_import(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.has_modal() {
            return;
        }
        self.menu = None;
        self.unlocking = None;
        let fallback_group = match &self.filter {
            Filter::Group(name) => name.clone(),
            _ => DEFAULT_GROUP.into(),
        };
        let mut group_keys: Vec<Option<String>> = vec![None];
        let mut group_labels: Vec<SharedString> = vec![
            i18n::tr("保持原分组（自动新建）", "Keep original groups").into(),
        ];
        for (name, _) in self.hosts.groups() {
            group_labels.push(i18n::group_label(&name).to_string().into());
            group_keys.push(Some(name));
        }
        let group = Self::choice(group_labels, 0, window, cx);
        let export_pass = Self::input(
            i18n::tr("至少 10 位口令", "At least 10 characters"),
            "",
            true,
            window,
            cx,
        );
        let export_pass_confirm = Self::input(
            i18n::tr("再次输入口令", "Repeat passphrase"),
            "",
            true,
            window,
            cx,
        );
        let restore_pass = Self::input(
            i18n::tr("输入导出时设置的口令", "Enter backup passphrase"),
            "",
            true,
            window,
            cx,
        );

        self.dialog = Some(Dialog::Import(ImportState {
            tab: ImportTab::Migrate,
            source: ImportSource::OpenSsh,
            file: None,
            items: Vec::new(),
            group,
            group_keys,
            fallback_group,
            skipped_wildcards: 0,
            skipped_includes: 0,
            expanded_includes: 0,
            skipped_unsupported: 0,
            decrypted_passwords: 0,
            failed_passwords: 0,
            notes: Vec::new(),
            truncated: false,
            error: None,
            loading: false,
            backup_mode: BackupMode::Export,
            include_secrets: false,
            export_pass,
            export_pass_confirm,
            export_error: None,
            exporting: false,
            restore_summary: None,
            restore_env: None,
            restore_strategy: RestoreStrategy::Merge,
            restore_secrets: false,
            restore_pass,
            restore_error: None,
            restore_loading: false,
            restoring: false,
            cancel_flag: Arc::new(AtomicBool::new(false)),
            pick_task: None,
            load_task: None,
            restore_load_task: None,
            backup_task: None,
        }));
        window.focus(&self.dialog_focus, cx);
        cx.notify();
    }

    pub(super) fn switch_import_tab(&mut self, tab: ImportTab, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(Dialog::Import(state)) = &mut self.dialog {
            if state.is_backup_busy() || state.tab == tab {
                return;
            }
            state.clear_sensitive(window, cx);
            state.cancel_flag = Arc::new(AtomicBool::new(false));
            state.tab = tab;
            cx.notify();
        }
    }

    pub(super) fn switch_import_source(&mut self, source: ImportSource, cx: &mut Context<Self>) {
        if let Some(Dialog::Import(state)) = &mut self.dialog {
            if state.is_backup_busy() || state.source == source {
                return;
            }
            state.source = source;
            state.file = None;
            state.items.clear();
            state.skipped_wildcards = 0;
            state.skipped_includes = 0;
            state.expanded_includes = 0;
            state.skipped_unsupported = 0;
            state.decrypted_passwords = 0;
            state.failed_passwords = 0;
            state.notes.clear();
            state.truncated = false;
            state.error = None;
            state.loading = false;
            state.load_task = None;
            cx.notify();
        }
    }

    pub(super) fn switch_backup_mode(&mut self, mode: BackupMode, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(Dialog::Import(state)) = &mut self.dialog {
            if state.is_backup_busy() || state.backup_mode == mode {
                return;
            }
            state.clear_sensitive(window, cx);
            state.cancel_flag = Arc::new(AtomicBool::new(false));
            state.backup_mode = mode;
            state.export_error = None;
            state.restore_error = None;
            cx.notify();
        }
    }

    pub(super) fn choose_import_files(&mut self, directories: bool, window: &mut Window, cx: &mut Context<Self>) {
        let multiple = !directories
            && matches!(
                &self.dialog,
                Some(Dialog::Import(state)) if state.source.allow_multiple_files()
            );
        let chosen = cx.prompt_for_paths(PathPromptOptions {
            files: !directories,
            directories,
            multiple,
            prompt: None,
        });
        let task = cx.spawn_in(window, async move |this, cx| {
            let Ok(Ok(Some(paths))) = chosen.await else {
                return;
            };
            if paths.is_empty() {
                return;
            }
            let _ = this.update_in(cx, |this, window, cx| {
                this.load_import_paths(paths, window, cx)
            });
        });
        if let Some(Dialog::Import(state)) = &mut self.dialog {
            state.pick_task = Some(task);
        }
    }

    #[cfg_attr(not(feature = "selftest"), allow(dead_code))]
    pub(super) fn load_import_path(
        &mut self,
        path: PathBuf,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.load_import_paths(vec![path], window, cx);
    }

    pub(super) fn load_import_paths(
        &mut self,
        paths: Vec<PathBuf>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(Dialog::Import(state)) = &mut self.dialog else {
            return;
        };
        let source = state.source;
        let label = if paths.len() == 1 {
            let p = &paths[0];
            let base = p
                .file_name()
                .and_then(|s| s.to_str())
                .map(ToString::to_string)
                .unwrap_or_else(|| p.display().to_string());
            if p.is_dir() { format!("{base}/") } else { base }
        } else {
            match i18n::live() {
                Lang::ZhCn => format!("{} 个文件", paths.len()),
                Lang::En => format!("{} files", paths.len()),
            }
        };
        state.file = Some(label.into());
        state.items.clear();
        state.skipped_wildcards = 0;
        state.skipped_includes = 0;
        state.expanded_includes = 0;
        state.skipped_unsupported = 0;
        state.decrypted_passwords = 0;
        state.failed_passwords = 0;
        state.notes.clear();
        state.truncated = false;
        state.loading = true;
        state.error = None;
        state.load_task = None;
        cx.notify();

        let existing = self.hosts.hosts().to_vec();
        let bg = cx
            .background_executor()
            .spawn(async move { migrate::load_for_source(source, &paths, &existing) });
        let load_task = cx.spawn_in(window, async move |this, cx| {
            let result = bg.await;
            let _ = this.update(cx, |this, cx| {
                let Some(Dialog::Import(state)) = &mut this.dialog else {
                    return;
                };
                state.loading = false;
                state.load_task = None;
                match result {
                    Ok(batch) => apply_import_batch(state, batch),
                    Err(err) => {
                        state.items.clear();
                        state.error = Some(format!("{err:#}").into());
                    }
                }
                cx.notify();
            });
        });
        if let Some(Dialog::Import(state)) = &mut self.dialog {
            state.load_task = Some(load_task);
        }
    }

    pub(super) fn toggle_import_item(&mut self, index: usize, cx: &mut Context<Self>) {
        if let Some(Dialog::Import(state)) = &mut self.dialog
            && let Some(item) = state.items.get_mut(index)
        {
            item.selected = !item.selected;
            cx.notify();
        }
    }

    pub(super) fn toggle_import_all(&mut self, cx: &mut Context<Self>) {
        if let Some(Dialog::Import(state)) = &mut self.dialog {
            let select_all = state.selected_count() < state.items.len();
            for item in &mut state.items {
                item.selected = select_all;
            }
            cx.notify();
        }
    }

    pub(super) fn submit_import(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(Dialog::Import(state)) = &mut self.dialog else {
            return;
        };
        if state.loading {
            return;
        }
        if let Some(why) = &self.broken {
            state.error = Some(
                match i18n::live() {
                    Lang::ZhCn => format!("现在不能保存：{why}"),
                    Lang::En => format!("Cannot save right now: {why}"),
                }
                .into(),
            );
            cx.notify();
            return;
        }
        let target_override = state
            .group
            .read(cx)
            .selected_index(cx)
            .and_then(|at| state.group_keys.get(at.row).cloned())
            .flatten();
        let fallback_group = state.fallback_group.clone();
        let selected_items: Vec<(ImportCandidate, String)> = state
            .items
            .iter()
            .filter(|item| item.selected)
            .map(|item| {
                let grp = target_override
                    .clone()
                    .or_else(|| item.candidate.source_group.clone())
                    .unwrap_or_else(|| fallback_group.clone());
                (item.candidate.clone(), grp)
            })
            .collect();
        if selected_items.is_empty() {
            state.error = Some(
                i18n::tr("先勾选至少一台要导入的主机", "Select at least one host to import")
                    .into(),
            );
            cx.notify();
            return;
        }

        let pending_meta: Vec<(Option<JumpSpec>, Option<Zeroizing<String>>, Option<Zeroizing<String>>)> =
            selected_items
                .iter()
                .map(|(c, _)| (c.jump_spec.clone(), c.password.clone(), c.totp.clone()))
                .collect();
        let hosts: Vec<Host> = selected_items
            .into_iter()
            .map(|(c, grp)| c.into_host(grp))
            .collect();

        let added = match self.hosts.put_many(hosts) {
            Ok(added) => added,
            Err(err) => {
                if let Some(Dialog::Import(state)) = &mut self.dialog {
                    state.error = Some(
                        match i18n::live() {
                            Lang::ZhCn => format!("没存下来：{err}"),
                            Lang::En => format!("Failed to save: {err}"),
                        }
                        .into(),
                    );
                }
                cx.notify();
                return;
            }
        };

        // 解析并绑定跳板链（优先匹配本次新建的同名 SSH 主机，再匹配库里已有主机）。
        let existing_ssh: Vec<(u64, String, String, u16, String)> = self
            .hosts
            .hosts()
            .iter()
            .filter(|h| h.protocol == Protocol::Ssh && !added.iter().any(|a| a.id == h.id))
            .map(|h| {
                (
                    h.id,
                    h.name.clone(),
                    store::normalize_addr(&h.addr).to_ascii_lowercase(),
                    h.port,
                    h.user.clone(),
                )
            })
            .collect();
        let added_ssh: Vec<(u64, String, String, u16, String)> = added
            .iter()
            .filter(|h| h.protocol == Protocol::Ssh)
            .map(|h| {
                (
                    h.id,
                    h.name.clone(),
                    store::normalize_addr(&h.addr).to_ascii_lowercase(),
                    h.port,
                    h.user.clone(),
                )
            })
            .collect();
        let mut jump_links: Vec<(u64, u64)> = Vec::new();
        let mut skipped_jumps = 0usize;
        let mut secret_writes: Vec<(Slot, Zeroizing<String>)> = Vec::new();

        for (saved_host, (jump_spec, pw, totp)) in added.iter().zip(pending_meta.into_iter()) {
            if let Some(spec) = jump_spec {
                let target_id = added_ssh
                    .iter()
                    .chain(existing_ssh.iter())
                    .find_map(|(id, name, addr, port, user)| {
                        if *id == saved_host.id {
                            return None;
                        }
                        let matched = match &spec {
                            JumpSpec::Name(want) => name == want,
                            JumpSpec::Endpoint {
                                addr: want_addr,
                                port: want_port,
                                user: want_user,
                            } => {
                                addr == want_addr
                                    && port == want_port
                                    && want_user.as_deref().is_none_or(|u| user == u)
                            }
                        };
                        matched.then_some(*id)
                    });
                if let Some(jid) = target_id {
                    jump_links.push((saved_host.id, jid));
                } else {
                    skipped_jumps += 1;
                }
            }
            let allow_pw_slot = matches!(saved_host.protocol, Protocol::Rdp)
                || (matches!(saved_host.protocol, Protocol::Ssh | Protocol::Sftp)
                    && matches!(&saved_host.auth, Auth::Password));
            if let Some(val) = pw
                && !val.is_empty()
                && saved_host.remember
                && allow_pw_slot
            {
                secret_writes.push((Slot::of(saved_host), val));
            }
            if let Some(val) = totp
                && !val.is_empty()
                && matches!(saved_host.protocol, Protocol::Ssh | Protocol::Sftp)
                && saved_host.ssh_opts().has_totp
            {
                secret_writes.push((Slot::of_totp(saved_host), val));
            }
        }

        let jump_count = jump_links.len();
        if !jump_links.is_empty() {
            let _ = self.hosts.bind_imported_jumps(&jump_links);
        }
        let secret_count = secret_writes.len();
        if !secret_writes.is_empty() {
            // 同步入队确保 FIFO 严格先于后续连接或读钥匙串动作执行。
            let rx = secret::enqueue(move || {
                let mut bad = 0usize;
                for (slot, val) in secret_writes {
                    if slot.write(&val).is_err() {
                        bad += 1;
                    }
                }
                bad
            });
            cx.spawn_in(window, async move |_, cx| {
                let failed = rx.await.unwrap_or(secret_count);
                if failed > 0 {
                    let _ = cx.update(|window, cx| {
                        let msg = match i18n::live() {
                            Lang::ZhCn => format!("有 {failed} 项导入凭据未能写入系统钥匙串，请在连接时重新输入。"),
                            Lang::En => format!("{failed} imported secret(s) failed to save to the OS keychain."),
                        };
                        window.push_notification(
                            Notification::new()
                                .message(msg)
                                .with_type(NotificationType::Warning),
                            cx,
                        );
                    });
                }
            })
            .detach();
        }

        let count = added.len();
        self.dialog = None;
        self.filter = match target_override {
            Some(ref grp) if grp != DEFAULT_GROUP => Filter::Group(grp.clone()),
            _ => Filter::All,
        };
        let msg = match i18n::live() {
            Lang::ZhCn => {
                let mut parts = vec![format!("已导入 {count} 台主机")];
                if jump_count > 0 {
                    parts.push(format!("绑定 {jump_count} 条跳板链"));
                }
                if skipped_jumps > 0 {
                    parts.push(format!("{skipped_jumps} 条跳板未找到或未勾选"));
                }
                if secret_count > 0 {
                    parts.push(format!("正在写入 {secret_count} 项凭据至系统钥匙串"));
                }
                parts.join("，")
            }
            Lang::En => {
                let mut parts = vec![format!("Imported {}", i18n::count_hosts_word(count))];
                if jump_count > 0 {
                    parts.push(format!("linked {jump_count} jump chain(s)"));
                }
                if skipped_jumps > 0 {
                    parts.push(format!("{skipped_jumps} jump link(s) skipped"));
                }
                if secret_count > 0 {
                    parts.push(format!("saving {secret_count} secret(s) to OS keychain"));
                }
                parts.join(", ")
            }
        };
        window.push_notification(
            Notification::new()
                .message(msg)
                .with_type(NotificationType::Success),
            cx,
        );
        self.show(None, window, cx);
    }

    // -----------------------------------------------------------------------
    // 本地加密备份（.vtbak）导出与恢复
    // -----------------------------------------------------------------------

    pub(super) fn trigger_export_backup(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(Dialog::Import(state)) = &mut self.dialog else {
            return;
        };
        if state.is_backup_busy() {
            return;
        }
        let pass = Zeroizing::new(state.export_pass.read(cx).value().to_string());
        let confirm = Zeroizing::new(state.export_pass_confirm.read(cx).value().to_string());
        if let Err(err) = sync_crypto::validate_new_passphrase(&pass) {
            state.export_error = Some(err.into());
            cx.notify();
            return;
        }
        if *pass != *confirm {
            state.export_error = Some(
                i18n::tr("两次输入的备份口令不一致", "Passphrases do not match").into(),
            );
            cx.notify();
            return;
        }
        state.export_error = None;
        let dir = dirs::desktop_dir()
            .or_else(dirs::home_dir)
            .unwrap_or_else(|| PathBuf::from("."));
        let chosen = cx.prompt_for_new_path(&dir, Some("violetterm-backup.vtbak"));
        let task = cx.spawn_in(window, async move |this, cx| {
            let Ok(Ok(Some(mut path))) = chosen.await else {
                return;
            };
            if path.extension().is_none() {
                path.set_extension("vtbak");
            }
            let _ = this.update_in(cx, |this, window, cx| {
                this.export_vtbak_to_path(path, window, cx);
            });
        });
        if let Some(Dialog::Import(state)) = &mut self.dialog {
            state.pick_task = Some(task);
        }
    }

    pub(super) fn export_vtbak_to_path(
        &mut self,
        path: PathBuf,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(Dialog::Import(state)) = &mut self.dialog else {
            return;
        };
        if state.is_backup_busy() {
            return;
        }
        let pass = Zeroizing::new(state.export_pass.read(cx).value().to_string());
        let confirm = Zeroizing::new(state.export_pass_confirm.read(cx).value().to_string());
        if let Err(err) = sync_crypto::validate_new_passphrase(&pass) {
            state.export_error = Some(err.into());
            cx.notify();
            return;
        }
        if *pass != *confirm {
            state.export_error = Some(
                i18n::tr("两次输入的备份口令不一致", "Passphrases do not match").into(),
            );
            cx.notify();
            return;
        }
        let include_secrets = state.include_secrets;
        let cancel_flag = Arc::new(AtomicBool::new(false));
        state.cancel_flag = cancel_flag.clone();
        state.export_error = None;
        state.exporting = true;
        cx.notify();

        let (local_base, secret_refs) = self.snapshot_local_for_export(include_secrets);
        let bg = cx.background_executor().clone();
        let task = cx.spawn_in(window, async move |this, cx| {
            let mut payload = local_base;
            if include_secrets {
                let collected = secret::enqueue(move || {
                    let mut out = Vec::new();
                    for r in secret_refs {
                        if let Ok(Some(val)) = r.to_slot().read()
                            && !val.is_empty()
                        {
                            out.push(SyncedSecret { target: r, value: val });
                        }
                    }
                    out
                })
                .await
                .unwrap_or_default();
                payload.secrets = Some(collected);
            }
            if cancel_flag.load(Ordering::Relaxed) {
                return;
            }
            let write_path = path.clone();
            let cancel_bg = cancel_flag.clone();
            let result = bg
                .spawn(async move {
                    let env = backup::seal_vtbak(&payload, &pass, include_secrets)?;
                    if cancel_bg.load(Ordering::Relaxed) {
                        return Err(i18n::tr("导出已取消", "Export cancelled").into());
                    }
                    backup::write_vtbak_atomic(&write_path, &env)?;
                    Ok::<usize, String>(env.host_count)
                })
                .await;
            let _ = this.update_in(cx, |this, window, cx| {
                let Some(Dialog::Import(state)) = &mut this.dialog else {
                    return;
                };
                state.exporting = false;
                state.backup_task = None;
                match result {
                    Ok(host_count) => {
                        state.clear_sensitive(window, cx);
                        let name = path
                            .file_name()
                            .and_then(|s| s.to_str())
                            .unwrap_or("violetterm-backup.vtbak");
                        let msg = match i18n::live() {
                            Lang::ZhCn => format!("已导出加密备份 {name}（{host_count} 台主机）"),
                            Lang::En => format!("Exported encrypted backup {name} ({host_count} hosts)"),
                        };
                        this.dialog = None;
                        window.push_notification(
                            Notification::new()
                                .message(msg)
                                .with_type(NotificationType::Success),
                            cx,
                        );
                    }
                    Err(err) => {
                        state.export_error = Some(err.into());
                    }
                }
                cx.notify();
            });
        });
        if let Some(Dialog::Import(state)) = &mut self.dialog {
            state.backup_task = Some(task);
        }
    }

    pub(super) fn choose_restore_file(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(Dialog::Import(state)) = &mut self.dialog {
            if state.is_backup_busy() {
                return;
            }
        } else {
            return;
        }
        let chosen = cx.prompt_for_paths(PathPromptOptions {
            files: true,
            directories: false,
            multiple: false,
            prompt: None,
        });
        let task = cx.spawn_in(window, async move |this, cx| {
            let Ok(Ok(Some(paths))) = chosen.await else {
                return;
            };
            let Some(path) = paths.into_iter().next() else {
                return;
            };
            let _ = this.update_in(cx, |this, window, cx| {
                this.load_restore_backup_path(path, window, cx)
            });
        });
        if let Some(Dialog::Import(state)) = &mut self.dialog {
            state.pick_task = Some(task);
        }
    }

    pub(super) fn load_restore_backup_path(
        &mut self,
        path: PathBuf,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(Dialog::Import(state)) = &mut self.dialog else {
            return;
        };
        if state.is_backup_busy() {
            return;
        }
        state.restore_error = None;
        state.restore_summary = None;
        state.restore_env = None;
        state.restore_secrets = false;
        state.restore_loading = true;
        let bg = cx
            .background_executor()
            .spawn(async move { backup::inspect_vtbak_file(&path) });
        let task = cx.spawn_in(window, async move |this, cx| {
            let result = bg.await;
            let _ = this.update(cx, |this, cx| {
                let Some(Dialog::Import(state)) = &mut this.dialog else {
                    return;
                };
                state.restore_loading = false;
                state.restore_load_task = None;
                match result {
                    Ok((summary, env)) => {
                        state.restore_summary = Some(summary);
                        state.restore_env = Some(env);
                    }
                    Err(err) => {
                        state.restore_error = Some(err.into());
                    }
                }
                cx.notify();
            });
        });
        state.restore_load_task = Some(task);
        cx.notify();
    }

    pub(super) fn submit_restore_backup(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(Dialog::Import(state)) = &mut self.dialog else {
            return;
        };
        if state.is_backup_busy() {
            return;
        }
        let Some(env) = state.restore_env.clone() else {
            state.restore_error = Some(
                i18n::tr("请先选择一个 .vtbak 备份包", "Select a .vtbak backup file first").into(),
            );
            cx.notify();
            return;
        };
        let pass = Zeroizing::new(state.restore_pass.read(cx).value().to_string());
        if pass.is_empty() {
            state.restore_error = Some(
                i18n::tr("请输入备份加密主口令", "Enter the backup passphrase").into(),
            );
            cx.notify();
            return;
        }
        let strategy = state.restore_strategy;
        let write_secrets = state.restore_secrets && env.includes_secrets;
        state.restore_error = None;
        state.restoring = true;
        cx.notify();

        let (local_base, local_refs) = self.snapshot_local_for_export(
            strategy == RestoreStrategy::Merge && write_secrets,
        );
        let bg = cx.background_executor().clone();
        let task = cx.spawn_in(window, async move |this, cx| {
            let mut local_payload = local_base;
            if strategy == RestoreStrategy::Merge && write_secrets {
                let read_res = secret::enqueue(move || -> Result<Vec<SyncedSecret>, String> {
                    let mut out = Vec::new();
                    for r in local_refs {
                        match r.to_slot().read() {
                            Ok(Some(val)) if !val.is_empty() => {
                                out.push(SyncedSecret { target: r, value: val });
                            }
                            Ok(_) => {}
                            Err(err) => {
                                return Err(match i18n::live() {
                                    Lang::ZhCn => format!("读取本机钥匙串失败，已中止合并恢复以免覆盖已有密码：{err}"),
                                    Lang::En => format!("Failed to read local keychain; merge aborted to protect existing secrets: {err}"),
                                });
                            }
                        }
                    }
                    Ok(out)
                })
                .await;
                match read_res {
                    Ok(Ok(collected)) => local_payload.secrets = Some(collected),
                    Ok(Err(err)) => {
                        let _ = this.update(cx, |this, cx| {
                            if let Some(Dialog::Import(state)) = &mut this.dialog {
                                state.restoring = false;
                                state.backup_task = None;
                                state.restore_error = Some(err.into());
                            }
                            cx.notify();
                        });
                        return;
                    }
                    Err(_) => {
                        let _ = this.update(cx, |this, cx| {
                            if let Some(Dialog::Import(state)) = &mut this.dialog {
                                state.restoring = false;
                                state.backup_task = None;
                                state.restore_error = Some(
                                    i18n::tr("系统钥匙串队列不可用，已中止合并恢复", "Keychain queue unavailable; merge aborted").into(),
                                );
                            }
                            cx.notify();
                        });
                        return;
                    }
                }
            }
            let result = bg
                .spawn(async move {
                    let backup_payload = backup::open_vtbak(&env, &pass)?;
                    let final_payload = match strategy {
                        RestoreStrategy::Merge => {
                            let mut merged = sync_crypto::merge_payloads(
                                &local_payload,
                                &backup_payload,
                                write_secrets,
                            );
                            // 本地合并恢复始终保留本机偏好设置与已有凭据，仅补齐缺失条目。
                            merged.settings = local_payload.settings.clone();
                            if write_secrets {
                                let mut by_ref: std::collections::HashMap<_, _> = merged
                                    .secrets
                                    .take()
                                    .unwrap_or_default()
                                    .into_iter()
                                    .map(|s| (s.target.clone(), s))
                                    .collect();
                                if let Some(local_secs) = local_payload.secrets {
                                    for s in local_secs {
                                        by_ref.insert(s.target.clone(), s);
                                    }
                                }
                                merged.secrets = Some(by_ref.into_values().collect());
                            }
                            merged
                        }
                        RestoreStrategy::Replace => backup_payload,
                    };
                    Ok::<_, String>(final_payload)
                })
                .await;
            let _ = this.update_in(cx, |this, window, cx| {
                let payload = match result {
                    Ok(p) => p,
                    Err(err) => {
                        if let Some(Dialog::Import(state)) = &mut this.dialog {
                            state.restoring = false;
                            state.backup_task = None;
                            state.restore_error = Some(err.into());
                        }
                        cx.notify();
                        return;
                    }
                };
                if let Err(err) = this.apply_payload_with_secrets(&payload, write_secrets, window, cx) {
                    if let Some(Dialog::Import(state)) = &mut this.dialog {
                        state.restoring = false;
                        state.backup_task = None;
                        state.restore_error = Some(err.into());
                    }
                    cx.notify();
                    return;
                }
                if let Some(Dialog::Import(state)) = &mut this.dialog {
                    state.clear_sensitive(window, cx);
                }
                let host_count = this.hosts.hosts().len();
                this.dialog = None;
                let msg = match i18n::live() {
                    Lang::ZhCn => format!("备份已恢复，当前共 {host_count} 台主机（原数据已自动快照）"),
                    Lang::En => format!("Backup restored ({host_count} hosts total; previous data backed up)"),
                };
                window.push_notification(
                    Notification::new()
                        .message(msg)
                        .with_type(NotificationType::Success),
                    cx,
                );
                this.show(None, window, cx);
            });
        });
        if let Some(Dialog::Import(state)) = &mut self.dialog {
            state.backup_task = Some(task);
        }
    }

    // -----------------------------------------------------------------------
    // 渲染（对齐 v1.2 草稿 #4 与 #5）
    // -----------------------------------------------------------------------

    pub(super) fn import_dialog(&self, state: &ImportState, cx: &mut Context<Self>) -> Div {
        let p = theme::current(cx);
        let head_icon = match state.tab {
            ImportTab::Migrate => "upload",
            ImportTab::Backup => "archive-restore",
        };
        let is_migrate = state.tab == ImportTab::Migrate;
        let tab_bar = {
            let tab_pill = |id: &'static str, icon_name: &'static str, label: &'static str, active: bool, target: ImportTab| {
                let fg = if active { p.primary } else { p.text_2 };
                let bg = if active {
                    if p.is_dark { p.active } else { p.card }
                } else {
                    p.tile
                };
                let border = if active {
                    if p.is_dark { p.primary } else { p.control_line }
                } else {
                    p.tile
                };
                row()
                    .id(id)
                    .flex_1()
                    .h(px(32.))
                    .rounded(px(7.))
                    .justify_center()
                    .gap(px(6.))
                    .bg(rgb(bg))
                    .border_1()
                    .border_color(rgb(border))
                    .cursor_pointer()
                    .child(icon(icon_name, 14., fg))
                    .child(
                        text(label, 12.5, fg).font_weight(if active {
                            FontWeight::SEMIBOLD
                        } else {
                            FontWeight::NORMAL
                        }),
                    )
                    .on_click(cx.listener(move |this, _, window, cx| {
                        this.switch_import_tab(target, window, cx)
                    }))
            };
            row()
                .h(px(40.))
                .p(px(3.))
                .gap(px(4.))
                .rounded(px(10.))
                .bg(rgb(p.tile))
                .border_1()
                .border_color(rgb(p.line))
                .child(tab_pill(
                    "import-tab-migrate",
                    "upload",
                    i18n::tr("从其他软件导入", "Import from Apps"),
                    is_migrate,
                    ImportTab::Migrate,
                ))
                .child(tab_pill(
                    "import-tab-backup",
                    "archive-restore",
                    i18n::tr("本地加密备份 (.vtbak)", "Encrypted Backup (.vtbak)"),
                    !is_migrate,
                    ImportTab::Backup,
                ))
        };

        let body = if is_migrate {
            self.render_migrate_tab(p, state, cx)
        } else {
            self.render_backup_tab(p, state, cx)
        };

        dialog(p, 652.)
            .p(px(24.))
            .gap(px(14.))
            .child(
                row()
                    .justify_between()
                    .child(
                        row()
                            .gap(px(8.))
                            .child(icon(head_icon, 18., p.primary))
                            .child(title(p, i18n::tr("导入与本地备份", "Import & Backup"))),
                    )
                    .child(clickable(p, icon_button(p, "close-import", "x", 17.)).on_click(
                        cx.listener(|this, _, window, cx| this.close_dialog(window, cx)),
                    )),
            )
            .child(tab_bar)
            .child(body)
    }

    fn render_migrate_tab(&self, p: &Palette, state: &ImportState, cx: &mut Context<Self>) -> Div {
        let picked = state.selected_count();
        let total = state.items.len();
        let all_on = total > 0 && picked == total;
        let hover = p.active;
        let keep_original = state
            .group
            .read(cx)
            .selected_index(cx)
            .is_none_or(|at| at.row == 0);
        let new_groups = if keep_original {
            state.new_group_count(&self.hosts.groups())
        } else {
            0
        };

        let source_pills = row()
            .gap(px(7.))
            .flex_wrap()
            .children(ImportSource::ALL.into_iter().map(|src| {
                let active = state.source == src;
                let bg = if active { p.active } else { p.control };
                let border = if active { p.primary } else { p.control_line };
                let fg = if active { p.primary } else { p.text_2 };
                row()
                    .id(SharedString::from(format!("import-src-{}", src.short_label())))
                    .h(px(28.))
                    .px(px(11.))
                    .gap(px(5.))
                    .rounded(px(7.))
                    .bg(rgb(bg))
                    .border_1()
                    .border_color(rgb(border))
                    .cursor_pointer()
                    .hover(move |style| style.bg(rgb(hover)))
                    .when(active, |this| this.child(icon("check", 12., p.primary)))
                    .child(
                        text(src.label(), 12., fg).font_weight(if active {
                            FontWeight::MEDIUM
                        } else {
                            FontWeight::NORMAL
                        }),
                    )
                    .on_click(cx.listener(move |this, _, _, cx| {
                        this.switch_import_source(src, cx)
                    }))
            }));

        let picker_label = match &state.file {
            Some(name) if state.loading => match i18n::live() {
                Lang::ZhCn => format!("正在解析 {name}…"),
                Lang::En => format!("Parsing {name}…"),
            },
            Some(name) => match i18n::live() {
                Lang::ZhCn => format!("已选择：{name}（解析 {total} 台）"),
                Lang::En => format!("Selected: {name} ({total} found)"),
            },
            None => match state.source {
                ImportSource::OpenSsh => i18n::tr("选择 OpenSSH 配置文件…", "Choose OpenSSH Config…").into(),
                ImportSource::FinalShell => i18n::tr("选择 FinalShell conn 目录或 JSON 文件…", "Choose FinalShell Folder or JSON…").into(),
                ImportSource::Xshell => i18n::tr("选择 Xshell Sessions 目录或 .xsh 文件…", "Choose Xshell Folder or .xsh…").into(),
                ImportSource::MobaXterm => i18n::tr("选择 MobaXterm .mxtsessions / .ini 文件…", "Choose .mxtsessions / .ini…").into(),
                ImportSource::Csv => i18n::tr("选择 CSV 主机清单文件…", "Choose CSV File…").into(),
            },
        };

        let picker_box = row()
            .h(px(44.))
            .px(px(14.))
            .gap(px(10.))
            .rounded(px(9.))
            .border_1()
            .border_color(rgb(p.control_line))
            .bg(rgb(p.tile))
            .child(icon(
                if state.source.supports_dir() { "folder" } else { "file-text" },
                16.,
                p.primary,
            ))
            .child(
                text(picker_label, 12.5, p.text)
                    .flex_1()
                    .min_w_0()
                    .truncate()
                    .font_weight(FontWeight::MEDIUM),
            )
            .when(state.source.supports_dir(), |this| {
                this.child(
                    button("import-pick-dir", i18n::tr("选择目录…", "Folder…"))
                        .height(28.)
                        .on_click(cx.listener(|this, _, window, cx| {
                            this.choose_import_files(true, window, cx)
                        }))
                        .build(p),
                )
            })
            .child(
                button(
                    "choose-ssh-config",
                    if state.source.supports_dir() {
                        i18n::tr("选择文件…", "Files…")
                    } else if state.file.is_some() {
                        i18n::tr("重新选择…", "Change…")
                    } else {
                        i18n::tr("选择文件…", "Browse…")
                    },
                )
                .height(28.)
                .on_click(cx.listener(|this, _, window, cx| {
                    this.choose_import_files(false, window, cx)
                }))
                .build(p),
            );

        col()
            .gap(px(11.))
            .child(source_pills)
            .child(picker_box)
            .child(text(state.source.hint(), 11.5, p.text_3))
            .child(
                row()
                    .px(px(12.))
                    .py(px(8.))
                    .gap(px(8.))
                    .rounded(px(8.))
                    .bg(rgb(p.ok_soft))
                    .border_1()
                    .border_color(rgb(p.line))
                    .child(icon("shield-check", 14., p.ok_text))
                    .child(
                        text(
                            i18n::tr(
                                "识别到的已保存密码与二步验证密钥将直接迁入本机系统钥匙串，绝不写入任何明文配置或日志。",
                                "Recovered passwords and 2FA secrets go straight into your OS keychain—never plaintext files or logs.",
                            ),
                            11.5,
                            p.ok_text,
                        )
                        .flex_1()
                        .min_w_0(),
                    ),
            )
            .children(problem(p, &state.error))
            .when(!state.items.is_empty(), |this| {
                this.child(
                    col()
                        .rounded(px(9.))
                        .border_1()
                        .border_color(rgb(p.line))
                        .bg(rgb(p.control))
                        .overflow_hidden()
                        .child(
                            row()
                                .h(px(30.))
                                .px(px(12.))
                                .gap(px(10.))
                                .bg(rgb(p.tile))
                                .border_b_1()
                                .border_color(rgb(p.line))
                                .child(
                                    Checkbox::new("import-toggle-all")
                                        .checked(all_on)
                                        .small()
                                        .on_click(cx.listener(|this, _, _, cx| {
                                            this.toggle_import_all(cx)
                                        })),
                                )
                                .child(
                                    text(i18n::tr("主机名称", "Name"), 11., p.text_3)
                                        .w(px(120.))
                                        .flex_none(),
                                )
                                .child(
                                    text(i18n::tr("协议与地址", "Protocol & Endpoint"), 11., p.text_3)
                                        .flex_1()
                                        .min_w_0(),
                                )
                                .child(
                                    text(i18n::tr("迁移说明", "Notes"), 11., p.text_3)
                                        .w(px(140.))
                                        .flex_none(),
                                )
                                .child(
                                    text(i18n::tr("目标分组", "Group"), 11., p.text_3)
                                        .w(px(82.))
                                        .flex_none(),
                                ),
                        )
                        .child(
                            col()
                                .id("import-list")
                                .max_h(px(232.))
                                .overflow_y_scroll()
                                .children(state.items.iter().enumerate().map(|(index, item)| {
                                    let c = &item.candidate;
                                    let row_bg = if index % 2 == 0 { p.control } else { p.row_alt };
                                    let endpoint = match c.protocol {
                                        Protocol::Serial => format!("Serial · {}", c.addr),
                                        Protocol::Telnet => format!("Telnet · {}:{}", c.addr, c.port),
                                        Protocol::Rdp => format!("RDP · {}@{}:{}", c.user, c.addr, c.port),
                                        Protocol::Sftp => format!("SFTP · {}@{}:{}", c.user, c.addr, c.port),
                                        Protocol::Ssh => format!("SSH · {}@{}:{}", c.user, c.addr, c.port),
                                    };
                                    let target_grp = c
                                        .source_group
                                        .as_deref()
                                        .map(ToString::to_string)
                                        .unwrap_or_else(|| i18n::group_label(&state.fallback_group).to_string());
                                    let note_badge = if c.duplicate {
                                        row()
                                            .h(px(20.))
                                            .px(px(7.))
                                            .rounded(px(5.))
                                            .bg(rgb(p.badge))
                                            .child(text(
                                                i18n::tr("已存在，自动跳过", "Exists, skipped"),
                                                10.5,
                                                p.text_3,
                                            ))
                                    } else if let Some(ref jl) = c.jump_label {
                                        row()
                                            .h(px(20.))
                                            .px(px(7.))
                                            .gap(px(4.))
                                            .rounded(px(5.))
                                            .bg(rgb(p.tint_purple.0))
                                            .child(icon("route", 10.5, p.tint_purple.1))
                                            .child(
                                                text(
                                                    match i18n::live() {
                                                        Lang::ZhCn => format!("跳板 → {jl}"),
                                                        Lang::En => format!("Jump → {jl}"),
                                                    },
                                                    10.5,
                                                    p.tint_purple.1,
                                                )
                                                .truncate(),
                                            )
                                    } else if c.password.is_some() {
                                        row()
                                            .h(px(20.))
                                            .px(px(7.))
                                            .gap(px(4.))
                                            .rounded(px(5.))
                                            .bg(rgb(p.tint_blue.0))
                                            .child(icon("key-round", 10.5, p.tint_blue.1))
                                            .child(text(
                                                i18n::tr("密码 → 系统钥匙串", "Password → Keychain"),
                                                10.5,
                                                p.tint_blue.1,
                                            ))
                                    } else if matches!(c.auth, Auth::Agent) {
                                        row()
                                            .h(px(20.))
                                            .px(px(7.))
                                            .gap(px(4.))
                                            .rounded(px(5.))
                                            .bg(rgb(p.badge))
                                            .child(icon("key-round", 10.5, p.text_2))
                                            .child(text("SSH Agent", 10.5, p.text_2))
                                    } else if matches!(c.auth, Auth::Key(_)) {
                                        row()
                                            .h(px(20.))
                                            .px(px(7.))
                                            .gap(px(4.))
                                            .rounded(px(5.))
                                            .bg(rgb(p.badge))
                                            .child(icon("file-lock", 10.5, p.text_2))
                                            .child(text(
                                                i18n::tr("密钥文件", "Key File"),
                                                10.5,
                                                p.text_2,
                                            ))
                                    } else {
                                        row()
                                            .h(px(20.))
                                            .px(px(7.))
                                            .gap(px(4.))
                                            .rounded(px(5.))
                                            .bg(rgb(p.badge))
                                            .child(icon("lock", 10.5, p.text_2))
                                            .child(text(
                                                if c.auto_added_jump {
                                                    i18n::tr("自动补全跳板", "Auto jump hop")
                                                } else {
                                                    i18n::tr("密码认证", "Password")
                                                },
                                                10.5,
                                                p.text_2,
                                            ))
                                    };
                                    row()
                                        .id(("import-row", index))
                                        .flex_none()
                                        .h(px(38.))
                                        .px(px(12.))
                                        .gap(px(10.))
                                        .bg(rgb(row_bg))
                                        .border_b_1()
                                        .border_color(rgb(p.tile))
                                        .cursor_pointer()
                                        .on_click(cx.listener(move |this, _, _, cx| {
                                            this.toggle_import_item(index, cx)
                                        }))
                                        .child(
                                            Checkbox::new(("import-cb", index))
                                                .checked(item.selected)
                                                .small()
                                                .on_click(cx.listener(move |this, _, _, cx| {
                                                    cx.stop_propagation();
                                                    this.toggle_import_item(index, cx)
                                                })),
                                        )
                                        .child(
                                            text(
                                                c.name.clone(),
                                                12.,
                                                if c.duplicate { p.text_3 } else { p.text },
                                            )
                                            .w(px(120.))
                                            .flex_none()
                                            .font_weight(FontWeight::MEDIUM)
                                            .truncate(),
                                        )
                                        .child(
                                            text(endpoint, 11., p.text_3)
                                                .flex_1()
                                                .min_w_0()
                                                .truncate(),
                                        )
                                        .child(
                                            row().w(px(140.)).flex_none().child(note_badge),
                                        )
                                        .child(
                                            text(target_grp, 11., p.text_2)
                                                .w(px(82.))
                                                .flex_none()
                                                .truncate(),
                                        )
                                })),
                        ),
                )
                .when(state.truncated, |this| {
                    this.child(text(copy::get().import_truncated, 11.5, p.warn_text))
                })
                .when(state.expanded_includes > 0 || state.skipped_includes > 0 || state.skipped_wildcards > 0 || state.skipped_unsupported > 0, |this| {
                    let mut parts = Vec::new();
                    if state.expanded_includes > 0 {
                        parts.push(match i18n::live() {
                            Lang::ZhCn => format!("已安全展开 {} 个 Include 文件", state.expanded_includes),
                            Lang::En => format!("Expanded {} safe Include file(s)", state.expanded_includes),
                        });
                    }
                    if state.skipped_includes > 0 {
                        parts.push(match i18n::live() {
                            Lang::ZhCn => format!("跳过 {} 条不安全/未匹配 Include", state.skipped_includes),
                            Lang::En => format!("Skipped {} unsafe/missing Include(s)", state.skipped_includes),
                        });
                    }
                    if state.skipped_wildcards > 0 {
                        parts.push(match i18n::live() {
                            Lang::ZhCn => format!("合并 {} 个通配符 Host 块", state.skipped_wildcards),
                            Lang::En => format!("Merged {} wildcard block(s)", state.skipped_wildcards),
                        });
                    }
                    if state.skipped_unsupported > 0 {
                        parts.push(match i18n::live() {
                            Lang::ZhCn => format!("忽略 {} 个暂不支持的协议项", state.skipped_unsupported),
                            Lang::En => format!("Ignored {} unsupported protocol item(s)", state.skipped_unsupported),
                        });
                    }
                    this.child(text(parts.join(" · "), 11., p.text_3))
                })
                .children(state.notes.iter().map(|n| text(n.clone(), 11., p.warn_text)))
            })
            .child(
                row()
                    .mt(px(4.))
                    .gap(px(10.))
                    .child(text(i18n::tr("目标分组", "Target Group"), 12., p.text_3).flex_none())
                    .child(
                        div()
                            .flex_none()
                            .w(px(210.))
                            .h(px(32.))
                            .child(Select::new(&state.group).h(px(32.)).text_size(px(12.))),
                    )
                    .when(new_groups > 0, |this| {
                        this.child(text(
                            match i18n::live() {
                                Lang::ZhCn => format!("（新建 {new_groups} 组）"),
                                Lang::En => format!("(+{new_groups} new)"),
                            },
                            11.,
                            p.text_3,
                        ))
                    })
                    .child(div().flex_1())
                    .child(
                        button("import-cancel", i18n::tr("取消", "Cancel"))
                            .on_click(cx.listener(|this, _, window, cx| this.close_dialog(window, cx)))
                            .build(p),
                    )
                    .child(if picked > 0 && !state.loading {
                        let label = match i18n::live() {
                            Lang::ZhCn => format!("导入已选 {picked} 台主机"),
                            Lang::En => format!("Import {picked} Selected"),
                        };
                        button("import-submit", label)
                            .primary()
                            .on_click(cx.listener(|this, _, window, cx| {
                                this.submit_import(window, cx)
                            }))
                            .build(p)
                    } else {
                        button("import-submit", i18n::tr("导入所选主机", "Import Selected"))
                            .build(p)
                    }),
            )
    }

    fn render_backup_tab(&self, p: &Palette, state: &ImportState, cx: &mut Context<Self>) -> Div {
        let is_export = state.backup_mode == BackupMode::Export;
        let sub_bar = {
            let sub_pill = |id: &'static str, icon_name: &'static str, label: &'static str, active: bool, mode: BackupMode| {
                let fg = if active { p.primary } else { p.text_2 };
                row()
                    .id(id)
                    .h(px(30.))
                    .px(px(12.))
                    .gap(px(5.))
                    .rounded(px(7.))
                    .bg(rgb(if active { p.active } else { p.control }))
                    .border_1()
                    .border_color(rgb(if active { p.primary } else { p.control_line }))
                    .cursor_pointer()
                    .child(icon(icon_name, 13., fg))
                    .child(
                        text(label, 12., fg).font_weight(if active {
                            FontWeight::MEDIUM
                        } else {
                            FontWeight::NORMAL
                        }),
                    )
                    .on_click(cx.listener(move |this, _, window, cx| {
                        this.switch_backup_mode(mode, window, cx)
                    }))
            };
            row()
                .gap(px(8.))
                .child(sub_pill(
                    "backup-mode-export",
                    "download",
                    i18n::tr("导出加密备份", "Export Backup"),
                    is_export,
                    BackupMode::Export,
                ))
                .child(sub_pill(
                    "backup-mode-restore",
                    "upload",
                    i18n::tr("从备份包恢复", "Restore from Backup"),
                    !is_export,
                    BackupMode::Restore,
                ))
        };

        let body = if is_export {
            self.render_backup_export(p, state, cx)
        } else {
            self.render_backup_restore(p, state, cx)
        };

        col().gap(px(12.)).child(sub_bar).child(body)
    }

    fn render_backup_export(&self, p: &Palette, state: &ImportState, cx: &mut Context<Self>) -> Div {
        let host_count = self.hosts.hosts().len();
        let group_count = self.hosts.groups().len();
        let proxy_count = self.hosts.proxies().len();
        let jump_count = self
            .hosts
            .hosts()
            .iter()
            .filter(|h| h.ssh_opts().jump_id.is_some())
            .count();
        let fwd_count = self.hosts.forwards().len();
        let shortcut_count = self.shortcuts.list().len();

        let stat_card = |icon_name: &'static str, tint: (u32, u32), label: &'static str, val: String| {
            row()
                .flex_1()
                .h(px(58.))
                .px(px(12.))
                .gap(px(10.))
                .rounded(px(9.))
                .bg(rgb(p.tile))
                .border_1()
                .border_color(rgb(p.line))
                .child(
                    row()
                        .size(px(32.))
                        .flex_none()
                        .justify_center()
                        .rounded(px(8.))
                        .bg(rgb(tint.0))
                        .child(icon(icon_name, 16., tint.1)),
                )
                .child(
                    col()
                        .gap(px(1.))
                        .child(text(label, 11., p.text_3))
                        .child(
                            text(val, 13., p.text).font_weight(FontWeight::SEMIBOLD),
                        ),
                )
        };

        col()
            .gap(px(11.))
            .child(text(
                i18n::tr("本次打包范围", "Included in this backup"),
                12.,
                p.text_2,
            ))
            .child(
                col()
                    .gap(px(8.))
                    .child(
                        row()
                            .gap(px(8.))
                            .child(stat_card(
                                "server",
                                p.tint_blue,
                                i18n::tr("主机与分组", "Hosts & Groups"),
                                match i18n::live() {
                                    Lang::ZhCn => format!("{host_count} 台 / {group_count} 组"),
                                    Lang::En => format!("{host_count} hosts / {group_count} groups"),
                                },
                            ))
                            .child(stat_card(
                                "route",
                                p.tint_purple,
                                i18n::tr("跳板与代理", "Jumps & Proxies"),
                                match i18n::live() {
                                    Lang::ZhCn => format!("{proxy_count} 条代理 / {jump_count} 条跳板"),
                                    Lang::En => format!("{proxy_count} proxies / {jump_count} jumps"),
                                },
                            )),
                    )
                    .child(
                        row()
                            .gap(px(8.))
                            .child(stat_card(
                                "layers",
                                p.tint_green,
                                i18n::tr("端口转发规则", "Port Forwards"),
                                match i18n::live() {
                                    Lang::ZhCn => format!("{fwd_count} 条"),
                                    Lang::En => format!("{fwd_count} rule(s)"),
                                },
                            ))
                            .child(stat_card(
                                "settings",
                                p.tint_orange,
                                i18n::tr("快捷命令与偏好设置", "Snippets & Settings"),
                                match i18n::live() {
                                    Lang::ZhCn => format!("已包含（{shortcut_count} 条命令）"),
                                    Lang::En => format!("Included ({shortcut_count} snippets)"),
                                },
                            )),
                    ),
            )
            .child(
                row()
                    .id("backup-include-secrets")
                    .px(px(12.))
                    .py(px(10.))
                    .gap(px(10.))
                    .rounded(px(9.))
                    .bg(rgb(p.tile))
                    .border_1()
                    .border_color(rgb(p.line))
                    .cursor_pointer()
                    .on_click(cx.listener(|this, _, _, cx| {
                        if let Some(Dialog::Import(state)) = &mut this.dialog {
                            state.include_secrets = !state.include_secrets;
                            cx.notify();
                        }
                    }))
                    .child(
                        Checkbox::new("backup-include-secrets-cb")
                            .checked(state.include_secrets)
                            .on_click(cx.listener(|this, _, _, cx| {
                                cx.stop_propagation();
                                if let Some(Dialog::Import(state)) = &mut this.dialog {
                                    state.include_secrets = !state.include_secrets;
                                    cx.notify();
                                }
                            })),
                    )
                    .child(
                        col()
                            .flex_1()
                            .gap(px(2.))
                            .child(
                                text(
                                    i18n::tr(
                                        "同时打包系统钥匙串中的登录密码与 2FA 密钥",
                                        "Also include saved passwords & 2FA secrets from OS keychain",
                                    ),
                                    12.5,
                                    p.text,
                                )
                                .font_weight(FontWeight::MEDIUM),
                            )
                            .child(text(
                                i18n::tr(
                                    "默认仅导出连接配置；勾选后全部凭据也将使用下方主口令进行端到端加密封存。",
                                    "Off by default. When enabled, credentials are encrypted end-to-end with the passphrase below.",
                                ),
                                11.,
                                p.text_3,
                            )),
                    ),
            )
            .child(
                col()
                    .gap(px(6.))
                    .child(
                        row()
                            .justify_between()
                            .child(text(
                                i18n::tr("备份加密主口令", "Backup Passphrase"),
                                12.5,
                                p.text,
                            ))
                            .child(
                                row()
                                    .h(px(20.))
                                    .px(px(7.))
                                    .gap(px(4.))
                                    .rounded(px(5.))
                                    .bg(rgb(p.ok_soft))
                                    .child(icon("lock", 11., p.ok_text))
                                    .child(text("Argon2id + AES-256-GCM", 10.5, p.ok_text)),
                            ),
                    )
                    .child(gpui::Styled::h(gpui_component::input::Input::new(&state.export_pass), px(36.)).text_size(px(13.)).mask_toggle()),
            )
            .child(field(
                p,
                i18n::tr("确认备份主口令", "Confirm Passphrase"),
                &state.export_pass_confirm,
                true,
            ))
            .children(problem(p, &state.export_error))
            .child(
                row()
                    .px(px(12.))
                    .py(px(8.))
                    .gap(px(8.))
                    .rounded(px(8.))
                    .bg(rgb(p.warn_soft))
                    .child(icon("triangle-alert", 14., p.warn_text))
                    .child(
                        text(
                            i18n::tr(
                                "备份文件（.vtbak）全程在本机离线加密生成，不经过任何云端；忘记主口令将无法解密恢复，请务必牢记。",
                                "The .vtbak file is encrypted 100% locally offline. If you forget the passphrase, it cannot be recovered.",
                            ),
                            11.5,
                            p.warn_text,
                        )
                        .flex_1()
                        .min_w_0(),
                    ),
            )
            .child(
                row()
                    .mt(px(2.))
                    .justify_between()
                    .child(text(
                        i18n::tr(
                            "无需注册登录即可跨电脑离线迁移",
                            "No account required for offline migration",
                        ),
                        11.5,
                        p.text_3,
                    ))
                    .child(
                        row()
                            .gap(px(10.))
                            .child(
                                button("export-cancel", i18n::tr("取消", "Cancel"))
                                    .on_click(cx.listener(|this, _, window, cx| {
                                        this.close_dialog(window, cx)
                                    }))
                                    .build(p),
                            )
                            .child(
                                button(
                                    "export-submit",
                                    if state.exporting {
                                        i18n::tr("正在加密导出…", "Encrypting…")
                                    } else {
                                        i18n::tr("导出 .vtbak 备份包…", "Export .vtbak…")
                                    },
                                )
                                .icon("download")
                                .primary()
                                .on_click(cx.listener(|this, _, window, cx| {
                                    this.trigger_export_backup(window, cx)
                                }))
                                .build(p),
                            ),
                    ),
            )
    }

    fn render_backup_restore(&self, p: &Palette, state: &ImportState, cx: &mut Context<Self>) -> Div {
        let is_merge = state.restore_strategy == RestoreStrategy::Merge;
        let picker_label = match &state.restore_summary {
            Some(s) => match i18n::live() {
                Lang::ZhCn => format!("{}（{} 台主机 / {} 组）", s.file_name, s.host_count, s.group_count),
                Lang::En => format!("{} ({} hosts / {} groups)", s.file_name, s.host_count, s.group_count),
            },
            None => i18n::tr("选择 .vtbak 备份文件…", "Choose .vtbak backup file…").into(),
        };
        let strategy_pill = |id: &'static str, label: &'static str, active: bool, s: RestoreStrategy| {
            let fg = if active { p.primary } else { p.text_2 };
            row()
                .id(id)
                .flex_1()
                .h(px(34.))
                .justify_center()
                .rounded(px(8.))
                .bg(rgb(if active { p.active } else { p.control }))
                .border_1()
                .border_color(rgb(if active { p.primary } else { p.control_line }))
                .cursor_pointer()
                .child(
                    text(label, 12.5, fg).font_weight(if active {
                        FontWeight::MEDIUM
                    } else {
                        FontWeight::NORMAL
                    }),
                )
                .on_click(cx.listener(move |this, _, _, cx| {
                    if let Some(Dialog::Import(st)) = &mut this.dialog {
                        st.restore_strategy = s;
                        cx.notify();
                    }
                }))
        };

        col()
            .gap(px(11.))
            .child(
                row()
                    .h(px(46.))
                    .px(px(14.))
                    .gap(px(10.))
                    .rounded(px(9.))
                    .border_1()
                    .border_color(rgb(p.control_line))
                    .bg(rgb(p.tile))
                    .child(icon("archive-restore", 16., p.primary))
                    .child(
                        text(picker_label, 12.5, p.text)
                            .flex_1()
                            .min_w_0()
                            .truncate()
                            .font_weight(FontWeight::MEDIUM),
                    )
                    .child(
                        button("restore-pick-file", i18n::tr("选择备份…", "Browse…"))
                            .height(28.)
                            .on_click(cx.listener(|this, _, window, cx| {
                                this.choose_restore_file(window, cx)
                            }))
                            .build(p),
                    ),
            )
            .when_some(state.restore_summary.as_ref(), |this, s| {
                let kb = (s.size_bytes as f64 / 1024.0).max(0.1);
                let ts_label = jiff::Timestamp::from_second(s.exported_at as i64)
                    .ok()
                    .map(|t| {
                        let dt = t.to_zoned_datetime(jiff::tz::TimeZone::system());
                        format!("{:04}-{:02}-{:02} {:02}:{:02}", dt.year(), dt.month(), dt.day(), dt.hour(), dt.minute())
                    })
                    .unwrap_or_default();
                let sec_label = if s.includes_secrets {
                    i18n::tr("含加密凭据", "Includes encrypted secrets")
                } else {
                    i18n::tr("仅配置（不含密码）", "Config only (no secrets)")
                };
                this.child(
                    row()
                        .px(px(12.))
                        .py(px(8.))
                        .gap(px(10.))
                        .rounded(px(8.))
                        .bg(rgb(p.tile))
                        .border_1()
                        .border_color(rgb(p.line))
                        .child(icon("circle-check", 14., p.ok_text))
                        .child(text(
                            match i18n::live() {
                                Lang::ZhCn => format!(
                                    "校验通过：{kb:.1} KB · {ts_label} · {} 台主机 · {} 组 · {sec_label}",
                                    s.host_count, s.group_count
                                ),
                                Lang::En => format!(
                                    "Valid: {kb:.1} KB · {ts_label} · {} hosts · {} groups · {sec_label}",
                                    s.host_count, s.group_count
                                ),
                            },
                            11.5,
                            p.text_2,
                        )),
                )
            })
            .child(
                col()
                    .gap(px(6.))
                    .child(text(i18n::tr("恢复方式", "Restore Mode"), 12., p.text_2))
                    .child(
                        row()
                            .gap(px(8.))
                            .child(strategy_pill(
                                "restore-merge",
                                i18n::tr("合并到本机（保留新增项）", "Merge with local"),
                                is_merge,
                                RestoreStrategy::Merge,
                            ))
                            .child(strategy_pill(
                                "restore-replace",
                                i18n::tr("覆盖替换本机配置", "Replace local config"),
                                !is_merge,
                                RestoreStrategy::Replace,
                            )),
                    ),
            )
            .when(
                state
                    .restore_summary
                    .as_ref()
                    .is_some_and(|s| s.includes_secrets),
                |this| {
                    this.child(
                        row()
                            .id("restore-include-secrets")
                            .px(px(12.))
                            .py(px(8.))
                            .gap(px(8.))
                            .rounded(px(8.))
                            .bg(rgb(p.tile))
                            .border_1()
                            .border_color(rgb(p.line))
                            .cursor_pointer()
                            .on_click(cx.listener(|this, _, _, cx| {
                                if let Some(Dialog::Import(st)) = &mut this.dialog {
                                    st.restore_secrets = !st.restore_secrets;
                                    cx.notify();
                                }
                            }))
                            .child(
                                Checkbox::new("restore-include-secrets-cb")
                                    .checked(state.restore_secrets)
                                    .on_click(cx.listener(|this, _, _, cx| {
                                        cx.stop_propagation();
                                        if let Some(Dialog::Import(st)) = &mut this.dialog {
                                            st.restore_secrets = !st.restore_secrets;
                                            cx.notify();
                                        }
                                    })),
                            )
                            .child(text(
                                i18n::tr(
                                    "同时恢复备份包内的登录密码与 2FA 密钥到本机系统钥匙串",
                                    "Also restore saved passwords & 2FA secrets to OS keychain",
                                ),
                                12.,
                                p.text,
                            )),
                    )
                },
            )
            .child(field(
                p,
                i18n::tr("备份解密主口令", "Backup Passphrase"),
                &state.restore_pass,
                true,
            ))
            .children(problem(p, &state.restore_error))
            .child(
                row()
                    .px(px(12.))
                    .py(px(8.))
                    .gap(px(8.))
                    .rounded(px(8.))
                    .bg(rgb(if is_merge { p.ok_soft } else { p.warn_soft }))
                    .child(icon(
                        if is_merge { "shield-check" } else { "triangle-alert" },
                        14.,
                        if is_merge { p.ok_text } else { p.warn_text },
                    ))
                    .child(
                        text(
                            if is_merge {
                                i18n::tr(
                                    "恢复前会自动在本地 sync-backups/ 生成一份快照；合并模式会保留本机已有主机和分组。",
                                    "A local snapshot is saved to sync-backups/ before applying. Merge preserves existing local hosts.",
                                )
                            } else {
                                i18n::tr(
                                    "覆盖模式会替换本机全部主机、分组、代理与转发规则（会先停用旧转发并自动创建快照）。",
                                    "Replace overwrites local hosts, groups, proxies, and forwards (old tunnels stop first and a snapshot is saved).",
                                )
                            },
                            11.5,
                            if is_merge { p.ok_text } else { p.warn_text },
                        )
                        .flex_1()
                        .min_w_0(),
                    ),
            )
            .child(
                row()
                    .mt(px(2.))
                    .justify_end()
                    .gap(px(10.))
                    .child(
                        button("restore-cancel", i18n::tr("取消", "Cancel"))
                            .on_click(cx.listener(|this, _, window, cx| {
                                this.close_dialog(window, cx)
                            }))
                            .build(p),
                    )
                    .child(
                        button(
                            "restore-submit",
                            if state.restoring {
                                i18n::tr("正在解密恢复…", "Restoring…")
                            } else {
                                i18n::tr("解密并恢复备份", "Decrypt & Restore")
                            },
                        )
                        .icon("archive-restore")
                        .primary()
                        .on_click(cx.listener(|this, _, window, cx| {
                            this.submit_restore_backup(window, cx)
                        }))
                        .build(p),
                    ),
            )
    }
}

fn apply_import_batch(state: &mut ImportState, batch: ImportBatch) {
    state.skipped_wildcards = batch.skipped_wildcards;
    state.skipped_includes = batch.skipped_includes;
    state.expanded_includes = batch.expanded_includes;
    state.skipped_unsupported = batch.skipped_unsupported;
    state.decrypted_passwords = batch.decrypted_passwords;
    state.failed_passwords = batch.failed_passwords;
    state.truncated = batch.truncated;
    state.notes = batch.notes.into_iter().map(Into::into).collect();
    state.items = batch
        .candidates
        .into_iter()
        .map(|candidate| {
            let host = candidate.to_parsed_compat();
            let selected = !candidate.duplicate;
            ImportItem { host, candidate, selected }
        })
        .collect();
    state.error = if state.items.is_empty() {
        Some(copy::get().import_empty.into())
    } else {
        None
    };
}
