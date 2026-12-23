//! 新建连接、输入密码两个弹窗。

use super::*;
use crate::copy;
use gpui::{AnyElement, Div, FontWeight, img};
use gpui_component::input::Input;
use home::soon;

fn field(label: &'static str, input: &Entity<InputState>, secret: bool) -> Div {
    let input = Input::new(input).h(px(36.)).text_size(px(13.));
    col()
        .flex_1()
        .min_w_0()
        .gap(px(6.))
        .child(text(label, 12.5, TEXT))
        .child(if secret { input.mask_toggle() } else { input })
}

fn problem(error: &Option<SharedString>) -> Option<Div> {
    let error = error.clone()?;
    Some(
        row()
            .gap(px(7.))
            .child(icon("triangle-alert", 15., RED))
            .child(text(error, 12.5, RED)),
    )
}

impl AppView {
    pub(super) fn render_dialog(&self, cx: &mut Context<Self>) -> Option<AnyElement> {
        let content = match self.dialog.as_ref()? {
            Dialog::New(form) => self.new_dialog(form, cx),
            Dialog::Password(ask) => self.password_dialog(ask, cx),
        };
        Some(overlay(
            div()
                .key_context("SshDialog")
                .on_action(cx.listener(|this, _: &CloseDialog, window, cx| {
                    this.close_dialog(window, cx)
                }))
                .child(content),
        ))
    }

    fn new_dialog(&self, form: &Form, cx: &mut Context<Self>) -> Div {
        let kind = |id: &'static str, name: &str, label: &'static str, active: bool| {
            let tone = if active { PRIMARY } else { TEXT_2 };
            row()
                .id(id)
                .h(px(46.))
                .px(px(13.))
                .gap(px(12.))
                .rounded(px(8.))
                .when(active, |this| this.bg(rgb(ACTIVE)))
                .child(icon(name, 18., tone))
                .child(text(label, 13.5, tone))
        };
        dialog(720.)
            .h(px(620.))
            .child(
                row()
                    .flex_none()
                    .h(px(56.))
                    .px(px(22.))
                    .justify_between()
                    .border_b_1()
                    .border_color(rgb(LINE))
                    .child(text("新建连接", 16., TEXT).font_weight(FontWeight::SEMIBOLD))
                    .child(clickable(icon_button("close-dialog", "x", 17.)).on_click(cx.listener(
                        |this, _, window, cx| this.close_dialog(window, cx),
                    ))),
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
                            .bg(gradient(180., 0xf3f7ff, 0xf9fbff))
                            .border_r_1()
                            .border_color(rgb(LINE))
                            .child(kind("k-ssh", "hard-drive", "SSH 连接", true))
                            .child(soon(kind("k-telnet", "square-terminal", "Telnet 连接", false)))
                            .child(soon(kind("k-rdp", "monitor", "RDP 连接", false)))
                            .child(soon(kind("k-sftp", "folder", "SFTP 连接", false)))
                            .child(soon(kind("k-serial", "cable", "串口连接", false)))
                            .child(div().flex_1())
                            .child(img("images/banner.svg").w(px(160.)).h(px(89.)).mb(px(20.))),
                    )
                    .child(
                        col()
                            .flex_1()
                            .min_w_0()
                            .px(px(28.))
                            .pt(px(22.))
                            .pb(px(20.))
                            .gap(px(14.))
                            .child(field("服务器名称", &form.name, false).flex_none())
                            .child(field("服务器地址", &form.addr, false).flex_none())
                            .child(
                                row()
                                    .gap(px(18.))
                                    .child(field("端口", &form.port, false))
                                    .child(field("所属分组", &form.group, false)),
                            )
                            .child(field("用户名", &form.user, false).flex_none())
                            .child(
                                field("密码", &form.password, true)
                                    .flex_none()
                                    .child(text(copy::PASSWORD_NOTE, 12., TEXT_3)),
                            )
                            .children(problem(&form.error))
                            .child(div().flex_1())
                            .child(
                                row()
                                    .pt(px(14.))
                                    .border_t_1()
                                    .border_color(rgb(LINE))
                                    .justify_end()
                                    .gap(px(12.))
                                    .child(
                                        button("cancel", "取消")
                                            .height(38.)
                                            .on_click(cx.listener(|this, _, window, cx| {
                                                this.close_dialog(window, cx)
                                            }))
                                            .build(),
                                    )
                                    .child(
                                        button("save", "仅保存")
                                            .height(38.)
                                            .on_click(cx.listener(|this, _, window, cx| {
                                                this.submit_form(false, window, cx)
                                            }))
                                            .build(),
                                    )
                                    .child(
                                        button("save-connect", "保存并连接")
                                            .height(38.)
                                            .primary()
                                            .on_click(cx.listener(|this, _, window, cx| {
                                                this.submit_form(true, window, cx)
                                            }))
                                            .build(),
                                    ),
                            ),
                    ),
            )
    }

    fn password_dialog(&self, ask: &AskPassword, cx: &mut Context<Self>) -> Div {
        let host = &ask.host;
        dialog(440.)
            .p(px(24.))
            .gap(px(14.))
            .child(
                text(format!("连接 {}", host.name), 16., TEXT).font_weight(FontWeight::SEMIBOLD),
            )
            .child(text(
                format!("{}@{}:{}", host.user, host.addr, host.port),
                12.5,
                TEXT_3,
            ))
            .child(
                field("密码", &ask.password, true)
                    .flex_none()
                    .child(text(copy::PASSWORD_NOTE, 12., TEXT_3)),
            )
            .children(problem(&ask.error))
            .child(
                row()
                    .justify_end()
                    .gap(px(10.))
                    .child(
                        button("cancel", "取消")
                            .on_click(cx.listener(|this, _, window, cx| {
                                this.close_dialog(window, cx)
                            }))
                            .build(),
                    )
                    .child(
                        button("go", "连接")
                            .primary()
                            .on_click(cx.listener(|this, _, window, cx| {
                                this.submit_password(window, cx)
                            }))
                            .build(),
                    ),
            )
    }
}
