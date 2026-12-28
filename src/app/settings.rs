//! 偏好设置弹窗：界面语言、颜色主题、跟随系统、终端字号预览，和快捷键提示。
//! 弹窗里改语言、主题和字号会实时预览；点“完成”才保存，点“取消”或按 Esc 恢复打开前的样子。

use super::{dialogs::title, *};
use crate::{
    copy,
    i18n::{self, Lang, LanguagePref},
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

    /// 切换生效语言，并同步刷新已存在的长驻输入框占位符（搜索框、终端查找条、AI 输入框）。
    pub(super) fn apply_active_language(
        &mut self,
        lang: Lang,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if i18n::current(cx) == lang && i18n::live() == lang {
            return;
        }
        i18n::apply_language(lang, cx);
        let search_hint = i18n::tr("搜索主机", "Search hosts");
        self.search
            .update(cx, |input, cx| input.set_placeholder(search_hint, window, cx));
        self.refresh_broadcast_placeholder(window, cx);
        let find_hint = i18n::tr("查找", "Find");
        let ai_hint = self.ai_input_placeholder();
        for session in &self.sessions {
            if let Some(find) = &session.find {
                find.input
                    .update(cx, |input, cx| input.set_placeholder(find_hint, window, cx));
            }
            if let Some(input) = &session.ai.input {
                input.update(cx, |state, cx| state.set_placeholder(ai_hint, window, cx));
            }
            if let Some(files) = &session.files {
                files.update(cx, |files, cx| {
                    let pane = files.pane(crate::files::Side::Local);
                    if pane.at.is_drives() {
                        let shown = pane.at.shown();
                        pane.path.update(cx, |path, cx| path.set_value(shown, window, cx));
                    }
                });
            }
        }
        window.refresh();
        cx.notify();
    }

    pub(super) fn pick_draft_language(
        &mut self,
        pref: LanguagePref,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(Dialog::Settings(prefs)) = &mut self.dialog else {
            return;
        };
        if prefs.draft.language == pref {
            return;
        }
        prefs.draft.language = pref;
        let resolved = pref.resolve(self.system_lang);
        self.apply_active_language(resolved, window, cx);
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

    /// 取消或关掉弹窗时，把预览过的语言、主题和字号退回打开前的样子。
    pub(super) fn revert_settings(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let saved = match &self.dialog {
            Some(Dialog::Settings(prefs)) => prefs.saved.clone(),
            _ => return,
        };
        let size = saved.font_size.map_or_else(FontSize::default, FontSize::clamped);
        cx.set_global(size);
        apply_theme(saved.resolved_theme(self.system_dark), cx);
        self.apply_active_language(saved.language.resolve(self.system_lang), window, cx);
        window.refresh();
    }

    pub(super) fn save_settings(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(Dialog::Settings(prefs)) = self.dialog.take() else {
            return;
        };
        self.settings = prefs.draft;
        let size = self.settings.font_size.map_or_else(FontSize::default, FontSize::clamped);
        cx.set_global(size);
        apply_theme(self.settings.resolved_theme(self.system_dark), cx);
        let lang = self.settings.language.resolve(self.system_lang);
        self.apply_active_language(lang, window, cx);
        if let Err(err) = self.settings.save(&store::data_dir()) {
            self.warn(
                match i18n::live() {
                    Lang::ZhCn => format!("设置没存下来：{err}"),
                    Lang::En => format!("Failed to save settings: {err}"),
                },
                window,
                cx,
            );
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
            self.warn(
                match i18n::live() {
                    Lang::ZhCn => format!("主题没存下来：{err}"),
                    Lang::En => format!("Failed to save theme: {err}"),
                },
                window,
                cx,
            );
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
            self.warn(
                match i18n::live() {
                    Lang::ZhCn => format!("主题没存下来：{err}"),
                    Lang::En => format!("Failed to save theme: {err}"),
                },
                window,
                cx,
            );
        }
        cx.notify();
    }

    pub(super) fn settings_dialog(
        &self,
        prefs: &Prefs,
        window: &Window,
        cx: &mut Context<Self>,
    ) -> Div {
        let p = theme::current(cx);
        let c = copy::get();
        let draft = &prefs.draft;
        let size = draft.font_size.map_or_else(FontSize::default, FontSize::clamped).0;
        let mac = cfg!(target_os = "macos");
        let lang_hint = if draft.language == LanguagePref::Auto {
            match i18n::live() {
                Lang::ZhCn => format!("当前跟随系统：{}", self.system_lang.native_name()),
                Lang::En => format!("System: {}", self.system_lang.native_name()),
            }
        } else {
            i18n::tr("立即生效，无需重启", "Applies immediately, no restart").into()
        };
        let lang_tab = |pref: LanguagePref| -> Stateful<Div> {
            let on = draft.language == pref;
            let hover = p.active;
            row()
                .id(SharedString::from(format!("lang-{}", pref.id())))
                .flex_1()
                .min_w_0()
                .h(px(32.))
                .px(px(8.))
                .gap(px(6.))
                .justify_center()
                .rounded(px(7.))
                .cursor_pointer()
                .map(|this| {
                    if on {
                        this.bg(rgb(p.card)).shadow(shadow(p.shadow_tab, 1., 4.))
                    } else {
                        this.hover(move |style| style.bg(rgb(hover)))
                    }
                })
                .when(pref == LanguagePref::Auto, |this| {
                    this.child(icon("globe", 14., if on { p.primary } else { p.text_2 }))
                })
                .child(
                    text(pref.label(), 12.5, if on { p.primary } else { p.text_2 })
                        .font_weight(if on { FontWeight::SEMIBOLD } else { FontWeight::MEDIUM })
                        .truncate(),
                )
                .on_click(cx.listener(move |this, _, window, cx| {
                    this.pick_draft_language(pref, window, cx)
                }))
        };
        let theme_card = |id: ThemeId| -> Stateful<Div> {
            let on = if draft.follow_system {
                id == draft.light_theme || id == draft.dark_theme
            } else {
                id == draft.theme
            };
            let hover = p.active;
            row()
                .id(SharedString::from(format!("theme-{}", id.key())))
                .flex_1()
                .min_w_0()
                .h(px(42.))
                .px(px(11.))
                .gap(px(10.))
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
                        .truncate()
                        .when(on, |this| this.font_weight(FontWeight::MEDIUM)),
                )
                .when(on, |this| this.child(icon("check", 15., p.primary)))
                .on_click(cx.listener(move |this, _, _, cx| this.pick_draft_theme(id, cx)))
        };
        let shortcuts = if mac {
            [
                ("⌘ F", i18n::tr("终端查找", "Find")),
                ("⌘ K", i18n::tr("搜索主机", "Search Hosts")),
                ("⌘ T", i18n::tr("新建连接", "New Connection")),
                ("⌘⇧B", i18n::tr("多执行", "Multi-Exec")),
            ]
        } else {
            [
                ("Ctrl+Shift+F", i18n::tr("终端查找", "Find")),
                ("Ctrl+Shift+K", i18n::tr("搜索主机", "Search Hosts")),
                ("Ctrl+Shift+T", i18n::tr("新建连接", "New Connection")),
                ("Ctrl+Shift+B", i18n::tr("多执行", "Multi-Exec")),
            ]
        };
        let line_height = px((size as f32 * 1.5).round());
        let max_body_h = (window.viewport_size().height - px(164.)).max(px(280.));

        dialog(p, if mac { 508. } else { 584. })
            .px(px(24.))
            .pt(px(18.))
            .pb(px(20.))
            .gap(px(12.))
            .child(
                row()
                    .justify_between()
                    .child(title(p, i18n::tr("偏好设置", "Preferences")))
                    .child(clickable(p, icon_button(p, "close-settings", "x", 17.)).on_click(
                        cx.listener(|this, _, window, cx| this.close_dialog(window, cx)),
                    )),
            )
            .child(
                col()
                    .id("settings-scroll")
                    .max_h(max_body_h)
                    .overflow_y_scroll()
                    .gap(px(11.))
                    .child(
                        row()
                            .justify_between()
                            .gap(px(8.))
                            .child(
                                text(i18n::tr("界面语言", "Language"), 13.5, p.text)
                                    .font_weight(FontWeight::SEMIBOLD),
                            )
                            .child(text(lang_hint, 11.5, p.text_3)),
                    )
                    .child(
                        row()
                            .p(px(3.))
                            .gap(px(4.))
                            .rounded(px(9.))
                            .bg(rgb(p.field))
                            .border_1()
                            .border_color(rgb(p.field_line))
                            .children(LanguagePref::ALL.into_iter().map(lang_tab)),
                    )
                    .child(
                        text(i18n::tr("颜色主题", "Color Theme"), 13.5, p.text)
                            .mt(px(2.))
                            .font_weight(FontWeight::SEMIBOLD),
                    )
                    .child(
                        row()
                            .id("follow-system-row")
                            .gap(px(12.))
                            .min_h(px(52.))
                            .px(px(14.))
                            .py(px(7.))
                            .rounded(px(8.))
                            .border_1()
                            .border_color(rgb(p.control_line))
                            .bg(rgb(p.control))
                            .child(icon("monitor-cog", 19., p.text_2))
                            .child(
                                col()
                                    .flex_1()
                                    .min_w_0()
                                    .child(
                                        text(i18n::tr("跟随系统", "Follow System"), 13., p.text)
                                            .font_weight(FontWeight::MEDIUM),
                                    )
                                    .child(text(c.follow_system_note, 12., p.text_3)),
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
                            .child(
                                text(i18n::tr("浅色", "Light"), 12., p.text_3)
                                    .w(px(36.))
                                    .flex_none(),
                            )
                            .children(ThemeId::LIGHT.into_iter().map(theme_card)),
                    )
                    .child(
                        row()
                            .gap(px(10.))
                            .child(
                                text(i18n::tr("深色", "Dark"), 12., p.text_3)
                                    .w(px(36.))
                                    .flex_none(),
                            )
                            .children(ThemeId::DARK.into_iter().map(theme_card)),
                    )
                    .child(
                        row()
                            .mt(px(2.))
                            .justify_between()
                            .child(
                                text(i18n::tr("终端字号", "Terminal Font Size"), 13.5, p.text)
                                    .font_weight(FontWeight::SEMIBOLD),
                            )
                            .child(text(format!("{size} px"), 13., p.text_2)),
                    )
                    .child(
                        row()
                            .gap(px(12.))
                            .child(text(i18n::tr("小", "A"), 12., p.text_3).flex_none())
                            .child(div().flex_1().child(Slider::new(&prefs.slider)))
                            .child(text(i18n::tr("大", "A"), 15., p.text_3).flex_none()),
                    )
                    .child(
                        row()
                            .px(px(14.))
                            .py(px(10.))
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
                    .child(
                        text(i18n::tr("快捷键", "Shortcuts"), 13.5, p.text)
                            .mt(px(2.))
                            .font_weight(FontWeight::SEMIBOLD),
                    )
                    .child(
                        row()
                            .flex_wrap()
                            .justify_between()
                            .gap(px(if mac { 10. } else { 12. }))
                            .children(shortcuts.into_iter().map(|(key, label)| {
                                row()
                                    .gap(px(if mac { 6. } else { 5. }))
                                    .child(kbd(p, key, mac))
                                    .child(text(label, 12.5, p.text_2))
                            })),
                    ),
            )
            .child(
                row()
                    .mt(px(2.))
                    .justify_end()
                    .gap(px(10.))
                    .child(
                        button("cancel", i18n::tr("取消", "Cancel"))
                            .on_click(cx.listener(|this, _, window, cx| this.close_dialog(window, cx)))
                            .build(p),
                    )
                    .child(
                        button("done", i18n::tr("完成", "Done"))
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
