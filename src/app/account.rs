//! 个人中心与端到端加密云同步界面：
//! - 账号登录 / 注册（支持自定义开源自建同步服务端与连通性检测）
//! - 个人中心云同步总览（版本、状态、已同步配置清单、可选密钥库开关、自动同步开关）
//! - 设置 / 修改同步主口令（带强度条与不可找回提醒）与新设备解锁（含忘记主口令二次确认重建）
//! - 同步冲突处理（智能合并 / 以云端为准 / 以本机为准，覆盖本机前自动留本地备份）

use super::*;
use crate::{
    copy,
    secret::{self, Slot},
    store::data_dir,
    sync::{self, HealthInfo, PutVaultBody, PutVaultOutcome, RemoteVault, SyncError, VaultMeta},
    sync_crypto::{
        self, DerivedKey, KdfParams, PAYLOAD_SCHEMA, PassphraseStrength, SecretRef, SyncPayload,
        SyncedSecret, SyncedSettings,
    },
    theme::{self, CHIP_BLUE, CHIP_PURPLE, ON_PRIMARY, Palette},
    ui::apply_theme,
};
use gpui::{AnyElement, Div, FontWeight, Stateful, img};
use gpui_component::{
    Sizable as _, WindowExt as _,
    checkbox::Checkbox,
    input::Input,
    notification::{Notification, NotificationType},
    spinner::Spinner,
    switch::Switch,
};
use std::time::{SystemTime, UNIX_EPOCH};
use tokio::task::AbortHandle;
use zeroize::Zeroizing;

/// 保存在进程内存里的当前已登录同步会话（令牌与派生密钥在锁定/退出时自动零化）。
pub(super) struct SyncSession {
    pub server_url: String,
    pub email: String,
    pub token: Zeroizing<String>,
    pub unlocked: Option<DerivedKey>,
    pub remote_meta: Option<VaultMeta>,
    /// 后台检查发现云端有更新或冲突时置为 true，在顶栏标提示点。
    pub attention: bool,
    /// 当前账号在同步服务端上的云端 AI 额度与可用模型快照。
    pub ai_quota: Option<sync::CloudAiQuota>,
}

fn merge_ai_quota(
    prev: Option<sync::CloudAiQuota>,
    next: Option<sync::CloudAiQuota>,
) -> Option<sync::CloudAiQuota> {
    match (prev, next) {
        (Some(old), Some(mut fresh)) => {
            if fresh.recent.is_empty() && !old.recent.is_empty() {
                fresh.recent = old.recent;
            }
            Some(fresh)
        }
        (old, None) => old,
        (None, fresh) => fresh,
    }
}

#[derive(Clone, Debug)]
pub(super) enum HealthState {
    Checking,
    Online {
        latency_ms: u128,
        allow_register: bool,
        invite_required: bool,
    },
    Offline(SharedString),
}

pub(super) struct AuthForm {
    pub is_register: bool,
    pub server_url: Entity<InputState>,
    pub email: Entity<InputState>,
    pub password: Entity<InputState>,
    pub confirm_password: Entity<InputState>,
    pub invite_code: Entity<InputState>,
    pub health: Option<HealthState>,
    _subs: Vec<Subscription>,
}

pub(super) struct PassphraseForm {
    /// true = 修改已有主口令；false = 首次启用或重建。
    pub changing: bool,
    /// true = 忘记旧主口令后用本机数据强制重建云端仓库。
    pub force_rebuild: bool,
    pub passphrase: Entity<InputState>,
    pub confirm: Entity<InputState>,
    pub remember_in_keychain: bool,
    _subs: Vec<Subscription>,
}

pub(super) struct UnlockForm {
    pub remote: RemoteVault,
    pub passphrase: Entity<InputState>,
    pub remember_in_keychain: bool,
    _subs: Vec<Subscription>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum ConflictChoice {
    Merge,
    Cloud,
    Local,
}

pub(super) struct ConflictForm {
    pub base_version: u64,
    pub local_payload: SyncPayload,
    pub remote_vault: RemoteVault,
    pub remote_payload: SyncPayload,
    pub choice: ConflictChoice,
}

pub(super) enum AccountView {
    Auth(AuthForm),
    Overview,
    SetPassphrase(PassphraseForm),
    Unlock(UnlockForm),
    ConfirmRebuild { remote_version: u64 },
    Conflict(ConflictForm),
}

pub(super) struct AccountModal {
    pub view: AccountView,
    pub busy: Option<SharedString>,
    pub error: Option<SharedString>,
    pub info: Option<SharedString>,
    pub op_gen: u64,
    pub abort: Option<AbortHandle>,
    pub _task: Option<Task<()>>,
}

impl Drop for AccountModal {
    fn drop(&mut self) {
        if let Some(h) = self.abort.take() {
            h.abort();
        }
    }
}

impl AccountModal {
    fn new(view: AccountView) -> Self {
        Self {
            view,
            busy: None,
            error: None,
            info: None,
            op_gen: 0,
            abort: None,
            _task: None,
        }
    }

    pub(super) fn cancel_inflight(&mut self) {
        self.op_gen = self.op_gen.wrapping_add(1);
        if let Some(h) = self.abort.take() {
            h.abort();
        }
        self._task = None;
        self.busy = None;
    }

    pub fn is_busy(&self) -> bool {
        self.busy.is_some()
    }
}

fn client_os_meta() -> String {
    if cfg!(target_os = "macos") {
        "macOS".into()
    } else if cfg!(windows) {
        "Windows".into()
    } else if cfg!(target_os = "linux") {
        "Linux".into()
    } else {
        "Desktop".into()
    }
}

fn format_bytes(n: usize) -> String {
    if n < 1024 {
        format!("{n} B")
    } else if n < 1024 * 1024 {
        format!("{:.1} KB", n as f64 / 1024.0)
    } else {
        format!("{:.2} MB", n as f64 / (1024.0 * 1024.0))
    }
}

fn format_sync_time(ts: u64) -> String {
    if ts == 0 {
        return i18n::tr("尚未同步", "Never synced").into();
    }
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_secs());
    let diff = now.saturating_sub(ts);
    if diff < 60 {
        return i18n::tr("刚刚", "Just now").into();
    }
    if diff < 3600 {
        let mins = diff / 60;
        return match i18n::live() {
            Lang::ZhCn => format!("{mins} 分钟前"),
            Lang::En => format!("{mins}m ago"),
        };
    }
    if let Ok(t) = jiff::Timestamp::from_second(ts as i64) {
        let zone = jiff::tz::TimeZone::system();
        let local = t.to_zoned_datetime(zone.clone());
        let today = jiff::Timestamp::now().to_zoned_datetime(zone).date();
        if local.date() == today {
            return match i18n::live() {
                Lang::ZhCn => format!("今天 {:02}:{:02}", local.hour(), local.minute()),
                Lang::En => format!("Today {:02}:{:02}", local.hour(), local.minute()),
            };
        }
        return format!(
            "{:02}-{:02} {:02}:{:02}",
            local.month(),
            local.day(),
            local.hour(),
            local.minute()
        );
    }
    let hrs = diff / 3600;
    match i18n::live() {
        Lang::ZhCn => format!("{hrs} 小时前"),
        Lang::En => format!("{hrs}h ago"),
    }
}

fn pill(_p: &Palette, icon_name: Option<&str>, label: impl Into<SharedString>, bg: u32, fg: u32) -> Div {
    row()
        .flex_none()
        .h(px(22.))
        .px(px(9.))
        .gap(px(5.))
        .rounded_full()
        .bg(rgb(bg))
        .when_some(icon_name, |this, ic| this.child(icon(ic, 12., fg)))
        .child(text(label, 11.5, fg).font_weight(FontWeight::MEDIUM).whitespace_nowrap())
}

impl AppView {
    pub(super) fn topbar_account_button(&self, cx: &mut Context<Self>) -> Stateful<Div> {
        let p = theme::current(cx);
        let modal_on = matches!(self.dialog, Some(Dialog::Account(_)));
        if self.settings.sync.is_logged_in() {
            let dot_color = if self.sync_session.as_ref().is_some_and(|s| s.attention) {
                p.warn_text
            } else if self
                .sync_session
                .as_ref()
                .is_some_and(|s| s.unlocked.is_some())
            {
                p.ok
            } else {
                p.primary
            };
            let email = self.settings.sync.email.clone();
            clickable(
                p,
                row()
                    .id("account")
                    .gap(px(6.))
                    .h(px(28.))
                    .px(px(10.))
                    .max_w(px(190.))
                    .rounded(px(8.))
                    .bg(rgb(if modal_on { p.active_hover } else { p.active }))
                    .child(div().flex_none().size(px(7.)).rounded_full().bg(rgb(dot_color)))
                    .child(text(email, 12., p.text).font_weight(FontWeight::MEDIUM).truncate()),
            )
            .on_click(cx.listener(|this, _, window, cx| this.open_account(window, cx)))
        } else {
            clickable(
                p,
                row()
                    .id("account")
                    .gap(px(5.))
                    .h(px(28.))
                    .px(px(8.))
                    .rounded(px(8.))
                    .when(modal_on, |this| this.bg(rgb(p.active)))
                    .child(icon("user", 16., if modal_on { p.primary } else { p.text_2 }))
                    .child(text(
                        i18n::tr("个人中心", "Account"),
                        12.5,
                        if modal_on { p.primary } else { p.text },
                    )),
            )
            .on_click(cx.listener(|this, _, window, cx| this.open_account(window, cx)))
        }
    }

    fn build_auth_form(
        &self,
        server_url: &str,
        email: &str,
        is_register: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> AuthForm {
        let server_url = Self::input(
            i18n::tr("例如 https://sync.example.com", "e.g. https://sync.example.com"),
            server_url,
            false,
            window,
            cx,
        );
        let email = Self::input(
            i18n::tr("例如 you@example.com", "e.g. you@example.com"),
            email,
            false,
            window,
            cx,
        );
        let password = Self::input(
            i18n::tr(
                "输入登录密码（注册至少 8 位）",
                "Enter password (min 8 chars to sign up)",
            ),
            "",
            true,
            window,
            cx,
        );
        let confirm_password = Self::input(
            i18n::tr("再次输入密码", "Re-enter password"),
            "",
            true,
            window,
            cx,
        );
        let invite_code = Self::input(
            i18n::tr(
                "如服务端设置了邀请码请填写",
                "Required if server uses an invite code",
            ),
            "",
            false,
            window,
            cx,
        );
        let mut _subs = Vec::new();
        for (idx, inp) in [
            &server_url,
            &email,
            &password,
            &confirm_password,
            &invite_code,
        ]
        .into_iter()
        .enumerate()
        {
            let is_url = idx == 0;
            _subs.push(cx.subscribe_in(
                inp,
                window,
                move |this, _, event: &InputEvent, window, cx| match event {
                    InputEvent::PressEnter { .. } => this.submit_auth(window, cx),
                    InputEvent::Change => {
                        if let Some(Dialog::Account(modal)) = &mut this.dialog {
                            modal.error = None;
                            if is_url
                                && let AccountView::Auth(ref mut form) = modal.view
                            {
                                form.health = None;
                            }
                            cx.notify();
                        }
                    }
                    _ => {}
                },
            ));
        }
        AuthForm {
            is_register,
            server_url,
            email,
            password,
            confirm_password,
            invite_code,
            health: None,
            _subs,
        }
    }

    fn build_passphrase_form(
        &self,
        changing: bool,
        force_rebuild: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> PassphraseForm {
        let passphrase = Self::input(
            i18n::tr(
                "至少 10 位，建议大小写字母 + 数字 + 符号",
                "At least 10 chars (mix letters, numbers & symbols)",
            ),
            "",
            true,
            window,
            cx,
        );
        let confirm = Self::input(
            i18n::tr("再次输入同步主口令", "Re-enter sync passphrase"),
            "",
            true,
            window,
            cx,
        );
        let mut _subs = Vec::new();
        for inp in [&passphrase, &confirm] {
            _subs.push(cx.subscribe_in(
                inp,
                window,
                |this, _, event: &InputEvent, window, cx| match event {
                    InputEvent::PressEnter { .. } => this.submit_set_passphrase(window, cx),
                    InputEvent::Change => {
                        if let Some(Dialog::Account(modal)) = &mut this.dialog {
                            modal.error = None;
                            cx.notify();
                        }
                    }
                    _ => {}
                },
            ));
        }
        passphrase.update(cx, |s, cx| s.focus(window, cx));
        PassphraseForm {
            changing,
            force_rebuild,
            passphrase,
            confirm,
            remember_in_keychain: self.settings.sync.remember_passphrase || !changing,
            _subs,
        }
    }

    fn build_unlock_form(
        &self,
        remote: RemoteVault,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> UnlockForm {
        let passphrase = Self::input(
            i18n::tr("输入你设置过的同步主口令", "Enter your sync passphrase"),
            "",
            true,
            window,
            cx,
        );
        let sub = cx.subscribe_in(
            &passphrase,
            window,
            |this, _, event: &InputEvent, window, cx| match event {
                InputEvent::PressEnter { .. } => this.submit_unlock(window, cx),
                InputEvent::Change => {
                    if let Some(Dialog::Account(modal)) = &mut this.dialog {
                        modal.error = None;
                        cx.notify();
                    }
                }
                _ => {}
            },
        );
        passphrase.update(cx, |s, cx| s.focus(window, cx));
        UnlockForm {
            remote,
            passphrase,
            remember_in_keychain: self.settings.sync.remember_passphrase,
            _subs: vec![sub],
        }
    }

    pub(super) fn open_account(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.has_modal() {
            return;
        }
        self.menu = None;
        self.unlocking = None;
        if self.settings.sync.is_logged_in() {
            self.dialog = Some(Dialog::Account(AccountModal::new(AccountView::Overview)));
            window.focus(&self.dialog_focus, cx);
            cx.notify();
            self.refresh_account_status(window, cx);
        } else {
            let saved_url = self.settings.sync.server_url.clone();
            let form = self.build_auth_form(&saved_url, "", false, window, cx);
            if saved_url.is_empty() {
                form.server_url.update(cx, |s, cx| s.focus(window, cx));
            } else {
                form.email.update(cx, |s, cx| s.focus(window, cx));
            }
            self.dialog = Some(Dialog::Account(AccountModal::new(AccountView::Auth(form))));
            cx.notify();
        }
    }

    /// 供「新建/登录切换」使用。
    pub(super) fn toggle_auth_mode(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(Dialog::Account(modal)) = &mut self.dialog else {
            return;
        };
        if modal.is_busy() {
            return;
        }
        if let AccountView::Auth(ref mut form) = modal.view {
            form.is_register = !form.is_register;
            modal.error = None;
            modal.info = None;
            form.password.update(cx, |s, cx| s.set_value("", window, cx));
            form.confirm_password
                .update(cx, |s, cx| s.set_value("", window, cx));
            cx.notify();
        }
    }

    /// 点击登录页「测连通」检查自建同步服务器是否在线、是否开放注册/需要邀请码。
    pub(super) fn check_sync_health(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let raw_url = match &self.dialog {
            Some(Dialog::Account(modal)) => {
                if modal.is_busy() {
                    return;
                }
                match &modal.view {
                    AccountView::Auth(f) => f.server_url.read(cx).value().to_string(),
                    _ => return,
                }
            }
            _ => return,
        };
        let norm_url = match sync::validate_sync_url(&raw_url) {
            Ok(u) => u,
            Err(err) => {
                if let Some(Dialog::Account(modal)) = &mut self.dialog {
                    modal.error = Some(err.into());
                    cx.notify();
                }
                return;
            }
        };
        let op_id = match &mut self.dialog {
            Some(Dialog::Account(modal)) => {
                modal.cancel_inflight();
                modal.error = None;
                if let AccountView::Auth(ref mut f) = modal.view {
                    f.health = Some(HealthState::Checking);
                }
                modal.op_gen
            }
            _ => return,
        };
        let (abort, rx) = sync::spawn_op(async move { sync::health(&norm_url).await });
        let task = cx.spawn_in(window, async move |this, cx| {
            let Ok(res) = rx.await else {
                return;
            };
            let _ = this.update(cx, |this, cx| {
                let Some(Dialog::Account(modal)) = &mut this.dialog else {
                    return;
                };
                if modal.op_gen != op_id {
                    return;
                }
                modal.abort = None;
                if let AccountView::Auth(ref mut f) = modal.view {
                    f.health = Some(match res {
                        Ok((
                            HealthInfo {
                                allow_register,
                                invite_required,
                                ..
                            },
                            took,
                        )) => HealthState::Online {
                            latency_ms: took.as_millis(),
                            allow_register,
                            invite_required,
                        },
                        Err(err) => HealthState::Offline(err.text().to_string().into()),
                    });
                }
                cx.notify();
            });
        });
        if let Some(Dialog::Account(modal)) = &mut self.dialog {
            modal.abort = Some(abort);
            modal._task = Some(task);
        }
        cx.notify();
    }

    pub(super) fn submit_auth(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let (is_register, raw_url, raw_email, pw, confirm_pw, invite) = match &self.dialog {
            Some(Dialog::Account(modal)) => {
                if modal.is_busy() {
                    return;
                }
                match &modal.view {
                    AccountView::Auth(f) => (
                        f.is_register,
                        f.server_url.read(cx).value().to_string(),
                        f.email.read(cx).value().to_string(),
                        f.password.read(cx).value().to_string(),
                        f.confirm_password.read(cx).value().to_string(),
                        f.invite_code.read(cx).value().to_string(),
                    ),
                    _ => return,
                }
            }
            _ => return,
        };
        let url = match sync::validate_sync_url(&raw_url) {
            Ok(u) => u,
            Err(err) => return self.set_account_error(err, cx),
        };
        let email = match sync::validate_email(&raw_email) {
            Ok(e) => e,
            Err(err) => return self.set_account_error(err, cx),
        };
        if is_register {
            if pw.chars().count() < 8 {
                return self.set_account_error(
                    i18n::tr(
                        "登录密码至少需要 8 位",
                        "Password must be at least 8 characters",
                    ),
                    cx,
                );
            }
            if pw != confirm_pw {
                return self.set_account_error(
                    i18n::tr("两次输入的密码不一致", "Passwords do not match"),
                    cx,
                );
            }
        } else if pw.is_empty() {
            return self.set_account_error(i18n::tr("请填写登录密码", "Enter your password"), cx);
        }

        let op_id = match &mut self.dialog {
            Some(Dialog::Account(modal)) => {
                modal.cancel_inflight();
                modal.error = None;
                modal.info = None;
                modal.busy = Some(
                    if is_register {
                        i18n::tr("正在注册账号…", "Creating account…")
                    } else {
                        i18n::tr("正在登录…", "Signing in…")
                    }
                    .into(),
                );
                modal.op_gen
            }
            _ => return,
        };
        let url_bg = url.clone();
        let email_bg = email.clone();
        let (abort, rx) = sync::spawn_op(async move {
            let auth = if is_register {
                sync::register(&url_bg, &email_bg, &pw, &invite).await?
            } else {
                sync::login(&url_bg, &email_bg, &pw).await?
            };
            let vault = sync::get_vault(&url_bg, &auth.token).await.ok().flatten();
            let ai_quota = sync::ai_quota(&url_bg, &auth.token).await.ok();
            Ok::<_, SyncError>((auth, vault, ai_quota))
        });

        let task = cx.spawn_in(window, async move |this, cx| {
            let Ok(res) = rx.await else {
                return;
            };
            let (auth, remote_vault, ai_quota) = match res {
                Ok(v) => v,
                Err(err) => {
                    let _ = this.update(cx, |this, cx| {
                        let Some(Dialog::Account(modal)) = &mut this.dialog else {
                            return;
                        };
                        if modal.op_gen != op_id {
                            return;
                        }
                        modal.busy = None;
                        modal.abort = None;
                        modal.error = Some(err.text().to_string().into());
                        cx.notify();
                    });
                    return;
                }
            };
            // 确认弹窗没有被关闭或发起更新的请求，再把令牌写入系统钥匙串。
            let still_valid = this
                .update(cx, |this, _| {
                    matches!(&this.dialog, Some(Dialog::Account(m)) if m.op_gen == op_id)
                })
                .unwrap_or(false);
            if !still_valid {
                return;
            }
            let token_slot = Slot::of_sync_token(&url, &auth.email);
            let token_to_store = Zeroizing::new(auth.token.clone());
            let write_res = secret::enqueue(move || token_slot.write(&token_to_store)).await;
            let Ok(Ok(())) = write_res else {
                let _ = this.update(cx, |this, cx| {
                    let Some(Dialog::Account(modal)) = &mut this.dialog else {
                        return;
                    };
                    if modal.op_gen != op_id {
                        return;
                    }
                    modal.busy = None;
                    modal.abort = None;
                    modal.error = Some(
                        i18n::tr(
                            "登录成功，但没能把登录令牌存进系统钥匙串，请检查系统钥匙串权限",
                            "Signed in, but failed to save the session token to your OS keychain. Check keychain permissions.",
                        )
                        .into(),
                    );
                    cx.notify();
                });
                return;
            };

            let _ = this.update_in(cx, |this, window, cx| {
                let same_account = this.settings.sync.server_url == url
                    && this.settings.sync.email.eq_ignore_ascii_case(&auth.email);
                if !same_account {
                    this.settings.sync.clear_account();
                }
                this.settings.sync.server_url = url.clone();
                this.settings.sync.email = auth.email.clone();
                let _ = this.settings.save(&data_dir());

                let remote_meta = remote_vault.as_ref().map(|v| VaultMeta {
                    version: v.version,
                    updated_at: v.updated_at,
                    size_bytes: (v.ciphertext_b64.len() * 3) / 4,
                });
                this.sync_session_gen = this.sync_session_gen.wrapping_add(1);
                this.sync_session = Some(SyncSession {
                    server_url: url.clone(),
                    email: auth.email.clone(),
                    token: Zeroizing::new(auth.token),
                    unlocked: None,
                    remote_meta,
                    attention: false,
                    ai_quota,
                });

                let Some(Dialog::Account(modal)) = &mut this.dialog else {
                    cx.notify();
                    return;
                };
                if modal.op_gen != op_id {
                    return;
                }
                modal.busy = None;
                modal.abort = None;
                modal.error = None;
                if let Some(remote) = remote_vault {
                    // 云端已有加密仓库：直接切到解锁页让用户输入主口令，少点一次。
                    let unlock = this.build_unlock_form(remote, window, cx);
                    if let Some(Dialog::Account(modal)) = &mut this.dialog {
                        modal.view = AccountView::Unlock(unlock);
                    }
                } else {
                    if let Some(Dialog::Account(modal)) = &mut this.dialog {
                        modal.view = AccountView::Overview;
                        modal.info = Some(
                            if is_register {
                                i18n::tr(
                                    "注册并登录成功，点「开启云同步」设置端到端加密主口令",
                                    "Account created. Click \"Enable Sync\" to set your encryption passphrase.",
                                )
                            } else {
                                i18n::tr(
                                    "登录成功，云端尚未建立加密备份",
                                    "Signed in. No cloud backup has been created yet.",
                                )
                            }
                            .into(),
                        );
                    }
                    window.focus(&this.dialog_focus, cx);
                }
                cx.notify();
            });
        });

        if let Some(Dialog::Account(modal)) = &mut self.dialog {
            modal.abort = Some(abort);
            modal._task = Some(task);
        }
        cx.notify();
    }

    fn set_account_error(&mut self, msg: impl Into<SharedString>, cx: &mut Context<Self>) {
        if let Some(Dialog::Account(modal)) = &mut self.dialog {
            modal.error = Some(msg.into());
            cx.notify();
        }
    }

    /// 刷新已登录会话状态（冷启动时从系统钥匙串读回令牌，再调 `/v1/me` 检查云端版本）。
    fn refresh_account_status(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if !self.settings.sync.is_logged_in() {
            return;
        }
        let url = self.settings.sync.server_url.clone();
        let email = self.settings.sync.email.clone();
        let cached_token = self
            .sync_session
            .as_ref()
            .filter(|s| s.server_url == url && s.email == email)
            .map(|s| Zeroizing::new((*s.token).clone()));

        let op_id = match &mut self.dialog {
            Some(Dialog::Account(modal)) => {
                if modal.is_busy() {
                    return;
                }
                modal.op_gen = modal.op_gen.wrapping_add(1);
                modal.op_gen
            }
            _ => return,
        };
        let task = cx.spawn_in(window, async move |this, cx| {
            let token = match cached_token {
                Some(t) => t,
                None => {
                    let slot = Slot::of_sync_token(&url, &email);
                    match secret::enqueue(move || slot.read()).await {
                        Ok(Ok(Some(t))) if !t.is_empty() => Zeroizing::new(t),
                        _ => {
                            let _ = this.update_in(cx, |this, window, cx| {
                                this.handle_sync_unauthorized(
                                    i18n::tr(
                                        "未找到系统钥匙串里的登录令牌，请重新登录",
                                        "Session token not found in OS keychain. Please sign in again.",
                                    ),
                                    window,
                                    cx,
                                );
                            });
                            return;
                        }
                    }
                }
            };
            let url_bg = url.clone();
            let tok_bg = Zeroizing::new((*token).clone());
            let (abort, rx) = sync::spawn_op(async move { sync::me(&url_bg, &tok_bg).await });
            let _ = this.update(cx, |this, _| {
                if let Some(Dialog::Account(modal)) = &mut this.dialog
                    && modal.op_gen == op_id
                {
                    modal.abort = Some(abort);
                }
            });
            let Ok(res) = rx.await else {
                return;
            };
            let _ = this.update_in(cx, |this, window, cx| {
                if this.settings.sync.server_url != url || this.settings.sync.email != email {
                    return;
                }
                if let Some(Dialog::Account(modal)) = &mut this.dialog
                    && modal.op_gen == op_id
                {
                    modal.abort = None;
                }
                match res {
                    Ok(me) => {
                        let existing_unlocked = this
                            .sync_session
                            .as_ref()
                            .filter(|s| s.server_url == url && s.email == email)
                            .and_then(|s| s.unlocked.clone());
                        let existing_ai = this
                            .sync_session
                            .as_ref()
                            .filter(|s| s.server_url == url && s.email == email)
                            .and_then(|s| s.ai_quota.clone());
                        let attention = me
                            .vault
                            .as_ref()
                            .is_some_and(|v| v.version != this.settings.sync.base_version);
                        this.sync_session = Some(SyncSession {
                            server_url: url.clone(),
                            email: me.email,
                            token,
                            unlocked: existing_unlocked,
                            remote_meta: me.vault,
                            attention,
                            ai_quota: merge_ai_quota(existing_ai, me.ai),
                        });
                        if let Some(Dialog::Account(modal)) = &mut this.dialog
                            && modal.op_gen == op_id
                        {
                            modal.error = None;
                        }
                        cx.notify();
                    }
                    Err(SyncError::Unauthorized(msg)) => {
                        this.handle_sync_unauthorized(&msg, window, cx);
                    }
                    Err(SyncError::Message(msg)) => {
                        if let Some(Dialog::Account(modal)) = &mut this.dialog
                            && modal.op_gen == op_id
                        {
                            modal.error = Some(msg.into());
                            cx.notify();
                        }
                    }
                }
            });
        });
        if let Some(Dialog::Account(modal)) = &mut self.dialog {
            modal._task = Some(task);
        }
    }

    pub(super) fn handle_sync_unauthorized(
        &mut self,
        msg: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let url = self.settings.sync.server_url.clone();
        let email = self.settings.sync.email.clone();
        if !url.is_empty() && !email.is_empty() {
            let tslot = Slot::of_sync_token(&url, &email);
            let pslot = Slot::of_sync_passphrase(&url, &email);
            let _ = secret::enqueue(move || {
                let _ = tslot.delete();
                let _ = pslot.delete();
            });
        }
        self.sync_session_gen = self.sync_session_gen.wrapping_add(1);
        self.sync_session = None;
        self.settings.sync.clear_account();
        if self.settings.ai.mode == crate::store::AiMode::Cloud {
            self.stop_cloud_ai_streams();
            self.settings.ai.mode = crate::store::AiMode::Local;
            self.refresh_ai_placeholders(window, cx);
        }
        let _ = self.settings.save(&data_dir());
        let auth_form = self.build_auth_form(&url, &email, false, window, cx);
        if let Some(Dialog::Account(modal)) = &mut self.dialog {
            modal.cancel_inflight();
            modal.view = AccountView::Auth(auth_form);
            modal.error = Some(msg.to_string().into());
        }
        cx.notify();
    }

    /// 组装当前本机的同步载荷（若勾选同步密钥库，再经 FIFO 钥匙串队列读出主机/代理/AI 凭据）。
    fn snapshot_local_base(&self) -> (SyncPayload, Vec<SecretRef>) {
        self.snapshot_local_for_export(self.settings.sync.sync_secrets)
    }

    pub(super) fn snapshot_local_for_export(
        &self,
        include_secrets: bool,
    ) -> (SyncPayload, Vec<SecretRef>) {
        let (groups, hosts, proxies, forwards) = self.hosts.export_sync();
        let shortcuts = self.shortcuts.list().to_vec();
        let mut refs = Vec::new();
        if include_secrets {
            for h in &hosts {
                if h.remember && h.auth != crate::store::Auth::Agent {
                    refs.push(SecretRef::from_host(h));
                }
                if matches!(h.protocol, Protocol::Ssh | Protocol::Sftp) && h.ssh_opts().has_totp {
                    refs.push(SecretRef::from_totp(h));
                }
            }
            for p in &proxies {
                if p.has_password {
                    refs.push(SecretRef::from_proxy(p));
                }
            }
            if self.settings.ai.has_api_key && !self.settings.ai.base_url.trim().is_empty() {
                refs.push(SecretRef::from_ai(&self.settings.ai.base_url));
            }
        }
        let payload = SyncPayload {
            schema: PAYLOAD_SCHEMA,
            exported_at: SyncPayload::now_secs(),
            groups,
            hosts,
            proxies,
            forwards,
            shortcuts,
            settings: SyncedSettings::from_settings(&self.settings),
            secrets: None,
        };
        (payload, refs)
    }

    fn is_fresh_default_local(&self) -> bool {
        self.settings.sync.base_version == 0
            && self.hosts.hosts().is_empty()
            && self.hosts.proxies().is_empty()
            && self.hosts.forwards().is_empty()
            && self.hosts.groups().len() <= 1
    }

    pub(super) fn current_local_dirty(&self) -> bool {
        if self.settings.sync.base_version == 0 {
            return true;
        }
        let (payload, _) = self.snapshot_local_base();
        let fp = sync_crypto::payload_fingerprint(&payload);
        fp != self.settings.sync.last_local_hash
    }

    fn apply_synced_payload(
        &mut self,
        payload: &SyncPayload,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Result<(), String> {
        self.apply_payload_with_secrets(payload, self.settings.sync.sync_secrets, window, cx)
    }

    pub(super) fn apply_payload_with_secrets(
        &mut self,
        payload: &SyncPayload,
        write_secrets: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Result<(), String> {
        let dir = data_dir();
        sync_crypto::backup_local_before_overwrite(&dir)?;
        // 替换主机与转发规则前先停掉正在后台运行的旧端口转发，避免规则 ID 错位残留孤儿隧道。
        self.stop_all_forwards(cx);
        self.hosts
            .replace_all(
                payload.groups.clone(),
                payload.hosts.clone(),
                payload.proxies.clone(),
                payload.forwards.clone(),
            )
            .map_err(|err| match i18n::live() {
                Lang::ZhCn => format!("写入同步主机库失败：{err}"),
                Lang::En => format!("Failed to save synced hosts: {err}"),
            })?;
        // 从云端成功恢复后，解除原 hosts.json 损坏保护。
        self.broken = None;
        // 同步重排主机编号后，把当前仍开着的会话里的 host.id 对齐到新编号（若云端已删则归零防串号）。
        for session in &mut self.sessions {
            if let SessionKind::Ssh(ref mut sh) = session.kind {
                let sh_addr = store::normalize_addr(&sh.addr).to_ascii_lowercase();
                let matched = self.hosts.hosts().iter().find(|h| {
                    if h.protocol != sh.protocol {
                        return false;
                    }
                    match h.protocol {
                        Protocol::Serial => h.addr.trim().eq_ignore_ascii_case(sh.addr.trim()),
                        Protocol::Telnet => {
                            store::normalize_addr(&h.addr).to_ascii_lowercase() == sh_addr
                                && h.port == sh.port
                        }
                        _ => {
                            store::normalize_addr(&h.addr).to_ascii_lowercase() == sh_addr
                                && h.port == sh.port
                                && h.user == sh.user
                        }
                    }
                });
                if let Some(m) = matched {
                    sh.id = m.id;
                    sh.name = m.name.clone();
                    sh.proxy_id = m.proxy_id;
                    sh.ssh = m.ssh.clone();
                } else {
                    sh.id = 0;
                }
            }
        }
        self.shortcuts
            .replace_all(payload.shortcuts.clone())
            .map_err(|err| match i18n::live() {
                Lang::ZhCn => format!("写入同步快捷命令失败：{err}"),
                Lang::En => format!("Failed to save synced snippets: {err}"),
            })?;
        payload.settings.apply_into(&mut self.settings);
        if self.settings.ai.mode == crate::store::AiMode::Cloud
            && (!self.settings.sync.is_logged_in()
                || self
                    .sync_session
                    .as_ref()
                    .and_then(|s| s.ai_quota.as_ref())
                    .is_some_and(|q| !q.enabled))
        {
            self.settings.ai.mode = crate::store::AiMode::Local;
        }
        self.settings.save(&dir).map_err(|err| match i18n::live() {
            Lang::ZhCn => format!("保存恢复的偏好设置失败：{err}"),
            Lang::En => format!("Failed to save restored settings: {err}"),
        })?;
        self.refresh_ai_placeholders(window, cx);
        let active_theme = self.settings.resolved_theme(self.system_dark);
        apply_theme(active_theme, cx);
        cx.set_global(
            self.settings
                .font_size
                .map_or_else(FontSize::default, FontSize::clamped),
        );
        crate::term::set_live_prefs(
            self.settings.copy_on_select,
            self.settings.osc52_clipboard,
            self.settings.click_open_url,
        );
        crate::term_assist::set_live_assist(
            self.settings.term_ghost_text,
            self.settings.term_highlight,
            &self.settings.highlight_rules,
        );
        window.refresh();
        // 清理已不存在的筛选分组
        if let Filter::Group(ref g) = self.filter
            && self.hosts.groups().iter().all(|(name, _)| name != g)
        {
            self.filter = Filter::All;
        }
        // 只有明确允许恢复密钥库时才把密文里的凭据写进本机钥匙串，
        // 且仅允许写回清洗后配置里真实存在且勾选记住密码的槽位（限制数量与长度防滥用）。
        if write_secrets
            && let Some(secrets) = &payload.secrets
        {
            let mut allowed: HashSet<SecretRef> = HashSet::new();
            for h in self.hosts.hosts() {
                if h.remember
                    && h.auth != crate::store::Auth::Agent
                    && matches!(h.protocol, Protocol::Ssh | Protocol::Sftp | Protocol::Rdp)
                {
                    allowed.insert(SecretRef::from_host(h));
                }
                if matches!(h.protocol, Protocol::Ssh | Protocol::Sftp) && h.ssh_opts().has_totp {
                    allowed.insert(SecretRef::from_totp(h));
                }
            }
            for proxy in self.hosts.proxies() {
                if proxy.has_password {
                    allowed.insert(SecretRef::from_proxy(proxy));
                }
            }
            if self.settings.ai.has_api_key && !self.settings.ai.base_url.trim().is_empty() {
                allowed.insert(SecretRef::from_ai(&self.settings.ai.base_url));
            }
            let items: Vec<(Slot, Zeroizing<String>)> = secrets
                .iter()
                .filter_map(|s| {
                    if s.value.is_empty() || s.value.len() > 2048 || !allowed.contains(&s.target) {
                        return None;
                    }
                    let val = if matches!(s.target, SecretRef::Totp { .. }) {
                        crate::totp::validate_and_normalize(&s.value).ok()?
                    } else {
                        s.value.clone()
                    };
                    Some((s.target.to_slot(), Zeroizing::new(val)))
                })
                .take(500)
                .collect();
            if !items.is_empty() {
                let _ = secret::enqueue(move || {
                    for (slot, value) in items {
                        let _ = slot.write(&value);
                    }
                });
            }
        }
        Ok(())
    }

    /// 个人中心点「立即同步」或「开启云同步」：自动走端到端加密拉取、解锁、比对与冲突判定。
    pub(super) fn trigger_sync(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if !self.settings.sync.is_logged_in() {
            return;
        }
        let url = self.settings.sync.server_url.clone();
        let email = self.settings.sync.email.clone();
        let base_version = self.settings.sync.base_version;
        let include_secrets = self.settings.sync.sync_secrets;
        let remember_passphrase = self.settings.sync.remember_passphrase;
        let last_local_hash = self.settings.sync.last_local_hash.clone();
        let fresh_local = self.is_fresh_default_local();
        let broken_local = self.broken.is_some();
        let (local_base, secret_refs) = self.snapshot_local_base();
        let cached_token = self
            .sync_session
            .as_ref()
            .filter(|s| s.server_url == url && s.email == email)
            .map(|s| Zeroizing::new((*s.token).clone()));
        let cached_key = self
            .sync_session
            .as_ref()
            .filter(|s| s.server_url == url && s.email == email)
            .and_then(|s| s.unlocked.clone());

        let op_id = match &mut self.dialog {
            Some(Dialog::Account(modal)) => {
                if modal.is_busy() {
                    return;
                }
                modal.cancel_inflight();
                modal.error = None;
                modal.info = None;
                modal.busy = Some(
                    i18n::tr(
                        "正在与云端核对加密仓库…",
                        "Checking encrypted cloud vault…",
                    )
                    .into(),
                );
                modal.op_gen
            }
            _ => return,
        };

        let task = cx.spawn_in(window, async move |this, cx| {
            // 1. 准备令牌 + 可选密钥库 + 可选已记住的主口令
            let token = match cached_token {
                Some(t) => t,
                None => {
                    let slot = Slot::of_sync_token(&url, &email);
                    match secret::enqueue(move || slot.read()).await {
                        Ok(Ok(Some(t))) if !t.is_empty() => Zeroizing::new(t),
                        _ => {
                            let _ = this.update_in(cx, |this, window, cx| {
                                this.handle_sync_unauthorized(
                                    i18n::tr(
                                        "登录已失效，请重新登录",
                                        "Session expired. Please sign in again.",
                                    ),
                                    window,
                                    cx,
                                );
                            });
                            return;
                        }
                    }
                }
            };

            let mut local_payload = local_base;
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
                local_payload.secrets = Some(collected);
            }
            let local_fp = sync_crypto::payload_fingerprint(&local_payload);

            let saved_passphrase = if cached_key.is_none() && remember_passphrase {
                let pslot = Slot::of_sync_passphrase(&url, &email);
                secret::enqueue(move || pslot.read())
                    .await
                    .ok()
                    .and_then(|r| r.ok())
                    .flatten()
                    .filter(|s| !s.is_empty())
                    .map(Zeroizing::new)
            } else {
                None
            };

            // 2. 拉取云端仓库并决定分支
            enum SyncStepOutcome {
                NeedSetPassphrase,
                NeedUnlock(RemoteVault),
                RemoteCleared,
                UpToDate(VaultMeta, DerivedKey),
                Uploaded(VaultMeta, DerivedKey, String),
                DownloadOnly(RemoteVault, SyncPayload, DerivedKey),
                Conflict(RemoteVault, SyncPayload, SyncPayload, DerivedKey),
            }

            let url_bg = url.clone();
            let email_bg = email.clone();
            let tok_bg = Zeroizing::new((*token).clone());
            let (abort, rx) = sync::spawn_op(async move {
                let remote = sync::get_vault(&url_bg, &tok_bg).await?;
                let Some(remote) = remote else {
                    // 云端还没有仓库
                    if broken_local {
                        return Err(SyncError::Message(
                            i18n::tr(
                                "本机主机列表文件损坏，已禁止自动上传以免覆盖云端",
                                "Local host list is corrupted; upload disabled to protect cloud data",
                            )
                            .into(),
                        ));
                    }
                    let Some(key) = cached_key else {
                        return Ok::<_, SyncError>(SyncStepOutcome::NeedSetPassphrase);
                    };
                    let key_for_enc = key.clone();
                    let email_c = email_bg.clone();
                    let payload_c = local_payload.clone();
                    let blob = tokio::task::spawn_blocking(move || {
                        sync_crypto::encrypt_payload(&key_for_enc, &email_c, &payload_c, include_secrets)
                    })
                    .await
                    .map_err(|_| {
                        SyncError::Message(
                            i18n::tr("加密任务异常中断", "Encryption task was interrupted").into(),
                        )
                    })?
                    .map_err(SyncError::Message)?;
                    let body = PutVaultBody {
                        base_version: 0,
                        force: false,
                        salt_b64: blob.salt_b64,
                        kdf_params: blob.kdf_params,
                        nonce_b64: blob.nonce_b64,
                        ciphertext_b64: blob.ciphertext_b64,
                        includes_secrets: include_secrets,
                        client_meta: client_os_meta(),
                    };
                    return match sync::put_vault(&url_bg, &tok_bg, &body).await? {
                        PutVaultOutcome::Saved(meta) => {
                            Ok(SyncStepOutcome::Uploaded(meta, key, local_fp))
                        }
                        PutVaultOutcome::Conflict(Some(latest)) => {
                            Ok(SyncStepOutcome::NeedUnlock(latest))
                        }
                        PutVaultOutcome::Conflict(None) => Ok(SyncStepOutcome::RemoteCleared),
                    };
                };

                // 云端已有密文：获取匹配的派生密钥（内存中已解锁，或用钥匙串里记住的主口令自动派生）。
                let derived = if let Some(k) = cached_key
                    .filter(|k| k.salt_b64 == remote.salt_b64 && k.kdf == remote.kdf_params)
                {
                    k
                } else if let Some(pw) = saved_passphrase {
                    let salt = remote.salt_b64.clone();
                    let kdf = remote.kdf_params.clone();
                    match tokio::task::spawn_blocking(move || sync_crypto::derive_key(&pw, &salt, &kdf))
                        .await
                        .ok()
                        .and_then(|r| r.ok())
                    {
                        Some(k) => k,
                        None => return Ok(SyncStepOutcome::NeedUnlock(remote)),
                    }
                } else {
                    return Ok(SyncStepOutcome::NeedUnlock(remote));
                };

                // 用派生密钥解密云端密文
                let d_key = derived.clone();
                let email_c = email_bg.clone();
                let nonce = remote.nonce_b64.clone();
                let cipher = remote.ciphertext_b64.clone();
                let inc_sec = remote.includes_secrets;
                let remote_payload = match tokio::task::spawn_blocking(move || {
                    sync_crypto::decrypt_payload(&d_key, &email_c, &nonce, &cipher, inc_sec)
                })
                .await
                .map_err(|_| {
                    SyncError::Message(
                        i18n::tr("解密任务异常中断", "Decryption task was interrupted").into(),
                    )
                })?
                {
                    Ok(p) => p,
                    Err(_) => return Ok(SyncStepOutcome::NeedUnlock(remote)),
                };

                let remote_newer = remote.version != base_version;
                let local_dirty = if fresh_local {
                    false
                } else {
                    base_version == 0 || last_local_hash != local_fp
                };
                let remote_meta = VaultMeta {
                    version: remote.version,
                    updated_at: remote.updated_at,
                    size_bytes: (remote.ciphertext_b64.len() * 3) / 4,
                };

                if !remote_newer && !local_dirty {
                    return Ok(SyncStepOutcome::UpToDate(remote_meta, derived));
                }
                if remote_newer && !local_dirty {
                    return Ok(SyncStepOutcome::DownloadOnly(remote, remote_payload, derived));
                }
                if remote_newer && local_dirty {
                    return Ok(SyncStepOutcome::Conflict(
                        remote,
                        remote_payload,
                        local_payload,
                        derived,
                    ));
                }

                // 仅本机有改动：若主机文件损坏则拒绝上传，防止空表覆盖云端。
                if broken_local {
                    return Err(SyncError::Message(
                        i18n::tr(
                            "本机主机列表文件损坏，已禁止自动上传以免覆盖云端；你可以选择从云端拉取恢复",
                            "Local host list is corrupted; upload disabled. You can restore from the cloud backup instead.",
                        )
                        .into(),
                    ));
                }

                // 加密并带乐观锁上传
                let key_enc = derived.clone();
                let email_c = email_bg.clone();
                let payload_c = local_payload.clone();
                let blob = tokio::task::spawn_blocking(move || {
                    sync_crypto::encrypt_payload(&key_enc, &email_c, &payload_c, include_secrets)
                })
                .await
                .map_err(|_| {
                    SyncError::Message(
                        i18n::tr("加密任务异常中断", "Encryption task was interrupted").into(),
                    )
                })?
                .map_err(SyncError::Message)?;
                let body = PutVaultBody {
                    base_version: remote.version,
                    force: false,
                    salt_b64: blob.salt_b64,
                    kdf_params: blob.kdf_params,
                    nonce_b64: blob.nonce_b64,
                    ciphertext_b64: blob.ciphertext_b64,
                    includes_secrets: include_secrets,
                    client_meta: client_os_meta(),
                };
                match sync::put_vault(&url_bg, &tok_bg, &body).await? {
                    PutVaultOutcome::Saved(meta) => {
                        Ok(SyncStepOutcome::Uploaded(meta, derived, local_fp))
                    }
                    PutVaultOutcome::Conflict(Some(latest)) => {
                        // 极短窗口里另一台设备先上传了：立刻解密最新云端版本弹冲突框
                        let d_key = derived.clone();
                        let email_c = email_bg.clone();
                        let nonce = latest.nonce_b64.clone();
                        let cipher = latest.ciphertext_b64.clone();
                        let inc_sec = latest.includes_secrets;
                        let latest_payload = match tokio::task::spawn_blocking(move || {
                            sync_crypto::decrypt_payload(&d_key, &email_c, &nonce, &cipher, inc_sec)
                        })
                        .await
                        .ok()
                        .and_then(|r| r.ok())
                        {
                            Some(p) => p,
                            None => return Ok(SyncStepOutcome::NeedUnlock(latest)),
                        };
                        Ok(SyncStepOutcome::Conflict(
                            latest,
                            latest_payload,
                            local_payload,
                            derived,
                        ))
                    }
                    PutVaultOutcome::Conflict(None) => Ok(SyncStepOutcome::RemoteCleared),
                }
            });

            let _ = this.update(cx, |this, _| {
                if let Some(Dialog::Account(modal)) = &mut this.dialog
                    && modal.op_gen == op_id
                {
                    modal.abort = Some(abort);
                }
            });

            let Ok(res) = rx.await else {
                return;
            };
            let _ = this.update_in(cx, |this, window, cx| match res {
                Err(SyncError::Unauthorized(msg)) => {
                    this.handle_sync_unauthorized(&msg, window, cx);
                }
                Err(SyncError::Message(msg)) => {
                    if let Some(Dialog::Account(modal)) = &mut this.dialog
                        && modal.op_gen == op_id
                    {
                        modal.busy = None;
                        modal.abort = None;
                        modal.error = Some(msg.into());
                        cx.notify();
                    }
                }
                Ok(outcome) => {
                    if this.settings.sync.server_url != url || this.settings.sync.email != email {
                        return;
                    }
                    match outcome {
                        SyncStepOutcome::NeedSetPassphrase => {
                            let pf = this.build_passphrase_form(false, false, window, cx);
                            if let Some(Dialog::Account(modal)) = &mut this.dialog
                                && modal.op_gen == op_id
                            {
                                modal.busy = None;
                                modal.abort = None;
                                modal.view = AccountView::SetPassphrase(pf);
                            }
                        }
                        SyncStepOutcome::NeedUnlock(remote) => {
                            let uf = this.build_unlock_form(remote, window, cx);
                            if let Some(Dialog::Account(modal)) = &mut this.dialog
                                && modal.op_gen == op_id
                            {
                                modal.busy = None;
                                modal.abort = None;
                                modal.view = AccountView::Unlock(uf);
                            }
                        }
                        SyncStepOutcome::RemoteCleared => {
                            this.settings.sync.base_version = 0;
                            this.settings.sync.last_local_hash.clear();
                            let _ = this.settings.save(&data_dir());
                            if let Some(sess) = &mut this.sync_session {
                                sess.remote_meta = None;
                                sess.attention = false;
                            }
                            if let Some(Dialog::Account(modal)) = &mut this.dialog
                                && modal.op_gen == op_id
                            {
                                modal.busy = None;
                                modal.abort = None;
                                modal.view = AccountView::Overview;
                                modal.info = Some(
                                    i18n::tr(
                                        "云端加密仓库已被清空，请再次点击「开启云同步」重新上传",
                                        "Cloud vault was cleared. Click \"Enable Sync\" again to re-upload.",
                                    )
                                    .into(),
                                );
                            }
                        }
                        SyncStepOutcome::UpToDate(meta, key) => {
                            this.record_sync_success(
                                &url,
                                &email,
                                token,
                                key,
                                meta,
                                Some(this.snapshot_base_fingerprint()),
                            );
                            if let Some(Dialog::Account(modal)) = &mut this.dialog
                                && modal.op_gen == op_id
                            {
                                modal.busy = None;
                                modal.abort = None;
                                modal.view = AccountView::Overview;
                                modal.info = Some(
                                    i18n::tr("本机数据已是最新，无需上传或下载", "Already up to date")
                                        .into(),
                                );
                            }
                        }
                        SyncStepOutcome::Uploaded(meta, key, fp) => {
                            let ver = meta.version;
                            this.record_sync_success(&url, &email, token, key, meta, Some(fp));
                            if let Some(Dialog::Account(modal)) = &mut this.dialog
                                && modal.op_gen == op_id
                            {
                                modal.busy = None;
                                modal.abort = None;
                                modal.view = AccountView::Overview;
                                modal.info = Some(
                                    match i18n::live() {
                                        Lang::ZhCn => format!("已加密同步到云端（版本 v{ver}）"),
                                        Lang::En => format!("Encrypted and synced to cloud (v{ver})"),
                                    }
                                    .into(),
                                );
                            }
                        }
                        SyncStepOutcome::DownloadOnly(remote, remote_payload, key) => {
                            if let Err(err) = this.apply_synced_payload(&remote_payload, window, cx)
                            {
                                if let Some(Dialog::Account(modal)) = &mut this.dialog
                                    && modal.op_gen == op_id
                                {
                                    modal.busy = None;
                                    modal.abort = None;
                                    modal.error = Some(err.into());
                                }
                            } else {
                                let ver = remote.version;
                                let meta = VaultMeta {
                                    version: remote.version,
                                    updated_at: remote.updated_at,
                                    size_bytes: (remote.ciphertext_b64.len() * 3) / 4,
                                };
                                let fp = this.snapshot_base_fingerprint();
                                this.record_sync_success(&url, &email, token, key, meta, Some(fp));
                                if let Some(Dialog::Account(modal)) = &mut this.dialog
                                    && modal.op_gen == op_id
                                {
                                    modal.busy = None;
                                    modal.abort = None;
                                    modal.view = AccountView::Overview;
                                    modal.info = Some(
                                        match i18n::live() {
                                            Lang::ZhCn => format!(
                                                "已从云端解密并更新至版本 v{ver}（已自动备份原配置）"
                                            ),
                                            Lang::En => format!(
                                                "Decrypted and updated to v{ver} (local backup saved)"
                                            ),
                                        }
                                        .into(),
                                    );
                                }
                            }
                        }
                        SyncStepOutcome::Conflict(remote, remote_payload, local_payload, key) => {
                            let meta = VaultMeta {
                                version: remote.version,
                                updated_at: remote.updated_at,
                                size_bytes: (remote.ciphertext_b64.len() * 3) / 4,
                            };
                            let existing_ai = this
                                .sync_session
                                .as_ref()
                                .filter(|s| s.server_url == url && s.email == email)
                                .and_then(|s| s.ai_quota.clone());
                            this.sync_session = Some(SyncSession {
                                server_url: url,
                                email,
                                token,
                                unlocked: Some(key),
                                remote_meta: Some(meta),
                                attention: true,
                                ai_quota: existing_ai,
                            });
                            if let Some(Dialog::Account(modal)) = &mut this.dialog
                                && modal.op_gen == op_id
                            {
                                modal.busy = None;
                                modal.abort = None;
                                modal.view = AccountView::Conflict(ConflictForm {
                                    base_version,
                                    local_payload,
                                    remote_vault: remote,
                                    remote_payload,
                                    choice: ConflictChoice::Merge,
                                });
                            }
                        }
                    }
                    cx.notify();
                }
            });
        });

        if let Some(Dialog::Account(modal)) = &mut self.dialog {
            modal._task = Some(task);
        }
        cx.notify();
    }

    fn snapshot_base_fingerprint(&self) -> String {
        let (p, _) = self.snapshot_local_base();
        sync_crypto::payload_fingerprint(&p)
    }

    fn record_sync_success(
        &mut self,
        url: &str,
        email: &str,
        token: Zeroizing<String>,
        key: DerivedKey,
        meta: VaultMeta,
        local_hash: Option<String>,
    ) {
        self.settings.sync.base_version = meta.version;
        self.settings.sync.last_sync_at = Some(SyncPayload::now_secs());
        self.settings.sync.last_cipher_bytes = meta.size_bytes;
        if let Some(h) = local_hash {
            self.settings.sync.last_local_hash = h;
        }
        let existing_ai = self
            .sync_session
            .as_ref()
            .filter(|s| s.server_url == url && s.email == email)
            .and_then(|s| s.ai_quota.clone());
        let _ = self.settings.save(&data_dir());
        self.sync_session = Some(SyncSession {
            server_url: url.to_string(),
            email: email.to_string(),
            token,
            unlocked: Some(key),
            remote_meta: Some(meta),
            attention: false,
            ai_quota: existing_ai,
        });
    }

    pub(super) fn apply_cloud_ai_quota(
        &mut self,
        expected_gen: u64,
        url: &str,
        email: &str,
        token: Zeroizing<String>,
        quota: sync::CloudAiQuota,
    ) {
        if self.sync_session_gen != expected_gen
            || self.settings.sync.server_url != url
            || self.settings.sync.email != email
        {
            return;
        }
        if let Some(sess) = &mut self.sync_session
            && sess.server_url == url
            && sess.email == email
        {
            sess.ai_quota = Some(quota);
        } else {
            self.sync_session = Some(SyncSession {
                server_url: url.to_string(),
                email: email.to_string(),
                token,
                unlocked: None,
                remote_meta: None,
                attention: false,
                ai_quota: Some(quota),
            });
        }
    }

    pub(super) fn apply_cloud_quota_update(
        &mut self,
        expected_gen: u64,
        url: &str,
        email: &str,
        token: Option<Zeroizing<String>>,
        upd: &crate::ai::CloudQuotaUpdate,
    ) {
        if self.sync_session_gen != expected_gen
            || self.settings.sync.server_url != url
            || self.settings.sync.email != email
        {
            return;
        }
        if self.sync_session.is_none()
            && let Some(tok) = token
        {
            self.sync_session = Some(SyncSession {
                server_url: url.to_string(),
                email: email.to_string(),
                token: tok,
                unlocked: None,
                remote_meta: None,
                attention: false,
                ai_quota: None,
            });
        }
        let Some(sess) = &mut self.sync_session else {
            return;
        };
        if sess.server_url != url || sess.email != email {
            return;
        }
        let q = sess.ai_quota.get_or_insert_with(|| sync::CloudAiQuota {
            enabled: true,
            ..Default::default()
        });
        q.enabled = true;
        q.quota_limit = upd.quota_limit;
        q.quota_used = upd.quota_used;
        q.quota_remaining = upd.quota_remaining;
        q.tokens_used = upd.tokens_used;
        if upd.request_tokens > 0 && !upd.model.is_empty() {
            q.recent.insert(
                0,
                sync::CloudAiUsageItem {
                    id: 0,
                    model: upd.model.clone(),
                    prompt_tokens: 0,
                    completion_tokens: 0,
                    total_tokens: upd.request_tokens,
                    quota_cost: 1,
                    created_at: SyncPayload::now_secs() as i64,
                },
            );
            q.recent.truncate(20);
        }
    }

    /// 打开「修改主口令」子界面。
    pub(super) fn open_change_passphrase(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let pf = self.build_passphrase_form(true, false, window, cx);
        if let Some(Dialog::Account(modal)) = &mut self.dialog {
            if modal.is_busy() {
                return;
            }
            modal.error = None;
            modal.info = None;
            modal.view = AccountView::SetPassphrase(pf);
            cx.notify();
        }
    }

    /// 提交「设置 / 修改 / 重建 同步主口令」并加密上传。
    pub(super) fn submit_set_passphrase(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.broken.is_some() {
            return self.set_account_error(
                i18n::tr(
                    "本机主机列表文件损坏，请先修复或从云端恢复后再上传",
                    "Local host list is corrupted. Repair it or restore from cloud before uploading.",
                ),
                cx,
            );
        }
        let (changing, force_rebuild, pw, confirm, remember) = match &self.dialog {
            Some(Dialog::Account(modal)) => {
                if modal.is_busy() {
                    return;
                }
                match &modal.view {
                    AccountView::SetPassphrase(f) => (
                        f.changing,
                        f.force_rebuild,
                        f.passphrase.read(cx).value().to_string(),
                        f.confirm.read(cx).value().to_string(),
                        f.remember_in_keychain,
                    ),
                    _ => return,
                }
            }
            _ => return,
        };
        if let Err(err) = sync_crypto::validate_new_passphrase(&pw) {
            return self.set_account_error(err, cx);
        }
        if pw != confirm {
            return self.set_account_error(
                i18n::tr("两次输入的主口令不一致", "Passphrases do not match"),
                cx,
            );
        }

        let url = self.settings.sync.server_url.clone();
        let email = self.settings.sync.email.clone();
        let base_version = if changing {
            self.settings.sync.base_version
        } else {
            0
        };
        let include_secrets = self.settings.sync.sync_secrets;
        let (local_base, secret_refs) = self.snapshot_local_base();
        let cached_token = self
            .sync_session
            .as_ref()
            .filter(|s| s.server_url == url && s.email == email)
            .map(|s| Zeroizing::new((*s.token).clone()));

        let op_id = match &mut self.dialog {
            Some(Dialog::Account(modal)) => {
                modal.cancel_inflight();
                modal.error = None;
                modal.busy = Some(
                    i18n::tr(
                        "正在生成本机密钥并加密上传…",
                        "Deriving local key and encrypting…",
                    )
                    .into(),
                );
                modal.op_gen
            }
            _ => return,
        };

        let task = cx.spawn_in(window, async move |this, cx| {
            let token = match cached_token {
                Some(t) => t,
                None => {
                    let slot = Slot::of_sync_token(&url, &email);
                    match secret::enqueue(move || slot.read()).await {
                        Ok(Ok(Some(t))) if !t.is_empty() => Zeroizing::new(t),
                        _ => {
                            let _ = this.update_in(cx, |this, window, cx| {
                                this.handle_sync_unauthorized(
                                    i18n::tr(
                                        "登录已失效，请重新登录",
                                        "Session expired. Please sign in again.",
                                    ),
                                    window,
                                    cx,
                                );
                            });
                            return;
                        }
                    }
                }
            };

            let mut local_payload = local_base;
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
                local_payload.secrets = Some(collected);
            }
            let local_fp = sync_crypto::payload_fingerprint(&local_payload);

            let url_bg = url.clone();
            let email_bg = email.clone();
            let tok_bg = Zeroizing::new((*token).clone());
            let pw_bg = Zeroizing::new(pw);
            let pw_for_keychain = Zeroizing::new((*pw_bg).clone());

            let (abort, rx) = sync::spawn_op(async move {
                let kdf = KdfParams::default();
                let salt = sync_crypto::generate_salt_b64().map_err(SyncError::Message)?;
                let kdf_c = kdf.clone();
                let salt_c = salt.clone();
                let derived = tokio::task::spawn_blocking(move || {
                    sync_crypto::derive_key(&pw_bg, &salt_c, &kdf_c)
                })
                .await
                .map_err(|_| {
                    SyncError::Message(
                        i18n::tr("派生密钥失败", "Failed to derive encryption key").into(),
                    )
                })?
                .map_err(SyncError::Message)?;

                let d_enc = derived.clone();
                let email_c = email_bg.clone();
                let blob = tokio::task::spawn_blocking(move || {
                    sync_crypto::encrypt_payload(&d_enc, &email_c, &local_payload, include_secrets)
                })
                .await
                .map_err(|_| {
                    SyncError::Message(
                        i18n::tr("加密同步数据失败", "Failed to encrypt sync data").into(),
                    )
                })?
                .map_err(SyncError::Message)?;

                let body = PutVaultBody {
                    base_version,
                    force: force_rebuild,
                    salt_b64: blob.salt_b64,
                    kdf_params: blob.kdf_params,
                    nonce_b64: blob.nonce_b64,
                    ciphertext_b64: blob.ciphertext_b64,
                    includes_secrets: include_secrets,
                    client_meta: client_os_meta(),
                };
                let put = sync::put_vault(&url_bg, &tok_bg, &body).await?;
                Ok::<_, SyncError>((put, derived))
            });

            let _ = this.update(cx, |this, _| {
                if let Some(Dialog::Account(modal)) = &mut this.dialog
                    && modal.op_gen == op_id
                {
                    modal.abort = Some(abort);
                }
            });

            let Ok(res) = rx.await else {
                return;
            };
            match res {
                Err(SyncError::Unauthorized(msg)) => {
                    let _ = this.update_in(cx, |this, window, cx| {
                        this.handle_sync_unauthorized(&msg, window, cx);
                    });
                }
                Err(SyncError::Message(msg)) => {
                    let _ = this.update(cx, |this, cx| {
                        if let Some(Dialog::Account(modal)) = &mut this.dialog
                            && modal.op_gen == op_id
                        {
                            modal.busy = None;
                            modal.abort = None;
                            modal.error = Some(msg.into());
                            cx.notify();
                        }
                    });
                }
                Ok((PutVaultOutcome::Conflict(Some(remote)), _)) => {
                    let _ = this.update_in(cx, |this, window, cx| {
                        if changing {
                            if let Some(Dialog::Account(modal)) = &mut this.dialog
                                && modal.op_gen == op_id
                            {
                                modal.busy = None;
                                modal.abort = None;
                                modal.view = AccountView::Overview;
                                modal.error = Some(
                                    i18n::tr(
                                        "云端已被其他设备更新，请先同步最新数据后再修改主口令",
                                        "Cloud vault was updated by another device. Sync first before changing your passphrase.",
                                    )
                                    .into(),
                                );
                                window.focus(&this.dialog_focus, cx);
                                cx.notify();
                            }
                        } else {
                            let uf = this.build_unlock_form(remote, window, cx);
                            if let Some(Dialog::Account(modal)) = &mut this.dialog
                                && modal.op_gen == op_id
                            {
                                modal.busy = None;
                                modal.abort = None;
                                modal.error = Some(
                                    i18n::tr(
                                        "云端已存在其他设备上传的加密仓库，请先输入原主口令解锁或重建",
                                        "An encrypted vault already exists on the server. Unlock with your existing passphrase or rebuild.",
                                    )
                                    .into(),
                                );
                                modal.view = AccountView::Unlock(uf);
                                cx.notify();
                            }
                        }
                    });
                }
                Ok((PutVaultOutcome::Conflict(None), _)) => {
                    let _ = this.update_in(cx, |this, window, cx| {
                        this.settings.sync.base_version = 0;
                        this.settings.sync.last_local_hash.clear();
                        let _ = this.settings.save(&data_dir());
                        if let Some(Dialog::Account(modal)) = &mut this.dialog
                            && modal.op_gen == op_id
                        {
                            modal.busy = None;
                            modal.abort = None;
                            modal.view = AccountView::Overview;
                            modal.info = Some(
                                i18n::tr(
                                    "云端仓库已被清空，请重试设置同步主口令",
                                    "Cloud vault was cleared. Please try setting your passphrase again.",
                                )
                                .into(),
                            );
                            window.focus(&this.dialog_focus, cx);
                            cx.notify();
                        }
                    });
                }
                Ok((PutVaultOutcome::Saved(meta), derived)) => {
                    let still_valid = this
                        .update(cx, |this, _| {
                            matches!(&this.dialog, Some(Dialog::Account(m)) if m.op_gen == op_id)
                                && this.settings.sync.server_url == url
                                && this.settings.sync.email == email
                        })
                        .unwrap_or(false);
                    if !still_valid {
                        return;
                    }
                    let pslot = Slot::of_sync_passphrase(&url, &email);
                    let remembered_ok = if remember {
                        matches!(secret::enqueue(move || pslot.write(&pw_for_keychain)).await, Ok(Ok(())))
                    } else {
                        let _ = secret::enqueue(move || pslot.delete()).await;
                        false
                    };
                    let _ = this.update_in(cx, |this, window, cx| {
                        if this.settings.sync.server_url != url || this.settings.sync.email != email
                        {
                            return;
                        }
                        this.settings.sync.remember_passphrase = remembered_ok;
                        let ver = meta.version;
                        this.record_sync_success(&url, &email, token, derived, meta, Some(local_fp));
                        if let Some(Dialog::Account(modal)) = &mut this.dialog
                            && modal.op_gen == op_id
                        {
                            modal.busy = None;
                            modal.abort = None;
                            modal.view = AccountView::Overview;
                            modal.info = Some(
                                if force_rebuild {
                                    match i18n::live() {
                                        Lang::ZhCn => format!("已用新主口令重建云端仓库（版本 v{ver}）"),
                                        Lang::En => format!("Cloud vault rebuilt with new passphrase (v{ver})"),
                                    }
                                } else if changing {
                                    match i18n::live() {
                                        Lang::ZhCn => format!("主口令已更新并重新加密上传（版本 v{ver}）"),
                                        Lang::En => format!("Passphrase updated and vault re-encrypted (v{ver})"),
                                    }
                                } else {
                                    match i18n::live() {
                                        Lang::ZhCn => format!("端到端加密已启用，首次同步完成（版本 v{ver}）"),
                                        Lang::En => format!("End-to-end encryption enabled; initial sync complete (v{ver})"),
                                    }
                                }
                                .into(),
                            );
                            window.focus(&this.dialog_focus, cx);
                        }
                        cx.notify();
                    });
                }
            }
        });

        if let Some(Dialog::Account(modal)) = &mut self.dialog {
            modal._task = Some(task);
        }
        cx.notify();
    }

    /// 新设备输入主口令解锁云端密文。
    pub(super) fn submit_unlock(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let (remote, pw, remember) = match &self.dialog {
            Some(Dialog::Account(modal)) => {
                if modal.is_busy() {
                    return;
                }
                match &modal.view {
                    AccountView::Unlock(f) => (
                        f.remote.clone(),
                        f.passphrase.read(cx).value().to_string(),
                        f.remember_in_keychain,
                    ),
                    _ => return,
                }
            }
            _ => return,
        };
        if pw.is_empty() {
            return self.set_account_error(
                i18n::tr("请输入同步主口令", "Enter your sync passphrase"),
                cx,
            );
        }

        let url = self.settings.sync.server_url.clone();
        let email = self.settings.sync.email.clone();
        let base_version = self.settings.sync.base_version;
        let last_local_hash = self.settings.sync.last_local_hash.clone();
        let fresh_local = self.is_fresh_default_local();
        let include_secrets = self.settings.sync.sync_secrets;
        let (local_base, secret_refs) = self.snapshot_local_base();
        let cached_token = self
            .sync_session
            .as_ref()
            .filter(|s| s.server_url == url && s.email == email)
            .map(|s| Zeroizing::new((*s.token).clone()));

        let op_id = match &mut self.dialog {
            Some(Dialog::Account(modal)) => {
                modal.cancel_inflight();
                modal.error = None;
                modal.busy = Some(
                    i18n::tr(
                        "正在验证主口令并解密云端数据…",
                        "Verifying passphrase and decrypting…",
                    )
                    .into(),
                );
                modal.op_gen
            }
            _ => return,
        };

        let task = cx.spawn_in(window, async move |this, cx| {
            let token = match cached_token {
                Some(t) => t,
                None => {
                    let slot = Slot::of_sync_token(&url, &email);
                    match secret::enqueue(move || slot.read()).await {
                        Ok(Ok(Some(t))) if !t.is_empty() => Zeroizing::new(t),
                        _ => {
                            let _ = this.update_in(cx, |this, window, cx| {
                                this.handle_sync_unauthorized(
                                    i18n::tr(
                                        "登录已失效，请重新登录",
                                        "Session expired. Please sign in again.",
                                    ),
                                    window,
                                    cx,
                                );
                            });
                            return;
                        }
                    }
                }
            };

            let mut local_payload = local_base;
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
                local_payload.secrets = Some(collected);
            }
            let local_fp = sync_crypto::payload_fingerprint(&local_payload);

            let email_bg = email.clone();
            let remote_bg = remote.clone();
            let pw_bg = Zeroizing::new(pw);
            let pw_for_keychain = Zeroizing::new((*pw_bg).clone());

            let (abort, rx) = sync::spawn_op(async move {
                let salt = remote_bg.salt_b64.clone();
                let kdf = remote_bg.kdf_params.clone();
                let derived = tokio::task::spawn_blocking(move || {
                    sync_crypto::derive_key(&pw_bg, &salt, &kdf)
                })
                .await
                .map_err(|_| {
                    i18n::tr("派生解密密钥失败", "Failed to derive decryption key").to_string()
                })??;

                let d_dec = derived.clone();
                let nonce = remote_bg.nonce_b64.clone();
                let cipher = remote_bg.ciphertext_b64.clone();
                let inc_sec = remote_bg.includes_secrets;
                let remote_payload = tokio::task::spawn_blocking(move || {
                    sync_crypto::decrypt_payload(&d_dec, &email_bg, &nonce, &cipher, inc_sec)
                })
                .await
                .map_err(|_| i18n::tr("解密任务中断", "Decryption task was interrupted").to_string())??;
                Ok::<_, String>((derived, remote_payload))
            });

            let _ = this.update(cx, |this, _| {
                if let Some(Dialog::Account(modal)) = &mut this.dialog
                    && modal.op_gen == op_id
                {
                    modal.abort = Some(abort);
                }
            });

            let Ok(res) = rx.await else {
                return;
            };
            let (derived, remote_payload) = match res {
                Ok(v) => v,
                Err(err) => {
                    let _ = this.update(cx, |this, cx| {
                        if let Some(Dialog::Account(modal)) = &mut this.dialog
                            && modal.op_gen == op_id
                        {
                            modal.busy = None;
                            modal.abort = None;
                            modal.error = Some(err.into());
                            cx.notify();
                        }
                    });
                    return;
                }
            };

            let still_valid = this
                .update(cx, |this, _| {
                    matches!(&this.dialog, Some(Dialog::Account(m)) if m.op_gen == op_id)
                        && this.settings.sync.server_url == url
                        && this.settings.sync.email == email
                })
                .unwrap_or(false);
            if !still_valid {
                return;
            }
            let pslot = Slot::of_sync_passphrase(&url, &email);
            let remembered_ok = if remember {
                matches!(secret::enqueue(move || pslot.write(&pw_for_keychain)).await, Ok(Ok(())))
            } else {
                let _ = secret::enqueue(move || pslot.delete()).await;
                false
            };

            let _ = this.update_in(cx, |this, window, cx| {
                if this.settings.sync.server_url != url || this.settings.sync.email != email {
                    return;
                }
                this.settings.sync.remember_passphrase = remembered_ok;
                let _ = this.settings.save(&data_dir());
                let local_dirty = if fresh_local {
                    false
                } else {
                    base_version == 0 || last_local_hash != local_fp
                };
                let remote_newer = remote.version != base_version;
                let meta = VaultMeta {
                    version: remote.version,
                    updated_at: remote.updated_at,
                    size_bytes: (remote.ciphertext_b64.len() * 3) / 4,
                };

                if !remote_newer && !local_dirty {
                    this.record_sync_success(&url, &email, token, derived, meta, Some(local_fp));
                    if let Some(Dialog::Account(modal)) = &mut this.dialog
                        && modal.op_gen == op_id
                    {
                        modal.busy = None;
                        modal.abort = None;
                        modal.view = AccountView::Overview;
                        modal.info = Some(
                            i18n::tr(
                                "已解锁，本机数据与云端一致",
                                "Unlocked. Local data matches the cloud vault.",
                            )
                            .into(),
                        );
                        window.focus(&this.dialog_focus, cx);
                    }
                } else if !local_dirty {
                    if let Err(err) = this.apply_synced_payload(&remote_payload, window, cx) {
                        if let Some(Dialog::Account(modal)) = &mut this.dialog
                            && modal.op_gen == op_id
                        {
                            modal.busy = None;
                            modal.abort = None;
                            modal.error = Some(err.into());
                        }
                    } else {
                        let ver = remote.version;
                        let fp = this.snapshot_base_fingerprint();
                        this.record_sync_success(&url, &email, token, derived, meta, Some(fp));
                        if let Some(Dialog::Account(modal)) = &mut this.dialog
                            && modal.op_gen == op_id
                        {
                            modal.busy = None;
                            modal.abort = None;
                            modal.view = AccountView::Overview;
                            modal.info = Some(
                                match i18n::live() {
                                    Lang::ZhCn => format!("解锁成功，已同步云端版本 v{ver}"),
                                    Lang::En => format!("Unlocked and synced cloud version v{ver}"),
                                }
                                .into(),
                            );
                            window.focus(&this.dialog_focus, cx);
                        }
                    }
                } else if !remote_newer {
                    // 云端未变、仅本机有改动：直接走常规加密上传，不误弹冲突框。
                    let existing_ai = this
                        .sync_session
                        .as_ref()
                        .filter(|s| s.server_url == url && s.email == email)
                        .and_then(|s| s.ai_quota.clone());
                    this.sync_session = Some(SyncSession {
                        server_url: url,
                        email,
                        token,
                        unlocked: Some(derived),
                        remote_meta: Some(meta),
                        attention: false,
                        ai_quota: existing_ai,
                    });
                    if let Some(Dialog::Account(modal)) = &mut this.dialog
                        && modal.op_gen == op_id
                    {
                        modal.busy = None;
                        modal.abort = None;
                        modal.view = AccountView::Overview;
                        window.focus(&this.dialog_focus, cx);
                    }
                    this.trigger_sync(window, cx);
                    return;
                } else {
                    let existing_ai = this
                        .sync_session
                        .as_ref()
                        .filter(|s| s.server_url == url && s.email == email)
                        .and_then(|s| s.ai_quota.clone());
                    this.sync_session = Some(SyncSession {
                        server_url: url,
                        email,
                        token,
                        unlocked: Some(derived),
                        remote_meta: Some(meta),
                        attention: true,
                        ai_quota: existing_ai,
                    });
                    if let Some(Dialog::Account(modal)) = &mut this.dialog
                        && modal.op_gen == op_id
                    {
                        modal.busy = None;
                        modal.abort = None;
                        modal.view = AccountView::Conflict(ConflictForm {
                            base_version,
                            local_payload,
                            remote_vault: remote,
                            remote_payload,
                            choice: ConflictChoice::Merge,
                        });
                        window.focus(&this.dialog_focus, cx);
                    }
                }
                cx.notify();
            });
        });

        if let Some(Dialog::Account(modal)) = &mut self.dialog {
            modal._task = Some(task);
        }
        cx.notify();
    }

    /// 按用户选择的冲突方案（智能合并 / 以云端为准 / 以本机为准）完成同步。
    pub(super) fn submit_conflict(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let (choice, local_payload, remote_vault, remote_payload) = match &self.dialog {
            Some(Dialog::Account(modal)) => {
                if modal.is_busy() {
                    return;
                }
                match &modal.view {
                    AccountView::Conflict(c) => (
                        c.choice,
                        c.local_payload.clone(),
                        c.remote_vault.clone(),
                        c.remote_payload.clone(),
                    ),
                    _ => return,
                }
            }
            _ => return,
        };
        if choice != ConflictChoice::Cloud && self.broken.is_some() {
            return self.set_account_error(
                i18n::tr(
                    "本机主机列表文件损坏，当前只允许选择「以云端为准」进行恢复",
                    "Local host list is corrupted. Choose \"Use Cloud\" to recover.",
                ),
                cx,
            );
        }
        let Some(sess) = &self.sync_session else {
            return;
        };
        let Some(derived) = sess.unlocked.clone() else {
            return;
        };
        let url = sess.server_url.clone();
        let email = sess.email.clone();
        let token = Zeroizing::new((*sess.token).clone());
        let include_secrets = self.settings.sync.sync_secrets;

        if choice == ConflictChoice::Cloud {
            if let Err(err) = self.apply_synced_payload(&remote_payload, window, cx) {
                return self.set_account_error(err, cx);
            }
            let ver = remote_vault.version;
            let meta = VaultMeta {
                version: remote_vault.version,
                updated_at: remote_vault.updated_at,
                size_bytes: (remote_vault.ciphertext_b64.len() * 3) / 4,
            };
            let fp = self.snapshot_base_fingerprint();
            self.record_sync_success(&url, &email, token, derived, meta, Some(fp));
            if let Some(Dialog::Account(modal)) = &mut self.dialog {
                modal.view = AccountView::Overview;
                modal.error = None;
                modal.info = Some(
                    match i18n::live() {
                        Lang::ZhCn => format!(
                            "已按云端版本 v{ver} 更新本机（原配置已自动备份在 sync-backups）"
                        ),
                        Lang::En => format!(
                            "Updated local config to cloud v{ver} (backup saved in sync-backups)"
                        ),
                    }
                    .into(),
                );
            }
            cx.notify();
            return;
        }

        // 智能合并时如果云端已包含密钥库，即使本机关闭了密码同步也要原样保留云端密钥库，避免误清另一台设备的云端密码；
        // `apply_synced_payload` 仍严格按本机 `sync_secrets` 开关决定是否写入本机钥匙串。
        let upload_include_secrets = match choice {
            ConflictChoice::Merge => include_secrets || remote_vault.includes_secrets,
            ConflictChoice::Local => include_secrets,
            ConflictChoice::Cloud => unreachable!(),
        };
        let next_payload = match choice {
            ConflictChoice::Merge => {
                sync_crypto::merge_payloads(&local_payload, &remote_payload, upload_include_secrets)
            }
            ConflictChoice::Local => local_payload,
            ConflictChoice::Cloud => unreachable!(),
        };
        let next_fp = sync_crypto::payload_fingerprint(&next_payload);

        let op_id = match &mut self.dialog {
            Some(Dialog::Account(modal)) => {
                modal.cancel_inflight();
                modal.error = None;
                modal.busy = Some(
                    i18n::tr("正在加密并推送到云端…", "Encrypting and uploading to cloud…").into(),
                );
                modal.op_gen
            }
            _ => return,
        };

        let url_bg = url.clone();
        let email_bg = email.clone();
        let tok_bg = Zeroizing::new((*token).clone());
        let derived_bg = derived.clone();
        let payload_bg = next_payload.clone();
        let remote_ver = remote_vault.version;

        let (abort, rx) = sync::spawn_op(async move {
            let d_enc = derived_bg.clone();
            let email_c = email_bg.clone();
            let blob = tokio::task::spawn_blocking(move || {
                sync_crypto::encrypt_payload(
                    &d_enc,
                    &email_c,
                    &payload_bg,
                    upload_include_secrets,
                )
            })
            .await
            .map_err(|_| {
                SyncError::Message(
                    i18n::tr("加密任务中断", "Encryption task was interrupted").into(),
                )
            })?
            .map_err(SyncError::Message)?;
            let body = PutVaultBody {
                base_version: remote_ver,
                force: false,
                salt_b64: blob.salt_b64,
                kdf_params: blob.kdf_params,
                nonce_b64: blob.nonce_b64,
                ciphertext_b64: blob.ciphertext_b64,
                includes_secrets: upload_include_secrets,
                client_meta: client_os_meta(),
            };
            sync::put_vault(&url_bg, &tok_bg, &body).await
        });

        let task = cx.spawn_in(window, async move |this, cx| {
            let Ok(res) = rx.await else {
                return;
            };
            let _ = this.update_in(cx, |this, window, cx| match res {
                Err(SyncError::Unauthorized(msg)) => {
                    this.handle_sync_unauthorized(&msg, window, cx);
                }
                Err(SyncError::Message(msg)) => {
                    if let Some(Dialog::Account(modal)) = &mut this.dialog
                        && modal.op_gen == op_id
                    {
                        modal.busy = None;
                        modal.abort = None;
                        modal.error = Some(msg.into());
                        cx.notify();
                    }
                }
                Ok(PutVaultOutcome::Conflict(None)) => {
                    this.settings.sync.base_version = 0;
                    this.settings.sync.last_local_hash.clear();
                    let _ = this.settings.save(&data_dir());
                    if let Some(Dialog::Account(modal)) = &mut this.dialog
                        && modal.op_gen == op_id
                    {
                        modal.busy = None;
                        modal.abort = None;
                        modal.view = AccountView::Overview;
                        modal.error = Some(
                            i18n::tr(
                                "云端仓库已被清空，请返回重新同步",
                                "Cloud vault was cleared. Return and sync again.",
                            )
                            .into(),
                        );
                        cx.notify();
                    }
                }
                Ok(PutVaultOutcome::Conflict(Some(_))) => {
                    if let Some(Dialog::Account(modal)) = &mut this.dialog
                        && modal.op_gen == op_id
                    {
                        modal.busy = None;
                        modal.abort = None;
                        modal.error = Some(
                            i18n::tr(
                                "刚才又有其他设备更新了云端，请返回再点一次「立即同步」",
                                "Another device just updated the cloud vault. Go back and click \"Sync Now\" again.",
                            )
                            .into(),
                        );
                        cx.notify();
                    }
                }
                Ok(PutVaultOutcome::Saved(meta)) => {
                    if choice == ConflictChoice::Merge
                        && let Err(err) = this.apply_synced_payload(&next_payload, window, cx)
                    {
                        if let Some(Dialog::Account(modal)) = &mut this.dialog
                            && modal.op_gen == op_id
                        {
                            modal.busy = None;
                            modal.abort = None;
                            modal.error = Some(err.into());
                            cx.notify();
                        }
                        return;
                    }
                    let ver = meta.version;
                    let fp = if choice == ConflictChoice::Merge {
                        this.snapshot_base_fingerprint()
                    } else {
                        next_fp
                    };
                    this.record_sync_success(&url, &email, token, derived, meta, Some(fp));
                    if let Some(Dialog::Account(modal)) = &mut this.dialog
                        && modal.op_gen == op_id
                    {
                        modal.busy = None;
                        modal.abort = None;
                        modal.view = AccountView::Overview;
                        modal.info = Some(
                            if choice == ConflictChoice::Merge {
                                match i18n::live() {
                                    Lang::ZhCn => format!("已完成智能合并并上传至版本 v{ver}"),
                                    Lang::En => format!("Smart merge completed and uploaded (v{ver})"),
                                }
                            } else {
                                match i18n::live() {
                                    Lang::ZhCn => format!("已用本机配置覆盖云端（版本 v{ver}）"),
                                    Lang::En => format!("Cloud vault overwritten with local config (v{ver})"),
                                }
                            }
                            .into(),
                        );
                    }
                    cx.notify();
                }
            });
        });

        if let Some(Dialog::Account(modal)) = &mut self.dialog {
            modal.abort = Some(abort);
            modal._task = Some(task);
        }
        cx.notify();
    }

    pub(super) fn lock_sync_passphrase(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(Dialog::Account(modal)) = &self.dialog
            && modal.is_busy()
        {
            return;
        }
        let url = self.settings.sync.server_url.clone();
        let email = self.settings.sync.email.clone();
        if let Some(sess) = &mut self.sync_session {
            sess.unlocked = None;
        }
        self.settings.sync.remember_passphrase = false;
        let _ = self.settings.save(&data_dir());
        if !url.is_empty() && !email.is_empty() {
            let pslot = Slot::of_sync_passphrase(&url, &email);
            let _ = secret::enqueue(move || pslot.delete());
        }
        if let Some(Dialog::Account(modal)) = &mut self.dialog {
            modal.info = Some(
                i18n::tr(
                    "已锁定本机同步密钥，下次同步需重新输入主口令",
                    "Local sync key locked. Enter your passphrase next time you sync.",
                )
                .into(),
            );
            modal.error = None;
        }
        let _ = window;
        cx.notify();
    }

    pub(super) fn logout_account(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let url = self.settings.sync.server_url.clone();
        let email = self.settings.sync.email.clone();
        let sess_tok = self
            .sync_session
            .take()
            .map(|sess| (sess.server_url.clone(), Zeroizing::new((*sess.token).clone())));
        if let Some((u, t)) = sess_tok {
            let _ = sync::spawn_op(async move {
                let _ = sync::logout(&u, &t).await;
            });
            if !url.is_empty() && !email.is_empty() {
                let tslot = Slot::of_sync_token(&url, &email);
                let pslot = Slot::of_sync_passphrase(&url, &email);
                let _ = secret::enqueue(move || {
                    let _ = tslot.delete();
                    let _ = pslot.delete();
                });
            }
        } else if !url.is_empty() && !email.is_empty() {
            // 冷启动尚未刷新会话就点退出：先从钥匙串读回令牌通知服务端吊销，再删槽位。
            let u = url.clone();
            let tslot = Slot::of_sync_token(&url, &email);
            let pslot = Slot::of_sync_passphrase(&url, &email);
            let _ = secret::enqueue(move || {
                let tok = tslot.read().ok().flatten().filter(|s| !s.is_empty()).map(Zeroizing::new);
                let _ = tslot.delete();
                let _ = pslot.delete();
                if let Some(t) = tok {
                    let _ = sync::spawn_op(async move {
                        let _ = sync::logout(&u, &t).await;
                    });
                }
            });
        }
        self.sync_session_gen = self.sync_session_gen.wrapping_add(1);
        self.settings.sync.clear_account();
        if self.settings.ai.mode == crate::store::AiMode::Cloud {
            self.stop_cloud_ai_streams();
            self.settings.ai.mode = crate::store::AiMode::Local;
            self.refresh_ai_placeholders(window, cx);
        }
        let _ = self.settings.save(&data_dir());

        let form = self.build_auth_form(&url, "", false, window, cx);
        if let Some(Dialog::Account(modal)) = &mut self.dialog {
            modal.cancel_inflight();
            modal.view = AccountView::Auth(form);
            modal.error = None;
            modal.info = Some(
                i18n::tr(
                    "已退出登录，本机保存的主机和配置不受影响",
                    "Signed out. Your local hosts and settings remain intact.",
                )
                .into(),
            );
        }
        let note = Notification::new()
            .message(i18n::tr("已退出云同步账号", "Signed out of sync account"))
            .with_type(NotificationType::Info);
        window.push_notification(note, cx);
        cx.notify();
    }

    pub(super) fn toggle_sync_secrets(&mut self, on: bool, cx: &mut Context<Self>) {
        if let Some(Dialog::Account(modal)) = &self.dialog
            && modal.is_busy()
        {
            return;
        }
        self.settings.sync.sync_secrets = on;
        self.settings.sync.last_local_hash.clear();
        let _ = self.settings.save(&data_dir());
        if let Some(Dialog::Account(modal)) = &mut self.dialog {
            modal.info = Some(
                if on {
                    i18n::tr(
                        "已开启加密同步密码与密钥库，点「立即同步」生效",
                        "Encrypted password & key sync enabled. Click \"Sync Now\" to apply.",
                    )
                } else {
                    i18n::tr(
                        "已关闭同步密码与密钥库，下次同步将不再上传密码",
                        "Password & key sync disabled. Future syncs will exclude secrets.",
                    )
                }
                .into(),
            );
        }
        cx.notify();
    }

    pub(super) fn toggle_auto_sync(&mut self, on: bool, cx: &mut Context<Self>) {
        self.settings.sync.auto_sync = on;
        let _ = self.settings.save(&data_dir());
        cx.notify();
    }

    /// 渲染个人中心主弹窗及各个子视图。
    pub(super) fn account_dialog(
        &self,
        modal: &AccountModal,
        window: &Window,
        cx: &mut Context<Self>,
    ) -> Div {
        match &modal.view {
            AccountView::Auth(form) => self.render_auth_modal(modal, form, window, cx),
            AccountView::Overview => self.render_overview_modal(modal, window, cx),
            AccountView::SetPassphrase(form) => self.render_set_passphrase_modal(modal, form, cx),
            AccountView::Unlock(form) => self.render_unlock_modal(modal, form, cx),
            AccountView::ConfirmRebuild { remote_version } => {
                self.render_confirm_rebuild_modal(modal, *remote_version, cx)
            }
            AccountView::Conflict(form) => self.render_conflict_modal(modal, form, cx),
        }
    }

    fn render_auth_modal(
        &self,
        modal: &AccountModal,
        form: &AuthForm,
        window: &Window,
        cx: &mut Context<Self>,
    ) -> Div {
        let p = theme::current(cx);
        let cur_url = form.server_url.read(cx).value().to_string();
        let http_warn = sync::is_non_local_http(&cur_url);
        let invite_required = matches!(
            form.health,
            Some(HealthState::Online {
                invite_required: true,
                ..
            })
        );
        let show_invite = form.is_register;
        let bullet = |ic_name: &'static str, color: u32, content: &'static str| {
            row()
                .items_start()
                .gap(px(7.))
                .child(icon(ic_name, 14., color).mt(px(1.)))
                .child(text(content, 11.5, p.text_2).flex_1().min_w_0())
        };
        let health_badge: Option<AnyElement> = match &form.health {
            Some(HealthState::Checking) => Some(
                row()
                    .gap(px(5.))
                    .child(Spinner::new().small())
                    .child(text(i18n::tr("检测中…", "Checking…"), 11.5, p.text_3))
                    .into_any_element(),
            ),
            Some(HealthState::Online {
                latency_ms,
                allow_register,
                ..
            }) => {
                let msg = if form.is_register && !allow_register {
                    i18n::tr("服务在线（已关闭公开注册）", "Online (registration closed)")
                        .to_string()
                } else {
                    match i18n::live() {
                        Lang::ZhCn => format!("服务在线 · {latency_ms} ms"),
                        Lang::En => format!("Online · {latency_ms} ms"),
                    }
                };
                let fg = if form.is_register && !allow_register {
                    p.warn_text
                } else {
                    p.ok_text
                };
                Some(
                    row()
                        .gap(px(4.))
                        .child(icon(
                            if form.is_register && !allow_register {
                                "triangle-alert"
                            } else {
                                "circle-check"
                            },
                            13.,
                            fg,
                        ))
                        .child(text(msg, 11.5, fg))
                        .into_any_element(),
                )
            }
            Some(HealthState::Offline(err)) => Some(
                row()
                    .gap(px(4.))
                    .child(icon("triangle-alert", 13., p.danger))
                    .child(text(err.clone(), 11.5, p.danger_text).max_w(px(210.)).truncate())
                    .into_any_element(),
            ),
            None => None,
        };
        let busy = modal.is_busy();
        let base_height = if form.is_register {
            if show_invite { 564. } else { 520. }
        } else {
            476.
        };
        let height = if i18n::is_en() {
            base_height + 24.
        } else {
            base_height
        };
        let max_h = (window.viewport_size().height - px(48.)).max(px(420.));
        dialog(p, if i18n::is_en() { 724. } else { 700. })
            .h(px(height).min(max_h))
            .flex_row()
            .overflow_hidden()
            .child(
                col()
                    .flex_none()
                    .w(px(248.))
                    .p(px(22.))
                    .bg(gradient(180., p.side_end, p.side))
                    .border_r_1()
                    .border_color(rgb(p.line))
                    .child(
                        row()
                            .gap(px(10.))
                            .child(img("images/logo.svg").size(px(38.)))
                            .child(
                                col()
                                    .gap(px(1.))
                                    .child(text(copy::app_name(), 16., p.text).font_weight(FontWeight::BOLD))
                                    .child(text(
                                        i18n::tr("个人中心与云同步", "Account & Cloud Sync"),
                                        11.5,
                                        p.text_3,
                                    )),
                            ),
                    )
                    .child(
                        div()
                            .my(px(18.))
                            .mx_auto()
                            .child(img("images/banner.svg").w(px(196.)).h(px(109.)).opacity(p.banner_art)),
                    )
                    .child(div().flex_1())
                    .child(
                        col()
                            .gap(px(9.))
                            .child(bullet(
                                "shield-check",
                                p.ok,
                                i18n::tr(
                                    "端到端零知识加密，主口令仅留本机，服务器只存密文",
                                    "Zero-knowledge E2E encryption — passphrase never leaves your device",
                                ),
                            ))
                            .child(bullet(
                                "server",
                                p.primary,
                                i18n::tr(
                                    "支持开源自建服务端（单程序 + SQLite，零外部数据库）",
                                    "Self-hostable open-source server (single binary + SQLite)",
                                ),
                            ))
                            .child(bullet(
                                "hard-drive",
                                p.text_2,
                                i18n::tr(
                                    "不登录、断网时全部本地功能 100% 正常可用",
                                    "Works 100% offline with all local features available",
                                ),
                            )),
                    ),
            )
            .child(
                col()
                    .id("auth-form-scroll")
                    .flex_1()
                    .min_w_0()
                    .min_h_0()
                    .overflow_y_scroll()
                    .px(px(28.))
                    .pt(px(16.))
                    .pb(px(20.))
                    .gap(px(12.))
                    .child(
                        row()
                            .justify_between()
                            .child(
                                row()
                                    .gap(px(12.))
                                    .child(
                                        text(
                                            if form.is_register {
                                                i18n::tr("注册新账号", "Create Account")
                                            } else {
                                                i18n::tr("账号登录", "Sign In")
                                            },
                                            17.,
                                            p.text,
                                        )
                                        .font_weight(FontWeight::BOLD),
                                    )
                                    .child(
                                        row()
                                            .id("toggle-auth-mode")
                                            .gap(px(4.))
                                            .px(px(8.))
                                            .py(px(3.))
                                            .rounded(px(6.))
                                            .cursor_pointer()
                                            .hover({
                                                let hover = p.active;
                                                move |s| s.bg(rgb(hover))
                                            })
                                            .child(icon("user", 13., p.primary))
                                            .child(
                                                text(
                                                    if form.is_register {
                                                        i18n::tr("已有账号？去登录", "Sign in instead")
                                                    } else {
                                                        i18n::tr("注册新账号", "Create account")
                                                    },
                                                    12.5,
                                                    p.primary,
                                                )
                                                .font_weight(FontWeight::MEDIUM),
                                            )
                                            .on_click(cx.listener(|this, _, window, cx| {
                                                this.toggle_auth_mode(window, cx)
                                            })),
                                    ),
                            )
                            .child(
                                clickable(p, icon_button(p, "close-account", "x", 17.)).on_click(
                                    cx.listener(|this, _, window, cx| {
                                        this.close_dialog(window, cx)
                                    }),
                                ),
                            ),
                    )
                    .child(
                        col()
                            .gap(px(5.))
                            .child(
                                row()
                                    .justify_between()
                                    .child(text(
                                        i18n::tr("同步服务器地址", "Sync Server URL"),
                                        12.5,
                                        p.text,
                                    ))
                                    .children(health_badge),
                            )
                            .child(
                                row()
                                    .gap(px(8.))
                                    .child(
                                        div().flex_1().min_w_0().child(
                                            gpui::Styled::h(Input::new(&form.server_url), px(36.))
                                                .text_size(px(13.)),
                                        ),
                                    )
                                    .child(
                                        button("check-sync-health", i18n::tr("测连通", "Test"))
                                            .icon("refresh-cw")
                                            .height(36.)
                                            .on_click(cx.listener(|this, _, window, cx| {
                                                this.check_sync_health(window, cx)
                                            }))
                                            .build(p),
                                    ),
                            )
                            .when(http_warn, |this| {
                                this.child(text(
                                    i18n::tr(
                                        "提示：当前为非本机 HTTP 明文地址，公网部署强烈建议使用 HTTPS。",
                                        "Warning: plain HTTP to a non-local host. Use HTTPS for public deployments.",
                                    ),
                                    11.5,
                                    p.warn_text,
                                ))
                            }),
                    )
                    .child(dialogs::field(p, i18n::tr("邮箱", "Email"), &form.email, false).flex_none())
                    .child(dialogs::field(p, i18n::tr("登录密码", "Password"), &form.password, true).flex_none())
                    .when(form.is_register, |this| {
                        this.child(
                            dialogs::field(
                                p,
                                i18n::tr("确认密码", "Confirm Password"),
                                &form.confirm_password,
                                true,
                            )
                            .flex_none(),
                        )
                    })
                    .when(show_invite, |this| {
                        this.child(
                            dialogs::field(
                                p,
                                if invite_required {
                                    i18n::tr("注册邀请码", "Invite Code")
                                } else {
                                    i18n::tr("注册邀请码（可选）", "Invite Code (optional)")
                                },
                                &form.invite_code,
                                false,
                            )
                            .flex_none(),
                        )
                    })
                    .child(
                        row()
                            .items_start()
                            .gap(px(6.))
                            .child(icon("key-round", 13., p.ok).mt(px(1.)))
                            .child(
                                text(
                                    i18n::tr(
                                        "登录令牌仅存进系统钥匙串，绝不写进配置文件。",
                                        "Session token is stored in your OS keychain, never in config files.",
                                    ),
                                    11.5,
                                    p.text_3,
                                )
                                .flex_1()
                                .min_w_0(),
                            ),
                    )
                    .children(dialogs::problem(p, &modal.error))
                    .when_some(modal.info.clone(), |this, info| {
                        this.child(
                            row()
                                .gap(px(6.))
                                .child(icon("circle-check", 14., p.ok))
                                .child(text(info, 12., p.ok_text).flex_1().min_w_0()),
                        )
                    })
                    .child(div().flex_1())
                    .child(
                        row()
                            .id("submit-auth")
                            .flex_none()
                            .justify_center()
                            .h(px(40.))
                            .gap(px(8.))
                            .rounded(px(9.))
                            .bg(gradient(90., p.primary_a, p.primary_b))
                            .when(!busy, |this| this.cursor_pointer())
                            .when(busy, |this| this.opacity(0.75))
                            .when(busy, |this| this.child(Spinner::new().small()))
                            .child(
                                text(
                                    modal.busy.clone().unwrap_or_else(|| {
                                        if form.is_register {
                                            i18n::tr("注册并登录", "Sign Up & Sign In").into()
                                        } else {
                                            i18n::tr("登录", "Sign In").into()
                                        }
                                    }),
                                    13.5,
                                    ON_PRIMARY,
                                )
                                .font_weight(FontWeight::MEDIUM),
                            )
                            .on_click(cx.listener(|this, _, window, cx| {
                                this.submit_auth(window, cx)
                            })),
                    )
                    .child(
                        row()
                            .justify_center()
                            .child(text(
                                i18n::tr(
                                    "开源用户可部署仓库内 server/ 并在上方填入自己的域名",
                                    "Self-host server/ from this repo and enter your domain above",
                                ),
                                11.5,
                                p.text_3,
                            )),
                    ),
            )
    }

    fn render_overview_modal(
        &self,
        modal: &AccountModal,
        window: &Window,
        cx: &mut Context<Self>,
    ) -> Div {
        let p = theme::current(cx);
        let sync_cfg = &self.settings.sync;
        let unlocked = self
            .sync_session
            .as_ref()
            .is_some_and(|s| s.unlocked.is_some());
        let remote_ver = self
            .sync_session
            .as_ref()
            .and_then(|s| s.remote_meta.as_ref())
            .map(|m| m.version)
            .unwrap_or(sync_cfg.base_version);
        let has_vault = remote_ver > 0 || sync_cfg.base_version > 0;
        let dirty = self.current_local_dirty();

        let initial = sync_cfg
            .email
            .chars()
            .next()
            .unwrap_or('U')
            .to_ascii_uppercase()
            .to_string();

        let (hdr_icon, hdr_label, hdr_bg, hdr_fg) = if unlocked && has_vault {
            (
                "shield-check",
                i18n::tr("端到端加密已启用", "E2E Encrypted"),
                p.ok_soft,
                p.ok_text,
            )
        } else if has_vault {
            (
                "lock",
                i18n::tr("主口令已锁定", "Locked"),
                p.warn_soft,
                p.warn_text,
            )
        } else {
            (
                "cloud",
                i18n::tr("尚未启用同步", "Sync Off"),
                p.badge,
                p.text_2,
            )
        };

        let (status_icon, status_color, status_title, primary_label) = if let Some(b) = &modal.busy {
            (
                "refresh-cw",
                p.primary,
                b.to_string(),
                i18n::tr("同步中…", "Syncing…"),
            )
        } else if !has_vault {
            (
                "cloud-upload",
                p.primary,
                i18n::tr("尚未开启云端加密同步", "Cloud sync not enabled yet").into(),
                i18n::tr("开启云同步", "Enable Sync"),
            )
        } else if !unlocked {
            (
                "lock",
                p.warn_text,
                match i18n::live() {
                    Lang::ZhCn => format!("云端已有加密备份 v{remote_ver}（待解锁）"),
                    Lang::En => format!("Encrypted cloud backup v{remote_ver} (locked)"),
                },
                i18n::tr("输入主口令解锁", "Unlock"),
            )
        } else if remote_ver != sync_cfg.base_version {
            (
                "cloud-download",
                p.primary,
                match i18n::live() {
                    Lang::ZhCn => format!("云端有新版本 v{remote_ver}（本机 v{}）", sync_cfg.base_version),
                    Lang::En => format!("Newer cloud version v{remote_ver} (local v{})", sync_cfg.base_version),
                },
                i18n::tr("立即同步", "Sync Now"),
            )
        } else if dirty {
            (
                "refresh-cw",
                p.primary,
                i18n::tr("本机有未同步改动", "Local changes pending sync").into(),
                i18n::tr("立即同步", "Sync Now"),
            )
        } else {
            (
                "circle-check",
                p.ok,
                i18n::tr("本机数据与云端一致", "Local data matches cloud").into(),
                i18n::tr("立即同步", "Sync Now"),
            )
        };

        let sub_status = if let Some(ts) = sync_cfg.last_sync_at {
            let t = format_sync_time(ts);
            let sz = format_bytes(sync_cfg.last_cipher_bytes);
            match i18n::live() {
                Lang::ZhCn => format!("上次同步：{t} · 密文大小 {sz}"),
                Lang::En => format!("Last synced: {t} · Ciphertext {sz}"),
            }
        } else if let Some(meta) = self.sync_session.as_ref().and_then(|s| s.remote_meta.as_ref()) {
            let t = format_sync_time(meta.updated_at.max(0) as u64);
            let sz = format_bytes(meta.size_bytes);
            match i18n::live() {
                Lang::ZhCn => format!("云端更新于：{t} · 密文大小 {sz}"),
                Lang::En => format!("Cloud updated: {t} · Ciphertext {sz}"),
            }
        } else {
            i18n::tr(
                "开启后将在本机加密主机、分组、快捷命令、代理与转发规则",
                "Encrypts hosts, groups, snippets, proxies, and port forwards locally before upload",
            )
            .into()
        };

        let host_n = self.hosts.hosts().len();
        let group_n = self.hosts.groups().len();
        let sc_n = self.shortcuts.list().len();
        let proxy_n = self.hosts.proxies().len();
        let fwd_n = self.hosts.forwards().len();

        let item_tile = |ic_name: &'static str, tint: (u32, u32), title_s: &'static str, sub_s: String| {
            row()
                .flex_1()
                .min_w_0()
                .px(px(12.))
                .py(px(10.))
                .gap(px(10.))
                .rounded(px(9.))
                .bg(rgb(p.card))
                .border_1()
                .border_color(rgb(p.line))
                .child(
                    row()
                        .flex_none()
                        .justify_center()
                        .size(px(28.))
                        .rounded(px(8.))
                        .bg(rgb(tint.0))
                        .child(icon(ic_name, 15., tint.1)),
                )
                .child(
                    col()
                        .flex_1()
                        .min_w_0()
                        .gap(px(1.))
                        .child(text(title_s, 12.5, p.text).font_weight(FontWeight::MEDIUM).truncate())
                        .child(text(sub_s, 11.5, p.text_3).truncate()),
                )
                .child(icon("check", 15., p.ok))
        };

        let busy = modal.is_busy();
        let max_h = (f32::from(window.viewport_size().height) - 48.0).max(400.0);
        dialog(p, if i18n::is_en() { 704. } else { 680. })
            .max_h(px(max_h))
            .overflow_hidden()
            .child(
                row()
                    .flex_none()
                    .h(px(54.))
                    .px(px(22.))
                    .justify_between()
                    .border_b_1()
                    .border_color(rgb(p.line))
                    .child(
                        row()
                            .gap(px(9.))
                            .child(icon("cloud", 18., p.primary))
                            .child(dialogs::title(p, i18n::tr("个人中心", "Account")))
                            .child(pill(p, Some(hdr_icon), hdr_label, hdr_bg, hdr_fg)),
                    )
                    .child(
                        clickable(p, icon_button(p, "close-account", "x", 17.)).on_click(
                            cx.listener(|this, _, window, cx| this.close_dialog(window, cx)),
                        ),
                    ),
            )
            .child(
                col()
                    .id("account-overview-scroll")
                    .flex_1()
                    .min_h_0()
                    .overflow_y_scroll()
                    .px(px(24.))
                    .pt(px(18.))
                    .pb(px(20.))
                    .gap(px(14.))
                    // 账号条
                    .child(
                        row()
                            .px(px(14.))
                            .py(px(12.))
                            .gap(px(13.))
                            .rounded(px(11.))
                            .bg(rgb(p.tile))
                            .border_1()
                            .border_color(rgb(p.tile_line))
                            .child(
                                row()
                                    .flex_none()
                                    .justify_center()
                                    .size(px(42.))
                                    .rounded(px(12.))
                                    .bg(gradient(135., CHIP_BLUE.0, CHIP_PURPLE.1))
                                    .child(text(initial, 17., ON_PRIMARY).font_weight(FontWeight::BOLD)),
                            )
                            .child(
                                col()
                                    .flex_1()
                                    .min_w_0()
                                    .gap(px(2.))
                                    .child(
                                        row()
                                            .gap(px(8.))
                                            .child(
                                                text(sync_cfg.email.clone(), 14., p.text)
                                                    .font_weight(FontWeight::SEMIBOLD)
                                                    .truncate(),
                                            )
                                            .child(pill(
                                                p,
                                                None,
                                                if unlocked {
                                                    i18n::tr("已解锁", "Unlocked")
                                                } else {
                                                    i18n::tr("待解锁", "Locked")
                                                },
                                                if unlocked { p.active } else { p.badge },
                                                if unlocked { p.primary } else { p.text_2 },
                                            )),
                                    )
                                    .child(
                                        text(
                                            match i18n::live() {
                                                Lang::ZhCn => format!("同步服务器：{}", sync_cfg.server_url),
                                                Lang::En => format!("Sync server: {}", sync_cfg.server_url),
                                            },
                                            12.,
                                            p.text_3,
                                        )
                                        .truncate(),
                                    ),
                            )
                            .child(
                                button("logout-account", i18n::tr("退出登录", "Sign Out"))
                                    .icon("log-out")
                                    .height(32.)
                                    .on_click(cx.listener(|this, _, window, cx| {
                                        this.logout_account(window, cx)
                                    }))
                                    .build(p),
                            ),
                    )
                    // 同步状态卡
                    .child(
                        col()
                            .p(px(12.))
                            .gap(px(9.))
                            .rounded(px(11.))
                            .bg(rgb(p.tile))
                            .border_1()
                            .border_color(rgb(p.tile_line))
                            .child(
                                row()
                                    .justify_between()
                                    .gap(px(12.))
                                    .child(
                                        col()
                                            .flex_1()
                                            .min_w_0()
                                            .gap(px(3.))
                                            .child(
                                                row()
                                                    .gap(px(7.))
                                                    .when(busy, |this| this.child(Spinner::new().small()))
                                                    .when(!busy, |this| {
                                                        this.child(icon(status_icon, 16., status_color))
                                                    })
                                                    .child(
                                                        text(status_title, 13.5, p.text)
                                                            .font_weight(FontWeight::SEMIBOLD)
                                                            .truncate(),
                                                    )
                                                    .when(has_vault, |this| {
                                                        this.child(pill(
                                                            p,
                                                            None,
                                                            format!("v{remote_ver}"),
                                                            p.badge,
                                                            p.text_2,
                                                        ))
                                                    }),
                                            )
                                            .child(text(sub_status, 12., p.text_3).truncate()),
                                    )
                                    .child(
                                        row()
                                            .flex_none()
                                            .gap(px(8.))
                                            .when(unlocked && has_vault, |this| {
                                                this.child(
                                                    button(
                                                        "lock-passphrase",
                                                        i18n::tr("锁定口令", "Lock"),
                                                    )
                                                    .icon("lock")
                                                    .height(32.)
                                                    .on_click(cx.listener(|this, _, window, cx| {
                                                        this.lock_sync_passphrase(window, cx)
                                                    }))
                                                    .build(p),
                                                )
                                            })
                                            .child(
                                                button("sync-now", primary_label)
                                                    .icon(if has_vault { "refresh-cw" } else { "cloud-upload" })
                                                    .height(32.)
                                                    .primary()
                                                    .on_click(cx.listener(|this, _, window, cx| {
                                                        this.trigger_sync(window, cx)
                                                    }))
                                                    .build(p),
                                            ),
                                    ),
                            )
                            .child(
                                row()
                                    .items_start()
                                    .px(px(10.))
                                    .py(px(7.))
                                    .gap(px(7.))
                                    .rounded(px(8.))
                                    .bg(rgb(p.card))
                                    .border_1()
                                    .border_color(rgb(p.line))
                                    .child(icon("shield-check", 14., p.primary).mt(px(1.)))
                                    .child(
                                        text(
                                            i18n::tr(
                                                "配置先在本机用主口令加密（Argon2id + AES-256-GCM）再上传，服务器看不到明文，也无法找回主口令。",
                                                "Encrypted locally with Argon2id + AES-256-GCM before upload. The server never sees plaintext and cannot recover your passphrase.",
                                            ),
                                            11.5,
                                            p.text_2,
                                        )
                                        .flex_1()
                                        .min_w_0(),
                                    ),
                            ),
                    )
                    // 云端 AI 额度联动卡片
                    .child({
                        let ai_q = self.sync_session.as_ref().and_then(|s| s.ai_quota.as_ref());
                        let cloud_active = self.settings.ai.mode == crate::store::AiMode::Cloud;
                        let (badge_txt, badge_bg, badge_fg, summary, ratio, bar_color) = match ai_q {
                            Some(q) if q.enabled => {
                                let ratio = if q.quota_limit == 0 {
                                    0.0
                                } else {
                                    (q.quota_remaining as f32 / q.quota_limit as f32).clamp(0.0, 1.0)
                                };
                                let model = q.active_model(&self.settings.ai.cloud_model);
                                let (bt, bbg, bfg) = if q.quota_remaining == 0 {
                                    (
                                        i18n::tr("额度已用完", "Exhausted"),
                                        p.danger_soft,
                                        p.danger_text,
                                    )
                                } else if cloud_active {
                                    (i18n::tr("使用中", "Active"), p.ok_soft, p.ok_text)
                                } else {
                                    (i18n::tr("已开通", "Available"), p.active, p.primary)
                                };
                                let bc = if q.quota_remaining == 0 {
                                    p.danger
                                } else if ratio <= 0.15 {
                                    p.warn_text
                                } else {
                                    p.primary
                                };
                                (
                                    bt,
                                    bbg,
                                    bfg,
                                    match i18n::live() {
                                        Lang::ZhCn => format!(
                                            "剩余 {} / {} 次 · 当前模型 {model}",
                                            q.quota_remaining, q.quota_limit
                                        ),
                                        Lang::En => format!(
                                            "{} / {} left · Model: {model}",
                                            q.quota_remaining, q.quota_limit
                                        ),
                                    },
                                    ratio,
                                    bc,
                                )
                            }
                            Some(_) => (
                                i18n::tr("未开启", "Disabled"),
                                p.badge,
                                p.text_3,
                                i18n::tr(
                                    "当前同步服务器暂未开启云端 AI 中转，可使用本地指南或自定义模型",
                                    "Cloud AI relay is not enabled on this server. Use Local Guide or a custom model.",
                                )
                                .into(),
                                0.0,
                                p.line,
                            ),
                            None => (
                                i18n::tr("读取中", "Loading"),
                                p.badge,
                                p.text_3,
                                i18n::tr(
                                    "正在向服务端查询当前账号的云端 AI 额度…",
                                    "Checking Cloud AI quota on server…",
                                )
                                .into(),
                                0.0,
                                p.line,
                            ),
                        };
                        let highlight = ai_q.is_some_and(|q| q.enabled) && cloud_active;
                        col()
                            .px(px(14.))
                            .py(px(11.))
                            .gap(px(8.))
                            .rounded(px(11.))
                            .bg(rgb(if highlight { p.active } else { p.tile }))
                            .border_1()
                            .border_color(rgb(if highlight { p.primary } else { p.tile_line }))
                            .child(
                                row()
                                    .justify_between()
                                    .gap(px(12.))
                                    .child(
                                        row()
                                            .flex_1()
                                            .min_w_0()
                                            .gap(px(10.))
                                            .child(
                                                row()
                                                    .flex_none()
                                                    .justify_center()
                                                    .size(px(30.))
                                                    .rounded(px(8.))
                                                    .bg(rgb(p.tint_blue.0))
                                                    .child(icon("sparkles", 16., p.tint_blue.1)),
                                            )
                                            .child(
                                                col()
                                                    .flex_1()
                                                    .min_w_0()
                                                    .gap(px(1.))
                                                    .child(
                                                        row()
                                                            .gap(px(7.))
                                                            .child(
                                                                text(
                                                                    i18n::tr(
                                                                        "云端 AI 额度",
                                                                        "Cloud AI Quota",
                                                                    ),
                                                                    13.,
                                                                    p.text,
                                                                )
                                                                .font_weight(FontWeight::SEMIBOLD),
                                                            )
                                                            .child(pill(p, None, badge_txt, badge_bg, badge_fg)),
                                                    )
                                                    .child(text(summary, 11.5, p.text_2).truncate()),
                                            ),
                                    )
                                    .child(
                                        button(
                                            "account-open-ai",
                                            i18n::tr("查看明细与设置", "Usage & Settings"),
                                        )
                                        .icon("sliders-horizontal")
                                        .height(30.)
                                        .on_click(cx.listener(|this, _, window, cx| {
                                            this.dialog = None;
                                            this.open_ai_settings(
                                                Some(ai::AiSettingsTab::Cloud),
                                                window,
                                                cx,
                                            );
                                        }))
                                        .build(p),
                                    ),
                            )
                            .when(ai_q.is_some_and(|q| q.enabled), |this| {
                                this.child(
                                    div()
                                        .w_full()
                                        .h(px(6.))
                                        .rounded_full()
                                        .bg(rgb(p.field_line))
                                        .overflow_hidden()
                                        .child(
                                            div()
                                                .h_full()
                                                .w(gpui::relative(if ratio <= 0.0 { 1.0 } else { ratio }))
                                                .rounded_full()
                                                .bg(rgb(bar_color)),
                                        ),
                                )
                            })
                    })
                    // 同步内容清单 2x2
                    .child(
                        col()
                            .gap(px(8.))
                            .child(
                                row()
                                    .justify_between()
                                    .child(
                                        text(
                                            i18n::tr("已纳入同步的配置", "Synced Data"),
                                            12.5,
                                            p.text,
                                        )
                                        .font_weight(FontWeight::SEMIBOLD),
                                    )
                                    .child(text(
                                        i18n::tr(
                                            "默认仅同步配置，不含密码",
                                            "Config only by default — passwords excluded",
                                        ),
                                        11.5,
                                        p.text_3,
                                    )),
                            )
                            .child(
                                row()
                                    .gap(px(9.))
                                    .child(item_tile(
                                        "server",
                                        p.tint_blue,
                                        i18n::tr("主机与分组", "Hosts & Groups"),
                                        match i18n::live() {
                                            Lang::ZhCn => {
                                                format!("{host_n} 台主机 · {group_n} 个分组")
                                            }
                                            Lang::En => format!(
                                                "{} · {group_n} {}",
                                                i18n::count_hosts_word(host_n),
                                                if group_n == 1 { "group" } else { "groups" }
                                            ),
                                        },
                                    ))
                                    .child(item_tile(
                                        "terminal",
                                        p.tint_green,
                                        i18n::tr("快捷命令", "Snippets"),
                                        match i18n::live() {
                                            Lang::ZhCn => format!("{sc_n} 条常用命令"),
                                            Lang::En => {
                                                if sc_n == 1 {
                                                    "1 snippet".into()
                                                } else {
                                                    format!("{sc_n} snippets")
                                                }
                                            }
                                        },
                                    )),
                            )
                            .child(
                                row()
                                    .gap(px(9.))
                                    .child(item_tile(
                                        "waypoints",
                                        p.tint_purple,
                                        i18n::tr("代理与端口转发", "Proxies & Forwards"),
                                        match i18n::live() {
                                            Lang::ZhCn => {
                                                format!("{proxy_n} 个代理 · {fwd_n} 条规则")
                                            }
                                            Lang::En => format!(
                                                "{proxy_n} {} · {fwd_n} {}",
                                                if proxy_n == 1 { "proxy" } else { "proxies" },
                                                if fwd_n == 1 { "rule" } else { "rules" }
                                            ),
                                        },
                                    ))
                                    .child(item_tile(
                                        "settings",
                                        p.tint_orange,
                                        i18n::tr("偏好设置", "Preferences"),
                                        i18n::tr(
                                            "主题、跟随系统与字号",
                                            "Theme, system mode & font size",
                                        )
                                        .into(),
                                    )),
                            ),
                    )
                    // 敏感密码库可选开关
                    .child(
                        row()
                            .px(px(14.))
                            .py(px(11.))
                            .gap(px(12.))
                            .rounded(px(11.))
                            .bg(rgb(p.warn_soft))
                            .border_1()
                            .border_color(rgb(p.line))
                            .child(icon("key-round", 18., p.warn_text))
                            .child(
                                col()
                                    .flex_1()
                                    .min_w_0()
                                    .gap(px(2.))
                                    .child(
                                        row()
                                            .gap(px(7.))
                                            .child(
                                                text(
                                                    i18n::tr(
                                                        "同时加密同步密码与密钥库",
                                                        "Encrypt & Sync Passwords and Keys",
                                                    ),
                                                    13.,
                                                    p.text,
                                                )
                                                .font_weight(FontWeight::SEMIBOLD),
                                            )
                                            .child(pill(
                                                p,
                                                None,
                                                if sync_cfg.sync_secrets {
                                                    i18n::tr("已开启", "Enabled")
                                                } else {
                                                    i18n::tr("默认关闭", "Off by default")
                                                },
                                                if sync_cfg.sync_secrets { p.ok_soft } else { p.badge },
                                                if sync_cfg.sync_secrets { p.ok_text } else { p.warn_text },
                                            )),
                                    )
                                    .child(text(
                                        i18n::tr(
                                            "包含已记住的 SSH / RDP / 代理密码与 AI 接口密钥。仅建议设好强主口令后开启；开启后同样在本机端到端加密，绝不明文上传。",
                                            "Includes saved SSH/RDP/proxy passwords and AI API keys. Only enable with a strong passphrase — encrypted locally and never uploaded in plaintext.",
                                        ),
                                        11.5,
                                        p.text_2,
                                    )),
                            )
                            .child(
                                Switch::new("sync-secrets-toggle")
                                    .checked(sync_cfg.sync_secrets)
                                    .on_click(cx.listener(|this, on: &bool, _, cx| {
                                        this.toggle_sync_secrets(*on, cx)
                                    })),
                            ),
                    )
                    .children(dialogs::problem(p, &modal.error))
                    .when_some(modal.info.clone(), |this, info| {
                        this.child(
                            row()
                                .gap(px(6.))
                                .child(icon("circle-check", 14., p.ok))
                                .child(text(info, 12., p.ok_text).flex_1().min_w_0()),
                        )
                    })
                    // 底部辅助行
                    .child(
                        row()
                            .pt(px(10.))
                            .gap(px(12.))
                            .border_t_1()
                            .border_color(rgb(p.line))
                            .justify_between()
                            .child(
                                row()
                                    .flex_1()
                                    .min_w_0()
                                    .gap(px(9.))
                                    .child(
                                        Switch::new("sync-auto-toggle")
                                            .checked(sync_cfg.auto_sync)
                                            .on_click(cx.listener(|this, on: &bool, _, cx| {
                                                this.toggle_auto_sync(*on, cx)
                                            })),
                                    )
                                    .child(
                                        text(
                                            i18n::tr(
                                                "启动软件时自动检查同步（仅在钥匙串记住主口令时生效）",
                                                "Auto-check sync on startup (requires saved passphrase)",
                                            ),
                                            12.,
                                            p.text_2,
                                        )
                                        .flex_1()
                                        .min_w_0(),
                                    ),
                            )
                            .when(unlocked && has_vault, |this| {
                                this.child(
                                    row()
                                        .id("change-passphrase")
                                        .flex_none()
                                        .px(px(8.))
                                        .py(px(3.))
                                        .rounded(px(6.))
                                        .cursor_pointer()
                                        .hover({
                                            let hover = p.active;
                                            move |s| s.bg(rgb(hover))
                                        })
                                        .child(
                                            text(
                                                i18n::tr("修改主口令", "Change Passphrase"),
                                                12.5,
                                                p.primary,
                                            )
                                            .font_weight(FontWeight::MEDIUM)
                                            .whitespace_nowrap(),
                                        )
                                        .on_click(cx.listener(|this, _, window, cx| {
                                            this.open_change_passphrase(window, cx)
                                        })),
                                )
                            }),
                    ),
            )
    }

    fn render_set_passphrase_modal(
        &self,
        modal: &AccountModal,
        form: &PassphraseForm,
        cx: &mut Context<Self>,
    ) -> Div {
        let p = theme::current(cx);
        let raw_pw = form.passphrase.read(cx).value().to_string();
        let strength = sync_crypto::estimate_strength(&raw_pw);
        let bar_fill = |idx: u8| {
            let color = match (strength, idx) {
                (PassphraseStrength::Strong, _) => p.ok,
                (PassphraseStrength::Medium, 0 | 1) => p.warn_text,
                (PassphraseStrength::Weak, 0) if !raw_pw.is_empty() => p.danger,
                _ => p.line,
            };
            div().flex_1().h(px(4.)).rounded_full().bg(rgb(color))
        };
        let strength_color = match strength {
            PassphraseStrength::Strong => p.ok_text,
            PassphraseStrength::Medium => p.warn_text,
            PassphraseStrength::Weak => p.danger_text,
        };
        let title_str = if form.force_rebuild {
            i18n::tr("设置新主口令并重建云端", "Set New Passphrase & Rebuild Cloud")
        } else if form.changing {
            i18n::tr("修改同步主口令", "Change Sync Passphrase")
        } else {
            i18n::tr("设置端到端加密主口令", "Set Encryption Passphrase")
        };
        let submit_str = if modal.is_busy() {
            i18n::tr("正在加密上传…", "Encrypting & uploading…")
        } else if form.force_rebuild {
            i18n::tr("加密覆盖并重建云端", "Encrypt & Rebuild")
        } else if form.changing {
            i18n::tr("更新主口令并重新加密", "Update & Re-encrypt")
        } else {
            i18n::tr("启用加密并首次上传", "Enable & Upload")
        };

        dialog(p, if i18n::is_en() { 510. } else { 476. })
            .p(px(24.))
            .gap(px(14.))
            .child(
                row()
                    .justify_between()
                    .child(
                        row()
                            .gap(px(8.))
                            .child(icon("key-round", 18., p.primary))
                            .child(dialogs::title(p, title_str)),
                    )
                    .child(
                        clickable(p, icon_button(p, "close-passphrase", "x", 16.)).on_click(
                            cx.listener(|this, _, window, cx| {
                                if let Some(Dialog::Account(modal)) = &mut this.dialog {
                                    modal.cancel_inflight();
                                    modal.view = AccountView::Overview;
                                    modal.error = None;
                                    window.focus(&this.dialog_focus, cx);
                                    cx.notify();
                                }
                            }),
                        ),
                    ),
            )
            .child(text(
                i18n::tr(
                    "主口令只留在你本机，绝不会发给服务器。以后在新电脑登录时，需要输入同一个主口令来解密云端数据。",
                    "Your passphrase stays on this device and is never sent to the server. You will need the same passphrase to decrypt your data on other devices.",
                ),
                12.,
                p.text_2,
            ))
            .child(
                dialogs::field(
                    p,
                    i18n::tr("同步主口令（至少 10 位）", "Sync Passphrase (min 10 characters)"),
                    &form.passphrase,
                    true,
                )
                .flex_none()
                .child(
                    row()
                        .mt(px(4.))
                        .gap(px(5.))
                        .child(bar_fill(0))
                        .child(bar_fill(1))
                        .child(bar_fill(2))
                        .child(
                            text(
                                if raw_pw.is_empty() {
                                    i18n::tr("未输入", "Empty").into()
                                } else {
                                    match i18n::live() {
                                        Lang::ZhCn => format!("强度：{}", strength.label()),
                                        Lang::En => format!("Strength: {}", strength.label()),
                                    }
                                },
                                11.5,
                                if raw_pw.is_empty() { p.text_3 } else { strength_color },
                            )
                            .ml(px(4.)),
                        ),
                ),
            )
            .child(
                dialogs::field(
                    p,
                    i18n::tr("再次输入主口令", "Confirm Passphrase"),
                    &form.confirm,
                    true,
                )
                .flex_none(),
            )
            .child(
                Checkbox::new("sync-remember-pw")
                    .label(i18n::tr(
                        "在本机系统钥匙串里记住主口令，免去每次解锁",
                        "Save passphrase in OS keychain to skip unlocking",
                    ))
                    .checked(form.remember_in_keychain)
                    .on_click(cx.listener(|this, on: &bool, _, cx| {
                        if let Some(Dialog::Account(modal)) = &mut this.dialog
                            && let AccountView::SetPassphrase(ref mut f) = modal.view
                        {
                            f.remember_in_keychain = *on;
                            cx.notify();
                        }
                    })),
            )
            .child(
                row()
                    .items_start()
                    .px(px(11.))
                    .py(px(9.))
                    .gap(px(8.))
                    .rounded(px(9.))
                    .bg(rgb(p.warn_soft))
                    .child(icon("triangle-alert", 15., p.warn_text).mt(px(1.)))
                    .child(
                        text(
                            i18n::tr(
                                "主口令一旦遗忘，任何人都无法恢复云端密文（但你本机配置不会丢失）。请妥善保管。",
                                "If you forget this passphrase, nobody can recover your cloud backup (local data is unaffected). Keep it safe.",
                            ),
                            11.5,
                            p.warn_text,
                        )
                        .flex_1()
                        .min_w_0(),
                    ),
            )
            .children(dialogs::problem(p, &modal.error))
            .child(
                row()
                    .justify_end()
                    .gap(px(10.))
                    .mt(px(4.))
                    .child(
                        button("cancel-passphrase", i18n::tr("取消", "Cancel"))
                            .height(36.)
                            .on_click(cx.listener(|this, _, window, cx| {
                                if let Some(Dialog::Account(modal)) = &mut this.dialog {
                                    modal.cancel_inflight();
                                    modal.view = AccountView::Overview;
                                    modal.error = None;
                                    window.focus(&this.dialog_focus, cx);
                                    cx.notify();
                                }
                            }))
                            .build(p),
                    )
                    .child(
                        button("submit-passphrase", submit_str)
                            .icon("cloud-upload")
                            .height(36.)
                            .primary()
                            .on_click(cx.listener(|this, _, window, cx| {
                                this.submit_set_passphrase(window, cx)
                            }))
                            .build(p),
                    ),
            )
    }

    fn render_unlock_modal(
        &self,
        modal: &AccountModal,
        form: &UnlockForm,
        cx: &mut Context<Self>,
    ) -> Div {
        let p = theme::current(cx);
        let remote_ver = form.remote.version;
        let updated = format_sync_time(form.remote.updated_at.max(0) as u64);
        dialog(p, if i18n::is_en() { 520. } else { 476. })
            .p(px(24.))
            .gap(px(14.))
            .child(
                row()
                    .justify_between()
                    .child(
                        row()
                            .gap(px(8.))
                            .child(icon("lock", 18., p.primary))
                            .child(dialogs::title(
                                p,
                                i18n::tr("输入主口令以解密云端数据", "Enter Passphrase to Decrypt"),
                            )),
                    )
                    .child(
                        clickable(p, icon_button(p, "close-unlock", "x", 16.)).on_click(
                            cx.listener(|this, _, window, cx| {
                                if let Some(Dialog::Account(modal)) = &mut this.dialog {
                                    modal.cancel_inflight();
                                    modal.view = AccountView::Overview;
                                    modal.error = None;
                                    window.focus(&this.dialog_focus, cx);
                                    cx.notify();
                                }
                            }),
                        ),
                    ),
            )
            .child(
                row()
                    .px(px(12.))
                    .py(px(10.))
                    .gap(px(10.))
                    .rounded(px(9.))
                    .bg(rgb(p.tile))
                    .border_1()
                    .border_color(rgb(p.tile_line))
                    .child(icon("cloud-download", 18., p.primary))
                    .child(
                        col()
                            .flex_1()
                            .min_w_0()
                            .gap(px(1.))
                            .child(
                                text(
                                    match i18n::live() {
                                        Lang::ZhCn => format!("云端已有加密备份 · 版本 v{remote_ver}"),
                                        Lang::En => format!("Encrypted cloud backup · v{remote_ver}"),
                                    },
                                    12.5,
                                    p.text,
                                )
                                .font_weight(FontWeight::SEMIBOLD),
                            )
                            .child(
                                text(
                                    match i18n::live() {
                                        Lang::ZhCn => {
                                            format!("最近更新于 {updated} · {}", self.settings.sync.email)
                                        }
                                        Lang::En => {
                                            format!("Updated {updated} · {}", self.settings.sync.email)
                                        }
                                    },
                                    11.5,
                                    p.text_3,
                                )
                                .truncate(),
                            ),
                    ),
            )
            .child(
                dialogs::field(p, i18n::tr("同步主口令", "Sync Passphrase"), &form.passphrase, true)
                    .flex_none(),
            )
            .children(dialogs::problem(p, &modal.error))
            .child(
                Checkbox::new("unlock-remember-pw")
                    .label(i18n::tr(
                        "在本机系统钥匙串里记住主口令",
                        "Save passphrase in OS keychain",
                    ))
                    .checked(form.remember_in_keychain)
                    .on_click(cx.listener(|this, on: &bool, _, cx| {
                        if let Some(Dialog::Account(modal)) = &mut this.dialog
                            && let AccountView::Unlock(ref mut f) = modal.view
                        {
                            f.remember_in_keychain = *on;
                            cx.notify();
                        }
                    })),
            )
            .child(
                row()
                    .pt(px(10.))
                    .gap(px(10.))
                    .border_t_1()
                    .border_color(rgb(p.line))
                    .justify_between()
                    .child(
                        row()
                            .id("forgot-passphrase")
                            .flex_none()
                            .px(px(6.))
                            .py(px(3.))
                            .rounded(px(6.))
                            .cursor_pointer()
                            .hover({
                                let hover = p.danger_soft;
                                move |s| s.bg(rgb(hover))
                            })
                            .child(
                                text(
                                    i18n::tr(
                                        "忘记主口令？用本机重建云端…",
                                        "Forgot passphrase? Rebuild…",
                                    ),
                                    12.,
                                    p.danger_text,
                                )
                                .whitespace_nowrap(),
                            )
                            .on_click(cx.listener(move |this, _, window, cx| {
                                if let Some(Dialog::Account(modal)) = &mut this.dialog {
                                    modal.cancel_inflight();
                                    modal.error = None;
                                    modal.view = AccountView::ConfirmRebuild {
                                        remote_version: remote_ver,
                                    };
                                    window.focus(&this.dialog_focus, cx);
                                    cx.notify();
                                }
                            })),
                    )
                    .child(
                        row()
                            .flex_none()
                            .gap(px(8.))
                            .child(
                                button("skip-unlock", i18n::tr("暂不同步", "Later"))
                                    .height(36.)
                                    .on_click(cx.listener(|this, _, window, cx| {
                                        if let Some(Dialog::Account(modal)) = &mut this.dialog {
                                            modal.cancel_inflight();
                                            modal.view = AccountView::Overview;
                                            modal.error = None;
                                            window.focus(&this.dialog_focus, cx);
                                            cx.notify();
                                        }
                                    }))
                                    .build(p),
                            )
                            .child(
                                button(
                                    "submit-unlock",
                                    if modal.is_busy() {
                                        i18n::tr("解密中…", "Decrypting…")
                                    } else {
                                        i18n::tr("解锁并同步", "Unlock & Sync")
                                    },
                                )
                                .icon("cloud-download")
                                .height(36.)
                                .primary()
                                .on_click(cx.listener(|this, _, window, cx| {
                                    this.submit_unlock(window, cx)
                                }))
                                .build(p),
                            ),
                    ),
            )
    }

    fn render_confirm_rebuild_modal(
        &self,
        _modal: &AccountModal,
        remote_version: u64,
        cx: &mut Context<Self>,
    ) -> Div {
        let p = theme::current(cx);
        dialog(p, if i18n::is_en() { 490. } else { 460. })
            .p(px(24.))
            .gap(px(14.))
            .child(
                row()
                    .gap(px(10.))
                    .child(icon("triangle-alert", 20., p.danger))
                    .child(dialogs::title(
                        p,
                        i18n::tr(
                            "确认用本机数据重建云端仓库？",
                            "Rebuild cloud vault from this device?",
                        ),
                    )),
            )
            .child(text(
                match i18n::live() {
                    Lang::ZhCn => format!(
                        "云端现有加密备份（版本 v{remote_version}）将被丢弃并用你当前本机的配置重新加密覆盖。本机已保存的主机、分组和快捷命令不会受到任何影响。"
                    ),
                    Lang::En => format!(
                        "The existing cloud backup (v{remote_version}) will be discarded and replaced with a new encrypted copy of your local settings. Your local hosts, groups, and snippets will not be affected."
                    ),
                },
                12.5,
                p.text_2,
            ))
            .child(
                row()
                    .justify_end()
                    .gap(px(10.))
                    .mt(px(4.))
                    .child(
                        button("cancel-rebuild", i18n::tr("返回", "Back"))
                            .height(36.)
                            .on_click(cx.listener(|this, _, window, cx| {
                                if let Some(Dialog::Account(modal)) = &mut this.dialog {
                                    modal.view = AccountView::Overview;
                                    window.focus(&this.dialog_focus, cx);
                                    cx.notify();
                                }
                            }))
                            .build(p),
                    )
                    .child(
                        button(
                            "confirm-rebuild",
                            i18n::tr(
                                "设置新主口令并覆盖云端",
                                "Set New Passphrase & Overwrite",
                            ),
                        )
                        .height(36.)
                        .danger()
                        .on_click(cx.listener(|this, _, window, cx| {
                            let pf = this.build_passphrase_form(false, true, window, cx);
                            if let Some(Dialog::Account(modal)) = &mut this.dialog {
                                modal.view = AccountView::SetPassphrase(pf);
                                modal.error = None;
                                cx.notify();
                            }
                        }))
                        .build(p),
                    ),
            )
    }

    fn render_conflict_modal(
        &self,
        modal: &AccountModal,
        form: &ConflictForm,
        cx: &mut Context<Self>,
    ) -> Div {
        let p = theme::current(cx);
        let l = &form.local_payload;
        let r = &form.remote_payload;
        let r_ver = form.remote_vault.version;
        let next_ver = r_ver.saturating_add(1);
        let r_time = format_sync_time(form.remote_vault.updated_at.max(0) as u64);

        let stat_row = |label: &'static str, count: usize, other: usize, unit: &'static str| {
            let plus = count.saturating_sub(other);
            let value_text = if unit.is_empty() {
                count.to_string()
            } else {
                format!("{count} {unit}")
            };
            row()
                .justify_between()
                .child(text(label, 12., p.text_2))
                .child(
                    row()
                        .gap(px(5.))
                        .child(text(value_text, 12., p.text).font_weight(FontWeight::SEMIBOLD))
                        .when(plus > 0, |this| {
                            this.child(
                                row()
                                    .h(px(18.))
                                    .px(px(5.))
                                    .rounded(px(5.))
                                    .bg(rgb(p.ok_soft))
                                    .child(text(format!("+{plus}"), 11., p.ok_text).font_weight(FontWeight::SEMIBOLD)),
                            )
                        }),
                )
        };

        let radio = |id: &'static str,
                     choice: ConflictChoice,
                     title_s: &'static str,
                     badge: Option<&'static str>,
                     desc: String| {
            let on = form.choice == choice;
            row()
                .id(id)
                .items_start()
                .px(px(13.))
                .py(px(11.))
                .gap(px(11.))
                .rounded(px(10.))
                .border_1()
                .border_color(rgb(if on { p.primary } else { p.line }))
                .bg(rgb(if on { p.active } else { p.card }))
                .cursor_pointer()
                .child(
                    row()
                        .flex_none()
                        .justify_center()
                        .mt(px(2.))
                        .size(px(16.))
                        .rounded_full()
                        .border_1()
                        .border_color(rgb(if on { p.primary } else { p.control_line }))
                        .bg(rgb(p.card))
                        .when(on, |this| {
                            this.child(div().size(px(8.)).rounded_full().bg(rgb(p.primary)))
                        }),
                )
                .child(
                    col()
                        .flex_1()
                        .min_w_0()
                        .gap(px(2.))
                        .child(
                            row()
                                .gap(px(7.))
                                .child(text(title_s, 13., p.text).font_weight(FontWeight::SEMIBOLD))
                                .when_some(badge, |this, b| {
                                    this.child(pill(p, None, b, p.active, p.primary))
                                }),
                        )
                        .child(text(desc, 12., p.text_2)),
                )
                .on_click(cx.listener(move |this, _, _, cx| {
                    if let Some(Dialog::Account(modal)) = &mut this.dialog
                        && let AccountView::Conflict(ref mut c) = modal.view
                    {
                        c.choice = choice;
                        cx.notify();
                    }
                }))
        };

        let l_groups = l.groups.len() + 1;
        let r_groups = r.groups.len() + 1;

        dialog(p, if i18n::is_en() { 620. } else { 592. })
            .p(px(24.))
            .gap(px(14.))
            .child(
                row()
                    .justify_between()
                    .child(
                        row()
                            .gap(px(9.))
                            .child(icon("git-merge", 19., p.warn_text))
                            .child(dialogs::title(
                                p,
                                i18n::tr(
                                    "发现云端与本机都有新改动",
                                    "Both local and cloud have changes",
                                ),
                            )),
                    )
                    .child(
                        clickable(p, icon_button(p, "close-conflict", "x", 17.)).on_click(
                            cx.listener(|this, _, window, cx| {
                                if let Some(Dialog::Account(modal)) = &mut this.dialog {
                                    modal.cancel_inflight();
                                    modal.view = AccountView::Overview;
                                    window.focus(&this.dialog_focus, cx);
                                    cx.notify();
                                }
                            }),
                        ),
                    ),
            )
            .child(text(
                match i18n::live() {
                    Lang::ZhCn => format!(
                        "本机基于版本 v{} 做了修改，但另一台设备已把云端更新到 v{r_ver}。为防止数据被静默覆盖，请选择处理方式：",
                        form.base_version
                    ),
                    Lang::En => format!(
                        "Local config was modified from v{}, while another device updated the cloud vault to v{r_ver}. Choose how to resolve this conflict:",
                        form.base_version
                    ),
                },
                12.5,
                p.text_2,
            ))
            .child(
                row()
                    .gap(px(12.))
                    .items_stretch()
                    .child(
                        col()
                            .flex_1()
                            .min_w_0()
                            .px(px(13.))
                            .py(px(11.))
                            .gap(px(6.))
                            .rounded(px(10.))
                            .bg(rgb(p.tile))
                            .border_1()
                            .border_color(rgb(p.tile_line))
                            .child(
                                row()
                                    .justify_between()
                                    .child(
                                        text(i18n::tr("本机版本", "Local"), 12.5, p.text)
                                            .font_weight(FontWeight::SEMIBOLD),
                                    )
                                    .child(text(i18n::tr("当前修改", "Modified"), 11.5, p.text_3)),
                            )
                            .child(stat_row(
                                i18n::tr("已保存主机", "Saved Hosts"),
                                l.hosts.len(),
                                r.hosts.len(),
                                i18n::tr("台", ""),
                            ))
                            .child(stat_row(
                                i18n::tr("主机分组", "Groups"),
                                l_groups,
                                r_groups,
                                i18n::tr("个", ""),
                            ))
                            .child(stat_row(
                                i18n::tr("快捷命令", "Snippets"),
                                l.shortcuts.len(),
                                r.shortcuts.len(),
                                i18n::tr("条", ""),
                            ))
                            .child(
                                row()
                                    .justify_between()
                                    .child(text(
                                        i18n::tr("代理 / 端口转发", "Proxies / Forwards"),
                                        12.,
                                        p.text_2,
                                    ))
                                    .child(
                                        text(format!("{} / {}", l.proxies.len(), l.forwards.len()), 12., p.text)
                                            .font_weight(FontWeight::SEMIBOLD),
                                    ),
                            ),
                    )
                    .child(
                        col()
                            .flex_1()
                            .min_w_0()
                            .px(px(13.))
                            .py(px(11.))
                            .gap(px(6.))
                            .rounded(px(10.))
                            .bg(rgb(p.tile))
                            .border_1()
                            .border_color(rgb(p.tile_line))
                            .child(
                                row()
                                    .justify_between()
                                    .child(
                                        text(
                                            match i18n::live() {
                                                Lang::ZhCn => format!("云端版本（v{r_ver}）"),
                                                Lang::En => format!("Cloud (v{r_ver})"),
                                            },
                                            12.5,
                                            p.text,
                                        )
                                        .font_weight(FontWeight::SEMIBOLD),
                                    )
                                    .child(text(r_time, 11.5, p.text_3)),
                            )
                            .child(stat_row(
                                i18n::tr("已保存主机", "Saved Hosts"),
                                r.hosts.len(),
                                l.hosts.len(),
                                i18n::tr("台", ""),
                            ))
                            .child(stat_row(
                                i18n::tr("主机分组", "Groups"),
                                r_groups,
                                l_groups,
                                i18n::tr("个", ""),
                            ))
                            .child(stat_row(
                                i18n::tr("快捷命令", "Snippets"),
                                r.shortcuts.len(),
                                l.shortcuts.len(),
                                i18n::tr("条", ""),
                            ))
                            .child(
                                row()
                                    .justify_between()
                                    .child(text(
                                        i18n::tr("代理 / 端口转发", "Proxies / Forwards"),
                                        12.,
                                        p.text_2,
                                    ))
                                    .child(
                                        text(format!("{} / {}", r.proxies.len(), r.forwards.len()), 12., p.text)
                                            .font_weight(FontWeight::SEMIBOLD),
                                    ),
                            ),
                    ),
            )
            .child(
                col()
                    .gap(px(8.))
                    .child(radio(
                        "conflict-merge",
                        ConflictChoice::Merge,
                        i18n::tr("智能合并（推荐）", "Smart Merge (Recommended)"),
                        Some(i18n::tr("两边新增都保留", "Keeps both sides")),
                        match i18n::live() {
                            Lang::ZhCn => format!(
                                "合并两边新增的主机、分组、快捷命令和转发规则；同一条目发生改动时以较新的为准，并推送为 v{next_ver}。"
                            ),
                            Lang::En => format!(
                                "Keeps new hosts, groups, snippets, and forwards from both sides; newer edits win on matching items, then uploads as v{next_ver}."
                            ),
                        },
                    ))
                    .child(radio(
                        "conflict-cloud",
                        ConflictChoice::Cloud,
                        i18n::tr("以云端为准（下载覆盖本机）", "Use Cloud (Overwrite Local)"),
                        None,
                        match i18n::live() {
                            Lang::ZhCn => format!(
                                "放弃本机未同步改动，完全与云端 v{r_ver} 一致；覆盖前会在本机自动留一份备份文件。"
                            ),
                            Lang::En => format!(
                                "Discard unsynced local changes and adopt cloud v{r_ver}. A local backup is saved automatically first."
                            ),
                        },
                    ))
                    .child(radio(
                        "conflict-local",
                        ConflictChoice::Local,
                        i18n::tr("以本机为准（上传覆盖云端）", "Use Local (Overwrite Cloud)"),
                        None,
                        match i18n::live() {
                            Lang::ZhCn => format!(
                                "保留本机当前配置，直接作为新版本 v{next_ver} 覆盖云端记录。"
                            ),
                            Lang::En => format!(
                                "Keep your current local configuration and overwrite the cloud vault as v{next_ver}."
                            ),
                        },
                    )),
            )
            .when(
                form.remote_vault.includes_secrets && !self.settings.sync.sync_secrets,
                |this| {
                    this.child(
                        row()
                            .items_start()
                            .px(px(10.))
                            .py(px(7.))
                            .gap(px(6.))
                            .rounded(px(8.))
                            .bg(rgb(p.tile))
                            .child(icon("key-round", 14., p.primary).mt(px(1.)))
                            .child(
                                text(
                                    i18n::tr(
                                        "云端包含加密密钥库：选择智能合并时将原样保留云端密钥，不会写入本机钥匙串。",
                                        "Cloud vault contains encrypted secrets. Smart Merge preserves them in the cloud without writing to your local keychain.",
                                    ),
                                    11.5,
                                    p.text_2,
                                )
                                .flex_1()
                                .min_w_0(),
                            ),
                    )
                },
            )
            .children(dialogs::problem(p, &modal.error))
            .child(
                row()
                    .pt(px(8.))
                    .border_t_1()
                    .border_color(rgb(p.line))
                    .justify_end()
                    .gap(px(10.))
                    .child(
                        button("cancel-conflict", i18n::tr("稍后处理", "Decide Later"))
                            .height(36.)
                            .on_click(cx.listener(|this, _, window, cx| {
                                if let Some(Dialog::Account(modal)) = &mut this.dialog {
                                    modal.cancel_inflight();
                                    modal.view = AccountView::Overview;
                                    window.focus(&this.dialog_focus, cx);
                                    cx.notify();
                                }
                            }))
                            .build(p),
                    )
                    .child(
                        button(
                            "submit-conflict",
                            if modal.is_busy() {
                                i18n::tr("正在处理…", "Applying…")
                            } else {
                                i18n::tr("按所选方案完成同步", "Apply & Sync")
                            },
                        )
                        .icon("check")
                        .height(36.)
                        .primary()
                        .on_click(cx.listener(|this, _, window, cx| {
                            this.submit_conflict(window, cx)
                        }))
                        .build(p),
                    ),
            )
    }

    /// 供软件启动时做一次轻量的自动同步检查（或云端 AI 模式冷启动额度水合）。
    pub(super) fn maybe_startup_sync(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let want_sync = self.settings.sync.auto_sync && self.settings.sync.remember_passphrase;
        let want_cloud_ai = self.settings.ai.mode == crate::store::AiMode::Cloud;
        if cfg!(feature = "selftest")
            || !self.settings.sync.is_logged_in()
            || (!want_sync && !want_cloud_ai)
        {
            return;
        }
        let expected_gen = self.sync_session_gen;
        let url = self.settings.sync.server_url.clone();
        let email = self.settings.sync.email.clone();
        let base_version = self.settings.sync.base_version;
        cx.spawn_in(window, async move |this, cx| {
            let tslot = Slot::of_sync_token(&url, &email);
            let Ok(Ok(Some(token))) = secret::enqueue(move || tslot.read()).await else {
                return;
            };
            if token.is_empty() {
                return;
            }
            let token = Zeroizing::new(token);
            let url_bg = url.clone();
            let tok_bg = Zeroizing::new((*token).clone());
            let (_abort, rx) = sync::spawn_op(async move { sync::me(&url_bg, &tok_bg).await });
            let Ok(Ok(me)) = rx.await else {
                return;
            };
            let _ = this.update(cx, |this, cx| {
                if this.sync_session_gen != expected_gen
                    || this.settings.sync.server_url != url
                    || this.settings.sync.email != email
                {
                    return;
                }
                let existing_unlocked = this
                    .sync_session
                    .as_ref()
                    .filter(|s| s.server_url == url && s.email == email)
                    .and_then(|s| s.unlocked.clone());
                let existing_ai = this
                    .sync_session
                    .as_ref()
                    .filter(|s| s.server_url == url && s.email == email)
                    .and_then(|s| s.ai_quota.clone());
                let attention = want_sync
                    && me
                        .vault
                        .as_ref()
                        .is_some_and(|v| v.version != base_version);
                this.sync_session = Some(SyncSession {
                    server_url: url,
                    email: me.email,
                    token,
                    unlocked: existing_unlocked,
                    remote_meta: me.vault,
                    attention,
                    ai_quota: merge_ai_quota(existing_ai, me.ai),
                });
                cx.notify();
            });
        })
        .detach();
    }
}
