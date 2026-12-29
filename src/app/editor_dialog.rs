//! SFTP 内置轻量文本编辑器弹窗：支持行号等宽编辑、大小写不敏感查找、编码与权限徽标、
//! `⌘S` / `Ctrl+S` 原子 `.part` 保存回传、远端冲突检测与强制覆盖、未保存关闭二次确认，
//! 以及一键转交本机外部编辑器。

use super::{
    dialogs::problem,
    files::{Files, explain, size},
    *,
};
use crate::{
    editor::{
        self, EncodingInfo, FileStamp, LineEnding, LoadError, MAX_BUILTIN_EDIT_BYTES, SaveError,
        TextReject,
    },
    files::{self, Entry, Side},
    i18n::{self, Lang},
    theme,
};
use gpui::{Div, FontWeight, KeyDownEvent};
use gpui_component::{
    Sizable as _, WindowExt as _,
    input::{Editor, EditorState, Input},
    spinner::Spinner,
};
use std::{
    ops::Range,
    sync::{Arc, Mutex},
};

pub(super) struct EditorModal {
    pub files: Entity<Files>,
    pub side: Side,
    pub entry: Entry,
    pub phase: EditorPhase,
}

pub(super) enum EditorPhase {
    Loading { _task: Task<()> },
    Rejected { message: SharedString, allow_external: bool },
    Ready(Box<EditorReady>),
}

pub(super) struct EditorReady {
    pub editor: Entity<EditorState>,
    pub saved_text: String,
    pub dirty: bool,
    pub encoding: EncodingInfo,
    pub ending: LineEnding,
    pub stamp: FileStamp,
    pub byte_len: usize,
    pub find_open: bool,
    pub find_input: Entity<InputState>,
    pub matches: Vec<Range<usize>>,
    pub active_match: usize,
    pub confirm_discard: bool,
    pub conflict: bool,
    pub error: Option<SharedString>,
    pub saving: Option<Task<()>>,
    _subs: Vec<Subscription>,
}

fn reject_message(why: TextReject) -> SharedString {
    match why {
        TextReject::TooLarge(bytes) => match i18n::live() {
            Lang::ZhCn => format!(
                "文件大小 {}，超过内置编辑器 2 MB 上限。可改用外部编辑器打开或下载后查看。",
                size(bytes)
            ),
            Lang::En => format!(
                "File is {}, exceeding the 2 MB built-in editor limit. Open in an external editor or download it instead.",
                size(bytes)
            ),
        }
        .into(),
        TextReject::Binary => i18n::tr(
            "检测到二进制内容（包含空字节），内置编辑器已拦截以避免损坏文件。",
            "Binary content detected (contains null bytes). Built-in editor blocked it to prevent corruption.",
        )
        .into(),
        TextReject::NotUtf8 => i18n::tr(
            "文件不是有效的 UTF-8 文本，内置编辑器已拦截。可改用外部编辑器打开。",
            "File is not valid UTF-8 text. Open it in an external editor instead.",
        )
        .into(),
    }
}

fn editor_language_hint(name: &str) -> Option<&'static str> {
    let ext = name.rsplit_once('.').map(|(_, e)| e.to_ascii_lowercase())?;
    Some(match ext.as_str() {
        "rs" => "rust",
        "toml" => "toml",
        "json" => "json",
        "yml" | "yaml" => "yaml",
        "sh" | "bash" | "zsh" => "bash",
        "py" => "python",
        "js" | "mjs" | "cjs" => "javascript",
        "ts" | "tsx" => "typescript",
        "html" | "htm" => "html",
        "css" => "css",
        "xml" | "svg" => "xml",
        "sql" => "sql",
        "md" => "markdown",
        "ini" | "conf" | "cfg" | "cnf" | "env" => "ini",
        "go" => "go",
        "c" | "h" => "c",
        "cpp" | "hpp" => "cpp",
        _ => return None,
    })
}

impl AppView {
    pub(super) fn open_builtin_editor(
        &mut self,
        files: &Entity<Files>,
        side: Side,
        entry: Entry,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if entry.kind != files::Kind::File || entry.broken_link {
            return;
        }
        let Some(lane) = files.read(cx).lane() else {
            return;
        };
        if entry.size > MAX_BUILTIN_EDIT_BYTES {
            let sz = entry.size;
            self.dialog = Some(Dialog::Editor(EditorModal {
                files: files.clone(),
                side,
                entry,
                phase: EditorPhase::Rejected {
                    message: reject_message(TextReject::TooLarge(sz)),
                    allow_external: true,
                },
            }));
            window.focus(&self.dialog_focus, cx);
            cx.notify();
            return;
        }
        let place = entry.place.clone();
        let reading = files::background(async move {
            Ok(editor::read_raw_for_edit(&lane, &place, MAX_BUILTIN_EDIT_BYTES).await)
        });
        let files_ref = files.clone();
        let entry_ref = entry.clone();
        let task = cx.spawn_in(window, async move |this, cx| {
            let loaded = reading.await;
            let _ = this.update_in(cx, |this, window, cx| {
                if !matches!(
                    &this.dialog,
                    Some(Dialog::Editor(m)) if m.entry.place == entry_ref.place
                ) {
                    return;
                }
                match loaded {
                    Ok(Ok((raw, stamp))) => match editor::inspect_and_decode_text(&raw) {
                        Ok((decoded, encoding, ending)) => {
                            let byte_len = raw.len();
                            this.mount_builtin_editor_ready(
                                files_ref,
                                side,
                                entry_ref,
                                decoded,
                                encoding,
                                ending,
                                stamp,
                                byte_len,
                                window,
                                cx,
                            );
                        }
                        Err(reject) => {
                            if let Some(Dialog::Editor(m)) = &mut this.dialog {
                                m.phase = EditorPhase::Rejected {
                                    message: reject_message(reject),
                                    allow_external: true,
                                };
                            }
                            cx.notify();
                        }
                    },
                    Ok(Err(LoadError::Reject(reject))) => {
                        if let Some(Dialog::Editor(m)) = &mut this.dialog {
                            m.phase = EditorPhase::Rejected {
                                message: reject_message(reject),
                                allow_external: true,
                            };
                        }
                        cx.notify();
                    }
                    Ok(Err(LoadError::Trouble(why))) => {
                        if let Some(Dialog::Editor(m)) = &mut this.dialog {
                            m.phase = EditorPhase::Rejected {
                                message: explain(&why, true).into(),
                                allow_external: false,
                            };
                        }
                        cx.notify();
                    }
                    Err(_) => {
                        this.close_dialog(window, cx);
                    }
                }
            });
        });
        self.dialog = Some(Dialog::Editor(EditorModal {
            files: files.clone(),
            side,
            entry,
            phase: EditorPhase::Loading { _task: task },
        }));
        window.focus(&self.dialog_focus, cx);
        cx.notify();
    }

    #[allow(clippy::too_many_arguments)]
    fn mount_builtin_editor_ready(
        &mut self,
        files: Entity<Files>,
        side: Side,
        entry: Entry,
        decoded: String,
        encoding: EncodingInfo,
        ending: LineEnding,
        stamp: FileStamp,
        byte_len: usize,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let saved_text = decoded.clone();
        let lang_hint = editor_language_hint(&entry.name);
        let editor_state = cx.new(|cx| {
            let mut st = EditorState::new(window, cx)
                .line_number(true)
                .searchable(false)
                .default_value(decoded);
            if let Some(lang) = lang_hint {
                st = st.language(lang);
            }
            st
        });
        let find_input = cx.new(|cx| {
            InputState::new(window, cx).placeholder(i18n::tr("查找文本…", "Find text…"))
        });

        let sub_ed = cx.subscribe(&editor_state, |this, input, event: &InputEvent, cx| {
            if !matches!(event, InputEvent::Change) {
                return;
            }
            let Some(Dialog::Editor(EditorModal {
                phase: EditorPhase::Ready(ready),
                ..
            })) = &mut this.dialog
            else {
                return;
            };
            let current = input.read(cx).value();
            ready.dirty = current.as_ref() != ready.saved_text.as_str();
            if ready.dirty {
                ready.confirm_discard = false;
            }
            if ready.find_open {
                let q = ready.find_input.read(cx).value().to_string();
                ready.matches = editor::find_all_case_insensitive(current.as_ref(), &q);
                if ready.active_match >= ready.matches.len() {
                    ready.active_match = 0;
                }
            }
            cx.notify();
        });
        let sub_find_change = cx.subscribe_in(&find_input, window, |this, input, event: &InputEvent, window, cx| {
            match event {
                InputEvent::Change => {
                    let q = input.read(cx).value().to_string();
                    this.refresh_editor_matches(&q, true, window, cx);
                }
                InputEvent::PressEnter { .. } => {
                    this.step_editor_match(1, window, cx);
                }
                _ => {}
            }
        });

        editor_state.update(cx, |st, cx| st.focus(window, cx));
        self.dialog = Some(Dialog::Editor(EditorModal {
            files,
            side,
            entry,
            phase: EditorPhase::Ready(Box::new(EditorReady {
                editor: editor_state,
                saved_text,
                dirty: false,
                encoding,
                ending,
                stamp,
                byte_len,
                find_open: false,
                find_input,
                matches: Vec::new(),
                active_match: 0,
                confirm_discard: false,
                conflict: false,
                error: None,
                saving: None,
                _subs: vec![sub_ed, sub_find_change],
            })),
        }));
        cx.notify();
    }

    pub(super) fn editor_key_down(
        &mut self,
        event: &KeyDownEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let m = event.keystroke.modifiers;
        let primary = if cfg!(target_os = "macos") {
            m.platform && !m.control && !m.alt && !m.shift
        } else {
            m.control && !m.platform && !m.alt && !m.shift
        };
        if !primary {
            return;
        }
        match event.keystroke.key.as_str() {
            "s" => {
                cx.stop_propagation();
                self.save_builtin_editor(false, window, cx);
            }
            "f" => {
                cx.stop_propagation();
                self.toggle_editor_find(true, window, cx);
            }
            _ => {}
        }
    }

    pub(super) fn toggle_editor_find(
        &mut self,
        open: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let (focus_target, query) = {
            let Some(Dialog::Editor(EditorModal {
                phase: EditorPhase::Ready(ready),
                ..
            })) = &mut self.dialog
            else {
                return;
            };
            ready.find_open = open;
            if open {
                (Some(ready.find_input.clone()), Some(ready.find_input.read(cx).value().to_string()))
            } else {
                ready.matches.clear();
                ready.active_match = 0;
                ready.editor.update(cx, |st, cx| st.focus(window, cx));
                (None, None)
            }
        };
        if let Some(input) = focus_target {
            input.update(cx, |st, cx| {
                st.focus(window, cx);
                st.select_all(window, cx);
            });
        }
        if let Some(q) = query {
            self.refresh_editor_matches(&q, false, window, cx);
        }
        cx.notify();
    }

    fn refresh_editor_matches(
        &mut self,
        query: &str,
        jump: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let pick = {
            let Some(Dialog::Editor(EditorModal {
                phase: EditorPhase::Ready(ready),
                ..
            })) = &mut self.dialog
            else {
                return;
            };
            let hay = ready.editor.read(cx).value();
            ready.matches = editor::find_all_case_insensitive(hay.as_ref(), query);
            ready.active_match = 0;
            if jump {
                ready
                    .matches
                    .first()
                    .cloned()
                    .map(|r| (ready.editor.clone(), r))
            } else {
                None
            }
        };
        if let Some((ed, range)) = pick {
            ed.update(cx, |st, cx| st.set_selected_range(range, cx));
            let _ = window;
        }
        cx.notify();
    }

    pub(super) fn step_editor_match(
        &mut self,
        delta: isize,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let pick = {
            let Some(Dialog::Editor(EditorModal {
                phase: EditorPhase::Ready(ready),
                ..
            })) = &mut self.dialog
            else {
                return;
            };
            if ready.matches.is_empty() {
                return;
            }
            let len = ready.matches.len() as isize;
            let next = ((ready.active_match as isize + delta).rem_euclid(len)) as usize;
            ready.active_match = next;
            Some((ready.editor.clone(), ready.matches[next].clone()))
        };
        if let Some((ed, range)) = pick {
            ed.update(cx, |st, cx| st.set_selected_range(range, cx));
        }
        cx.notify();
    }

    pub(super) fn escape_builtin_editor(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let action = match &mut self.dialog {
            Some(Dialog::Editor(EditorModal {
                phase: EditorPhase::Ready(ready),
                ..
            })) => {
                if ready.saving.is_some() {
                    return;
                }
                if ready.find_open {
                    1
                } else if ready.dirty && !ready.confirm_discard {
                    ready.confirm_discard = true;
                    cx.notify();
                    return;
                } else if ready.dirty && ready.confirm_discard {
                    ready.confirm_discard = false;
                    cx.notify();
                    return;
                } else {
                    2
                }
            }
            Some(Dialog::Editor(_)) => 2,
            _ => return,
        };
        if action == 1 {
            self.toggle_editor_find(false, window, cx);
        } else {
            self.close_dialog(window, cx);
        }
    }

    pub(super) fn request_close_builtin_editor(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if let Some(Dialog::Editor(EditorModal {
            phase: EditorPhase::Ready(ready),
            ..
        })) = &mut self.dialog
        {
            if ready.saving.is_some() {
                return;
            }
            if ready.dirty {
                ready.confirm_discard = true;
                cx.notify();
                return;
            }
        }
        self.close_dialog(window, cx);
    }

    pub(super) fn save_builtin_editor(
        &mut self,
        force: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(Dialog::Editor(EditorModal {
            files,
            side,
            entry,
            phase: EditorPhase::Ready(ready),
        })) = &mut self.dialog
        else {
            return;
        };
        if ready.saving.is_some() {
            return;
        }
        let Some(lane) = files.read(cx).lane() else {
            ready.error = Some(
                i18n::tr("连接已断开，无法保存。", "Disconnected. Unable to save.").into(),
            );
            return cx.notify();
        };
        let cur_text = ready.editor.read(cx).value().to_string();
        let bytes = editor::encode_text(&cur_text, ready.encoding, ready.ending);
        let new_len = bytes.len();
        if new_len as u64 > MAX_BUILTIN_EDIT_BYTES {
            ready.error = Some(reject_message(TextReject::TooLarge(new_len as u64)));
            return cx.notify();
        }
        let place = entry.place.clone();
        let stamp = ready.stamp;
        let files_ref = files.clone();
        let side = *side;
        let file_name = entry.name.clone();
        let left_bag = Arc::new(Mutex::new(Vec::new()));
        let left_bg = left_bag.clone();
        let payload: Arc<[u8]> = Arc::from(bytes);
        let saving_job = files::background(async move {
            Ok(editor::write_atomic_for_edit(&lane, &place, payload, Some(stamp), force, &left_bg)
                .await)
        });
        ready.error = None;
        ready.conflict = false;
        ready.confirm_discard = false;
        ready.saving = Some(cx.spawn_in(window, async move |this, cx| {
            let outcome = saving_job.await;
            let _ = this.update_in(cx, |this, window, cx| {
                let leftovers = std::mem::take(&mut *left_bag.lock().unwrap_or_else(|e| e.into_inner()));
                if !leftovers.is_empty() {
                    files_ref.update(cx, |f, _| f.stash_leftovers(leftovers));
                }
                match outcome {
                    Ok(Ok(new_stamp)) => {
                        if let Some(Dialog::Editor(EditorModal {
                            phase: EditorPhase::Ready(ready),
                            ..
                        })) = &mut this.dialog
                        {
                            ready.saving = None;
                            ready.stamp = new_stamp;
                            ready.byte_len = new_len;
                            ready.saved_text = cur_text.clone();
                            let latest = ready.editor.read(cx).value();
                            ready.dirty = latest.as_ref() != ready.saved_text.as_str();
                            ready.conflict = false;
                            ready.error = None;
                        }
                        files_ref.update(cx, |f, cx| {
                            f.refresh_pane_soft(side, window, cx);
                        });
                        let msg = match (i18n::live(), side) {
                            (Lang::ZhCn, Side::Remote) => format!("已保存并同步回服务器：{file_name}"),
                            (Lang::ZhCn, Side::Local) => format!("已保存：{file_name}"),
                            (Lang::En, Side::Remote) => format!("Saved & synced to server: {file_name}"),
                            (Lang::En, Side::Local) => format!("Saved: {file_name}"),
                        };
                        window.push_notification(
                            gpui_component::notification::Notification::new()
                                .message(msg)
                                .with_type(gpui_component::notification::NotificationType::Success),
                            cx,
                        );
                        cx.notify();
                    }
                    Ok(Err(SaveError::RemoteChanged)) => {
                        if let Some(Dialog::Editor(EditorModal {
                            phase: EditorPhase::Ready(ready),
                            ..
                        })) = &mut this.dialog
                        {
                            ready.saving = None;
                            ready.conflict = true;
                            ready.error = None;
                        }
                        cx.notify();
                    }
                    Ok(Err(SaveError::Trouble(why))) => {
                        if let Some(Dialog::Editor(EditorModal {
                            phase: EditorPhase::Ready(ready),
                            ..
                        })) = &mut this.dialog
                        {
                            ready.saving = None;
                            ready.error = Some(explain(&why, false).into());
                        }
                        cx.notify();
                    }
                    Err(_) => {
                        if let Some(Dialog::Editor(EditorModal {
                            phase: EditorPhase::Ready(ready),
                            ..
                        })) = &mut this.dialog
                        {
                            ready.saving = None;
                        }
                        cx.notify();
                    }
                }
            });
        }));
        cx.notify();
    }

    pub(super) fn switch_editor_to_external(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let info = match &mut self.dialog {
            Some(Dialog::Editor(EditorModal {
                files,
                side,
                entry,
                phase: EditorPhase::Ready(ready),
            })) => {
                if ready.saving.is_some() {
                    return;
                }
                if ready.dirty {
                    ready.confirm_discard = true;
                    cx.notify();
                    return;
                }
                (files.clone(), *side, entry.clone())
            }
            Some(Dialog::Editor(EditorModal { files, side, entry, .. })) => {
                (files.clone(), *side, entry.clone())
            }
            _ => return,
        };
        self.close_dialog(window, cx);
        self.open_external_editor(&info.0, info.1, info.2, window, cx);
    }

    pub(super) fn editor_dialog(
        &self,
        modal: &EditorModal,
        window: &Window,
        cx: &mut Context<Self>,
    ) -> Div {
        let p = theme::current(cx);
        let vp = window.viewport_size();
        let w = (f32::from(vp.width) - 72.).clamp(700., 884.);
        let h = (f32::from(vp.height) - 72.).clamp(460., 596.);
        let shown_path = modal.entry.place.shown();
        let pill = |label: SharedString, bg: u32, fg: u32| {
            row()
                .flex_none()
                .h(px(20.))
                .px(px(7.))
                .gap(px(4.))
                .rounded(px(5.))
                .bg(rgb(bg))
                .child(text(label, 11., fg).font_family(MONO))
        };

        let header_right = match &modal.phase {
            EditorPhase::Ready(ready) => {
                let perm = ready
                    .stamp
                    .mode
                    .map(files::format_octal_mode);
                row()
                    .flex_none()
                    .gap(px(6.))
                    .child(pill(
                        format!("{} · {}", ready.encoding.label(), ready.ending.label()).into(),
                        p.badge,
                        p.text_2,
                    ))
                    .when_some(perm, |r, m| {
                        r.child(
                            row()
                                .flex_none()
                                .h(px(20.))
                                .px(px(7.))
                                .gap(px(4.))
                                .rounded(px(5.))
                                .bg(rgb(p.active))
                                .child(icon("lock", 11., p.primary))
                                .child(text(m, 11., p.primary).font_family(MONO)),
                        )
                    })
                    .child(pill(size(ready.byte_len as u64).into(), p.badge, p.text_2))
                    .child(
                        clickable(
                            p,
                            icon_button_in(p, "ed-find-btn", "search", 15., ready.find_open),
                        )
                        .on_click(cx.listener(|this, _, window, cx| {
                            let cur = matches!(
                                &this.dialog,
                                Some(Dialog::Editor(EditorModal {
                                    phase: EditorPhase::Ready(r),
                                    ..
                                })) if r.find_open
                            );
                            this.toggle_editor_find(!cur, window, cx);
                        })),
                    )
                    .child(
                        button("ed-open-ext", i18n::tr("外部编辑器", "External"))
                            .small()
                            .icon("external-link")
                            .on_click(cx.listener(|this, _, window, cx| {
                                this.switch_editor_to_external(window, cx)
                            }))
                            .build(p),
                    )
                    .child(
                        clickable(p, icon_button(p, "ed-close", "x", 16.)).on_click(cx.listener(
                            |this, _, window, cx| this.request_close_builtin_editor(window, cx),
                        )),
                    )
            }
            EditorPhase::Rejected { allow_external, .. } => row()
                .flex_none()
                .gap(px(6.))
                .when(*allow_external, |r| {
                    r.child(
                        button("ed-open-ext", i18n::tr("外部编辑器", "External"))
                            .small()
                            .icon("external-link")
                            .on_click(cx.listener(|this, _, window, cx| {
                                this.switch_editor_to_external(window, cx)
                            }))
                            .build(p),
                    )
                })
                .child(
                    clickable(p, icon_button(p, "ed-close", "x", 16.))
                        .on_click(cx.listener(|this, _, window, cx| this.close_dialog(window, cx))),
                ),
            EditorPhase::Loading { .. } => row().flex_none().child(
                clickable(p, icon_button(p, "ed-close", "x", 16.))
                    .on_click(cx.listener(|this, _, window, cx| this.close_dialog(window, cx))),
            ),
        };

        let header = row()
            .flex_none()
            .h(px(48.))
            .px(px(14.))
            .gap(px(8.))
            .border_b_1()
            .border_color(rgb(p.line))
            .bg(rgb(p.card))
            .child(icon("file-code", 17., p.primary))
            .child(
                text(shown_path, 12.5, p.text)
                    .font_family(MONO)
                    .font_weight(FontWeight::SEMIBOLD)
                    .flex_1()
                    .min_w_0()
                    .truncate(),
            )
            .when_some(
                match &modal.phase {
                    EditorPhase::Ready(r) if r.dirty => Some(()),
                    _ => None,
                },
                |r, _| {
                    r.child(
                        row()
                            .flex_none()
                            .h(px(20.))
                            .px(px(7.))
                            .rounded(px(5.))
                            .bg(rgb(p.warn_soft))
                            .child(text(
                                i18n::tr("● 未保存修改", "● Unsaved"),
                                11.,
                                p.warn_text,
                            )),
                    )
                },
            )
            .child(header_right);

        let body: Div = match &modal.phase {
            EditorPhase::Loading { .. } => col()
                .flex_1()
                .min_h_0()
                .items_center()
                .justify_center()
                .gap(px(12.))
                .bg(rgb(p.term_bg))
                .child(Spinner::new().with_size(gpui_component::Size::Medium))
                .child(text(
                    i18n::tr("正在读取文件内容…", "Loading file content…"),
                    12.5,
                    p.text_2,
                )),
            EditorPhase::Rejected { message, .. } => col()
                .flex_1()
                .min_h_0()
                .items_center()
                .justify_center()
                .gap(px(14.))
                .p(px(32.))
                .bg(rgb(p.page))
                .child(icon("triangle-alert", 28., p.warn))
                .child(
                    text(message.clone(), 13., p.text)
                        .max_w(px(460.))
                        .text_center(),
                ),
            EditorPhase::Ready(ready) => {
                let find_bar = ready.find_open.then(|| {
                    let count_txt = if ready.find_input.read(cx).value().is_empty() {
                        String::new()
                    } else if ready.matches.is_empty() {
                        i18n::tr("0 / 0", "0 / 0").to_string()
                    } else {
                        format!("{} / {}", ready.active_match + 1, ready.matches.len())
                    };
                    row()
                        .flex_none()
                        .h(px(36.))
                        .px(px(14.))
                        .gap(px(6.))
                        .border_b_1()
                        .border_color(rgb(p.line))
                        .bg(rgb(p.side))
                        .child(
                            row()
                                .w(px(248.))
                                .h(px(24.))
                                .px(px(8.))
                                .gap(px(6.))
                                .rounded(px(6.))
                                .border_1()
                                .border_color(rgb(p.primary))
                                .bg(rgb(p.field))
                                .child(icon("search", 13., p.text_3))
                                .child(
                                    div().flex_1().min_w_0().child(
                                        Input::new(&ready.find_input)
                                            .appearance(false)
                                            .small(),
                                    ),
                                )
                                .when(!count_txt.is_empty(), |r| {
                                    r.child(text(count_txt, 11., p.text_3).font_family(MONO))
                                }),
                        )
                        .child(
                            clickable(p, icon_button(p, "ed-prev", "chevron-up", 14.)).on_click(
                                cx.listener(|this, _, window, cx| {
                                    this.step_editor_match(-1, window, cx)
                                }),
                            ),
                        )
                        .child(
                            clickable(p, icon_button(p, "ed-next", "chevron-down", 14.)).on_click(
                                cx.listener(|this, _, window, cx| {
                                    this.step_editor_match(1, window, cx)
                                }),
                            ),
                        )
                        .child(text(
                            i18n::tr("Esc 关闭查找", "Esc to close find"),
                            11.5,
                            p.text_3,
                        ))
                        .child(div().flex_1())
                        .child(text(
                            if cfg!(target_os = "macos") {
                                i18n::tr("Enter 下一个 · ⌘S 保存并回传", "Enter next · ⌘S save")
                            } else {
                                i18n::tr("Enter 下一个 · Ctrl+S 保存并回传", "Enter next · Ctrl+S save")
                            },
                            11.5,
                            p.text_3,
                        ))
                });
                let conflict_bar = ready.conflict.then(|| {
                    row()
                        .flex_none()
                        .px(px(14.))
                        .py(px(8.))
                        .gap(px(10.))
                        .bg(rgb(p.warn_soft))
                        .border_t_1()
                        .border_color(rgb(p.warn))
                        .child(icon("triangle-alert", 15., p.warn))
                        .child(
                            text(
                                i18n::tr(
                                    "目标文件在编辑期间已被他人改动，已阻止静默覆盖。",
                                    "Target file was modified externally while editing. Save paused to avoid overwriting.",
                                ),
                                12.,
                                p.warn_text,
                            )
                            .flex_1()
                            .min_w_0(),
                        )
                        .child(
                            button("ed-overwrite", i18n::tr("强制覆盖保存", "Overwrite Anyway"))
                                .small()
                                .danger()
                                .on_click(cx.listener(|this, _, window, cx| {
                                    this.save_builtin_editor(true, window, cx)
                                }))
                                .build(p),
                        )
                });
                let err_bar = problem(p, &ready.error).map(|el| {
                    row()
                        .flex_none()
                        .px(px(14.))
                        .py(px(7.))
                        .bg(rgb(p.danger_soft))
                        .border_t_1()
                        .border_color(rgb(p.danger))
                        .child(el)
                });
                let pos = ready.editor.read(cx).cursor_position();
                let cursor_label = match i18n::live() {
                    Lang::ZhCn => format!("第 {} 行，第 {} 列", pos.line + 1, pos.character + 1),
                    Lang::En => format!("Ln {}, Col {}", pos.line + 1, pos.character + 1),
                };
                let save_label = match (i18n::live(), modal.side, ready.saving.is_some()) {
                    (Lang::ZhCn, _, true) => "保存中…",
                    (Lang::En, _, true) => "Saving…",
                    (Lang::ZhCn, Side::Remote, false) => {
                        if cfg!(target_os = "macos") {
                            "保存并回传 (⌘S)"
                        } else {
                            "保存并回传 (Ctrl+S)"
                        }
                    }
                    (Lang::ZhCn, Side::Local, false) => {
                        if cfg!(target_os = "macos") {
                            "保存 (⌘S)"
                        } else {
                            "保存 (Ctrl+S)"
                        }
                    }
                    (Lang::En, Side::Remote, false) => {
                        if cfg!(target_os = "macos") {
                            "Save & Sync (⌘S)"
                        } else {
                            "Save & Sync (Ctrl+S)"
                        }
                    }
                    (Lang::En, Side::Local, false) => {
                        if cfg!(target_os = "macos") {
                            "Save (⌘S)"
                        } else {
                            "Save (Ctrl+S)"
                        }
                    }
                };
                let footer_note = match (modal.side, ready.stamp.mode) {
                    (Side::Remote, Some(m)) => match i18n::live() {
                        Lang::ZhCn => format!(
                            "先写入远端 .part 校验再原子替换，保留原文件 {} 权限（上限 2 MB）",
                            files::format_octal_mode(m)
                        ),
                        Lang::En => format!(
                            "Writes remote .part & swaps atomically, preserving {} (2 MB cap)",
                            files::format_octal_mode(m)
                        ),
                    },
                    (Side::Remote, None) => i18n::tr(
                        "先写入远端 .part 校验再原子替换（上限 2 MB）",
                        "Writes remote .part & swaps atomically (2 MB cap)",
                    )
                    .into(),
                    (Side::Local, _) => i18n::tr(
                        "本地保存采用临时文件原子替换（上限 2 MB）",
                        "Saves atomically via temp file swap (2 MB cap)",
                    )
                    .into(),
                };
                let footer_actions = if ready.confirm_discard {
                    row()
                        .flex_none()
                        .gap(px(8.))
                        .child(
                            text(
                                i18n::tr("有未保存修改：", "Unsaved changes:"),
                                11.5,
                                p.warn_text,
                            ),
                        )
                        .child(
                            button("ed-keep-editing", i18n::tr("继续编辑", "Keep Editing"))
                                .small()
                                .on_click(cx.listener(|this, _, _, cx| {
                                    if let Some(Dialog::Editor(EditorModal {
                                        phase: EditorPhase::Ready(r),
                                        ..
                                    })) = &mut this.dialog
                                    {
                                        r.confirm_discard = false;
                                    }
                                    cx.notify();
                                }))
                                .build(p),
                        )
                        .child(
                            button("ed-discard-yes", i18n::tr("确认放弃", "Discard"))
                                .small()
                                .danger()
                                .on_click(cx.listener(|this, _, window, cx| {
                                    this.close_dialog(window, cx)
                                }))
                                .build(p),
                        )
                } else {
                    row()
                        .flex_none()
                        .gap(px(8.))
                        .child(
                            button(
                                "ed-cancel",
                                if ready.dirty {
                                    i18n::tr("放弃修改", "Discard")
                                } else {
                                    i18n::tr("关闭", "Close")
                                },
                            )
                            .on_click(cx.listener(|this, _, window, cx| {
                                this.request_close_builtin_editor(window, cx)
                            }))
                            .build(p),
                        )
                        .child(
                            button("ed-save", save_label)
                                .icon("save")
                                .primary()
                                .on_click(cx.listener(|this, _, window, cx| {
                                    this.save_builtin_editor(false, window, cx)
                                }))
                                .build(p),
                        )
                };

                col()
                    .flex_1()
                    .min_h_0()
                    .children(find_bar)
                    .child(
                        div()
                            .flex_1()
                            .min_h_0()
                            .bg(rgb(p.term_bg))
                            .child(
                                Editor::new(&ready.editor)
                                    .appearance(false)
                                    .bordered(false)
                                    .h_full()
                                    .w_full()
                                    .font_family(MONO)
                                    .text_size(px(12.5))
                                    .text_color(rgb(p.term_fg)),
                            ),
                    )
                    .children(conflict_bar)
                    .children(err_bar)
                    .child(
                        row()
                            .flex_none()
                            .h(px(50.))
                            .px(px(14.))
                            .gap(px(10.))
                            .border_t_1()
                            .border_color(rgb(p.line))
                            .bg(rgb(p.side))
                            .child(icon("shield-check", 15., p.ok))
                            .child(
                                text(footer_note, 11.5, p.text_2)
                                    .flex_1()
                                    .min_w_0()
                                    .truncate(),
                            )
                            .child(text(cursor_label, 11.5, p.text_3).font_family(MONO))
                            .child(footer_actions),
                    )
            }
        };

        dialog(p, w)
            .h(px(h))
            .on_key_down(cx.listener(|this, event: &KeyDownEvent, window, cx| {
                this.editor_key_down(event, window, cx)
            }))
            .child(header)
            .child(body)
    }
}
