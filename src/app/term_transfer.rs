//! 终端内联传输（Zmodem `rz`/`sz` + `trzsz` `trz`/`tsz`）的界面协调与浮层渲染：
//! - 智能分流拖入终端的外部文件（等待传输直接开传 / 空闲弹三项菜单 / 全屏程序自动拦截）；
//! - 顶部右侧轻量拖拽动作卡片（`trz` 上传 / `rz` 上传 / 仅填入转义路径）；
//! - 底部左侧非侵入式进度卡片（协议徽标、校验状态、打开目录与 `Esc` 取消）。

use super::*;
use crate::{
    i18n::{self, Lang},
    term_transfer::{
        self, PickerReply, STAGED_UPLOAD_TTL, TransferDir, TransferPhase, TransferProto,
        TransferSnapshot, TransferTrigger, WireChannel,
    },
    theme::{self, ON_PRIMARY},
    trzsz, zmodem,
};
use futures::channel::oneshot;
use gpui::{Div, FontWeight, Stateful};
use gpui_component::{
    WindowExt as _,
    notification::{Notification, NotificationType},
};
use std::path::PathBuf;

pub(super) struct PendingTermDrop {
    pub paths: Vec<PathBuf>,
    pub summary: String,
    pub has_dir: bool,
}

impl AppView {
    /// 启动由远端协议头触发的终端内联文件传输任务。
    pub(super) fn start_inline_transfer(
        &mut self,
        id: usize,
        trigger: TransferTrigger,
        mut wire: WireChannel,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let default_dl = self.settings.effective_term_download_dir();
        let ask_dl = self.settings.term_ask_download_dir;
        let Some(session) = self.session_mut(id) else {
            return;
        };
        let shared = session.view.read(cx).shared_handle().clone();
        let state = shared.transfer_state();
        let staged = session
            .staged_upload
            .take()
            .filter(|(_, at)| at.elapsed() <= STAGED_UPLOAD_TTL)
            .map(|(paths, _)| paths);
        let is_upload = trigger.dir() == TransferDir::Upload;
        let allow_dir = trigger.allow_dir();

        // 决定是否需要弹本地文件/目录选择框。
        #[cfg(feature = "selftest")]
        let selftest_upload = is_upload.then(term_transfer::take_selftest_upload_paths).flatten();
        #[cfg(not(feature = "selftest"))]
        let selftest_upload: Option<Vec<PathBuf>> = None;

        #[cfg(feature = "selftest")]
        let selftest_dl = (!is_upload).then(term_transfer::get_selftest_download_dir).flatten();
        #[cfg(not(feature = "selftest"))]
        let selftest_dl: Option<PathBuf> = None;

        let preset_upload = staged.or(selftest_upload);
        let preset_dl = selftest_dl.or_else(|| (!is_upload && !ask_dl).then_some(default_dl));
        let waiting_picker = (is_upload && preset_upload.is_none()) || (!is_upload && preset_dl.is_none());

        let target_label = if is_upload {
            i18n::tr("当前终端目录", "current terminal dir").into()
        } else if let Some(ref d) = preset_dl {
            term_transfer::short_dir_label(d)
        } else {
            i18n::tr("等待选择目录…", "Choosing folder…").into()
        };
        let tid = state.begin(trigger, target_label, preset_dl.clone(), waiting_picker);
        session.transfer_card_dismissed_id = 0;
        session.pending_drop = None;

        let prompt_rx = if waiting_picker {
            let (tx, rx) = oneshot::channel::<PickerReply>();
            state.set_picker_tx(tx);
            let prompt_opts = if is_upload {
                gpui::PathPromptOptions {
                    files: true,
                    directories: allow_dir,
                    multiple: true,
                    prompt: Some(
                        if allow_dir {
                            i18n::tr("选择要上传的文件或文件夹", "Select files or folders to upload")
                        } else {
                            i18n::tr("选择要上传的文件", "Select files to upload")
                        }
                        .into(),
                    ),
                }
            } else {
                gpui::PathPromptOptions {
                    files: false,
                    directories: true,
                    multiple: false,
                    prompt: Some(
                        i18n::tr("选择文件保存目录", "Select download folder").into(),
                    ),
                }
            };
            let os_rx = cx.prompt_for_paths(prompt_opts);
            let st_for_prompt = state.clone();
            cx.spawn(async move |_, _| {
                if let Ok(Ok(Some(chosen))) = os_rx.await
                    && !chosen.is_empty()
                {
                    if is_upload {
                        let _ = st_for_prompt.try_supply_upload_for(tid, chosen);
                    } else if let Some(dir) = chosen.into_iter().next() {
                        let _ = st_for_prompt.try_supply_download_dir_for(tid, dir);
                    }
                } else {
                    st_for_prompt.request_cancel_for(tid);
                }
            })
            .detach();
            Some(rx)
        } else {
            None
        };

        let shared_bg = shared.clone();
        let st_bg = state.clone();
        let worker = crate::ssh::runtime().spawn(async move {
            let reply = if let Some(rx) = prompt_rx {
                match rx.await {
                    Ok(r) => r,
                    Err(_) => PickerReply::Cancel,
                }
            } else if is_upload {
                PickerReply::Upload(preset_upload.unwrap_or_default())
            } else {
                PickerReply::Download(preset_dl.unwrap_or_default())
            };

            let outcome: Result<(TransferPhase, Vec<u8>), String> = match (trigger, reply) {
                (TransferTrigger::TrzszDownload { .. }, PickerReply::Cancel)
                | (TransferTrigger::TrzszUpload { .. }, PickerReply::Cancel) => {
                    let tail = trzsz::cancel_handshake(wire).await;
                    Ok((TransferPhase::Cancelled, tail))
                }
                (TransferTrigger::ZmodemDownload, PickerReply::Cancel)
                | (TransferTrigger::ZmodemUpload { .. }, PickerReply::Cancel) => {
                    let _ = wire.send_bytes(zmodem::ZMODEM_ABORT.to_vec());
                    let tail = wire.drain_briefly(Duration::from_millis(200)).await;
                    Ok((TransferPhase::Cancelled, tail))
                }
                (TransferTrigger::TrzszDownload { .. }, PickerReply::Download(dir)) => {
                    st_bg.set_dest_dir(dir.clone());
                    trzsz::run_download(wire, &dir, &st_bg).await
                }
                (TransferTrigger::TrzszUpload { allow_dir, .. }, PickerReply::Upload(paths)) => {
                    trzsz::run_upload(wire, &paths, allow_dir, &st_bg).await
                }
                (TransferTrigger::ZmodemDownload, PickerReply::Download(dir)) => {
                    st_bg.set_dest_dir(dir.clone());
                    zmodem::run_download(wire, &dir, &st_bg).await
                }
                (TransferTrigger::ZmodemUpload { .. }, PickerReply::Upload(paths)) => {
                    zmodem::run_upload(wire, &paths, &st_bg).await
                }
                _ => Ok((TransferPhase::Cancelled, Vec::new())),
            };

            shared_bg.release_transfer_pipe_for(tid);
            match outcome {
                Ok((phase, tail)) => {
                    shared_bg.ingest_plain_tail(&tail);
                    st_bg.finish_for(tid, phase.clone());
                    phase
                }
                Err(err) => {
                    let phase = if st_bg.is_cancelled() {
                        TransferPhase::Cancelled
                    } else {
                        TransferPhase::Failed(err)
                    };
                    st_bg.finish_for(tid, phase.clone());
                    phase
                }
            }
        });

        let task = cx.spawn_in(window, async move |this, cx| {
            let res = worker.await;
            let _ = this.update_in(cx, |this, window, cx| {
                if let Some(s) = this.session_mut(id) {
                    s.transfer_task = None;
                }
                match res {
                    Ok(TransferPhase::Done { summary }) => {
                        window.push_notification(
                            Notification::new()
                                .message(summary)
                                .with_type(NotificationType::Success),
                            cx,
                        );
                    }
                    Ok(TransferPhase::Failed(err)) => {
                        this.warn(err, window, cx);
                    }
                    _ => {}
                }
                cx.notify();
            });
        });
        session.transfer_task = Some(task);
        cx.notify();
    }

    /// 外部文件拖拽进入终端区域时的智能分流（绝不盲目回车跑未知命令）。
    pub(super) fn on_terminal_external_drop(
        &mut self,
        id: usize,
        paths: Vec<PathBuf>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if paths.is_empty() {
            return;
        }
        let Some(session) = self.session(id) else {
            return;
        };
        if !matches!(session.status, Status::Connected) || !session.supports_terminal() {
            return;
        }
        let view = session.view.clone();
        let shared = view.read(cx).shared_handle().clone();
        let state = shared.transfer_state();

        // 1. 远端正在等待 `rz` / `trz` 选文件：直接送入传输！
        if state.try_supply_upload(paths.clone()) {
            return;
        }
        // 2. 其他传输正在进行中：拦截防干扰协议流。
        if shared.has_active_transfer() {
            self.warn(
                i18n::tr(
                    "当前已有终端文件传输正在进行，请等待完成或按 Esc 取消",
                    "A terminal file transfer is already in progress. Wait or press Esc to cancel",
                ),
                window,
                cx,
            );
            return;
        }
        // 3. `vim` / `top` 等全屏或鼠标程序运行中：拦截防误输入。
        if view.read(cx).is_fullscreen_or_mouse() {
            self.warn(
                i18n::tr(
                    "当前正在运行全屏程序（如 vim / top），已自动拦截拖拽，防止误输入",
                    "Fullscreen program active (e.g. vim / top); drop blocked to prevent accidental input",
                ),
                window,
                cx,
            );
            return;
        }
        // 4. 空闲 Shell：后台汇总文件大小与目录标志后弹出三项轻量动作卡片。
        let paths_bg = paths.clone();
        cx.spawn_in(window, async move |this, cx| {
            let summary_res = crate::ssh::runtime()
                .spawn_blocking(move || term_transfer::summarize_dropped_paths(&paths_bg))
                .await;
            let Ok((summary, has_dir)) = summary_res else {
                return;
            };
            if summary.is_empty() {
                return;
            }
            let _ = this.update_in(cx, |this, _, cx| {
                if let Some(s) = this.session_mut(id) {
                    if matches!(s.status, Status::Connected)
                        && !s.view.read(cx).is_busy_for_inject()
                    {
                        s.pending_drop = Some(PendingTermDrop {
                            paths,
                            summary,
                            has_dir,
                        });
                        cx.notify();
                    }
                }
            });
        })
        .detach();
    }

    pub(super) fn dismiss_term_drop(&mut self, id: usize, cx: &mut Context<Self>) {
        if let Some(s) = self.session_mut(id) {
            s.pending_drop = None;
            cx.notify();
        }
    }

    pub(super) fn drop_action_trz(&mut self, id: usize, window: &mut Window, cx: &mut Context<Self>) {
        let Some(s) = self.session_mut(id) else {
            return;
        };
        let Some(drop) = s.pending_drop.take() else {
            return;
        };
        if s.view.read(cx).is_busy_for_inject() {
            return;
        }
        let cmd = if drop.has_dir { "trz -d\r" } else { "trz\r" };
        let shared = s.view.read(cx).shared_handle().clone();
        s.staged_upload = Some((drop.paths, Instant::now()));
        shared.send_raw_bytes(cmd.as_bytes().to_vec());
        window.focus(&s.view.focus_handle(cx), cx);
        cx.notify();
    }

    pub(super) fn drop_action_rz(&mut self, id: usize, window: &mut Window, cx: &mut Context<Self>) {
        let (has_dir, busy) = match self.session(id) {
            Some(s) => (
                s.pending_drop.as_ref().is_some_and(|d| d.has_dir),
                s.view.read(cx).is_busy_for_inject(),
            ),
            None => return,
        };
        if busy {
            return;
        }
        if has_dir {
            self.warn(
                i18n::tr(
                    "传统 rz (Zmodem) 不支持直接上传文件夹，请改用「用 trz 上传」",
                    "Legacy rz (Zmodem) does not support folders. Use \"Upload via trz\" instead",
                ),
                window,
                cx,
            );
            return;
        }
        let Some(s) = self.session_mut(id) else {
            return;
        };
        let Some(drop) = s.pending_drop.take() else {
            return;
        };
        let shared = s.view.read(cx).shared_handle().clone();
        s.staged_upload = Some((drop.paths, Instant::now()));
        shared.send_raw_bytes(b"rz -be\r".to_vec());
        window.focus(&s.view.focus_handle(cx), cx);
        cx.notify();
    }

    pub(super) fn drop_action_path(
        &mut self,
        id: usize,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(s) = self.session_mut(id) else {
            return;
        };
        if s.view.read(cx).is_busy_for_inject() {
            return;
        }
        let Some(drop) = s.pending_drop.take() else {
            return;
        };
        let escaped = term_transfer::shell_escape_paths(&drop.paths);
        let view = s.view.clone();
        view.update(cx, |v, cx| v.fill_command(&escaped, cx));
        window.focus(&view.focus_handle(cx), cx);
        cx.notify();
    }

    pub(super) fn dismiss_term_transfer_card(&mut self, id: usize, cx: &mut Context<Self>) {
        if let Some(s) = self.session_mut(id)
            && let Some(snap) = s.view.read(cx).shared_handle().transfer_state().snapshot()
            && !snap.phase.is_active()
        {
            s.transfer_card_dismissed_id = snap.id;
            cx.notify();
        }
    }

    /// 终端右上角悬浮拖拽动作卡片（对齐草稿 #4）。
    pub(super) fn render_term_drop_menu(
        &self,
        session: &Session,
        drop: &PendingTermDrop,
        cx: &mut Context<Self>,
    ) -> Stateful<Div> {
        let p = theme::current(cx);
        let id = session.id;
        let head_icon = if drop.has_dir { "folder" } else { "file" };
        let head_text = match i18n::live() {
            Lang::ZhCn => format!("拖入：{}", drop.summary),
            Lang::En => format!("Drop: {}", drop.summary),
        };
        let hover_bg = p.active;
        let action_row = |btn_id: &'static str,
                          ico: &'static str,
                          label: &'static str,
                          tag: &'static str,
                          highlight: bool,
                          handler: fn(&mut Self, usize, &mut Window, &mut Context<Self>)| {
            row()
                .id((btn_id, id))
                .w_full()
                .h(px(36.))
                .px(px(10.))
                .gap(px(8.))
                .rounded(px(7.))
                .cursor_pointer()
                .when(highlight, |r| r.bg(rgb(p.active)))
                .hover(move |s| s.bg(rgb(hover_bg)))
                .child(icon(ico, 14., if highlight { p.primary } else { p.text_2 }))
                .child(
                    text(label, 12.5, if highlight { p.primary } else { p.text })
                        .flex_1()
                        .min_w_0()
                        .font_weight(if highlight {
                            FontWeight::MEDIUM
                        } else {
                            FontWeight::NORMAL
                        })
                        .truncate(),
                )
                .child(text(tag, 10.5, p.text_3).flex_none())
                .on_click(cx.listener(move |this, _, window, cx| handler(this, id, window, cx)))
        };
        col()
            .id(("term-drop-menu", id))
            .absolute()
            .top(px(12.))
            .right(px(14.))
            .w(px(316.))
            .p(px(8.))
            .gap(px(4.))
            .rounded(px(11.))
            .bg(rgb(p.pop))
            .border_1()
            .border_color(rgb(p.pop_line))
            .shadow(shadow(p.shadow_dialog, 6., 22.))
            .child(
                row()
                    .w_full()
                    .min_h(px(36.))
                    .px(px(10.))
                    .gap(px(7.))
                    .rounded(px(7.))
                    .bg(rgb(p.tile))
                    .border_1()
                    .border_color(rgb(p.primary))
                    .child(icon(head_icon, 14., p.primary))
                    .child(
                        text(head_text, 12., p.text)
                            .flex_1()
                            .min_w_0()
                            .font_weight(FontWeight::MEDIUM)
                            .truncate(),
                    )
                    .child(
                        div()
                            .id(("term-drop-close", id))
                            .flex_none()
                            .size(px(20.))
                            .rounded(px(4.))
                            .flex()
                            .items_center()
                            .justify_center()
                            .cursor_pointer()
                            .hover(|s| s.opacity(0.65))
                            .on_click(cx.listener(move |this, _, _, cx| {
                                this.dismiss_term_drop(id, cx)
                            }))
                            .child(icon("x", 12., p.text_3)),
                    ),
            )
            .child(action_row(
                "drop-act-trz",
                "upload",
                i18n::tr("用 trz 上传到当前目录", "Upload here via trz"),
                i18n::tr("穿透 tmux", "tmux-safe"),
                true,
                Self::drop_action_trz,
            ))
            .child(action_row(
                "drop-act-rz",
                "arrow-up",
                i18n::tr("用 rz (Zmodem) 上传", "Upload via rz (Zmodem)"),
                i18n::tr("兼容 lrzsz", "lrzsz"),
                false,
                Self::drop_action_rz,
            ))
            .child(action_row(
                "drop-act-path",
                "terminal",
                i18n::tr("仅填入转义文件路径", "Insert escaped path(s)"),
                i18n::tr("不自动回车", "No Enter"),
                false,
                Self::drop_action_path,
            ))
    }

    /// 终端底部左侧内联传输进度卡片（对齐草稿 #4）。
    pub(super) fn render_term_transfer_card(
        &self,
        session: &Session,
        snap: &TransferSnapshot,
        cx: &mut Context<Self>,
    ) -> Stateful<Div> {
        let p = theme::current(cx);
        let id = session.id;
        let is_active = snap.phase.is_active();
        let cap_text = match snap.proto {
            TransferProto::Trzsz if snap.in_tmux => i18n::tr("穿透跳板机 / tmux", "Jump / tmux"),
            TransferProto::Trzsz => i18n::tr("zlib + MD5 校验", "zlib + MD5"),
            TransferProto::Zmodem => i18n::tr("CRC-32 校验", "CRC-32"),
        };
        let count_suffix = if snap.file_total > 0 {
            format!(" ({} / {})", snap.file_index.max(1), snap.file_total)
        } else {
            String::new()
        };
        let route_text = match (i18n::live(), snap.dir) {
            (Lang::ZhCn, TransferDir::Download) => format!("下载至 {}{count_suffix}", snap.target_label),
            (Lang::En, TransferDir::Download) => format!("To {}{count_suffix}", snap.target_label),
            (Lang::ZhCn, TransferDir::Upload) => format!("上传至{}{count_suffix}", snap.target_label),
            (Lang::En, TransferDir::Upload) => format!("Upload to {}{count_suffix}", snap.target_label),
        };
        let pct = (snap.percent() * 100.0).round().clamp(0.0, 100.0) as u32;
        let metric = if snap.phase == TransferPhase::WaitingPicker {
            i18n::tr("等待选择文件 / 也可直接拖入终端", "Select file(s) or drop into terminal").into()
        } else if snap.file_size > 0 {
            let eta = term_transfer::format_eta(snap.eta_secs);
            let spd = term_transfer::format_speed(snap.speed_bps);
            let mut parts = format!(
                "{pct}% · {} / {}",
                term_transfer::format_bytes(snap.file_done),
                term_transfer::format_bytes(snap.file_size)
            );
            if is_active && snap.speed_bps > 0 {
                parts.push_str(&format!(" · {spd}"));
            }
            if is_active && !eta.is_empty() {
                parts.push_str(&format!(" · {eta}"));
            }
            parts
        } else {
            String::new()
        };
        let bar_color = match &snap.phase {
            TransferPhase::Done { .. } => p.ok,
            TransferPhase::Failed(_) => p.danger,
            TransferPhase::Cancelled => p.warn,
            _ => p.primary,
        };
        let banner = match &snap.phase {
            TransferPhase::Failed(err) => Some((p.danger_soft, p.danger_text, "triangle-alert", err.clone())),
            TransferPhase::Cancelled => Some((
                p.warn_soft,
                p.warn_text,
                "triangle-alert",
                i18n::tr("已发送取消序列并恢复 Shell", "Cancelled cleanly; shell restored").into(),
            )),
            TransferPhase::Done { summary } => Some((
                p.ok_soft,
                p.ok_text,
                "circle-check",
                snap.last_verified.clone().unwrap_or_else(|| summary.clone()),
            )),
            _ => snap
                .last_verified
                .as_ref()
                .map(|v| (p.ok_soft, p.ok_text, "circle-check", v.clone())),
        };
        let name_shown = if snap.current_name.is_empty() {
            match snap.dir {
                TransferDir::Download => i18n::tr("准备接收远端文件…", "Preparing download…").into(),
                TransferDir::Upload => i18n::tr("准备发送本地文件…", "Preparing upload…").into(),
            }
        } else {
            snap.current_name.clone()
        };
        let dest_for_btn = snap.dest_dir.clone();
        let shared_cancel = session.view.read(cx).shared_handle().clone();

        col()
            .id(("term-transfer-card", id))
            .absolute()
            .left(px(16.))
            .bottom(px(14.))
            .w(px(624.))
            .max_w(px(680.))
            .p(px(13.))
            .gap(px(9.))
            .rounded(px(12.))
            .bg(rgb(p.pop))
            .border_1()
            .border_color(rgb(p.pop_line))
            .shadow(shadow(p.shadow_dialog, 6., 22.))
            .child(
                row()
                    .w_full()
                    .gap(px(7.))
                    .child(
                        row()
                            .flex_none()
                            .h(px(20.))
                            .px(px(7.))
                            .rounded(px(5.))
                            .bg(rgb(p.primary_b))
                            .child(
                                text(snap.proto.badge(), 10.5, ON_PRIMARY)
                                    .font_weight(FontWeight::BOLD),
                            ),
                    )
                    .child(
                        row()
                            .flex_none()
                            .h(px(20.))
                            .px(px(7.))
                            .rounded(px(5.))
                            .bg(rgb(p.active))
                            .child(text(cap_text, 10.5, p.primary)),
                    )
                    .child(text(route_text, 12., p.text_2).flex_1().min_w_0().truncate())
                    .when_some(dest_for_btn, |this, dir| {
                        this.child(
                            button(("tt-open-dir", id), i18n::tr("打开目录", "Open Folder"))
                                .small()
                                .icon("folder-open")
                                .on_click(move |_, _, _| {
                                    term_transfer::open_local_folder(&dir);
                                })
                                .build(p),
                        )
                    })
                    .child(if is_active {
                        button(("tt-cancel", id), i18n::tr("取消 (Esc)", "Cancel (Esc)"))
                            .small()
                            .danger()
                            .icon("x")
                            .on_click(cx.listener(move |_, _, _, cx| {
                                shared_cancel.cancel_active_transfer();
                                cx.notify();
                            }))
                            .build(p)
                    } else {
                        button(("tt-close", id), i18n::tr("关闭", "Close"))
                            .small()
                            .on_click(cx.listener(move |this, _, _, cx| {
                                this.dismiss_term_transfer_card(id, cx)
                            }))
                            .build(p)
                    }),
            )
            .child(
                row()
                    .w_full()
                    .gap(px(10.))
                    .child(
                        text(name_shown, 12., p.text)
                            .font_family(MONO)
                            .flex_1()
                            .min_w_0()
                            .truncate(),
                    )
                    .when(!metric.is_empty(), |this| {
                        this.child(text(metric, 11.5, p.text_2).flex_none())
                    }),
            )
            .child(
                div()
                    .w_full()
                    .h(px(6.))
                    .rounded_full()
                    .bg(rgb(p.field))
                    .overflow_hidden()
                    .child(
                        div()
                            .h_full()
                            .rounded_full()
                            .bg(rgb(bar_color))
                            .w(gpui::relative(snap.percent())),
                    ),
            )
            .when_some(banner, |this, (bg, fg, ico, msg)| {
                this.child(
                    row()
                        .w_full()
                        .min_h(px(26.))
                        .px(px(9.))
                        .py(px(4.))
                        .gap(px(6.))
                        .rounded(px(6.))
                        .bg(rgb(bg))
                        .child(icon(ico, 13., fg))
                        .child(text(msg, 11.5, fg).flex_1().min_w_0().truncate()),
                )
            })
    }
}
