//! 从“点了连接”到“连上了”：多级跳板机链路解析、密码/口令/TOTP 钥匙串读取、
//! 2FA 交互式弹窗、断线原地重连与指数退避自动重连。

use super::*;
use crate::{
    copy,
    i18n::{self, Lang},
    proxy::ProxyTarget,
    secret::Slot,
    ssh::{self, HopPlan, Login, SshPlan},
    store::{Auth, Protocol, Proxy},
    totp,
};
use gpui_component::{
    WindowExt as _,
    notification::{Notification, NotificationType},
};
use std::{
    path::PathBuf,
    time::{SystemTime, UNIX_EPOCH},
};
use zeroize::Zeroizing;

/// 连接前问一次密码，或者密钥文件的口令；若正在替跳板机问密码，`resume_target` 记录要继续连的目标主机及可选原地重连会话编号。
pub(super) type HopOverrides = std::collections::HashMap<u64, (Login, Option<(Slot, String)>)>;

pub(super) struct AskSecret {
    pub host: Host,
    pub secret: Entity<InputState>,
    pub remember: bool,
    pub resume_target: Option<(Host, Option<usize>, HopOverrides)>,
    pub error: Option<SharedString>,
    _enter: Subscription,
}

/// 2FA / keyboard-interactive 交互验证弹窗状态（支持 TOTP 自动填码与每秒倒计时刷新）。
pub(super) struct AuthModalState {
    pub server: String,
    pub user: String,
    pub name: String,
    pub instructions: String,
    pub prompts: Vec<ssh::AuthPromptItem>,
    pub step: usize,
    pub inputs: Vec<Entity<InputState>>,
    pub totp_secret: Option<Zeroizing<String>>,
    pub totp_auto_filled: bool,
    pub totp_refresh_in: Option<u64>,
    pub user_edited: bool,
    pub updating_totp: bool,
    reply: Option<futures::channel::oneshot::Sender<Option<Vec<String>>>>,
    _subs: Vec<Subscription>,
    _ticker: Option<Task<()>>,
}

impl AuthModalState {
    pub fn answer(&mut self, values: Option<Vec<String>>) {
        self._ticker = None;
        if let Some(tx) = self.reply.take() {
            let _ = tx.send(values);
        }
    }

    pub fn read_answers(&self, cx: &App) -> Vec<String> {
        self.inputs
            .iter()
            .map(|input| input.read(cx).value().to_string())
            .collect()
    }
}

impl Drop for AuthModalState {
    fn drop(&mut self) {
        self._ticker = None;
        if let Some(tx) = self.reply.take() {
            let _ = tx.send(None);
        }
    }
}

/// 断线原地重连倒计时状态（指数退避，最多 5 次自动重试防风暴）。
pub(super) struct ReconnectState {
    pub attempt: u8,
    pub remaining_secs: u8,
    pub paused: bool,
    pub _timer: Option<Task<()>>,
}

const RECONNECT_BACKOFF: [u8; 5] = [2, 4, 8, 16, 30];

pub(super) fn target(host: &Host, proxy: Option<ProxyTarget>) -> Target {
    Target {
        addr: host.addr.clone(),
        port: host.port,
        user: host.user.clone(),
        proxy,
    }
}

/// 在后台线程里解析代理配置并读取代理密码（如有），不阻塞界面。
/// 记了密码但钥匙串读不到或拒绝访问时直接报错，不静默发空密码。
pub(super) fn resolve_proxy_target(proxy: Option<Proxy>) -> Result<Option<ProxyTarget>, Failure> {
    let Some(proxy) = proxy else {
        return Ok(None);
    };
    let auth = if proxy.user.is_empty() {
        None
    } else {
        let password = if proxy.has_password {
            match Slot::of_proxy(&proxy).read() {
                Ok(Some(pw)) => pw,
                Ok(None) => {
                    return Err(Failure::Proxy(
                        i18n::tr(
                            "钥匙串里找不到这条代理的密码，请编辑代理重新填写。",
                            "Proxy password not found in OS keychain. Edit the proxy to re-enter it.",
                        )
                        .into(),
                    ));
                }
                Err(err) => {
                    return Err(Failure::Proxy(match i18n::live() {
                        Lang::ZhCn => format!("没能从系统钥匙串读出代理密码：{err}"),
                        Lang::En => format!("Failed to read proxy password from OS keychain: {err}"),
                    }));
                }
            }
        } else {
            String::new()
        };
        Some((proxy.user, password))
    };
    Ok(Some(ProxyTarget {
        kind: proxy.kind,
        addr: proxy.addr,
        port: proxy.port,
        auth,
    }))
}

pub(super) enum PlanPrepError {
    NeedSecret { host: Host, is_jump_hop: bool },
    Failed(Failure),
}

/// 在后台 FIFO 钥匙串队列里一次性解析跳板链全部代理、登录凭据与 TOTP 密钥。
pub(super) fn prepare_ssh_plan(
    jumps: Vec<Host>,
    final_host: Host,
    proxies: Vec<Proxy>,
    overrides: HopOverrides,
    override_totp: Option<Zeroizing<String>>,
) -> Result<SshPlan, PlanPrepError> {
    let resolve_one = |host: &Host, is_jump_hop: bool, is_final: bool| -> Result<HopPlan, PlanPrepError> {
        let proxy_cfg = host
            .proxy_id
            .and_then(|pid| proxies.iter().find(|p| p.id == pid).cloned());
        let proxy = match resolve_proxy_target(proxy_cfg) {
            Ok(p) => p,
            Err(why) => {
                let err = if is_jump_hop {
                    Failure::Jump {
                        hop: host.name.clone(),
                        cause: Box::new(why),
                    }
                } else {
                    why
                };
                return Err(PlanPrepError::Failed(err));
            }
        };
        let login_val = if let Some((ol, _)) = overrides.get(&host.id) {
            ol.clone()
        } else {
            match &host.auth {
                Auth::Agent => Login::Agent,
                Auth::Key(path) => {
                    let pass = if host.remember {
                        Slot::of(host).read().ok().flatten().unwrap_or_default()
                    } else {
                        String::new()
                    };
                    Login::Key {
                        path: from_home(path),
                        passphrase: (!pass.is_empty()).then_some(pass),
                    }
                }
                Auth::Password => {
                    if host.remember
                        && let Ok(Some(pw)) = Slot::of(host).read()
                    {
                        Login::Password(pw)
                    } else {
                        return Err(PlanPrepError::NeedSecret {
                            host: host.clone(),
                            is_jump_hop,
                        });
                    }
                }
            }
        };
        let totp_secret = if is_final && override_totp.is_some() {
            override_totp.clone()
        } else if host.ssh_opts().has_totp {
            Slot::of_totp(host)
                .read()
                .ok()
                .flatten()
                .filter(|s| !s.is_empty())
                .map(Zeroizing::new)
        } else {
            None
        };
        let opts = host.ssh_opts();
        Ok(HopPlan {
            label: host.name.clone(),
            target: target(host, proxy),
            login: login_val,
            totp_secret,
            keepalive_secs: opts.effective_keepalive_secs(),
            // 安全铁律：中间跳板机及 SFTP 连接强制禁用 ForwardAgent。
            forward_agent: is_final && host.protocol == Protocol::Ssh && opts.forward_agent,
        })
    };

    let mut hop_plans = Vec::with_capacity(jumps.len());
    for hop in &jumps {
        hop_plans.push(resolve_one(hop, true, false)?);
    }
    let final_plan = resolve_one(&final_host, false, true)?;
    Ok(SshPlan {
        jumps: hop_plans,
        final_hop: final_plan,
    })
}

/// 空着的口令当成没有口令。
pub(super) fn login(host: &Host, secret: String) -> Login {
    match &host.auth {
        Auth::Password => Login::Password(secret),
        Auth::Key(path) => Login::Key {
            path: from_home(path),
            passphrase: (!secret.is_empty()).then_some(secret),
        },
        Auth::Agent => Login::Agent,
    }
}

/// 手打的 `~/keys/web` 换成完整位置。
fn from_home(path: &str) -> PathBuf {
    let rest = path.strip_prefix("~/").or_else(|| path.strip_prefix("~\\"));
    match (rest, std::env::home_dir()) {
        (Some(rest), Some(home)) => home.join(rest),
        _ => PathBuf::from(path),
    }
}

/// 标题和说明。会话页和“测试连接”用同一套说法。
pub(super) fn explain(why: &Failure) -> (&'static str, String) {
    let c = copy::get();
    match why {
        Failure::Auth => (i18n::tr("登录失败", "Authentication Failed"), c.auth_failed.into()),
        Failure::KeyRejected => (i18n::tr("登录失败", "Authentication Failed"), c.key_rejected.into()),
        Failure::AgentUnavailable(msg) => (
            i18n::tr("SSH Agent 不可用", "SSH Agent Unavailable"),
            msg.clone(),
        ),
        Failure::AgentEmpty => (
            i18n::tr("SSH Agent 里没有密钥", "No Keys in SSH Agent"),
            i18n::tr(
                "已连上本机 SSH Agent，但里面没有任何可用密钥。请先执行 ssh-add 或解锁 1Password。",
                "Connected to local SSH Agent, but it holds no identities. Run ssh-add or unlock 1Password first.",
            )
            .into(),
        ),
        Failure::AgentRejected => (
            i18n::tr("SSH Agent 认证被拒", "SSH Agent Auth Rejected"),
            i18n::tr(
                "服务器没有接受本机 SSH Agent 提供的任何密钥，请核对用户名和服务器 authorized_keys。",
                "The server rejected all keys offered by your local SSH Agent. Check username and authorized_keys.",
            )
            .into(),
        ),
        Failure::AuthCancelled => (
            i18n::tr("已取消二次验证", "Verification Cancelled"),
            i18n::tr(
                "你取消了动态口令 / 交互式身份验证。",
                "You cancelled two-factor / keyboard-interactive authentication.",
            )
            .into(),
        ),
        Failure::Passphrase { wrong: false } => {
            (i18n::tr("密钥有口令", "Passphrase Required"), c.passphrase_needed.into())
        }
        Failure::Passphrase { wrong: true } => {
            (i18n::tr("密钥口令不对", "Wrong Passphrase"), c.passphrase_wrong.into())
        }
        Failure::KeyFile(why) => (
            i18n::tr("密钥文件打不开", "Cannot Open Key File"),
            format!("{}\n{why}", c.key_file_unreadable),
        ),
        Failure::NotAKey => (i18n::tr("密钥文件不能用", "Invalid Private Key"), c.not_a_key.into()),
        Failure::KeyDeclined => (
            i18n::tr("已取消连接", "Connection Cancelled"),
            i18n::tr("你没有确认这台服务器的指纹。", "You declined the server's host fingerprint.").into(),
        ),
        Failure::Connect(why) => (
            i18n::tr("连接失败", "Connection Failed"),
            format!("{}\n{why}", c.connect_failed),
        ),
        Failure::ProxyAuth => (i18n::tr("代理认证失败", "Proxy Auth Failed"), c.proxy_auth_failed.into()),
        Failure::Proxy(why) => (i18n::tr("代理连接失败", "Proxy Error"), why.clone()),
        Failure::NoSftp => (i18n::tr("不支持 SFTP", "SFTP Unavailable"), c.no_sftp.into()),
        Failure::Local(why) => (i18n::tr("本地终端打不开", "Local Terminal Error"), why.clone()),
        Failure::Serial(why) => (i18n::tr("串口打不开", "Serial Port Error"), why.clone()),
        Failure::Lost(why) => (i18n::tr("连接断开了", "Connection Lost"), why.clone()),
        Failure::KeyChanged { saved, got } => (
            c.key_changed_title,
            match i18n::live() {
                Lang::ZhCn => format!("{}\n\n上次记下的：{saved}\n这次收到的：{got}", c.key_changed_body),
                Lang::En => format!("{}\n\nSaved fingerprint: {saved}\nReceived fingerprint: {got}", c.key_changed_body),
            },
        ),
        Failure::Jump { hop, cause } => {
            let (inner_t, inner_d) = explain(cause);
            let title = match i18n::live() {
                Lang::ZhCn => "跳板机连接失败",
                Lang::En => "Jump Host Failed",
            };
            let detail = match i18n::live() {
                Lang::ZhCn => format!("跳板机「{hop}」{inner_t}：{inner_d}"),
                Lang::En => format!("Jump host \"{hop}\" — {inner_t}: {inner_d}"),
            };
            (title, detail)
        }
    }
}

impl AppView {
    /// 构建 2FA / keyboard-interactive 交互弹窗（带可选 TOTP 自动算码与每秒倒计时刷新）。
    pub(super) fn build_auth_modal(
        &mut self,
        pending: ssh::PendingAuth,
        window: &mut Window,
        cx: &mut Context<Self>,
        on_submit: impl Fn(&mut Self, &mut Window, &mut Context<Self>) + Clone + 'static,
        on_edit: impl Fn(&mut Self) -> bool + Clone + 'static,
        on_tick: impl Fn(&mut Self, &mut Window, &mut Context<Self>) + Clone + 'static,
    ) -> AuthModalState {
        self.build_auth_modal_inner(pending, true, window, cx, on_submit, on_edit, on_tick)
    }

    pub(super) fn build_auth_modal_inner(
        &mut self,
        pending: ssh::PendingAuth,
        auto_focus: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
        on_submit: impl Fn(&mut Self, &mut Window, &mut Context<Self>) + Clone + 'static,
        on_edit: impl Fn(&mut Self) -> bool + Clone + 'static,
        on_tick: impl Fn(&mut Self, &mut Window, &mut Context<Self>) + Clone + 'static,
    ) -> AuthModalState {
        let initial_totp = pending
            .totp_secret
            .as_deref()
            .and_then(|sec| totp::generate_now(sec).ok());
        let totp_auto_filled = initial_totp.is_some() && pending.prompts.len() == 1;
        let totp_refresh_in = initial_totp.as_ref().map(|(_, rem)| *rem);

        let mut inputs = Vec::with_capacity(pending.prompts.len());
        let mut _subs = Vec::with_capacity(pending.prompts.len() * 2);
        for (idx, item) in pending.prompts.iter().enumerate() {
            let initial_val = if idx == 0 {
                initial_totp.as_ref().map(|(code, _)| code.as_str()).unwrap_or("")
            } else {
                ""
            };
            let hint = if item.prompt.trim().is_empty() {
                i18n::tr("请输入验证内容", "Enter verification code")
            } else {
                ""
            };
            let item_echo = item.echo;
            let masked = !item_echo && !totp_auto_filled;
            let input = Self::input(hint, initial_val, masked, window, cx);
            let submit_cb = on_submit.clone();
            let edit_cb = on_edit.clone();
            let sub = cx.subscribe_in(&input, window, move |this, emitter, event: &InputEvent, window, cx| {
                match event {
                    InputEvent::PressEnter { .. } => submit_cb(this, window, cx),
                    InputEvent::Change => {
                        let first_edit = edit_cb(this);
                        if first_edit && !item_echo && totp_auto_filled {
                            let inp = emitter.clone();
                            window.defer(cx, move |window, cx| {
                                let _ = inp.update(cx, |s, cx| s.set_masked(true, window, cx));
                            });
                        }
                        cx.notify();
                    }
                    _ => {}
                }
            });
            _subs.push(sub);
            inputs.push(input);
        }
        if auto_focus && let Some(first) = inputs.first() {
            first.update(cx, |input, cx| {
                input.focus(window, cx);
                if totp_auto_filled {
                    input.select_all(window, cx);
                }
            });
        }
        let _ticker = pending.totp_secret.is_some().then(|| {
            let tick_cb = on_tick.clone();
            cx.spawn_in(window, async move |this, cx| {
                loop {
                    cx.background_executor().timer(Duration::from_secs(1)).await;
                    let alive = this.update_in(cx, |this, window, cx| {
                        tick_cb(this, window, cx);
                    });
                    if alive.is_err() {
                        break;
                    }
                }
            })
        });

        AuthModalState {
            server: pending.server,
            user: pending.user,
            name: pending.name,
            instructions: pending.instructions,
            prompts: pending.prompts,
            step: pending.step,
            inputs,
            totp_secret: pending.totp_secret,
            totp_auto_filled,
            totp_refresh_in,
            user_edited: false,
            updating_totp: false,
            reply: Some(pending.reply),
            _subs,
            _ticker,
        }
    }

    pub(super) fn tick_auth_modal(
        modal: &mut AuthModalState,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(ref secret) = modal.totp_secret else {
            return;
        };
        if let Ok((code, rem)) = totp::generate_now(secret) {
            modal.totp_refresh_in = Some(rem);
            if !modal.user_edited
                && let Some(first) = modal.inputs.first()
            {
                let cur = first.read(cx).value().to_string();
                if cur != code {
                    modal.updating_totp = true;
                    first.update(cx, |input, cx| input.set_value(code, window, cx));
                    modal.updating_totp = false;
                }
            }
            cx.notify();
        }
    }

    pub(super) fn open_session_auth_modal(
        &mut self,
        id: usize,
        pending: ssh::PendingAuth,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let auto_focus = !self.has_modal()
            && self.active_tab().is_some_and(|t| t.tree.contains(id));
        let modal = self.build_auth_modal_inner(
            pending,
            auto_focus,
            window,
            cx,
            move |this, window, cx| this.submit_session_auth(id, window, cx),
            move |this| {
                if let Some(s) = this.session_mut(id)
                    && let Some(m) = &mut s.pending_auth
                    && !m.updating_totp
                    && !m.user_edited
                {
                    m.user_edited = true;
                    return true;
                }
                false
            },
            move |this, window, cx| {
                let mut modal_opt = this.session_mut(id).and_then(|s| s.pending_auth.take());
                if let Some(ref mut modal) = modal_opt {
                    Self::tick_auth_modal(modal, window, cx);
                    if let Some(s) = this.session_mut(id) {
                        s.pending_auth = modal_opt;
                    }
                }
            },
        );
        if let Some(session) = self.session_mut(id) {
            session.pending_auth = Some(modal);
        }
        cx.notify();
    }

    pub(super) fn submit_session_auth(
        &mut self,
        id: usize,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(mut modal) = self.session_mut(id).and_then(|s| s.pending_auth.take()) else {
            return;
        };
        let answers = modal.read_answers(cx);
        modal.answer(Some(answers));
        if self.active == Some(id) && !self.has_modal() {
            self.show(Some(id), window, cx);
        } else {
            cx.notify();
        }
    }

    pub(super) fn cancel_session_auth(
        &mut self,
        id: usize,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if let Some(mut modal) = self.session_mut(id).and_then(|s| s.pending_auth.take()) {
            modal.answer(None);
        }
        if self.active == Some(id) && !self.has_modal() {
            self.show(Some(id), window, cx);
        } else {
            cx.notify();
        }
    }

    /// 连一台保存过的主机：自动解析跳板链与钥匙串凭据（缺失密码时会弹出对应跳板或主机的密码框）。
    pub(super) fn start(&mut self, host: Host, window: &mut Window, cx: &mut Context<Self>) {
        self.start_inner(host, HopOverrides::new(), None, window, cx);
    }

    pub(super) fn start_inner(
        &mut self,
        host: Host,
        overrides: HopOverrides,
        in_place_id: Option<usize>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if host.protocol == Protocol::Rdp {
            self.launch_rdp(host, None, window, cx);
            return;
        }
        if host.protocol == Protocol::Serial {
            if let Some(id) = in_place_id {
                self.reconnect_non_ssh_in_place(id, host, window, cx);
                return;
            }
            let norm = crate::serial::validate_device_path(&host.addr).ok();
            if let Some(existing_id) = self.sessions.iter().rev().find_map(|s| {
                let h = s.host()?;
                let active = matches!(s.status, Status::Connecting | Status::Connected);
                if active && h.protocol == Protocol::Serial {
                    let same = match (&norm, crate::serial::validate_device_path(&h.addr).ok()) {
                        (Some(a), Some(b)) => a.eq_ignore_ascii_case(&b),
                        _ => h.addr.eq_ignore_ascii_case(&host.addr),
                    };
                    return same.then_some(s.id);
                }
                None
            }) {
                self.show(Some(existing_id), window, cx);
                return;
            }
            self.connect(host, Login::Password(String::new()), None, window, cx);
            return;
        }
        if host.protocol == Protocol::Telnet {
            if let Some(id) = in_place_id {
                self.reconnect_non_ssh_in_place(id, host, window, cx);
                return;
            }
            self.connect(host, Login::Password(String::new()), None, window, cx);
            return;
        }

        // 先校验跳板机链无环且有效。
        let jumps = match self.hosts.resolve_jump_chain(host.ssh_opts().jump_id, host.id) {
            Ok(chain) => chain,
            Err(err) => {
                let msg = err.message();
                if let Some(sid) = in_place_id {
                    self.on_event(sid, Event::Failed(Failure::Connect(msg.clone())), window, cx);
                }
                self.warn(msg, window, cx);
                return;
            }
        };
        let proxies = self.hosts.proxies().to_vec();
        let bg_jumps = jumps.clone();
        let bg_final = host.clone();
        let keep_all: Vec<(Slot, String)> = overrides
            .values()
            .filter_map(|(_, kp)| kp.clone())
            .collect();
        let resume_overrides = overrides.clone();
        let reading = crate::secret::enqueue(move || {
            prepare_ssh_plan(bg_jumps, bg_final, proxies, overrides, None)
        });
        self.unlocking = Some(cx.spawn_in(window, async move |this, cx| {
            let Ok(prep) = reading.await else {
                return;
            };
            let _ = this.update_in(cx, |this, window, cx| {
                this.unlocking = None;
                match prep {
                    Ok(plan) => {
                        if let Some(id) = in_place_id {
                            this.connect_ssh_plan_in_place(id, host, plan, keep_all, window, cx);
                        } else {
                            this.connect_ssh_plan(host, plan, keep_all, window, cx);
                        }
                    }
                    Err(PlanPrepError::NeedSecret { host: need_host, is_jump_hop }) => {
                        if !this.has_modal() {
                            let resume = if is_jump_hop || !resume_overrides.is_empty() {
                                Some((host, in_place_id, resume_overrides))
                            } else {
                                in_place_id.map(|id| (host, Some(id), resume_overrides))
                            };
                            this.ask_secret_for(need_host, resume, window, cx);
                        } else if let Some(sid) = in_place_id {
                            this.on_event(sid, Event::Failed(Failure::Auth), window, cx);
                        }
                    }
                    Err(PlanPrepError::Failed(why)) => {
                        if let Some(sid) = in_place_id {
                            this.on_event(sid, Event::Failed(why), window, cx);
                        } else {
                            let (t, d) = explain(&why);
                            this.warn(
                                match i18n::live() {
                                    Lang::ZhCn => format!("{t}：{d}"),
                                    Lang::En => format!("{t}: {d}"),
                                },
                                window,
                                cx,
                            );
                        }
                    }
                }
            });
        }));
    }

    /// “重新连接” / “重新打开”：本地终端原地重开（保留分屏树、颜色与锁定状态）；远端已连上过则保留滚屏历史原地重连！
    pub(super) fn retry(&mut self, id: usize, window: &mut Window, cx: &mut Context<Self>) {
        let Some(session) = self.session(id) else {
            return;
        };
        if session.is_local() {
            self.reopen_local_in_place(id, window, cx);
            return;
        }
        let ever_connected = session.ever_connected;
        let in_terminal = session.tab == Tab::Terminal;
        let was_auth_fail = matches!(
            session.status,
            Status::Failed(Failure::Auth | Failure::Passphrase { .. })
        );
        let host = session.host().expect("非本地会话必有主机");
        let host = self.hosts.get(host.id).unwrap_or(host).clone();
        if was_auth_fail
            && matches!(host.protocol, Protocol::Ssh | Protocol::Sftp)
            && host.auth != Auth::Agent
        {
            let resume = (ever_connected && in_terminal)
                .then(|| (host.clone(), Some(id), HopOverrides::new()));
            self.ask_secret_for(host, resume, window, cx);
        } else if ever_connected && in_terminal {
            self.reconnect_in_place(id, window, cx);
        } else {
            self.start(host, window, cx);
        }
    }

    /// 断线后保留当前标签页、终端滚屏历史与文件/监控面板，原地发起重连。
    pub(super) fn reconnect_in_place(&mut self, id: usize, window: &mut Window, cx: &mut Context<Self>) {
        let host = match self.session_mut(id) {
            Some(s) if !s.is_local() => {
                s.reconnect = None;
                s.pending_key = None;
                s.pending_auth = None;
                let h = s.host().expect("非本地会话必有主机").clone();
                self.hosts.get(h.id).cloned().unwrap_or(h)
            }
            _ => return,
        };
        self.start_inner(host, HopOverrides::new(), Some(id), window, cx);
    }

    pub(super) fn stop_auto_reconnect(&mut self, id: usize, cx: &mut Context<Self>) {
        if let Some(session) = self.session_mut(id)
            && let Some(rc) = &mut session.reconnect
        {
            rc.paused = true;
            rc._timer = None;
            cx.notify();
        }
    }

    fn schedule_auto_reconnect(&mut self, id: usize, window: &mut Window, cx: &mut Context<Self>) {
        let auto = {
            let Some(session) = self.session(id) else {
                return;
            };
            if !session.ever_connected || session.is_local() {
                return;
            }
            session
                .host()
                .is_some_and(|h| self.hosts.get(h.id).unwrap_or(h).ssh_opts().auto_reconnect)
        };
        if !auto {
            return;
        }
        let Some(session) = self.session_mut(id) else {
            return;
        };
        let next_attempt = session.reconnect.as_ref().map_or(1, |r| r.attempt.saturating_add(1));
        if session.reconnect.as_ref().is_some_and(|r| r.paused)
            || (next_attempt as usize) > RECONNECT_BACKOFF.len()
        {
            session.reconnect = Some(ReconnectState {
                attempt: RECONNECT_BACKOFF.len() as u8,
                remaining_secs: 0,
                paused: true,
                _timer: None,
            });
            return;
        }
        let delay = RECONNECT_BACKOFF[next_attempt as usize - 1];
        let timer = cx.spawn_in(window, async move |this, cx| {
            loop {
                cx.background_executor().timer(Duration::from_secs(1)).await;
                let action = this.update_in(cx, |this, window, cx| {
                    let Some(s) = this.session_mut(id) else {
                        return;
                    };
                    let Some(rc) = &mut s.reconnect else {
                        return;
                    };
                    if rc.paused || !matches!(s.status, Status::Failed(Failure::Lost(_))) {
                        rc._timer = None;
                        return;
                    }
                    if rc.remaining_secs > 1 {
                        rc.remaining_secs -= 1;
                        cx.notify();
                    } else {
                        rc.remaining_secs = 0;
                        rc._timer = None;
                        this.reconnect_in_place(id, window, cx);
                    }
                });
                if action.is_err() {
                    break;
                }
            }
        });
        session.reconnect = Some(ReconnectState {
            attempt: next_attempt,
            remaining_secs: delay,
            paused: false,
            _timer: Some(timer),
        });
    }

    /// 唤起系统原生 RDP 客户端（Windows: mstsc.exe，macOS: Microsoft Windows App），并记入“最近连接”。
    pub(super) fn launch_rdp(
        &mut self,
        host: Host,
        one_time_password: Option<String>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let host_for_bg = host.clone();
        #[cfg(windows)]
        let pw_rx = if one_time_password.as_ref().is_some_and(|p| !p.is_empty()) {
            None
        } else if host.remember {
            let slot = Slot::of(&host);
            Some(crate::secret::enqueue(move || slot.read()))
        } else {
            None
        };
        #[cfg(not(windows))]
        let _ = &one_time_password;

        cx.spawn_in(window, async move |this, cx| {
            #[cfg(windows)]
            let (pw, keychain_miss) = if let Some(pw) = one_time_password.filter(|p| !p.is_empty()) {
                (Some(pw), false)
            } else if let Some(rx) = pw_rx {
                match rx.await {
                    Ok(Ok(Some(pw))) if !pw.is_empty() => (Some(pw), false),
                    _ => (None, true),
                }
            } else {
                (None, false)
            };
            #[cfg(not(windows))]
            let (pw, keychain_miss): (Option<String>, bool) = (None, false);

            let res = cx
                .background_executor()
                .spawn(async move { crate::rdp::launch(&host_for_bg, pw.as_deref()) })
                .await;
            let _ = this.update_in(cx, |this, window, cx| match res {
                Ok(outcome) => {
                    if this.broken.is_none() && this.hosts.get(host.id).is_some() {
                        let now = SystemTime::now().duration_since(UNIX_EPOCH);
                        let _ = this.hosts.touch(host.id, now.map_or(0, |now| now.as_secs()));
                    }
                    let msg = if keychain_miss {
                        match i18n::live() {
                            Lang::ZhCn => format!(
                                "已通过 {} 打开「{}」（未读到已保存密码，请在远程桌面窗口中输入）",
                                outcome.client_name, host.name
                            ),
                            Lang::En => format!(
                                "Opened \"{}\" via {} (saved password unavailable — please enter it in the RDP window)",
                                host.name, outcome.client_name
                            ),
                        }
                    } else if outcome.dpapi_fallback {
                        match i18n::live() {
                            Lang::ZhCn => format!(
                                "已通过 {} 打开「{}」（本机凭据加密未生效，请在远程桌面窗口中输入密码）",
                                outcome.client_name, host.name
                            ),
                            Lang::En => format!(
                                "Opened \"{}\" via {} (local credential encryption unavailable — please enter your password in the RDP window)",
                                host.name, outcome.client_name
                            ),
                        }
                    } else {
                        match i18n::live() {
                            Lang::ZhCn => format!("已通过 {} 打开「{}」", outcome.client_name, host.name),
                            Lang::En => format!("Opened \"{}\" via {}", host.name, outcome.client_name),
                        }
                    };
                    let note = Notification::new().message(msg).with_type(NotificationType::Success);
                    window.push_notification(note, cx);
                    cx.notify();
                }
                Err(err) => {
                    this.warn(err, window, cx);
                }
            });
        })
        .detach();
    }

    /// 打开一个本机终端标签。
    pub(super) fn open_local(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let id = self.spawn_local_session(window, cx);
        self.register_new_tab(id, None, None);
        self.show(Some(id), window, cx);
    }

    pub(super) fn register_files_wishes(
        &mut self,
        files: &Entity<Files>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let fid = files.entity_id();
        if self.files_wishes.contains_key(&fid) {
            return;
        }
        let obs = cx.observe(files, |_, _, cx| cx.notify());
        let sub = cx.subscribe_in(files, window, |this, files, wish, window, cx| {
            this.grant(files, wish, window, cx)
        });
        self.files_wishes.insert(fid, (obs, sub));
    }

    pub(super) fn register_monitor_wishes(
        &mut self,
        monitor: &Entity<Monitor>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let mid = monitor.entity_id();
        if self.monitor_wishes.contains_key(&mid) {
            return;
        }
        let modal_flag = monitor.read(cx).modal_flag();
        let obs = cx.observe(monitor, |_, _, cx| cx.notify());
        let sub = cx.subscribe_in(
            monitor,
            window,
            |this, monitor, wish: &monitor::MonitorWish, window, cx| match wish {
                monitor::MonitorWish::OpenContainerShell { id, name } => {
                    this.open_container_shell(monitor.clone(), id.clone(), name.clone(), window, cx);
                }
            },
        );
        self.monitor_wishes.insert(mid, (modal_flag, obs, sub));
    }

    pub(super) fn spawn_monitor(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Entity<Monitor> {
        let m = cx.new(|_| Monitor::new());
        self.register_monitor_wishes(&m, window, cx);
        m
    }

    pub(super) fn open_container_shell(
        &mut self,
        monitor: Entity<Monitor>,
        container_id: String,
        container_name: String,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(cid) = crate::monitor::validate_hex_container_id(&container_id) else {
            self.warn(
                i18n::tr(
                    "容器 ID 格式不合法，已拒绝打开终端",
                    "Invalid container ID — refused to open shell",
                ),
                window,
                cx,
            );
            return;
        };
        let mid = monitor.entity_id();
        let Some((anchor_sid, tab_id, live_host, link, shared_files, shared_monitor)) =
            self.sessions.iter().find_map(|s| {
                let is_owner = s.monitor.as_ref().is_some_and(|m| m.entity_id() == mid);
                let h = s.host()?;
                if is_owner
                    && h.protocol == Protocol::Ssh
                    && let Some(link) = s.link.clone().filter(|l| !l.is_closed())
                {
                    let live = self.hosts.get(h.id).cloned().unwrap_or_else(|| h.clone());
                    let tab_id = self.tab_id_of_session(s.id)?;
                    return Some((
                        s.id,
                        tab_id,
                        live,
                        link,
                        s.files.clone(),
                        s.monitor.clone(),
                    ));
                }
                None
            })
        else {
            self.warn(
                i18n::tr(
                    "当前连接已断开，无法打开容器终端",
                    "SSH connection is disconnected — cannot open container shell",
                ),
                window,
                cx,
            );
            return;
        };
        let clean_name = crate::monitor::clean_remote_field(&container_name, 64);
        let badge = if clean_name.is_empty() {
            cid.chars().take(12).collect()
        } else {
            clean_name
        };
        let exec_cmd = format!(
            r#"sh -c 'if [ -n "$HOME" ]; then PATH="${{PATH:+$PATH:}}$HOME/.local/bin"; fi; export PATH; exec docker exec -it {cid} sh -c "if command -v bash >/dev/null 2>&1; then exec bash; else exec sh; fi"'"#
        );
        let Some(leaf_count) = self.tab(tab_id).map(|t| t.tree.leaf_count()) else {
            return;
        };
        let focused_sid = self.tab(tab_id).map(|t| t.focused).unwrap_or(anchor_sid);
        // 若超过 4 窗格需新开标签页，则分配独立 Files/Monitor 避免跨标签共享实体状态。
        let (tab_files, tab_monitor) = if leaf_count < MAX_SPLIT_PANES {
            (shared_files, shared_monitor)
        } else {
            let name = live_host.name.clone().into();
            let server = (
                live_host.addr.clone(),
                live_host.port,
                live_host.user.clone(),
                live_host.proxy_id,
            );
            let left = self.leftovers.entry(server).or_default().clone();
            let f = cx.new(|cx| Files::new(name, left, window, cx));
            self.sync_files_prefs(&f, &live_host, cx);
            self.register_files_wishes(&f, window, cx);
            let m = self.spawn_monitor(window, cx);
            (Some(f), Some(m))
        };
        let new_sid = self.spawn_multiplexed_exec_session(
            live_host,
            link,
            tab_files,
            tab_monitor,
            exec_cmd,
            badge,
            window,
            cx,
        );
        if leaf_count < MAX_SPLIT_PANES {
            self.set_tab_view_mode(tab_id, Tab::Terminal, cx);
            self.attach_split_leaf(tab_id, focused_sid, new_sid, SplitAxis::Horizontal, window, cx);
        } else {
            self.register_new_tab(new_sid, Some(tab_id), None);
            self.show(Some(new_sid), window, cx);
        }
    }

    /// 在当前窗口原地重启一个已结束的本地终端（保留标签顺序、颜色、锁定与分屏树位置）。
    fn reopen_local_in_place(&mut self, id: usize, window: &mut Window, cx: &mut Context<Self>) {
        let Some(session) = self.session(id) else {
            return;
        };
        let view = session.view.clone();
        let shared = view.read(cx).shared_handle().clone();
        let (commands, commands_rx) = tokio::sync::mpsc::unbounded_channel();
        let (events, events_rx) = ui_mpsc::unbounded();
        shared.rebind(commands.clone(), events.clone());
        view.update(cx, |v, _| v.rebind_commands(commands.clone()));
        let screen = view.downgrade();
        let redraw = shared.clone();
        let _events = cx.spawn_in(window, async move |this, cx| {
            Self::pump_session_events(id, screen, redraw, events_rx, this, cx).await;
        });
        crate::pty::spawn(shared, commands_rx, events);
        if let Some(s) = self.session_mut(id) {
            s.status = Status::Connecting;
            s.commands = commands;
            s._events = _events;
        }
        self.show(Some(id), window, cx);
    }

    /// 创建一个本机终端 `Session` 并加入 `self.sessions`（不自动挂顶栏标签，供新建标签与分屏共用）。
    pub(super) fn spawn_local_session(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> usize {
        let id = self.next_id;
        self.next_id += 1;

        let (commands, commands_rx) = tokio::sync::mpsc::unbounded_channel();
        let (events, events_rx) = ui_mpsc::unbounded();
        let size = TermSize { cols: 80, rows: 24 };
        let shared = Arc::new(Shared::new(size, commands.clone(), events.clone()));
        let view = cx.new(|cx| TerminalView::new(shared.clone(), commands.clone(), cx));
        let (_view_sel, _view_input, _view_menu) =
            self.subscribe_terminal_view(id, &view, window, cx);

        let screen = view.downgrade();
        let redraw = shared.clone();
        let _events = cx.spawn_in(window, async move |this, cx| {
            Self::pump_session_events(id, screen, redraw, events_rx, this, cx).await;
        });

        let include_ctx = self.settings.ai.include_context;
        crate::pty::spawn(shared, commands_rx, events);
        self.sessions.push(Session {
            id,
            kind: SessionKind::Local { shell: String::new() },
            status: Status::Connecting,
            link: None,
            pending_key: None,
            pending_auth: None,
            ever_connected: false,
            reconnect: None,
            keep_all: Vec::new(),
            commands,
            view,
            find: None,
            tab: Tab::Terminal,
            files: None,
            monitor: None,
            exec_command: None,
            pane_badge: None,
            ai: AiPane::new(include_ctx),
            cwd_probe: None,
            pending_drop: None,
            staged_upload: None,
            transfer_card_dismissed_id: 0,
            transfer_task: None,
            _view_sel,
            _view_input,
            _view_menu,
            _events,
        });
        id
    }

    /// 在已有 SSH `Arc<Link>` 上复用通道秒开一个新终端分屏窗格，并共享 `Files` / `Monitor`。
    pub(super) fn spawn_multiplexed_ssh_session(
        &mut self,
        host: Host,
        link: Arc<Link>,
        files: Option<Entity<Files>>,
        monitor: Option<Entity<Monitor>>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> usize {
        self.spawn_multiplexed_ssh_inner(host, link, files, monitor, None, None, window, cx)
    }

    #[allow(clippy::too_many_arguments)]
    pub(super) fn spawn_multiplexed_exec_session(
        &mut self,
        host: Host,
        link: Arc<Link>,
        files: Option<Entity<Files>>,
        monitor: Option<Entity<Monitor>>,
        exec_command: String,
        pane_badge: String,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> usize {
        self.spawn_multiplexed_ssh_inner(
            host,
            link,
            files,
            monitor,
            Some(exec_command),
            Some(pane_badge),
            window,
            cx,
        )
    }

    #[allow(clippy::too_many_arguments)]
    fn spawn_multiplexed_ssh_inner(
        &mut self,
        host: Host,
        link: Arc<Link>,
        files: Option<Entity<Files>>,
        monitor: Option<Entity<Monitor>>,
        exec_command: Option<String>,
        pane_badge: Option<String>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> usize {
        if let Some(ref f) = files {
            self.register_files_wishes(f, window, cx);
        }
        if let Some(ref m) = monitor {
            self.register_monitor_wishes(m, window, cx);
        }
        let id = self.next_id;
        self.next_id += 1;

        let (commands, commands_rx) = tokio::sync::mpsc::unbounded_channel();
        let (events, events_rx) = ui_mpsc::unbounded();
        let size = TermSize { cols: 80, rows: 24 };
        let shared = Arc::new(Shared::new(size, commands.clone(), events.clone()));
        let view = cx.new(|cx| TerminalView::new(shared.clone(), commands.clone(), cx));
        let (_view_sel, _view_input, _view_menu) =
            self.subscribe_terminal_view(id, &view, window, cx);
        let screen = view.downgrade();
        let redraw = shared.clone();
        let exec_bg = exec_command.clone();
        let _events = cx.spawn_in(window, async move |this, cx| {
            if let Some(cmd) = exec_bg {
                ssh::connect_exec_on_link(link, cmd, shared, commands_rx, events);
            } else {
                ssh::connect_on_link(link, shared, commands_rx, events);
            }
            Self::pump_session_events(id, screen, redraw, events_rx, this, cx).await;
        });

        let include_ctx = self.settings.ai.include_context;
        self.sessions.push(Session {
            id,
            kind: SessionKind::Ssh(host),
            status: Status::Connecting,
            link: None,
            pending_key: None,
            pending_auth: None,
            ever_connected: false,
            reconnect: None,
            keep_all: Vec::new(),
            commands,
            view,
            find: None,
            tab: Tab::Terminal,
            files,
            monitor,
            exec_command,
            pane_badge,
            ai: AiPane::new(include_ctx),
            cwd_probe: None,
            pending_drop: None,
            staged_upload: None,
            transfer_card_dismissed_id: 0,
            transfer_task: None,
            _view_sel,
            _view_input,
            _view_menu,
            _events,
        });
        id
    }

    /// 创建一个独立占位 `Session`（带独立的 `Files` / `Monitor`），供克隆标签、分屏打开其他主机使用。
    pub(super) fn spawn_standalone_session_placeholder(
        &mut self,
        host: &Host,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> usize {
        let is_ssh = host.protocol == Protocol::Ssh;
        let is_sftp = host.protocol == Protocol::Sftp;
        let files = if is_ssh || is_sftp {
            let name = host.name.clone().into();
            let server = (host.addr.clone(), host.port, host.user.clone(), host.proxy_id);
            let left = self.leftovers.entry(server).or_default().clone();
            let f = cx.new(|cx| Files::new(name, left, window, cx));
            self.sync_files_prefs(&f, host, cx);
            self.register_files_wishes(&f, window, cx);
            Some(f)
        } else {
            None
        };
        let monitor = is_ssh.then(|| self.spawn_monitor(window, cx));
        let id = self.next_id;
        self.next_id += 1;

        let (commands, _commands_rx) = tokio::sync::mpsc::unbounded_channel();
        let (events, events_rx) = ui_mpsc::unbounded();
        let size = TermSize { cols: 80, rows: 24 };
        let shared = Arc::new(Shared::new(size, commands.clone(), events));
        let view = cx.new(|cx| TerminalView::new(shared.clone(), commands.clone(), cx));
        let (_view_sel, _view_input, _view_menu) =
            self.subscribe_terminal_view(id, &view, window, cx);
        let screen = view.downgrade();
        let _events = cx.spawn_in(window, async move |this, cx| {
            Self::pump_session_events(id, screen, shared, events_rx, this, cx).await;
        });

        let include_ctx = self.settings.ai.include_context;
        self.sessions.push(Session {
            id,
            kind: SessionKind::Ssh(host.clone()),
            status: Status::Connecting,
            link: None,
            pending_key: None,
            pending_auth: None,
            ever_connected: false,
            reconnect: None,
            keep_all: Vec::new(),
            commands,
            view,
            find: None,
            tab: if is_sftp { Tab::Files } else { Tab::Terminal },
            files,
            monitor,
            exec_command: None,
            pane_badge: None,
            ai: AiPane::new(include_ctx),
            cwd_probe: None,
            pending_drop: None,
            staged_upload: None,
            transfer_card_dismissed_id: 0,
            transfer_task: None,
            _view_sel,
            _view_input,
            _view_menu,
            _events,
        });
        id
    }

    pub(super) fn ask_secret(&mut self, host: Host, window: &mut Window, cx: &mut Context<Self>) {
        self.ask_secret_for(host, None, window, cx);
    }

    pub(super) fn ask_secret_for(
        &mut self,
        host: Host,
        resume_target: Option<(Host, Option<usize>, HopOverrides)>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let hint = match host.auth {
            Auth::Password => i18n::tr("登录密码", "Login password"),
            Auth::Key(_) => i18n::tr("密钥口令", "Key passphrase"),
            Auth::Agent => i18n::tr("登录密码", "Login password"),
        };
        let secret = Self::input(hint, "", true, window, cx);
        secret.update(cx, |input, cx| input.focus(window, cx));
        let _enter = cx.subscribe_in(&secret, window, |this, _, event: &InputEvent, window, cx| {
            if matches!(event, InputEvent::PressEnter { .. }) {
                this.submit_secret(window, cx);
            }
        });
        self.dialog = Some(Dialog::Secret(AskSecret {
            remember: host.remember,
            host,
            secret,
            resume_target,
            error: None,
            _enter,
        }));
        cx.notify();
    }

    pub(super) fn submit_secret(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(Dialog::Secret(ask)) = &mut self.dialog else {
            return;
        };
        let secret = ask.secret.read(cx).value().to_string();
        if secret.is_empty() {
            ask.error = Some(i18n::tr("还没填", "Required").into());
            cx.notify();
            return;
        }
        let mut host = ask.host.clone();
        let resume_target = ask.resume_target.clone();
        let saved = self.hosts.get(host.id).is_some();
        let changed = saved && host.remember != ask.remember;
        host.remember = saved && ask.remember;
        self.dialog = None;
        if changed && self.broken.is_none() {
            if let Err(err) = self.hosts.put(host.clone()) {
                self.warn(
                    match i18n::live() {
                        Lang::ZhCn => format!("没存下来：{err}"),
                        Lang::En => format!("Failed to save: {err}"),
                    },
                    window,
                    cx,
                );
            } else if !host.remember {
                self.forget(Slot::of(&host), window, cx);
            }
        }
        let keep = host.remember.then(|| secret.clone());
        let login_val = login(&host, secret);
        if let Some((target_host, in_place_id, mut overrides)) = resume_target {
            // 跳板机与目标机凭据都暂存于内存，直到整条链路登录成功（Event::Connected）才写入钥匙串。
            let kp = keep.map(|s| (Slot::of(&host), s));
            overrides.insert(host.id, (login_val, kp));
            self.start_inner(target_host, overrides, in_place_id, window, cx);
        } else {
            self.connect(host, login_val, keep, window, cx);
        }
    }

    /// 兼容表单刚保存并立即连接/直连路径：SSH/SFTP 同步创建标签页并激活（供自动验收与即时反馈），跳板链与钥匙串在后台任务里解析。
    pub(super) fn connect(
        &mut self,
        host: Host,
        login_val: Login,
        keep: Option<String>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if !matches!(host.protocol, Protocol::Ssh | Protocol::Sftp) {
            self.connect_non_ssh(host, window, cx);
            return;
        }
        let before = self.take_reusable_dead_tab(&host, cx);
        let is_sftp = host.protocol == Protocol::Sftp;
        let (files, tab) = before.unwrap_or_else(|| {
            let name = host.name.clone().into();
            let server = (host.addr.clone(), host.port, host.user.clone(), host.proxy_id);
            let left = self.leftovers.entry(server).or_default().clone();
            let initial = if is_sftp { Tab::Files } else { Tab::Terminal };
            (cx.new(|cx| Files::new(name, left, window, cx)), initial)
        });
        let tab = if is_sftp { Tab::Files } else { tab };
        self.sync_files_prefs(&files, &host, cx);
        files.update(cx, |files, _| files.title = host.name.clone().into());
        self.register_files_wishes(&files, window, cx);
        let monitor = (host.protocol == Protocol::Ssh).then(|| self.spawn_monitor(window, cx));
        let id = self.next_id;
        self.next_id += 1;

        let (commands, commands_rx) = tokio::sync::mpsc::unbounded_channel();
        let (events, events_rx) = ui_mpsc::unbounded();
        let size = TermSize { cols: 80, rows: 24 };
        let shared = Arc::new(Shared::new(size, commands.clone(), events.clone()));
        let view = cx.new(|cx| TerminalView::new(shared.clone(), commands.clone(), cx));
        let (_view_sel, _view_input, _view_menu) =
            self.subscribe_terminal_view(id, &view, window, cx);

        let kp = keep.map(|s| (Slot::of(&host), s));
        let keep_all: Vec<(Slot, String)> = kp.iter().cloned().collect();
        let mut overrides = HopOverrides::new();
        overrides.insert(host.id, (login_val, kp));
        let resume_overrides = overrides.clone();
        let jumps_res = self
            .hosts
            .resolve_jump_chain(host.ssh_opts().jump_id, host.id);
        let proxies = self.hosts.proxies().to_vec();
        let bg_host = host.clone();
        let resume_host = host.clone();
        let known = self.known.clone();
        let screen = view.downgrade();
        let redraw = shared.clone();
        let _events = cx.spawn_in(window, async move |this, cx| {
            let jumps = match jumps_res {
                Ok(chain) => chain,
                Err(err) => {
                    let _ = this.update_in(cx, |this, window, cx| {
                        this.on_event(id, Event::Failed(Failure::Connect(err.message())), window, cx);
                    });
                    return;
                }
            };
            let Ok(prep) = crate::secret::enqueue(move || {
                prepare_ssh_plan(jumps, bg_host, proxies, overrides, None)
            })
            .await
            else {
                return;
            };
            match prep {
                Ok(plan) => {
                    if is_sftp {
                        ssh::connect_sftp_plan(plan, known, commands_rx, events);
                    } else {
                        ssh::connect_plan(plan, known, shared, commands_rx, events);
                    }
                    Self::pump_session_events(id, screen, redraw, events_rx, this, cx).await;
                }
                Err(PlanPrepError::NeedSecret { host: need_host, .. }) => {
                    let _ = this.update_in(cx, |this, window, cx| {
                        if !this.has_modal() {
                            this.ask_secret_for(
                                need_host,
                                Some((resume_host, Some(id), resume_overrides)),
                                window,
                                cx,
                            );
                        }
                    });
                }
                Err(PlanPrepError::Failed(why)) => {
                    let _ = this.update_in(cx, |this, window, cx| {
                        this.on_event(id, Event::Failed(why), window, cx);
                    });
                }
            }
        });

        let include_ctx = self.settings.ai.include_context;
        self.sessions.push(Session {
            id,
            kind: SessionKind::Ssh(host),
            status: Status::Connecting,
            link: None,
            pending_key: None,
            pending_auth: None,
            ever_connected: false,
            reconnect: None,
            keep_all,
            commands,
            view,
            find: None,
            tab,
            files: Some(files),
            monitor,
            exec_command: None,
            pane_badge: None,
            ai: AiPane::new(include_ctx),
            cwd_probe: None,
            pending_drop: None,
            staged_upload: None,
            transfer_card_dismissed_id: 0,
            transfer_task: None,
            _view_sel,
            _view_input,
            _view_menu,
            _events,
        });
        self.register_new_tab(id, None, None);
        self.show(Some(id), window, cx);
    }

    fn connect_non_ssh(&mut self, host: Host, window: &mut Window, cx: &mut Context<Self>) {
        let _ = self.take_reusable_dead_tab(&host, cx);
        let is_serial = host.protocol == Protocol::Serial;
        let id = self.next_id;
        self.next_id += 1;
        let (commands, commands_rx) = tokio::sync::mpsc::unbounded_channel();
        let (events, events_rx) = ui_mpsc::unbounded();
        let size = TermSize { cols: 80, rows: 24 };
        let shared = Arc::new(Shared::new(size, commands.clone(), events.clone()));
        let view = cx.new(|cx| TerminalView::new(shared.clone(), commands.clone(), cx));
        let (_view_sel, _view_input, _view_menu) = self.subscribe_terminal_view(id, &view, window, cx);
        let proxy_cfg = (!is_serial)
            .then(|| host.proxy_id.and_then(|pid| self.hosts.proxy(pid).cloned()))
            .flatten();
        let connect_host = host.clone();
        let screen = view.downgrade();
        let redraw = shared.clone();
        let _events = cx.spawn_in(window, async move |this, cx| {
            if is_serial {
                let cfg = connect_host.serial.clone().unwrap_or_default();
                crate::serial::connect(connect_host.addr.clone(), cfg, shared, commands_rx, events);
            } else {
                let proxy = match cx
                    .background_executor()
                    .spawn(async move { resolve_proxy_target(proxy_cfg) })
                    .await
                {
                    Ok(proxy) => proxy,
                    Err(why) => {
                        let _ = this.update_in(cx, |this, window, cx| {
                            this.on_event(id, Event::Failed(why), window, cx);
                        });
                        return;
                    }
                };
                crate::telnet::connect(
                    crate::telnet::TelnetTarget {
                        addr: connect_host.addr.clone(),
                        port: connect_host.port,
                        proxy,
                    },
                    shared,
                    commands_rx,
                    events,
                );
            }
            Self::pump_session_events(id, screen, redraw, events_rx, this, cx).await;
        });

        let include_ctx = self.settings.ai.include_context;
        self.sessions.push(Session {
            id,
            kind: SessionKind::Ssh(host),
            status: Status::Connecting,
            link: None,
            pending_key: None,
            pending_auth: None,
            ever_connected: false,
            reconnect: None,
            keep_all: Vec::new(),
            commands,
            view,
            find: None,
            tab: Tab::Terminal,
            files: None,
            monitor: None,
            exec_command: None,
            pane_badge: None,
            ai: AiPane::new(include_ctx),
            cwd_probe: None,
            pending_drop: None,
            staged_upload: None,
            transfer_card_dismissed_id: 0,
            transfer_task: None,
            _view_sel,
            _view_input,
            _view_menu,
            _events,
        });
        self.register_new_tab(id, None, None);
        self.show(Some(id), window, cx);
    }

    fn reconnect_non_ssh_in_place(
        &mut self,
        id: usize,
        host: Host,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(session) = self.session(id) else {
            return;
        };
        let is_serial = host.protocol == Protocol::Serial;
        let view = session.view.clone();
        let shared = view.read(cx).shared_handle().clone();
        if session.ever_connected {
            shared.append_notice_line(i18n::tr("正在重新连接…", "Reconnecting…"));
        }
        let (commands, commands_rx) = tokio::sync::mpsc::unbounded_channel();
        let (events, events_rx) = ui_mpsc::unbounded();
        shared.rebind(commands.clone(), events.clone());
        view.update(cx, |v, _| v.rebind_commands(commands.clone()));
        let proxy_cfg = (!is_serial)
            .then(|| host.proxy_id.and_then(|pid| self.hosts.proxy(pid).cloned()))
            .flatten();
        let connect_host = host.clone();
        let screen = view.downgrade();
        let redraw = shared.clone();
        let _events = cx.spawn_in(window, async move |this, cx| {
            if is_serial {
                let cfg = connect_host.serial.clone().unwrap_or_default();
                crate::serial::connect(connect_host.addr.clone(), cfg, shared, commands_rx, events);
            } else {
                let proxy = match cx
                    .background_executor()
                    .spawn(async move { resolve_proxy_target(proxy_cfg) })
                    .await
                {
                    Ok(proxy) => proxy,
                    Err(why) => {
                        let _ = this.update_in(cx, |this, window, cx| {
                            this.on_event(id, Event::Failed(why), window, cx);
                        });
                        return;
                    }
                };
                crate::telnet::connect(
                    crate::telnet::TelnetTarget {
                        addr: connect_host.addr.clone(),
                        port: connect_host.port,
                        proxy,
                    },
                    shared,
                    commands_rx,
                    events,
                );
            }
            Self::pump_session_events(id, screen, redraw, events_rx, this, cx).await;
        });
        if let Some(s) = self.session_mut(id) {
            s.kind = SessionKind::Ssh(host);
            s.status = Status::Connecting;
            s.link = None;
            s.commands = commands;
            s._events = _events;
        }
        self.show(Some(id), window, cx);
    }

    pub(super) fn connect_ssh_plan(
        &mut self,
        host: Host,
        plan: SshPlan,
        keep_all: Vec<(Slot, String)>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let before = self.take_reusable_dead_tab(&host, cx);
        let is_sftp = host.protocol == Protocol::Sftp;
        let (files, tab) = before.unwrap_or_else(|| {
            let name = host.name.clone().into();
            let server = (host.addr.clone(), host.port, host.user.clone(), host.proxy_id);
            let left = self.leftovers.entry(server).or_default().clone();
            let initial = if is_sftp { Tab::Files } else { Tab::Terminal };
            (cx.new(|cx| Files::new(name, left, window, cx)), initial)
        });
        let tab = if is_sftp { Tab::Files } else { tab };
        self.sync_files_prefs(&files, &host, cx);
        files.update(cx, |files, _| files.title = host.name.clone().into());
        self.register_files_wishes(&files, window, cx);
        let monitor = (host.protocol == Protocol::Ssh).then(|| self.spawn_monitor(window, cx));
        let id = self.next_id;
        self.next_id += 1;

        let (commands, commands_rx) = tokio::sync::mpsc::unbounded_channel();
        let (events, events_rx) = ui_mpsc::unbounded();
        let size = TermSize { cols: 80, rows: 24 };
        let shared = Arc::new(Shared::new(size, commands.clone(), events.clone()));
        let view = cx.new(|cx| TerminalView::new(shared.clone(), commands.clone(), cx));
        let (_view_sel, _view_input, _view_menu) = self.subscribe_terminal_view(id, &view, window, cx);
        let known = self.known.clone();
        let screen = view.downgrade();
        let redraw = shared.clone();
        let _events = cx.spawn_in(window, async move |this, cx| {
            if is_sftp {
                ssh::connect_sftp_plan(plan, known, commands_rx, events);
            } else {
                ssh::connect_plan(plan, known, shared, commands_rx, events);
            }
            Self::pump_session_events(id, screen, redraw, events_rx, this, cx).await;
        });

        let include_ctx = self.settings.ai.include_context;
        self.sessions.push(Session {
            id,
            kind: SessionKind::Ssh(host),
            status: Status::Connecting,
            link: None,
            pending_key: None,
            pending_auth: None,
            ever_connected: false,
            reconnect: None,
            keep_all,
            commands,
            view,
            find: None,
            tab,
            files: Some(files),
            monitor,
            exec_command: None,
            pane_badge: None,
            ai: AiPane::new(include_ctx),
            cwd_probe: None,
            pending_drop: None,
            staged_upload: None,
            transfer_card_dismissed_id: 0,
            transfer_task: None,
            _view_sel,
            _view_input,
            _view_menu,
            _events,
        });
        self.register_new_tab(id, None, None);
        self.show(Some(id), window, cx);
    }

    pub(super) fn connect_ssh_plan_in_place(
        &mut self,
        id: usize,
        host: Host,
        plan: SshPlan,
        keep_all: Vec<(Slot, String)>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some((view, ever_connected, files_id, monitor_id, exec_command)) =
            self.session(id).map(|s| {
                (
                    s.view.clone(),
                    s.ever_connected,
                    s.files.as_ref().map(|f| f.entity_id()),
                    s.monitor.as_ref().map(|m| m.entity_id()),
                    s.exec_command.clone(),
                )
            })
        else {
            return;
        };
        // 若原地重连的窗格与其他兄弟窗格共享 Files/Monitor，先拆出独立实例，
        // 避免新独立连接覆盖兄弟窗格正在使用的 SFTP 与监控通道。
        let shared_files = files_id.is_some_and(|fid| {
            self.sessions
                .iter()
                .any(|s| s.id != id && s.files.as_ref().is_some_and(|f| f.entity_id() == fid))
        });
        let shared_monitor = monitor_id.is_some_and(|mid| {
            self.sessions
                .iter()
                .any(|s| s.id != id && s.monitor.as_ref().is_some_and(|m| m.entity_id() == mid))
        });
        let detached_files = shared_files.then(|| {
            let name = host.name.clone().into();
            let server = (host.addr.clone(), host.port, host.user.clone(), host.proxy_id);
            let left = self.leftovers.entry(server).or_default().clone();
            let f = cx.new(|cx| Files::new(name, left, window, cx));
            self.sync_files_prefs(&f, &host, cx);
            self.register_files_wishes(&f, window, cx);
            f
        });
        let detached_monitor = shared_monitor.then(|| self.spawn_monitor(window, cx));
        let is_sftp = host.protocol == Protocol::Sftp;
        let shared = view.read(cx).shared_handle().clone();
        if ever_connected {
            shared.append_notice_line(i18n::tr("正在重新连接…", "Reconnecting…"));
        }
        let (commands, commands_rx) = tokio::sync::mpsc::unbounded_channel();
        let (events, events_rx) = ui_mpsc::unbounded();
        shared.rebind(commands.clone(), events.clone());
        view.update(cx, |v, _| v.rebind_commands(commands.clone()));
        let known = self.known.clone();
        let screen = view.downgrade();
        let redraw = shared.clone();
        let _events = cx.spawn_in(window, async move |this, cx| {
            if is_sftp {
                ssh::connect_sftp_plan(plan, known, commands_rx, events);
            } else if let Some(cmd) = exec_command {
                ssh::connect_exec_plan(plan, known, cmd, shared, commands_rx, events);
            } else {
                ssh::connect_plan(plan, known, shared, commands_rx, events);
            }
            Self::pump_session_events(id, screen, redraw, events_rx, this, cx).await;
        });
        if let Some(s) = self.session_mut(id) {
            if let Some(f) = detached_files {
                s.files = Some(f);
            }
            if let Some(m) = detached_monitor {
                s.monitor = Some(m);
            }
            s.kind = SessionKind::Ssh(host);
            s.status = Status::Connecting;
            s.link = None;
            s.pending_key = None;
            s.pending_auth = None;
            s.keep_all = keep_all;
            s.commands = commands;
            s._events = _events;
        }
        self.show(Some(id), window, cx);
    }

    fn subscribe_terminal_view(
        &mut self,
        id: usize,
        view: &Entity<TerminalView>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> (Subscription, Subscription, Subscription) {
        let sel = cx.subscribe(view, move |this, _, _: &crate::term_view::SelectionChanged, cx| {
            if this.session(id).is_some_and(|s| s.ai.open && s.ai.include_context) {
                cx.notify();
            }
        });
        let input = cx.subscribe_in(view, window, move |this, _, input: &crate::term_view::UserInput, window, cx| {
            this.on_terminal_user_input(id, input, window, cx);
        });
        let menu = cx.subscribe_in(
            view,
            window,
            move |this, _, req: &crate::term_view::ContextMenuRequested, window, cx| {
                this.focus_pane(id, window, cx);
                this.open_menu(
                    Owner::Terminal {
                        session: id,
                        url: req.url.clone(),
                    },
                    At::Pointer(req.position),
                    window,
                    cx,
                );
            },
        );
        (sel, input, menu)
    }

    fn sync_files_prefs(&self, files: &Entity<Files>, host: &Host, cx: &mut App) {
        let local = self.settings.local_bookmarks.clone();
        let remote = self
            .hosts
            .get(host.id)
            .unwrap_or(host)
            .ssh_opts()
            .bookmarks;
        let show_hidden = self.settings.sftp_show_hidden;
        let follow = self.settings.sftp_follow_terminal;
        let has_terminal = host.protocol == Protocol::Ssh;
        let host_id = self.hosts.get(host.id).map(|_| host.id);
        files.update(cx, |f, cx| {
            f.host_id = host_id;
            f.has_terminal = has_terminal;
            f.set_show_hidden(show_hidden, cx);
            f.set_follow_terminal(follow, cx);
            f.set_bookmarks(local, remote, cx);
        });
    }

    /// 多个分屏窗格共享同一份 `Files` 时，仅允许焦点窗格驱动目录自动跟随，防止兄弟窗格抢刷列表。
    pub(super) fn should_follow_terminal_cwd(&self, sid: usize) -> bool {
        if !self.settings.sftp_follow_terminal {
            return false;
        }
        if self.active == Some(sid) {
            return true;
        }
        let Some(fid) = self
            .session(sid)
            .and_then(|s| s.files.as_ref().map(|f| f.entity_id()))
        else {
            return false;
        };
        !self
            .sessions
            .iter()
            .any(|s| s.id != sid && s.files.as_ref().is_some_and(|f| f.entity_id() == fid))
    }

    pub(super) fn on_terminal_osc_cwd(
        &mut self,
        id: usize,
        cwd: String,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if !self.should_follow_terminal_cwd(id) {
            return;
        }
        let Some((files, alt_screen)) = self.session(id).map(|s| {
            let alt = s
                .view
                .read(cx)
                .shared_handle()
                .term
                .lock()
                .mode()
                .contains(alacritty_terminal::term::TermMode::ALT_SCREEN);
            (s.files.clone(), alt)
        }) else {
            return;
        };
        let Some(files) = files else {
            return;
        };
        if alt_screen {
            return;
        }
        let to = crate::files::Place::Remote(cwd.as_str().into());
        files.update(cx, |f, cx| f.follow_remote_dir(to, window, cx));
    }

    async fn pump_session_events(
        id: usize,
        screen: gpui::WeakEntity<TerminalView>,
        redraw: Arc<Shared>,
        mut events_rx: ui_mpsc::UnboundedReceiver<Event>,
        this: gpui::WeakEntity<Self>,
        cx: &mut gpui::AsyncWindowContext,
    ) {
        while let Some(event) = events_rx.next().await {
            if matches!(event, Event::Wakeup) {
                redraw.woken();
                if let Some(clip) = redraw.take_osc52()
                    && crate::term::osc52_enabled()
                {
                    let _ = cx.update(|_, cx| {
                        cx.write_to_clipboard(gpui::ClipboardItem::new_string(clip));
                    });
                }
                if let Some(cwd) = redraw.take_osc_cwd() {
                    let _ = this.update_in(cx, |this, window, cx| {
                        this.on_terminal_osc_cwd(id, cwd, window, cx);
                    });
                }
                if let Some((trigger, wire)) = redraw.take_pending_transfer() {
                    let _ = this.update_in(cx, |this, window, cx| {
                        this.start_inline_transfer(id, trigger, wire, window, cx);
                    });
                }
                if screen.update(cx, |_, cx| cx.notify()).is_err() {
                    break;
                }
                cx.background_executor().timer(Duration::from_millis(8)).await;
                continue;
            }
            let alive = this.update_in(cx, |this, window, cx| {
                this.on_event(id, event, window, cx);
            });
            if alive.is_err() {
                break;
            }
        }
    }

    fn on_event(&mut self, id: usize, event: Event, window: &mut Window, cx: &mut Context<Self>) {
        let front = self.active == Some(id) && !self.has_modal();
        match event {
            Event::PromptAuth(pending) => {
                self.open_session_auth_modal(id, pending, window, cx);
                return;
            }
            Event::ConfirmKey(pending) => {
                if let Some(session) = self.session_mut(id) {
                    session.pending_key = Some(pending);
                }
            }
            Event::LocalStarted(shell) => {
                if let Some(session) = self.session_mut(id) {
                    session.status = Status::Connected;
                    session.ever_connected = true;
                    if let SessionKind::Local { shell: slot } = &mut session.kind {
                        *slot = shell;
                    }
                }
                if self.settings.term_auto_log {
                    self.start_session_logging(id, true, window, cx);
                }
                if front {
                    self.show(Some(id), window, cx);
                }
            }
            Event::StreamConnected => {
                let host_id = if let Some(session) = self.session_mut(id) {
                    let was_reconnected = session.ever_connected;
                    session.status = Status::Connected;
                    session.ever_connected = true;
                    session.reconnect = None;
                    if was_reconnected {
                        session
                            .view
                            .read(cx)
                            .shared_handle()
                            .append_notice_line(i18n::tr("已重新连接", "Reconnected"));
                    }
                    session.host().map(|h| h.id)
                } else {
                    None
                };
                if let Some(hid) = host_id
                    && self.broken.is_none()
                {
                    let now = SystemTime::now().duration_since(UNIX_EPOCH);
                    let _ = self.hosts.touch(hid, now.map_or(0, |now| now.as_secs()));
                }
                if self.settings.term_auto_log {
                    self.start_session_logging(id, true, window, cx);
                }
                if front {
                    self.show(Some(id), window, cx);
                }
            }
            Event::Connected(link) => {
                let (tab, files, monitor, ssh_host, keep_secret) = {
                    let Some(session) = self.session_mut(id) else {
                        return;
                    };
                    let was_reconnected = session.ever_connected;
                    session.status = Status::Connected;
                    session.ever_connected = true;
                    session.reconnect = None;
                    session.cwd_probe = None;
                    session.link = Some(link.clone());
                    if was_reconnected && session.tab == Tab::Terminal {
                        session
                            .view
                            .read(cx)
                            .shared_handle()
                            .append_notice_line(i18n::tr("已重新连接", "Reconnected"));
                    }
                    (
                        session.tab,
                        session.files.clone(),
                        session.monitor.clone(),
                        session.host().cloned(),
                        std::mem::take(&mut session.keep_all),
                    )
                };
                for (slot, secret) in keep_secret {
                    self.keep(slot, secret, window, cx);
                }
                if let Some(ref host) = ssh_host
                    && self.broken.is_none()
                {
                    let now = SystemTime::now().duration_since(UNIX_EPOCH);
                    let _ = self.hosts.touch(host.id, now.map_or(0, |now| now.as_secs()));
                }
                if let Some(monitor) = monitor {
                    monitor.update(cx, |monitor, cx| {
                        monitor.connected(link.clone());
                        if tab == Tab::Monitor && front {
                            monitor.shown(window, cx);
                        }
                    });
                }
                if let Some(files) = files {
                    files.update(cx, |files, cx| {
                        files.connected(link, cx);
                        if tab == Tab::Files {
                            files.shown(window, cx);
                        }
                    });
                }
                if self.settings.term_auto_log
                    && self.session(id).is_some_and(|s| s.supports_terminal())
                {
                    self.start_session_logging(id, true, window, cx);
                }
                if front {
                    self.show(Some(id), window, cx);
                }
            }
            Event::ReuseChannelDenied => {
                // 服务端拒绝复用第二条通道（如 MaxSessions 1），自动拆出独立 Files/Monitor 并建立独立 SSH 连接。
                let Some((host, files_id, monitor_id)) = self.session(id).and_then(|s| {
                    let h = s.host()?.clone();
                    Some((
                        h,
                        s.files.as_ref().map(|f| f.entity_id()),
                        s.monitor.as_ref().map(|m| m.entity_id()),
                    ))
                }) else {
                    return;
                };
                let shared_files = files_id.is_some_and(|fid| {
                    self.sessions
                        .iter()
                        .any(|s| s.id != id && s.files.as_ref().is_some_and(|f| f.entity_id() == fid))
                });
                let shared_monitor = monitor_id.is_some_and(|mid| {
                    self.sessions.iter().any(|s| {
                        s.id != id && s.monitor.as_ref().is_some_and(|m| m.entity_id() == mid)
                    })
                });
                let new_files = if shared_files {
                    let name = host.name.clone().into();
                    let server = (host.addr.clone(), host.port, host.user.clone(), host.proxy_id);
                    let left = self.leftovers.entry(server).or_default().clone();
                    let f = cx.new(|cx| Files::new(name, left, window, cx));
                    self.sync_files_prefs(&f, &host, cx);
                    self.register_files_wishes(&f, window, cx);
                    Some(f)
                } else {
                    None
                };
                let new_monitor = shared_monitor.then(|| self.spawn_monitor(window, cx));
                if let Some(s) = self.session_mut(id) {
                    if let Some(f) = new_files {
                        s.files = Some(f);
                    }
                    if let Some(m) = new_monitor {
                        s.monitor = Some(m);
                    }
                }
                self.reconnect_in_place(id, window, cx);
                return;
            }
            Event::Closed => {
                if let Some(session) = self.session_mut(id) {
                    session.status = Status::Closed;
                    session.pending_auth = None;
                    session.reconnect = None;
                    session.cwd_probe = None;
                }
                self.release_session_resources(id, cx);
            }
            Event::Failed(why) => {
                let ask = front && matches!(why, Failure::Passphrase { .. });
                let is_lost = matches!(why, Failure::Lost(_));
                let host = if let Some(session) = self.session_mut(id) {
                    let h = session.host().cloned();
                    session.pending_key = None;
                    session.pending_auth = None;
                    session.cwd_probe = None;
                    session.keep_all.clear();
                    session.status = Status::Failed(why);
                    h
                } else {
                    None
                };
                self.release_session_resources(id, cx);
                if is_lost {
                    self.schedule_auto_reconnect(id, window, cx);
                }
                if ask && let Some(host) = host {
                    self.ask_secret(host, window, cx);
                }
            }
            Event::Wakeup => {}
        }
        if self.prune_broadcast_targets(cx) {
            self.refresh_broadcast_placeholder(window, cx);
        }
        cx.notify();
    }

    pub(super) fn answer_key(&mut self, id: usize, trust: bool, cx: &mut Context<Self>) {
        if let Some(pending) = self.session_mut(id).and_then(|s| s.pending_key.take()) {
            let _ = pending.reply.send(trust);
        }
        cx.notify();
    }

    pub(super) fn warn(
        &self,
        what: impl Into<SharedString>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let note = Notification::new().message(what).with_type(NotificationType::Warning);
        window.push_notification(note, cx);
    }

    /// 存进系统钥匙串（登录成功后调用）。存不进去要说一声，不影响这次连接。
    pub(super) fn keep(&self, slot: Slot, secret: String, window: &mut Window, cx: &mut Context<Self>) {
        self.keep_with_notice(slot, secret, copy::get().keychain_failed, window, cx);
    }

    /// 存进系统钥匙串（仅保存表单或 RDP 保存时调用）。
    pub(super) fn keep_saved(
        &self,
        slot: Slot,
        secret: String,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.keep_with_notice(slot, secret, copy::get().keychain_save_failed, window, cx);
    }

    fn keep_with_notice(
        &self,
        slot: Slot,
        secret: String,
        prefix: &'static str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let writing = crate::secret::enqueue(move || slot.write(&secret));
        cx.spawn_in(window, async move |this, cx| {
            if let Ok(Err(err)) = writing.await {
                let _ = this.update_in(cx, |this, window, cx| {
                    this.warn(format!("{prefix}\n{err}"), window, cx)
                });
            }
        })
        .detach();
    }

    /// 从钥匙串里删掉。还有别的主机用着同一个就留着。
    pub(super) fn forget(&self, slot: Slot, window: &mut Window, cx: &mut Context<Self>) {
        if self.hosts.hosts().iter().any(|host| host.remember && Slot::of(host) == slot) {
            return;
        }
        let deleting = crate::secret::enqueue(move || slot.delete());
        cx.spawn_in(window, async move |this, cx| {
            if let Ok(Err(err)) = deleting.await {
                let _ = this.update_in(cx, |this, window, cx| {
                    this.warn(
                        match i18n::live() {
                            Lang::ZhCn => format!("旧密码没能从钥匙串里删掉：{err}"),
                            Lang::En => format!("Failed to remove old password from OS keychain: {err}"),
                        },
                        window,
                        cx,
                    )
                });
            }
        })
        .detach();
    }

    /// 删除 TOTP 动态口令密钥槽位（确认没有其他启用 TOTP 的主机共享同一槽位）。
    pub(super) fn forget_totp(&self, slot: Slot, window: &mut Window, cx: &mut Context<Self>) {
        if self
            .hosts
            .hosts()
            .iter()
            .any(|host| host.ssh_opts().has_totp && Slot::of_totp(host) == slot)
        {
            return;
        }
        let deleting = crate::secret::enqueue(move || slot.delete());
        cx.spawn_in(window, async move |this, cx| {
            if let Ok(Err(err)) = deleting.await {
                let _ = this.update_in(cx, |this, window, cx| {
                    this.warn(
                        match i18n::live() {
                            Lang::ZhCn => format!("旧 TOTP 密钥没能从钥匙串里删掉：{err}"),
                            Lang::En => format!("Failed to remove old TOTP secret from OS keychain: {err}"),
                        },
                        window,
                        cx,
                    )
                });
            }
        })
        .detach();
    }
}

#[cfg(test)]
mod tests {
    use super::from_home;

    #[test]
    fn tilde_means_the_home_folder() {
        let home = std::env::home_dir().unwrap();
        assert_eq!(from_home("~/keys/web"), home.join("keys/web"));
        for path in ["/keys/~/web", "~other/web", "C:\\keys\\web"] {
            assert_eq!(from_home(path).to_str(), Some(path));
        }
    }
}
