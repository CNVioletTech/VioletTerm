//! 文件管理的弹窗：新建文件夹、改名、确认删除、遇到同名文件怎么办。

use super::{
    dialogs::{field, problem, title},
    files::{Files, Wish, explain, picture, size, time},
    *,
};
use crate::{
    copy,
    files::{self, Entry, Kind, Place, Side},
    i18n::{self, Lang},
    theme::{self, Palette},
    transfer::Answer,
};
use gpui::{AnyElement, ClickEvent, Div};
use gpui_component::checkbox::Checkbox;

/// 删除前最多列出几项，多的只说还有几项。
const LISTED: usize = 6;

pub(super) enum FileDialog {
    /// old 是要改名的那个，没有就是新建文件夹。
    Name {
        files: Entity<Files>,
        side: Side,
        /// 打开弹窗时所在的文件夹，之后走开了也还是建在这里。
        at: Place,
        old: Option<Entry>,
        name: Entity<InputState>,
        error: Option<SharedString>,
        working: Option<Task<()>>,
        _enter: Subscription,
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
        match *wish {
            Wish::Menu(side, at) => {
                self.open_menu(Owner::Files(files.clone(), side), At::Pointer(at), window, cx)
            }
            Wish::NewFolder(side) => self.ask_file_name(files, side, None, window, cx),
            Wish::Rename(side) => {
                if let [only] = &chosen(side, cx)[..] {
                    self.ask_file_name(files, side, Some(only.clone()), window, cx);
                }
            }
            Wish::Delete(side) => {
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

    fn ask_file_name(
        &mut self,
        files: &Entity<Files>,
        side: Side,
        old: Option<Entry>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let now = old.as_ref().map_or("", |old| old.name.as_str());
        let name = Self::input(i18n::tr("名称", "Name"), now, false, window, cx);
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
            old,
            name,
            error: None,
            working: None,
            _enter,
        }));
        cx.notify();
    }

    pub(super) fn submit_file_name(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(Dialog::File(FileDialog::Name { files, side, at, old, name, error, working, .. })) =
            &mut self.dialog
        else {
            return;
        };
        if working.is_some() {
            return;
        }
        let name = name.read(cx).value().to_string();
        // 没改就不动。原来的名字前后可能就带着空格，所以去掉空格之前先比。
        if old.as_ref().is_some_and(|old| old.name == name) {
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
        let old = old.as_ref().map(|old| old.place.clone());
        let doing = files::background(async move {
            match old {
                Some(old) => lane.rename(&old, &name).await,
                None => {
                    let place = at.join(&name);
                    lane.make_folder(&place, None).await.map(|()| place)
                }
            }
        });
        *error = None;
        *working = Some(cx.spawn_in(window, async move |this, cx| {
            let end = doing.await;
            let _ = this.update_in(cx, |this, window, cx| match end {
                Ok(place) => {
                    this.close_dialog(window, cx);
                    files.update(cx, |files, cx| files.reveal(side, place, window, cx));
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
            FileDialog::Name { old, name, error, working, .. } => {
                let go = button("go", i18n::tr("确定", "OK"));
                let go = if working.is_none() { go.primary() } else { go };
                dialog(p, 400.)
                    .p(px(24.))
                    .gap(px(14.))
                    .child(title(
                        p,
                        if old.is_some() {
                            i18n::tr("改名", "Rename")
                        } else {
                            i18n::tr("新建文件夹", "New Folder")
                        },
                    ))
                    .child(field(p, i18n::tr("名称", "Name"), name, false).flex_none())
                    .children(problem(p, error))
                    .child(self.answers(go, cx, Self::submit_file_name))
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
