//! 终端右上角的查找条。每个会话各有各的，切走再切回来还在。

use super::*;
use gpui::Div;
use gpui_component::input::Input;
use crate::{copy, i18n, term::MAX_MATCHES, theme};

pub(super) struct FindBar {
    pub input: Entity<InputState>,
    _events: Subscription,
}

impl AppView {
    /// 打开查找条；已经开着就把光标放回去，选中里面的字，方便直接换一个。
    pub(super) fn open_find(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(id) = self.active.filter(|_| !self.has_modal()) else {
            return;
        };
        // 查找条是终端的，看着文件时不出来。
        let Some(session) = self.session(id).filter(|s| s.tab == Tab::Terminal) else {
            return;
        };
        if let Some(find) = &session.find {
            return find.input.update(cx, |input, cx| {
                input.focus(window, cx);
                input.select_all(window, cx);
            });
        }
        let view = session.view.clone();
        let input = Self::input(i18n::tr("查找", "Find"), "", false, window, cx);
        input.update(cx, |input, cx| input.focus(window, cx));
        let mut last = SharedString::default();
        let _events = cx.subscribe(&input, move |_, input, event: &InputEvent, cx| {
            match event {
                // 按回车时输入框也会说“变了”，字没变就别重新找，不然又跳回最下面。
                InputEvent::Change => {
                    let query = input.read(cx).value();
                    if query != last {
                        view.update(cx, |view, cx| view.find(&query, cx));
                        last = query;
                    }
                }
                // 终端里新的在下面，所以回车往上找，加 Shift 往下找。
                InputEvent::PressEnter { shift, .. } => {
                    let down = *shift;
                    view.update(cx, |view, cx| view.find_step(down, cx));
                }
                _ => return,
            }
            cx.notify();
        });
        if let Some(session) = self.session_mut(id) {
            session.find = Some(FindBar { input, _events });
        }
        cx.notify();
    }

    pub(super) fn close_find_for(
        &mut self,
        id: usize,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if let Some(session) = self.session_mut(id)
            && session.find.take().is_some()
        {
            session.view.clone().update(cx, |view, cx| view.find("", cx));
            self.show(self.active, window, cx);
        }
    }

    pub(super) fn find_bar(&self, session: &Session, cx: &mut Context<Self>) -> Option<Div> {
        let p = theme::current(cx);
        let sid = session.id;
        let find = session.find.as_ref()?;
        let (current, count) = session.view.read(cx).found();
        let result = match count {
            _ if find.input.read(cx).value().is_empty() => String::new(),
            0 => copy::get().not_found.into(),
            MAX_MATCHES => format!("{current} / {MAX_MATCHES}+"),
            _ => format!("{current} / {count}"),
        };
        let step = |id: (&'static str, usize), name: &str, down: bool| {
            let view = session.view.clone();
            clickable(p, icon_button(p, id, name, 16.)).on_click(cx.listener(move |_, _, _, cx| {
                view.update(cx, |view, cx| view.find_step(down, cx));
                cx.notify();
            }))
        };
        let up = step(("find-up", session.id), "chevron-up", false);
        let down = step(("find-down", session.id), "chevron-down", true);
        let input = Input::new(&find.input)
            .prefix(icon("search", 14., p.text_3))
            .suffix(text(result, 12., p.text_3).flex_none());
        Some(
            row()
                .key_context("SshFind")
                .on_action(cx.listener(move |this, _: &CloseFind, window, cx| {
                    this.close_find_for(sid, window, cx)
                }))
                .occlude()
                .absolute()
                .right(px(16.))
                .top(px(10.))
                .w(px(356.))
                .h(px(42.))
                .px(px(7.))
                .gap(px(2.))
                .rounded(px(10.))
                .bg(rgb(p.pop))
                .border_1()
                .border_color(rgb(p.pop_line))
                .shadow(shadow(p.shadow_menu, 6., 22.))
                // Input 自己的 h 只管多行；单行的高度要从通用样式里设。
                .child(gpui::Styled::h(input, px(28.)).flex_1().min_w_0().mr(px(4.)).text_size(px(12.5)))
                .child(up)
                .child(down)
                .child(clickable(p, icon_button(p, ("find-close", sid), "x", 16.)).on_click(
                    cx.listener(move |this, _, window, cx| this.close_find_for(sid, window, cx)),
                )),
        )
    }
}
