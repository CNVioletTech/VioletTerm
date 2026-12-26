//! 偏好设置弹窗：颜色主题、跟随系统、终端字号预览，和快捷键提示。
//! 弹窗里改主题和字号会实时预览；点“完成”才保存，点“取消”或按 Esc 恢复打开前的样子。

use super::{dialogs::title, *};
use crate::{
    copy,
    theme::{self, Palette, ThemeId},
};
use gpui::{Div, FontWeight, Stateful};
use gpui_component::{
    slider::{Slider, SliderEvent, SliderState},
    switch::Switch,
};

pub(super) struct Prefs {
    /// 打开弹窗前的设置，取消时恢复用。
    pub saved: Settings,
    /// 正在调整的草稿。
    pub draft: Settings,
    pub slider: Entity<SliderState>,
    _slider: Subscription,
}

impl AppView {
    pub(super) fn open_settings(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        // 已有别的弹窗开着时不再叠开，免得把填了一半的表单顶掉。
        if self.has_modal() {
            return;
        }
        self.menu = None;
        self.unlocking = None;
        let saved = self.settings.clone();
        let size = saved.font_size.map_or_else(FontSize::default, FontSize::clamped).0;
        let slider = cx.new(|_| {
            SliderState::new()
                .min(10.)
                .max(28.)
                .step(1.)
                .default_value(size as f32)
        });
        let _slider = cx.subscribe_in(&slider, window, |this, _, event: &SliderEvent, window, cx| {
            let (SliderEvent::Change(value) | SliderEvent::Release(value)) = event;
            let next = FontSize::clamped(value.end().round() as u8);
            this.preview_font_size(next, window, cx);
        });
        self.dialog = Some(Dialog::Settings(Prefs {
            draft: saved.clone(),
            saved,
            slider,
            _slider,
        }));
        window.focus(&self.dialog_focus, cx);
        cx.notify();
    }

    pub(super) fn preview_font_size(
        &mut self,
        next: FontSize,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if let Some(Dialog::Settings(prefs)) = &mut self.dialog {
            prefs.draft.font_size = Some(next.0);
        }
        cx.set_global(next);
        window.refresh();
        cx.notify();
    }

    pub(super) fn toggle_follow_system(&mut self, on: bool, cx: &mut Context<Self>) {
        let Some(Dialog::Settings(prefs)) = &mut self.dialog else {
            return;
        };
        if prefs.draft.follow_system == on {
            return;
        }
        if !on {
            // 关掉“跟随系统”时留在当前看到的这套主题，画面不会突然跳走。
            prefs.draft.theme = prefs.draft.resolved_theme(self.system_dark);
        }
        prefs.draft.follow_system = on;
        let active = prefs.draft.resolved_theme(self.system_dark);
        apply_theme(active, cx);
        cx.notify();
    }

    pub(super) fn pick_draft_theme(&mut self, id: ThemeId, cx: &mut Context<Self>) {
        let Some(Dialog::Settings(prefs)) = &mut self.dialog else {
            return;
        };
        if id.is_dark() {
            prefs.draft.dark_theme = id;
        } else {
            prefs.draft.light_theme = id;
        }
        if !prefs.draft.follow_system {
            prefs.draft.theme = id;
        }
        let active = prefs.draft.resolved_theme(self.system_dark);
        apply_theme(active, cx);
        cx.notify();
    }

    /// 取消或关掉弹窗时，把预览过的主题和字号退回打开前的样子。
    pub(super) fn revert_settings(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(Dialog::Settings(prefs)) = &self.dialog {
            let saved = prefs.saved.clone();
            let size = saved.font_size.map_or_else(FontSize::default, FontSize::clamped);
            cx.set_global(size);
            apply_theme(saved.resolved_theme(self.system_dark), cx);
            window.refresh();
        }
    }

    pub(super) fn save_settings(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(Dialog::Settings(prefs)) = self.dialog.take() else {
            return;
        };
        self.settings = prefs.draft;
        let size = self.settings.font_size.map_or_else(FontSize::default, FontSize::clamped);
        cx.set_global(size);
        apply_theme(self.settings.resolved_theme(self.system_dark), cx);
        if let Err(err) = self.settings.save(&store::data_dir()) {
            self.warn(format!("设置没存下来：{err}"), window, cx);
        }
        window.refresh();
        self.show(self.active, window, cx);
    }

    /// 从顶栏调色盘菜单一键切主题，立刻生效并保存。
    pub(super) fn quick_theme(&mut self, id: ThemeId, window: &mut Window, cx: &mut Context<Self>) {
        self.settings.follow_system = false;
        self.settings.theme = id;
        if id.is_dark() {
            self.settings.dark_theme = id;
        } else {
            self.settings.light_theme = id;
        }
        apply_theme(id, cx);
        if let Err(err) = self.settings.save(&store::data_dir()) {
            self.warn(format!("主题没存下来：{err}"), window, cx);
        }
        cx.notify();
    }

    /// 从顶栏调色盘菜单开关“跟随系统”，立刻生效并保存。
    pub(super) fn quick_follow_system(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let on = !self.settings.follow_system;
        if !on {
            self.settings.theme = self.settings.resolved_theme(self.system_dark);
        }
        self.settings.follow_system = on;
        apply_theme(self.settings.resolved_theme(self.system_dark), cx);
        if let Err(err) = self.settings.save(&store::data_dir()) {
            self.warn(format!("主题没存下来：{err}"), window, cx);
        }
        cx.notify();
    }

    pub(super) fn settings_dialog(&self, prefs: &Prefs, cx: &mut Context<Self>) -> Div {
        let p = theme::current(cx);
        let draft = &prefs.draft;
        let size = draft.font_size.map_or_else(FontSize::default, FontSize::clamped).0;
        let mac = cfg!(target_os = "macos");
        let theme_card = |id: ThemeId| -> Stateful<Div> {
            let on = if draft.follow_system {
                id == draft.light_theme || id == draft.dark_theme
            } else {
                id == draft.theme
            };
            let hover = p.active;
            row()
                .id(SharedString::from(format!("theme-{}", id.label())))
                .flex_1()
                .min_w_0()
                .h(px(46.))
                .px(px(12.))
                .gap(px(11.))
                .rounded(px(8.))
                .border_1()
                .cursor_pointer()
                .map(|this| {
                    if on {
                        this.bg(rgb(p.active)).border_color(rgb(p.primary))
                    } else {
                        this.bg(rgb(p.control))
                            .border_color(rgb(p.control_line))
                            .hover(move |style| style.bg(rgb(hover)))
                    }
                })
                .child(swatch(id, 38., 26.))
                .child(
                    text(id.label(), 13., if on { p.primary } else { p.text })
                        .flex_1()
                        .when(on, |this| this.font_weight(FontWeight::MEDIUM)),
                )
                .when(on, |this| this.child(icon("check", 16., p.primary)))
                .on_click(cx.listener(move |this, _, _, cx| this.pick_draft_theme(id, cx)))
        };
        let shortcuts = if mac {
            [("⌘ F", "终端查找"), ("⌘ K", "搜索主机"), ("⌘ T", "新建连接")]
        } else {
            [("Ctrl+Shift+F", "终端查找"), ("Ctrl+Shift+K", "搜索主机"), ("Ctrl+Shift+T", "新建连接")]
        };
        let line_height = px((size as f32 * 1.5).round());

        dialog(p, if mac { 476. } else { 520. })
            .px(px(24.))
            .pt(px(20.))
            .pb(px(22.))
            .gap(px(14.))
            .child(
                row()
                    .justify_between()
                    .child(title(p, "偏好设置"))
                    .child(clickable(p, icon_button(p, "close-settings", "x", 17.)).on_click(
                        cx.listener(|this, _, window, cx| this.close_dialog(window, cx)),
                    )),
            )
            .child(text("颜色主题", 13.5, p.text).font_weight(FontWeight::SEMIBOLD))
            .child(
                row()
                    .id("follow-system-row")
                    .gap(px(12.))
                    .min_h(px(56.))
                    .px(px(14.))
                    .py(px(8.))
                    .rounded(px(8.))
                    .border_1()
                    .border_color(rgb(p.control_line))
                    .bg(rgb(p.control))
                    .child(icon("monitor-cog", 19., p.text_2))
                    .child(
                        col()
                            .flex_1()
                            .min_w_0()
                            .child(text("跟随系统", 13., p.text).font_weight(FontWeight::MEDIUM))
                            .child(text(copy::FOLLOW_SYSTEM_NOTE, 12., p.text_3)),
                    )
                    .child(
                        Switch::new("follow-system")
                            .checked(draft.follow_system)
                            .on_click(cx.listener(|this, on: &bool, _, cx| {
                                this.toggle_follow_system(*on, cx)
                            })),
                    ),
            )
            .child(
                row()
                    .gap(px(10.))
                    .child(text("浅色", 12., p.text_3).w(px(28.)).flex_none())
                    .children(ThemeId::LIGHT.into_iter().map(theme_card)),
            )
            .child(
                row()
                    .gap(px(10.))
                    .child(text("深色", 12., p.text_3).w(px(28.)).flex_none())
                    .children(ThemeId::DARK.into_iter().map(theme_card)),
            )
            .child(
                row()
                    .mt(px(4.))
                    .justify_between()
                    .child(text("终端字号", 13.5, p.text).font_weight(FontWeight::SEMIBOLD))
                    .child(text(format!("{size} px"), 13., p.text_2)),
            )
            .child(
                row()
                    .gap(px(12.))
                    .child(text("小", 12., p.text_3).flex_none())
                    .child(div().flex_1().child(Slider::new(&prefs.slider)))
                    .child(text("大", 15., p.text_3).flex_none()),
            )
            .child(
                row()
                    .px(px(14.))
                    .py(px(12.))
                    .rounded(px(8.))
                    .border_1()
                    .border_color(rgb(p.control_line))
                    .bg(rgb(p.term_bg))
                    .font_family(MONO)
                    .text_size(px(size as f32))
                    .line_height(line_height)
                    .child(div().text_color(rgb(p.term_ansi[2])).child("ops@web"))
                    .child(div().text_color(rgb(p.term_fg)).child(":"))
                    .child(div().text_color(rgb(p.term_ansi[4])).child("~"))
                    .child(div().text_color(rgb(p.term_fg)).child("$ df -h")),
            )
            .child(text("快捷键", 13.5, p.text).mt(px(4.)).font_weight(FontWeight::SEMIBOLD))
            .child(
                row()
                    .justify_between()
                    .gap(px(if mac { 10. } else { 12. }))
                    .children(shortcuts.into_iter().map(|(key, label)| {
                        row()
                            .gap(px(if mac { 7. } else { 6. }))
                            .child(kbd(p, key, mac))
                            .child(text(label, 12.5, p.text_2))
                    })),
            )
            .child(
                row()
                    .mt(px(4.))
                    .justify_end()
                    .gap(px(10.))
                    .child(
                        button("cancel", "取消")
                            .on_click(cx.listener(|this, _, window, cx| this.close_dialog(window, cx)))
                            .build(p),
                    )
                    .child(
                        button("done", "完成")
                            .primary()
                            .on_click(cx.listener(|this, _, window, cx| this.save_settings(window, cx)))
                            .build(p),
                    ),
            )
    }
}

fn kbd(p: &Palette, label: &'static str, mac: bool) -> Div {
    row()
        .h(px(22.))
        .px(px(if mac { 7. } else { 6. }))
        .rounded(px(6.))
        .border_1()
        .border_color(rgb(p.control_line))
        .bg(rgb(p.tile))
        .child(text(label, if mac { 12. } else { 11.5 }, p.text_2))
}
