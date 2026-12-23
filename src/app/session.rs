//! 会话页：终端、右上角工具、快捷命令和状态栏。

use super::*;
use crate::copy;
use gpui::{AnyElement, FontWeight};
use home::soon;

const SHORTCUTS: [&str; 4] = ["df -h", "free -h", "uptime", "ls -lah"];

impl AppView {
    pub(super) fn session_page(&self, session: &Session, cx: &mut Context<Self>) -> impl IntoElement {
        let id = session.id;
        let view = session.view.clone();
        let tab = |id: &'static str, name: &str, label: &'static str, active: bool| {
            let tone = if active { PRIMARY } else { TEXT_2 };
            row()
                .id(id)
                .h(px(30.))
                .px(px(10.))
                .gap(px(6.))
                .rounded(px(7.))
                .when(active, |this| this.bg(rgb(ACTIVE)))
                .child(icon(name, 16., tone))
                .child(text(label, 13., tone))
        };
        let tools = row()
            .h(px(48.))
            .flex_none()
            .px(px(14.))
            .gap(px(6.))
            .border_b_1()
            .border_color(rgb(LINE))
            .child(tab("t-term", "square-terminal", "终端", true))
            .child(soon(tab("t-files", "folder", "文件管理", false)))
            .child(soon(tab("t-monitor", "activity", "监控", false)))
            .child(div().flex_1())
            .child(soon(icon_button("find", "search", 16.)))
            .child(clickable(icon_button("copy", "copy", 16.)).on_click(cx.listener({
                let view = view.clone();
                move |_, _, _, cx| {
                    view.update(cx, |view, cx| view.copy_selection(cx));
                }
            })))
            .child(clickable(icon_button("clear", "eraser", 16.)).on_click(cx.listener({
                let view = view.clone();
                move |_, _, _, cx| view.update(cx, |view, cx| view.clear(cx))
            })))
            .child(soon(tab("ai", "message-square", "AI 助手", false)))
            .child(clickable(icon_button("full", "maximize", 16.)).on_click(cx.listener(
                |this, _, _, cx| {
                    this.sidebar = !this.sidebar;
                    cx.notify();
                },
            )));

        let commands = row()
            .flex_none()
            .h(px(38.))
            .px(px(16.))
            .gap(px(8.))
            .border_t_1()
            .border_color(rgb(LINE))
            .child(text("快捷命令", 12., TEXT_3))
            .children(SHORTCUTS.iter().enumerate().map(|(index, command)| {
                let view = view.clone();
                clickable(row().id(("shortcut", index)).h(px(26.)).px(px(9.)).rounded(px(6.)))
                    .child(text(*command, 12., TEXT_2).font_family(if cfg!(target_os = "macos") {
                        "Menlo"
                    } else {
                        "Consolas"
                    }))
                    .on_click(cx.listener(move |_, _, window, cx| {
                        view.update(cx, |view, cx| view.fill_command(command, cx));
                        window.focus(&view.focus_handle(cx), cx);
                    }))
            }))
            .child(soon(icon_button("add-command", "plus", 15.)));

        let (state, tone, back) = match &session.status {
            Status::Connected => ("已连接", 0x0d7f57, 0xdff6ec),
            Status::Connecting => ("正在连接", 0x8a5b00, 0xfdf1d6),
            Status::Closed => ("已断开", TEXT_3, 0xedf2fb),
            Status::Failed(_) => ("没连上", RED, 0xfdecef),
        };
        let host = &session.host;
        let size = view.read(cx).size();
        let small = |content: String| text(content, 11.5, TEXT_3);
        let status = row()
            .flex_none()
            .h(px(28.))
            .px(px(16.))
            .gap(px(14.))
            .border_t_1()
            .border_color(rgb(LINE))
            .bg(rgb(SIDE))
            .child(
                row()
                    .h(px(18.))
                    .px(px(7.))
                    .rounded(px(5.))
                    .bg(rgb(back))
                    .child(text(state, 11., tone)),
            )
            .child(small(format!("{}@{}:{}", host.user, host.addr, host.port)).flex_1())
            .child(small(format!("{} × {}", size.cols, size.rows)))
            .child(small("UTF-8".into()))
            .child(small("xterm-256color".into()));

        col()
            .flex_1()
            .min_h_0()
            .bg(rgb(0xffffff))
            .child(tools)
            .child(
                div()
                    .relative()
                    .flex_1()
                    .min_h_0()
                    .pt(px(8.))
                    .pl(px(14.))
                    .pr(px(6.))
                    .child(view)
                    .children(self.notice(session, cx)),
            )
            .child(commands)
            .child(status)
            .children(self.key_dialog(id, session, cx))
    }

    /// 没连上或断开时，盖在终端上的说明。断开后的屏幕内容还看得见。
    fn notice(&self, session: &Session, cx: &mut Context<Self>) -> Option<AnyElement> {
        let host = session.host.clone();
        let retry = button("retry", "重新连接")
            .icon("terminal")
            .primary()
            .on_click(cx.listener(move |this, _, window, cx| {
                this.ask_password(host.clone(), window, cx)
            }))
            .build();
        let bottom = |content: String, retry: gpui::Stateful<gpui::Div>| {
            row()
                .absolute()
                .left(px(14.))
                .right(px(14.))
                .bottom(px(10.))
                .p(px(12.))
                .gap(px(10.))
                .rounded(px(10.))
                .bg(rgb(0xffffff))
                .border_1()
                .border_color(rgb(LINE))
                .shadow(shadow(0x2b51961f, 3., 14.))
                .child(icon("cable", 17., TEXT_2))
                .child(text(content, 13., TEXT).flex_1())
                .child(retry)
                .into_any_element()
        };
        let (title, detail, retry) = match &session.status {
            Status::Connected => return None,
            Status::Closed => return Some(bottom("会话已经结束。".into(), retry)),
            Status::Failed(Failure::Lost(why)) => {
                return Some(bottom(format!("连接断开了：{why}"), retry));
            }
            Status::Connecting => ("正在连接", session.host.addr.clone(), None),
            Status::Failed(Failure::Auth) => ("登录失败", copy::AUTH_FAILED.into(), Some(retry)),
            Status::Failed(Failure::KeyDeclined) => {
                ("已取消连接", "你没有确认这台服务器的指纹。".into(), Some(retry))
            }
            Status::Failed(Failure::Connect(why)) => {
                ("连接失败", format!("{}\n{why}", copy::CONNECT_FAILED), Some(retry))
            }
            // 指纹变了：故意不给“仍然连接”的按钮。
            Status::Failed(Failure::KeyChanged { saved, got }) => (
                copy::KEY_CHANGED_TITLE,
                format!("{}\n\n上次记下的：{saved}\n这次收到的：{got}", copy::KEY_CHANGED_BODY),
                None,
            ),
        };
        let danger = matches!(session.status, Status::Failed(_));
        Some(
            col()
                .absolute()
                .inset_0()
                .items_center()
                .justify_center()
                .bg(rgb(0xffffff))
                .child(
                    col()
                        .w(px(470.))
                        .items_center()
                        .gap(px(8.))
                        .child(icon(
                            if danger { "triangle-alert" } else { "cable" },
                            34.,
                            if danger { RED } else { PRIMARY },
                        ))
                        .child(text(title, 17., TEXT).font_weight(FontWeight::SEMIBOLD))
                        .child(text(detail, 13., TEXT_2).w_full().text_center())
                        .children(retry.map(|retry| div().mt(px(10.)).child(retry))),
                )
                .into_any_element(),
        )
    }

    fn key_dialog(&self, id: usize, session: &Session, cx: &mut Context<Self>) -> Option<AnyElement> {
        let pending = session.pending_key.as_ref()?;
        let host = &session.host;
        let line = |label: &'static str, value: String| {
            row()
                .items_start()
                .gap(px(12.))
                .child(text(label, 12.5, TEXT_3).w(px(64.)).flex_none())
                .child(text(value, 12.5, TEXT).flex_1().min_w_0())
        };
        Some(overlay(
            dialog(500.)
                .p(px(24.))
                .gap(px(14.))
                .child(
                    row()
                        .gap(px(10.))
                        .child(icon("key-round", 20., PRIMARY))
                        .child(text(copy::KEY_NEW_TITLE, 16., TEXT).font_weight(FontWeight::SEMIBOLD)),
                )
                .child(text(copy::KEY_NEW_BODY, 13., TEXT_2))
                .child(
                    col()
                        .gap(px(6.))
                        .p(px(14.))
                        .rounded(px(9.))
                        .bg(rgb(TILE))
                        .child(line("服务器", format!("{}:{}", host.addr, host.port)))
                        .child(line("算法", pending.algorithm.clone()))
                        .child(line("指纹", pending.fingerprint.clone())),
                )
                .child(
                    row()
                        .justify_end()
                        .gap(px(10.))
                        .child(
                            button("key-no", "取消连接")
                                .on_click(cx.listener(move |this, _, _, cx| {
                                    this.answer_key(id, false, cx)
                                }))
                                .build(),
                        )
                        .child(
                            button("key-yes", "指纹一致，继续")
                                .primary()
                                .on_click(cx.listener(move |this, _, _, cx| {
                                    this.answer_key(id, true, cx)
                                }))
                                .build(),
                        ),
                ),
        ))
    }
}
