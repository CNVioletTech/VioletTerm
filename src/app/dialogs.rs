//! 新建连接、输入密码、新建分组、确认删除、关标签/退出确认几个弹窗，和核对指纹的提示。

use super::*;
use crate::{
    copy,
    i18n::{self, Lang},
    theme::{self, Palette},
};
use form::{Choice, Test, TestState};
use gpui::{AnyElement, Div, FontWeight, img};
use gpui_component::{Sizable as _, checkbox::Checkbox, input::Input, select::Select, spinner::Spinner};

pub(super) fn field(
    p: &Palette,
    label: &'static str,
    input: &Entity<InputState>,
    secret: bool,
) -> Div {
    // Input 自己的 h 只管多行；单行的高度要从通用样式里设。
    let input = gpui::Styled::h(Input::new(input), px(36.)).text_size(px(13.));
    col()
        .flex_1()
        .min_w_0()
        .gap(px(6.))
        .child(text(label, 12.5, p.text))
        .child(if secret { input.mask_toggle() } else { input })
}

fn choice(p: &Palette, label: &'static str, choice: &Choice) -> Div {
    col()
        .flex_1()
        .min_w_0()
        .gap(px(6.))
        .child(text(label, 12.5, p.text))
        .child(div().h(px(36.)).child(Select::new(choice).h(px(36.)).text_size(px(13.))))
}

pub(super) fn title(p: &Palette, label: impl Into<SharedString>) -> Div {
    text(label, 16., p.text).font_weight(FontWeight::SEMIBOLD)
}

pub(super) fn problem(p: &Palette, error: &Option<SharedString>) -> Option<Div> {
    let error = error.clone()?;
    Some(
        row()
            .gap(px(7.))
            .child(icon("triangle-alert", 15., p.danger))
            .child(text(error, 12.5, p.danger_text)),
    )
}

impl AppView {
    pub(super) fn render_dialog(&self, window: &Window, cx: &mut Context<Self>) -> Option<AnyElement> {
        let p = theme::current(cx);
        let content = match self.dialog.as_ref()? {
            Dialog::Form(form) => self.form_dialog(form, cx),
            Dialog::Secret(ask) => self.secret_dialog(ask, cx),
            Dialog::Group(ask) => self.group_dialog(ask, cx),
            Dialog::ManageGroups(mg) => self.manage_groups_dialog(mg, cx),
            Dialog::Import(state) => self.import_dialog(state, cx),
            Dialog::Forwards(mgr) => self.forwards_dialog(mgr, cx),
            Dialog::Delete(what) => self.delete_dialog(what, cx),
            Dialog::File(ask) => self.file_dialog(ask, cx),
            Dialog::Editor(modal) => self.editor_dialog(modal, window, cx),
            Dialog::Shortcut(ask) => self.shortcut_dialog(ask, cx),
            Dialog::ShortcutVars(fill) => self.shortcut_vars_dialog(fill, cx),
            Dialog::Settings(prefs) => self.settings_dialog(prefs, window, cx),
            Dialog::AiSettings(modal) => self.ai_settings_dialog(modal, window, cx),
            Dialog::Account(modal) => self.account_dialog(modal, window, cx),
            Dialog::Close(target) => self.busy_tab_dialog(target, cx),
        };
        let checking = match self.dialog.as_ref()? {
            Dialog::Form(Form { test: Some(test), .. }) => test.pending_key.as_ref().map(|pending| {
                let server = if !pending.server.is_empty() {
                    pending.server.clone()
                } else {
                    test.server.clone()
                };
                self.key_dialog(server, pending, cx, |this, trust, cx| {
                    this.answer_test_key(trust, cx)
                })
            }),
            _ => None,
        };
        let checking_auth = match self.dialog.as_ref()? {
            Dialog::Form(Form { test: Some(test), .. }) => test.pending_auth.as_ref().map(|auth| {
                self.auth_dialog(
                    auth,
                    cx,
                    |this, _, cx| this.submit_test_auth(cx),
                    |this, _, cx| this.answer_test_auth(None, cx),
                )
            }),
            _ => None,
        };
        let proxy_overlay = match self.dialog.as_ref()? {
            Dialog::Form(Form { proxy_modal: Some(modal), .. }) => {
                Some(self.proxy_modal_overlay(modal, cx))
            }
            _ => None,
        };
        let forward_overlay = match self.dialog.as_ref()? {
            Dialog::Forwards(mgr) => mgr
                .modal
                .as_ref()
                .map(|modal| self.forward_modal_overlay(modal, cx)),
            _ => None,
        };
        Some(
            div()
                .key_context("SshDialog")
                .track_focus(&self.dialog_focus)
                .absolute()
                .inset_0()
                .on_key_down(cx.listener(|this, event: &gpui::KeyDownEvent, window, cx| {
                    this.dialog_tab_trap(event, window, cx)
                }))
                .on_action(cx.listener(|this, _: &CloseDialog, window, cx| {
                    this.escape_dialog(window, cx)
                }))
                .child(overlay(p, content))
                .children(checking)
                .children(checking_auth)
                .children(proxy_overlay)
                .children(forward_overlay)
                .into_any_element(),
        )
    }

    pub(super) fn render_quit_dialog(&self, cx: &mut Context<Self>) -> Option<AnyElement> {
        let stopping = self.quitting?;
        let p = theme::current(cx);
        let content = self.busy_quit_dialog(stopping, cx);
        Some(
            div()
                .key_context("SshDialog")
                .track_focus(&self.quit_focus)
                .absolute()
                .inset_0()
                .on_action(cx.listener(|this, _: &CloseDialog, window, cx| {
                    this.close_quit_dialog(window, cx)
                }))
                .child(overlay(p, content))
                .into_any_element(),
        )
    }

    /// 取消、确定两个按钮。确定按钮长什么样由外面给。
    pub(super) fn answers(
        &self,
        yes: Button,
        cx: &mut Context<Self>,
        go: fn(&mut Self, &mut Window, &mut Context<Self>),
    ) -> Div {
        let p = theme::current(cx);
        row()
            .justify_end()
            .gap(px(10.))
            .child(
                button("cancel", i18n::tr("取消", "Cancel"))
                    .on_click(cx.listener(|this, _, window, cx| this.close_dialog(window, cx)))
                    .build(p),
            )
            .child(
                yes.on_click(cx.listener(move |this, _, window, cx| go(this, window, cx)))
                    .build(p),
            )
    }

    fn form_dialog(&self, form: &Form, cx: &mut Context<Self>) -> Div {
        let p = theme::current(cx);
        let kind = |id: &'static str, name: &str, label: &'static str, active: bool| {
            let tone = if active { p.primary } else { p.text_2 };
            row()
                .id(id)
                .h(px(46.))
                .px(px(13.))
                .gap(px(12.))
                .rounded(px(8.))
                .when(active, |this| this.bg(rgb(p.active)))
                .child(icon(name, 18., tone))
                .child(text(label, 13.5, tone))
        };
        let is_ssh = form.protocol == Protocol::Ssh;
        let is_telnet = form.protocol == Protocol::Telnet;
        let is_rdp = form.protocol == Protocol::Rdp;
        let is_sftp = form.protocol == Protocol::Sftp;
        let is_serial = form.protocol == Protocol::Serial;
        let test_btn_label = if is_serial {
            i18n::tr("测试串口", "Test Port")
        } else {
            i18n::tr("测试连接", "Test Connection")
        };
        dialog(p, 748.)
            .h(px(640.))
            .child(
                row()
                    .flex_none()
                    .h(px(56.))
                    .px(px(22.))
                    .justify_between()
                    .border_b_1()
                    .border_color(rgb(p.line))
                    .child(title(
                        p,
                        if form.editing() {
                            i18n::tr("编辑连接", "Edit Connection")
                        } else {
                            i18n::tr("新建连接", "New Connection")
                        },
                    ))
                    .child(clickable(p, icon_button(p, "close-dialog", "x", 17.)).on_click(
                        cx.listener(|this, _, window, cx| this.close_dialog(window, cx)),
                    )),
            )
            .child(
                div()
                    .flex()
                    .flex_1()
                    .min_h_0()
                    .child(
                        col()
                            .flex_none()
                            .w(px(184.))
                            .px(px(12.))
                            .pt(px(18.))
                            .gap(px(2.))
                            .bg(gradient(180., p.side_end, p.side))
                            .border_r_1()
                            .border_color(rgb(p.line))
                            .child(
                                clickable(p, kind("k-ssh", "hard-drive", i18n::tr("SSH 连接", "SSH"), is_ssh))
                                    .on_click(cx.listener(|this, _, window, cx| {
                                        this.switch_form_protocol(Protocol::Ssh, window, cx)
                                    })),
                            )
                            .child(
                                clickable(
                                    p,
                                    kind("k-telnet", "square-terminal", i18n::tr("Telnet 连接", "Telnet"), is_telnet),
                                )
                                .on_click(cx.listener(|this, _, window, cx| {
                                    this.switch_form_protocol(Protocol::Telnet, window, cx)
                                })),
                            )
                            .child(
                                clickable(p, kind("k-rdp", "monitor", i18n::tr("RDP 连接", "RDP"), is_rdp))
                                    .on_click(cx.listener(|this, _, window, cx| {
                                        this.switch_form_protocol(Protocol::Rdp, window, cx)
                                    })),
                            )
                            .child(
                                clickable(p, kind("k-sftp", "folder", i18n::tr("SFTP 连接", "SFTP"), is_sftp))
                                    .on_click(cx.listener(|this, _, window, cx| {
                                        this.switch_form_protocol(Protocol::Sftp, window, cx)
                                    })),
                            )
                            .child(
                                clickable(p, kind("k-serial", "cable", i18n::tr("串口连接", "Serial"), is_serial))
                                    .on_click(cx.listener(|this, _, window, cx| {
                                        this.switch_form_protocol(Protocol::Serial, window, cx)
                                    })),
                            )
                            .child(div().flex_1())
                            .child(
                                img("images/banner.svg")
                                    .w(px(160.))
                                    .h(px(89.))
                                    .mb(px(20.))
                                    .opacity(p.banner_art),
                            ),
                    )
                    .child(
                        col()
                            .flex_1()
                            .min_w_0()
                            .child(
                                col()
                                    .id("fields")
                                    .track_scroll(&form.scroll)
                                    .flex_1()
                                    .min_h_0()
                                    .overflow_y_scroll()
                                    .px(px(28.))
                                    .pt(px(22.))
                                    .pb(px(12.))
                                    .gap(px(14.))
                                    .children(self.protocol_fields(form, cx))
                                    .child(self.advanced(form, cx)),
                            )
                            .child(
                                col()
                                    .flex_none()
                                    .px(px(28.))
                                    .pb(px(10.))
                                    .gap(px(6.))
                                    .children(problem(p, &form.error))
                                    .children(form.test.as_ref().and_then(|t| match &t.state {
                                        TestState::Failed(why) => Some(
                                            row()
                                                .items_start()
                                                .gap(px(7.))
                                                .px(px(11.))
                                                .py(px(8.))
                                                .rounded(px(8.))
                                                .bg(rgb(p.danger_soft))
                                                .child(icon("triangle-alert", 15., p.danger).mt(px(1.)))
                                                .child(
                                                    text(why.clone(), 12., p.danger_text)
                                                        .flex_1()
                                                        .min_w_0(),
                                                ),
                                        ),
                                        _ => None,
                                    })),
                            )
                            .child(
                                row()
                                    .flex_none()
                                    .mx(px(28.))
                                    .pt(px(14.))
                                    .pb(px(20.))
                                    .border_t_1()
                                    .border_color(rgb(p.line))
                                    .gap(px(10.))
                                    .child(
                                        button("test", test_btn_label)
                                            .icon("zap")
                                            .height(36.)
                                            .on_click(cx.listener(|this, _, window, cx| {
                                                this.run_test(window, cx)
                                            }))
                                            .build(p),
                                    )
                                    .children(form.test.as_ref().and_then(|test| test_footer_badge(p, test)))
                                    .child(div().flex_1())
                                    .child(
                                        button("cancel", i18n::tr("取消", "Cancel"))
                                            .height(36.)
                                            .on_click(cx.listener(|this, _, window, cx| {
                                                this.close_dialog(window, cx)
                                            }))
                                            .build(p),
                                    )
                                    .child(
                                        button("save", i18n::tr("仅保存", "Save Only"))
                                            .height(36.)
                                            .on_click(cx.listener(|this, _, window, cx| {
                                                this.submit_form(false, window, cx)
                                            }))
                                            .build(p),
                                    )
                                    .child(
                                        button("save-connect", i18n::tr("保存并连接", "Save & Connect"))
                                            .height(36.)
                                            .primary()
                                            .on_click(cx.listener(|this, _, window, cx| {
                                                this.submit_form(true, window, cx)
                                            }))
                                            .build(p),
                                    ),
                            ),
                    ),
            )
    }

    fn protocol_fields(&self, form: &Form, cx: &mut Context<Self>) -> Vec<Div> {
        let p = theme::current(cx);
        let c = copy::get();
        match form.protocol {
            Protocol::Ssh | Protocol::Sftp => {
                let mut rows = vec![
                    row()
                        .flex_none()
                        .gap(px(14.))
                        .child(field(p, i18n::tr("服务器名称", "Server Name"), &form.name, false))
                        .child(choice(p, i18n::tr("所属分组", "Group"), &form.group)),
                    row()
                        .flex_none()
                        .gap(px(12.))
                        .child(div().flex_1().min_w_0().child(field(p, i18n::tr("服务器地址", "Host Address"), &form.addr, false)))
                        .child(div().w(px(86.)).flex_none().child(field(p, i18n::tr("端口", "Port"), &form.port, false)))
                        .child(div().w(px(146.)).flex_none().child(field(p, i18n::tr("用户名", "Username"), &form.user, false))),
                    choice(p, i18n::tr("认证方式", "Authentication"), &form.auth).flex_none(),
                ];
                rows.extend(self.secret_fields(form, cx));
                rows
            }
            Protocol::Rdp => {
                let slot_saved = form.rdp_slot_still_saved(cx);
                let clear_btn = slot_saved.then(|| {
                    row()
                        .id("clear-rdp-pw")
                        .px(px(8.))
                        .py(px(3.))
                        .rounded(px(6.))
                        .cursor_pointer()
                        .hover({
                            let hover = p.danger_soft;
                            move |s| s.bg(rgb(hover))
                        })
                        .child(text(i18n::tr("清除已保存密码", "Clear saved password"), 12., p.danger_text))
                        .on_click(cx.listener(|this, _, window, cx| {
                            this.clear_rdp_saved_password(window, cx)
                        }))
                });
                let pw_bar = row()
                    .mt(px(4.))
                    .justify_between()
                    .gap(px(10.))
                    .child(
                        Checkbox::new("rdp-remember")
                            .label(i18n::tr("记住密码", "Remember password"))
                            .checked(form.remember)
                            .on_click(cx.listener(|this, on: &bool, window, cx| {
                                let on = *on;
                                this.edit_form(cx, |form| {
                                    form.remember = on;
                                    if on {
                                        form.rdp_clear_saved = false;
                                    }
                                });
                                this.sync_rdp_pw_placeholder(window, cx);
                            })),
                    )
                    .children(clear_btn)
                    .when(form.rdp_clear_saved, |this| {
                        this.child(text(
                            i18n::tr("保存后将从系统钥匙串清除旧密码", "Saved password will be removed on save"),
                            12.,
                            p.danger_text,
                        ))
                    });
                let client_status = if cfg!(any(target_os = "macos", target_os = "linux")) {
                    match form.rdp_client_found {
                        Some(name) => Some(
                            row()
                                .gap(px(5.))
                                .child(icon("circle-check", 13.5, p.ok))
                                .child(text(
                                    match i18n::live() {
                                        Lang::ZhCn => format!("已检测到本机客户端：{name}"),
                                        Lang::En => format!("Detected local client: {name}"),
                                    },
                                    11.5,
                                    p.ok_text,
                                )),
                        ),
                        None => Some(
                            row()
                                .gap(px(5.))
                                .child(icon("triangle-alert", 13.5, p.warn_text))
                                .child(text(
                                    if cfg!(target_os = "macos") {
                                        i18n::tr(
                                            "未检测到 Microsoft Windows App，连接前请先从 Mac App Store 安装",
                                            "Microsoft Windows App not found — install it from the Mac App Store first",
                                        )
                                    } else {
                                        i18n::tr(
                                            "未检测到 Remmina 或 FreeRDP，连接前请先用包管理器安装",
                                            "Remmina or FreeRDP not found — install one with your package manager first",
                                        )
                                    },
                                    11.5,
                                    p.warn_text,
                                )),
                        ),
                    }
                } else {
                    None
                };
                vec![
                    field(p, i18n::tr("服务器名称", "Server Name"), &form.name, false).flex_none(),
                    field(p, i18n::tr("服务器地址", "Host Address"), &form.addr, false).flex_none(),
                    row()
                        .flex_none()
                        .gap(px(18.))
                        .child(field(p, i18n::tr("端口", "Port"), &form.port, false))
                        .child(choice(p, i18n::tr("所属分组", "Group"), &form.group)),
                    field(p, i18n::tr("Windows 用户名（可选）", "Windows Username (optional)"), &form.rdp_user, false).flex_none(),
                    field(p, i18n::tr("Windows 登录密码（可选）", "Windows Password (optional)"), &form.rdp_password, true)
                        .flex_none()
                        .child(pw_bar),
                    row()
                        .flex_none()
                        .items_start()
                        .px(px(12.))
                        .py(px(10.))
                        .gap(px(9.))
                        .rounded(px(9.))
                        .bg(rgb(p.tile))
                        .border_1()
                        .border_color(rgb(p.tile_line))
                        .child(icon("monitor", 16., p.primary).mt(px(1.)))
                        .child(
                            col()
                                .flex_1()
                                .min_w_0()
                                .gap(px(6.))
                                .child(text(c.rdp_note, 12., p.text_2))
                                .children(client_status),
                        ),
                ]
            }
            Protocol::Telnet => vec![
                field(p, i18n::tr("设备名称", "Device Name"), &form.name, false).flex_none(),
                field(p, i18n::tr("服务器地址", "Host Address"), &form.addr, false).flex_none(),
                row()
                    .flex_none()
                    .gap(px(18.))
                    .child(field(p, i18n::tr("端口", "Port"), &form.port, false))
                    .child(choice(p, i18n::tr("所属分组", "Group"), &form.group)),
                row()
                    .flex_none()
                    .items_start()
                    .px(px(12.))
                    .py(px(10.))
                    .gap(px(9.))
                    .rounded(px(9.))
                    .bg(rgb(p.warn_soft))
                    .child(icon("triangle-alert", 16., p.warn_text).mt(px(1.)))
                    .child(text(c.telnet_warn, 12., p.warn_text).flex_1().min_w_0()),
            ],
            Protocol::Serial => vec![
                field(p, i18n::tr("设备名称", "Device Name"), &form.name, false).flex_none(),
                col()
                    .flex_none()
                    .gap(px(6.))
                    .child(text(i18n::tr("本机串口设备", "Local Serial Port"), 12.5, p.text))
                    .child(
                        row()
                            .gap(px(8.))
                            .child(
                                div().flex_1().min_w_0().h(px(36.)).child(
                                    Select::new(&form.serial_port_select)
                                        .placeholder(i18n::tr("选择检测到的串口设备…", "Select detected serial port…"))
                                        .h(px(36.))
                                        .text_size(px(13.)),
                                ),
                            )
                            .child(
                                button("refresh-serial", i18n::tr("刷新", "Refresh"))
                                    .icon("refresh-cw")
                                    .height(36.)
                                    .on_click(cx.listener(|this, _, window, cx| {
                                        this.refresh_serial_ports(window, cx)
                                    }))
                                    .build(p),
                            ),
                    ),
                field(p, i18n::tr("串口路径 / 端口名", "Device Path / Port Name"), &form.serial_device, false).flex_none(),
                row()
                    .flex_none()
                    .gap(px(18.))
                    .child(choice(p, i18n::tr("波特率", "Baud Rate"), &form.serial_baud))
                    .child(choice(p, i18n::tr("所属分组", "Group"), &form.group)),
                row()
                    .flex_none()
                    .items_start()
                    .px(px(12.))
                    .py(px(10.))
                    .gap(px(9.))
                    .rounded(px(9.))
                    .bg(rgb(p.tile))
                    .border_1()
                    .border_color(rgb(p.tile_line))
                    .child(icon("cable", 16., p.primary).mt(px(1.)))
                    .child(text(c.serial_hint, 12., p.text_2).flex_1().min_w_0()),
            ],
        }
    }

    /// 密码、密钥文件或 SSH Agent 状态与 ForwardAgent 开关。
    fn secret_fields(&self, form: &Form, cx: &mut Context<Self>) -> Vec<Div> {
        let p = theme::current(cx);
        let c = copy::get();
        let mut out = if form.uses_agent(cx) {
            let (bg, dot, msg_color, msg) = match &form.agent_status {
                crate::agent::AgentStatus::Ready(s) => (p.ok_soft, p.ok, p.ok_text, s.clone()),
                crate::agent::AgentStatus::Unavailable(s) => {
                    (p.warn_soft, p.warn, p.warn_text, s.clone())
                }
            };
            vec![
                row()
                    .flex_none()
                    .px(px(11.))
                    .py(px(7.))
                    .gap(px(8.))
                    .rounded(px(8.))
                    .bg(rgb(bg))
                    .child(div().flex_none().size(px(7.)).rounded_full().bg(rgb(dot)))
                    .child(text(msg, 12., msg_color).flex_1().min_w_0()),
            ]
        } else {
            let key = form.uses_key(cx);
            let remember = remember(
                p,
                "remember",
                key,
                form.remember,
                cx.listener(|this, on: &bool, _, cx| {
                    let on = *on;
                    this.edit_form(cx, |form| {
                        form.remember = on;
                        if on {
                            form.rdp_clear_saved = false;
                        }
                    });
                }),
            );
            if !key {
                vec![
                    field(p, i18n::tr("密码", "Password"), &form.password, true)
                        .flex_none()
                        .child(remember),
                ]
            } else {
                vec![
                    col()
                        .flex_none()
                        .gap(px(6.))
                        .child(
                            row()
                                .items_end()
                                .gap(px(10.))
                                .child(field(p, i18n::tr("密钥文件", "Private Key"), &form.key_file, false))
                                .child(
                                    button("choose-key", i18n::tr("选择文件", "Browse"))
                                        .icon("folder-open")
                                        .on_click(cx.listener(|this, _, window, cx| {
                                            this.choose_key_file(window, cx)
                                        }))
                                        .build(p),
                                ),
                        )
                        .child(text(c.key_file_note, 12., p.text_3)),
                    field(p, i18n::tr("密钥口令", "Key Passphrase"), &form.passphrase, true)
                        .flex_none()
                        .child(remember),
                ]
            }
        };
        if form.protocol == Protocol::Ssh {
            out.push(
                row()
                    .flex_none()
                    .gap(px(8.))
                    .justify_between()
                    .child(
                        Checkbox::new("forward-agent")
                            .label(i18n::tr(
                                "允许将 SSH Agent 转发到远端（ForwardAgent）",
                                "Forward local SSH Agent to remote (ForwardAgent)",
                            ))
                            .checked(form.forward_agent)
                            .small()
                            .text_size(px(12.))
                            .on_click(cx.listener(|this, on: &bool, _, cx| {
                                let on = *on;
                                this.edit_form(cx, |form| form.forward_agent = on);
                            })),
                    )
                    .child(
                        row()
                            .flex_none()
                            .h(px(20.))
                            .px(px(7.))
                            .rounded(px(5.))
                            .bg(rgb(p.warn_soft))
                            .child(
                                text(
                                    i18n::tr("默认关闭 · 仅可信主机", "Off by default · trusted only"),
                                    11.,
                                    p.warn_text,
                                )
                                .font_weight(FontWeight::MEDIUM),
                            ),
                    ),
            );
        }
        out
    }

    fn advanced(&self, form: &Form, cx: &mut Context<Self>) -> Div {
        let p = theme::current(cx);
        let arrow = if form.advanced { "chevron-up" } else { "chevron-down" };
        let header = if matches!(form.protocol, Protocol::Ssh | Protocol::Sftp) {
            i18n::tr("高级设置（跳板机、2FA 与重连）", "Advanced (ProxyJump, 2FA & Reconnect)")
        } else {
            i18n::tr("高级设置", "Advanced")
        };
        let picked_jump = form.selected_jump_id(cx);
        let jump_chain = if matches!(form.protocol, Protocol::Ssh | Protocol::Sftp) {
            self.hosts
                .resolve_jump_chain(picked_jump, form.self_host_id())
                .unwrap_or_default()
        } else {
            Vec::new()
        };
        let target_chip = {
            let name = form.name.read(cx).value().trim().to_string();
            let addr = form.addr.read(cx).value().trim().to_string();
            if !name.is_empty() && !addr.is_empty() {
                format!("{name} ({addr})")
            } else if !name.is_empty() {
                name
            } else if !addr.is_empty() {
                addr
            } else {
                i18n::tr("目标主机", "Target").into()
            }
        };
        let totp_saved = form.totp_slot_still_saved(cx);
        let danger_hover = p.danger_soft;
        col()
            .flex_none()
            .pt(px(10.))
            .gap(px(12.))
            .border_t_1()
            .border_color(rgb(p.line))
            .child(
                row()
                    .id("advanced")
                    .gap(px(6.))
                    .cursor_pointer()
                    .child(icon(arrow, 15., p.primary))
                    .child(
                        text(header, 12.5, if form.advanced { p.primary } else { p.text_2 })
                            .font_weight(FontWeight::MEDIUM),
                    )
                    .on_click(cx.listener(|this, _, _, cx| {
                        this.edit_form(cx, |form| {
                            form.advanced = !form.advanced;
                            form.scroll.scroll_to_bottom();
                        })
                    })),
            )
            .when(form.advanced, |this| {
                let is_serial = form.protocol == Protocol::Serial;
                let is_rdp = form.protocol == Protocol::Rdp;
                let is_ssh_like = matches!(form.protocol, Protocol::Ssh | Protocol::Sftp);
                let has_proxy_opt = !is_serial && !is_rdp;
                let picked_proxy = form.selected_proxy_id(cx);
                this.when(is_ssh_like, |this| {
                    let chip = |label: String, highlight: bool| {
                        row()
                            .flex_none()
                            .h(px(23.))
                            .px(px(8.))
                            .rounded(px(6.))
                            .border_1()
                            .border_color(rgb(if highlight { p.primary } else { p.control_line }))
                            .bg(rgb(if highlight { p.active } else { p.control }))
                            .child(
                                text(label, 11.5, if highlight { p.primary } else { p.text })
                                    .font_weight(if highlight { FontWeight::SEMIBOLD } else { FontWeight::NORMAL }),
                            )
                    };
                    this.child(
                        col()
                            .gap(px(7.))
                            .p(px(11.))
                            .rounded(px(9.))
                            .bg(rgb(p.tile))
                            .border_1()
                            .border_color(rgb(p.control_line))
                            .child(
                                row()
                                    .justify_between()
                                    .gap(px(8.))
                                    .child(
                                        text(i18n::tr("跳板主机（ProxyJump）", "Jump Host (ProxyJump)"), 12., p.text)
                                            .font_weight(FontWeight::MEDIUM),
                                    )
                                    .child(text(
                                        i18n::tr("支持多级串联，自动拦截环形跳板", "Multi-hop chain, cycles blocked"),
                                        11.,
                                        p.text_3,
                                    )),
                            )
                            .child(div().h(px(34.)).child(Select::new(&form.jump).h(px(34.)).text_size(px(12.5))))
                            .when(!jump_chain.is_empty(), |box_el| {
                                let mut trail = row().flex_wrap().gap(px(5.)).child(chip(i18n::tr("本机", "Local").into(), false));
                                for hop in &jump_chain {
                                    trail = trail
                                        .child(icon("arrow-right", 12., p.text_3))
                                        .child(chip(hop.name.clone(), false));
                                }
                                trail = trail
                                    .child(icon("arrow-right", 12., p.text_3))
                                    .child(chip(target_chip.clone(), true));
                                box_el.child(trail).child(text(
                                    i18n::tr(
                                        "每一跳独立校验服务器指纹；终端、SFTP、监控与端口转发共用此跳板链路。",
                                        "Every hop verifies its fingerprint independently; shared by terminal, SFTP, monitor & forwards.",
                                    ),
                                    11.,
                                    p.text_3,
                                ))
                            }),
                    )
                    .child(
                        col()
                            .gap(px(6.))
                            .child(
                                row()
                                    .justify_between()
                                    .gap(px(8.))
                                    .child(
                                        text(i18n::tr("二次验证（2FA / TOTP 密钥）", "Two-Factor (2FA / TOTP Secret)"), 12., p.text)
                                            .font_weight(FontWeight::MEDIUM),
                                    )
                                    .child(text(
                                        i18n::tr("可选 · 仅存系统钥匙串", "Optional · OS keychain only"),
                                        11.,
                                        p.text_3,
                                    )),
                            )
                            .child(
                                row()
                                    .gap(px(8.))
                                    .child(
                                        div().flex_1().min_w_0().child(
                                            gpui::Styled::h(Input::new(&form.totp), px(34.))
                                                .text_size(px(12.5))
                                                .mask_toggle(),
                                        ),
                                    )
                                    .when(totp_saved, |r| {
                                        r.child(
                                            button("clear-totp", i18n::tr("清除", "Clear"))
                                                .height(34.)
                                                .on_click(cx.listener(|this, _, window, cx| {
                                                    this.clear_totp_secret(window, cx)
                                                }))
                                                .build(p),
                                        )
                                    }),
                            )
                            .when(form.totp_clear_saved, |c| {
                                c.child(text(
                                    i18n::tr("保存后将从系统钥匙串清除旧 TOTP 密钥", "Saved TOTP secret will be removed on save"),
                                    11.,
                                    p.danger_text,
                                ))
                            }),
                    )
                    .child(
                        row()
                            .gap(px(12.))
                            .child(
                                col()
                                    .w(px(196.))
                                    .flex_none()
                                    .gap(px(5.))
                                    .child(
                                        text(i18n::tr("Keepalive 心跳间隔", "Keepalive Interval"), 12., p.text)
                                            .font_weight(FontWeight::MEDIUM),
                                    )
                                    .child(
                                        row()
                                            .gap(px(6.))
                                            .child(
                                                div().w(px(74.)).flex_none().child(
                                                    gpui::Styled::h(Input::new(&form.keepalive), px(32.))
                                                        .text_size(px(12.5)),
                                                ),
                                            )
                                            .child(text(
                                                i18n::tr("秒（0 关闭）", "s (0 = off)"),
                                                11.5,
                                                p.text_3,
                                            )),
                                    ),
                            )
                            .child(
                                row()
                                    .flex_1()
                                    .min_w_0()
                                    .gap(px(10.))
                                    .px(px(11.))
                                    .py(px(8.))
                                    .rounded(px(8.))
                                    .border_1()
                                    .border_color(rgb(p.control_line))
                                    .bg(rgb(p.control))
                                    .child(
                                        col()
                                            .flex_1()
                                            .min_w_0()
                                            .gap(px(1.))
                                            .child(
                                                text(i18n::tr("闪断自动重连", "Auto-Reconnect"), 12., p.text)
                                                    .font_weight(FontWeight::MEDIUM),
                                            )
                                            .child(text(
                                                i18n::tr("保留滚屏历史并指数退避重试", "Keep scrollback & exponential backoff"),
                                                11.,
                                                p.text_3,
                                            )),
                                    )
                                    .child(
                                        gpui_component::switch::Switch::new("auto-reconnect")
                                            .checked(form.auto_reconnect)
                                            .on_click(cx.listener(|this, on: &bool, _, cx| {
                                                let on = *on;
                                                this.edit_form(cx, |form| form.auto_reconnect = on);
                                            })),
                                    ),
                            ),
                    )
                })
                .when(has_proxy_opt, |this| {
                    this.child(
                        col()
                            .gap(px(6.))
                            .child(text(i18n::tr("代理", "Proxy"), 12.5, p.text))
                            .child(
                                row()
                                    .gap(px(8.))
                                    .child(
                                        div().flex_1().min_w_0().h(px(36.)).child(
                                            Select::new(&form.proxy)
                                                .h(px(36.))
                                                .text_size(px(13.)),
                                        ),
                                    )
                                    .when_some(picked_proxy, |this, pid| {
                                        let edit_proxy = self.hosts.proxy(pid).cloned();
                                        this.when_some(edit_proxy, |this, proxy| {
                                            this.child(
                                                clickable(
                                                    p,
                                                    icon_button(p, "edit-proxy", "pencil", 15.),
                                                )
                                                .on_click(cx.listener(
                                                    move |this, _, window, cx| {
                                                        this.open_proxy_form(
                                                            Some(proxy.clone()),
                                                            window,
                                                            cx,
                                                        )
                                                    },
                                                )),
                                            )
                                        })
                                        .child(
                                            row()
                                                .id("del-proxy")
                                                .flex_none()
                                                .justify_center()
                                                .size(px(28.))
                                                .rounded(px(7.))
                                                .cursor_pointer()
                                                .hover(move |style| style.bg(rgb(danger_hover)))
                                                .child(icon("trash", 15., p.danger))
                                                .on_click(cx.listener(
                                                    move |this, _, window, cx| {
                                                        this.ask_delete_proxy(pid, window, cx)
                                                    },
                                                )),
                                        )
                                    })
                                    .child(
                                        button("add-proxy", i18n::tr("添加代理", "Add Proxy"))
                                            .icon("plus")
                                            .height(36.)
                                            .on_click(cx.listener(|this, _, window, cx| {
                                                this.open_proxy_form(None, window, cx)
                                            }))
                                            .build(p),
                                    ),
                            ),
                    )
                })
                .when(is_rdp, |this| {
                    this.child(
                        row()
                            .gap(px(18.))
                            .child(choice(p, i18n::tr("显示尺寸", "Resolution"), &form.rdp_display))
                            .child(div().flex_1()),
                    )
                    .child(
                        row()
                            .gap(px(22.))
                            .child(
                                Checkbox::new("rdp-clipboard")
                                    .label(i18n::tr("共享本地剪贴板", "Share local clipboard"))
                                    .checked(form.rdp_clipboard)
                                    .on_click(cx.listener(|this, on: &bool, _, cx| {
                                        let on = *on;
                                        this.edit_form(cx, |form| form.rdp_clipboard = on);
                                    })),
                            )
                            .child(
                                Checkbox::new("rdp-admin")
                                    .label(i18n::tr("管理员会话（Console）", "Admin session (Console)"))
                                    .checked(form.rdp_admin)
                                    .on_click(cx.listener(|this, on: &bool, _, cx| {
                                        let on = *on;
                                        this.edit_form(cx, |form| form.rdp_admin = on);
                                    })),
                            ),
                    )
                })
                .when(is_serial, |this| {
                    this.child(
                        row()
                            .gap(px(18.))
                            .child(choice(p, i18n::tr("数据位", "Data Bits"), &form.serial_data_bits))
                            .child(choice(p, i18n::tr("校验位", "Parity"), &form.serial_parity)),
                    )
                    .child(
                        row()
                            .gap(px(18.))
                            .child(choice(p, i18n::tr("停止位", "Stop Bits"), &form.serial_stop_bits))
                            .child(choice(p, i18n::tr("流控", "Flow Control"), &form.serial_flow)),
                    )
                })
            })
    }

    fn secret_dialog(&self, ask: &AskSecret, cx: &mut Context<Self>) -> Div {
        let p = theme::current(cx);
        let host = &ask.host;
        let key = matches!(host.auth, store::Auth::Key(_));
        let label = if key {
            i18n::tr("密钥口令", "Key Passphrase")
        } else {
            i18n::tr("密码", "Password")
        };
        let remember = remember(
            p,
            "remember",
            key,
            ask.remember,
            cx.listener(|this, on: &bool, _, cx| {
                if let Some(Dialog::Secret(ask)) = &mut this.dialog {
                    ask.remember = *on;
                }
                cx.notify();
            }),
        );
        dialog(p, 460.)
            .p(px(24.))
            .gap(px(14.))
            .child(title(
                p,
                match i18n::live() {
                    Lang::ZhCn => format!("连接 {}", host.name),
                    Lang::En => format!("Connect to {}", host.name),
                },
            ))
            .child(text(
                format!("{}@{}:{}", host.user, host.addr, host.port),
                12.5,
                p.text_3,
            ))
            .child(field(p, label, &ask.secret, true).flex_none().child(remember))
            .children(problem(p, &ask.error))
            .child(self.answers(button("go", i18n::tr("连接", "Connect")).primary(), cx, Self::submit_secret))
    }

    fn group_dialog(&self, ask: &AskGroup, cx: &mut Context<Self>) -> Div {
        let p = theme::current(cx);
        dialog(p, 400.)
            .p(px(24.))
            .gap(px(14.))
            .child(title(
                p,
                if ask.old.is_some() {
                    i18n::tr("分组改名", "Rename Group")
                } else {
                    i18n::tr("新建分组", "New Group")
                },
            ))
            .child(field(p, i18n::tr("分组名称", "Group Name"), &ask.name, false).flex_none())
            .children(problem(p, &ask.error))
            .child(self.answers(button("go", i18n::tr("确定", "OK")).primary(), cx, Self::submit_group))
    }

    fn delete_dialog(&self, what: &Doomed, cx: &mut Context<Self>) -> Div {
        let p = theme::current(cx);
        let c = copy::get();
        let (sign, head, note, about) = match what {
            Doomed::Host(host) => {
                let fwd_n = self.hosts.forwards_using_host(host.id);
                let jump_n = self.hosts.hosts_jumping_via(host.id);
                let mut note = c.delete_host.to_string();
                if fwd_n > 0 {
                    note.push_str(&match i18n::live() {
                        Lang::ZhCn => format!(" 同时会停掉并删除绑定在这台主机上的 {fwd_n} 条端口转发规则。"),
                        Lang::En => format!(" Also stops and deletes {fwd_n} port forwarding rule(s) bound to this host."),
                    });
                }
                if jump_n > 0 {
                    note.push_str(&match i18n::live() {
                        Lang::ZhCn => format!(" 另有 {jump_n} 台主机正将它设为跳板机，删除后将恢复直连。"),
                        Lang::En => format!(" {jump_n} host(s) use it as a jump host and will revert to direct connection."),
                    });
                }
                let about = match host.protocol {
                    Protocol::Telnet => format!("Telnet · {}:{}", host.addr, host.port),
                    Protocol::Serial => {
                        let cfg = host.serial.clone().unwrap_or_default();
                        format!("{} · {} · {}", Protocol::Serial.label(), host.addr, cfg.summary())
                    }
                    Protocol::Rdp => {
                        if host.user.is_empty() {
                            format!("RDP · {}:{}", host.addr, host.port)
                        } else {
                            format!("RDP · {}@{}:{}", host.user, host.addr, host.port)
                        }
                    }
                    Protocol::Ssh | Protocol::Sftp => {
                        format!("{}@{}:{}", host.user, host.addr, host.port)
                    }
                };
                let head = match i18n::live() {
                    Lang::ZhCn => format!("删除「{}」？", host.name),
                    Lang::En => format!("Delete \"{}\"?", host.name),
                };
                ("trash", head, note, about)
            }
            Doomed::Group(name) => {
                let inside = self.hosts.hosts().iter().filter(|host| host.group == *name);
                let names: Vec<_> = inside.map(|host| host.name.as_str()).collect();
                let head = match i18n::live() {
                    Lang::ZhCn => format!("删除分组「{name}」？"),
                    Lang::En => format!("Delete group \"{name}\"?"),
                };
                let sep = i18n::tr("、", ", ");
                ("folder-x", head, c.delete_group.into(), names.join(sep))
            }
            Doomed::Shortcut(shortcut) => {
                let head = match i18n::live() {
                    Lang::ZhCn => format!("删除「{}」？", shortcut.label()),
                    Lang::En => format!("Delete \"{}\"?", shortcut.label()),
                };
                ("trash", head, c.delete_shortcut.into(), shortcut.line())
            }
        };
        dialog(p, 440.)
            .p(px(24.))
            .gap(px(14.))
            .child(
                row()
                    .gap(px(10.))
                    .child(icon(sign, 20., p.danger))
                    .child(title(p, head).flex_1().min_w_0()),
            )
            .child(text(note, 13., p.text_2))
            // 空分组没什么可列的。
            .when(!about.is_empty(), |this| {
                this.child(
                    div()
                        .px(px(14.))
                        .py(px(12.))
                        .rounded(px(9.))
                        .bg(rgb(p.tile))
                        .child(text(about, 12.5, p.text).line_clamp(4)),
                )
            })
            .child(self.answers(button("go", i18n::tr("删除", "Delete")).danger(), cx, Self::delete).mt(px(2.)))
    }

    /// 关标签时还有东西在传。弹窗开着的时候数目会跟着变，
    /// 可能刚好都结束了，也许传完了，也许没传成，所以标题不说“传完了”。
    fn busy_tab_dialog(&self, target: &CloseTarget, cx: &mut Context<Self>) -> Div {
        let p = theme::current(cx);
        let c = copy::get();
        let left = self.close_target_count(target, cx);
        let is_pane = matches!(target, CloseTarget::Pane(_));
        let head = match left {
            0 => c.close_over_title.to_string(),
            left => c.close_busy_title.replace("{n}", &left.to_string()),
        };
        let close = button(
            "go",
            if is_pane {
                i18n::tr("关掉窗格", "Close Pane")
            } else {
                i18n::tr("关掉标签", "Close Tab")
            },
        );
        dialog(p, 440.)
            .p(px(24.))
            .gap(px(14.))
            .child(
                row()
                    .gap(px(10.))
                    .child(icon("arrow-up-down", 20., p.primary))
                    .child(title(p, head).flex_1().min_w_0()),
            )
            .when(left > 0, |this| this.child(text(c.close_busy_body, 13., p.text_2)))
            .child(self.answers(
                if left > 0 { close.danger() } else { close.primary() },
                cx,
                Self::close_anyway,
            ))
    }

    /// 关整个窗口或退出软件时还有东西在传，或者正在等半截文件删完。
    fn busy_quit_dialog(&self, stopping: bool, cx: &mut Context<Self>) -> Div {
        let p = theme::current(cx);
        let c = copy::get();
        if stopping {
            return dialog(p, 440.)
                .p(px(24.))
                .gap(px(14.))
                .child(
                    row()
                        .gap(px(10.))
                        .child(Spinner::new().small())
                        .child(title(p, i18n::tr("正在退出", "Quitting")).flex_1().min_w_0()),
                )
                .child(text(c.quit_stopping, 13., p.text_2))
                .child(
                    row().justify_end().child(
                        button("quit-now", i18n::tr("立即退出", "Force Quit"))
                            .danger()
                            .on_click(cx.listener(|this, _, window, cx| {
                                this.quit_now(true, window, cx)
                            }))
                            .build(p),
                    ),
                );
        }
        let left = self.unfinished_all(cx);
        let active_fwds = self.active_forward_rules();
        let fwd_n = active_fwds.len();
        let any_busy = left > 0 || fwd_n > 0;
        let (head, body, icon_name, icon_color, cancel_lbl, go_lbl) = match (left, fwd_n) {
            (0, 0) => (
                c.quit_over_title.to_string(),
                None,
                "arrow-up-down",
                p.primary,
                i18n::tr("取消", "Cancel"),
                i18n::tr("退出", "Quit"),
            ),
            (n, 0) => (
                c.quit_busy_title.replace("{n}", &n.to_string()),
                Some(c.quit_busy_body),
                "arrow-up-down",
                p.primary,
                i18n::tr("取消", "Cancel"),
                i18n::tr("退出", "Quit"),
            ),
            (0, f) => (
                match i18n::live() {
                    Lang::ZhCn => format!("还有 {f} 条端口转发正在运行"),
                    Lang::En => format!("{f} active port forward(s) running"),
                },
                Some(c.forward_quit_body),
                "triangle-alert",
                p.warn_text,
                i18n::tr("留着软件", "Keep Running"),
                i18n::tr("停止转发并退出", "Stop & Quit"),
            ),
            (n, f) => (
                match i18n::live() {
                    Lang::ZhCn => format!("还有 {n} 个文件正在传输、{f} 条转发正在运行"),
                    Lang::En => format!("{n} active transfer(s) and {f} port forward(s) running"),
                },
                Some(i18n::tr(
                    "退出软件会立刻停止未完成的传输并断开所有端口转发。",
                    "Quitting cancels incomplete transfers and closes all active port forwards.",
                )),
                "triangle-alert",
                p.warn_text,
                i18n::tr("取消", "Cancel"),
                i18n::tr("全部停止并退出", "Stop All & Quit"),
            ),
        };
        let confirm = button("quit-confirm", go_lbl);
        dialog(p, 440.)
            .p(px(24.))
            .gap(px(14.))
            .child(
                row()
                    .gap(px(10.))
                    .child(icon(icon_name, 20., icon_color))
                    .child(title(p, head).flex_1().min_w_0()),
            )
            .when_some(body, |this, body| this.child(text(body, 13., p.text_2)))
            .when(fwd_n > 0, |this| {
                this.child(
                    col()
                        .gap(px(6.))
                        .px(px(12.))
                        .py(px(10.))
                        .rounded(px(9.))
                        .bg(rgb(p.tile))
                        .children(active_fwds.iter().take(3).map(|rule| {
                            let (bg, fg) = match rule.kind {
                                crate::store::ForwardKind::Local => p.tint_blue,
                                crate::store::ForwardKind::Remote => p.tint_orange,
                                crate::store::ForwardKind::Dynamic => p.tint_purple,
                            };
                            let route = match rule.kind {
                                crate::store::ForwardKind::Dynamic => {
                                    format!("{}:{}", rule.bind_addr, rule.bind_port)
                                }
                                _ => format!(
                                    "{}:{} → {}",
                                    rule.bind_addr, rule.bind_port, rule.target_port
                                ),
                            };
                            row()
                                .gap(px(8.))
                                .child(
                                    row()
                                        .flex_none()
                                        .h(px(18.))
                                        .px(px(6.))
                                        .rounded(px(5.))
                                        .bg(rgb(bg))
                                        .child(
                                            text(rule.kind.label(), 10.5, fg)
                                                .font_weight(FontWeight::SEMIBOLD),
                                        ),
                                )
                                .child(
                                    text(rule.name.clone(), 12., p.text)
                                        .font_weight(FontWeight::MEDIUM)
                                        .truncate(),
                                )
                                .child(
                                    text(route, 11.5, p.text_3)
                                        .font_family(MONO)
                                        .truncate(),
                                )
                        }))
                        .when(fwd_n > 3, |this| {
                            this.child(text(
                                match i18n::live() {
                                    Lang::ZhCn => format!("以及另外 {} 条转发…", fwd_n - 3),
                                    Lang::En => format!("and {} more…", fwd_n - 3),
                                },
                                11.5,
                                p.text_3,
                            ))
                        }),
                )
            })
            .child(
                row()
                    .justify_end()
                    .gap(px(10.))
                    .child(
                        button("quit-cancel", cancel_lbl)
                            .on_click(cx.listener(|this, _, window, cx| {
                                this.close_quit_dialog(window, cx)
                            }))
                            .build(p),
                    )
                    .child(
                        if any_busy { confirm.danger() } else { confirm.primary() }
                            .on_click(cx.listener(|this, _, window, cx| {
                                this.confirm_quit(window, cx)
                            }))
                            .build(p),
                    ),
            )
    }

    pub(super) fn auth_dialog(
        &self,
        auth: &connect::AuthModalState,
        cx: &mut Context<Self>,
        on_submit: impl Fn(&mut Self, &mut Window, &mut Context<Self>) + Clone + 'static,
        on_cancel: impl Fn(&mut Self, &mut Window, &mut Context<Self>) + Clone + 'static,
    ) -> AnyElement {
        let p = theme::current(cx);
        let cancel_btn = on_cancel.clone();
        let cancel_esc = on_cancel.clone();
        let header_sub = match i18n::live() {
            Lang::ZhCn => format!("{}（用户 {}）要求交互式身份验证：", auth.server, auth.user),
            Lang::En => format!("{} (user {}) requires interactive verification:", auth.server, auth.user),
        };
        let step_label = match i18n::live() {
            Lang::ZhCn => format!("第 {} 步问答", auth.step.max(1)),
            Lang::En => format!("Step {}", auth.step.max(1)),
        };
        let totp_pill = auth.totp_auto_filled.then(|| {
            let secs = auth.totp_refresh_in.unwrap_or(30);
            let msg = match i18n::live() {
                Lang::ZhCn => format!("已从系统钥匙串自动计算填充（{secs}s 后刷新）"),
                Lang::En => format!("Auto-filled from OS keychain (refreshes in {secs}s)"),
            };
            row()
                .flex_none()
                .px(px(10.))
                .py(px(5.))
                .gap(px(6.))
                .rounded(px(6.))
                .bg(rgb(p.ok_soft))
                .child(icon("circle-check", 13., p.ok))
                .child(text(msg, 11.5, p.ok_text))
        });

        div()
            .key_context("SshDialog")
            .absolute()
            .inset_0()
            .on_action(cx.listener(move |this, _: &CloseDialog, window, cx| {
                cancel_esc(this, window, cx)
            }))
            .child(overlay(
                p,
                dialog(p, 448.)
                .p(px(22.))
                .gap(px(12.))
                .child(
                    row()
                        .justify_between()
                        .child(
                            row()
                                .gap(px(9.))
                                .child(icon("shield-alert", 19., p.primary))
                                .child(title(p, i18n::tr("二次验证 · 动态口令", "Two-Factor Verification"))),
                        )
                        .child(clickable(p, icon_button(p, "auth-close", "x", 16.)).on_click(
                            cx.listener(move |this, _, window, cx| on_cancel(this, window, cx)),
                        )),
                )
                .child(
                    col()
                        .gap(px(3.))
                        .child(text(header_sub, 12.5, p.text_2))
                        .when(!auth.name.trim().is_empty(), |c| {
                            c.child(text(auth.name.clone(), 12., p.text).font_weight(FontWeight::MEDIUM))
                        })
                        .when(!auth.instructions.trim().is_empty(), |c| {
                            c.child(text(auth.instructions.clone(), 12., p.text_3))
                        }),
                )
                .children(auth.prompts.iter().zip(auth.inputs.iter()).enumerate().map(|(idx, (item, input))| {
                    let prompt_label = if item.prompt.trim().is_empty() {
                        i18n::tr("请输入动态验证码：", "Enter verification code:").to_string()
                    } else {
                        item.prompt.clone()
                    };
                    let styled = if auth.totp_auto_filled && idx == 0 {
                        let base = gpui::Styled::h(Input::new(input), px(44.))
                            .font_family(MONO)
                            .text_size(px(20.));
                        if !item.echo { base.mask_toggle() } else { base }
                    } else if !item.echo {
                        gpui::Styled::h(Input::new(input), px(38.))
                            .text_size(px(13.))
                            .mask_toggle()
                    } else {
                        gpui::Styled::h(Input::new(input), px(38.)).text_size(px(13.))
                    };
                    col()
                        .gap(px(5.))
                        .child(text(prompt_label, 12., p.text_3))
                        .child(styled)
                }))
                .children(totp_pill)
                .child(
                    row()
                        .mt(px(4.))
                        .justify_between()
                        .child(text(step_label, 11.5, p.text_3))
                        .child(
                            row()
                                .gap(px(9.))
                                .child(
                                    button("auth-cancel", i18n::tr("取消", "Cancel"))
                                        .on_click(cx.listener(move |this, _, window, cx| {
                                            cancel_btn(this, window, cx)
                                        }))
                                        .build(p),
                                )
                                .child(
                                    button("auth-submit", i18n::tr("验证登录", "Verify & Sign In"))
                                        .primary()
                                        .on_click(cx.listener(move |this, _, window, cx| {
                                            on_submit(this, window, cx)
                                        }))
                                        .build(p),
                                ),
                        ),
                ),
            ))
            .into_any_element()
    }

    pub(super) fn key_dialog(
        &self,
        server: String,
        pending: &PendingKey,
        cx: &mut Context<Self>,
        answer: impl Fn(&mut Self, bool, &mut Context<Self>) + Clone + 'static,
    ) -> AnyElement {
        let p = theme::current(cx);
        let c = copy::get();
        let line = |label: &'static str, value: String| {
            row()
                .items_start()
                .gap(px(12.))
                .child(text(label, 12.5, p.text_3).w(px(80.)).flex_none())
                .child(text(value, 12.5, p.text).flex_1().min_w_0())
        };
        let no = answer.clone();
        overlay(
            p,
            dialog(p, 520.)
                .p(px(24.))
                .gap(px(14.))
                .child(
                    row()
                        .gap(px(10.))
                        .child(icon("key-round", 20., p.primary))
                        .child(title(p, c.key_new_title)),
                )
                .child(text(c.key_new_body, 13., p.text_2))
                .child(
                    col()
                        .gap(px(6.))
                        .p(px(14.))
                        .rounded(px(9.))
                        .bg(rgb(p.tile))
                        .child(line(i18n::tr("服务器", "Server"), server))
                        .child(line(i18n::tr("算法", "Algorithm"), pending.algorithm.clone()))
                        .child(line(i18n::tr("指纹", "Fingerprint"), pending.fingerprint.clone())),
                )
                .child(
                    row()
                        .justify_end()
                        .gap(px(10.))
                        .child(
                            button("key-no", i18n::tr("取消连接", "Cancel"))
                                .on_click(cx.listener(move |this, _, _, cx| no(this, false, cx)))
                                .build(p),
                        )
                        .child(
                            button("key-yes", i18n::tr("指纹一致，继续", "Trust & Connect"))
                                .primary()
                                .on_click(cx.listener(move |this, _, _, cx| answer(this, true, cx)))
                                .build(p),
                        ),
                ),
        )
    }
}

/// key 表示记的是密钥的口令，不是密码。
fn remember(
    p: &Palette,
    id: &'static str,
    key: bool,
    on: bool,
    change: impl Fn(&bool, &mut Window, &mut App) + 'static,
) -> Div {
    let c = copy::get();
    let (label, note) = match key {
        true => (i18n::tr("记住口令", "Remember passphrase"), c.remember_key_note),
        false => (i18n::tr("记住密码", "Remember password"), c.remember_note),
    };
    row()
        .gap(px(10.))
        .child(
            Checkbox::new(id)
                .label(label)
                .checked(on)
                .small()
                .text_size(px(12.5))
                .on_click(change),
        )
        .child(text(note, 12., p.text_3).flex_1().min_w_0())
}

fn test_footer_badge(p: &Palette, test: &Test) -> Option<Div> {
    match &test.state {
        TestState::Running => Some(
            row()
                .flex_none()
                .gap(px(6.))
                .child(Spinner::new().small())
                .child(text(i18n::tr("正在测试", "Testing…"), 12., p.text_2)),
        ),
        TestState::Passed(took) => {
            let ms = took.as_millis();
            let msg = match (i18n::live(), test.via_jump) {
                (Lang::ZhCn, true) => format!("经跳板机连通 · {ms} ms"),
                (Lang::En, true) => format!("Connected via jump · {ms} ms"),
                (Lang::ZhCn, false) => format!("连接成功 · {ms} ms"),
                (Lang::En, false) => format!("Connected · {ms} ms"),
            };
            Some(
                row()
                    .flex_none()
                    .h(px(26.))
                    .px(px(9.))
                    .gap(px(5.))
                    .rounded(px(6.))
                    .bg(rgb(p.ok_soft))
                    .child(icon("circle-check", 13.5, p.ok))
                    .child(text(msg, 12., p.ok_text)),
            )
        }
        TestState::Failed(_) => None,
    }
}
