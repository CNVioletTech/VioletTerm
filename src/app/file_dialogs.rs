//! 文件管理的弹窗：新建文件夹、新建空白文件、改名、修改权限（chmod）、确认删除、遇到同名文件怎么办。

use super::{
    dialogs::{field, problem, title},
    files::{Files, Wish, explain, picture, size, time},
    *,
};
use crate::{
    copy,
    files::{self, Entry, Kind, Place, Side, Trouble},
    i18n::{self, Lang},
    theme::{self, Palette},
    transfer::Answer,
};
use gpui::{AnyElement, ClickEvent, ClipboardItem, Div};
use gpui_component::{
    Disableable, WindowExt,
    checkbox::Checkbox,
    input::Input,
    notification::{Notification, NotificationType},
};

/// 删除前最多列出几项，多的只说还有几项。
const LISTED: usize = 6;

pub(super) enum CreateKind {
    Folder,
    EmptyFile,
    Rename(Entry),
}

pub(super) enum FileDialog {
    Name {
        files: Entity<Files>,
        side: Side,
        /// 打开弹窗时所在的文件夹，之后走开了也还是建在这里。
        at: Place,
        kind: CreateKind,
        name: Entity<InputState>,
        error: Option<SharedString>,
        working: Option<Task<()>>,
        _enter: Subscription,
    },
    Chmod {
        files: Entity<Files>,
        side: Side,
        what: Vec<Entry>,
        /// 当前九宫格 + 特殊位（0..=0o7777）。
        mode: u32,
        recursive: bool,
        has_folder: bool,
        octal: Entity<InputState>,
        syncing_octal: bool,
        error: Option<SharedString>,
        working: Option<Task<()>>,
        _subs: Vec<Subscription>,
    },
    Delete { files: Entity<Files>, side: Side, what: Vec<Entry> },
}

impl AppView {
    pub(super) fn grant(
        &mut self,
        files: &Entity<Files>,
        wish: &Wish,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let chosen = |side: Side, cx: &App| files.read(cx).pane(side).chosen();
        match wish {
            Wish::Menu(side, at) => {
                self.open_menu(Owner::Files(files.clone(), *side), At::Pointer(*at), window, cx)
            }
            Wish::OpenDefault(side, entry) => match self.settings.sftp_edit_mode {
                store::SftpEditMode::Builtin => {
                    self.open_builtin_editor(files, *side, entry.clone(), window, cx)
                }
                store::SftpEditMode::External => {
                    self.open_external_editor(files, *side, entry.clone(), window, cx)
                }
            },
            Wish::EditBuiltin(side) => {
                if let [only] = &chosen(*side, cx)[..] {
                    self.open_builtin_editor(files, *side, only.clone(), window, cx);
                }
            }
            Wish::EditExternal(side) => {
                if let [only] = &chosen(*side, cx)[..] {
                    self.open_external_editor(files, *side, only.clone(), window, cx);
                }
            }
            Wish::Bookmarks(side, at) => {
                self.open_menu(Owner::Bookmarks(files.clone(), *side), At::Button(*at), window, cx)
            }
            Wish::NewFolder(side) => self.ask_file_name(files, *side, CreateKind::Folder, window, cx),
            Wish::NewFile(side) => self.ask_file_name(files, *side, CreateKind::EmptyFile, window, cx),
            Wish::Rename(side) => {
                if let [only] = &chosen(*side, cx)[..] {
                    self.ask_file_name(files, *side, CreateKind::Rename(only.clone()), window, cx);
                }
            }
            Wish::Chmod(side) => {
                let targets: Vec<Entry> = chosen(*side, cx)
                    .into_iter()
                    .filter(|e| !e.link)
                    .collect();
                if !targets.is_empty() && !(cfg!(windows) && *side == Side::Local) {
                    self.ask_chmod(files, *side, targets, window, cx);
                }
            }
            Wish::CopyPath(side) => {
                let side = *side;
                let state = files.read(cx);
                let chosen = state.pane(side).chosen();
                let clean = |s: String| s.replace(['\r', '\n'], "\u{FFFD}");
                let text = if !chosen.is_empty() {
                    chosen
                        .into_iter()
                        .map(|e| clean(e.place.shown()))
                        .collect::<Vec<_>>()
                        .join("\n")
                } else {
                    clean(state.pane(side).at.shown())
                };
                cx.write_to_clipboard(ClipboardItem::new_string(text));
                let note = Notification::new()
                    .message(i18n::tr("已复制路径", "Path copied"))
                    .with_type(NotificationType::Success);
                window.push_notification(note, cx);
            }
            Wish::ToggleHidden => self.toggle_sftp_hidden(window, cx),
            Wish::ToggleFollowTerminal => self.toggle_sftp_follow_terminal(window, cx),
            Wish::Delete(side) => {
                let side = *side;
                let what = chosen(side, cx);
                if !what.is_empty() {
                    let files = files.clone();
                    self.dialog = Some(Dialog::File(FileDialog::Delete { files, side, what }));
                    window.focus(&self.dialog_focus, cx);
                    cx.notify();
                }
            }
        }
    }

    pub(super) fn open_external_editor(
        &mut self,
        files: &Entity<Files>,
        side: Side,
        entry: Entry,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if entry.kind != Kind::File || entry.broken_link {
            return;
        }
        let custom = self.settings.external_editor.clone();
        if side == Side::Local {
            if let Place::Local(path) = entry.place {
                match crate::editor::launch_external_editor(&custom, &path) {
                    Ok(label) => {
                        let msg = match i18n::live() {
                            Lang::ZhCn => format!("已在 {label} 中打开：{}", entry.name),
                            Lang::En => format!("Opened in {label}: {}", entry.name),
                        };
                        window.push_notification(
                            Notification::new().message(msg).with_type(NotificationType::Success),
                            cx,
                        );
                    }
                    Err(err) => self.warn(err, window, cx),
                }
            }
            return;
        }
        let Some(lane) = files.read(cx).lane() else {
            return;
        };
        let place = entry.place.clone();
        let name = entry.name.clone();
        let files_ref = files.clone();
        let lane_started = lane.clone();
        let session_tag = format!("h{}", files.read(cx).host_id.unwrap_or(0));
        let place_bg = place.clone();
        let name_bg = name.clone();
        let job = files::background(async move {
            let (raw, stamp) =
                match crate::editor::read_raw_for_edit(&lane, &place_bg, crate::editor::MAX_EXTERNAL_EDIT_BYTES).await {
                    Ok(pair) => pair,
                    Err(crate::editor::LoadError::Reject(crate::editor::TextReject::TooLarge(sz))) => {
                        return Err(Trouble::Other(match i18n::live() {
                            Lang::ZhCn => format!("文件过大（{}），超过外部编辑监听 32 MB 上限", size(sz)),
                            Lang::En => format!("File too large ({}), exceeds 32 MB external watch limit", size(sz)),
                        }));
                    }
                    Err(crate::editor::LoadError::Reject(_)) => {
                        return Err(Trouble::Other("unsupported".into()));
                    }
                    Err(crate::editor::LoadError::Trouble(why)) => return Err(why),
                };
            let (watch_dir, local_path, mtime) =
                crate::editor::create_watch_temp_file(&session_tag, &name_bg, &raw)
                    .map_err(Trouble::Other)?;
            Ok((raw, stamp, watch_dir, local_path, mtime))
        });
        cx.spawn_in(window, async move |this, cx| {
            let res = job.await;
            let _ = this.update_in(cx, |this, window, cx| match res {
                Ok((_, stamp, watch_dir, local_path, mtime)) => {
                    let tab_alive = this.sessions.iter().any(|s| {
                        s.files
                            .as_ref()
                            .is_some_and(|f| f.entity_id() == files_ref.entity_id())
                    });
                    let same_lane = tab_alive
                        && files_ref
                            .read(cx)
                            .lane()
                            .is_some_and(|cur| Arc::ptr_eq(&cur, &lane_started));
                    if !same_lane {
                        crate::editor::cleanup_watch_dir(&watch_dir);
                        return;
                    }
                    if !files_ref.read(cx).has_watch_slot(&place) {
                        crate::editor::cleanup_watch_dir(&watch_dir);
                        this.warn(
                            i18n::tr(
                                "同时监听的外部编辑文件已满（最多 6 个），请先停止空闲监听或处理冲突",
                                "External watch limit reached (max 6). Stop an active watch or resolve conflicts first",
                            ),
                            window,
                            cx,
                        );
                        return;
                    }
                    match crate::editor::launch_external_editor(&custom, &local_path) {
                        Ok(label) => {
                            files_ref.update(cx, |f, cx| {
                                f.start_watch(
                                    name.clone(),
                                    place,
                                    watch_dir,
                                    local_path,
                                    label.clone(),
                                    mtime,
                                    stamp,
                                    window,
                                    cx,
                                );
                            });
                            let msg = match i18n::live() {
                                Lang::ZhCn => format!("已在 {label} 中打开，保存后自动回传：{name}"),
                                Lang::En => format!("Opened in {label}; saves auto-sync: {name}"),
                            };
                            window.push_notification(
                                Notification::new().message(msg).with_type(NotificationType::Success),
                                cx,
                            );
                        }
                        Err(err) => {
                            crate::editor::cleanup_watch_dir(&watch_dir);
                            this.warn(err, window, cx);
                        }
                    }
                }
                Err(why) => {
                    this.warn(explain(&why, true), window, cx);
                }
            });
        })
        .detach();
    }

    pub(super) fn toggle_sftp_hidden(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let next = !self.settings.sftp_show_hidden;
        self.settings.sftp_show_hidden = next;
        if let Err(err) = self.settings.save(&store::data_dir()) {
            self.warn(
                match i18n::live() {
                    Lang::ZhCn => format!("偏好设置没存下来：{err}"),
                    Lang::En => format!("Failed to save preferences: {err}"),
                },
                window,
                cx,
            );
        }
        for s in &self.sessions {
            if let Some(files) = &s.files {
                files.update(cx, |files, cx| files.set_show_hidden(next, cx));
            }
        }
        cx.notify();
    }

    pub(super) fn toggle_sftp_follow_terminal(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let next = !self.settings.sftp_follow_terminal;
        self.settings.sftp_follow_terminal = next;
        if let Err(err) = self.settings.save(&store::data_dir()) {
            self.warn(
                match i18n::live() {
                    Lang::ZhCn => format!("偏好设置没存下来：{err}"),
                    Lang::En => format!("Failed to save preferences: {err}"),
                },
                window,
                cx,
            );
        }
        for s in &self.sessions {
            if let Some(files) = &s.files {
                files.update(cx, |files, cx| files.set_follow_terminal(next, cx));
            }
        }
        cx.notify();
    }

    pub(super) fn toggle_sftp_bookmark(
        &mut self,
        files: &Entity<Files>,
        side: Side,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let path = files.read(cx).pane(side).at.shown();
        let host_id = files.read(cx).host_id;
        match side {
            Side::Local => {
                if let Some(pos) = self.settings.local_bookmarks.iter().position(|b| b == &path) {
                    self.settings.local_bookmarks.remove(pos);
                } else {
                    self.settings.local_bookmarks.push(path);
                    store::sanitize_bookmarks(&mut self.settings.local_bookmarks);
                }
                if let Err(err) = self.settings.save(&store::data_dir()) {
                    self.warn(
                        match i18n::live() {
                            Lang::ZhCn => format!("书签没存下来：{err}"),
                            Lang::En => format!("Failed to save bookmark: {err}"),
                        },
                        window,
                        cx,
                    );
                }
                let local = self.settings.local_bookmarks.clone();
                for s in &self.sessions {
                    if let Some(f) = &s.files {
                        let remote = f.read(cx).remote_bookmarks.clone();
                        f.update(cx, |f, cx| f.set_bookmarks(local.clone(), remote, cx));
                    }
                }
            }
            Side::Remote => {
                let Some(hid) = host_id else { return };
                let Some(mut host) = self.hosts.get(hid).cloned() else {
                    return;
                };
                let mut opts = host.ssh_opts();
                if let Some(pos) = opts.bookmarks.iter().position(|b| b == &path) {
                    opts.bookmarks.remove(pos);
                } else {
                    opts.bookmarks.push(path);
                }
                host.ssh = opts.normalized();
                if let Err(err) = self.hosts.put(host.clone()) {
                    self.warn(
                        match i18n::live() {
                            Lang::ZhCn => format!("书签没存下来：{err}"),
                            Lang::En => format!("Failed to save bookmark: {err}"),
                        },
                        window,
                        cx,
                    );
                    return;
                }
                let remote = host.ssh_opts().bookmarks;
                for s in &self.sessions {
                    if let Some(f) = &s.files
                        && f.read(cx).host_id == Some(hid)
                    {
                        let local = self.settings.local_bookmarks.clone();
                        f.update(cx, |f, cx| f.set_bookmarks(local, remote.clone(), cx));
                    }
                }
            }
        }
        cx.notify();
    }

    fn ask_file_name(
        &mut self,
        files: &Entity<Files>,
        side: Side,
        kind: CreateKind,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let now = match &kind {
            CreateKind::Rename(old) => old.name.as_str(),
            CreateKind::Folder | CreateKind::EmptyFile => "",
        };
        let hint = match &kind {
            CreateKind::EmptyFile => i18n::tr("文件名（如 app.conf）", "File name (e.g. app.conf)"),
            CreateKind::Folder | CreateKind::Rename(_) => i18n::tr("名称", "Name"),
        };
        let name = Self::input(hint, now, false, window, cx);
        name.update(cx, |input, cx| {
            input.focus(window, cx);
            input.select_all(window, cx);
        });
        let _enter = cx.subscribe_in(&name, window, |this, _, event: &InputEvent, window, cx| {
            if matches!(event, InputEvent::PressEnter { .. }) {
                this.submit_file_name(window, cx);
            }
        });
        self.dialog = Some(Dialog::File(FileDialog::Name {
            files: files.clone(),
            side,
            at: files.read(cx).pane(side).at.clone(),
            kind,
            name,
            error: None,
            working: None,
            _enter,
        }));
        cx.notify();
    }

    fn ask_chmod(
        &mut self,
        files: &Entity<Files>,
        side: Side,
        what: Vec<Entry>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let has_folder = what.iter().any(|e| e.kind == Kind::Folder && !e.link);
        // 多选或含文件夹时默认剥离 setuid/setgid/sticky，防止静默扩散特殊权限位。
        let mask = if what.len() > 1 || has_folder { 0o0777 } else { 0o7777 };
        let initial_mode = what
            .first()
            .and_then(|e| e.mode)
            .map_or(0o644, |m| m & mask);
        let oct_str = files::format_octal_mode(initial_mode);
        let octal = Self::input("0755", &oct_str, false, window, cx);
        octal.update(cx, |input, cx| {
            input.focus(window, cx);
            input.select_all(window, cx);
        });
        let sub_change = cx.subscribe_in(&octal, window, |this, input, event: &InputEvent, _, cx| {
            match event {
                InputEvent::Change => {
                    let Some(Dialog::File(FileDialog::Chmod {
                        mode,
                        syncing_octal,
                        error,
                        working,
                        ..
                    })) = &mut this.dialog
                    else {
                        return;
                    };
                    if *syncing_octal || working.is_some() {
                        return;
                    }
                    let val = input.read(cx).value().to_string();
                    if let Some(parsed) = files::parse_octal_mode(&val) {
                        *mode = parsed;
                        *error = None;
                    } else if !val.trim().is_empty() {
                        *error = Some(
                            i18n::tr(
                                "请输入 3 或 4 位八进制权限（如 0755、0644）",
                                "Enter a 3- or 4-digit octal mode (e.g. 0755, 0644)",
                            )
                            .into(),
                        );
                    }
                    cx.notify();
                }
                InputEvent::PressEnter { .. } => {}
                _ => {}
            }
        });
        let sub_enter = cx.subscribe_in(&octal, window, |this, _, event: &InputEvent, window, cx| {
            if matches!(event, InputEvent::PressEnter { .. }) {
                this.submit_chmod(window, cx);
            }
        });
        self.dialog = Some(Dialog::File(FileDialog::Chmod {
            files: files.clone(),
            side,
            what,
            mode: initial_mode,
            recursive: false,
            has_folder,
            octal,
            syncing_octal: false,
            error: None,
            working: None,
            _subs: vec![sub_change, sub_enter],
        }));
        cx.notify();
    }

    fn toggle_chmod_bit(&mut self, bit: u32, window: &mut Window, cx: &mut Context<Self>) {
        let Some(Dialog::File(FileDialog::Chmod {
            mode,
            octal,
            syncing_octal,
            error,
            working,
            ..
        })) = &mut self.dialog
        else {
            return;
        };
        if working.is_some() {
            return;
        }
        *mode ^= bit;
        let text = files::format_octal_mode(*mode);
        let input = octal.clone();
        *syncing_octal = true;
        *error = None;
        input.update(cx, |state, cx| state.set_value(text, window, cx));
        if let Some(Dialog::File(FileDialog::Chmod { syncing_octal, .. })) = &mut self.dialog {
            *syncing_octal = false;
        }
        cx.notify();
    }

    pub(super) fn submit_chmod(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(Dialog::File(FileDialog::Chmod {
            files,
            side,
            what,
            recursive,
            octal,
            error,
            working,
            ..
        })) = &mut self.dialog
        else {
            return;
        };
        if working.is_some() {
            return;
        }
        let raw = octal.read(cx).value().to_string();
        let Some(parsed_mode) = files::parse_octal_mode(&raw) else {
            *error = Some(
                i18n::tr(
                    "请输入 3 或 4 位八进制权限（如 0755、0644）",
                    "Enter a 3- or 4-digit octal mode (e.g. 0755, 0644)",
                )
                .into(),
            );
            return cx.notify();
        };
        let Some(lane) = files.read(cx).lane() else {
            return self.close_dialog(window, cx);
        };
        let (files, side, targets, rec) = (files.clone(), *side, what.clone(), *recursive);
        let mode_str = files::format_octal_mode(parsed_mode);
        let doing = files::background(async move { lane.chmod(targets, parsed_mode, rec).await });
        *error = None;
        *working = Some(cx.spawn_in(window, async move |this, cx| {
            let end = doing.await;
            let _ = this.update_in(cx, |this, window, cx| match end {
                Ok(()) => {
                    this.close_dialog(window, cx);
                    files.update(cx, |files, cx| {
                        let at = files.pane(side).at.clone();
                        files.go(side, at, window, cx);
                    });
                    let note = Notification::new()
                        .message(match i18n::live() {
                            Lang::ZhCn => format!("已更新权限为 {mode_str}"),
                            Lang::En => format!("Permissions updated to {mode_str}"),
                        })
                        .with_type(NotificationType::Success);
                    window.push_notification(note, cx);
                }
                Err(why) => {
                    files.update(cx, |files, cx| {
                        let at = files.pane(side).at.clone();
                        files.go(side, at, window, cx);
                    });
                    if let Some(Dialog::File(FileDialog::Chmod { error, working, .. })) =
                        &mut this.dialog
                    {
                        *error = Some(explain(&why, false).into());
                        *working = None;
                    }
                    cx.notify();
                }
            });
        }));
        cx.notify();
    }

    pub(super) fn submit_file_name(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(Dialog::File(FileDialog::Name { files, side, at, kind, name, error, working, .. })) =
            &mut self.dialog
        else {
            return;
        };
        if working.is_some() {
            return;
        }
        let name = name.read(cx).value().to_string();
        // 没改就不动。原来的名字前后可能就带着空格，所以去掉空格之前先比。
        if let CreateKind::Rename(old) = kind
            && old.name == name
        {
            return self.close_dialog(window, cx);
        }
        let name = name.trim().to_string();
        if !files::is_good_name(&name, *side) {
            let why = if name.is_empty() {
                i18n::tr("名称没填", "Name is required")
            } else {
                copy::get().name_bad
            };
            *error = Some(why.into());
            return cx.notify();
        }
        let Some(lane) = files.read(cx).lane() else {
            return self.close_dialog(window, cx);
        };
        let (files, side, at) = (files.clone(), *side, at.clone());
        let op = match kind {
            CreateKind::Rename(old) => Some((true, old.place.clone())),
            CreateKind::Folder => Some((false, at.clone())),
            CreateKind::EmptyFile => None,
        };
        let created_dot = name.starts_with('.');
        let doing = files::background(async move {
            match op {
                Some((true, old)) => lane.rename(&old, &name).await,
                Some((false, _)) => {
                    let place = at.join(&name);
                    lane.make_folder(&place, None).await.map(|()| place)
                }
                None => {
                    let place = at.join(&name);
                    lane.make_file(&place).await.map(|()| place)
                }
            }
        });
        *error = None;
        *working = Some(cx.spawn_in(window, async move |this, cx| {
            let end = doing.await;
            let _ = this.update_in(cx, |this, window, cx| match end {
                Ok(place) => {
                    let hidden_off = !files.read(cx).show_hidden;
                    this.close_dialog(window, cx);
                    files.update(cx, |files, cx| files.reveal(side, place, window, cx));
                    if created_dot && hidden_off {
                        let note = Notification::new()
                            .message(i18n::tr(
                                "已创建隐藏项（当前已关闭显示隐藏文件）",
                                "Created hidden item (hidden files are currently off)",
                            ))
                            .with_type(NotificationType::Info);
                        window.push_notification(note, cx);
                    }
                }
                Err(why) => {
                    if let Some(Dialog::File(FileDialog::Name { error, working, .. })) =
                        &mut this.dialog
                    {
                        *error = Some(explain(&why, false).into());
                        *working = None;
                    }
                    cx.notify();
                }
            });
        }));
        cx.notify();
    }

    pub(super) fn delete_files(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(Dialog::File(FileDialog::Delete { files, side, what })) = self.dialog.take() else {
            return;
        };
        files.update(cx, |files, cx| files.delete(side, what, window, cx));
        self.show(self.active, window, cx);
    }

    pub(super) fn file_dialog(&self, ask: &FileDialog, cx: &mut Context<Self>) -> Div {
        let p = theme::current(cx);
        let c = copy::get();
        match ask {
            FileDialog::Name { kind, name, error, working, .. } => {
                let go = button("go", i18n::tr("确定", "OK"));
                let go = if working.is_none() { go.primary() } else { go };
                let heading = match kind {
                    CreateKind::Rename(_) => i18n::tr("改名", "Rename"),
                    CreateKind::Folder => i18n::tr("新建文件夹", "New Folder"),
                    CreateKind::EmptyFile => i18n::tr("新建空白文件", "New Empty File"),
                };
                dialog(p, 400.)
                    .p(px(24.))
                    .gap(px(14.))
                    .child(title(p, heading))
                    .child(field(p, i18n::tr("名称", "Name"), name, false).flex_none())
                    .children(problem(p, error))
                    .child(self.answers(go, cx, Self::submit_file_name))
            }
            FileDialog::Chmod {
                what,
                mode,
                recursive,
                has_folder,
                octal,
                error,
                working,
                ..
            } => {
                let subtitle = if what.len() == 1 {
                    what[0].place.shown()
                } else {
                    match i18n::live() {
                        Lang::ZhCn => format!("已选中 {} 项（跳过软链接）", what.len()),
                        Lang::En => format!("{} items selected (symlinks skipped)", what.len()),
                    }
                };
                let perm_bit = |id: &'static str, bit: u32| {
                    let checked = (*mode & bit) != 0;
                    div()
                        .flex()
                        .justify_center()
                        .child(
                            Checkbox::new(id)
                                .checked(checked)
                                .disabled(working.is_some())
                                .on_click(cx.listener(move |this, _, window, cx| {
                                    this.toggle_chmod_bit(bit, window, cx)
                                })),
                        )
                };
                let matrix_row = |label: &'static str, r_id, r_b, w_id, w_b, x_id, x_b| {
                    row()
                        .h(px(26.))
                        .child(text(label, 12.5, p.text).w(px(116.)).flex_none())
                        .child(div().flex_1().child(perm_bit(r_id, r_b)))
                        .child(div().flex_1().child(perm_bit(w_id, w_b)))
                        .child(div().flex_1().child(perm_bit(x_id, x_b)))
                };
                let go = button("go", i18n::tr("应用权限", "Apply")).icon("check");
                let go = if working.is_none() { go.primary() } else { go };
                let preview = files::format_mode(Some(*mode), false);
                dialog(p, 412.)
                    .p(px(22.))
                    .gap(px(12.))
                    .child(
                        row()
                            .gap(px(9.))
                            .child(icon("lock", 18., p.primary))
                            .child(
                                col()
                                    .flex_1()
                                    .min_w_0()
                                    .child(title(p, i18n::tr("修改权限 (chmod)", "Permissions (chmod)")))
                                    .child(text(subtitle, 11.5, p.text_3).font_family(MONO).truncate()),
                            ),
                    )
                    .child(
                        tray(p)
                            .gap(px(6.))
                            .child(
                                row()
                                    .h(px(20.))
                                    .child(div().w(px(116.)).flex_none())
                                    .child(text(i18n::tr("读取 (r)", "Read (r)"), 11., p.text_3).flex_1().text_center())
                                    .child(text(i18n::tr("写入 (w)", "Write (w)"), 11., p.text_3).flex_1().text_center())
                                    .child(text(i18n::tr("执行 (x)", "Exec (x)"), 11., p.text_3).flex_1().text_center()),
                            )
                            .child(matrix_row(
                                i18n::tr("所有者 (Owner)", "Owner"),
                                "cm-ur", 0o400, "cm-uw", 0o200, "cm-ux", 0o100,
                            ))
                            .child(matrix_row(
                                i18n::tr("所属组 (Group)", "Group"),
                                "cm-gr", 0o040, "cm-gw", 0o020, "cm-gx", 0o010,
                            ))
                            .child(matrix_row(
                                i18n::tr("其他人 (Other)", "Other"),
                                "cm-or", 0o004, "cm-ow", 0o002, "cm-ox", 0o001,
                            )),
                    )
                    .child(
                        row()
                            .gap(px(10.))
                            .child(text(i18n::tr("八进制权限", "Octal Mode"), 12.5, p.text).flex_none())
                            .child(
                                div().w(px(96.)).flex_none().child(
                                    gpui::Styled::h(Input::new(octal), px(32.))
                                        .font_family(MONO)
                                        .text_size(px(13.)),
                                ),
                            )
                            .child(
                                row()
                                    .h(px(26.))
                                    .px(px(9.))
                                    .gap(px(5.))
                                    .rounded(px(6.))
                                    .bg(rgb(p.active))
                                    .child(icon("shield-check", 12., p.primary))
                                    .child(text(preview, 11.5, p.primary).font_family(MONO)),
                            )
                            .when((*mode & 0o7000) != 0, |this| {
                                this.child(
                                    row()
                                        .h(px(22.))
                                        .px(px(7.))
                                        .rounded(px(5.))
                                        .bg(rgb(p.danger_soft))
                                        .child(text(
                                            i18n::tr("含特殊位", "Special bits"),
                                            10.5,
                                            p.danger_text,
                                        )),
                                )
                            }),
                    )
                    .child(
                        Checkbox::new("cm-recursive")
                            .label(if *has_folder {
                                i18n::tr("递归应用到子目录与文件（不跟随软链接）", "Apply recursively (skips symlinks)")
                            } else {
                                i18n::tr("递归应用到子目录与文件（仅文件夹可用）", "Apply recursively (folders only)")
                            })
                            .checked(*recursive)
                            .disabled(!*has_folder || working.is_some())
                            .text_size(px(12.))
                            .on_click(cx.listener(|this, on: &bool, _, cx| {
                                if let Some(Dialog::File(FileDialog::Chmod {
                                    recursive,
                                    working,
                                    ..
                                })) = &mut this.dialog
                                    && working.is_none()
                                {
                                    *recursive = *on;
                                }
                                cx.notify();
                            })),
                    )
                    .children(problem(p, error))
                    .child(self.answers(go, cx, Self::submit_chmod))
            }
            FileDialog::Delete { side, what, .. } => {
                let note = match side {
                    Side::Local => c.delete_local,
                    Side::Remote => c.delete_remote,
                };
                let heading = match (i18n::live(), side) {
                    (Lang::ZhCn, Side::Local) => format!("确定删除本地的 {} 项吗？", what.len()),
                    (Lang::ZhCn, Side::Remote) => format!("确定删除服务器上的 {} 项吗？", what.len()),
                    (Lang::En, Side::Local) => format!("Delete {} local item(s)?", what.len()),
                    (Lang::En, Side::Remote) => format!("Delete {} remote item(s)?", what.len()),
                };
                let line = |entry: &Entry| {
                    let (sign, _) = picture(p, entry);
                    let about = match entry.kind {
                        _ if entry.link => i18n::tr("链接", "Symlink").into(),
                        Kind::Folder => i18n::tr("文件夹", "Folder").into(),
                        Kind::File => size(entry.size),
                        Kind::Other => "—".into(),
                    };
                    row()
                        .h(px(24.))
                        .gap(px(9.))
                        .child(icon(sign, 16., p.text_2))
                        .child(text(entry.name.clone(), 12.5, p.text).flex_1().min_w_0().truncate())
                        .child(text(about, 12., p.text_3).flex_none())
                };
                // 只多一项时，直接列出来也不占更多地方。
                let listed = if what.len() == LISTED + 1 { LISTED + 1 } else { LISTED };
                let rest = what.len().saturating_sub(listed);
                dialog(p, 440.)
                    .p(px(24.))
                    .gap(px(14.))
                    .child(
                        row()
                            .gap(px(10.))
                            .child(icon("trash", 20., p.danger))
                            .child(title(p, heading).flex_1().min_w_0()),
                    )
                    .child(text(note, 13., p.text_2))
                    .child(
                        tray(p)
                            .children(what.iter().take(listed).map(line))
                            .when(rest > 0, |this| {
                                this.child(
                                    text(
                                        match i18n::live() {
                                            Lang::ZhCn => format!("还有 {rest} 项"),
                                            Lang::En => format!("and {rest} more"),
                                        },
                                        12.,
                                        p.text_3,
                                    )
                                    .pt(px(4.)),
                                )
                            }),
                    )
                    .child(self.answers(
                        button("go", i18n::tr("删除", "Delete")).danger(),
                        cx,
                        Self::delete_files,
                    ))
            }
        }
    }

    /// 同名文件的询问。只在正看着文件管理、又没有别的弹窗时出来，不打断终端里打字。
    pub(super) fn question_dialog(&self, cx: &mut Context<Self>) -> Option<AnyElement> {
        let p = theme::current(cx);
        let c = copy::get();
        let session = self.session(self.active?)?;
        if session.tab != Tab::Files || self.has_modal() || self.menu.is_some() {
            return None;
        }
        let files = session.files.as_ref()?;
        let state = files.read(cx);
        let (asked, up) = state.asking_about()?;
        let (number, question) = (asked.number, &asked.question);
        let all = state.same_for_all == Some(number);
        let (title_text, going_label, existing_label) = if up {
            (
                i18n::tr("服务器上已有同名文件", "File already exists on server"),
                i18n::tr("要上传的", "Uploading"),
                i18n::tr("服务器上的", "On server"),
            )
        } else {
            (
                i18n::tr("本地已有同名文件", "File already exists locally"),
                i18n::tr("要下载的", "Downloading"),
                i18n::tr("本地已有的", "Existing local"),
            )
        };
        let prompt = match i18n::live() {
            Lang::ZhCn => format!("{} 已经在目标文件夹里，要怎么处理？", question.from.name),
            Lang::En => format!("\"{}\" already exists in the destination folder. What would you like to do?", question.from.name),
        };
        let line = |label: &'static str, entry: &Entry| {
            row()
                .h(px(24.))
                .child(text(label, 12.5, p.text_3).flex_none().w(px(104.)))
                .child(text(size(entry.size), 12.5, p.text).flex_1())
                .child(text(time(entry.modified), 12.5, p.text_2).flex_none())
        };
        let choose = |id: &'static str, label: &'static str, answer: Answer| {
            let files = files.clone();
            button(id, label).on_click(cx.listener(move |_, event: &ClickEvent, _, cx| {
                // 手快连点两下，第二下不能算到下一个文件头上。
                if event.click_count() < 2 {
                    files.update(cx, |files, cx| files.answer(number, answer, cx));
                    cx.notify();
                }
            }))
        };
        let tick = files.clone();
        Some(overlay(
            p,
            dialog(p, 460.)
                .p(px(24.))
                .gap(px(14.))
                .child(
                    row()
                        .gap(px(10.))
                        .child(icon("files", 20., p.primary))
                        .child(title(p, title_text)),
                )
                .child(text(prompt, 13., p.text_2))
                .child(
                    tray(p)
                        .child(line(going_label, &question.from))
                        .child(line(existing_label, &question.there)),
                )
                .child(
                    Checkbox::new("same-for-all")
                        .label(c.same_for_all)
                        .checked(all)
                        .text_size(px(13.))
                        .on_click(cx.listener(move |_, on: &bool, _, cx| {
                            let on = *on;
                            tick.update(cx, |files, _| files.same_for_all = on.then_some(number));
                            cx.notify();
                        })),
                )
                .child(
                    row()
                        .justify_end()
                        .gap(px(10.))
                        .child(choose("skip", i18n::tr("跳过", "Skip"), Answer::Skip).build(p))
                        .child(choose("keep-both", i18n::tr("都保留", "Keep Both"), Answer::KeepBoth).build(p))
                        .child(choose("overwrite", i18n::tr("覆盖", "Overwrite"), Answer::Overwrite).primary().build(p)),
                ),
        ))
    }
}

/// 弹窗里放清单的浅色底。
fn tray(p: &Palette) -> Div {
    col().px(px(14.)).py(px(10.)).rounded(px(9.)).bg(rgb(p.tile))
}
