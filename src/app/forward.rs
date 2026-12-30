//! 端口转发管理弹窗与后台生命周期（本地 -L、远程 -R、动态 SOCKS5 -D）。
//! 转发规则存进 HostStore，运行时状态独立挂在 AppView::forwards 上，关掉弹窗后继续在后台运行。

use super::{
    connect::{AuthModalState, PlanPrepError, explain, login, prepare_ssh_plan},
    dialogs::{field, problem, title},
    form::Choice,
    *,
};
use crate::{
    copy,
    forward::{self, ForwardEvent, TunnelHandle},
    i18n::{self, Lang},
    secret::Slot,
    ssh::{self, Link, Login, PendingKey},
    store::{
        Auth, ForwardKind, ForwardRule, Host, Protocol, is_valid_host_addr, normalize_addr,
    },
    theme::{self, Palette},
};
use gpui::{AnyElement, ClipboardItem, Div, FontWeight, KeyDownEvent};
use gpui_component::{
    Sizable as _, WindowExt as _,
    checkbox::Checkbox,
    notification::{Notification, NotificationType},
    select::{Select, SelectEvent},
    spinner::Spinner,
    tooltip::Tooltip,
};

pub(super) enum ForwardState {
    /// 正在后台连 SSH（未连接的主机，或等待同主机的首条后台连接完成）。
    Starting {
        host_id: u64,
        pending_key: Option<PendingKey>,
        pending_auth: Option<AuthModalState>,
        server: String,
        _task: Option<Task<()>>,
    },
    /// 已交给转发引擎运行（started=false 表示正在绑定端口或等待服务器确认 -R）。
    Running {
        started: bool,
        handle: TunnelHandle,
        link: Arc<Link>,
        _events: Task<()>,
    },
    /// 启动或运行中出错。
    Failed(SharedString),
}

impl ForwardState {
    pub fn is_active(&self) -> bool {
        matches!(self, Self::Starting { .. } | Self::Running { .. })
    }
}

pub(super) struct ForwardForm {
    pub old: Option<ForwardRule>,
    pub kind: ForwardKind,
    pub name: Entity<InputState>,
    pub host: Choice,
    pub host_ids: Vec<u64>,
    pub bind_addr: Entity<InputState>,
    pub bind_port: Entity<InputState>,
    pub target_addr: Entity<InputState>,
    pub target_port: Entity<InputState>,
    pub allow_lan: bool,
    pub error: Option<SharedString>,
    _events: Vec<Subscription>,
}

impl ForwardForm {
    fn selected_host_id(&self, cx: &App) -> Option<u64> {
        let row = self.host.read(cx).selected_index(cx)?.row;
        self.host_ids.get(row).copied()
    }

    fn inputs(&self) -> Vec<Entity<InputState>> {
        if self.kind == ForwardKind::Dynamic {
            vec![self.name.clone(), self.bind_addr.clone(), self.bind_port.clone()]
        } else {
            vec![
                self.name.clone(),
                self.bind_addr.clone(),
                self.bind_port.clone(),
                self.target_addr.clone(),
                self.target_port.clone(),
            ]
        }
    }
}

pub(super) struct ForwardSecret {
    pub rule_id: u64,
    pub host: Host,
    pub secret: Entity<InputState>,
    pub remember: bool,
    pub error: Option<SharedString>,
    _enter: Subscription,
}

pub(super) enum ForwardModal {
    Edit(ForwardForm),
    Secret(ForwardSecret),
    Delete(ForwardRule),
}

pub(super) struct ForwardManager {
    /// 从某个会话页打开时记下它，点“新建规则”默认选中这台主机。
    pub default_host_id: Option<u64>,
    pub modal: Option<ForwardModal>,
}

fn kind_colors(p: &Palette, kind: ForwardKind) -> (u32, u32) {
    match kind {
        ForwardKind::Local => p.tint_blue,
        ForwardKind::Remote => p.tint_orange,
        ForwardKind::Dynamic => p.tint_purple,
    }
}

fn kind_desc(kind: ForwardKind) -> &'static str {
    match kind {
        ForwardKind::Local => i18n::tr(
            "把服务器（或服务器内网）上的端口映射到本机，比如用本机客户端连远程数据库。",
            "Map a remote server (or internal network) port to your machine, e.g. to reach a remote database locally.",
        ),
        ForwardKind::Remote => i18n::tr(
            "把本机（或本机能访问的）服务暴露到服务器端口，适合本地 Webhook 回调调试。",
            "Expose a local service on a server port, ideal for testing webhooks or local callbacks.",
        ),
        ForwardKind::Dynamic => i18n::tr(
            "在本机开启一个 SOCKS5 代理端口，所有流量通过这台 SSH 服务器转发出去。",
            "Open a local SOCKS5 proxy port and route all traffic through this SSH server.",
        ),
    }
}

fn is_wildcard_addr(addr: &str) -> bool {
    matches!(normalize_addr(addr).as_str(), "0.0.0.0" | "::" | "*")
}

fn format_route(rule: &ForwardRule, host_name: &str) -> (String, String) {
    let bind = if rule.bind_addr.is_empty() { "127.0.0.1" } else { rule.bind_addr.as_str() };
    let target = if rule.target_addr.is_empty() { "127.0.0.1" } else { rule.target_addr.as_str() };
    match rule.kind {
        ForwardKind::Local => (
            format!("{bind}:{}", rule.bind_port),
            format!("{target}:{}", rule.target_port),
        ),
        ForwardKind::Remote => match i18n::live() {
            Lang::ZhCn => (
                format!("服务器 {bind}:{}", rule.bind_port),
                format!("本机 {target}:{}", rule.target_port),
            ),
            Lang::En => (
                format!("Server {bind}:{}", rule.bind_port),
                format!("Local {target}:{}", rule.target_port),
            ),
        },
        ForwardKind::Dynamic => (
            format!("SOCKS5 {bind}:{}", rule.bind_port),
            match i18n::live() {
                Lang::ZhCn => format!("经 {host_name} 动态转发"),
                Lang::En => format!("Dynamic via {host_name}"),
            },
        ),
    }
}

/// 只有在用户输入了合法端口和地址（或空端口时仅占位预览，不接受填错的端口）时才生成等效 ssh 命令。
fn preview_rule_from_form(form: &ForwardForm, cx: &App) -> Option<(u64, ForwardRule)> {
    let host_id = form.selected_host_id(cx)?;
    let read = |input: &Entity<InputState>| input.read(cx).value().trim().to_string();
    let bind_raw = read(&form.bind_addr);
    if !bind_raw.is_empty() && !is_valid_host_addr(&bind_raw) {
        return None;
    }
    let bind_addr = if bind_raw.is_empty() { "127.0.0.1".into() } else { normalize_addr(&bind_raw) };
    let bp_raw = read(&form.bind_port);
    let bind_port = bp_raw.parse::<u16>().ok().filter(|p| *p > 0)?;

    let (target_addr, target_port) = if form.kind == ForwardKind::Dynamic {
        (String::new(), 0)
    } else {
        let ta_raw = read(&form.target_addr);
        if !is_valid_host_addr(&ta_raw) {
            return None;
        }
        let tp_raw = read(&form.target_port);
        let tp = tp_raw.parse::<u16>().ok().filter(|p| *p > 0)?;
        (normalize_addr(&ta_raw), tp)
    };
    Some((
        host_id,
        ForwardRule {
            id: form.old.as_ref().map_or(0, |r| r.id),
            name: read(&form.name),
            host_id,
            kind: form.kind,
            bind_addr,
            bind_port,
            target_addr,
            target_port,
        },
    ))
}

impl AppView {
    pub(super) fn active_forwards_count(&self) -> usize {
        self.forwards.values().filter(|s| s.is_active()).count()
    }

    pub(super) fn active_forward_rules(&self) -> Vec<ForwardRule> {
        self.hosts
            .forwards()
            .iter()
            .filter(|rule| self.forwards.get(&rule.id).is_some_and(ForwardState::is_active))
            .cloned()
            .collect()
    }

    pub(super) fn active_forwards_for_host(&self, host_id: u64) -> usize {
        self.hosts
            .forwards()
            .iter()
            .filter(|r| {
                r.host_id == host_id
                    && self.forwards.get(&r.id).is_some_and(ForwardState::is_active)
            })
            .count()
    }

    pub(super) fn stop_forward(&mut self, rule_id: u64, cx: &mut Context<Self>) {
        // 如果这是一条正在挂起等其它首条连接的规则，从等待队列摘掉。
        for waiters in self.forward_waiters.values_mut() {
            waiters.retain(|id| *id != rule_id);
        }
        self.forward_waiters.retain(|_, v| !v.is_empty());

        let stopped_leader_host = match self.forwards.remove(&rule_id) {
            Some(ForwardState::Starting { host_id, _task: Some(_), .. }) => Some(host_id),
            Some(_) => {
                cx.notify();
                return;
            }
            None => return,
        };
        if let Some(host_id) = stopped_leader_host
            && let Some(waiters) = self.forward_waiters.remove(&host_id)
        {
            for wid in waiters {
                if matches!(self.forwards.get(&wid), Some(ForwardState::Starting { .. })) {
                    self.forwards.remove(&wid);
                }
            }
        }
        cx.notify();
    }

    pub(super) fn stop_forwards_for_host(&mut self, host_id: u64, cx: &mut Context<Self>) {
        self.forward_waiters.remove(&host_id);
        let ids: Vec<u64> = self
            .hosts
            .forwards()
            .iter()
            .filter(|r| r.host_id == host_id)
            .map(|r| r.id)
            .collect();
        let mut changed = false;
        for id in ids {
            changed |= self.forwards.remove(&id).is_some();
        }
        if changed {
            cx.notify();
        }
    }

    pub(super) fn stop_all_forwards(&mut self, cx: &mut Context<Self>) {
        self.forward_waiters.clear();
        if !self.forwards.is_empty() {
            self.forwards.clear();
            cx.notify();
        }
    }

    pub(super) fn open_forwards(
        &mut self,
        default_host_id: Option<u64>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.menu = None;
        self.dialog = Some(Dialog::Forwards(ForwardManager { default_host_id, modal: None }));
        window.focus(&self.dialog_focus, cx);
        cx.notify();
    }

    fn edit_forward_manager(&mut self, cx: &mut Context<Self>, edit: impl FnOnce(&mut ForwardManager)) {
        if let Some(Dialog::Forwards(mgr)) = &mut self.dialog {
            edit(mgr);
            cx.notify();
        }
    }

    pub(super) fn close_forward_modal(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        // 如果关闭的是密码输入子弹窗，顺带把排队等这台主机连接的规则状态清掉。
        if let Some(Dialog::Forwards(ForwardManager {
            modal: Some(ForwardModal::Secret(ask)),
            ..
        })) = &self.dialog
        {
            let host_id = ask.host.id;
            if let Some(waiters) = self.forward_waiters.remove(&host_id) {
                for wid in waiters {
                    self.forwards.remove(&wid);
                }
            }
        }
        self.edit_forward_manager(cx, |mgr| mgr.modal = None);
        window.focus(&self.dialog_focus, cx);
    }

    fn ssh_host_options(&self) -> (Vec<SharedString>, Vec<u64>) {
        let mut labels = Vec::new();
        let mut ids = Vec::new();
        for host in self.hosts.hosts().iter().filter(|h| h.protocol == Protocol::Ssh) {
            let via = host
                .proxy_id
                .and_then(|pid| self.hosts.proxy(pid))
                .map(|p| match i18n::live() {
                    Lang::ZhCn => format!(" · 经 {}", p.name),
                    Lang::En => format!(" · via {}", p.name),
                })
                .unwrap_or_default();
            let label = match i18n::live() {
                Lang::ZhCn => {
                    format!("{}（{}@{}:{}{}）", host.name, host.user, host.addr, host.port, via)
                }
                Lang::En => {
                    format!("{} ({}@{}:{}{})", host.name, host.user, host.addr, host.port, via)
                }
            };
            labels.push(label.into());
            ids.push(host.id);
        }
        (labels, ids)
    }

    pub(super) fn open_forward_form(
        &mut self,
        old: Option<ForwardRule>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let (labels, host_ids) = self.ssh_host_options();
        if host_ids.is_empty() {
            self.warn(
                i18n::tr(
                    "请先新建一台 SSH 主机，再配置端口转发。",
                    "Add an SSH host first before creating a port forward.",
                ),
                window,
                cx,
            );
            return;
        }
        let preferred_host = old
            .as_ref()
            .map(|r| r.host_id)
            .or_else(|| match &self.dialog {
                Some(Dialog::Forwards(mgr)) => mgr.default_host_id,
                _ => None,
            });
        let selected_idx = preferred_host
            .and_then(|hid| host_ids.iter().position(|id| *id == hid))
            .unwrap_or(0);
        let kind = old.as_ref().map_or(ForwardKind::Local, |r| r.kind);
        let bind_addr_val = old
            .as_ref()
            .map_or("127.0.0.1", |r| r.bind_addr.as_str());
        let bind_port_val = old
            .as_ref()
            .map(|r| r.bind_port.to_string())
            .unwrap_or_default();
        let target_addr_val = old
            .as_ref()
            .filter(|r| r.kind != ForwardKind::Dynamic)
            .map_or("127.0.0.1", |r| r.target_addr.as_str());
        let target_port_val = old
            .as_ref()
            .filter(|r| r.kind != ForwardKind::Dynamic && r.target_port > 0)
            .map(|r| r.target_port.to_string())
            .unwrap_or_default();
        let allow_lan = is_wildcard_addr(bind_addr_val);

        let name = Self::input(
            i18n::tr("比如：生产 MySQL（留空自动命名）", "e.g. Prod MySQL (auto-named if blank)"),
            old.as_ref().map_or("", |r| r.name.as_str()),
            false,
            window,
            cx,
        );
        let host = Self::choice(labels, selected_idx, window, cx);
        let bind_addr = Self::input("127.0.0.1", bind_addr_val, false, window, cx);
        let bind_port = Self::input(i18n::tr("例如 13306", "e.g. 13306"), &bind_port_val, false, window, cx);
        let target_addr = Self::input("127.0.0.1", target_addr_val, false, window, cx);
        let target_port = Self::input(i18n::tr("例如 3306", "e.g. 3306"), &target_port_val, false, window, cx);

        let mut _events = Vec::new();
        for input in [&name, &bind_addr, &bind_port, &target_addr, &target_port] {
            _events.push(cx.subscribe_in(input, window, |this, _, event: &InputEvent, window, cx| {
                match event {
                    InputEvent::PressEnter { .. } => this.submit_forward_form(true, window, cx),
                    InputEvent::Change => {
                        this.sync_forward_lan_checkbox(cx);
                        cx.notify();
                    }
                    _ => {}
                }
            }));
        }
        _events.push(cx.subscribe(&host, |_, _, _: &SelectEvent<_>, cx| cx.notify()));

        name.update(cx, |input, cx| input.focus(window, cx));
        self.edit_forward_manager(cx, |mgr| {
            mgr.modal = Some(ForwardModal::Edit(ForwardForm {
                old,
                kind,
                name,
                host,
                host_ids,
                bind_addr,
                bind_port,
                target_addr,
                target_port,
                allow_lan,
                error: None,
                _events,
            }));
        });
    }

    fn sync_forward_lan_checkbox(&mut self, cx: &mut Context<Self>) {
        let addr = match &self.dialog {
            Some(Dialog::Forwards(ForwardManager { modal: Some(ForwardModal::Edit(ff)), .. })) => {
                ff.bind_addr.read(cx).value().to_string()
            }
            _ => return,
        };
        let wild = is_wildcard_addr(&addr);
        self.edit_forward_manager(cx, |mgr| {
            if let Some(ForwardModal::Edit(ff)) = &mut mgr.modal {
                ff.allow_lan = wild;
            }
        });
    }

    fn set_forward_kind(&mut self, kind: ForwardKind, cx: &mut Context<Self>) {
        self.edit_forward_manager(cx, |mgr| {
            if let Some(ForwardModal::Edit(ff)) = &mut mgr.modal {
                ff.kind = kind;
                ff.error = None;
            }
        });
    }

    fn toggle_forward_lan(&mut self, on: bool, window: &mut Window, cx: &mut Context<Self>) {
        let bind_input = match &self.dialog {
            Some(Dialog::Forwards(ForwardManager { modal: Some(ForwardModal::Edit(ff)), .. })) => {
                ff.bind_addr.clone()
            }
            _ => return,
        };
        let next = if on { "0.0.0.0" } else { "127.0.0.1" };
        bind_input.update(cx, |input, cx| input.set_value(next, window, cx));
        self.edit_forward_manager(cx, |mgr| {
            if let Some(ForwardModal::Edit(ff)) = &mut mgr.modal {
                ff.allow_lan = on;
            }
        });
    }

    pub(super) fn submit_forward_form(
        &mut self,
        and_start: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let parsed = match &self.dialog {
            Some(Dialog::Forwards(ForwardManager { modal: Some(ForwardModal::Edit(ff)), .. })) => {
                let read = |input: &Entity<InputState>| input.read(cx).value().trim().to_string();
                let Some(host_id) = ff.selected_host_id(cx) else {
                    return;
                };
                let bind_raw = read(&ff.bind_addr);
                let bind_addr = if bind_raw.is_empty() {
                    "127.0.0.1".into()
                } else {
                    normalize_addr(&bind_raw)
                };
                let bind_port = read(&ff.bind_port).parse::<u16>().ok().filter(|p| *p > 0);
                let name = read(&ff.name);
                let kind = ff.kind;
                let id = ff.old.as_ref().map_or(0, |r| r.id);
                if !is_valid_host_addr(&bind_addr) {
                    Err(i18n::tr(
                        "监听地址格式不对（填 IP 如 127.0.0.1、0.0.0.0 或干净主机名）",
                        "Invalid bind address (use an IP like 127.0.0.1, 0.0.0.0, or a hostname)",
                    ))
                } else if let Some(bind_port) = bind_port {
                    match kind {
                        ForwardKind::Dynamic => {
                            let label = if name.is_empty() {
                                format!("SOCKS5 :{bind_port}")
                            } else {
                                name
                            };
                            Ok(ForwardRule {
                                id,
                                name: label,
                                host_id,
                                kind,
                                bind_addr,
                                bind_port,
                                target_addr: String::new(),
                                target_port: 0,
                            })
                        }
                        ForwardKind::Local | ForwardKind::Remote => {
                            let target_addr = normalize_addr(&read(&ff.target_addr));
                            let target_port =
                                read(&ff.target_port).parse::<u16>().ok().filter(|p| *p > 0);
                            if !is_valid_host_addr(&target_addr) {
                                Err(i18n::tr(
                                    "目标地址格式不对（填 IP 或干净域名，不要带端口号）",
                                    "Invalid target address (use an IP or hostname without a port)",
                                ))
                            } else if let Some(target_port) = target_port {
                                let label = if name.is_empty() {
                                    format!(":{bind_port} → :{target_port}")
                                } else {
                                    name
                                };
                                Ok(ForwardRule {
                                    id,
                                    name: label,
                                    host_id,
                                    kind,
                                    bind_addr,
                                    bind_port,
                                    target_addr,
                                    target_port,
                                })
                            } else {
                                Err(i18n::tr(
                                    "目标端口要填 1 到 65535 的数字",
                                    "Target port must be a number between 1 and 65535",
                                ))
                            }
                        }
                    }
                } else {
                    Err(i18n::tr(
                        "监听端口要填 1 到 65535 的数字",
                        "Listen port must be a number between 1 and 65535",
                    ))
                }
            }
            _ => return,
        };

        let rule = match parsed {
            Ok(rule) => rule,
            Err(why) => {
                self.edit_forward_manager(cx, |mgr| {
                    if let Some(ForwardModal::Edit(ff)) = &mut mgr.modal {
                        ff.error = Some(why.into());
                    }
                });
                return;
            }
        };

        if let Some(why) = &self.broken {
            let msg = match i18n::live() {
                Lang::ZhCn => format!("现在不能保存：{why}"),
                Lang::En => format!("Cannot save right now: {why}"),
            };
            self.edit_forward_manager(cx, |mgr| {
                if let Some(ForwardModal::Edit(ff)) = &mut mgr.modal {
                    ff.error = Some(msg.into());
                }
            });
            return;
        }

        let saved = match self.hosts.put_forward(rule) {
            Ok(saved) => saved,
            Err(err) => {
                let msg = match i18n::live() {
                    Lang::ZhCn => format!("没存下来：{err}"),
                    Lang::En => format!("Failed to save: {err}"),
                };
                self.edit_forward_manager(cx, |mgr| {
                    if let Some(ForwardModal::Edit(ff)) = &mut mgr.modal {
                        ff.error = Some(msg.into());
                    }
                });
                return;
            }
        };

        if matches!(self.forwards.get(&saved.id), Some(ForwardState::Failed(_))) {
            self.forwards.remove(&saved.id);
        }
        self.edit_forward_manager(cx, |mgr| mgr.modal = None);
        window.focus(&self.dialog_focus, cx);
        if and_start {
            self.start_forward(saved.id, window, cx);
        }
    }

    pub(super) fn ask_delete_forward(
        &mut self,
        rule_id: u64,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(rule) = self.hosts.forward(rule_id).cloned() else {
            return;
        };
        self.edit_forward_manager(cx, |mgr| mgr.modal = Some(ForwardModal::Delete(rule)));
        window.focus(&self.dialog_focus, cx);
    }

    pub(super) fn confirm_delete_forward(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let rule_id = match &self.dialog {
            Some(Dialog::Forwards(ForwardManager { modal: Some(ForwardModal::Delete(r)), .. })) => {
                r.id
            }
            _ => return,
        };
        if let Some(why) = &self.broken {
            self.warn(
                match i18n::live() {
                    Lang::ZhCn => format!("现在不能删除：{why}"),
                    Lang::En => format!("Cannot delete right now: {why}"),
                },
                window,
                cx,
            );
            return;
        }
        self.stop_forward(rule_id, cx);
        if let Err(err) = self.hosts.remove_forward(rule_id) {
            self.warn(
                match i18n::live() {
                    Lang::ZhCn => format!("转发规则没删掉：{err}"),
                    Lang::En => format!("Failed to delete forward rule: {err}"),
                },
                window,
                cx,
            );
            return;
        }
        self.edit_forward_manager(cx, |mgr| mgr.modal = None);
        window.focus(&self.dialog_focus, cx);
    }

    pub(super) fn copy_forward_command(
        &self,
        rule: &ForwardRule,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(host) = self.hosts.get(rule.host_id) else {
            self.warn(
                i18n::tr(
                    "这条规则绑定的主机已经不存在。",
                    "The host linked to this rule no longer exists.",
                ),
                window,
                cx,
            );
            return;
        };
        if host.protocol != Protocol::Ssh {
            self.warn(
                match i18n::live() {
                    Lang::ZhCn => format!(
                        "{} 连接不支持 SSH 端口转发命令，请改用 SSH 主机。",
                        host.protocol.label()
                    ),
                    Lang::En => format!(
                        "{} connections do not support SSH port forwarding. Use an SSH host instead.",
                        host.protocol.label()
                    ),
                },
                window,
                cx,
            );
            return;
        }
        let jump_chain = self
            .hosts
            .resolve_jump_chain(host.ssh_opts().jump_id, host.id)
            .unwrap_or_default();
        let cmd = forward::ssh_command(rule, host, &jump_chain);
        cx.write_to_clipboard(ClipboardItem::new_string(cmd));
        let msg = if host.proxy_id.is_some() {
            i18n::tr(
                "已复制 ssh 命令（该主机配置了代理，外部终端需另配代理）",
                "Copied ssh command (this host uses a proxy; configure proxy separately in external terminals)",
            )
        } else {
            i18n::tr("已复制 ssh 端口转发命令", "Copied ssh port forwarding command")
        };
        let note = Notification::new().message(msg).with_type(NotificationType::Success);
        window.push_notification(note, cx);
    }

    /// 优先找这条主机已经连好、且真实端点（含跳板链、代理与 Agent 转发开关）完全一致的 SSH Link。
    fn reusable_link(&self, host: &Host) -> Option<Arc<Link>> {
        let proxy = host.proxy_id.and_then(|pid| self.hosts.proxy(pid));
        let jump_chain = self
            .hosts
            .resolve_jump_chain(host.ssh_opts().jump_id, host.id)
            .ok()?;
        let proxies = self.hosts.proxies();
        if let Some(link) = self
            .sessions
            .iter()
            .rev()
            .find(|s| {
                s.host().is_some_and(|h| h.id == host.id && h.protocol == Protocol::Ssh)
                    && matches!(s.status, Status::Connected)
            })
            .and_then(|s| s.link.clone())
            .filter(|link| !link.is_closed() && link.matches_host_for_forward(host, proxy, &jump_chain, proxies))
        {
            return Some(link);
        }
        for state in self.forwards.values() {
            if let ForwardState::Running { link, .. } = state
                && !link.is_closed()
                && link.matches_host_for_forward(host, proxy, &jump_chain, proxies)
            {
                return Some(link.clone());
            }
        }
        None
    }

    fn has_inflight_connect(&self, host_id: u64) -> bool {
        self.forwards.values().any(|s| {
            matches!(s, ForwardState::Starting { host_id: hid, _task: Some(_), .. } if *hid == host_id)
        })
    }

    pub(super) fn start_forward(
        &mut self,
        rule_id: u64,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(rule) = self.hosts.forward(rule_id).cloned() else {
            return;
        };
        let Some(host) = self.hosts.get(rule.host_id).cloned() else {
            self.forwards.insert(
                rule_id,
                ForwardState::Failed(
                    i18n::tr("原 SSH 主机已不存在。", "The original SSH host no longer exists.")
                        .into(),
                ),
            );
            cx.notify();
            return;
        };
        if host.protocol != Protocol::Ssh {
            self.forwards.insert(
                rule_id,
                ForwardState::Failed(
                    match i18n::live() {
                        Lang::ZhCn => format!(
                            "{} 连接不支持端口转发，请改用 SSH 主机。",
                            host.protocol.label()
                        ),
                        Lang::En => format!(
                            "{} connections do not support port forwarding. Use an SSH host instead.",
                            host.protocol.label()
                        ),
                    }
                    .into(),
                ),
            );
            cx.notify();
            return;
        }
        self.stop_forward(rule_id, cx);

        if let Some(link) = self.reusable_link(&host) {
            return self.spawn_tunnel(rule, link, window, cx);
        }

        // 如果同一台主机已经有另一条转发正在建立后台 SSH 连接，挂到等待队列复用那条连接，避免重复握手和重复弹指纹/密码框。
        if self.has_inflight_connect(host.id) {
            let server = format!("{}:{}", host.addr, host.port);
            self.forward_waiters.entry(host.id).or_default().push(rule_id);
            self.forwards.insert(
                rule_id,
                ForwardState::Starting {
                    host_id: host.id,
                    pending_key: None,
                    pending_auth: None,
                    server,
                    _task: None,
                },
            );
            cx.notify();
            return;
        }

        if host.auth == Auth::Agent {
            self.connect_and_start_forward(rule, host, Login::Agent, None, window, cx);
            return;
        }

        if !host.remember {
            return self.start_forward_without_saved(rule, host, window, cx);
        }

        let slot = Slot::of(&host);
        let reading = cx.background_executor().spawn(async move { slot.read() });
        let server = format!("{}:{}", host.addr, host.port);
        let host_id = host.id;
        let task = cx.spawn_in(window, async move |this, cx| {
            let saved = reading.await;
            let _ = this.update_in(cx, |this, window, cx| match saved {
                Ok(Some(secret)) => {
                    let login = login(&host, secret);
                    this.connect_and_start_forward(rule, host, login, None, window, cx);
                }
                Ok(None) | Err(_) => {
                    this.forwards.remove(&rule_id);
                    this.start_forward_without_saved(rule, host, window, cx);
                }
            });
        });
        self.forwards.insert(
            rule_id,
            ForwardState::Starting {
                host_id,
                pending_key: None,
                pending_auth: None,
                server,
                _task: Some(task),
            },
        );
        cx.notify();
    }

    fn start_forward_without_saved(
        &mut self,
        rule: ForwardRule,
        host: Host,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        match host.auth {
            Auth::Password => self.ask_forward_secret(rule.id, host, None, window, cx),
            Auth::Key(_) => {
                let login = login(&host, String::new());
                self.connect_and_start_forward(rule, host, login, None, window, cx);
            }
            Auth::Agent => {
                self.connect_and_start_forward(rule, host, Login::Agent, None, window, cx);
            }
        }
    }

    fn fail_waiters(&mut self, host_id: u64, msg: &SharedString) {
        if let Some(waiters) = self.forward_waiters.remove(&host_id) {
            for wid in waiters {
                self.forwards.insert(wid, ForwardState::Failed(msg.clone()));
            }
        }
    }

    fn ask_forward_secret(
        &mut self,
        rule_id: u64,
        host: Host,
        error: Option<SharedString>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        // 如果用户正在开着别的弹窗（如新建连接、偏好设置，或正在编辑转发规则），不强行顶掉，改为在规则上显示提示。
        let can_show = match &self.dialog {
            None => self.quitting.is_none(),
            Some(Dialog::Forwards(mgr)) => {
                self.quitting.is_none()
                    && matches!(mgr.modal, None | Some(ForwardModal::Secret(_)))
            }
            Some(_) => false,
        };
        if !can_show {
            let msg: SharedString = error.unwrap_or_else(|| {
                i18n::tr(
                    "需要输入登录密码或密钥口令，请回到「端口转发」里点击重试。",
                    "Password or key passphrase required. Reopen Port Forwarding and click Retry.",
                )
                .into()
            });
            self.forwards.insert(rule_id, ForwardState::Failed(msg.clone()));
            self.fail_waiters(host.id, &msg);
            cx.notify();
            return;
        }

        let hint = match host.auth {
            Auth::Password | Auth::Agent => i18n::tr("登录密码", "Password"),
            Auth::Key(_) => i18n::tr("密钥口令", "Key passphrase"),
        };
        let secret = Self::input(hint, "", true, window, cx);
        secret.update(cx, |input, cx| input.focus(window, cx));
        let _enter = cx.subscribe_in(&secret, window, |this, _, event: &InputEvent, window, cx| {
            if matches!(event, InputEvent::PressEnter { .. }) {
                this.submit_forward_secret(window, cx);
            }
        });
        let modal = ForwardModal::Secret(ForwardSecret {
            rule_id,
            remember: host.remember,
            host,
            secret,
            error,
            _enter,
        });
        if matches!(self.dialog, Some(Dialog::Forwards(_))) {
            self.edit_forward_manager(cx, |mgr| mgr.modal = Some(modal));
        } else {
            self.dialog = Some(Dialog::Forwards(ForwardManager {
                default_host_id: None,
                modal: Some(modal),
            }));
            cx.notify();
        }
    }

    pub(super) fn submit_forward_secret(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let (rule_id, mut host, secret, remember) = match &mut self.dialog {
            Some(Dialog::Forwards(ForwardManager {
                modal: Some(ForwardModal::Secret(ask)),
                ..
            })) => {
                let secret = ask.secret.read(cx).value().to_string();
                if secret.is_empty() {
                    ask.error = Some(i18n::tr("还没填", "Required").into());
                    cx.notify();
                    return;
                }
                (ask.rule_id, ask.host.clone(), secret, ask.remember)
            }
            _ => return,
        };
        let Some(rule) = self.hosts.forward(rule_id).cloned() else {
            self.close_forward_modal(window, cx);
            return;
        };
        let saved = self.hosts.get(host.id).is_some();
        let changed = saved && host.remember != remember;
        host.remember = saved && remember;
        self.edit_forward_manager(cx, |mgr| mgr.modal = None);
        window.focus(&self.dialog_focus, cx);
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
        let login = login(&host, secret);
        self.connect_and_start_forward(rule, host, login, keep, window, cx);
    }

    fn connect_and_start_forward(
        &mut self,
        rule: ForwardRule,
        host: Host,
        login: Login,
        keep: Option<String>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let rule_id = rule.id;
        let host_id = host.id;
        let jumps = match self.hosts.resolve_jump_chain(host.ssh_opts().jump_id, host.id) {
            Ok(j) => j,
            Err(err) => {
                let msg: SharedString = err.message().into();
                self.forwards.insert(rule_id, ForwardState::Failed(msg.clone()));
                self.fail_waiters(host_id, &msg);
                cx.notify();
                return;
            }
        };
        let proxies = self.hosts.proxies().to_vec();
        let known = self.known.clone();
        let server = format!("{}:{}", host.addr, host.port);
        let bg_host = host.clone();
        let bg_login = login;
        let task = cx.spawn_in(window, async move |this, cx| {
            let prep_rx = crate::secret::enqueue(move || {
                let mut overrides = super::connect::HopOverrides::new();
                overrides.insert(host_id, (bg_login, None));
                prepare_ssh_plan(jumps, bg_host, proxies, overrides, None)
            });
            let Ok(prep_res) = prep_rx.await else {
                return;
            };
            let plan = match prep_res {
                Ok(plan) => plan,
                Err(PlanPrepError::NeedSecret { host: need_host, .. }) => {
                    let msg: SharedString = match i18n::live() {
                        Lang::ZhCn => format!(
                            "跳板机「{}」需要先在连接配置里保存密码或改用密钥 / SSH Agent",
                            need_host.name
                        ),
                        Lang::En => format!(
                            "Jump host \"{}\" needs a saved password, key, or SSH Agent first",
                            need_host.name
                        ),
                    }
                    .into();
                    let _ = this.update(cx, |this, cx| {
                        this.forwards.insert(rule_id, ForwardState::Failed(msg.clone()));
                        this.fail_waiters(host_id, &msg);
                        cx.notify();
                    });
                    return;
                }
                Err(PlanPrepError::Failed(why)) => {
                    let (t, d) = explain(&why);
                    let msg: SharedString = match i18n::live() {
                        Lang::ZhCn => format!("{t}：{d}"),
                        Lang::En => format!("{t}: {d}"),
                    }
                    .into();
                    let _ = this.update(cx, |this, cx| {
                        this.forwards.insert(rule_id, ForwardState::Failed(msg.clone()));
                        this.fail_waiters(host_id, &msg);
                        cx.notify();
                    });
                    return;
                }
            };
            let (events_tx, mut events_rx) = ui_mpsc::unbounded();
            ssh::connect_tunnel_plan(plan, known, events_tx);
            while let Some(event) = events_rx.next().await {
                let done = match event {
                    Event::ConfirmKey(pending) => {
                        let _ = this.update_in(cx, |this, window, cx| {
                            if let Some(ForwardState::Starting { pending_key, .. }) =
                                this.forwards.get_mut(&rule_id)
                            {
                                *pending_key = Some(pending);
                                window.activate_window();
                                window.focus(&this.forward_key_focus, cx);
                                cx.notify();
                            }
                        });
                        false
                    }
                    Event::PromptAuth(pending) => {
                        let _ = this.update_in(cx, |this, window, cx| {
                            this.open_forward_auth_modal(rule_id, pending, window, cx);
                        });
                        false
                    }
                    Event::Connected(link) => {
                        let _ = this.update_in(cx, |this, window, cx| {
                            if let Some(secret) = keep.clone() {
                                this.keep(Slot::of(&host), secret, window, cx);
                            }
                            this.spawn_tunnel(rule.clone(), link.clone(), window, cx);
                            if let Some(waiters) = this.forward_waiters.remove(&host_id) {
                                for wid in waiters {
                                    if let Some(wrule) = this.hosts.forward(wid).cloned() {
                                        this.spawn_tunnel(wrule, link.clone(), window, cx);
                                    }
                                }
                            }
                        });
                        true
                    }
                    Event::Failed(why) => {
                        let _ = this.update_in(cx, |this, window, cx| {
                            if let Failure::Passphrase { wrong } = why {
                                this.forwards.remove(&rule_id);
                                let err = wrong.then(|| copy::get().passphrase_wrong.into());
                                this.ask_forward_secret(rule_id, host.clone(), err, window, cx);
                            } else {
                                let (t, d) = explain(&why);
                                let msg: SharedString = match i18n::live() {
                                    Lang::ZhCn => format!("{t}：{d}"),
                                    Lang::En => format!("{t}: {d}"),
                                }
                                .into();
                                this.forwards.insert(rule_id, ForwardState::Failed(msg.clone()));
                                this.fail_waiters(host_id, &msg);
                                cx.notify();
                            }
                        });
                        true
                    }
                    Event::Closed => {
                        let _ = this.update(cx, |this, cx| {
                            if matches!(this.forwards.get(&rule_id), Some(ForwardState::Starting { .. })) {
                                this.forwards.remove(&rule_id);
                            }
                            if let Some(waiters) = this.forward_waiters.remove(&host_id) {
                                for wid in waiters {
                                    if matches!(this.forwards.get(&wid), Some(ForwardState::Starting { .. })) {
                                        this.forwards.remove(&wid);
                                    }
                                }
                            }
                            cx.notify();
                        });
                        true
                    }
                    Event::Wakeup
                    | Event::LocalStarted(_)
                    | Event::StreamConnected
                    | Event::ReuseChannelDenied => false,
                };
                if done {
                    break;
                }
            }
        });
        self.forwards.insert(
            rule_id,
            ForwardState::Starting {
                host_id,
                pending_key: None,
                pending_auth: None,
                server,
                _task: Some(task),
            },
        );
        cx.notify();
    }

    fn spawn_tunnel(
        &mut self,
        rule: ForwardRule,
        link: Arc<Link>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let rule_id = rule.id;
        let (tx, mut rx) = ui_mpsc::unbounded();
        let handle = forward::start(rule, link.clone(), tx);
        let events = cx.spawn_in(window, async move |this, cx| {
            while let Some(event) = rx.next().await {
                let alive = this.update(cx, |this, cx| match event {
                    ForwardEvent::Started => {
                        if let Some(ForwardState::Running { started, .. }) =
                            this.forwards.get_mut(&rule_id)
                        {
                            *started = true;
                            cx.notify();
                        }
                    }
                    ForwardEvent::ConnectionsChanged => {
                        cx.notify();
                    }
                    ForwardEvent::Stopped => {
                        if matches!(this.forwards.get(&rule_id), Some(ForwardState::Running { .. })) {
                            this.forwards.remove(&rule_id);
                            cx.notify();
                        }
                    }
                    ForwardEvent::Failed(why) => {
                        this.forwards.insert(rule_id, ForwardState::Failed(why.into()));
                        cx.notify();
                    }
                });
                if alive.is_err() {
                    break;
                }
            }
        });
        self.forwards.insert(
            rule_id,
            ForwardState::Running {
                started: false,
                handle,
                link,
                _events: events,
            },
        );
        cx.notify();
    }

    pub(super) fn pending_forward_key(&self) -> Option<(u64, &str, &PendingKey)> {
        self.forwards.iter().find_map(|(&id, state)| match state {
            ForwardState::Starting { pending_key: Some(pk), server, .. } => {
                Some((id, server.as_str(), pk))
            }
            _ => None,
        })
    }

    pub(super) fn answer_forward_key(
        &mut self,
        rule_id: u64,
        trust: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if let Some(ForwardState::Starting { pending_key, .. }) = self.forwards.get_mut(&rule_id)
            && let Some(pending) = pending_key.take()
        {
            let _ = pending.reply.send(trust);
        }
        if self.dialog.is_some() {
            window.focus(&self.dialog_focus, cx);
        } else {
            self.show(self.active, window, cx);
        }
        cx.notify();
    }

    pub(super) fn pending_forward_auth_rule(&self) -> Option<u64> {
        self.forwards.iter().find_map(|(&id, state)| match state {
            ForwardState::Starting { pending_auth: Some(_), .. } => Some(id),
            _ => None,
        })
    }

    fn open_forward_auth_modal(
        &mut self,
        rule_id: u64,
        pending: ssh::PendingAuth,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let modal = self.build_auth_modal(
            pending,
            window,
            cx,
            move |this, window, cx| this.submit_forward_auth(rule_id, window, cx),
            move |this| {
                if let Some(ForwardState::Starting { pending_auth: Some(m), .. }) =
                    this.forwards.get_mut(&rule_id)
                    && !m.updating_totp
                    && !m.user_edited
                {
                    m.user_edited = true;
                    return true;
                }
                false
            },
            move |this, window, cx| {
                let mut modal_opt = match this.forwards.get_mut(&rule_id) {
                    Some(ForwardState::Starting { pending_auth, .. }) => pending_auth.take(),
                    _ => None,
                };
                if let Some(ref mut modal) = modal_opt {
                    Self::tick_auth_modal(modal, window, cx);
                    if let Some(ForwardState::Starting { pending_auth, .. }) =
                        this.forwards.get_mut(&rule_id)
                    {
                        *pending_auth = modal_opt;
                    }
                }
            },
        );
        if let Some(ForwardState::Starting { pending_auth, .. }) = self.forwards.get_mut(&rule_id) {
            *pending_auth = Some(modal);
            window.activate_window();
            cx.notify();
        }
    }

    pub(super) fn submit_forward_auth(
        &mut self,
        rule_id: u64,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let mut modal_opt = match self.forwards.get_mut(&rule_id) {
            Some(ForwardState::Starting { pending_auth, .. }) => pending_auth.take(),
            _ => return,
        };
        if let Some(ref mut modal) = modal_opt {
            let answers = modal.read_answers(cx);
            modal.answer(Some(answers));
        }
        if self.dialog.is_some() {
            window.focus(&self.dialog_focus, cx);
        }
        cx.notify();
    }

    pub(super) fn cancel_forward_auth(
        &mut self,
        rule_id: u64,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if let Some(ForwardState::Starting { pending_auth, .. }) = self.forwards.get_mut(&rule_id)
            && let Some(mut modal) = pending_auth.take()
        {
            modal.answer(None);
        }
        if self.dialog.is_some() {
            window.focus(&self.dialog_focus, cx);
        }
        cx.notify();
    }

    pub(super) fn render_forward_auth_dialog(&self, cx: &mut Context<Self>) -> Option<AnyElement> {
        let (rule_id, auth) = self.forwards.iter().find_map(|(&id, state)| match state {
            ForwardState::Starting { pending_auth: Some(m), .. } => Some((id, m)),
            _ => None,
        })?;
        Some(self.auth_dialog(
            auth,
            cx,
            move |this, window, cx| this.submit_forward_auth(rule_id, window, cx),
            move |this, window, cx| this.cancel_forward_auth(rule_id, window, cx),
        ))
    }

    /// 独立渲染后台端口转发触发的服务器指纹确认框（不依赖 self.dialog 是否还开着）。
    pub(super) fn render_forward_key_dialog(&self, cx: &mut Context<Self>) -> Option<AnyElement> {
        let (rule_id, server, pending) = self.pending_forward_key()?;
        let server = if !pending.server.is_empty() {
            pending.server.clone()
        } else {
            server.to_string()
        };
        let p = theme::current(cx);
        let label_w = if i18n::is_en() { 84. } else { 64. };
        let line = |label: &'static str, value: String| {
            row()
                .items_start()
                .gap(px(12.))
                .child(text(label, 12.5, p.text_3).w(px(label_w)).flex_none())
                .child(text(value, 12.5, p.text).flex_1().min_w_0())
        };
        Some(
            div()
                .key_context("SshDialog")
                .track_focus(&self.forward_key_focus)
                .absolute()
                .inset_0()
                .on_action(cx.listener(move |this, _: &CloseDialog, window, cx| {
                    this.answer_forward_key(rule_id, false, window, cx)
                }))
                .child(overlay(
                    p,
                    dialog(p, 500.)
                        .p(px(24.))
                        .gap(px(14.))
                        .child(
                            row()
                                .gap(px(10.))
                                .child(icon("key-round", 20., p.primary))
                                .child(title(p, copy::get().key_new_title).flex_1().min_w_0()),
                        )
                        .child(text(copy::get().key_new_body, 13., p.text_2))
                        .child(
                            col()
                                .gap(px(6.))
                                .p(px(14.))
                                .rounded(px(9.))
                                .bg(rgb(p.tile))
                                .child(line(i18n::tr("服务器", "Server"), server))
                                .child(line(
                                    i18n::tr("算法", "Algorithm"),
                                    pending.algorithm.clone(),
                                ))
                                .child(line(
                                    i18n::tr("指纹", "Fingerprint"),
                                    pending.fingerprint.clone(),
                                )),
                        )
                        .child(
                            row()
                                .justify_end()
                                .gap(px(10.))
                                .child(
                                    button("fwd-key-no", i18n::tr("取消连接", "Cancel"))
                                        .on_click(cx.listener(move |this, _, window, cx| {
                                            this.answer_forward_key(rule_id, false, window, cx)
                                        }))
                                        .build(p),
                                )
                                .child(
                                    button(
                                        "fwd-key-yes",
                                        i18n::tr("指纹一致，继续", "Trust & Continue"),
                                    )
                                    .primary()
                                    .on_click(cx.listener(move |this, _, window, cx| {
                                        this.answer_forward_key(rule_id, true, window, cx)
                                    }))
                                    .build(p),
                                ),
                        ),
                ))
                .into_any_element(),
        )
    }

    fn trap_forward_tab(
        &mut self,
        event: &KeyDownEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if event.keystroke.key != "tab" {
            return;
        }
        cx.stop_propagation();
        let fields = match &self.dialog {
            Some(Dialog::Forwards(ForwardManager { modal: Some(ForwardModal::Edit(ff)), .. })) => {
                ff.inputs()
            }
            Some(Dialog::Forwards(ForwardManager { modal: Some(ForwardModal::Secret(ask)), .. })) => {
                vec![ask.secret.clone()]
            }
            _ => return,
        };
        if fields.is_empty() {
            return;
        }
        let current = fields
            .iter()
            .position(|input| input.read(cx).focus_handle(cx).is_focused(window));
        let len = fields.len();
        let next = match (current, event.keystroke.modifiers.shift) {
            (Some(idx), false) => (idx + 1) % len,
            (Some(idx), true) => (idx + len - 1) % len,
            (None, false) => 0,
            (None, true) => len - 1,
        };
        fields[next].update(cx, |input, cx| input.focus(window, cx));
    }

    /// 主弹窗：端口转发规则总览。
    pub(super) fn forwards_dialog(&self, _mgr: &ForwardManager, cx: &mut Context<Self>) -> Div {
        let p = theme::current(cx);
        let rules = self.hosts.forwards();
        let active = self.active_forwards_count();
        let mut head_left = row()
            .gap(px(10.))
            .child(
                row()
                    .flex_none()
                    .justify_center()
                    .size(px(28.))
                    .rounded(px(7.))
                    .bg(rgb(p.tint_purple.0))
                    .child(icon("waypoints", 16., p.tint_purple.1)),
            )
            .child(title(p, i18n::tr("端口转发", "Port Forwarding")));
        if active > 0 {
            head_left = head_left.child(
                row()
                    .flex_none()
                    .h(px(20.))
                    .px(px(8.))
                    .gap(px(5.))
                    .rounded(px(10.))
                    .bg(rgb(p.ok_soft))
                    .child(div().size(px(6.)).rounded_full().bg(rgb(p.ok)))
                    .child(
                        text(
                            match i18n::live() {
                                Lang::ZhCn => format!("{active} 条运行中"),
                                Lang::En => format!("{active} active"),
                            },
                            11.,
                            p.ok_text,
                        )
                        .font_weight(FontWeight::MEDIUM),
                    ),
            );
        }

        let body = if rules.is_empty() {
            col()
                .flex_1()
                .items_center()
                .justify_center()
                .py(px(44.))
                .px(px(28.))
                .gap(px(10.))
                .child(
                    row()
                        .justify_center()
                        .size(px(44.))
                        .rounded(px(11.))
                        .bg(rgb(p.tint_purple.0))
                        .child(icon("waypoints", 22., p.tint_purple.1)),
                )
                .child(
                    text(
                        i18n::tr("还没有端口转发规则", "No port forwarding rules yet"),
                        15.,
                        p.text,
                    )
                    .font_weight(FontWeight::SEMIBOLD),
                )
                .child(
                    text(
                        i18n::tr(
                            "支持本地转发（-L）、远程转发（-R）和动态 SOCKS5（-D），一键启停，也能复制标准 ssh 命令。",
                            "Supports Local (-L), Remote (-R), and Dynamic SOCKS5 (-D) tunnels. Toggle with one click or copy the equivalent ssh command.",
                        ),
                        12.5,
                        p.text_3,
                    )
                    .text_center(),
                )
                .child(
                    div().mt(px(6.)).child(
                        button("fwd-first", i18n::tr("新建第一条规则", "Create First Rule"))
                            .icon("plus")
                            .primary()
                            .height(34.)
                            .on_click(cx.listener(|this, _, window, cx| {
                                this.open_forward_form(None, window, cx)
                            }))
                            .build(p),
                    ),
                )
        } else {
            col()
                .px(px(20.))
                .py(px(14.))
                .gap(px(12.))
                .child(
                    row()
                        .px(px(12.))
                        .py(px(9.))
                        .gap(px(8.))
                        .rounded(px(8.))
                        .bg(rgb(p.tile))
                        .border_1()
                        .border_color(rgb(p.tile_line))
                        .child(icon("shield-check", 15., p.ok))
                        .child(text(copy::get().forward_bg_note, 12., p.text_2).flex_1().min_w_0()),
                )
                .child(
                    col()
                        .id("forward-list")
                        .max_h(px(400.))
                        .overflow_y_scroll()
                        .gap(px(9.))
                        .children(
                            rules
                                .iter()
                                .enumerate()
                                .map(|(idx, rule)| self.forward_rule_row(rule, idx, cx)),
                        ),
                )
        };

        let stop_all = button("fwd-stop-all", i18n::tr("全部停止", "Stop All"))
            .icon("square")
            .height(34.);
        let stop_all = if active > 0 {
            stop_all.on_click(cx.listener(|this, _, _, cx| this.stop_all_forwards(cx)))
        } else {
            stop_all
        };

        let footer_text = match i18n::live() {
            Lang::ZhCn => format!(
                "共 {} 条规则 · 默认仅本机 127.0.0.1 可访问 · 点每条右侧图标可复制 ssh 命令",
                rules.len()
            ),
            Lang::En => {
                let n = rules.len();
                let count = if n == 1 {
                    "1 rule".to_string()
                } else {
                    format!("{n} rules")
                };
                format!("{count} · Local 127.0.0.1 by default · Copy ssh command on each row")
            }
        };

        dialog(p, 764.)
            .child(
                row()
                    .flex_none()
                    .h(px(56.))
                    .px(px(22.))
                    .justify_between()
                    .border_b_1()
                    .border_color(rgb(p.line))
                    .child(head_left)
                    .child(
                        row()
                            .gap(px(10.))
                            .child(
                                button("fwd-new", i18n::tr("新建规则", "New Rule"))
                                    .icon("plus")
                                    .primary()
                                    .height(32.)
                                    .on_click(cx.listener(|this, _, window, cx| {
                                        this.open_forward_form(None, window, cx)
                                    }))
                                    .build(p),
                            )
                            .child(
                                clickable(p, icon_button(p, "close-forwards", "x", 17.))
                                    .on_click(cx.listener(|this, _, window, cx| {
                                        this.close_dialog(window, cx)
                                    })),
                            ),
                    ),
            )
            .child(body)
            .child(
                row()
                    .flex_none()
                    .px(px(20.))
                    .py(px(12.))
                    .gap(px(12.))
                    .border_t_1()
                    .border_color(rgb(p.line))
                    .justify_between()
                    .child(text(footer_text, 12., p.text_3).flex_1().min_w_0())
                    .child(
                        row()
                            .flex_none()
                            .gap(px(10.))
                            .when(!rules.is_empty(), |this| this.child(stop_all.build(p)))
                            .child(
                                button("fwd-close", i18n::tr("关闭", "Close"))
                                    .height(34.)
                                    .on_click(cx.listener(|this, _, window, cx| {
                                        this.close_dialog(window, cx)
                                    }))
                                    .build(p),
                            ),
                    ),
            )
    }

    fn forward_rule_row(&self, rule: &ForwardRule, idx: usize, cx: &mut Context<Self>) -> Div {
        let p = theme::current(cx);
        let rule_id = rule.id;
        let host = self.hosts.get(rule.host_id);
        let host_name = host.map_or_else(
            || i18n::tr("未知主机", "Unknown Host"),
            |h| h.name.as_str(),
        );
        let host_label = match host {
            Some(h) if h.protocol != Protocol::Ssh => match i18n::live() {
                Lang::ZhCn => format!("· {}（已改为 {}）", h.name, h.protocol.label()),
                Lang::En => format!("· {} (changed to {})", h.name, h.protocol.label()),
            },
            Some(h) => format!("· {} ({})", h.name, h.addr),
            None => i18n::tr("· 原主机已删除", "· Host deleted").into(),
        };
        let (route_l, route_r) = format_route(rule, host_name);
        let (kind_bg, kind_fg) = kind_colors(p, rule.kind);
        let state = self.forwards.get(&rule_id);
        let is_active = state.is_some_and(ForwardState::is_active);
        let err_msg = match state {
            Some(ForwardState::Failed(msg)) => Some(msg.clone()),
            _ => None,
        };

        let status_pill = match state {
            Some(ForwardState::Starting { .. }) => row()
                .flex_none()
                .h(px(20.))
                .px(px(8.))
                .gap(px(5.))
                .rounded(px(10.))
                .bg(rgb(p.warn_soft))
                .child(Spinner::new().xsmall())
                .child(
                    text(i18n::tr("连接中…", "Connecting…"), 11., p.warn_text)
                        .font_weight(FontWeight::MEDIUM),
                ),
            Some(ForwardState::Running { started: false, .. }) => row()
                .flex_none()
                .h(px(20.))
                .px(px(8.))
                .gap(px(5.))
                .rounded(px(10.))
                .bg(rgb(p.warn_soft))
                .child(Spinner::new().xsmall())
                .child(
                    text(i18n::tr("启动中…", "Starting…"), 11., p.warn_text)
                        .font_weight(FontWeight::MEDIUM),
                ),
            Some(ForwardState::Running { started: true, handle, .. }) => {
                let conns = handle.connections();
                let label = match i18n::live() {
                    Lang::ZhCn => {
                        if conns > 0 {
                            format!("运行中 · {conns} 连接")
                        } else {
                            "运行中".into()
                        }
                    }
                    Lang::En => {
                        if conns == 1 {
                            "Running · 1 conn".into()
                        } else if conns > 1 {
                            format!("Running · {conns} conns")
                        } else {
                            "Running".into()
                        }
                    }
                };
                row()
                    .flex_none()
                    .h(px(20.))
                    .px(px(8.))
                    .gap(px(5.))
                    .rounded(px(10.))
                    .bg(rgb(p.ok_soft))
                    .child(div().size(px(6.)).rounded_full().bg(rgb(p.ok)))
                    .child(text(label, 11., p.ok_text).font_weight(FontWeight::MEDIUM))
            }
            Some(ForwardState::Failed(_)) => row()
                .flex_none()
                .h(px(20.))
                .px(px(8.))
                .gap(px(4.))
                .rounded(px(10.))
                .bg(rgb(p.danger_soft))
                .child(icon("circle-alert", 12., p.danger_text))
                .child(
                    text(i18n::tr("启动失败", "Failed"), 11., p.danger_text)
                        .font_weight(FontWeight::MEDIUM),
                ),
            None => row()
                .flex_none()
                .h(px(20.))
                .px(px(8.))
                .rounded(px(10.))
                .bg(rgb(p.badge))
                .child(text(i18n::tr("未启动", "Stopped"), 11., p.text_3)),
        };

        let active_hover = p.active_hover;
        let danger_soft = p.danger_soft;
        let primary_action = if is_active {
            row()
                .id(("fwd-stop", idx))
                .flex_none()
                .h(px(28.))
                .px(px(12.))
                .gap(px(5.))
                .rounded(px(7.))
                .bg(rgb(danger_soft))
                .cursor_pointer()
                .child(icon("square", 12., p.danger_text))
                .child(
                    text(i18n::tr("停止", "Stop"), 12.5, p.danger_text)
                        .font_weight(FontWeight::MEDIUM),
                )
                .on_click(cx.listener(move |this, _, _, cx| this.stop_forward(rule_id, cx)))
        } else {
            let (lbl, ic_name) = if err_msg.is_some() {
                (i18n::tr("重试", "Retry"), "refresh-cw")
            } else {
                (i18n::tr("启动", "Start"), "play")
            };
            row()
                .id(("fwd-start", idx))
                .flex_none()
                .h(px(28.))
                .px(px(12.))
                .gap(px(5.))
                .rounded(px(7.))
                .bg(rgb(p.active))
                .cursor_pointer()
                .hover(move |style| style.bg(rgb(active_hover)))
                .child(icon(ic_name, 12., p.primary))
                .child(text(lbl, 12.5, p.primary).font_weight(FontWeight::MEDIUM))
                .on_click(cx.listener(move |this, _, window, cx| {
                    this.start_forward(rule_id, window, cx)
                }))
        };

        let rule_copy = rule.clone();
        let rule_edit = rule.clone();
        let edit_btn = if is_active {
            icon_button(p, ("fwd-edit", idx), "pencil", 15.)
                .opacity(0.45)
                .cursor_not_allowed()
                .tooltip(|window, cx| {
                    Tooltip::new(i18n::tr("先停止转发再编辑", "Stop forward before editing"))
                        .build(window, cx)
                })
        } else {
            clickable(p, icon_button(p, ("fwd-edit", idx), "pencil", 15.))
                .tooltip(|window, cx| {
                    Tooltip::new(i18n::tr("编辑规则", "Edit rule")).build(window, cx)
                })
                .on_click(cx.listener(move |this, _, window, cx| {
                    this.open_forward_form(Some(rule_edit.clone()), window, cx)
                }))
        };

        col()
            .flex_none()
            .px(px(14.))
            .py(px(12.))
            .gap(px(6.))
            .rounded(px(10.))
            .border_1()
            .border_color(rgb(if is_active { p.line } else { p.card_line }))
            .bg(rgb(if idx % 2 == 1 { p.row_alt } else { p.card }))
            .child(
                row()
                    .gap(px(10.))
                    .child(
                        col()
                            .flex_1()
                            .min_w_0()
                            .gap(px(6.))
                            .child(
                                row()
                                    .gap(px(8.))
                                    .child(
                                        text(rule.name.clone(), 13.5, p.text)
                                            .font_weight(FontWeight::SEMIBOLD)
                                            .truncate(),
                                    )
                                    .child(
                                        row()
                                            .flex_none()
                                            .h(px(20.))
                                            .px(px(7.))
                                            .rounded(px(5.))
                                            .bg(rgb(kind_bg))
                                            .child(
                                                text(rule.kind.label(), 11., kind_fg)
                                                    .font_weight(FontWeight::SEMIBOLD),
                                            ),
                                    )
                                    .child(status_pill)
                                    .child(text(host_label, 12., p.text_3).flex_1().min_w_0().truncate()),
                            )
                            .child(
                                row().child(
                                    row()
                                        .px(px(9.))
                                        .py(px(3.))
                                        .gap(px(7.))
                                        .rounded(px(6.))
                                        .bg(rgb(p.field))
                                        .border_1()
                                        .border_color(rgb(p.field_line))
                                        .child(text(route_l, 12., p.text).font_family(MONO))
                                        .child(icon("arrow-right", 13., p.text_3))
                                        .child(text(route_r, 12., p.text).font_family(MONO)),
                                ),
                            ),
                    )
                    .child(
                        row()
                            .flex_none()
                            .gap(px(4.))
                            .child(primary_action)
                            .child(
                                clickable(p, icon_button(p, ("fwd-copy", idx), "copy", 15.))
                                    .tooltip(|window, cx| {
                                        Tooltip::new(i18n::tr(
                                            "复制等效 ssh 命令",
                                            "Copy equivalent ssh command",
                                        ))
                                        .build(window, cx)
                                    })
                                    .on_click(cx.listener(move |this, _, window, cx| {
                                        this.copy_forward_command(&rule_copy, window, cx)
                                    })),
                            )
                            .child(edit_btn)
                            .child(
                                row()
                                    .id(("fwd-del", idx))
                                    .flex_none()
                                    .justify_center()
                                    .size(px(28.))
                                    .rounded(px(7.))
                                    .cursor_pointer()
                                    .hover(move |style| style.bg(rgb(danger_soft)))
                                    .tooltip(|window, cx| {
                                        Tooltip::new(i18n::tr("删除规则", "Delete rule"))
                                            .build(window, cx)
                                    })
                                    .child(icon("trash", 15., p.danger))
                                    .on_click(cx.listener(move |this, _, window, cx| {
                                        this.ask_delete_forward(rule_id, window, cx)
                                    })),
                            ),
                    ),
            )
            .when_some(err_msg, |this, err| {
                this.child(
                    row()
                        .mt(px(2.))
                        .px(px(10.))
                        .py(px(6.))
                        .gap(px(6.))
                        .rounded(px(7.))
                        .bg(rgb(p.danger_soft))
                        .child(icon("triangle-alert", 14., p.danger_text))
                        .child(text(err, 12., p.danger_text).flex_1().min_w_0()),
                )
            })
    }

    /// 叠在端口转发主弹窗上面的子弹窗：新建/编辑规则、密码输入、删除确认。
    pub(super) fn forward_modal_overlay(
        &self,
        modal: &ForwardModal,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let p = theme::current(cx);
        let content = match modal {
            ForwardModal::Edit(ff) => {
                let heading = if ff.old.is_some() {
                    i18n::tr("编辑转发规则", "Edit Forwarding Rule")
                } else {
                    i18n::tr("新建转发规则", "New Forwarding Rule")
                };
                let seg = |id: &'static str, kind: ForwardKind, label: &'static str| {
                    let on = ff.kind == kind;
                    row()
                        .id(id)
                        .flex_1()
                        .justify_center()
                        .h(px(32.))
                        .rounded(px(7.))
                        .cursor_pointer()
                        .when(on, |this| {
                            this.bg(rgb(p.card)).shadow(shadow(p.shadow_tab, 1., 4.))
                        })
                        .child(
                            text(label, 12.5, if on { p.primary } else { p.text_2 }).font_weight(
                                if on { FontWeight::SEMIBOLD } else { FontWeight::MEDIUM },
                            ),
                        )
                        .on_click(cx.listener(move |this, _, _, cx| this.set_forward_kind(kind, cx)))
                };
                let (bind_addr_lbl, bind_port_lbl) = match ff.kind {
                    ForwardKind::Remote => (
                        i18n::tr("服务器监听地址", "Remote Bind Address"),
                        i18n::tr("远程端口", "Remote Port"),
                    ),
                    _ => (
                        i18n::tr("本机监听地址", "Local Bind Address"),
                        i18n::tr("本地端口", "Local Port"),
                    ),
                };
                let (tgt_addr_lbl, tgt_port_lbl) = match ff.kind {
                    ForwardKind::Remote => (
                        i18n::tr("本机目标地址", "Local Target Address"),
                        i18n::tr("本地端口", "Local Port"),
                    ),
                    _ => (
                        i18n::tr("远程目标地址", "Remote Target Address"),
                        i18n::tr("目标端口", "Target Port"),
                    ),
                };
                let (lan_label, lan_warn_text) = match ff.kind {
                    ForwardKind::Remote => (
                        i18n::tr(
                            "允许外部网络访问服务器端口（监听 0.0.0.0）",
                            "Allow external access to server port (bind 0.0.0.0)",
                        ),
                        i18n::tr(
                            "注意：在服务器上监听 0.0.0.0 后，若防火墙放行，公网或内网其它设备均可访问该端口。",
                            "Warning: binding to 0.0.0.0 on the server lets other hosts reach this port if allowed by the firewall.",
                        ),
                    ),
                    _ => (
                        i18n::tr(
                            "允许局域网设备访问（监听 0.0.0.0，仅在可信内网勾选）",
                            "Allow LAN access (bind 0.0.0.0, trusted networks only)",
                        ),
                        copy::get().forward_lan_warn,
                    ),
                };
                let lan_warn = ff.allow_lan
                    || is_wildcard_addr(&ff.bind_addr.read(cx).value());
                let preview = preview_rule_from_form(ff, cx).and_then(|(hid, r)| {
                    self.hosts.get(hid).map(|h| {
                        let jumps = self
                            .hosts
                            .resolve_jump_chain(h.ssh_opts().jump_id, h.id)
                            .unwrap_or_default();
                        (forward::ssh_command(&r, h, &jumps), h.proxy_id.is_some())
                    })
                });

                dialog(p, 496.)
                    .p(px(22.))
                    .gap(px(12.))
                    .on_key_down(cx.listener(|this, event: &KeyDownEvent, window, cx| {
                        this.trap_forward_tab(event, window, cx);
                    }))
                    .child(
                        row()
                            .flex_none()
                            .justify_between()
                            .child(title(p, heading))
                            .child(
                                clickable(p, icon_button(p, "close-fwd-modal", "x", 17.))
                                    .on_click(cx.listener(|this, _, window, cx| {
                                        this.close_forward_modal(window, cx)
                                    })),
                            ),
                    )
                    .child(
                        col()
                            .id("fwd-form-scroll")
                            .max_h(px(470.))
                            .overflow_y_scroll()
                            .gap(px(12.))
                            .child(
                                col()
                                    .gap(px(6.))
                                    .child(
                                        row()
                                            .p(px(3.))
                                            .gap(px(4.))
                                            .rounded(px(9.))
                                            .bg(rgb(p.field))
                                            .border_1()
                                            .border_color(rgb(p.field_line))
                                            .child(seg(
                                                "seg-local",
                                                ForwardKind::Local,
                                                i18n::tr("本地转发 -L", "Local -L"),
                                            ))
                                            .child(seg(
                                                "seg-remote",
                                                ForwardKind::Remote,
                                                i18n::tr("远程转发 -R", "Remote -R"),
                                            ))
                                            .child(seg(
                                                "seg-dyn",
                                                ForwardKind::Dynamic,
                                                i18n::tr("动态代理 -D", "Dynamic -D"),
                                            )),
                                    )
                                    .child(text(kind_desc(ff.kind), 12., p.text_3)),
                            )
                            .child(field(p, i18n::tr("规则名称", "Rule Name"), &ff.name, false).flex_none())
                            .child(
                                col()
                                    .flex_none()
                                    .gap(px(6.))
                                    .child(text(i18n::tr("SSH 主机", "SSH Host"), 12.5, p.text))
                                    .child(
                                        div()
                                            .h(px(36.))
                                            .child(Select::new(&ff.host).h(px(36.)).text_size(px(13.))),
                                    ),
                            )
                            .child(
                                row()
                                    .flex_none()
                                    .gap(px(12.))
                                    .child(field(p, bind_addr_lbl, &ff.bind_addr, false))
                                    .child(field(p, bind_port_lbl, &ff.bind_port, false).flex_none().w(px(130.))),
                            )
                            .when(ff.kind != ForwardKind::Dynamic, |this| {
                                this.child(
                                    row()
                                        .flex_none()
                                        .gap(px(12.))
                                        .child(field(p, tgt_addr_lbl, &ff.target_addr, false))
                                        .child(
                                            field(p, tgt_port_lbl, &ff.target_port, false)
                                                .flex_none()
                                                .w(px(130.)),
                                        ),
                                )
                            })
                            .child(
                                Checkbox::new("fwd-lan")
                                    .label(lan_label)
                                    .checked(ff.allow_lan)
                                    .small()
                                    .text_size(px(12.5))
                                    .on_click(cx.listener(|this, on: &bool, window, cx| {
                                        this.toggle_forward_lan(*on, window, cx)
                                    })),
                            )
                            .when(lan_warn, |this| {
                                this.child(
                                    row()
                                        .items_start()
                                        .px(px(11.))
                                        .py(px(8.))
                                        .gap(px(8.))
                                        .rounded(px(8.))
                                        .bg(rgb(p.warn_soft))
                                        .child(icon("triangle-alert", 15., p.warn_text))
                                        .child(text(lan_warn_text, 12., p.warn_text).flex_1().min_w_0()),
                                )
                            })
                            .when_some(preview, |this, (preview_cmd, has_proxy)| {
                                let preview_copy = preview_cmd.clone();
                                this.child(
                                    col()
                                        .gap(px(5.))
                                        .child(text(
                                            i18n::tr(
                                                "等效 OpenSSH 命令（不启动内置隧道也可复制给外部终端用）",
                                                "Equivalent OpenSSH command (copy for use in an external terminal)",
                                            ),
                                            11.5,
                                            p.text_3,
                                        ))
                                        .child(
                                            row()
                                                .px(px(10.))
                                                .py(px(8.))
                                                .gap(px(10.))
                                                .rounded(px(8.))
                                                .bg(rgb(p.field))
                                                .border_1()
                                                .border_color(rgb(p.field_line))
                                                .child(
                                                    text(preview_cmd, 11.5, p.text)
                                                        .font_family(MONO)
                                                        .flex_1()
                                                        .min_w_0(),
                                                )
                                                .child(
                                                    button("fwd-copy-preview", i18n::tr("复制", "Copy"))
                                                        .icon("copy")
                                                        .small()
                                                        .on_click(cx.listener(move |_, _, window, cx| {
                                                            cx.write_to_clipboard(ClipboardItem::new_string(
                                                                preview_copy.clone(),
                                                            ));
                                                            let msg = if has_proxy {
                                                                i18n::tr(
                                                                    "已复制 ssh 命令（该主机配置了代理，外部终端需另配代理）",
                                                                    "Copied ssh command (this host uses a proxy; configure proxy separately in external terminals)",
                                                                )
                                                            } else {
                                                                i18n::tr(
                                                                    "已复制 ssh 端口转发命令",
                                                                    "Copied ssh port forwarding command",
                                                                )
                                                            };
                                                            let note = Notification::new()
                                                                .message(msg)
                                                                .with_type(NotificationType::Success);
                                                            window.push_notification(note, cx);
                                                        }))
                                                        .build(p),
                                                ),
                                        )
                                        .when(has_proxy, |this| {
                                            this.child(text(
                                                i18n::tr(
                                                    "注：该主机配置了代理，外部终端运行此命令需另行配置代理。",
                                                    "Note: this host uses a proxy; configure proxy separately when running in an external terminal.",
                                                ),
                                                11.,
                                                p.text_3,
                                            ))
                                        }),
                                )
                            }),
                    )
                    .children(problem(p, &ff.error))
                    .child(
                        row()
                            .flex_none()
                            .mt(px(2.))
                            .justify_end()
                            .gap(px(10.))
                            .child(
                                button("fwd-cancel", i18n::tr("取消", "Cancel"))
                                    .on_click(cx.listener(|this, _, window, cx| {
                                        this.close_forward_modal(window, cx)
                                    }))
                                    .build(p),
                            )
                            .child(
                                button("fwd-save-only", i18n::tr("仅保存", "Save Only"))
                                    .on_click(cx.listener(|this, _, window, cx| {
                                        this.submit_forward_form(false, window, cx)
                                    }))
                                    .build(p),
                            )
                            .child(
                                button("fwd-save-start", i18n::tr("保存并启动", "Save & Start"))
                                    .icon("play")
                                    .primary()
                                    .on_click(cx.listener(|this, _, window, cx| {
                                        this.submit_forward_form(true, window, cx)
                                    }))
                                    .build(p),
                            ),
                    )
            }
            ForwardModal::Secret(ask) => {
                let key = matches!(ask.host.auth, Auth::Key(_));
                let heading = if key {
                    i18n::tr("输入密钥口令", "Enter Key Passphrase")
                } else {
                    i18n::tr("输入登录密码", "Enter Password")
                };
                let label = if key {
                    i18n::tr("密钥口令", "Key Passphrase")
                } else {
                    i18n::tr("密码", "Password")
                };
                let save_lbl = if key {
                    i18n::tr("记住口令", "Remember passphrase")
                } else {
                    i18n::tr("记住密码", "Remember password")
                };
                dialog(p, 420.)
                    .p(px(24.))
                    .gap(px(14.))
                    .on_key_down(cx.listener(|this, event: &KeyDownEvent, window, cx| {
                        this.trap_forward_tab(event, window, cx);
                    }))
                    .child(
                        row()
                            .justify_between()
                            .child(title(p, heading))
                            .child(
                                clickable(p, icon_button(p, "close-fwd-secret", "x", 17.))
                                    .on_click(cx.listener(|this, _, window, cx| {
                                        this.close_forward_modal(window, cx)
                                    })),
                            ),
                    )
                    .child(text(
                        match i18n::live() {
                            Lang::ZhCn => format!(
                                "启动端口转发需要先登录 {}（{}@{}:{}）",
                                ask.host.name, ask.host.user, ask.host.addr, ask.host.port
                            ),
                            Lang::En => format!(
                                "Sign in to {} ({}@{}:{}) to start port forwarding.",
                                ask.host.name, ask.host.user, ask.host.addr, ask.host.port
                            ),
                        },
                        12.5,
                        p.text_2,
                    ))
                    .child(field(p, label, &ask.secret, true).flex_none())
                    .child(
                        Checkbox::new("fwd-secret-rem")
                            .label(save_lbl)
                            .checked(ask.remember)
                            .small()
                            .text_size(px(12.5))
                            .on_click(cx.listener(|this, on: &bool, _, cx| {
                                let on = *on;
                                this.edit_forward_manager(cx, |mgr| {
                                    if let Some(ForwardModal::Secret(s)) = &mut mgr.modal {
                                        s.remember = on;
                                    }
                                });
                            })),
                    )
                    .children(problem(p, &ask.error))
                    .child(
                        row()
                            .justify_end()
                            .gap(px(10.))
                            .child(
                                button("fwd-sec-cancel", i18n::tr("取消", "Cancel"))
                                    .on_click(cx.listener(|this, _, window, cx| {
                                        this.close_forward_modal(window, cx)
                                    }))
                                    .build(p),
                            )
                            .child(
                                button("fwd-sec-go", i18n::tr("连接并启动", "Connect & Start"))
                                    .primary()
                                    .on_click(cx.listener(|this, _, window, cx| {
                                        this.submit_forward_secret(window, cx)
                                    }))
                                    .build(p),
                            ),
                    )
            }
            ForwardModal::Delete(rule) => {
                let running = self.forwards.get(&rule.id).is_some_and(ForwardState::is_active);
                let note = if running {
                    i18n::tr(
                        "这条转发正在运行，删除会立刻停止它并断开当前连接。",
                        "This forward is currently running. Deleting it will stop it immediately and drop active connections.",
                    )
                } else {
                    i18n::tr(
                        "删除后只移除这条规则，不会影响绑定的主机。",
                        "Removes this forwarding rule only. The linked host is unaffected.",
                    )
                };
                dialog(p, 420.)
                    .p(px(24.))
                    .gap(px(14.))
                    .on_key_down(cx.listener(|this, event: &KeyDownEvent, window, cx| {
                        this.trap_forward_tab(event, window, cx);
                    }))
                    .child(
                        row()
                            .gap(px(10.))
                            .child(icon("trash", 20., p.danger))
                            .child(
                                title(
                                    p,
                                    match i18n::live() {
                                        Lang::ZhCn => format!("删除转发规则「{}」？", rule.name),
                                        Lang::En => {
                                            format!("Delete forwarding rule \"{}\"?", rule.name)
                                        }
                                    },
                                )
                                .flex_1()
                                .min_w_0(),
                            ),
                    )
                    .child(text(note, 13., p.text_2))
                    .child(
                        row()
                            .mt(px(2.))
                            .justify_end()
                            .gap(px(10.))
                            .child(
                                button("fwd-del-no", i18n::tr("取消", "Cancel"))
                                    .on_click(cx.listener(|this, _, window, cx| {
                                        this.close_forward_modal(window, cx)
                                    }))
                                    .build(p),
                            )
                            .child(
                                button("fwd-del-yes", i18n::tr("删除", "Delete"))
                                    .danger()
                                    .on_click(cx.listener(|this, _, window, cx| {
                                        this.confirm_delete_forward(window, cx)
                                    }))
                                    .build(p),
                            ),
                    )
            }
        };
        overlay(p, content)
    }
}
