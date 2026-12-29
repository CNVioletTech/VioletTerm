//! 偏好设置弹窗：双分段页签「外观与语言」与「终端与安全」（选中即复制、OSC 52、点击打开网址、服务器指纹管理与关于/检查更新）。
//! 弹窗里改语言、主题、字号和终端交互开关会实时预览；点“完成”才保存，点“取消”或按 Esc 恢复打开前的样子。

use super::{dialogs::title, *};
use crate::{
    copy,
    i18n::{self, Lang, LanguagePref},
    store::KnownHostEntry,
    term,
    theme::{self, Palette, ThemeId},
    update::{self, UpdateOutcome},
};
use gpui::{Div, FontWeight, Stateful, img};
use gpui_component::{
    input::Input,
    slider::{Slider, SliderEvent, SliderState},
    switch::Switch,
};

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(super) enum SettingsTab {
    #[default]
    Appearance,
    TerminalSecurity,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(super) enum UpdateState {
    #[default]
    Idle,
    Checking,
    UpToDate,
    Available {
        version: String,
        url: String,
    },
    Failed(SharedString),
}

pub(super) struct Prefs {
    /// 打开弹窗前的设置，取消时恢复用。
    pub saved: Settings,
    /// 正在调整的草稿。
    pub draft: Settings,
    pub tab: SettingsTab,
    pub fp_search: Entity<InputState>,
    pub ext_editor: Entity<InputState>,
    pub term_dl_dir: Entity<InputState>,
    pub known_hosts: Vec<KnownHostEntry>,
    pub slider: Entity<SliderState>,
    _slider: Subscription,
    _fp_search: Subscription,
    _ext_editor: Subscription,
    _term_dl_dir: Subscription,
}

impl AppView {
    pub(super) fn open_settings(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.open_settings_tab(SettingsTab::Appearance, window, cx);
    }

    pub(super) fn open_settings_tab(
        &mut self,
        tab: SettingsTab,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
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
        let fp_search = cx.new(|cx| {
            InputState::new(window, cx).placeholder(i18n::tr(
                "搜索地址或指纹…",
                "Search host or fingerprint…",
            ))
        });
        let _fp_search = cx.subscribe(&fp_search, |_, _, event: &InputEvent, cx| {
            if matches!(event, InputEvent::Change) {
                cx.notify();
            }
        });
        let ext_editor = cx.new(|cx| {
            InputState::new(window, cx)
                .default_value(saved.external_editor.clone())
                .placeholder(i18n::tr(
                    "留空使用系统默认文本程序（如 code / notepad.exe）",
                    "Leave empty for OS default editor (e.g. code / notepad.exe)",
                ))
        });
        let _ext_editor = cx.subscribe(&ext_editor, |this, input, event: &InputEvent, cx| {
            if matches!(event, InputEvent::Change)
                && let Some(Dialog::Settings(prefs)) = &mut this.dialog
            {
                prefs.draft.external_editor =
                    store::sanitize_external_editor(&input.read(cx).value());
                cx.notify();
            }
        });
        let dl_placeholder = dirs::download_dir()
            .map(|p| p.to_string_lossy().into_owned())
            .unwrap_or_else(|| "~/Downloads".into());
        let term_dl_dir = cx.new(|cx| {
            InputState::new(window, cx)
                .default_value(saved.term_download_dir.clone())
                .placeholder(match i18n::live() {
                    Lang::ZhCn => format!("留空默认保存到 {dl_placeholder}"),
                    Lang::En => format!("Leave empty for default ({dl_placeholder})"),
                })
        });
        let _term_dl_dir = cx.subscribe(&term_dl_dir, |this, input, event: &InputEvent, cx| {
            if matches!(event, InputEvent::Change)
                && let Some(Dialog::Settings(prefs)) = &mut this.dialog
            {
                prefs.draft.term_download_dir =
                    store::sanitize_download_dir(&input.read(cx).value());
                cx.notify();
            }
        });
        let known_hosts = self.known.list().unwrap_or_default();
        self.dialog = Some(Dialog::Settings(Prefs {
            draft: saved.clone(),
            saved,
            tab,
            fp_search,
            ext_editor,
            term_dl_dir,
            known_hosts,
            slider,
            _slider,
            _fp_search,
            _ext_editor,
            _term_dl_dir,
        }));
        window.focus(&self.dialog_focus, cx);
        cx.notify();
    }

    pub(super) fn set_settings_tab(&mut self, tab: SettingsTab, cx: &mut Context<Self>) {
        let Some(Dialog::Settings(prefs)) = &mut self.dialog else {
            return;
        };
        if prefs.tab == tab {
            return;
        }
        prefs.tab = tab;
        if tab == SettingsTab::TerminalSecurity {
            prefs.known_hosts = self.known.list().unwrap_or_default();
        }
        cx.notify();
    }

    pub(super) fn toggle_copy_on_select(&mut self, on: bool, cx: &mut Context<Self>) {
        let Some(Dialog::Settings(prefs)) = &mut self.dialog else {
            return;
        };
        prefs.draft.copy_on_select = on;
        term::set_live_prefs(
            prefs.draft.copy_on_select,
            prefs.draft.osc52_clipboard,
            prefs.draft.click_open_url,
        );
        cx.notify();
    }

    pub(super) fn toggle_osc52(&mut self, on: bool, cx: &mut Context<Self>) {
        let Some(Dialog::Settings(prefs)) = &mut self.dialog else {
            return;
        };
        prefs.draft.osc52_clipboard = on;
        term::set_live_prefs(
            prefs.draft.copy_on_select,
            prefs.draft.osc52_clipboard,
            prefs.draft.click_open_url,
        );
        cx.notify();
    }

    pub(super) fn toggle_click_open_url(&mut self, on: bool, cx: &mut Context<Self>) {
        let Some(Dialog::Settings(prefs)) = &mut self.dialog else {
            return;
        };
        prefs.draft.click_open_url = on;
        term::set_live_prefs(
            prefs.draft.copy_on_select,
            prefs.draft.osc52_clipboard,
            prefs.draft.click_open_url,
        );
        cx.notify();
    }

    pub(super) fn set_sftp_edit_mode(
        &mut self,
        mode: store::SftpEditMode,
        cx: &mut Context<Self>,
    ) {
        let Some(Dialog::Settings(prefs)) = &mut self.dialog else {
            return;
        };
        prefs.draft.sftp_edit_mode = mode;
        cx.notify();
    }

    pub(super) fn set_term_ask_download_dir(&mut self, ask: bool, cx: &mut Context<Self>) {
        let Some(Dialog::Settings(prefs)) = &mut self.dialog else {
            return;
        };
        prefs.draft.term_ask_download_dir = ask;
        cx.notify();
    }

    pub(super) fn browse_term_download_dir(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let rx = cx.prompt_for_paths(gpui::PathPromptOptions {
            files: false,
            directories: true,
            multiple: false,
            prompt: Some(
                i18n::tr("选择终端默认下载目录", "Select Default Download Folder").into(),
            ),
        });
        cx.spawn_in(window, async move |this, cx| {
            let Ok(Ok(Some(mut paths))) = rx.await else {
                return;
            };
            let Some(chosen) = paths.pop() else {
                return;
            };
            let clean = store::sanitize_download_dir(&chosen.to_string_lossy());
            let _ = this.update_in(cx, |this, window, cx| {
                if let Some(Dialog::Settings(prefs)) = &mut this.dialog {
                    prefs.draft.term_download_dir = clean.clone();
                    let input = prefs.term_dl_dir.clone();
                    input.update(cx, |state, cx| state.set_value(clean, window, cx));
                    cx.notify();
                }
            });
        })
        .detach();
    }

    pub(super) fn browse_external_editor(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let rx = cx.prompt_for_paths(gpui::PathPromptOptions {
            files: true,
            directories: cfg!(target_os = "macos"),
            multiple: false,
            prompt: Some(
                i18n::tr("选择本机外部编辑器", "Select External Editor").into(),
            ),
        });
        cx.spawn_in(window, async move |this, cx| {
            let Ok(Ok(Some(mut paths))) = rx.await else {
                return;
            };
            let Some(chosen) = paths.pop() else {
                return;
            };
            #[cfg(target_os = "macos")]
            if chosen.is_dir()
                && !chosen
                    .extension()
                    .is_some_and(|ext| ext.eq_ignore_ascii_case("app"))
            {
                let _ = this.update_in(cx, |this, window, cx| {
                    this.warn(
                        i18n::tr(
                            "请选择 .app 应用包或可执行文件，不能选择普通文件夹",
                            "Select an .app bundle or executable file, not a plain folder",
                        ),
                        window,
                        cx,
                    );
                });
                return;
            }
            let clean = store::sanitize_external_editor(&chosen.to_string_lossy());
            let _ = this.update_in(cx, |this, window, cx| {
                if let Some(Dialog::Settings(prefs)) = &mut this.dialog {
                    prefs.draft.external_editor = clean.clone();
                    let input = prefs.ext_editor.clone();
                    input.update(cx, |state, cx| state.set_value(clean, window, cx));
                    cx.notify();
                }
            });
        })
        .detach();
    }

    pub(super) fn remove_known_host(
        &mut self,
        host_token: String,
        key_openssh: String,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        match self.known.remove(&host_token, &key_openssh) {
            Ok(_) => {
                if let Some(Dialog::Settings(prefs)) = &mut self.dialog {
                    prefs.known_hosts = self.known.list().unwrap_or_default();
                }
            }
            Err(err) => self.warn(
                match i18n::live() {
                    Lang::ZhCn => format!("移除指纹失败：{err}"),
                    Lang::En => format!("Failed to remove fingerprint: {err}"),
                },
                window,
                cx,
            ),
        }
        cx.notify();
    }

    pub(super) fn check_for_updates(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if matches!(self.update_state, UpdateState::Checking) {
            return;
        }
        if let Some(abort) = self.update_task.0.take() {
            abort.abort();
        }
        self.update_state = UpdateState::Checking;
        cx.notify();
        let (abort, rx) = crate::sync::spawn_op(async move { update::check_latest().await });
        let task = cx.spawn_in(window, async move |this, cx| {
            let Ok(result) = rx.await else {
                let _ = this.update(cx, |this, cx| {
                    this.update_task = (None, None);
                    if matches!(this.update_state, UpdateState::Checking) {
                        this.update_state = UpdateState::Idle;
                        cx.notify();
                    }
                });
                return;
            };
            let _ = this.update(cx, |this, cx| {
                this.update_task = (None, None);
                this.update_state = match result {
                    Ok(UpdateOutcome::UpToDate) => UpdateState::UpToDate,
                    Ok(UpdateOutcome::Available { version, url }) => {
                        UpdateState::Available { version, url }
                    }
                    Err(msg) => UpdateState::Failed(msg.into()),
                };
                cx.notify();
            });
        });
        self.update_task = (Some(abort), Some(task));
    }

    /// 切换生效语言，并同步刷新已存在的长驻输入框占位符（搜索框、终端查找条、AI 输入框、指纹搜索框）。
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
        window.set_window_title(copy::app_name());
        let search_hint = i18n::tr("搜索主机", "Search hosts");
        self.search
            .update(cx, |input, cx| input.set_placeholder(search_hint, window, cx));
        if let Some(Dialog::Settings(prefs)) = &self.dialog {
            let fp_hint = i18n::tr("搜索地址或指纹…", "Search host or fingerprint…");
            prefs
                .fp_search
                .update(cx, |input, cx| input.set_placeholder(fp_hint, window, cx));
        }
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
        term::set_live_prefs(
            saved.copy_on_select,
            saved.osc52_clipboard,
            saved.click_open_url,
        );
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
        term::set_live_prefs(
            self.settings.copy_on_select,
            self.settings.osc52_clipboard,
            self.settings.click_open_url,
        );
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
        let max_body_h = (window.viewport_size().height - px(206.)).max(px(260.));
        let modal_w = if prefs.tab == SettingsTab::TerminalSecurity {
            604.
        } else if mac {
            520.
        } else {
            596.
        };

        let seg_tab = |tab: SettingsTab, ic_name: &'static str, label: &'static str| -> Stateful<Div> {
            let on = prefs.tab == tab;
            let hover = p.active;
            row()
                .id(SharedString::from(match tab {
                    SettingsTab::Appearance => "settings-tab-appearance",
                    SettingsTab::TerminalSecurity => "settings-tab-security",
                }))
                .flex_1()
                .min_w_0()
                .h(px(29.))
                .px(px(10.))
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
                .child(icon(ic_name, 14., if on { p.primary } else { p.text_2 }))
                .child(
                    text(label, 12.5, if on { p.primary } else { p.text_2 })
                        .font_weight(if on { FontWeight::SEMIBOLD } else { FontWeight::MEDIUM })
                        .truncate(),
                )
                .on_click(cx.listener(move |this, _, _, cx| this.set_settings_tab(tab, cx)))
        };
        let tab_appearance = seg_tab(
            SettingsTab::Appearance,
            "palette",
            i18n::tr("外观与语言", "Appearance & Language"),
        );
        let tab_security = seg_tab(
            SettingsTab::TerminalSecurity,
            "shield-check",
            i18n::tr("终端与安全", "Terminal & Security"),
        );

        let body_content: Div = if prefs.tab == SettingsTab::Appearance {
            col()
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
                )
        } else {
            self.terminal_security_body(prefs, p, cx)
        };

        dialog(p, modal_w)
            .px(px(22.))
            .pt(px(16.))
            .pb(px(18.))
            .gap(px(10.))
            .child(
                row()
                    .justify_between()
                    .child(title(p, i18n::tr("偏好设置", "Preferences")))
                    .child(clickable(p, icon_button(p, "close-settings", "x", 17.)).on_click(
                        cx.listener(|this, _, window, cx| this.close_dialog(window, cx)),
                    )),
            )
            .child(
                row()
                    .flex_none()
                    .p(px(3.))
                    .gap(px(4.))
                    .rounded(px(9.))
                    .bg(rgb(p.field))
                    .border_1()
                    .border_color(rgb(p.field_line))
                    .child(tab_appearance)
                    .child(tab_security),
            )
            .child(
                col()
                    .id("settings-scroll")
                    .max_h(max_body_h)
                    .overflow_y_scroll()
                    .child(body_content),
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

    fn terminal_security_body(
        &self,
        prefs: &Prefs,
        p: &Palette,
        cx: &mut Context<Self>,
    ) -> Div {
        let draft = &prefs.draft;
        let query = prefs.fp_search.read(cx).value().trim().to_ascii_lowercase();
        let filtered: Vec<&KnownHostEntry> = prefs
            .known_hosts
            .iter()
            .filter(|entry| {
                query.is_empty()
                    || entry.display_host.to_ascii_lowercase().contains(&query)
                    || entry.fingerprint.to_ascii_lowercase().contains(&query)
                    || entry.algorithm.to_ascii_lowercase().contains(&query)
            })
            .collect();
        let total_hosts = prefs.known_hosts.len();
        let filtered_len = filtered.len();
        let trusted_badge = match i18n::live() {
            Lang::ZhCn => format!("已信任 {total_hosts} 台"),
            Lang::En => format!("{total_hosts} trusted"),
        };

        let switch_row = |id: &'static str,
                          sw_id: &'static str,
                          ic_name: &'static str,
                          label: &'static str,
                          desc: &'static str,
                          checked: bool,
                          on_toggle: fn(&mut Self, bool, &mut Context<Self>)|
         -> Stateful<Div> {
            row()
                .id(id)
                .flex_none()
                .gap(px(12.))
                .min_h(px(46.))
                .px(px(12.))
                .py(px(6.))
                .rounded(px(8.))
                .border_1()
                .border_color(rgb(p.control_line))
                .bg(rgb(p.control))
                .child(icon(ic_name, 17., p.primary))
                .child(
                    col()
                        .flex_1()
                        .min_w_0()
                        .child(text(label, 12.5, p.text).font_weight(FontWeight::MEDIUM))
                        .child(text(desc, 11.5, p.text_3)),
                )
                .child(
                    Switch::new(sw_id)
                        .checked(checked)
                        .on_click(cx.listener(move |this, on: &bool, _, cx| {
                            on_toggle(this, *on, cx)
                        })),
                )
        };

        let update_status: Div = match &self.update_state {
            UpdateState::Idle => div(),
            UpdateState::Checking => row()
                .flex_none()
                .h(px(22.))
                .px(px(8.))
                .gap(px(5.))
                .rounded(px(6.))
                .bg(rgb(p.badge))
                .child(text(i18n::tr("检查中…", "Checking…"), 11.5, p.text_2)),
            UpdateState::UpToDate => row()
                .flex_none()
                .h(px(22.))
                .px(px(8.))
                .gap(px(4.))
                .rounded(px(6.))
                .bg(rgb(p.ok_soft))
                .child(icon("circle-check", 12., p.ok_text))
                .child(text(i18n::tr("已是最新", "Up to date"), 11.5, p.ok_text)),
            UpdateState::Available { version, .. } => row()
                .flex_none()
                .h(px(22.))
                .px(px(8.))
                .gap(px(4.))
                .rounded(px(6.))
                .bg(rgb(p.active))
                .child(text(
                    match i18n::live() {
                        Lang::ZhCn => format!("发现新版本 v{version}"),
                        Lang::En => format!("New v{version}"),
                    },
                    11.5,
                    p.primary,
                )),
            UpdateState::Failed(msg) => row()
                .flex_none()
                .max_w(px(190.))
                .h(px(22.))
                .px(px(8.))
                .rounded(px(6.))
                .bg(rgb(p.danger_soft))
                .child(text(msg.clone(), 11., p.danger_text).truncate()),
        };

        let update_action = match &self.update_state {
            UpdateState::Available { url, .. } => {
                let open_url = url.clone();
                button("open-release", i18n::tr("前往下载", "Download"))
                    .small()
                    .primary()
                    .icon("external-link")
                    .on_click(cx.listener(move |_, _, _, cx| {
                        let _ = term::open_external_url(&open_url, cx);
                    }))
                    .build(p)
            }
            UpdateState::Checking => button("check-update", i18n::tr("检查中…", "Checking…"))
                .small()
                .icon("refresh-cw")
                .build(p),
            _ => button("check-update", i18n::tr("检查更新", "Check Updates"))
                .small()
                .icon("refresh-cw")
                .on_click(cx.listener(|this, _, window, cx| this.check_for_updates(window, cx)))
                .build(p),
        };

        col()
            .gap(px(9.))
            .child(
                text(i18n::tr("终端顺手度", "Terminal Ergonomics"), 13., p.text)
                    .font_weight(FontWeight::SEMIBOLD),
            )
            .child(
                col()
                    .gap(px(7.))
                    .child(switch_row(
                        "copy-on-select-row",
                        "copy-on-select",
                        "copy",
                        i18n::tr("选中即复制", "Copy on Select"),
                        i18n::tr(
                            "鼠标拖选终端文字后自动写入本机剪贴板",
                            "Automatically copy highlighted terminal text to clipboard",
                        ),
                        draft.copy_on_select,
                        Self::toggle_copy_on_select,
                    ))
                    .child(switch_row(
                        "osc52-row",
                        "osc52-clipboard",
                        "clipboard-paste",
                        i18n::tr("远端剪贴板 (OSC 52)", "Remote Clipboard (OSC 52)"),
                        i18n::tr(
                            "允许远端 tmux / nvim 复制回本机（单次限制 1 MB，禁读本机）",
                            "Allow tmux / nvim to write clipboard (1 MB cap, write-only)",
                        ),
                        draft.osc52_clipboard,
                        Self::toggle_osc52,
                    ))
                    .child(switch_row(
                        "click-url-row",
                        "click-open-url",
                        "external-link",
                        i18n::tr("点击打开网址", "Click to Open URLs"),
                        i18n::tr(
                            if cfg!(target_os = "macos") {
                                "按住 ⌘ 点击终端里的 http(s) 链接直接调用浏览器"
                            } else {
                                "按住 Ctrl 点击终端里的 http(s) 链接直接调用浏览器"
                            },
                            if cfg!(target_os = "macos") {
                                "⌘-click http(s) links in the terminal to open in browser"
                            } else {
                                "Ctrl-click http(s) links in the terminal to open in browser"
                            },
                        ),
                        draft.click_open_url,
                        Self::toggle_click_open_url,
                    )),
            )
            .child(
                text(i18n::tr("SFTP 文件编辑", "SFTP File Editing"), 13., p.text)
                    .mt(px(2.))
                    .font_weight(FontWeight::SEMIBOLD),
            )
            .child(
                col()
                    .gap(px(7.))
                    .child(
                        row()
                            .flex_none()
                            .gap(px(12.))
                            .min_h(px(46.))
                            .px(px(12.))
                            .py(px(6.))
                            .rounded(px(8.))
                            .border_1()
                            .border_color(rgb(p.control_line))
                            .bg(rgb(p.control))
                            .child(icon("file-pen", 17., p.primary))
                            .child(
                                col()
                                    .flex_1()
                                    .min_w_0()
                                    .child(
                                        text(
                                            i18n::tr(
                                                "双击文本文件默认打开",
                                                "Double-Click Text Files",
                                            ),
                                            12.5,
                                            p.text,
                                        )
                                        .font_weight(FontWeight::MEDIUM),
                                    )
                                    .child(text(
                                        i18n::tr(
                                            "右键菜单随时可切换内置轻量编辑或外部编辑器",
                                            "Right-click always offers both built-in and external editors",
                                        ),
                                        11.5,
                                        p.text_3,
                                    )),
                            )
                            .child(
                                row()
                                    .flex_none()
                                    .p(px(2.))
                                    .gap(px(2.))
                                    .rounded(px(7.))
                                    .bg(rgb(p.field))
                                    .border_1()
                                    .border_color(rgb(p.field_line))
                                    .children([
                                        (
                                            "edit-mode-builtin",
                                            store::SftpEditMode::Builtin,
                                            i18n::tr("内置编辑器", "Built-in"),
                                        ),
                                        (
                                            "edit-mode-external",
                                            store::SftpEditMode::External,
                                            i18n::tr("外部编辑器", "External"),
                                        ),
                                    ].into_iter().map(|(id, mode, lbl)| {
                                        let on = draft.sftp_edit_mode == mode;
                                        row()
                                            .id(id)
                                            .h(px(24.))
                                            .px(px(9.))
                                            .rounded(px(5.))
                                            .cursor_pointer()
                                            .when(on, |r| {
                                                r.bg(rgb(p.card))
                                                    .shadow(shadow(p.shadow_tab, 1., 3.))
                                            })
                                            .child(
                                                text(
                                                    lbl,
                                                    11.5,
                                                    if on { p.primary } else { p.text_2 },
                                                )
                                                .font_weight(if on {
                                                    FontWeight::SEMIBOLD
                                                } else {
                                                    FontWeight::MEDIUM
                                                }),
                                            )
                                            .on_click(cx.listener(move |this, _, _, cx| {
                                                this.set_sftp_edit_mode(mode, cx)
                                            }))
                                    })),
                            ),
                    )
                    .child(
                        row()
                            .flex_none()
                            .gap(px(8.))
                            .px(px(12.))
                            .py(px(7.))
                            .rounded(px(8.))
                            .border_1()
                            .border_color(rgb(p.control_line))
                            .bg(rgb(p.control))
                            .child(
                                text(
                                    i18n::tr("外部编辑器路径", "External Editor"),
                                    12.,
                                    p.text_2,
                                )
                                .flex_none()
                                .w(px(96.)),
                            )
                            .child(
                                div().flex_1().min_w_0().child(
                                    gpui::Styled::h(Input::new(&prefs.ext_editor), px(28.))
                                        .font_family(MONO)
                                        .text_size(px(11.5)),
                                ),
                            )
                            .child(
                                button("browse-ext-editor", i18n::tr("浏览…", "Browse…"))
                                    .small()
                                    .on_click(cx.listener(|this, _, window, cx| {
                                        this.browse_external_editor(window, cx)
                                    }))
                                    .build(p),
                            ),
                    ),
            )
            .child(
                text(
                    i18n::tr(
                        "终端内联传文件 (rz/sz · trzsz)",
                        "Terminal File Transfer (rz/sz · trzsz)",
                    ),
                    13.,
                    p.text,
                )
                .mt(px(2.))
                .font_weight(FontWeight::SEMIBOLD),
            )
            .child(
                col()
                    .gap(px(7.))
                    .child(
                        row()
                            .flex_none()
                            .gap(px(12.))
                            .min_h(px(46.))
                            .px(px(12.))
                            .py(px(6.))
                            .rounded(px(8.))
                            .border_1()
                            .border_color(rgb(p.control_line))
                            .bg(rgb(p.control))
                            .child(icon("download", 17., p.primary))
                            .child(
                                col()
                                    .flex_1()
                                    .min_w_0()
                                    .child(
                                        text(
                                            i18n::tr("下载保存位置", "Download Destination"),
                                            12.5,
                                            p.text,
                                        )
                                        .font_weight(FontWeight::MEDIUM),
                                    )
                                    .child(text(
                                        i18n::tr(
                                            "远端执行 sz / tsz 时直接存至默认目录或每次询问",
                                            "Save directly or prompt for folder on sz / tsz",
                                        ),
                                        11.5,
                                        p.text_3,
                                    )),
                            )
                            .child(
                                row()
                                    .flex_none()
                                    .p(px(2.))
                                    .gap(px(2.))
                                    .rounded(px(7.))
                                    .bg(rgb(p.field))
                                    .border_1()
                                    .border_color(rgb(p.field_line))
                                    .children(
                                        [
                                            (
                                                "term-dl-default",
                                                false,
                                                i18n::tr("默认目录", "Default Folder"),
                                            ),
                                            (
                                                "term-dl-ask",
                                                true,
                                                i18n::tr("每次询问", "Always Ask"),
                                            ),
                                        ]
                                        .into_iter()
                                        .map(|(id, ask, lbl)| {
                                            let on = draft.term_ask_download_dir == ask;
                                            row()
                                                .id(id)
                                                .h(px(24.))
                                                .px(px(9.))
                                                .rounded(px(5.))
                                                .cursor_pointer()
                                                .when(on, |r| {
                                                    r.bg(rgb(p.card))
                                                        .shadow(shadow(p.shadow_tab, 1., 3.))
                                                })
                                                .child(
                                                    text(
                                                        lbl,
                                                        11.5,
                                                        if on { p.primary } else { p.text_2 },
                                                    )
                                                    .font_weight(if on {
                                                        FontWeight::SEMIBOLD
                                                    } else {
                                                        FontWeight::MEDIUM
                                                    }),
                                                )
                                                .on_click(cx.listener(move |this, _, _, cx| {
                                                    this.set_term_ask_download_dir(ask, cx)
                                                }))
                                        }),
                                    ),
                            ),
                    )
                    .child(
                        row()
                            .flex_none()
                            .gap(px(8.))
                            .px(px(12.))
                            .py(px(7.))
                            .rounded(px(8.))
                            .border_1()
                            .border_color(rgb(p.control_line))
                            .bg(rgb(p.control))
                            .child(
                                text(
                                    i18n::tr("默认下载目录", "Download Folder"),
                                    12.,
                                    p.text_2,
                                )
                                .flex_none()
                                .w(px(96.)),
                            )
                            .child(
                                div().flex_1().min_w_0().child(
                                    gpui::Styled::h(Input::new(&prefs.term_dl_dir), px(28.))
                                        .font_family(MONO)
                                        .text_size(px(11.5)),
                                ),
                            )
                            .child(
                                button("browse-term-dl", i18n::tr("浏览…", "Browse…"))
                                    .small()
                                    .on_click(cx.listener(|this, _, window, cx| {
                                        this.browse_term_download_dir(window, cx)
                                    }))
                                    .build(p),
                            ),
                    ),
            )
            .child(
                row()
                    .mt(px(2.))
                    .justify_between()
                    .gap(px(8.))
                    .child(
                        row()
                            .gap(px(6.))
                            .child(icon("fingerprint-pattern", 15., p.primary))
                            .child(
                                text(
                                    i18n::tr(
                                        "服务器指纹管理 (known_hosts)",
                                        "Host Fingerprints (known_hosts)",
                                    ),
                                    13.,
                                    p.text,
                                )
                                .font_weight(FontWeight::SEMIBOLD),
                            ),
                    )
                    .child(text(
                        i18n::tr(
                            "服务器重装系统后可在此移除旧指纹",
                            "Remove stale keys after reinstalling a server",
                        ),
                        11.5,
                        p.text_3,
                    )),
            )
            .child(
                col()
                    .flex_none()
                    .rounded(px(9.))
                    .border_1()
                    .border_color(rgb(p.card_line))
                    .bg(rgb(p.tile))
                    .overflow_hidden()
                    .child(
                        row()
                            .px(px(11.))
                            .py(px(7.))
                            .gap(px(8.))
                            .border_b_1()
                            .border_color(rgb(p.line))
                            .child(
                                row()
                                    .w(px(236.))
                                    .h(px(26.))
                                    .px(px(8.))
                                    .gap(px(5.))
                                    .rounded(px(6.))
                                    .border_1()
                                    .border_color(rgb(p.control_line))
                                    .bg(rgb(p.control))
                                    .child(icon("search", 13., p.text_3))
                                    .child(
                                        div()
                                            .flex_1()
                                            .min_w_0()
                                            .child(Input::new(&prefs.fp_search).appearance(false)),
                                    ),
                            )
                            .child(div().flex_1())
                            .child(badge(p, trusted_badge, true)),
                    )
                    .child(
                        col()
                            .id("known-hosts-list")
                            .max_h(px(126.))
                            .overflow_y_scroll()
                            .map(|list| {
                                if filtered.is_empty() {
                                    let empty_msg = if total_hosts == 0 {
                                        i18n::tr(
                                            "还没有已信任的服务器指纹",
                                            "No trusted host fingerprints yet",
                                        )
                                    } else {
                                        i18n::tr(
                                            "没有找到匹配的指纹记录",
                                            "No matching fingerprint records",
                                        )
                                    };
                                    list.child(
                                        row()
                                            .h(px(52.))
                                            .justify_center()
                                            .bg(rgb(p.card))
                                            .child(text(empty_msg, 12., p.text_3)),
                                    )
                                } else {
                                    list.children(filtered.into_iter().enumerate().map(
                                        |(idx, entry)| {
                                            let token = entry.host_token.clone();
                                            let key = entry.key_openssh.clone();
                                            let last = idx + 1 == filtered_len;
                                            let hover_bg = p.danger_soft;
                                            row()
                                                .flex_none()
                                                .h(px(40.))
                                                .px(px(11.))
                                                .gap(px(10.))
                                                .bg(rgb(p.card))
                                                .when(!last, |r| {
                                                    r.border_b_1().border_color(rgb(p.line))
                                                })
                                                .child(icon("server", 14., p.text_2))
                                                .child(
                                                    col()
                                                        .flex_1()
                                                        .min_w_0()
                                                        .child(
                                                            row()
                                                                .gap(px(6.))
                                                                .child(
                                                                    text(
                                                                        entry.display_host.clone(),
                                                                        12.,
                                                                        p.text,
                                                                    )
                                                                    .font_weight(FontWeight::MEDIUM)
                                                                    .truncate(),
                                                                )
                                                                .child(
                                                                    row()
                                                                        .flex_none()
                                                                        .h(px(17.))
                                                                        .px(px(5.))
                                                                        .rounded(px(4.))
                                                                        .bg(rgb(p.badge))
                                                                        .child(text(
                                                                            entry.algorithm.clone(),
                                                                            10.,
                                                                            p.text_2,
                                                                        )),
                                                                ),
                                                        )
                                                        .child(
                                                            text(
                                                                entry.fingerprint.clone(),
                                                                11.,
                                                                p.text_3,
                                                            )
                                                            .font_family(MONO)
                                                            .truncate(),
                                                        ),
                                                )
                                                .child(
                                                    row()
                                                        .id(("fp-remove", idx))
                                                        .flex_none()
                                                        .h(px(24.))
                                                        .px(px(8.))
                                                        .gap(px(4.))
                                                        .rounded(px(6.))
                                                        .border_1()
                                                        .border_color(rgb(p.control_line))
                                                        .bg(rgb(p.control))
                                                        .cursor_pointer()
                                                        .hover(move |s| s.bg(rgb(hover_bg)))
                                                        .child(icon("trash", 12., p.danger_text))
                                                        .child(text(
                                                            i18n::tr("移除", "Remove"),
                                                            11.5,
                                                            p.danger_text,
                                                        ))
                                                        .on_click(cx.listener(
                                                            move |this, _, window, cx| {
                                                                this.remove_known_host(
                                                                    token.clone(),
                                                                    key.clone(),
                                                                    window,
                                                                    cx,
                                                                )
                                                            },
                                                        )),
                                                )
                                        },
                                    ))
                                }
                            }),
                    ),
            )
            .child(
                text(i18n::tr("关于与更新", "About & Updates"), 13., p.text)
                    .mt(px(2.))
                    .font_weight(FontWeight::SEMIBOLD),
            )
            .child(
                row()
                    .flex_none()
                    .gap(px(12.))
                    .px(px(13.))
                    .py(px(10.))
                    .rounded(px(9.))
                    .border_1()
                    .border_color(rgb(p.control_line))
                    .bg(rgb(p.tile))
                    .child(img("images/logo.svg").size(px(34.)).flex_none())
                    .child(
                        col()
                            .flex_1()
                            .min_w_0()
                            .gap(px(1.))
                            .child(
                                row()
                                    .gap(px(6.))
                                    .child(
                                        text(
                                            i18n::tr(
                                                "紫薇终端 · VioletTerm",
                                                "VioletTerm",
                                            ),
                                            13.,
                                            p.text,
                                        )
                                        .font_weight(FontWeight::SEMIBOLD),
                                    )
                                    .child(text(
                                        format!("v{}", update::CURRENT_VERSION),
                                        11.5,
                                        p.text_3,
                                    )),
                            )
                            .child(
                                text(
                                    i18n::tr(
                                        "GPL-3.0 开源 · GitHub Releases 安全检查",
                                        "GPL-3.0 Open Source · GitHub Releases",
                                    ),
                                    11.5,
                                    p.text_3,
                                )
                                .truncate(),
                            ),
                    )
                    .child(update_status)
                    .child(update_action),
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
