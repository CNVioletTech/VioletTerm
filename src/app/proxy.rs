//! 代理配置子弹窗（叠在新建/编辑连接弹窗上面）：添加、编辑和删除 SOCKS5 / HTTP 代理。
//! 代理密码只存系统钥匙串，不写进配置文件；写完或删完钥匙串再关弹窗，避免随后立刻连接时读到旧状态。

use super::{
    dialogs::{field, problem, title},
    form::Choice,
    *,
};
use crate::{
    copy,
    i18n::{self, Lang},
    secret::Slot,
    store::{Proxy, ProxyKind, normalize_addr},
    theme,
};
use gpui::{AnyElement, KeyDownEvent};
use gpui_component::select::{Select, SelectEvent};

pub(super) struct ProxyForm {
    pub old: Option<Proxy>,
    pub name: Entity<InputState>,
    pub addr: Entity<InputState>,
    pub port: Entity<InputState>,
    pub kind: Choice,
    pub user: Entity<InputState>,
    pub password: Entity<InputState>,
    pub saving: bool,
    pub error: Option<SharedString>,
    _save: Option<Task<()>>,
    _events: Vec<Subscription>,
}

impl ProxyForm {
    fn selected_kind(&self, cx: &App) -> ProxyKind {
        match self.kind.read(cx).selected_index(cx).map(|at| at.row) {
            Some(1) => ProxyKind::Http,
            _ => ProxyKind::Socks5,
        }
    }

    fn inputs(&self) -> [Entity<InputState>; 5] {
        [
            self.name.clone(),
            self.addr.clone(),
            self.port.clone(),
            self.user.clone(),
            self.password.clone(),
        ]
    }
}

pub(super) struct DeleteProxyConfirm {
    pub proxy: Proxy,
    pub used_by: usize,
    pub deleting: bool,
    _delete: Option<Task<()>>,
}

pub(super) enum ProxyModal {
    Edit(ProxyForm),
    Delete(DeleteProxyConfirm),
}

impl AppView {
    /// 生成主机表单里“代理”下拉框的选项与对应的代理编号。
    pub(super) fn proxy_options(&self) -> (Vec<SharedString>, Vec<Option<u64>>) {
        let mut labels: Vec<SharedString> = vec![i18n::tr("不使用代理", "No Proxy").into()];
        let mut ids: Vec<Option<u64>> = vec![None];
        for proxy in self.hosts.proxies() {
            let label = match i18n::live() {
                Lang::ZhCn => format!(
                    "{}（{} · {}:{}）",
                    proxy.name,
                    proxy.kind.label(),
                    proxy.addr,
                    proxy.port
                ),
                Lang::En => format!(
                    "{} ({} · {}:{})",
                    proxy.name,
                    proxy.kind.label(),
                    proxy.addr,
                    proxy.port
                ),
            };
            labels.push(label.into());
            ids.push(Some(proxy.id));
        }
        (labels, ids)
    }

    /// 刷新当前打开的主机表单里的代理下拉列表，并选中指定的代理。
    fn sync_form_proxies(
        &mut self,
        pick: Option<u64>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let (labels, ids) = self.proxy_options();
        let selected = pick
            .and_then(|pid| ids.iter().position(|id| *id == Some(pid)))
            .unwrap_or(0);
        let choice = Self::choice(labels, selected, window, cx);
        let sub = cx.subscribe(&choice, |this, _, _: &SelectEvent<_>, cx| this.drop_test(cx));
        self.edit_form(cx, |form| {
            form.proxy = choice;
            form.proxy_ids = ids;
            form.proxy_sub = sub;
            form.test = None;
        });
    }

    pub(super) fn open_proxy_form(
        &mut self,
        old: Option<Proxy>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let port = old.as_ref().map_or(1080, |p| p.port).to_string();
        let kind_index = old.as_ref().map_or(0, |p| usize::from(p.kind == ProxyKind::Http));
        let pwd_hint = if old.as_ref().is_some_and(|p| p.has_password) {
            i18n::tr("留空保持原密码", "Leave blank to keep existing password")
        } else {
            i18n::tr("代理密码（可选）", "Proxy password (optional)")
        };
        let name = Self::input(
            i18n::tr("比如：办公网络", "e.g. Office Network"),
            old.as_ref().map_or("", |p| p.name.as_str()),
            false,
            window,
            cx,
        );
        let addr = Self::input(
            "127.0.0.1",
            old.as_ref().map_or("", |p| p.addr.as_str()),
            false,
            window,
            cx,
        );
        let port = Self::input("1080", &port, false, window, cx);
        let kind = Self::choice(vec!["SOCKS5".into(), "HTTP".into()], kind_index, window, cx);
        let user = Self::input(
            i18n::tr("用户名（可选）", "Username (optional)"),
            old.as_ref().map_or("", |p| p.user.as_str()),
            false,
            window,
            cx,
        );
        let password = Self::input(pwd_hint, "", true, window, cx);

        let inputs = [&name, &addr, &port, &user, &password];
        let _events: Vec<_> = inputs
            .into_iter()
            .map(|input| {
                cx.subscribe_in(input, window, |this, _, event: &InputEvent, window, cx| {
                    if matches!(event, InputEvent::PressEnter { .. }) {
                        this.submit_proxy_form(window, cx);
                    }
                })
            })
            .collect();
        name.update(cx, |input, cx| input.focus(window, cx));
        self.edit_form(cx, |form| {
            // 停掉正在跑的测试连接，免得中途弹出核对指纹遮在下面。
            form.test = None;
            form.proxy_modal = Some(ProxyModal::Edit(ProxyForm {
                old,
                name,
                addr,
                port,
                kind,
                user,
                password,
                saving: false,
                error: None,
                _save: None,
                _events,
            }));
        });
    }

    pub(super) fn ask_delete_proxy(
        &mut self,
        id: u64,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(proxy) = self.hosts.proxy(id).cloned() else {
            return;
        };
        let used_by = self.hosts.hosts_using_proxy(id);
        self.edit_form(cx, |form| {
            form.test = None;
            form.proxy_modal = Some(ProxyModal::Delete(DeleteProxyConfirm {
                proxy,
                used_by,
                deleting: false,
                _delete: None,
            }));
        });
        window.focus(&self.dialog_focus, cx);
    }

    pub(super) fn close_proxy_modal(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.edit_form(cx, |form| form.proxy_modal = None);
        window.focus(&self.dialog_focus, cx);
    }

    fn set_proxy_error(&mut self, msg: impl Into<SharedString>, cx: &mut Context<Self>) {
        let msg = msg.into();
        self.edit_form(cx, |form| {
            if let Some(ProxyModal::Edit(pf)) = &mut form.proxy_modal {
                pf.saving = false;
                pf._save = None;
                pf.error = Some(msg);
            }
        });
    }

    pub(super) fn submit_proxy_form(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let parsed = match &self.dialog {
            Some(Dialog::Form(form)) => match &form.proxy_modal {
                Some(ProxyModal::Edit(pf)) => {
                    if pf.saving {
                        return;
                    }
                    let read = |input: &Entity<InputState>| input.read(cx).value().trim().to_string();
                    let addr = normalize_addr(&read(&pf.addr));
                    let port_str = read(&pf.port);
                    let user = read(&pf.user);
                    let password = pf.password.read(cx).value().to_string();
                    let kind = pf.selected_kind(cx);
                    let name = read(&pf.name);
                    let old = pf.old.clone();
                    if addr.is_empty() || addr.chars().any(|c| c.is_whitespace() || c.is_control()) {
                        Err(i18n::tr("代理地址没填对", "Enter a valid proxy address"))
                    } else if let Some(port) = port_str.parse::<u16>().ok().filter(|p| *p > 0) {
                        if user.is_empty() && !password.is_empty() {
                            Err(i18n::tr(
                                "填了代理密码，用户名也要填",
                                "Username is required when a proxy password is set",
                            ))
                        } else if kind == ProxyKind::Http && user.contains(':') {
                            Err(i18n::tr(
                                "HTTP 代理的用户名里不能带冒号",
                                "HTTP proxy username cannot contain ':'",
                            ))
                        } else if kind == ProxyKind::Socks5
                            && (user.len() > 255 || password.len() > 255)
                        {
                            Err(i18n::tr(
                                "SOCKS5 代理用户名和密码最长 255 字节",
                                "SOCKS5 username and password must be at most 255 bytes",
                            ))
                        } else if user.chars().any(char::is_control)
                            || password.chars().any(char::is_control)
                        {
                            Err(i18n::tr(
                                "代理用户名或密码里有非法控制字符",
                                "Proxy username or password contains invalid control characters",
                            ))
                        } else {
                            let label = if name.is_empty() {
                                format!("{addr}:{port}")
                            } else {
                                name
                            };
                            Ok((old, label, kind, addr, port, user, password))
                        }
                    } else {
                        Err(i18n::tr(
                            "代理端口要填 1 到 65535 的数字",
                            "Proxy port must be a number between 1 and 65535",
                        ))
                    }
                }
                _ => return,
            },
            _ => return,
        };

        let (old, name, kind, addr, port, user, password) = match parsed {
            Ok(data) => data,
            Err(why) => return self.set_proxy_error(why, cx),
        };

        if let Some(why) = &self.broken {
            return self.set_proxy_error(
                match i18n::live() {
                    Lang::ZhCn => format!("现在不能保存：{why}"),
                    Lang::En => format!("Cannot save right now: {why}"),
                },
                cx,
            );
        }

        let probe = Proxy {
            id: old.as_ref().map_or(0, |p| p.id),
            name,
            kind,
            addr,
            port,
            user: user.clone(),
            has_password: false,
        };
        let same_slot = old
            .as_ref()
            .is_some_and(|o| o.has_password && !user.is_empty() && Slot::of_proxy(o) == Slot::of_proxy(&probe));
        // 安全起见，改了代理类型/地址/端口/用户名时不把旧密码自动搬去新地址；
        // 但也不静默把密码删掉，明确提示用户重输密码。
        if old.as_ref().is_some_and(|o| o.has_password)
            && !user.is_empty()
            && password.is_empty()
            && !same_slot
        {
            return self.set_proxy_error(
                i18n::tr(
                    "修改了代理类型、地址、端口或用户名，请重新输入代理密码",
                    "Proxy type, address, port, or username changed — please re-enter the password",
                ),
                cx,
            );
        }
        let has_password = !user.is_empty() && (!password.is_empty() || same_slot);
        let to_save = Proxy { has_password, ..probe };

        // 需要往系统钥匙串写密码时，先等钥匙串写成功再落盘并关子弹窗，
        // 避免保存完立刻点“测试连接”或“保存并连接”读不到刚写的密码。
        if !password.is_empty() && to_save.has_password {
            let slot = Slot::of_proxy(&to_save);
            let writing = cx.background_executor().spawn(async move { slot.write(&password) });
            let task = cx.spawn_in(window, async move |this, cx| {
                let res = writing.await;
                let _ = this.update_in(cx, |this, window, cx| match res {
                    Ok(()) => this.finish_save_proxy(old, to_save, window, cx),
                    Err(err) => {
                        this.set_proxy_error(
                            match i18n::live() {
                                Lang::ZhCn => format!("代理密码没存进系统钥匙串：{err}"),
                                Lang::En => {
                                    format!("Failed to save proxy password to keychain: {err}")
                                }
                            },
                            cx,
                        );
                    }
                });
            });
            self.edit_form(cx, |form| {
                if let Some(ProxyModal::Edit(pf)) = &mut form.proxy_modal {
                    pf.saving = true;
                    pf.error = None;
                    pf._save = Some(task);
                }
            });
            return;
        }

        self.finish_save_proxy(old, to_save, window, cx);
    }

    fn finish_save_proxy(
        &mut self,
        old: Option<Proxy>,
        to_save: Proxy,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let saved = match self.hosts.put_proxy(to_save) {
            Ok(saved) => saved,
            Err(err) => {
                return self.set_proxy_error(
                    match i18n::live() {
                        Lang::ZhCn => format!("没存下来：{err}"),
                        Lang::En => format!("Failed to save: {err}"),
                    },
                    cx,
                );
            }
        };

        // 如果旧代理有密码但改了地址/端口/类型/用户名，或清空了用户名，清掉旧钥匙串条目。
        if let Some(old) = old.filter(|o| o.has_password)
            && (!saved.has_password || Slot::of_proxy(&old) != Slot::of_proxy(&saved))
        {
            self.forget_proxy(Slot::of_proxy(&old), window, cx);
        }

        self.edit_form(cx, |form| form.proxy_modal = None);
        self.sync_form_proxies(Some(saved.id), window, cx);
        window.focus(&self.dialog_focus, cx);
    }

    pub(super) fn confirm_delete_proxy(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let proxy = match &self.dialog {
            Some(Dialog::Form(form)) => match &form.proxy_modal {
                Some(ProxyModal::Delete(confirm)) if !confirm.deleting => confirm.proxy.clone(),
                _ => return,
            },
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
        if let Err(err) = self.hosts.remove_proxy(proxy.id) {
            self.warn(
                match i18n::live() {
                    Lang::ZhCn => format!("代理没删掉：{err}"),
                    Lang::En => format!("Failed to delete proxy: {err}"),
                },
                window,
                cx,
            );
            return;
        }
        let slot = Slot::of_proxy(&proxy);
        let need_delete = proxy.has_password
            && !self
                .hosts
                .proxies()
                .iter()
                .any(|p| p.has_password && Slot::of_proxy(p) == slot);
        if need_delete {
            let deleting = cx.background_executor().spawn(async move { slot.delete() });
            let task = cx.spawn_in(window, async move |this, cx| {
                let res = deleting.await;
                let _ = this.update_in(cx, |this, window, cx| {
                    if let Err(err) = res {
                        this.warn(
                            match i18n::live() {
                                Lang::ZhCn => format!("旧代理密码没能从钥匙串里删掉：{err}"),
                                Lang::En => format!(
                                    "Failed to remove old proxy password from keychain: {err}"
                                ),
                            },
                            window,
                            cx,
                        );
                    }
                    this.edit_form(cx, |form| form.proxy_modal = None);
                    this.sync_form_proxies(None, window, cx);
                    window.focus(&this.dialog_focus, cx);
                });
            });
            self.edit_form(cx, |form| {
                if let Some(ProxyModal::Delete(confirm)) = &mut form.proxy_modal {
                    confirm.deleting = true;
                    confirm._delete = Some(task);
                }
            });
            return;
        }
        self.edit_form(cx, |form| form.proxy_modal = None);
        self.sync_form_proxies(None, window, cx);
        window.focus(&self.dialog_focus, cx);
    }

    /// 删掉代理密码槽。还有别的代理用着同一个就留着。
    pub(super) fn forget_proxy(&self, slot: Slot, window: &mut Window, cx: &mut Context<Self>) {
        if self
            .hosts
            .proxies()
            .iter()
            .any(|p| p.has_password && Slot::of_proxy(p) == slot)
        {
            return;
        }
        let deleting = cx.background_executor().spawn(async move { slot.delete() });
        cx.spawn_in(window, async move |this, cx| {
            if let Err(err) = deleting.await {
                let _ = this.update_in(cx, |this, window, cx| {
                    this.warn(
                        match i18n::live() {
                            Lang::ZhCn => format!("旧代理密码没能从钥匙串里删掉：{err}"),
                            Lang::En => {
                                format!("Failed to remove old proxy password from keychain: {err}")
                            }
                        },
                        window,
                        cx,
                    )
                });
            }
        })
        .detach();
    }

    /// 拦截 Tab，确保焦点只在代理子弹窗的输入框内循环，不漏到底层表单里。
    fn trap_proxy_tab(
        &mut self,
        event: &KeyDownEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if event.keystroke.key != "tab" {
            return;
        }
        cx.stop_propagation();
        let Some(Dialog::Form(form)) = &self.dialog else {
            return;
        };
        let Some(ProxyModal::Edit(pf)) = &form.proxy_modal else {
            return;
        };
        let fields = pf.inputs();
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

    pub(super) fn proxy_modal_overlay(
        &self,
        modal: &ProxyModal,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let p = theme::current(cx);
        let content = match modal {
            ProxyModal::Edit(pf) => {
                let heading = if pf.old.is_some() {
                    i18n::tr("编辑代理", "Edit Proxy")
                } else {
                    i18n::tr("添加代理", "Add Proxy")
                };
                let save_btn = button(
                    "proxy-save",
                    if pf.saving {
                        i18n::tr("保存中…", "Saving…")
                    } else {
                        i18n::tr("保存代理", "Save Proxy")
                    },
                )
                .primary();
                let save_btn = if pf.saving {
                    save_btn
                } else {
                    save_btn.on_click(cx.listener(|this, _, window, cx| {
                        this.submit_proxy_form(window, cx)
                    }))
                };
                dialog(p, 440.)
                    .p(px(24.))
                    .gap(px(14.))
                    .on_key_down(cx.listener(|this, event: &KeyDownEvent, window, cx| {
                        this.trap_proxy_tab(event, window, cx);
                    }))
                    .child(
                        row()
                            .justify_between()
                            .child(title(p, heading))
                            .child(
                                clickable(p, icon_button(p, "close-proxy-modal", "x", 17.))
                                    .on_click(cx.listener(|this, _, window, cx| {
                                        this.close_proxy_modal(window, cx)
                                    })),
                            ),
                    )
                    .child(text(copy::get().proxy_note, 12., p.text_3))
                    .child(field(p, i18n::tr("代理名称", "Proxy Name"), &pf.name, false).flex_none())
                    .child(
                        row()
                            .flex_none()
                            .gap(px(14.))
                            .child(field(p, i18n::tr("代理地址", "Proxy Address"), &pf.addr, false))
                            .child(
                                field(p, i18n::tr("端口", "Port"), &pf.port, false)
                                    .flex_none()
                                    .w(px(110.)),
                            ),
                    )
                    .child(
                        col()
                            .flex_none()
                            .gap(px(6.))
                            .child(text(i18n::tr("代理类型", "Proxy Type"), 12.5, p.text))
                            .child(
                                div()
                                    .h(px(36.))
                                    .child(Select::new(&pf.kind).h(px(36.)).text_size(px(13.))),
                            ),
                    )
                    .child(
                        field(p, i18n::tr("用户名（可选）", "Username (optional)"), &pf.user, false)
                            .flex_none(),
                    )
                    .child(
                        field(p, i18n::tr("密码（可选）", "Password (optional)"), &pf.password, true)
                            .flex_none(),
                    )
                    .children(problem(p, &pf.error))
                    .child(
                        row()
                            .mt(px(4.))
                            .justify_end()
                            .gap(px(10.))
                            .child(
                                button("proxy-cancel", i18n::tr("取消", "Cancel"))
                                    .on_click(cx.listener(|this, _, window, cx| {
                                        this.close_proxy_modal(window, cx)
                                    }))
                                    .build(p),
                            )
                            .child(save_btn.build(p)),
                    )
            }
            ProxyModal::Delete(confirm) => {
                let note = if confirm.used_by > 0 {
                    match i18n::live() {
                        Lang::ZhCn => format!(
                            "有 {} 台主机正在使用这条代理，删除后它们会自动改为「不使用代理」。",
                            confirm.used_by
                        ),
                        Lang::En => {
                            let hosts = i18n::count_hosts_word(confirm.used_by);
                            if confirm.used_by == 1 {
                                format!(
                                    "{hosts} is using this proxy and will be switched to \"No Proxy\"."
                                )
                            } else {
                                format!(
                                    "{hosts} are using this proxy and will be switched to \"No Proxy\"."
                                )
                            }
                        }
                    }
                } else {
                    i18n::tr(
                        "只删除这条代理配置和它在钥匙串里的密码。",
                        "Deletes only this proxy entry and its saved keychain password.",
                    )
                    .into()
                };
                let del_btn = button(
                    "proxy-del-yes",
                    if confirm.deleting {
                        i18n::tr("删除中…", "Deleting…")
                    } else {
                        i18n::tr("删除", "Delete")
                    },
                )
                .danger();
                let del_btn = if confirm.deleting {
                    del_btn
                } else {
                    del_btn.on_click(cx.listener(|this, _, window, cx| {
                        this.confirm_delete_proxy(window, cx)
                    }))
                };
                dialog(p, 420.)
                    .p(px(24.))
                    .gap(px(14.))
                    .on_key_down(cx.listener(|this, event: &KeyDownEvent, window, cx| {
                        this.trap_proxy_tab(event, window, cx);
                    }))
                    .child(
                        row()
                            .gap(px(10.))
                            .child(icon("trash", 20., p.danger))
                            .child(
                                title(
                                    p,
                                    match i18n::live() {
                                        Lang::ZhCn => format!("删除代理「{}」？", confirm.proxy.name),
                                        Lang::En => {
                                            format!("Delete proxy \"{}\"?", confirm.proxy.name)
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
                                button("proxy-del-no", i18n::tr("取消", "Cancel"))
                                    .on_click(cx.listener(|this, _, window, cx| {
                                        this.close_proxy_modal(window, cx)
                                    }))
                                    .build(p),
                            )
                            .child(del_btn.build(p)),
                    )
            }
        };
        overlay(p, content)
    }
}
