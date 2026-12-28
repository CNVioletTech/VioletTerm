//! 新建和编辑连接：填表、检查、保存、测试连接；还有新建分组和给分组改名。

use super::{
    connect::{explain, login, resolve_proxy_target, target},
    proxy::ProxyModal,
    *,
};
use crate::{
    i18n::{self, Lang},
    rdp::{self, DISPLAY_OPTIONS},
    secret::Slot,
    serial::{self, BAUD_RATES, SerialPortInfo},
    store::{Auth, Protocol, RdpConfig, RdpDisplay, SerialConfig, SerialFlow, SerialParity},
};
use gpui::{PathPromptOptions, ScrollHandle};
use gpui_component::{IndexPath, select::{SelectEvent, SelectState}};
use std::time::Instant;

pub(super) type Choice = Entity<SelectState<Vec<SharedString>>>;

pub(super) struct Form {
    /// 正在改的那台；新建时是空。
    old: Option<Host>,
    pub protocol: Protocol,
    pub name: Entity<InputState>,
    pub addr: Entity<InputState>,
    pub port: Entity<InputState>,
    pub port_edited: bool,
    pub group: Choice,
    pub group_keys: Vec<String>,
    pub user: Entity<InputState>,
    pub auth: Choice,
    pub proxy: Choice,
    pub proxy_ids: Vec<Option<u64>>,
    pub proxy_sub: Subscription,
    pub proxy_modal: Option<ProxyModal>,
    pub password: Entity<InputState>,
    pub key_file: Entity<InputState>,
    pub passphrase: Entity<InputState>,
    pub serial_ports: Vec<SerialPortInfo>,
    pub serial_port_select: Choice,
    pub serial_port_sub: Subscription,
    pub serial_device: Entity<InputState>,
    pub serial_baud: Choice,
    pub serial_data_bits: Choice,
    pub serial_parity: Choice,
    pub serial_stop_bits: Choice,
    pub serial_flow: Choice,
    pub rdp_user: Entity<InputState>,
    pub rdp_password: Entity<InputState>,
    pub rdp_has_saved_pw: bool,
    pub rdp_clear_saved: bool,
    pub rdp_display: Choice,
    pub rdp_clipboard: bool,
    pub rdp_admin: bool,
    pub rdp_client_found: Option<&'static str>,
    pub remember: bool,
    pub advanced: bool,
    pub scroll: ScrollHandle,
    pub test: Option<Test>,
    pub error: Option<SharedString>,
    _events: Vec<Subscription>,
}

impl Form {
    pub fn uses_key(&self, cx: &App) -> bool {
        self.auth.read(cx).selected_index(cx).is_some_and(|at| at.row == 1)
    }

    pub fn selected_proxy_id(&self, cx: &App) -> Option<u64> {
        let row = self.proxy.read(cx).selected_index(cx)?.row;
        self.proxy_ids.get(row).copied().flatten()
    }

    pub fn editing(&self) -> bool {
        self.old.is_some()
    }

    pub fn read_serial_config(&self, cx: &App) -> SerialConfig {
        let baud = self
            .serial_baud
            .read(cx)
            .selected_index(cx)
            .and_then(|at| BAUD_RATES.get(at.row).copied())
            .unwrap_or(9600);
        let data_bits = match self.serial_data_bits.read(cx).selected_index(cx).map(|at| at.row) {
            Some(1) => 7,
            _ => 8,
        };
        let parity = match self.serial_parity.read(cx).selected_index(cx).map(|at| at.row) {
            Some(1) => SerialParity::Odd,
            Some(2) => SerialParity::Even,
            _ => SerialParity::None,
        };
        let stop_bits = match self.serial_stop_bits.read(cx).selected_index(cx).map(|at| at.row) {
            Some(1) => 2,
            _ => 1,
        };
        let flow = match self.serial_flow.read(cx).selected_index(cx).map(|at| at.row) {
            Some(1) => SerialFlow::RtsCts,
            Some(2) => SerialFlow::XonXoff,
            _ => SerialFlow::None,
        };
        SerialConfig {
            baud,
            data_bits,
            parity,
            stop_bits,
            flow,
        }
    }

    pub fn read_rdp_config(&self, cx: &App) -> RdpConfig {
        let display = self
            .rdp_display
            .read(cx)
            .selected_index(cx)
            .and_then(|at| DISPLAY_OPTIONS.get(at.row).copied())
            .unwrap_or(RdpDisplay::FullScreen);
        RdpConfig {
            display,
            clipboard: self.rdp_clipboard,
            admin_session: self.rdp_admin,
        }
    }

    /// 当前表单里的 RDP 目标端点是否仍对应编辑前已保存的那个钥匙串槽位（且未点“清除”）。
    pub fn rdp_slot_still_saved(&self, cx: &App) -> bool {
        if !self.rdp_has_saved_pw || self.rdp_clear_saved {
            return false;
        }
        let Some(old) = self.old.as_ref() else {
            return false;
        };
        if old.protocol != Protocol::Rdp || !old.remember {
            return false;
        }
        let addr = crate::store::normalize_addr(self.addr.read(cx).value().trim());
        let port = self
            .port
            .read(cx)
            .value()
            .trim()
            .parse::<u16>()
            .unwrap_or(0);
        let user = self.rdp_user.read(cx).value().trim().to_string();
        let probe = Host {
            addr,
            port,
            user,
            protocol: Protocol::Rdp,
            auth: Auth::Password,
            ..old.clone()
        };
        Slot::of(old) == Slot::of(&probe)
    }

    pub fn rdp_pw_placeholder(&self, cx: &App) -> &'static str {
        if self.rdp_slot_still_saved(cx) {
            i18n::tr("留空则保留已保存的密码", "Leave blank to keep saved password")
        } else {
            i18n::tr("可选，输入后仅存进系统钥匙串", "Optional, stored in OS keychain only")
        }
    }
}

/// 正在进行或刚做完的“测试连接”。弹窗一关或字段改动时立刻中止后台探测。
pub(super) struct Test {
    pub state: TestState,
    pub pending_key: Option<PendingKey>,
    pub server: String,
    /// 从什么时候开始算耗时。用户核对指纹花的时间不算。
    since: Instant,
    abort: Option<tokio::task::AbortHandle>,
    _events: Task<()>,
}

impl Drop for Test {
    fn drop(&mut self) {
        if let Some(handle) = self.abort.take() {
            handle.abort();
        }
    }
}

pub(super) enum TestState {
    Running,
    Passed(Duration),
    Failed(SharedString),
}

pub(super) struct AskGroup {
    /// 正在改名的分组；新建时是空。
    pub old: Option<String>,
    pub name: Entity<InputState>,
    pub error: Option<SharedString>,
    _enter: Subscription,
}

impl AppView {
    pub(super) fn choice(
        items: Vec<SharedString>,
        selected: usize,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Choice {
        cx.new(|cx| SelectState::new(items, Some(IndexPath::new(selected)), window, cx))
    }

    /// 不给主机就是新建。
    pub(super) fn open_form(
        &mut self,
        old: Option<Host>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let group_keys: Vec<String> =
            self.hosts.groups().into_iter().map(|(name, _)| name).collect();
        let groups: Vec<SharedString> = group_keys
            .iter()
            .map(|name| i18n::group_label(name).to_string().into())
            .collect();
        // 新建时，正在看哪个分组就默认放进哪个分组。
        let group = match (&old, &self.filter) {
            (Some(host), _) => host.group.clone(),
            (None, Filter::Group(name)) => name.clone(),
            _ => DEFAULT_GROUP.into(),
        };
        let group = group_keys.iter().position(|name| *name == group).unwrap_or(0);
        let get = |read: fn(&Host) -> String| old.as_ref().map(read).unwrap_or_default();
        let key = get(|host| match &host.auth {
            Auth::Key(path) => path.clone(),
            Auth::Password => String::new(),
        });
        let protocol = old.as_ref().map_or(Protocol::Ssh, |host| host.protocol);
        let port = match (&old, protocol) {
            (_, Protocol::Serial) => String::new(),
            (Some(host), _) if host.port > 0 => host.port.to_string(),
            _ => protocol.default_port().to_string(),
        };
        let port_edited = old.as_ref().is_some_and(|host| {
            host.protocol != Protocol::Serial
                && host.port > 0
                && host.port != host.protocol.default_port()
        });
        let (proxy_labels, proxy_ids) = self.proxy_options();
        let proxy_selected = old
            .as_ref()
            .and_then(|host| host.proxy_id)
            .and_then(|pid| proxy_ids.iter().position(|id| *id == Some(pid)))
            .unwrap_or(0);
        let proxy = Self::choice(proxy_labels, proxy_selected, window, cx);
        let proxy_sub = cx.subscribe(&proxy, |this, _, _: &SelectEvent<_>, cx| this.drop_test(cx));
        let has_proxy = proxy_selected > 0;

        let serial_cfg = old
            .as_ref()
            .and_then(|h| h.serial.clone())
            .unwrap_or_default();
        let serial_ports = if protocol == Protocol::Serial {
            serial::list_ports()
        } else {
            Vec::new()
        };
        let serial_initial_dev = if protocol == Protocol::Serial {
            old.as_ref().map(|h| h.addr.clone()).unwrap_or_else(|| {
                serial_ports.first().map(|p| p.path.clone()).unwrap_or_default()
            })
        } else {
            String::new()
        };
        let (sp_labels, sp_sel) = serial_select_options(&serial_ports, &serial_initial_dev);
        let serial_port_select =
            cx.new(|cx| SelectState::new(sp_labels, sp_sel.map(IndexPath::new), window, cx));
        let serial_port_sub = cx.subscribe_in(
            &serial_port_select,
            window,
            |this, _, _: &SelectEvent<_>, window, cx| this.pick_serial_port(window, cx),
        );
        let serial_hint = if cfg!(windows) {
            i18n::tr("例如 COM3", "e.g. COM3")
        } else {
            i18n::tr("例如 /dev/cu.usbserial-1410", "e.g. /dev/cu.usbserial-1410")
        };
        let serial_device = Self::input(serial_hint, &serial_initial_dev, false, window, cx);
        let baud_labels: Vec<SharedString> = BAUD_RATES.iter().map(|b| format!("{b} bps").into()).collect();
        let baud_sel = BAUD_RATES.iter().position(|&b| b == serial_cfg.baud).unwrap_or(0);
        let serial_baud = Self::choice(baud_labels, baud_sel, window, cx);
        let serial_data_bits = Self::choice(
            vec![
                i18n::tr("8 位", "8 bits").into(),
                i18n::tr("7 位", "7 bits").into(),
            ],
            usize::from(serial_cfg.data_bits == 7),
            window,
            cx,
        );
        let serial_parity = Self::choice(
            vec![
                SerialParity::None.label().into(),
                SerialParity::Odd.label().into(),
                SerialParity::Even.label().into(),
            ],
            match serial_cfg.parity {
                SerialParity::None => 0,
                SerialParity::Odd => 1,
                SerialParity::Even => 2,
            },
            window,
            cx,
        );
        let serial_stop_bits = Self::choice(
            vec![
                i18n::tr("1 位", "1 bit").into(),
                i18n::tr("2 位", "2 bits").into(),
            ],
            usize::from(serial_cfg.stop_bits == 2),
            window,
            cx,
        );
        let serial_flow = Self::choice(
            vec![
                SerialFlow::None.label().into(),
                SerialFlow::RtsCts.label().into(),
                SerialFlow::XonXoff.label().into(),
            ],
            match serial_cfg.flow {
                SerialFlow::None => 0,
                SerialFlow::RtsCts => 1,
                SerialFlow::XonXoff => 2,
            },
            window,
            cx,
        );
        let serial_non_default = protocol == Protocol::Serial
            && (serial_cfg.data_bits != 8
                || serial_cfg.parity != SerialParity::None
                || serial_cfg.stop_bits != 1
                || serial_cfg.flow != SerialFlow::None);

        let rdp_cfg = old.as_ref().and_then(|h| h.rdp.clone()).unwrap_or_default();
        let rdp_has_saved_pw = old
            .as_ref()
            .is_some_and(|h| h.protocol == Protocol::Rdp && h.remember);
        let rdp_user_initial = if protocol == Protocol::Rdp {
            get(|h| h.user.clone())
        } else {
            String::new()
        };
        let rdp_user = Self::input(
            i18n::tr(r"例如 Administrator 或 域\用户名", r"e.g. Administrator or DOMAIN\User"),
            &rdp_user_initial,
            false,
            window,
            cx,
        );
        let rdp_pw_hint = if rdp_has_saved_pw {
            i18n::tr("留空则保留已保存的密码", "Leave blank to keep saved password")
        } else {
            i18n::tr("可选，输入后仅存进系统钥匙串", "Optional, stored in OS keychain only")
        };
        let rdp_password = Self::input(rdp_pw_hint, "", true, window, cx);
        let rdp_display_labels: Vec<SharedString> =
            DISPLAY_OPTIONS.iter().map(|d| d.label().into()).collect();
        let rdp_display_sel = DISPLAY_OPTIONS
            .iter()
            .position(|&d| d == rdp_cfg.display)
            .unwrap_or(0);
        let rdp_display = Self::choice(rdp_display_labels, rdp_display_sel, window, cx);
        let rdp_client_found = if protocol == Protocol::Rdp {
            rdp::detect_client_fast().map(|c| c.name)
        } else {
            None
        };
        let rdp_non_default = protocol == Protocol::Rdp
            && (rdp_cfg.display != RdpDisplay::FullScreen
                || !rdp_cfg.clipboard
                || rdp_cfg.admin_session);

        let addr_initial = if protocol == Protocol::Serial {
            String::new()
        } else {
            get(|h| h.addr.clone())
        };
        let user_initial = if protocol == Protocol::Rdp {
            String::new()
        } else {
            get(|h| h.user.clone())
        };
        let port_placeholder = match protocol {
            Protocol::Telnet => "23",
            Protocol::Rdp => "3389",
            _ => "22",
        };
        let form = Form {
            protocol,
            name: Self::input(i18n::tr("给它起个名字", "Display name"), &get(|h| h.name.clone()), false, window, cx),
            addr: Self::input(
                i18n::tr("IP 或域名，比如 example.com", "IP or hostname, e.g. example.com"),
                &addr_initial,
                false,
                window,
                cx,
            ),
            port: Self::input(port_placeholder, &port, false, window, cx),
            port_edited,
            group: Self::choice(groups, group, window, cx),
            group_keys,
            user: Self::input(i18n::tr("登录用的用户名", "Login username"), &user_initial, false, window, cx),
            auth: Self::choice(
                vec![
                    i18n::tr("密码", "Password").into(),
                    i18n::tr("密钥文件", "Private Key").into(),
                ],
                !key.is_empty() as usize,
                window,
                cx,
            ),
            proxy,
            proxy_ids,
            proxy_sub,
            proxy_modal: None,
            password: Self::input(i18n::tr("登录密码", "Login password"), "", true, window, cx),
            passphrase: Self::input(
                i18n::tr("没设口令就空着", "Leave blank if unencrypted"),
                "",
                true,
                window,
                cx,
            ),
            serial_ports,
            serial_port_select,
            serial_port_sub,
            serial_device,
            serial_baud,
            serial_data_bits,
            serial_parity,
            serial_stop_bits,
            serial_flow,
            rdp_user,
            rdp_password,
            rdp_has_saved_pw,
            rdp_clear_saved: false,
            rdp_display,
            rdp_clipboard: rdp_cfg.clipboard,
            rdp_admin: rdp_cfg.admin_session,
            rdp_client_found,
            remember: old.as_ref().is_none_or(|host| host.remember),
            advanced: !key.is_empty() || has_proxy || serial_non_default || rdp_non_default,
            scroll: ScrollHandle::new(),
            key_file: Self::input(i18n::tr("私钥文件的位置", "Path to private key"), &key, false, window, cx),
            test: None,
            error: None,
            old,
            _events: Vec::new(),
        };
        let inputs = [
            &form.name,
            &form.addr,
            &form.port,
            &form.user,
            &form.password,
            &form.key_file,
            &form.passphrase,
            &form.serial_device,
            &form.rdp_user,
            &form.rdp_password,
        ];
        let mut _events: Vec<_> = inputs
            .into_iter()
            .enumerate()
            .map(|(idx, input)| {
                let is_addr = idx == 1;
                let is_port = idx == 2;
                let is_rdp_user = idx == 8;
                let is_rdp_pw = idx == 9;
                cx.subscribe_in(input, window, move |this, _, event: &InputEvent, window, cx| {
                    match event {
                        InputEvent::PressEnter { .. } => this.submit_form(true, window, cx),
                        // 改过以后，刚才的测试结果就不算数了。
                        InputEvent::Change => {
                            if is_port
                                && let Some(Dialog::Form(f)) = &mut this.dialog
                            {
                                let v = f.port.read(cx).value().trim().to_string();
                                let def = f.protocol.default_port();
                                f.port_edited = !v.is_empty() && v != def.to_string();
                            }
                            if is_rdp_pw
                                && let Some(Dialog::Form(f)) = &mut this.dialog
                                && !f.rdp_password.read(cx).value().is_empty()
                            {
                                f.rdp_clear_saved = false;
                            }
                            if is_addr || is_port || is_rdp_user || is_rdp_pw {
                                this.sync_rdp_pw_placeholder(window, cx);
                            }
                            this.drop_test(cx);
                        }
                        _ => {}
                    }
                })
            })
            .collect();
        for ch in [
            &form.auth,
            &form.serial_baud,
            &form.serial_data_bits,
            &form.serial_parity,
            &form.serial_stop_bits,
            &form.serial_flow,
            &form.rdp_display,
        ] {
            _events.push(cx.subscribe(ch, |this, _, _: &SelectEvent<_>, cx| this.drop_test(cx)));
        }
        self.unlocking = None;
        form.name.update(cx, |input, cx| input.focus(window, cx));
        self.dialog = Some(Dialog::Form(Form { _events, ..form }));
        cx.notify();
    }

    pub(super) fn drop_test(&mut self, cx: &mut Context<Self>) {
        if let Some(Dialog::Form(form)) = &mut self.dialog {
            form.test = None;
            cx.notify();
        }
    }

    pub(super) fn edit_form(&mut self, cx: &mut Context<Self>, edit: impl FnOnce(&mut Form)) {
        if let Some(Dialog::Form(form)) = &mut self.dialog {
            edit(form);
            cx.notify();
        }
    }

    pub(super) fn switch_form_protocol(
        &mut self,
        next: Protocol,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(Dialog::Form(form)) = &mut self.dialog else {
            return;
        };
        if form.protocol == next {
            return;
        }
        form.protocol = next;
        form.test = None;
        form.error = None;
        if next == Protocol::Serial {
            form.port_edited = false;
            self.refresh_serial_ports(window, cx);
            return;
        }
        // 只要用户没手改过端口（或刚从 Serial 切过来端口为空），就自动填新协议的默认端口，并同步占位提示。
        let next_def = next.default_port();
        if next_def > 0 {
            let def_str = next_def.to_string();
            form.port
                .update(cx, |s, cx| s.set_placeholder(def_str.clone(), window, cx));
            let cur_port = form.port.read(cx).value().trim().to_string();
            if cur_port.is_empty() || !form.port_edited {
                form.port
                    .update(cx, |s, cx| s.set_value(def_str, window, cx));
                form.port_edited = false;
            }
        }
        if next == Protocol::Rdp {
            form.rdp_client_found = rdp::detect_client_fast().map(|c| c.name);
            if form.remember {
                form.rdp_clear_saved = false;
            }
            self.sync_rdp_pw_placeholder(window, cx);
        }
        cx.notify();
    }

    pub(super) fn sync_rdp_pw_placeholder(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(Dialog::Form(form)) = &self.dialog else {
            return;
        };
        let hint = form.rdp_pw_placeholder(cx);
        form.rdp_password
            .update(cx, |s, cx| s.set_placeholder(hint, window, cx));
    }

    pub(super) fn clear_rdp_saved_password(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let pw = match &mut self.dialog {
            Some(Dialog::Form(form)) => {
                form.rdp_clear_saved = true;
                form.remember = false;
                form.rdp_password.clone()
            }
            _ => return,
        };
        pw.update(cx, |input, cx| input.set_value("", window, cx));
        self.sync_rdp_pw_placeholder(window, cx);
        cx.notify();
    }

    pub(super) fn refresh_serial_ports(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let ports = serial::list_ports();
        let cur_dev = match &self.dialog {
            Some(Dialog::Form(form)) => form.serial_device.read(cx).value().trim().to_string(),
            _ => return,
        };
        let fill_first = cur_dev
            .is_empty()
            .then(|| ports.first().map(|p| p.path.clone()))
            .flatten();
        let effective = fill_first.as_deref().unwrap_or(&cur_dev);
        let (labels, selected) = serial_select_options(&ports, effective);
        let select =
            cx.new(|cx| SelectState::new(labels, selected.map(IndexPath::new), window, cx));
        let sub = cx.subscribe_in(&select, window, |this, _, _: &SelectEvent<_>, window, cx| {
            this.pick_serial_port(window, cx)
        });
        if let Some(Dialog::Form(form)) = &mut self.dialog {
            form.serial_ports = ports;
            form.serial_port_select = select;
            form.serial_port_sub = sub;
            form.test = None;
            if let Some(first) = fill_first {
                form.serial_device
                    .update(cx, |s, cx| s.set_value(first, window, cx));
            }
        }
        cx.notify();
    }

    fn pick_serial_port(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let chosen = match &self.dialog {
            Some(Dialog::Form(form)) => form
                .serial_port_select
                .read(cx)
                .selected_index(cx)
                .and_then(|at| form.serial_ports.get(at.row))
                .map(|p| p.path.clone()),
            _ => None,
        };
        if let Some(path) = chosen
            && let Some(Dialog::Form(form)) = &self.dialog
        {
            let dev = form.serial_device.clone();
            dev.update(cx, |s, cx| s.set_value(path, window, cx));
            self.drop_test(cx);
        }
    }

    /// 读出填好的主机和密码（或口令）。没填对就说哪里不对。
    fn read_form(&self, form: &Form, cx: &App) -> Result<(Host, String), String> {
        let read = |input: &Entity<InputState>| input.read(cx).value().trim().to_string();
        let or = |text: String, other: &str| if text.is_empty() { other.to_string() } else { text };
        let group = form
            .group
            .read(cx)
            .selected_index(cx)
            .and_then(|at| form.group_keys.get(at.row).cloned())
            .unwrap_or_else(|| DEFAULT_GROUP.into());

        if form.protocol == Protocol::Serial {
            let device = serial::validate_device_path(&read(&form.serial_device))?;
            let mut serial_cfg = form.read_serial_config(cx);
            serial_cfg.sanitize();
            let host = Host {
                id: form.old.as_ref().map_or(0, |old| old.id),
                name: or(read(&form.name), &device),
                addr: device,
                port: 0,
                user: String::new(),
                group,
                protocol: Protocol::Serial,
                proxy_id: None,
                auth: Auth::Password,
                serial: Some(serial_cfg),
                rdp: None,
                remember: false,
                last: form.old.as_ref().and_then(|old| old.last),
            };
            return Ok((host, String::new()));
        }

        let addr = crate::store::normalize_addr(&read(&form.addr));
        if addr.is_empty() || addr.chars().any(|c| c.is_whitespace() || c.is_control()) {
            return Err(i18n::tr("服务器地址没填对", "Invalid host address").into());
        }
        let port = read(&form.port)
            .parse::<u16>()
            .ok()
            .filter(|port| *port > 0)
            .ok_or_else(|| {
                i18n::tr("端口要填 1 到 65535 的数字", "Port must be between 1 and 65535").to_string()
            })?;

        if form.protocol == Protocol::Rdp {
            let (addr, user) = rdp::validate_rdp_fields(&addr, port, &read(&form.rdp_user))?;
            let rdp_cfg = form.read_rdp_config(cx);
            let secret = form.rdp_password.read(cx).value().to_string();
            let host = Host {
                id: form.old.as_ref().map_or(0, |old| old.id),
                name: or(read(&form.name), &addr),
                addr,
                port,
                user,
                group,
                protocol: Protocol::Rdp,
                proxy_id: None,
                auth: Auth::Password,
                serial: None,
                rdp: Some(rdp_cfg),
                remember: form.remember && !form.rdp_clear_saved,
                last: form.old.as_ref().and_then(|old| old.last),
            };
            return Ok((host, secret));
        }

        if form.protocol == Protocol::Telnet {
            let host = Host {
                id: form.old.as_ref().map_or(0, |old| old.id),
                name: or(read(&form.name), &addr),
                addr,
                port,
                user: String::new(),
                group,
                protocol: Protocol::Telnet,
                proxy_id: form.selected_proxy_id(cx),
                auth: Auth::Password,
                serial: None,
                rdp: None,
                remember: false,
                last: form.old.as_ref().and_then(|old| old.last),
            };
            return Ok((host, String::new()));
        }

        let user = read(&form.user);
        if user.is_empty() {
            return Err(i18n::tr("用户名没填", "Username is required").into());
        }
        let (auth, secret) = if form.uses_key(cx) {
            let path = read(&form.key_file);
            if path.is_empty() {
                return Err(i18n::tr("密钥文件没选", "Please select a private key file").into());
            }
            (Auth::Key(path), &form.passphrase)
        } else {
            (Auth::Password, &form.password)
        };
        let host = Host {
            id: form.old.as_ref().map_or(0, |old| old.id),
            name: or(read(&form.name), &addr),
            addr,
            port,
            user,
            group,
            protocol: form.protocol,
            proxy_id: form.selected_proxy_id(cx),
            auth,
            serial: None,
            rdp: None,
            remember: form.remember,
            last: form.old.as_ref().and_then(|old| old.last),
        };
        Ok((host, secret.read(cx).value().to_string()))
    }

    pub(super) fn submit_form(&mut self, connect: bool, window: &mut Window, cx: &mut Context<Self>) {
        let Some(Dialog::Form(form)) = &self.dialog else {
            return;
        };
        if form.proxy_modal.is_some() {
            return;
        }
        let old = form.old.clone();
        let clear_saved = form.rdp_clear_saved;
        let read = self.read_form(form, cx);
        let saved = read.and_then(|(mut host, secret)| {
            let needs_ssh_pw = matches!(host.protocol, Protocol::Ssh | Protocol::Sftp)
                && host.auth == Auth::Password;
            let same_slot = old.as_ref().is_some_and(|old| {
                old.remember && host.remember && Slot::of(old) == Slot::of(&host)
            });
            if host.protocol == Protocol::Rdp && secret.is_empty() {
                // RDP 密码可选：新建不填密码或改了端点/点了清除时，不虚标“已记住密码”。
                host.remember = same_slot && !clear_saved;
            }
            if connect && secret.is_empty() && needs_ssh_pw && !same_slot {
                return Err(i18n::tr("密码没填", "Password is required").into());
            }
            if let Some(why) = &self.broken {
                return Err(match i18n::live() {
                    Lang::ZhCn => format!("现在不能保存：{why}"),
                    Lang::En => format!("Cannot save right now: {why}"),
                });
            }
            let host = self.hosts.put(host).map_err(|err| match i18n::live() {
                Lang::ZhCn => format!("没存下来：{err}"),
                Lang::En => format!("Failed to save: {err}"),
            })?;
            Ok((host, secret))
        });
        let (host, secret) = match saved {
            Ok(saved) => saved,
            Err(problem) => return self.edit_form(cx, |form| form.error = Some(problem.into())),
        };
        self.dialog = None;
        let endpoint_changed = old.as_ref().is_some_and(|old| {
            old.protocol != host.protocol
                || old.addr != host.addr
                || old.port != host.port
                || old.user != host.user
                || old.proxy_id != host.proxy_id
        });
        if host.protocol != Protocol::Ssh || endpoint_changed {
            self.stop_forwards_for_host(host.id, cx);
        }
        // 改了地址、用户名或者不再记住：旧的那份密码没用了。
        if let Some(old) = old.filter(|old| old.remember)
            && (!host.remember || Slot::of(&old) != Slot::of(&host))
        {
            self.forget(Slot::of(&old), window, cx);
        }
        if host.protocol == Protocol::Rdp {
            if host.remember && !secret.is_empty() {
                self.keep_saved(Slot::of(&host), secret.clone(), window, cx);
            }
            if connect {
                self.launch_rdp(host, (!secret.is_empty()).then_some(secret), window, cx);
            } else {
                self.show(self.active, window, cx);
            }
            cx.notify();
            return;
        }
        match (connect, secret.is_empty()) {
            (true, true) => self.start(host, window, cx),
            (true, false) => {
                let keep = host.remember.then(|| secret.clone());
                let login = login(&host, secret);
                self.connect(host, login, keep, window, cx);
            }
            (false, empty) => {
                if host.remember && !empty {
                    self.keep_saved(Slot::of(&host), secret, window, cx);
                }
                self.show(self.active, window, cx);
            }
        }
        cx.notify();
    }

    pub(super) fn choose_key_file(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let chosen = cx.prompt_for_paths(PathPromptOptions {
            files: true,
            directories: false,
            multiple: false,
            prompt: None,
        });
        cx.spawn_in(window, async move |this, cx| {
            let Ok(Ok(Some(paths))) = chosen.await else {
                return;
            };
            let Some(path) = paths.first().map(|path| path.display().to_string()) else {
                return;
            };
            let _ = this.update_in(cx, |this, window, cx| {
                if let Some(Dialog::Form(form)) = &this.dialog {
                    let input = form.key_file.clone();
                    input.update(cx, |input, cx| input.set_value(path, window, cx));
                    this.drop_test(cx);
                }
            });
        })
        .detach();
    }

    /// 用表里现在填的内容试一次，不保存。编辑时密码空着，就用钥匙串里那份。
    pub(super) fn run_test(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(Dialog::Form(form)) = &self.dialog else {
            return;
        };
        if form.proxy_modal.is_some() {
            return;
        }
        let (host, secret) = match self.read_form(form, cx) {
            Ok(read) => read,
            Err(why) => return self.edit_form(cx, |form| form.error = Some(why.into())),
        };
        if host.protocol == Protocol::Rdp {
            let addr = host.addr.clone();
            let port = host.port;
            let server = format!("{addr}:{port}");
            let (abort, rx) = rdp::test_spawn(addr, port);
            let _events = cx.spawn_in(window, async move |this, cx| {
                let Ok(res) = rx.await else {
                    return;
                };
                let _ = this.update(cx, |this, cx| {
                    this.edit_form(cx, |form| {
                        let Some(test) = &mut form.test else { return };
                        test.abort = None;
                        match res {
                            Ok(()) => test.state = TestState::Passed(test.since.elapsed()),
                            Err(why) => {
                                test.state = TestState::Failed(why.into());
                                form.scroll.scroll_to_bottom();
                            }
                        }
                    })
                });
            });
            self.edit_form(cx, |form| {
                form.error = None;
                form.test = Some(Test {
                    state: TestState::Running,
                    pending_key: None,
                    server,
                    since: Instant::now(),
                    abort: Some(abort),
                    _events,
                });
            });
            return;
        }
        if host.protocol == Protocol::Serial {
            let dev = host.addr.clone();
            let cfg = host.serial.clone().unwrap_or_default();
            let server = dev.clone();
            let testing = cx.background_executor().spawn(async move { serial::test(dev, cfg) });
            let _events = cx.spawn_in(window, async move |this, cx| {
                let res = testing.await;
                let _ = this.update(cx, |this, cx| {
                    this.edit_form(cx, |form| {
                        let Some(test) = &mut form.test else { return };
                        match res {
                            Ok(()) => test.state = TestState::Passed(test.since.elapsed()),
                            Err(why) => {
                                test.state = TestState::Failed(why.into());
                                form.scroll.scroll_to_bottom();
                            }
                        }
                    })
                });
            });
            self.edit_form(cx, |form| {
                form.error = None;
                form.test = Some(Test {
                    state: TestState::Running,
                    pending_key: None,
                    server,
                    since: Instant::now(),
                    abort: None,
                    _events,
                });
            });
            return;
        }
        let needs_ssh_pw = matches!(host.protocol, Protocol::Ssh | Protocol::Sftp)
            && host.auth == Auth::Password;
        let slot = form
            .old
            .as_ref()
            .filter(|old| secret.is_empty() && old.remember && matches!(old.protocol, Protocol::Ssh | Protocol::Sftp))
            .map(Slot::of)
            .filter(|slot| *slot == Slot::of(&host));
        if secret.is_empty() && slot.is_none() && needs_ssh_pw {
            return self.edit_form(cx, |form| {
                form.error = Some(i18n::tr("密码没填", "Password is required").into())
            });
        }
        let proxy_cfg = host.proxy_id.and_then(|pid| self.hosts.proxy(pid).cloned());
        let reading = cx.background_executor().spawn(async move {
            let secret = slot.and_then(|slot| slot.read().ok().flatten()).unwrap_or(secret);
            let proxy = resolve_proxy_target(proxy_cfg);
            (secret, proxy)
        });
        let known = self.known.clone();
        let server = format!("{}:{}", host.addr, host.port);
        let _events = cx.spawn_in(window, async move |this, cx| {
            let (secret, proxy) = reading.await;
            let proxy = match proxy {
                Ok(proxy) => proxy,
                Err(why) => {
                    let (title, detail) = explain(&why);
                    let _ = this.update(cx, |this, cx| {
                        this.edit_form(cx, |form| {
                            if let Some(test) = &mut form.test {
                                test.pending_key = None;
                                test.state = TestState::Failed(
                                    match i18n::live() {
                                        Lang::ZhCn => format!("{title}：{detail}"),
                                        Lang::En => format!("{title}: {detail}"),
                                    }
                                    .into(),
                                );
                                form.scroll.scroll_to_bottom();
                            }
                        })
                    });
                    return;
                }
            };
            // 读钥匙串时系统可能弹窗，等用户点“允许”的时间不算。
            let _ = this.update(cx, |this, cx| {
                this.edit_form(cx, |form| {
                    form.test.iter_mut().for_each(|test| test.since = Instant::now())
                })
            });
            let (events, mut events_rx) = ui_mpsc::unbounded();
            if host.protocol == Protocol::Telnet {
                crate::telnet::test(
                    crate::telnet::TelnetTarget {
                        addr: host.addr.clone(),
                        port: host.port,
                        proxy,
                    },
                    events,
                );
            } else {
                let login = login(&host, secret);
                ssh::test(host.protocol, target(&host, proxy), login, known, events);
            }
            while let Some(event) = events_rx.next().await {
                let alive = this.update(cx, |this, cx| {
                    this.edit_form(cx, |form| {
                        let Some(test) = &mut form.test else { return };
                        match event {
                            Event::ConfirmKey(pending) => test.pending_key = Some(pending),
                            Event::Connected(_) | Event::StreamConnected => {
                                test.state = TestState::Passed(test.since.elapsed())
                            }
                            Event::Failed(why) => {
                                let (title, detail) = explain(&why);
                                test.pending_key = None;
                                test.state = TestState::Failed(
                                    match i18n::live() {
                                        Lang::ZhCn => format!("{title}：{detail}"),
                                        Lang::En => format!("{title}: {detail}"),
                                    }
                                    .into(),
                                );
                                // 原因可能有好几行，滚下去才看得全。
                                form.scroll.scroll_to_bottom();
                            }
                            Event::Closed | Event::Wakeup | Event::LocalStarted(_) => {}
                        }
                    })
                });
                if alive.is_err() {
                    break;
                }
            }
        });
        self.edit_form(cx, |form| {
            form.error = None;
            form.test = Some(Test {
                state: TestState::Running,
                pending_key: None,
                server,
                since: Instant::now(),
                abort: None,
                _events,
            });
        });
    }

    pub(super) fn answer_test_key(&mut self, trust: bool, cx: &mut Context<Self>) {
        self.edit_form(cx, |form| {
            if let Some(test) = &mut form.test
                && let Some(pending) = test.pending_key.take()
            {
                test.since = Instant::now();
                let _ = pending.reply.send(trust);
            }
        });
    }

    /// 不给旧名字就是新建分组。
    pub(super) fn ask_group(
        &mut self,
        old: Option<String>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let name = Self::input(
            i18n::tr("分组名称", "Group name"),
            old.as_deref().unwrap_or(""),
            false,
            window,
            cx,
        );
        name.update(cx, |input, cx| {
            input.focus(window, cx);
            input.select_all(window, cx);
        });
        let _enter = cx.subscribe_in(&name, window, |this, _, event: &InputEvent, window, cx| {
            if matches!(event, InputEvent::PressEnter { .. }) {
                this.submit_group(window, cx);
            }
        });
        self.dialog = Some(Dialog::Group(AskGroup { old, name, error: None, _enter }));
        cx.notify();
    }

    pub(super) fn submit_group(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(Dialog::Group(ask)) = &mut self.dialog else {
            return;
        };
        let name = ask.name.read(cx).value().trim().to_string();
        let old = ask.old.clone();
        let problem = if name.is_empty() {
            Some(i18n::tr("名称没填", "Group name is required").to_string())
        } else if old.as_ref() == Some(&name) {
            None
        } else if i18n::is_reserved_default_group(&name) {
            Some(i18n::tr("不能使用默认分组名称", "Cannot use the default group name").to_string())
        } else if let Some(why) = &self.broken {
            Some(match i18n::live() {
                Lang::ZhCn => format!("现在不能保存：{why}"),
                Lang::En => format!("Cannot save right now: {why}"),
            })
        } else {
            let done = match &old {
                Some(old) => self.hosts.rename_group(old, &name),
                None => self.hosts.add_group(&name),
            };
            match done {
                Ok(true) => None,
                Ok(false) => Some(i18n::tr("已经有同名的分组", "A group with that name already exists").to_string()),
                Err(err) => Some(match i18n::live() {
                    Lang::ZhCn => format!("没存下来：{err}"),
                    Lang::En => format!("Failed to save: {err}"),
                }),
            }
        };
        match problem {
            Some(problem) => ask.error = Some(problem.into()),
            None => {
                match old {
                    // 改名：正在看的、展开着的都跟着换成新名字。
                    Some(old) => {
                        if self.unfolded.remove(&old) {
                            self.unfolded.insert(name.clone());
                        }
                        if self.filter == Filter::Group(old) {
                            self.filter = Filter::Group(name);
                        }
                    }
                    None => self.filter = Filter::Group(name),
                }
                self.close_dialog(window, cx);
            }
        }
        cx.notify();
    }
}

fn serial_select_options(
    ports: &[SerialPortInfo],
    current: &str,
) -> (Vec<SharedString>, Option<usize>) {
    if ports.is_empty() {
        return (
            vec![i18n::tr(
                "未检测到串口设备（可在下方手动填写）",
                "No serial ports detected (enter path below)",
            )
            .into()],
            Some(0),
        );
    }
    let labels: Vec<SharedString> = ports.iter().map(|p| p.label.clone().into()).collect();
    // 只有当前路径真的在检测到列表里才高亮选中，避免假选中别的设备导致点击无反应。
    let sel = ports
        .iter()
        .position(|p| p.path.eq_ignore_ascii_case(current));
    (labels, sel)
}
