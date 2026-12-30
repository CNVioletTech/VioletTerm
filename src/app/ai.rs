//! AI 助手右侧抽屉与模型设置弹窗。
//! - 离线「本地指南」开箱即用，不联网、不上传任何数据；
//! - 支持用户配置任意 OpenAI 兼容接口（API Key 仅存系统钥匙串，不落盘）；
//! - 建议命令只提供「复制」和「填入终端」，绝不自动回车，全屏程序运行中或未连接时自动拦截；
//! - 「附带主机概况」严格默认关闭；开启后仅发送系统类型与用户主动选中的终端片段。

use super::{
    dialogs::{field, problem, title},
    *,
};
use crate::{
    ai::{
        self, ChatRequest, ChatRole, ChatTurn, CloudChatRequest, HostContext, LocalTopic, PRESETS,
        ReplyBlock, StreamEvent,
    },
    copy,
    secret::{self, Slot},
    store::{AiConfig, AiMode, normalize_ai_url},
    sync::{self, SyncError},
    theme::{self, Palette},
};
use zeroize::Zeroizing;
use gpui::{
    AnyElement, ClipboardItem, Div, FontWeight, KeyDownEvent, ScrollHandle, Stateful, point,
};
use gpui_component::{
    Sizable as _, input::Input, spinner::Spinner, switch::Switch, tooltip::Tooltip,
};
use std::time::{Duration, Instant};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum AiSettingsTab {
    Local,
    Custom,
    Cloud,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum AiFeedbackKind {
    Copied,
    Filled,
}

pub(super) struct AiMessage {
    pub role: ChatRole,
    pub header: String,
    pub content: String,
    pub blocks: Vec<ReplyBlock>,
    pub streaming: bool,
    pub offline: bool,
    pub error: Option<String>,
}

struct AiStream {
    _task: Task<()>,
    abort: Option<tokio::task::AbortHandle>,
}

impl Drop for AiStream {
    fn drop(&mut self) {
        if let Some(abort) = self.abort.take() {
            abort.abort();
        }
    }
}

/// 每个会话各自维护一份 AI 抽屉状态，互不串话。
pub(super) struct AiPane {
    pub open: bool,
    /// 默认来自设置（且严格默认关闭），可在当前会话抽屉里随时开关。
    pub include_context: bool,
    pub messages: Vec<AiMessage>,
    pub input: Option<Entity<InputState>>,
    pub scroll: ScrollHandle,
    generation: u64,
    stream: Option<AiStream>,
    feedback: Option<(AiFeedbackKind, String)>,
    _input_sub: Option<Subscription>,
}

impl AiPane {
    pub fn new(default_include_context: bool) -> Self {
        Self {
            open: false,
            include_context: default_include_context,
            messages: Vec::new(),
            input: None,
            scroll: ScrollHandle::new(),
            generation: 0,
            stream: None,
            feedback: None,
            _input_sub: None,
        }
    }

    pub fn is_streaming(&self) -> bool {
        self.stream.is_some()
    }

    fn is_near_bottom(&self) -> bool {
        let max_y = f32::from(self.scroll.max_offset().y).abs();
        if max_y <= 1.0 {
            return true;
        }
        let cur_y = f32::from(self.scroll.offset().y);
        // GPUI ScrollHandle 的 offset.y 为负值（底部接近 -max_y）。
        cur_y <= -(max_y - 48.0)
    }

    fn stop_stream(&mut self) {
        self.generation = self.generation.wrapping_add(1);
        self.stream = None;
        if let Some(last) = self.messages.last_mut()
            && last.streaming
        {
            last.streaming = false;
            last.blocks = ai::parse_reply_blocks(&last.content);
        }
    }
}

pub(super) enum AiTestState {
    Running {
        _task: Task<()>,
        abort: Option<tokio::task::AbortHandle>,
    },
    Passed(Duration),
    Failed(String),
}

impl Drop for AiTestState {
    fn drop(&mut self) {
        if let Self::Running { abort, .. } = self
            && let Some(abort) = abort.take()
        {
            abort.abort();
        }
    }
}

pub(super) struct AiSettingsModal {
    pub tab: AiSettingsTab,
    pub provider: String,
    pub base_url: Entity<InputState>,
    pub model: Entity<InputState>,
    pub api_key: Entity<InputState>,
    pub original_base_url: String,
    pub has_saved_key: bool,
    pub clear_saved_key: bool,
    pub cloud_model: String,
    pub cloud_loading: bool,
    pub cloud_error: Option<SharedString>,
    pub cloud_gen: u64,
    pub cloud_abort: Option<tokio::task::AbortHandle>,
    pub _cloud_task: Option<Task<()>>,
    pub include_context: bool,
    pub error: Option<SharedString>,
    pub test: Option<AiTestState>,
    pub test_gen: u64,
    pub saving: bool,
    pub save_task: Option<Task<()>>,
    _subs: Vec<Subscription>,
}

impl Drop for AiSettingsModal {
    fn drop(&mut self) {
        if let Some(h) = self.cloud_abort.take() {
            h.abort();
        }
    }
}

fn format_tokens(n: u64) -> String {
    if n >= 1000 {
        let s = n.to_string();
        let mut out = String::with_capacity(s.len() + s.len() / 3);
        for (i, ch) in s.chars().enumerate() {
            if i > 0 && (s.len() - i).is_multiple_of(3) {
                out.push(',');
            }
            out.push(ch);
        }
        out
    } else {
        n.to_string()
    }
}

fn format_tokens_compact(n: u64) -> String {
    if n >= 1_000_000 {
        format!("{:.1}M", n as f64 / 1_000_000.0)
    } else if n >= 1_000 {
        format!("{:.1}k", n as f64 / 1_000.0)
    } else {
        n.to_string()
    }
}

fn format_usage_time(ts: i64) -> String {
    if ts <= 0 {
        return i18n::tr("刚刚", "Just now").into();
    }
    if let Ok(t) = jiff::Timestamp::from_second(ts) {
        let zone = jiff::tz::TimeZone::system();
        let local = t.to_zoned_datetime(zone.clone());
        let today = jiff::Timestamp::now().to_zoned_datetime(zone).date();
        if local.date() == today {
            return match i18n::live() {
                Lang::ZhCn => format!("今天 {:02}:{:02}", local.hour(), local.minute()),
                Lang::En => format!("Today {:02}:{:02}", local.hour(), local.minute()),
            };
        }
        return format!(
            "{:02}-{:02} {:02}:{:02}",
            local.month(),
            local.day(),
            local.hour(),
            local.minute()
        );
    }
    i18n::tr("近期", "Recent").into()
}

fn display_ai_model(cfg: &AiConfig) -> String {
    let model = cfg.model.trim();
    let provider = ai::localize_provider_name(&cfg.provider);
    if !provider.is_empty() && !model.is_empty() {
        format!("{provider} · {model}")
    } else if !model.is_empty() {
        model.to_string()
    } else if !provider.is_empty() {
        provider.to_string()
    } else {
        i18n::tr("自定义模型", "Custom Model").to_string()
    }
}

impl AiSettingsModal {
    fn key_still_saved(&self, cx: &App) -> bool {
        let cur_url = normalize_ai_url(&self.base_url.read(cx).value());
        self.has_saved_key
            && !self.clear_saved_key
            && !self.original_base_url.is_empty()
            && cur_url == self.original_base_url
    }

    fn key_placeholder(&self, cx: &App) -> &'static str {
        if self.clear_saved_key {
            i18n::tr(
                "已标记清除（保存后生效）",
                "Marked for removal (applies on save)",
            )
        } else if self.key_still_saved(cx) {
            i18n::tr(
                "已存进系统钥匙串（留空保持不变）",
                "Saved in OS keychain (leave blank to keep)",
            )
        } else {
            i18n::tr(
                "sk-…（本机 Ollama 可留空）",
                "sk-… (optional for local Ollama)",
            )
        }
    }
}

fn tint_colors(p: &Palette, name: &str) -> (u32, u32) {
    match name {
        "green" => p.tint_green,
        "purple" => p.tint_purple,
        "orange" => p.tint_orange,
        _ => p.tint_blue,
    }
}

fn tint_box(p: &Palette, icon_name: &str, size: f32, tint: &str) -> Div {
    let (bg, fg) = tint_colors(p, tint);
    row()
        .flex_none()
        .justify_center()
        .size(px(size))
        .rounded(px((size * 0.27).round()))
        .bg(rgb(bg))
        .child(icon(icon_name, (size * 0.54).round(), fg))
}

impl AppView {
    /// 打开或收起指定会话右侧的 AI 助手抽屉。
    pub(super) fn toggle_ai(&mut self, session_id: usize, window: &mut Window, cx: &mut Context<Self>) {
        let will_open = match self.session(session_id) {
            Some(s) => !s.ai.open,
            None => return,
        };
        if will_open {
            // 窗口较窄时自动收起左栏，避免顶栏按钮和终端区域挤出画面。
            let hide_below = if i18n::is_en() { px(1180.) } else { px(1120.) };
            if self.sidebar && window.viewport_size().width < hide_below {
                self.sidebar = false;
            }
            self.ensure_ai_input(session_id, window, cx);
            if let Some(session) = self.session_mut(session_id) {
                session.ai.open = true;
                if let Some(input) = session.ai.input.clone() {
                    input.update(cx, |state, cx| state.focus(window, cx));
                }
            }
        } else {
            if let Some(session) = self.session_mut(session_id) {
                session.ai.open = false;
            }
            self.show(self.active, window, cx);
        }
        cx.notify();
    }

    fn ensure_ai_input(&mut self, session_id: usize, window: &mut Window, cx: &mut Context<Self>) {
        let needs = self
            .session(session_id)
            .is_some_and(|s| s.ai.input.is_none());
        if !needs {
            return;
        }
        let placeholder = self.ai_input_placeholder();
        let input = cx.new(|cx| InputState::new(window, cx).placeholder(placeholder));
        let sub = cx.subscribe_in(&input, window, move |this, _, event: &InputEvent, window, cx| {
            match event {
                InputEvent::PressEnter { .. } => this.submit_ai_input(session_id, window, cx),
                InputEvent::Change => cx.notify(),
                _ => {}
            }
        });
        if let Some(session) = self.session_mut(session_id) {
            session.ai.input = Some(input);
            session.ai._input_sub = Some(sub);
        }
    }

    pub(super) fn ai_home_label(&self) -> String {
        if self.settings.ai.mode == AiMode::Cloud && self.settings.sync.is_logged_in() {
            if let Some(q) = self
                .sync_session
                .as_ref()
                .and_then(|s| s.ai_quota.as_ref())
                .filter(|q| q.enabled)
            {
                return match i18n::live() {
                    Lang::ZhCn => format!("云端 · 剩 {} 次", q.quota_remaining),
                    Lang::En => format!("Cloud · {} left", q.quota_remaining),
                };
            }
            return i18n::tr("云端 AI", "Cloud AI").to_string();
        }
        if self.settings.ai.mode == AiMode::Custom && self.settings.ai.is_custom_ready() {
            let provider = ai::localize_provider_name(&self.settings.ai.provider);
            if !provider.is_empty() {
                return provider.to_string();
            }
            return self.settings.ai.model.trim().to_string();
        }
        self.settings.ai.home_label()
    }

    pub(super) fn ai_input_placeholder(&self) -> &'static str {
        match self.settings.ai.mode {
            AiMode::Local => i18n::tr(
                "输入关键词查常用命令，如：磁盘、端口、日志…",
                "Search commands (e.g. disk, port, logs)…",
            ),
            AiMode::Custom | AiMode::Cloud => i18n::tr(
                "输入问题或粘贴一段报错信息，回车发送…",
                "Ask a question or paste an error (Enter to send)…",
            ),
        }
    }

    pub(super) fn refresh_ai_placeholders(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let hint = self.ai_input_placeholder();
        for session in &mut self.sessions {
            if let Some(input) = &session.ai.input {
                input.update(cx, |state, cx| state.set_placeholder(hint, window, cx));
            }
        }
    }

    pub(super) fn switch_ai_mode(
        &mut self,
        mode: AiMode,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if mode == AiMode::Custom && !self.settings.ai.is_custom_ready() {
            self.open_ai_settings(Some(AiSettingsTab::Custom), window, cx);
            return;
        }
        if mode == AiMode::Cloud {
            if !self.settings.sync.is_logged_in() {
                self.open_ai_settings(Some(AiSettingsTab::Cloud), window, cx);
                return;
            }
            if let Some(q) = self.sync_session.as_ref().and_then(|s| s.ai_quota.as_ref())
                && !q.enabled
            {
                self.open_ai_settings(Some(AiSettingsTab::Cloud), window, cx);
                return;
            }
        }
        if self.settings.ai.mode == mode {
            return;
        }
        let prev = self.settings.ai.mode;
        self.settings.ai.mode = mode;
        if let Err(err) = self.settings.save(&store::data_dir()) {
            self.settings.ai.mode = prev;
            self.warn(
                match i18n::live() {
                    Lang::ZhCn => format!("设置没存下来：{err}"),
                    Lang::En => format!("Failed to save settings: {err}"),
                },
                window,
                cx,
            );
            return;
        }
        self.refresh_ai_placeholders(window, cx);
        cx.notify();
    }

    pub(super) fn toggle_ai_context(&mut self, session_id: usize, on: bool, cx: &mut Context<Self>) {
        if let Some(session) = self.session_mut(session_id) {
            session.ai.include_context = on;
            cx.notify();
        }
    }

    pub(super) fn clear_ai_chat(&mut self, session_id: usize, cx: &mut Context<Self>) {
        if let Some(session) = self.session_mut(session_id) {
            session.ai.stop_stream();
            session.ai.messages.clear();
            session.ai.feedback = None;
            cx.notify();
        }
    }

    pub(super) fn stop_ai_stream(&mut self, session_id: usize, cx: &mut Context<Self>) {
        if let Some(session) = self.session_mut(session_id) {
            session.ai.stop_stream();
            cx.notify();
        }
    }

    pub(super) fn stop_cloud_ai_streams(&mut self) {
        for session in &mut self.sessions {
            session.ai.stop_stream();
        }
    }

    /// 点击快捷卡片或回车发送。
    pub(super) fn submit_ai_input(
        &mut self,
        session_id: usize,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(input) = self.session(session_id).and_then(|s| s.ai.input.clone()) else {
            return;
        };
        let prompt = input.read(cx).value().trim().to_string();
        if prompt.is_empty() {
            return;
        }
        if self.session(session_id).is_some_and(|s| s.ai.is_streaming()) {
            return;
        }
        input.update(cx, |state, cx| state.set_value("", window, cx));
        self.send_ai_prompt(session_id, prompt, None, window, cx);
    }

    pub(super) fn ask_ai_topic(
        &mut self,
        session_id: usize,
        topic_id: &'static str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(topic) = ai::topic_by_id(topic_id) else {
            return;
        };
        self.send_ai_prompt(session_id, topic.title().to_string(), Some(topic), window, cx);
    }

    pub(super) fn send_ai_prompt(
        &mut self,
        session_id: usize,
        prompt: String,
        direct_topic: Option<&'static LocalTopic>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let prompt = prompt.trim().to_string();
        if prompt.is_empty() {
            return;
        }
        let Some(session) = self.session(session_id) else {
            return;
        };
        if session.ai.is_streaming() {
            return;
        }
        let mode = self.settings.ai.mode;
        let use_cloud = mode == AiMode::Cloud && self.settings.sync.is_logged_in();
        let use_custom = mode == AiMode::Custom && self.settings.ai.is_custom_ready();
        if !use_cloud && !use_custom {
            let reply = match direct_topic {
                Some(topic) => ai::format_topic_reply(topic),
                None => ai::search_local_guide(&prompt),
            };
            if let Some(session) = self.session_mut(session_id) {
                session.ai.feedback = None;
                session.ai.messages.push(AiMessage {
                    role: ChatRole::User,
                    header: String::new(),
                    content: prompt,
                    blocks: Vec::new(),
                    streaming: false,
                    offline: true,
                    error: None,
                });
                session.ai.messages.push(AiMessage {
                    role: ChatRole::Assistant,
                    header: match i18n::live() {
                        Lang::ZhCn => format!("{} · 离线结果", reply.subtitle),
                        Lang::En => format!("{} · Offline", reply.subtitle),
                    },
                    content: String::new(),
                    blocks: reply.blocks,
                    streaming: false,
                    offline: true,
                    error: None,
                });
                session.ai.scroll.scroll_to_bottom();
            }
            cx.notify();
            return;
        }

        // 在线模型（自定义或云端额度）：仅当用户明确打开「附带主机概况」时才收集极简环境类型 + 主动选中的终端片段。
        let include_ctx = session.ai.include_context;
        let host_context = if include_ctx {
            let env_label = match &session.kind {
                SessionKind::Local { shell } => {
                    let os = if cfg!(target_os = "macos") {
                        "macOS"
                    } else if cfg!(target_os = "linux") {
                        "Linux"
                    } else if cfg!(windows) {
                        "Windows"
                    } else {
                        "Desktop"
                    };
                    if shell.is_empty() {
                        match i18n::live() {
                            Lang::ZhCn => format!("本机终端（{os}）"),
                            Lang::En => format!("Local Terminal ({os})"),
                        }
                    } else {
                        match i18n::live() {
                            Lang::ZhCn => format!("本机终端（{os} · {shell}）"),
                            Lang::En => format!("Local Terminal ({os} · {shell})"),
                        }
                    }
                }
                SessionKind::Ssh(host) if host.protocol == Protocol::Sftp => {
                    i18n::tr("SFTP 文件会话（无终端）", "SFTP session (no terminal)").to_string()
                }
                SessionKind::Ssh(host) if host.protocol == Protocol::Telnet => i18n::tr(
                    "Telnet 终端会话（网络设备 / 远程终端）",
                    "Telnet session (network device / remote terminal)",
                )
                .to_string(),
                SessionKind::Ssh(host) if host.protocol == Protocol::Serial => i18n::tr(
                    "串口 Console 会话（交换机 / 嵌入式设备）",
                    "Serial Console session (switch / embedded device)",
                )
                .to_string(),
                SessionKind::Ssh(_) => i18n::tr(
                    "SSH 远程服务器（Linux / Unix 终端）",
                    "SSH remote server (Linux / Unix terminal)",
                )
                .to_string(),
            };
            let selected_terminal = if !session.is_sftp() {
                session.view.read(cx).selected_text()
            } else {
                None
            };
            Some(HostContext {
                env_label,
                selected_terminal,
            })
        } else {
            None
        };

        let ctx_note = match &host_context {
            None => i18n::tr("仅发送了提问文本", "Prompt only"),
            Some(ctx) if ctx.selected_terminal.is_some() => {
                i18n::tr("已附带系统类型与选中片段", "With OS type & selection")
            }
            Some(_) => i18n::tr("已附带系统类型", "With OS type"),
        };

        let ai_cfg = self.settings.ai.clone();
        let cloud_model_label = if use_cloud {
            self.sync_session
                .as_ref()
                .and_then(|s| s.ai_quota.as_ref())
                .map(|q| q.active_model(&ai_cfg.cloud_model))
                .unwrap_or_else(|| {
                    let m = ai_cfg.cloud_model.trim();
                    if m.is_empty() {
                        i18n::tr("默认模型", "Default model").into()
                    } else {
                        m.to_string()
                    }
                })
        } else {
            String::new()
        };
        let header = if use_cloud {
            match i18n::live() {
                Lang::ZhCn => format!("云端 AI · {cloud_model_label} · {ctx_note}"),
                Lang::En => format!("Cloud AI · {cloud_model_label} · {ctx_note}"),
            }
        } else {
            format!("{} · {ctx_note}", ai_cfg.model)
        };

        let (history, generation) = {
            let Some(session) = self.session_mut(session_id) else {
                return;
            };
            session.ai.feedback = None;

            // 只把已成功配对的历史 (User, Assistant) 发给模型，跳过报错中断的残缺轮次。
            let mut history: Vec<ChatTurn> = Vec::new();
            let mut pending_user: Option<String> = None;
            for msg in &session.ai.messages {
                if msg.offline {
                    continue;
                }
                match msg.role {
                    ChatRole::User => {
                        let t = msg.content.trim();
                        if !t.is_empty() {
                            pending_user = Some(t.to_string());
                        }
                    }
                    ChatRole::Assistant => {
                        if msg.error.is_none()
                            && !msg.content.trim().is_empty()
                            && let Some(u) = pending_user.take()
                        {
                            history.push(ChatTurn {
                                role: ChatRole::User,
                                content: u,
                            });
                            history.push(ChatTurn {
                                role: ChatRole::Assistant,
                                content: msg.content.clone(),
                            });
                        } else {
                            pending_user = None;
                        }
                    }
                }
            }
            history.push(ChatTurn {
                role: ChatRole::User,
                content: prompt.clone(),
            });

            session.ai.messages.push(AiMessage {
                role: ChatRole::User,
                header: String::new(),
                content: prompt,
                blocks: Vec::new(),
                streaming: false,
                offline: false,
                error: None,
            });
            session.ai.messages.push(AiMessage {
                role: ChatRole::Assistant,
                header,
                content: String::new(),
                blocks: Vec::new(),
                streaming: true,
                offline: false,
                error: None,
            });
            session.ai.generation = session.ai.generation.wrapping_add(1);
            session.ai.scroll.scroll_to_bottom();
            (history, session.ai.generation)
        };

        let sync_gen = self.sync_session_gen;
        let sync_url = self.settings.sync.server_url.clone();
        let sync_email = self.settings.sync.email.clone();
        let sync_url_ui = sync_url.clone();
        let sync_email_ui = sync_email.clone();
        let cached_sync_token = if use_cloud {
            self.sync_session
                .as_ref()
                .filter(|s| s.server_url == sync_url && s.email == sync_email)
                .map(|s| Zeroizing::new((*s.token).clone()))
        } else {
            None
        };
        let resolved_tok_slot: std::sync::Arc<std::sync::Mutex<Option<Zeroizing<String>>>> =
            std::sync::Arc::new(std::sync::Mutex::new(cached_sync_token.clone()));
        let resolved_tok_bg = resolved_tok_slot.clone();
        let requested_cloud_model = self
            .sync_session
            .as_ref()
            .and_then(|s| s.ai_quota.as_ref())
            .map(|q| q.active_model(&ai_cfg.cloud_model))
            .unwrap_or_else(|| ai_cfg.cloud_model.trim().to_string());

        let (tx, mut rx) = ui_mpsc::unbounded::<StreamEvent>();
        let join = crate::ssh::runtime().spawn(async move {
            if use_cloud {
                let token = match cached_sync_token {
                    Some(t) => t,
                    None => {
                        let slot = Slot::of_sync_token(&sync_url, &sync_email);
                        match secret::enqueue(move || slot.read()).await {
                            Ok(Ok(Some(t))) if !t.is_empty() => {
                                let z = Zeroizing::new(t);
                                if let Ok(mut g) = resolved_tok_bg.lock() {
                                    *g = Some(Zeroizing::new((*z).clone()));
                                }
                                z
                            }
                            _ => {
                                let _ = tx.unbounded_send(StreamEvent::Unauthorized(
                                    i18n::tr(
                                        "登录已失效，请前往「个人中心」重新登录。",
                                        "Session expired. Please sign in again in Account.",
                                    )
                                    .into(),
                                ));
                                return;
                            }
                        }
                    }
                };
                let req = CloudChatRequest {
                    server_url: sync_url,
                    token,
                    model: requested_cloud_model,
                    history,
                    context: host_context,
                };
                ai::stream_cloud_chat(req, |ev| tx.unbounded_send(ev).is_ok()).await;
                return;
            }

            let api_key = if ai_cfg.has_api_key {
                let slot = Slot::of_ai(&ai_cfg.base_url);
                match secret::enqueue(move || slot.read()).await {
                    Ok(Ok(Some(secret))) if !secret.trim().is_empty() => Some(secret),
                    Ok(Ok(_)) => {
                        let _ = tx.unbounded_send(StreamEvent::Error(
                            i18n::tr(
                                "钥匙串里找不到这个接口的 API Key，请打开模型设置重新填写。",
                                "API key for this endpoint was not found in the OS keychain. Re-enter it in Model Settings.",
                            )
                            .into(),
                        ));
                        return;
                    }
                    Ok(Err(err)) => {
                        let _ = tx.unbounded_send(StreamEvent::Error(match i18n::live() {
                            Lang::ZhCn => format!("没能从系统钥匙串读出 API Key：{err}"),
                            Lang::En => format!("Failed to read API key from OS keychain: {err}"),
                        }));
                        return;
                    }
                    Err(_) => {
                        let _ = tx.unbounded_send(StreamEvent::Error(
                            i18n::tr("读取系统钥匙串失败。", "Failed to access OS keychain.").into(),
                        ));
                        return;
                    }
                }
            } else {
                None
            };

            let req = ChatRequest {
                base_url: ai_cfg.base_url,
                model: ai_cfg.model,
                api_key,
                history,
                context: host_context,
            };
            ai::stream_chat(req, |ev| tx.unbounded_send(ev).is_ok()).await;
        });
        let abort = join.abort_handle();

        // 批量合并增量并节流重排（32ms），防止单字节高频 SSE 把主线程拖成 O(N²)。
        let task = cx.spawn_in(window, async move |this, cx| {
            let mut last_paint = Instant::now() - Duration::from_millis(40);
            while let Some(first) = rx.next().await {
                let mut delta_buf = String::new();
                let mut quota_ev: Option<ai::CloudQuotaUpdate> = None;
                let mut terminal: Option<StreamEvent> = None;

                match first {
                    StreamEvent::Delta(d) => delta_buf.push_str(&d),
                    StreamEvent::Quota(q) => quota_ev = Some(q),
                    other => terminal = Some(other),
                }
                while terminal.is_none() {
                    match rx.try_recv() {
                        Ok(StreamEvent::Delta(d)) => delta_buf.push_str(&d),
                        Ok(StreamEvent::Quota(q)) => quota_ev = Some(q),
                        Ok(other) => terminal = Some(other),
                        Err(_) => break,
                    }
                }

                let is_final = terminal.is_some();
                if !is_final && quota_ev.is_none() {
                    let elapsed = last_paint.elapsed();
                    if elapsed < Duration::from_millis(32) {
                        cx.background_executor()
                            .timer(Duration::from_millis(32) - elapsed)
                            .await;
                        while terminal.is_none() {
                            match rx.try_recv() {
                                Ok(StreamEvent::Delta(d)) => delta_buf.push_str(&d),
                                Ok(StreamEvent::Quota(q)) => quota_ev = Some(q),
                                Ok(other) => terminal = Some(other),
                                Err(_) => break,
                            }
                        }
                    }
                }

                let keep_going = this
                    .update_in(cx, |this, window, cx| {
                        let valid_stream = this
                            .session(session_id)
                            .is_some_and(|s| s.ai.generation == generation);
                        if !valid_stream {
                            return false;
                        }
                        if let Some(q) = quota_ev.take() {
                            let hydrated_tok = resolved_tok_slot
                                .lock()
                                .ok()
                                .and_then(|g| g.as_ref().map(|t| Zeroizing::new((**t).clone())));
                            this.apply_cloud_quota_update(
                                sync_gen,
                                &sync_url_ui,
                                &sync_email_ui,
                                hydrated_tok,
                                &q,
                            );
                            if let Some(session) = this.session_mut(session_id)
                                && let Some(last) = session.ai.messages.last_mut()
                            {
                                let shown_model = if q.model.is_empty() {
                                    i18n::tr("云端模型", "Cloud model").to_string()
                                } else {
                                    q.model
                                };
                                last.header = match i18n::live() {
                                    Lang::ZhCn => format!(
                                        "云端 AI · {shown_model} · 本次消耗 {} tokens",
                                        format_tokens(q.request_tokens)
                                    ),
                                    Lang::En => format!(
                                        "Cloud AI · {shown_model} · {} tokens used",
                                        format_tokens(q.request_tokens)
                                    ),
                                };
                            }
                        }
                        let Some(session) = this.session_mut(session_id) else {
                            return false;
                        };
                        let stick_bottom = session.ai.is_near_bottom();
                        if !delta_buf.is_empty()
                            && let Some(last) = session.ai.messages.last_mut()
                            && last.streaming
                        {
                            last.content.push_str(&delta_buf);
                            last.blocks = ai::parse_reply_blocks(&last.content);
                        }
                        let mut alive = true;
                        let mut unauth_msg: Option<String> = None;
                        if let Some(ev) = terminal {
                            match ev {
                                StreamEvent::Done { truncated } => {
                                    if let Some(last) = session.ai.messages.last_mut() {
                                        last.streaming = false;
                                        if truncated {
                                            last.content.push_str(i18n::tr(
                                                "\n\n（回复较长，已截断显示）",
                                                "\n\n(Response was long and has been truncated)",
                                            ));
                                        }
                                        last.blocks = ai::parse_reply_blocks(&last.content);
                                    }
                                    session.ai.stream = None;
                                    alive = false;
                                }
                                StreamEvent::QuotaExceeded { message, quota } => {
                                    if let Some(last) = session.ai.messages.last_mut() {
                                        last.streaming = false;
                                        last.blocks = ai::parse_reply_blocks(&last.content);
                                        last.error = Some(message);
                                    }
                                    session.ai.stream = None;
                                    if let Some(q) = quota {
                                        let hydrated_tok = resolved_tok_slot
                                            .lock()
                                            .ok()
                                            .and_then(|g| g.as_ref().map(|t| Zeroizing::new((**t).clone())));
                                        this.apply_cloud_quota_update(
                                            sync_gen,
                                            &sync_url_ui,
                                            &sync_email_ui,
                                            hydrated_tok,
                                            &q,
                                        );
                                    }
                                    alive = false;
                                }
                                StreamEvent::Unauthorized(msg) => {
                                    if let Some(last) = session.ai.messages.last_mut() {
                                        last.streaming = false;
                                        last.blocks = ai::parse_reply_blocks(&last.content);
                                        last.error = Some(msg.clone());
                                    }
                                    session.ai.stream = None;
                                    unauth_msg = Some(msg);
                                    alive = false;
                                }
                                StreamEvent::Error(err) => {
                                    if let Some(last) = session.ai.messages.last_mut() {
                                        last.streaming = false;
                                        last.blocks = ai::parse_reply_blocks(&last.content);
                                        last.error = Some(err);
                                    }
                                    session.ai.stream = None;
                                    alive = false;
                                }
                                StreamEvent::Delta(_) | StreamEvent::Quota(_) => {}
                            }
                        }
                        if let Some(msg) = unauth_msg
                            && this.sync_session_gen == sync_gen
                            && this.settings.sync.server_url == sync_url_ui
                            && this.settings.sync.email == sync_email_ui
                        {
                            this.handle_sync_unauthorized(&msg, window, cx);
                        }
                        if stick_bottom {
                            if let Some(session) = this.session_mut(session_id) {
                                session.ai.scroll.scroll_to_bottom();
                            }
                        }
                        cx.notify();
                        alive
                    })
                    .unwrap_or(false);
                last_paint = Instant::now();
                if !keep_going {
                    break;
                }
            }
            let _ = this.update(cx, |this, cx| {
                if let Some(session) = this.session_mut(session_id)
                    && session.ai.generation == generation
                    && session.ai.stream.is_some()
                {
                    session.ai.stream = None;
                    if let Some(last) = session.ai.messages.last_mut()
                        && last.streaming
                    {
                        last.streaming = false;
                        last.blocks = ai::parse_reply_blocks(&last.content);
                    }
                    cx.notify();
                }
            });
        });

        if let Some(session) = self.session_mut(session_id) {
            session.ai.stream = Some(AiStream {
                _task: task,
                abort: Some(abort),
            });
        }
        cx.notify();
    }

    /// 把 AI 建议的单行命令填进当前会话终端：绝不自动运行，全屏程序运行中或会话未连接时拦截。
    pub(super) fn fill_ai_command(
        &mut self,
        session_id: usize,
        raw_cmd: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let cmd = ai::sanitize_terminal_line(raw_cmd);
        if cmd.is_empty() {
            return;
        }
        let Some(session) = self.session(session_id) else {
            return;
        };
        if session.is_sftp() {
            self.warn(copy::get().ai_sftp_no_fill, window, cx);
            return;
        }
        if !matches!(session.status, Status::Connected) {
            self.warn(
                i18n::tr(
                    "会话还没连上或已断开，没法填入命令，请先复制或重连",
                    "Session is not connected. Copy the command or reconnect first.",
                ),
                window,
                cx,
            );
            return;
        }
        let view = session.view.clone();
        if session.tab != Tab::Terminal {
            self.switch(session_id, Tab::Terminal, window, cx);
        }
        let filled = view.update(cx, |view, cx| view.fill_shortcut(&cmd, cx));
        window.focus(&view.focus_handle(cx), cx);
        if !filled {
            self.warn(copy::get().shortcut_busy, window, cx);
            return;
        }
        if let Some(session) = self.session_mut(session_id) {
            session.ai.feedback = Some((AiFeedbackKind::Filled, raw_cmd.to_string()));
        }
        cx.notify();
    }

    pub(super) fn copy_ai_text(
        &mut self,
        session_id: usize,
        text_to_copy: String,
        cx: &mut Context<Self>,
    ) {
        cx.write_to_clipboard(ClipboardItem::new_string(text_to_copy.clone()));
        if let Some(session) = self.session_mut(session_id) {
            session.ai.feedback = Some((AiFeedbackKind::Copied, text_to_copy));
        }
        cx.notify();
    }

    // ────────────────────────── 模型设置弹窗 ──────────────────────────

    fn sync_ai_key_placeholder(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(Dialog::AiSettings(modal)) = &self.dialog else {
            return;
        };
        let hint = modal.key_placeholder(cx);
        modal
            .api_key
            .update(cx, |s, cx| s.set_placeholder(hint, window, cx));
    }

    pub(super) fn open_ai_settings(
        &mut self,
        tab: Option<AiSettingsTab>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.has_modal() {
            return;
        }
        self.menu = None;
        self.unlocking = None;

        let cur = self.settings.ai.clone();
        let initial_tab = tab.unwrap_or(match cur.mode {
            AiMode::Local => AiSettingsTab::Local,
            AiMode::Custom => AiSettingsTab::Custom,
            AiMode::Cloud => AiSettingsTab::Cloud,
        });
        let base_url = Self::input(
            "https://api.deepseek.com/v1",
            &cur.base_url,
            false,
            window,
            cx,
        );
        let model = Self::input("deepseek-chat", &cur.model, false, window, cx);
        let key_hint = if cur.has_api_key && !cur.base_url.is_empty() {
            i18n::tr(
                "已存进系统钥匙串（留空保持不变）",
                "Saved in OS keychain (leave blank to keep)",
            )
        } else {
            i18n::tr(
                "sk-…（本机 Ollama 可留空）",
                "sk-… (optional for local Ollama)",
            )
        };
        let api_key = Self::input(key_hint, "", true, window, cx);

        let mut subs = Vec::new();
        for (idx, input) in [&base_url, &model, &api_key].into_iter().enumerate() {
            let is_url = idx == 0;
            let is_key = idx == 2;
            subs.push(cx.subscribe_in(input, window, move |this, _, event: &InputEvent, window, cx| {
                match event {
                    InputEvent::PressEnter { .. } => this.save_ai_settings(window, cx),
                    InputEvent::Change => {
                        let key_non_empty = match &this.dialog {
                            Some(Dialog::AiSettings(m)) if is_key => {
                                !m.api_key.read(cx).value().is_empty()
                            }
                            _ => false,
                        };
                        if let Some(Dialog::AiSettings(modal)) = &mut this.dialog {
                            if modal.saving {
                                return;
                            }
                            modal.error = None;
                            modal.test = None;
                            modal.test_gen = modal.test_gen.wrapping_add(1);
                            // 仅当用户真正输入了新密钥时才取消“清除已存密钥”标记。
                            if is_key && key_non_empty {
                                modal.clear_saved_key = false;
                            }
                        }
                        if is_url || (is_key && key_non_empty) {
                            this.sync_ai_key_placeholder(window, cx);
                        }
                        cx.notify();
                    }
                    _ => {}
                }
            }));
        }

        if initial_tab == AiSettingsTab::Custom {
            base_url.update(cx, |state, cx| state.focus(window, cx));
        } else {
            window.focus(&self.dialog_focus, cx);
        }

        let initial_cloud_model = self
            .sync_session
            .as_ref()
            .and_then(|s| s.ai_quota.as_ref())
            .map(|q| q.active_model(&cur.cloud_model))
            .unwrap_or_else(|| cur.cloud_model.clone());

        self.dialog = Some(Dialog::AiSettings(AiSettingsModal {
            tab: initial_tab,
            provider: cur.provider,
            base_url,
            model,
            api_key,
            original_base_url: normalize_ai_url(&cur.base_url),
            has_saved_key: cur.has_api_key,
            clear_saved_key: false,
            cloud_model: initial_cloud_model,
            cloud_loading: false,
            cloud_error: None,
            cloud_gen: 0,
            cloud_abort: None,
            _cloud_task: None,
            include_context: cur.include_context,
            error: None,
            test: None,
            test_gen: 0,
            saving: false,
            save_task: None,
            _subs: subs,
        }));
        if initial_tab == AiSettingsTab::Cloud && self.settings.sync.is_logged_in() {
            self.refresh_cloud_ai_quota(window, cx);
        }
        cx.notify();
    }

    pub(super) fn pick_ai_settings_tab(
        &mut self,
        tab: AiSettingsTab,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(Dialog::AiSettings(modal)) = &mut self.dialog else {
            return;
        };
        if modal.saving {
            return;
        }
        modal.tab = tab;
        modal.error = None;
        modal.test = None;
        modal.test_gen = modal.test_gen.wrapping_add(1);
        if tab == AiSettingsTab::Custom {
            modal.base_url.update(cx, |s, cx| s.focus(window, cx));
        } else {
            window.focus(&self.dialog_focus, cx);
        }
        if tab == AiSettingsTab::Cloud && self.settings.sync.is_logged_in() {
            self.refresh_cloud_ai_quota(window, cx);
            return;
        }
        cx.notify();
    }

    pub(super) fn refresh_cloud_ai_quota(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if !self.settings.sync.is_logged_in() {
            return;
        }
        let sync_gen = self.sync_session_gen;
        let url = self.settings.sync.server_url.clone();
        let email = self.settings.sync.email.clone();
        let cached_token = self
            .sync_session
            .as_ref()
            .filter(|s| s.server_url == url && s.email == email)
            .map(|s| Zeroizing::new((*s.token).clone()));

        let gen_id = match &mut self.dialog {
            Some(Dialog::AiSettings(modal)) => {
                if let Some(h) = modal.cloud_abort.take() {
                    h.abort();
                }
                modal.cloud_gen = modal.cloud_gen.wrapping_add(1);
                modal.cloud_loading = true;
                modal.cloud_error = None;
                modal.cloud_gen
            }
            _ => return,
        };

        let task = cx.spawn_in(window, async move |this, cx| {
            let token = match cached_token {
                Some(t) => t,
                None => {
                    let slot = Slot::of_sync_token(&url, &email);
                    match secret::enqueue(move || slot.read()).await {
                        Ok(Ok(Some(t))) if !t.is_empty() => Zeroizing::new(t),
                        _ => {
                            let _ = this.update_in(cx, |this, window, cx| {
                                let msg = i18n::tr(
                                    "未找到登录令牌，请前往个人中心重新登录",
                                    "Sign-in token not found. Please sign in again in Account.",
                                );
                                if this.sync_session_gen == sync_gen
                                    && this.settings.sync.server_url == url
                                    && this.settings.sync.email == email
                                {
                                    this.handle_sync_unauthorized(msg, window, cx);
                                }
                                if let Some(Dialog::AiSettings(modal)) = &mut this.dialog
                                    && modal.cloud_gen == gen_id
                                {
                                    modal.cloud_loading = false;
                                    modal.cloud_error = Some(msg.into());
                                    cx.notify();
                                }
                            });
                            return;
                        }
                    }
                }
            };
            let still_valid = this
                .update(cx, |this, _| {
                    this.sync_session_gen == sync_gen
                        && matches!(&this.dialog, Some(Dialog::AiSettings(m)) if m.cloud_gen == gen_id)
                })
                .unwrap_or(false);
            if !still_valid {
                return;
            }
            let url_bg = url.clone();
            let tok_bg = Zeroizing::new((*token).clone());
            let (abort, rx) = sync::spawn_op(async move { sync::ai_quota(&url_bg, &tok_bg).await });
            let attached = this
                .update(cx, |this, _| {
                    if this.sync_session_gen == sync_gen
                        && let Some(Dialog::AiSettings(modal)) = &mut this.dialog
                        && modal.cloud_gen == gen_id
                    {
                        modal.cloud_abort = Some(abort);
                        return true;
                    }
                    abort.abort();
                    false
                })
                .unwrap_or(false);
            if !attached {
                return;
            }
            let Ok(res) = rx.await else {
                return;
            };
            let _ = this.update_in(cx, |this, window, cx| {
                if this.sync_session_gen != sync_gen
                    || this.settings.sync.server_url != url
                    || this.settings.sync.email != email
                {
                    return;
                }
                match res {
                    Ok(quota) => {
                        let picked = quota.active_model(
                            match &this.dialog {
                                Some(Dialog::AiSettings(m)) => &m.cloud_model,
                                _ => &this.settings.ai.cloud_model,
                            },
                        );
                        this.apply_cloud_ai_quota(sync_gen, &url, &email, token, quota);
                        if let Some(Dialog::AiSettings(modal)) = &mut this.dialog
                            && modal.cloud_gen == gen_id
                        {
                            modal.cloud_loading = false;
                            modal.cloud_abort = None;
                            modal.cloud_error = None;
                            modal.cloud_model = picked;
                        }
                    }
                    Err(SyncError::Unauthorized(msg)) => {
                        this.handle_sync_unauthorized(&msg, window, cx);
                        if let Some(Dialog::AiSettings(modal)) = &mut this.dialog
                            && modal.cloud_gen == gen_id
                        {
                            modal.cloud_loading = false;
                            modal.cloud_abort = None;
                            modal.cloud_error = Some(msg.into());
                        }
                    }
                    Err(SyncError::Message(msg)) => {
                        if let Some(Dialog::AiSettings(modal)) = &mut this.dialog
                            && modal.cloud_gen == gen_id
                        {
                            modal.cloud_loading = false;
                            modal.cloud_abort = None;
                            modal.cloud_error = Some(msg.into());
                        }
                    }
                }
                cx.notify();
            });
        });

        if let Some(Dialog::AiSettings(modal)) = &mut self.dialog {
            modal._cloud_task = Some(task);
        }
        cx.notify();
    }

    pub(super) fn select_cloud_model(&mut self, model: String, cx: &mut Context<Self>) {
        if let Some(Dialog::AiSettings(modal)) = &mut self.dialog
            && !modal.saving
        {
            modal.cloud_model = model;
            modal.error = None;
            cx.notify();
        }
    }

    pub(super) fn apply_ai_preset(
        &mut self,
        index: usize,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(preset) = PRESETS.get(index) else {
            return;
        };
        let Some(Dialog::AiSettings(modal)) = &mut self.dialog else {
            return;
        };
        if modal.saving {
            return;
        }
        modal.provider = preset.display_name().to_string();
        modal.clear_saved_key = false;
        modal.base_url.update(cx, |s, cx| s.set_value(preset.base_url, window, cx));
        modal.model.update(cx, |s, cx| s.set_value(preset.model, window, cx));
        modal.api_key.update(cx, |s, cx| s.set_value("", window, cx));
        modal.error = None;
        modal.test = None;
        modal.test_gen = modal.test_gen.wrapping_add(1);
        if preset.requires_key {
            modal.api_key.update(cx, |s, cx| s.focus(window, cx));
        }
        self.sync_ai_key_placeholder(window, cx);
        cx.notify();
    }

    pub(super) fn clear_ai_saved_key(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(Dialog::AiSettings(modal)) = &mut self.dialog else {
            return;
        };
        if modal.saving {
            return;
        }
        modal.clear_saved_key = true;
        modal.api_key.update(cx, |s, cx| s.set_value("", window, cx));
        modal.test = None;
        modal.test_gen = modal.test_gen.wrapping_add(1);
        modal.error = None;
        self.sync_ai_key_placeholder(window, cx);
        cx.notify();
    }

    /// 挂在 SshDialog 焦点容器上的 Tab 拦截：避免焦点在任意标签页逃逸到弹窗后面的页面。
    pub(super) fn dialog_tab_trap(
        &mut self,
        event: &KeyDownEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if event.keystroke.key != "tab" {
            return;
        }
        let fields: Vec<Entity<InputState>> = match &self.dialog {
            Some(Dialog::AiSettings(modal)) => {
                cx.stop_propagation();
                if modal.tab != AiSettingsTab::Custom || modal.saving {
                    return;
                }
                vec![modal.base_url.clone(), modal.model.clone(), modal.api_key.clone()]
            }
            Some(Dialog::Form(form)) => {
                if form.proxy_modal.is_some() {
                    return;
                }
                cx.stop_propagation();
                match form.protocol {
                    Protocol::Ssh | Protocol::Sftp => {
                        let mut v = vec![
                            form.name.clone(),
                            form.addr.clone(),
                            form.port.clone(),
                            form.user.clone(),
                        ];
                        if form.uses_key(cx) {
                            v.push(form.key_file.clone());
                            v.push(form.passphrase.clone());
                        } else {
                            v.push(form.password.clone());
                        }
                        v
                    }
                    Protocol::Telnet => vec![form.name.clone(), form.addr.clone(), form.port.clone()],
                    Protocol::Serial => vec![form.name.clone(), form.serial_device.clone()],
                    Protocol::Rdp => vec![
                        form.name.clone(),
                        form.addr.clone(),
                        form.port.clone(),
                        form.rdp_user.clone(),
                        form.rdp_password.clone(),
                    ],
                }
            }
            Some(Dialog::Shortcut(ask)) => {
                cx.stop_propagation();
                vec![ask.name.clone(), ask.group.clone(), ask.command.clone()]
            }
            Some(Dialog::ShortcutVars(fill)) => {
                cx.stop_propagation();
                fill.inputs.iter().map(|(_, e)| e.clone()).collect()
            }
            Some(Dialog::Account(modal)) => {
                cx.stop_propagation();
                match &modal.view {
                    account::AccountView::Auth(f) => {
                        let mut v = vec![f.server_url.clone(), f.email.clone(), f.password.clone()];
                        if f.is_register {
                            v.push(f.confirm_password.clone());
                            v.push(f.invite_code.clone());
                        }
                        v
                    }
                    account::AccountView::SetPassphrase(f) => {
                        vec![f.passphrase.clone(), f.confirm.clone()]
                    }
                    account::AccountView::Unlock(f) => vec![f.passphrase.clone()],
                    _ => return,
                }
            }
            _ => return,
        };
        if fields.is_empty() {
            return;
        }
        let pos = fields
            .iter()
            .position(|f| f.focus_handle(cx).is_focused(window));
        let next = match (pos, event.keystroke.modifiers.shift) {
            (Some(i), false) => (i + 1) % fields.len(),
            (Some(i), true) => (i + fields.len() - 1) % fields.len(),
            (None, false) => 0,
            (None, true) => fields.len() - 1,
        };
        fields[next].update(cx, |s, cx| s.focus(window, cx));
    }

    pub(super) fn run_ai_test(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(Dialog::AiSettings(modal)) = &mut self.dialog else {
            return;
        };
        if modal.saving || modal.tab != AiSettingsTab::Custom {
            return;
        }
        let raw_url = modal.base_url.read(cx).value().to_string();
        let norm_url = match ai::validate_base_url(&raw_url) {
            Ok(u) => u,
            Err(err) => {
                modal.error = Some(err.into());
                cx.notify();
                return;
            }
        };
        let model_name = match ai::validate_model_name(&modal.model.read(cx).value()) {
            Ok(m) => m,
            Err(err) => {
                modal.error = Some(err.into());
                cx.notify();
                return;
            }
        };
        let typed_key = modal.api_key.read(cx).value().trim().to_string();
        let reuse_saved = typed_key.is_empty() && modal.key_still_saved(cx);
        let saved_url = modal.original_base_url.clone();

        modal.error = None;
        modal.test_gen = modal.test_gen.wrapping_add(1);
        let test_gen = modal.test_gen;

        let (tx, rx) = futures::channel::oneshot::channel::<Result<Duration, String>>();
        let join = crate::ssh::runtime().spawn(async move {
            let api_key = if !typed_key.is_empty() {
                Some(typed_key)
            } else if reuse_saved {
                let slot = Slot::of_ai(&saved_url);
                match tokio::task::spawn_blocking(move || slot.read()).await {
                    Ok(Ok(Some(secret))) if !secret.trim().is_empty() => Some(secret),
                    Ok(Ok(_)) => {
                        let _ = tx.send(Err(i18n::tr(
                            "钥匙串里找不到已保存的 API Key，请重新输入后再测试。",
                            "Saved API key not found in OS keychain. Re-enter it before testing.",
                        )
                        .into()));
                        return;
                    }
                    Ok(Err(err)) => {
                        let _ = tx.send(Err(match i18n::live() {
                            Lang::ZhCn => format!("读不出系统钥匙串里的 API Key：{err}"),
                            Lang::En => format!("Failed to read API key from OS keychain: {err}"),
                        }));
                        return;
                    }
                    Err(_) => {
                        let _ = tx.send(Err(i18n::tr(
                            "读取系统钥匙串失败",
                            "Failed to access OS keychain",
                        )
                        .into()));
                        return;
                    }
                }
            } else {
                None
            };
            let res = ai::test_connection(&norm_url, &model_name, api_key.as_deref()).await;
            let _ = tx.send(res);
        });
        let abort = join.abort_handle();
        let task = cx.spawn_in(window, async move |this, cx| {
            let Ok(result) = rx.await else {
                return;
            };
            let _ = this.update(cx, |this, cx| {
                if let Some(Dialog::AiSettings(modal)) = &mut this.dialog
                    && modal.test_gen == test_gen
                {
                    modal.test = Some(match result {
                        Ok(took) => AiTestState::Passed(took),
                        Err(why) => AiTestState::Failed(why),
                    });
                    cx.notify();
                }
            });
        });
        modal.test = Some(AiTestState::Running {
            _task: task,
            abort: Some(abort),
        });
        cx.notify();
    }

    pub(super) fn save_ai_settings(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(Dialog::AiSettings(modal)) = &mut self.dialog else {
            return;
        };
        if modal.saving {
            return;
        }
        match modal.tab {
            AiSettingsTab::Cloud => {
                if !self.settings.sync.is_logged_in() {
                    modal.error = Some(
                        i18n::tr(
                            "请先前往个人中心登录账号",
                            "Please sign in via Account first",
                        )
                        .into(),
                    );
                    cx.notify();
                    return;
                }
                let quota = self.sync_session.as_ref().and_then(|s| s.ai_quota.as_ref());
                if quota.is_some_and(|q| !q.enabled) {
                    modal.error = Some(
                        i18n::tr(
                            "当前同步服务器未开启云端 AI 中转",
                            "Cloud AI relay is not enabled on this sync server",
                        )
                        .into(),
                    );
                    cx.notify();
                    return;
                }
                let chosen_model = quota
                    .map(|q| q.active_model(&modal.cloud_model))
                    .unwrap_or_else(|| modal.cloud_model.trim().to_string());
                let include_ctx = modal.include_context;
                let prev = self.settings.ai.clone();
                self.settings.ai.mode = AiMode::Cloud;
                self.settings.ai.cloud_model = chosen_model;
                self.settings.ai.include_context = include_ctx;
                if let Err(err) = self.settings.save(&store::data_dir()) {
                    self.settings.ai = prev;
                    if let Some(Dialog::AiSettings(modal)) = &mut self.dialog {
                        modal.error = Some(
                            match i18n::live() {
                                Lang::ZhCn => format!("设置没存下来：{err}"),
                                Lang::En => format!("Failed to save settings: {err}"),
                            }
                            .into(),
                        );
                    }
                    cx.notify();
                    return;
                }
                self.dialog = None;
                self.refresh_ai_placeholders(window, cx);
                self.show(self.active, window, cx);
                return;
            }
            AiSettingsTab::Local => {
                let prev_mode = self.settings.ai.mode;
                self.settings.ai.mode = AiMode::Local;
                if let Err(err) = self.settings.save(&store::data_dir()) {
                    self.settings.ai.mode = prev_mode;
                    if let Some(Dialog::AiSettings(modal)) = &mut self.dialog {
                        modal.error = Some(
                            match i18n::live() {
                                Lang::ZhCn => format!("设置没存下来：{err}"),
                                Lang::En => format!("Failed to save settings: {err}"),
                            }
                            .into(),
                        );
                    }
                    cx.notify();
                    return;
                }
                self.dialog = None;
                self.refresh_ai_placeholders(window, cx);
                self.show(self.active, window, cx);
                return;
            }
            AiSettingsTab::Custom => {}
        }

        let raw_url = modal.base_url.read(cx).value().to_string();
        let norm_url = match ai::validate_base_url(&raw_url) {
            Ok(u) => u,
            Err(err) => {
                modal.error = Some(err.into());
                cx.notify();
                return;
            }
        };
        let model_name = match ai::validate_model_name(&modal.model.read(cx).value()) {
            Ok(m) => m,
            Err(err) => {
                modal.error = Some(err.into());
                cx.notify();
                return;
            }
        };

        let typed_key = modal.api_key.read(cx).value().trim().to_string();
        let reuse_saved = typed_key.is_empty() && modal.key_still_saved(cx);
        let clear_saved = modal.clear_saved_key;
        let orig_url = modal.original_base_url.clone();
        let had_saved = modal.has_saved_key;
        let include_context = modal.include_context;
        let provider = infer_provider_name(&modal.provider, &norm_url);

        modal.saving = true;
        modal.error = None;
        modal.test = None;
        modal.test_gen = modal.test_gen.wrapping_add(1);

        // 原子顺序：
        // 1. 若填了新 Key，先写入新槽位（此时绝不删旧槽位，避免写盘失败丢失原 Key）；
        // 2. 若点了清除密钥，先删除当前槽位（删失败则直接报错并中止）；
        // 3. 写入 settings.json 成功后，再在后台清理被替换掉的旧 URL 钥匙串槽位。
        let url_for_kc = norm_url.clone();
        let wrote_new_key = !typed_key.is_empty();
        let kc_job = cx.background_executor().spawn(async move {
            let new_slot = Slot::of_ai(&url_for_kc);
            let final_has_key = if !typed_key.is_empty() {
                new_slot.write(&typed_key).map_err(|e| match i18n::live() {
                    Lang::ZhCn => format!("API Key 没能存进系统钥匙串：{e}"),
                    Lang::En => format!("Failed to save API key to OS keychain: {e}"),
                })?;
                true
            } else if clear_saved {
                new_slot.delete().map_err(|e| match i18n::live() {
                    Lang::ZhCn => format!("没能从系统钥匙串清除旧密钥：{e}"),
                    Lang::En => format!("Failed to remove saved API key from OS keychain: {e}"),
                })?;
                false
            } else {
                reuse_saved
            };
            Ok::<bool, String>(final_has_key)
        });

        let task = cx.spawn_in(window, async move |this, cx| {
            let kc_result = kc_job.await;
            let _ = this.update_in(cx, |this, window, cx| {
                let has_api_key = match kc_result {
                    Ok(v) => v,
                    Err(err) => {
                        if let Some(Dialog::AiSettings(modal)) = &mut this.dialog {
                            modal.saving = false;
                            modal.save_task = None;
                            modal.error = Some(err.into());
                            cx.notify();
                        }
                        return;
                    }
                };
                let next_ai = AiConfig {
                    mode: AiMode::Custom,
                    provider,
                    base_url: norm_url.clone(),
                    model: model_name,
                    cloud_model: this.settings.ai.cloud_model.clone(),
                    has_api_key,
                    include_context,
                };
                let prev = this.settings.ai.clone();
                this.settings.ai = next_ai;
                if let Err(err) = this.settings.save(&store::data_dir()) {
                    this.settings.ai = prev;
                    // 若刚刚给一个新地址写入了新 Key 但配置文件没存下来，尽力撤销新写入的孤儿槽位。
                    if wrote_new_key && orig_url != norm_url {
                        let rollback_slot = Slot::of_ai(&norm_url);
                        cx.background_executor()
                            .spawn(async move {
                                let _ = rollback_slot.delete();
                            })
                            .detach();
                    }
                    if let Some(Dialog::AiSettings(modal)) = &mut this.dialog {
                        modal.saving = false;
                        modal.save_task = None;
                        modal.error = Some(
                            match i18n::live() {
                                Lang::ZhCn => format!("设置没存下来：{err}"),
                                Lang::En => format!("Failed to save settings: {err}"),
                            }
                            .into(),
                        );
                        cx.notify();
                    }
                    return;
                }
                // 配置落盘成功后，再安全清理被替换掉的旧接口地址钥匙串槽位。
                if had_saved && !orig_url.is_empty() && orig_url != norm_url {
                    let old_slot = Slot::of_ai(&orig_url);
                    cx.background_executor()
                        .spawn(async move {
                            let _ = old_slot.delete();
                        })
                        .detach();
                }
                this.dialog = None;
                this.refresh_ai_placeholders(window, cx);
                this.show(this.active, window, cx);
            });
        });

        if let Some(Dialog::AiSettings(modal)) = &mut self.dialog {
            modal.save_task = Some(task);
        }
        cx.notify();
    }

    // ────────────────────────── 渲染：右侧抽屉 ──────────────────────────

    pub(super) fn ai_drawer(
        &self,
        session: &Session,
        window: &Window,
        cx: &mut Context<Self>,
    ) -> Div {
        let p = theme::current(cx);
        let id = session.id;
        let is_custom =
            self.settings.ai.mode == AiMode::Custom && self.settings.ai.is_custom_ready();
        let is_cloud = self.settings.ai.mode == AiMode::Cloud && self.settings.sync.is_logged_in();
        let has_messages = !session.ai.messages.is_empty();
        let streaming = session.ai.is_streaming();
        let sftp = session.is_sftp();
        let connected = matches!(session.status, Status::Connected);

        let (pill_label, pill_bg, pill_fg): (SharedString, u32, u32) = if is_cloud {
            match self
                .sync_session
                .as_ref()
                .and_then(|s| s.ai_quota.as_ref())
                .filter(|q| q.enabled)
            {
                Some(q) if q.quota_remaining == 0 => (
                    i18n::tr("云端 · 剩 0 次", "Cloud · 0 left").into(),
                    p.danger_soft,
                    p.danger_text,
                ),
                Some(q) if q.quota_limit > 0
                    && u128::from(q.quota_remaining) * 100 <= u128::from(q.quota_limit) * 15 =>
                {
                    (
                        match i18n::live() {
                            Lang::ZhCn => format!("云端 · 剩 {} 次", q.quota_remaining),
                            Lang::En => format!("Cloud · {} left", q.quota_remaining),
                        }
                        .into(),
                        p.warn_soft,
                        p.warn_text,
                    )
                }
                Some(q) => (
                    match i18n::live() {
                        Lang::ZhCn => format!("云端 · 剩 {} 次", q.quota_remaining),
                        Lang::En => format!("Cloud · {} left", q.quota_remaining),
                    }
                    .into(),
                    p.active,
                    p.primary,
                ),
                None => (i18n::tr("云端 AI", "Cloud AI").into(), p.active, p.primary),
            }
        } else if is_custom {
            (i18n::tr("自定义模型", "Custom").into(), p.active, p.primary)
        } else {
            (i18n::tr("本地指南", "Local Guide").into(), p.badge, p.text_2)
        };

        let header = row()
            .flex_none()
            .h(px(48.))
            .pl(px(14.))
            .pr(px(10.))
            .gap(px(6.))
            .justify_between()
            .border_b_1()
            .border_color(rgb(p.line))
            .child(
                row()
                    .flex_1()
                    .min_w_0()
                    .gap(px(7.))
                    .child(icon("sparkles", 16., p.primary))
                    .child(
                        text(i18n::tr("AI 助手", "AI Assistant"), 13.5, p.text)
                            .font_weight(FontWeight::SEMIBOLD)
                            .flex_none(),
                    )
                    .child(
                        row()
                            .min_w_0()
                            .h(px(20.))
                            .px(px(7.))
                            .rounded(px(99.))
                            .bg(rgb(pill_bg))
                            .child(
                                text(pill_label, 11., pill_fg)
                                    .font_weight(FontWeight::MEDIUM)
                                    .min_w_0()
                                    .truncate(),
                            ),
                    ),
            )
            .child(
                row()
                    .flex_none()
                    .gap(px(2.))
                    .child(
                        clickable(p, icon_button(p, ("ai-settings", id), "sliders-horizontal", 15.))
                            .tooltip(|w, cx| {
                                Tooltip::new(i18n::tr("模型设置", "Model Settings")).build(w, cx)
                            })
                            .on_click(cx.listener(|this, _, window, cx| {
                                this.open_ai_settings(None, window, cx)
                            })),
                    )
                    .child(if has_messages {
                        clickable(p, icon_button(p, ("ai-clear", id), "trash", 15.))
                            .tooltip(|w, cx| {
                                Tooltip::new(i18n::tr("清空对话", "Clear chat")).build(w, cx)
                            })
                            .on_click(cx.listener(move |this, _, _, cx| {
                                this.clear_ai_chat(id, cx)
                            }))
                    } else {
                        icon_button(p, ("ai-clear", id), "trash", 15.)
                            .opacity(0.45)
                            .cursor_not_allowed()
                    })
                    .child(
                        clickable(p, icon_button(p, ("ai-close", id), "x", 16.))
                            .tooltip(|w, cx| {
                                Tooltip::new(i18n::tr("收起 AI 助手", "Close AI Assistant"))
                                    .build(w, cx)
                            })
                            .on_click(cx.listener(move |this, _, window, cx| {
                                this.toggle_ai(id, window, cx)
                            })),
                    ),
            );

        let body: AnyElement = if !has_messages {
            self.ai_welcome_body(id, is_custom, is_cloud, p, cx)
                .into_any_element()
        } else {
            col()
                .id(("ai-messages", id))
                .track_scroll(&session.ai.scroll)
                .flex_1()
                .min_h_0()
                .overflow_y_scroll()
                .p(px(14.))
                .gap(px(12.))
                .children(session.ai.messages.iter().enumerate().map(|(idx, msg)| {
                    self.ai_message_view(
                        id,
                        idx,
                        msg,
                        &session.ai.feedback,
                        sftp,
                        connected,
                        p,
                        cx,
                    )
                }))
                .into_any_element()
        };

        let footer = self.ai_composer(session, is_custom, is_cloud, streaming, p, window, cx);
        let drawer_w = if window.viewport_size().width < px(1060.) { 324. } else { 356. };

        col()
            .flex_none()
            .w(px(drawer_w))
            .h_full()
            .min_h_0()
            .bg(rgb(p.card))
            .border_l_1()
            .border_color(rgb(p.line))
            .child(header)
            .child(body)
            .child(footer)
    }

    fn ai_welcome_body(
        &self,
        session_id: usize,
        is_custom: bool,
        is_cloud: bool,
        p: &Palette,
        cx: &mut Context<Self>,
    ) -> Stateful<Div> {
        let hover = p.active;
        let cards = ai::featured_topics().enumerate().map(|(idx, topic)| {
            let tid = topic.id;
            row()
                .id(("ai-topic", idx))
                .w_full()
                .px(px(12.))
                .py(px(10.))
                .gap(px(10.))
                .rounded(px(10.))
                .bg(rgb(p.tile))
                .border_1()
                .border_color(rgb(p.tile_line))
                .cursor_pointer()
                .hover(move |s| s.bg(rgb(hover)))
                .child(tint_box(p, topic.icon, 30., topic.tint))
                .child(
                    col()
                        .flex_1()
                        .min_w_0()
                        .gap(px(1.))
                        .child(
                            text(topic.title(), 12.5, p.text)
                                .font_weight(FontWeight::MEDIUM)
                                .truncate(),
                        )
                        .child(text(topic.subtitle(), 11., p.text_3).truncate()),
                )
                .child(icon("arrow-up-right", 14., p.text_3))
                .on_click(cx.listener(move |this, _, window, cx| {
                    this.ask_ai_topic(session_id, tid, window, cx)
                }))
        });

        let subtitle = if is_cloud {
            let model = self
                .sync_session
                .as_ref()
                .and_then(|s| s.ai_quota.as_ref())
                .map(|q| q.active_model(&self.settings.ai.cloud_model))
                .unwrap_or_else(|| i18n::tr("云端模型", "Cloud model").into());
            match i18n::live() {
                Lang::ZhCn => format!("当前已接入云端 AI（{model}），免配 Key 即可提问排障。"),
                Lang::En => format!(
                    "Connected to Cloud AI ({model}). Ask troubleshooting questions without an API key."
                ),
            }
        } else if is_custom {
            let model = display_ai_model(&self.settings.ai);
            match i18n::live() {
                Lang::ZhCn => format!(
                    "当前已接入 {model}，可以直接提问排查报错，或点下面常用问题开始。"
                ),
                Lang::En => format!(
                    "Connected to {model}. Ask about any error or pick a topic below."
                ),
            }
        } else {
            i18n::tr(
                "离线查阅常见 Linux 排障命令；如需自由对话，可在设置里接入自定义模型或云端 AI。",
                "Browse common Linux troubleshooting commands offline, or connect a Custom Model or Cloud AI in Settings for free-form chat.",
            )
            .to_string()
        };

        col()
            .id(("ai-welcome", session_id))
            .flex_1()
            .min_h_0()
            .overflow_y_scroll()
            .p(px(14.))
            .gap(px(12.))
            .child(
                col()
                    .flex_1()
                    .justify_center()
                    .items_center()
                    .gap(px(12.))
                    .child(
                        row()
                            .justify_center()
                            .size(px(46.))
                            .rounded(px(13.))
                            .bg(gradient(135., p.primary_a, theme::CHIP_PURPLE.1))
                            .shadow(shadow(p.shadow_primary, 4., 12.))
                            .child(icon("sparkles", 23., ON_PRIMARY)),
                    )
                    .child(
                        col()
                            .items_center()
                            .gap(px(4.))
                            .child(
                                text(i18n::tr("有什么可以帮你？", "How can I help?"), 15., p.text)
                                    .font_weight(FontWeight::SEMIBOLD),
                            )
                            .child(
                                text(subtitle, 12., p.text_3)
                                    .max_w(px(286.))
                                    .text_center(),
                            ),
                    )
                    .child(col().w_full().gap(px(8.)).mt(px(2.)).children(cards))
                    .when(!is_custom && !is_cloud, |this| {
                        this.child(
                            clickable(
                                p,
                                row()
                                    .id(("ai-setup-link", session_id))
                                    .max_w_full()
                                    .px(px(10.))
                                    .py(px(5.))
                                    .gap(px(5.))
                                    .rounded(px(7.)),
                            )
                            .child(icon("sliders-horizontal", 13., p.primary))
                            .child(
                                text(
                                    i18n::tr(
                                        "配置自定义模型（DeepSeek / OpenAI / Ollama）",
                                        "Set up Model (DeepSeek / OpenAI / Ollama)",
                                    ),
                                    12.,
                                    p.primary,
                                )
                                .font_weight(FontWeight::MEDIUM)
                                .min_w_0()
                                .truncate(),
                            )
                            .on_click(cx.listener(|this, _, window, cx| {
                                this.open_ai_settings(Some(AiSettingsTab::Custom), window, cx)
                            })),
                        )
                    }),
            )
            .child(
                row()
                    .flex_none()
                    .px(px(10.))
                    .py(px(7.))
                    .gap(px(6.))
                    .rounded(px(8.))
                    .bg(rgb(p.tile))
                    .border_1()
                    .border_color(rgb(p.tile_line))
                    .child(icon("shield-check", 14., p.ok))
                    .child(text(copy::get().ai_safety_note, 11.5, p.text_2).flex_1().min_w_0()),
            )
    }

    #[allow(clippy::too_many_arguments)]
    fn ai_message_view(
        &self,
        session_id: usize,
        msg_idx: usize,
        msg: &AiMessage,
        feedback: &Option<(AiFeedbackKind, String)>,
        sftp: bool,
        connected: bool,
        p: &Palette,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        if msg.role == ChatRole::User {
            return row()
                .w_full()
                .justify_end()
                .child(
                    div()
                        .max_w(px(290.))
                        .px(px(12.))
                        .py(px(8.))
                        .rounded(px(10.))
                        .bg(rgb(p.active))
                        .child(text(msg.content.clone(), 12.5, p.text)),
                )
                .into_any_element();
        }

        let head_icon = if msg.offline { "book-open" } else { "sparkles" };
        let mut container = col()
            .w_full()
            .gap(px(8.))
            .child(
                row()
                    .gap(px(6.))
                    .child(icon(head_icon, 13., p.primary))
                    .child(text(msg.header.clone(), 11.5, p.text_3).flex_1().truncate())
                    .when(msg.streaming, |this| this.child(Spinner::new().small())),
            );

        if msg.blocks.is_empty() && msg.streaming {
            container = container.child(text(i18n::tr("正在思考…", "Thinking…"), 12.5, p.text_3));
        } else {
            for (bidx, block) in msg.blocks.iter().enumerate() {
                let tag = format!("{session_id}-{msg_idx}-{bidx}");
                match block {
                    ReplyBlock::Text(t) => {
                        container = container.child(text(t.clone(), 12.5, p.text));
                    }
                    ReplyBlock::Command { cmd, note } => {
                        container = container.child(self.ai_command_card(
                            session_id,
                            &tag,
                            cmd,
                            note.as_deref(),
                            feedback,
                            sftp,
                            connected,
                            p,
                            cx,
                        ));
                    }
                    ReplyBlock::Code { lang, body } => {
                        container = container.child(self.ai_readonly_code_card(
                            session_id,
                            &tag,
                            lang,
                            body,
                            feedback,
                            p,
                            cx,
                        ));
                    }
                }
            }
        }

        if let Some(err) = &msg.error {
            container = container.child(
                row()
                    .px(px(10.))
                    .py(px(7.))
                    .gap(px(7.))
                    .rounded(px(8.))
                    .bg(rgb(p.danger_soft))
                    .child(icon("triangle-alert", 14., p.danger))
                    .child(text(err.clone(), 12., p.danger_text).flex_1().min_w_0()),
            );
        }

        container.into_any_element()
    }

    #[allow(clippy::too_many_arguments)]
    fn ai_command_card(
        &self,
        session_id: usize,
        tag: &str,
        cmd: &str,
        note: Option<&str>,
        feedback: &Option<(AiFeedbackKind, String)>,
        sftp: bool,
        connected: bool,
        p: &Palette,
        cx: &mut Context<Self>,
    ) -> Div {
        let copied = matches!(feedback, Some((AiFeedbackKind::Copied, s)) if s == cmd);
        let filled = matches!(feedback, Some((AiFeedbackKind::Filled, s)) if s == cmd);
        let cmd_copy = cmd.to_string();
        let cmd_fill = cmd.to_string();
        let hover = p.active;

        let copy_id: SharedString = format!("ai-copy-{tag}").into();
        let fill_id: SharedString = format!("ai-fill-{tag}").into();
        let scroll_id: SharedString = format!("ai-cmd-scroll-{tag}").into();

        let copy_btn = row()
            .id(copy_id)
            .h(px(24.))
            .px(px(8.))
            .gap(px(4.))
            .rounded(px(6.))
            .cursor_pointer()
            .map(|this| {
                if copied {
                    this.bg(rgb(p.ok_soft))
                } else {
                    this.bg(rgb(p.control))
                        .border_1()
                        .border_color(rgb(p.control_line))
                        .hover(move |s| s.bg(rgb(hover)))
                }
            })
            .child(icon(
                if copied { "check" } else { "copy" },
                12.,
                if copied { p.ok_text } else { p.text_2 },
            ))
            .child(
                text(
                    if copied {
                        i18n::tr("已复制", "Copied")
                    } else {
                        i18n::tr("复制", "Copy")
                    },
                    11.5,
                    if copied { p.ok_text } else { p.text_2 },
                )
                .font_weight(FontWeight::MEDIUM),
            )
            .on_click(cx.listener(move |this, _, _, cx| {
                this.copy_ai_text(session_id, cmd_copy.clone(), cx)
            }));

        let fill_btn: Stateful<Div> = if sftp || !connected {
            let tip = if sftp {
                copy::get().ai_sftp_no_fill
            } else {
                i18n::tr(
                    "会话未连接，请先复制或重连",
                    "Not connected. Copy or reconnect first.",
                )
            };
            row()
                .id(fill_id)
                .h(px(24.))
                .px(px(8.))
                .gap(px(4.))
                .rounded(px(6.))
                .bg(rgb(p.badge))
                .opacity(0.55)
                .cursor_not_allowed()
                .tooltip(move |w, cx| Tooltip::new(tip).build(w, cx))
                .child(icon("corner-down-left", 12., p.text_3))
                .child(text(i18n::tr("填入终端", "Insert"), 11.5, p.text_3))
        } else {
            row()
                .id(fill_id)
                .h(px(24.))
                .px(px(8.))
                .gap(px(4.))
                .rounded(px(6.))
                .cursor_pointer()
                .bg(rgb(if filled { p.ok_soft } else { p.active }))
                .hover(|s| s.opacity(0.85))
                .child(icon(
                    if filled { "check" } else { "corner-down-left" },
                    12.,
                    if filled { p.ok_text } else { p.primary },
                ))
                .child(
                    text(
                        if filled {
                            i18n::tr("已填入终端", "Inserted")
                        } else {
                            i18n::tr("填入终端", "Insert")
                        },
                        11.5,
                        if filled { p.ok_text } else { p.primary },
                    )
                    .font_weight(FontWeight::MEDIUM),
                )
                .on_click(cx.listener(move |this, _, window, cx| {
                    this.fill_ai_command(session_id, &cmd_fill, window, cx)
                }))
        };

        col()
            .w_full()
            .rounded(px(9.))
            .overflow_hidden()
            .border_1()
            .border_color(rgb(p.field_line))
            .bg(rgb(p.field))
            .child(
                // 水平可滚：超长无空格 URL / 参数绝不隐藏在右边缘之外。
                div()
                    .id(scroll_id)
                    .w_full()
                    .overflow_x_scroll()
                    .px(px(10.))
                    .pt(px(8.))
                    .pb(px(if note.is_some() { 4. } else { 8. }))
                    .font_family(MONO)
                    .text_size(px(12.))
                    .line_height(px(18.))
                    .text_color(rgb(p.text))
                    .child(cmd.to_string()),
            )
            .when_some(note, |this, n| {
                this.child(text(n.to_string(), 11.5, p.text_3).px(px(10.)).pb(px(7.)))
            })
            .child(
                row()
                    .justify_between()
                    .px(px(8.))
                    .py(px(5.))
                    .gap(px(6.))
                    .border_t_1()
                    .border_color(rgb(p.line))
                    .bg(rgb(p.card))
                    .child(text(copy::get().ai_cmd_note, 11., p.text_3).flex_1().min_w_0().truncate())
                    .child(row().flex_none().gap(px(5.)).child(copy_btn).child(fill_btn)),
            )
    }

    #[allow(clippy::too_many_arguments)]
    fn ai_readonly_code_card(
        &self,
        session_id: usize,
        tag: &str,
        lang: &str,
        body: &str,
        feedback: &Option<(AiFeedbackKind, String)>,
        p: &Palette,
        cx: &mut Context<Self>,
    ) -> Div {
        let copied = matches!(feedback, Some((AiFeedbackKind::Copied, s)) if s == body);
        let body_copy = body.to_string();
        let hover = p.active;
        let label = if lang.trim().is_empty() {
            i18n::tr("代码片段", "Code snippet").to_string()
        } else {
            lang.to_string()
        };
        let copy_id: SharedString = format!("ai-code-copy-{tag}").into();
        let scroll_id: SharedString = format!("ai-code-scroll-{tag}").into();

        col()
            .w_full()
            .rounded(px(9.))
            .overflow_hidden()
            .border_1()
            .border_color(rgb(p.field_line))
            .bg(rgb(p.field))
            .child(
                row()
                    .justify_between()
                    .px(px(10.))
                    .py(px(5.))
                    .border_b_1()
                    .border_color(rgb(p.line))
                    .bg(rgb(p.card))
                    .child(text(label, 11., p.text_3))
                    .child(
                        row()
                            .id(copy_id)
                            .h(px(22.))
                            .px(px(7.))
                            .gap(px(4.))
                            .rounded(px(5.))
                            .cursor_pointer()
                            .map(|this| {
                                if copied {
                                    this.bg(rgb(p.ok_soft))
                                } else {
                                    this.bg(rgb(p.control))
                                        .border_1()
                                        .border_color(rgb(p.control_line))
                                        .hover(move |s| s.bg(rgb(hover)))
                                }
                            })
                            .child(icon(
                                if copied { "check" } else { "copy" },
                                11.5,
                                if copied { p.ok_text } else { p.text_2 },
                            ))
                            .child(text(
                                if copied {
                                    i18n::tr("已复制", "Copied")
                                } else {
                                    i18n::tr("复制", "Copy")
                                },
                                11.,
                                if copied { p.ok_text } else { p.text_2 },
                            ))
                            .on_click(cx.listener(move |this, _, _, cx| {
                                this.copy_ai_text(session_id, body_copy.clone(), cx)
                            })),
                    ),
            )
            .child(
                div()
                    .id(scroll_id)
                    .w_full()
                    .overflow_x_scroll()
                    .px(px(10.))
                    .py(px(8.))
                    .font_family(MONO)
                    .text_size(px(11.5))
                    .line_height(px(17.))
                    .text_color(rgb(p.text))
                    .child(body.to_string()),
            )
    }

    fn ai_composer(
        &self,
        session: &Session,
        is_custom: bool,
        is_cloud: bool,
        streaming: bool,
        p: &Palette,
        window: &Window,
        cx: &mut Context<Self>,
    ) -> Div {
        let id = session.id;
        let is_online = is_custom || is_cloud;
        let selected_len = if is_online && session.ai.include_context && !session.is_sftp() {
            session
                .view
                .read(cx)
                .selected_text()
                .map_or(0, |s| s.chars().count())
        } else {
            0
        };

        let ctx_row = if is_online {
            let note = if !session.ai.include_context {
                i18n::tr("已关闭 · 不发密码和私钥", "Off · No keys or passwords").to_string()
            } else if selected_len > ai::MAX_SELECTED_CHARS {
                match i18n::live() {
                    Lang::ZhCn => format!(
                        "已开启 · 选中片段 ({}/{} 字)",
                        ai::MAX_SELECTED_CHARS,
                        selected_len
                    ),
                    Lang::En => format!(
                        "On · Selection ({}/{} chars)",
                        ai::MAX_SELECTED_CHARS,
                        selected_len
                    ),
                }
            } else if selected_len > 0 {
                match i18n::live() {
                    Lang::ZhCn => format!("已开启 · 含选中片段 ({selected_len} 字)"),
                    Lang::En => format!("On · Selection ({selected_len} chars)"),
                }
            } else {
                i18n::tr("已开启 · 仅附带系统类型", "On · OS type only").to_string()
            };
            row()
                .justify_between()
                .gap(px(8.))
                .child(
                    row()
                        .flex_none()
                        .gap(px(7.))
                        .child(
                            Switch::new(("ai-ctx", id))
                                .checked(session.ai.include_context)
                                .small()
                                .on_click(cx.listener(move |this, on: &bool, _, cx| {
                                    this.toggle_ai_context(id, *on, cx)
                                })),
                        )
                        .child(text(i18n::tr("附带主机概况", "Host context"), 12., p.text_2)),
                )
                .child(
                    text(
                        note,
                        11.,
                        if session.ai.include_context { p.primary } else { p.text_3 },
                    )
                    .min_w_0()
                    .truncate(),
                )
        } else {
            row()
                .gap(px(5.))
                .child(icon("lock", 12., p.ok))
                .child(
                    text(copy::get().ai_offline_note, 11.5, p.text_3)
                        .flex_1()
                        .min_w_0()
                        .truncate(),
                )
        };

        let has_text = session
            .ai
            .input
            .as_ref()
            .is_some_and(|i| !i.read(cx).value().trim().is_empty());

        let (mode_icon, mode_label) = if is_cloud {
            let model = self
                .sync_session
                .as_ref()
                .and_then(|s| s.ai_quota.as_ref())
                .map(|q| q.active_model(&self.settings.ai.cloud_model))
                .unwrap_or_else(|| {
                    let m = self.settings.ai.cloud_model.trim();
                    if m.is_empty() {
                        i18n::tr("云端 AI", "Cloud AI").into()
                    } else {
                        m.to_string()
                    }
                });
            (
                "cloud",
                match i18n::live() {
                    Lang::ZhCn => format!("云端 AI · {model}"),
                    Lang::En => format!("Cloud AI · {model}"),
                },
            )
        } else if is_custom {
            ("globe", display_ai_model(&self.settings.ai))
        } else {
            ("book-open", i18n::tr("本地指南", "Local Guide").to_string())
        };

        let hover = p.active;
        let mode_btn = row()
            .id(("ai-mode", id))
            .h(px(26.))
            .max_w(px(235.))
            .px(px(9.))
            .gap(px(5.))
            .rounded(px(7.))
            .bg(rgb(if is_cloud { p.active } else { p.tile }))
            .border_1()
            .border_color(rgb(if is_cloud { p.active } else { p.tile_line }))
            .cursor_pointer()
            .hover(move |s| s.bg(rgb(hover)))
            .child(icon(mode_icon, 13., p.primary))
            .child(
                text(mode_label, 11.5, p.text_2)
                    .font_weight(FontWeight::MEDIUM)
                    .truncate(),
            )
            .child(icon("chevron-down", 12., p.text_3))
            .on_click(cx.listener(move |this, event: &ClickEvent, window, cx| {
                let at = At::Above(event.position() - point(px(12.), px(16.)));
                this.open_menu(Owner::AiMode(id), at, window, cx);
            }));

        let action_btn: Stateful<Div> = if streaming {
            row()
                .id(("ai-stop", id))
                .justify_center()
                .size(px(28.))
                .rounded(px(8.))
                .bg(rgb(p.danger_soft))
                .cursor_pointer()
                .hover(|s| s.opacity(0.85))
                .tooltip(|w, cx| {
                    Tooltip::new(i18n::tr("停止生成", "Stop generating")).build(w, cx)
                })
                .child(icon("square", 12., p.danger_text))
                .on_click(cx.listener(move |this, _, _, cx| this.stop_ai_stream(id, cx)))
        } else if has_text {
            row()
                .id(("ai-send", id))
                .justify_center()
                .size(px(28.))
                .rounded(px(8.))
                .bg(gradient(90., p.primary_a, p.primary_b))
                .shadow(shadow(p.shadow_primary, 2., 6.))
                .cursor_pointer()
                .hover(|s| s.opacity(0.88))
                .child(icon("arrow-up", 15., ON_PRIMARY))
                .on_click(cx.listener(move |this, _, window, cx| {
                    this.submit_ai_input(id, window, cx)
                }))
        } else {
            row()
                .id(("ai-send", id))
                .justify_center()
                .size(px(28.))
                .rounded(px(8.))
                .bg(gradient(90., p.primary_a, p.primary_b))
                .opacity(0.42)
                .cursor_not_allowed()
                .child(icon("arrow-up", 15., ON_PRIMARY))
        };

        let input_focused = session
            .ai
            .input
            .as_ref()
            .is_some_and(|i| i.read(cx).focus_handle(cx).is_focused(window));

        col()
            .flex_none()
            .px(px(12.))
            .py(px(10.))
            .gap(px(8.))
            .border_t_1()
            .border_color(rgb(p.line))
            .bg(rgb(p.side))
            .child(ctx_row)
            .child(
                col()
                    .px(px(10.))
                    .pt(px(6.))
                    .pb(px(8.))
                    .gap(px(6.))
                    .rounded(px(10.))
                    .bg(rgb(p.control))
                    .border_1()
                    .border_color(rgb(if input_focused { p.primary } else { p.control_line }))
                    .when_some(session.ai.input.as_ref(), |this, input| {
                        this.child(
                            gpui::Styled::h(Input::new(input).appearance(false), px(34.))
                                .text_size(px(12.5)),
                        )
                    })
                    .child(
                        row()
                            .justify_between()
                            .gap(px(8.))
                            .child(mode_btn)
                            .child(action_btn),
                    ),
            )
    }

    // ────────────────────────── 渲染：模型设置弹窗 ──────────────────────────

    pub(super) fn ai_settings_dialog(
        &self,
        modal: &AiSettingsModal,
        window: &Window,
        cx: &mut Context<Self>,
    ) -> Div {
        let p = theme::current(cx);
        let seg_item =
            |id: &'static str, icon_name: &'static str, label: &'static str, tab: AiSettingsTab| {
                let on = modal.tab == tab;
                let tone = if on { p.primary } else { p.text_2 };
                row()
                    .id(id)
                    .flex_1()
                    .justify_center()
                    .h(px(32.))
                    .gap(px(5.))
                    .rounded(px(7.))
                    .cursor_pointer()
                    .when(on, |this| {
                        this.bg(rgb(p.card)).shadow(shadow(p.shadow_tab, 1., 4.))
                    })
                    .child(icon(icon_name, 14., tone))
                    .child(
                        text(label, 12.5, tone).font_weight(if on {
                            FontWeight::SEMIBOLD
                        } else {
                            FontWeight::MEDIUM
                        }),
                    )
                    .on_click(cx.listener(move |this, _, window, cx| {
                        this.pick_ai_settings_tab(tab, window, cx)
                    }))
            };

        let header = row()
            .justify_between()
            .child(
                row()
                    .gap(px(9.))
                    .child(tint_box(p, "sparkles", 28., "blue"))
                    .child(title(p, i18n::tr("AI 模型设置", "AI Model Settings"))),
            )
            .child(
                clickable(p, icon_button(p, "close-ai-settings", "x", 17.)).on_click(cx.listener(
                    |this, _, window, cx| {
                        if let Some(Dialog::AiSettings(m)) = &this.dialog
                            && m.saving
                        {
                            return;
                        }
                        this.close_dialog(window, cx);
                    },
                )),
            );

        let seg = row()
            .p(px(3.))
            .gap(px(4.))
            .rounded(px(9.))
            .bg(rgb(p.field))
            .border_1()
            .border_color(rgb(p.field_line))
            .child(seg_item(
                "ai-tab-local",
                "book-open",
                i18n::tr("本地指南（离线）", "Local (Offline)"),
                AiSettingsTab::Local,
            ))
            .child(seg_item(
                "ai-tab-custom",
                "globe",
                i18n::tr("自定义模型", "Custom Model"),
                AiSettingsTab::Custom,
            ))
            .child(seg_item(
                "ai-tab-cloud",
                "cloud",
                i18n::tr("云端额度", "Cloud Quota"),
                AiSettingsTab::Cloud,
            ));

        let body: AnyElement = match modal.tab {
            AiSettingsTab::Local => self.ai_settings_local_tab(modal, p, cx).into_any_element(),
            AiSettingsTab::Custom => self.ai_settings_custom_tab(modal, p, cx).into_any_element(),
            AiSettingsTab::Cloud => self.ai_settings_cloud_tab(modal, p, cx).into_any_element(),
        };

        let max_h = (f32::from(window.viewport_size().height) - 48.0).max(400.0);
        dialog(p, 560.)
            .max_h(px(max_h))
            .overflow_hidden()
            .px(px(24.))
            .pt(px(20.))
            .pb(px(20.))
            .gap(px(14.))
            .child(header.flex_none())
            .child(seg.flex_none())
            .child(
                col()
                    .id("ai-settings-scroll")
                    .flex_1()
                    .min_h_0()
                    .overflow_y_scroll()
                    .child(body),
            )
    }

    fn ai_settings_local_tab(
        &self,
        modal: &AiSettingsModal,
        p: &Palette,
        cx: &mut Context<Self>,
    ) -> Div {
        let save_btn = button("ai-save-local", i18n::tr("保存并启用", "Save & Enable"))
            .primary()
            .height(34.)
            .on_click(cx.listener(|this, _, window, cx| this.save_ai_settings(window, cx)));
        col()
            .gap(px(14.))
            .child(
                col()
                    .p(px(16.))
                    .gap(px(8.))
                    .rounded(px(10.))
                    .bg(rgb(p.tile))
                    .border_1()
                    .border_color(rgb(p.tile_line))
                    .child(
                        row()
                            .gap(px(9.))
                            .child(tint_box(p, "book-open", 32., "blue"))
                            .child(
                                col()
                                    .gap(px(1.))
                                    .child(
                                        text(
                                            i18n::tr(
                                                "离线本地指南（默认）",
                                                "Offline Local Guide (Default)",
                                            ),
                                            14.,
                                            p.text,
                                        )
                                        .font_weight(FontWeight::SEMIBOLD),
                                    )
                                    .child(text(
                                        i18n::tr(
                                            "不联网、不需要 API Key、不花钱",
                                            "Works offline · No API key · Free",
                                        ),
                                        12.,
                                        p.text_3,
                                    )),
                            ),
                    )
                    .child(text(
                        i18n::tr(
                            "内置 10 类常见 Linux 排障命令（磁盘空间、CPU/内存、端口占用、服务日志、Docker、SSH 权限、文件查找、定时任务、系统信息等），输入关键词就能直接查。",
                            "Includes 10 built-in Linux troubleshooting topics (disk space, CPU/memory, ports, service logs, Docker, SSH permissions, file search, cron jobs, system info, and users). Search directly by keyword.",
                        ),
                        12.5,
                        p.text_2,
                    ))
                    .child(
                        row()
                            .gap(px(6.))
                            .child(icon("shield-check", 14., p.ok))
                            .child(text(copy::get().ai_safety_note, 12., p.text_2)),
                    ),
            )
            .children(problem(p, &modal.error))
            .child(
                row()
                    .justify_between()
                    .gap(px(10.))
                    .child(
                        text(
                            i18n::tr(
                                "随时可以切到「自定义模型」接入自己的接口",
                                "Switch to Custom Model anytime to use your own API",
                            ),
                            12.,
                            p.text_3,
                        )
                        .flex_1()
                        .min_w_0(),
                    )
                    .child(
                        row()
                            .flex_none()
                            .gap(px(10.))
                            .child(
                                button("ai-cancel", i18n::tr("取消", "Cancel"))
                                    .height(34.)
                                    .on_click(cx.listener(|this, _, window, cx| {
                                        this.close_dialog(window, cx)
                                    }))
                                    .build(p),
                            )
                            .child(save_btn.build(p)),
                    ),
            )
    }

    fn ai_settings_custom_tab(
        &self,
        modal: &AiSettingsModal,
        p: &Palette,
        cx: &mut Context<Self>,
    ) -> Div {
        let cur_url = normalize_ai_url(&modal.base_url.read(cx).value());
        let http_non_loopback =
            cur_url.starts_with("http://") && !ai::is_loopback_url(&cur_url);
        let key_saved = modal.key_still_saved(cx);
        let testing = matches!(modal.test, Some(AiTestState::Running { .. }));
        let hover = p.active;

        let presets = row()
            .flex_wrap()
            .gap(px(8.))
            .children(PRESETS.iter().enumerate().map(|(i, preset)| {
                let on = cur_url == normalize_ai_url(preset.base_url);
                row()
                    .id(("ai-preset", i))
                    .h(px(28.))
                    .px(px(11.))
                    .rounded(px(7.))
                    .border_1()
                    .cursor_pointer()
                    .map(|this| {
                        if on {
                            this.bg(rgb(p.active)).border_color(rgb(p.primary))
                        } else {
                            this.bg(rgb(p.control))
                                .border_color(rgb(p.control_line))
                                .hover(move |s| s.bg(rgb(hover)))
                        }
                    })
                    .child(
                        text(preset.display_name(), 12., if on { p.primary } else { p.text_2 })
                            .font_weight(FontWeight::MEDIUM),
                    )
                    .on_click(cx.listener(move |this, _, window, cx| {
                        this.apply_ai_preset(i, window, cx)
                    }))
            }));

        let test_label = i18n::tr("测试连接", "Test Connection");
        let test_btn = if modal.saving || testing {
            button("ai-test", test_label).icon("refresh-cw").height(32.)
        } else {
            button("ai-test", test_label)
                .icon("refresh-cw")
                .height(32.)
                .on_click(cx.listener(|this, _, window, cx| this.run_ai_test(window, cx)))
        };

        let test_badge: Option<AnyElement> = match &modal.test {
            Some(AiTestState::Running { .. }) => Some(
                row()
                    .gap(px(6.))
                    .child(Spinner::new().small())
                    .child(text(i18n::tr("正在测试…", "Testing…"), 12., p.text_2))
                    .into_any_element(),
            ),
            Some(AiTestState::Passed(took)) => Some(
                row()
                    .px(px(10.))
                    .py(px(5.))
                    .gap(px(5.))
                    .rounded(px(7.))
                    .bg(rgb(p.ok_soft))
                    .child(icon("check", 13., p.ok_text))
                    .child(
                        text(
                            match i18n::live() {
                                Lang::ZhCn => format!("连接成功 · {} ms", took.as_millis()),
                                Lang::En => format!("Connected · {} ms", took.as_millis()),
                            },
                            12.,
                            p.ok_text,
                        )
                        .font_weight(FontWeight::MEDIUM),
                    )
                    .into_any_element(),
            ),
            Some(AiTestState::Failed(_)) | None => None,
        };

        let save_btn = if modal.saving {
            button("ai-save", i18n::tr("正在保存…", "Saving…"))
                .primary()
                .height(34.)
        } else {
            button("ai-save", i18n::tr("保存并启用", "Save & Enable"))
                .primary()
                .height(34.)
                .on_click(cx.listener(|this, _, window, cx| this.save_ai_settings(window, cx)))
        };

        col()
            .gap(px(12.))
            .child(
                col()
                    .gap(px(6.))
                    .child(text(
                        i18n::tr(
                            "常用 OpenAI 兼容接口（点一下自动填地址和模型名）",
                            "Popular OpenAI-compatible presets (click to autofill)",
                        ),
                        12.,
                        p.text_3,
                    ))
                    .child(presets),
            )
            .child(
                field(
                    p,
                    i18n::tr("接口地址（Base URL）", "Base URL"),
                    &modal.base_url,
                    false,
                )
                .flex_none(),
            )
            .child(
                row()
                    .gap(px(12.))
                    .child(field(
                        p,
                        i18n::tr("模型名称", "Model Name"),
                        &modal.model,
                        false,
                    ))
                    .child(field(
                        p,
                        i18n::tr(
                            "API Key（本机 Ollama 可留空）",
                            "API Key (optional for Ollama)",
                        ),
                        &modal.api_key,
                        true,
                    )),
            )
            .child(
                row()
                    .justify_between()
                    .gap(px(8.))
                    .child(
                        row()
                            .flex_1()
                            .min_w_0()
                            .gap(px(6.))
                            .child(icon("shield-check", 14., p.ok))
                            .child(
                                text(copy::get().ai_key_note, 12., p.text_2)
                                    .flex_1()
                                    .min_w_0(),
                            ),
                    )
                    .when(key_saved && !modal.saving, |this| {
                        this.child(
                            clickable(
                                p,
                                row()
                                    .id("ai-clear-key")
                                    .flex_none()
                                    .px(px(7.))
                                    .py(px(2.))
                                    .rounded(px(5.)),
                            )
                            .child(text(
                                i18n::tr("清除已存密钥", "Remove saved key"),
                                11.5,
                                p.danger_text,
                            ))
                            .on_click(cx.listener(|this, _, window, cx| {
                                this.clear_ai_saved_key(window, cx)
                            })),
                        )
                    }),
            )
            .when(http_non_loopback, |this| {
                this.child(
                    row()
                        .px(px(10.))
                        .py(px(7.))
                        .gap(px(7.))
                        .rounded(px(8.))
                        .bg(rgb(p.warn_soft))
                        .child(icon("triangle-alert", 14., p.warn_text))
                        .child(text(copy::get().ai_http_warn, 12., p.warn_text).flex_1().min_w_0()),
                )
            })
            .child(
                row()
                    .px(px(14.))
                    .py(px(10.))
                    .gap(px(12.))
                    .items_start()
                    .rounded(px(10.))
                    .bg(rgb(p.tile))
                    .border_1()
                    .border_color(rgb(p.tile_line))
                    .child(
                        col()
                            .flex_1()
                            .min_w_0()
                            .gap(px(2.))
                            .child(
                                text(
                                    i18n::tr("默认附带主机概况", "Attach host context by default"),
                                    13.,
                                    p.text,
                                )
                                .font_weight(FontWeight::MEDIUM),
                            )
                            .child(text(copy::get().ai_ctx_desc, 11.5, p.text_3)),
                    )
                    .child(
                        Switch::new("ai-default-ctx")
                            .checked(modal.include_context)
                            .on_click(cx.listener(|this, on: &bool, _, cx| {
                                if let Some(Dialog::AiSettings(modal)) = &mut this.dialog
                                    && !modal.saving
                                {
                                    modal.include_context = *on;
                                    cx.notify();
                                }
                            })),
                    ),
            )
            .children(problem(p, &modal.error))
            .when_some(
                match &modal.test {
                    Some(AiTestState::Failed(why)) => Some(why.clone()),
                    _ => None,
                },
                |this, why| {
                    this.child(
                        row()
                            .px(px(10.))
                            .py(px(7.))
                            .gap(px(7.))
                            .rounded(px(8.))
                            .bg(rgb(p.danger_soft))
                            .child(icon("triangle-alert", 14., p.danger))
                            .child(text(why, 12., p.danger_text).flex_1().min_w_0()),
                    )
                },
            )
            .children(test_badge)
            .child(
                row()
                    .justify_between()
                    .gap(px(10.))
                    .pt(px(2.))
                    .child(test_btn.build(p))
                    .child(
                        row()
                            .flex_none()
                            .gap(px(10.))
                            .child(
                                if modal.saving {
                                    button("ai-cancel", i18n::tr("取消", "Cancel")).height(34.)
                                } else {
                                    button("ai-cancel", i18n::tr("取消", "Cancel"))
                                        .height(34.)
                                        .on_click(cx.listener(|this, _, window, cx| {
                                            this.close_dialog(window, cx)
                                        }))
                                }
                                .build(p),
                            )
                            .child(save_btn.build(p)),
                    ),
            )
    }

    fn ai_settings_cloud_tab(
        &self,
        modal: &AiSettingsModal,
        p: &Palette,
        cx: &mut Context<Self>,
    ) -> Div {
        let logged_in = self.settings.sync.is_logged_in();
        if !logged_in {
            return col()
                .gap(px(14.))
                .child(
                    col()
                        .items_center()
                        .px(px(20.))
                        .py(px(24.))
                        .gap(px(10.))
                        .rounded(px(11.))
                        .bg(rgb(p.tile))
                        .border_1()
                        .border_color(rgb(p.tile_line))
                        .child(tint_box(p, "cloud", 44., "purple"))
                        .child(
                            text(
                                i18n::tr(
                                    "登录后免配 Key 直接用云端 AI",
                                    "Sign in to use Cloud AI without an API key",
                                ),
                                15.,
                                p.text,
                            )
                            .font_weight(FontWeight::SEMIBOLD),
                        )
                        .child(
                            text(copy::get().ai_v3_desc, 12.5, p.text_2)
                                .max_w(px(360.))
                                .text_center(),
                        )
                        .child(
                            row()
                                .gap(px(10.))
                                .mt(px(6.))
                                .child(
                                    button(
                                        "ai-cloud-login",
                                        i18n::tr("前往个人中心登录", "Sign In in Account"),
                                    )
                                    .icon("user")
                                    .primary()
                                    .height(34.)
                                    .on_click(cx.listener(|this, _, window, cx| {
                                        this.dialog = None;
                                        this.open_account(window, cx);
                                    }))
                                    .build(p),
                                )
                                .child(
                                    button(
                                        "ai-go-custom",
                                        i18n::tr("改配自定义模型", "Use Custom Model"),
                                    )
                                    .icon("globe")
                                    .height(34.)
                                    .on_click(cx.listener(|this, _, window, cx| {
                                        this.pick_ai_settings_tab(
                                            AiSettingsTab::Custom,
                                            window,
                                            cx,
                                        )
                                    }))
                                    .build(p),
                                ),
                        ),
                )
                .child(
                    row()
                        .justify_between()
                        .gap(px(10.))
                        .child(
                            text(
                                i18n::tr(
                                    "不登录也可免费用离线「本地指南」",
                                    "Offline Local Guide is always free without signing in",
                                ),
                                12.,
                                p.text_3,
                            )
                            .flex_1()
                            .min_w_0(),
                        )
                        .child(
                            button("ai-cloud-close", i18n::tr("关闭", "Close"))
                                .height(34.)
                                .on_click(cx.listener(|this, _, window, cx| {
                                    this.close_dialog(window, cx)
                                }))
                                .build(p),
                        ),
                );
        }

        let quota = self.sync_session.as_ref().and_then(|s| s.ai_quota.as_ref());
        let email = self.settings.sync.email.clone();
        let server_url = self.settings.sync.server_url.clone();

        // 服务端明确未开启云端 AI 中转
        if let Some(q) = quota
            && !q.enabled
        {
            return col()
                .gap(px(14.))
                .child(
                    col()
                        .items_center()
                        .px(px(20.))
                        .py(px(22.))
                        .gap(px(10.))
                        .rounded(px(11.))
                        .bg(rgb(p.tile))
                        .border_1()
                        .border_color(rgb(p.tile_line))
                        .child(tint_box(p, "cloud", 42., "blue"))
                        .child(
                            text(
                                i18n::tr(
                                    "当前同步服务器未开启云端 AI 中转",
                                    "Cloud AI relay is not enabled on this server",
                                ),
                                14.5,
                                p.text,
                            )
                            .font_weight(FontWeight::SEMIBOLD),
                        )
                        .child(
                            text(
                                match i18n::live() {
                                    Lang::ZhCn => format!(
                                        "服务器 {server_url} 当前只启用了加密云同步。管理员可在服务端配置 AI_UPSTREAM_URL 与 AI_UPSTREAM_KEY 环境变量开启云端 AI。"
                                    ),
                                    Lang::En => format!(
                                        "Server {server_url} currently only has encrypted cloud sync enabled. Ask your admin to set AI_UPSTREAM_URL and AI_UPSTREAM_KEY to enable Cloud AI."
                                    ),
                                },
                                12.,
                                p.text_2,
                            )
                            .max_w(px(410.))
                            .text_center(),
                        )
                        .child(
                            row()
                                .gap(px(10.))
                                .mt(px(4.))
                                .child(
                                    button(
                                        "ai-cloud-refresh-off",
                                        i18n::tr("重新检测", "Check Again"),
                                    )
                                    .icon("refresh-cw")
                                    .height(32.)
                                    .on_click(cx.listener(|this, _, window, cx| {
                                        this.refresh_cloud_ai_quota(window, cx)
                                    }))
                                    .build(p),
                                )
                                .child(
                                    button(
                                        "ai-go-custom-off",
                                        i18n::tr("改配自定义模型", "Use Custom Model"),
                                    )
                                    .icon("globe")
                                    .primary()
                                    .height(32.)
                                    .on_click(cx.listener(|this, _, window, cx| {
                                        this.pick_ai_settings_tab(
                                            AiSettingsTab::Custom,
                                            window,
                                            cx,
                                        )
                                    }))
                                    .build(p),
                                ),
                        ),
                )
                .children(problem(p, &modal.cloud_error))
                .child(
                    row()
                        .justify_between()
                        .gap(px(10.))
                        .child(
                            text(
                                i18n::tr(
                                    "也可以免费使用离线「本地指南」",
                                    "You can also use the free offline Local Guide",
                                ),
                                12.,
                                p.text_3,
                            )
                            .flex_1()
                            .min_w_0(),
                        )
                        .child(
                            button("ai-cloud-close", i18n::tr("关闭", "Close"))
                                .height(34.)
                                .on_click(cx.listener(|this, _, window, cx| {
                                    this.close_dialog(window, cx)
                                }))
                                .build(p),
                        ),
                );
        }

        // 首次打开且尚未拿到快照时的加载态 / 网络报错态
        let Some(q) = quota else {
            return col()
                .gap(px(14.))
                .child(
                    col()
                        .items_center()
                        .px(px(20.))
                        .py(px(26.))
                        .gap(px(10.))
                        .rounded(px(11.))
                        .bg(rgb(p.tile))
                        .border_1()
                        .border_color(rgb(p.tile_line))
                        .when(modal.cloud_loading, |this| {
                            this.child(Spinner::new()).child(text(
                                i18n::tr(
                                    "正在向同步服务器查询云端 AI 额度…",
                                    "Fetching Cloud AI quota from sync server…",
                                ),
                                13.,
                                p.text_2,
                            ))
                        })
                        .when(!modal.cloud_loading, |this| {
                            this.child(icon("triangle-alert", 28., p.warn_text))
                                .child(
                                    text(
                                        i18n::tr(
                                            "暂时没读到云端 AI 额度",
                                            "Could not load Cloud AI quota",
                                        ),
                                        14.,
                                        p.text,
                                    )
                                    .font_weight(FontWeight::SEMIBOLD),
                                )
                                .child(
                                    row()
                                        .gap(px(8.))
                                        .child(
                                            button(
                                                "ai-cloud-retry",
                                                i18n::tr("重试查询", "Retry"),
                                            )
                                            .icon("refresh-cw")
                                            .primary()
                                            .height(32.)
                                            .on_click(cx.listener(|this, _, window, cx| {
                                                this.refresh_cloud_ai_quota(window, cx)
                                            }))
                                            .build(p),
                                        )
                                        .child(
                                            button(
                                                "ai-cloud-relogin",
                                                i18n::tr("去个人中心", "Open Account"),
                                            )
                                            .icon("user")
                                            .height(32.)
                                            .on_click(cx.listener(|this, _, window, cx| {
                                                this.dialog = None;
                                                this.open_account(window, cx);
                                            }))
                                            .build(p),
                                        ),
                                )
                        }),
                )
                .children(problem(p, &modal.cloud_error))
                .child(
                    row()
                        .justify_between()
                        .gap(px(10.))
                        .child(
                            text(
                                match i18n::live() {
                                    Lang::ZhCn => format!("当前账号：{email}"),
                                    Lang::En => format!("Account: {email}"),
                                },
                                12.,
                                p.text_3,
                            )
                            .flex_1()
                            .min_w_0()
                            .truncate(),
                        )
                        .child(
                            button("ai-cloud-close", i18n::tr("关闭", "Close"))
                                .height(34.)
                                .on_click(cx.listener(|this, _, window, cx| {
                                    this.close_dialog(window, cx)
                                }))
                                .build(p),
                        ),
                );
        };

        let exhausted = q.quota_remaining == 0;
        let ratio = if q.quota_limit == 0 {
            0.0
        } else {
            (q.quota_remaining as f32 / q.quota_limit as f32).clamp(0.0, 1.0)
        };
        let bar_color = if exhausted {
            p.danger
        } else if ratio <= 0.15 {
            p.warn_text
        } else {
            p.primary
        };
        let selected_model = q.active_model(&modal.cloud_model);
        let hover = p.active;

        let refresh_btn = if modal.cloud_loading {
            row()
                .flex_none()
                .h(px(28.))
                .px(px(10.))
                .gap(px(5.))
                .rounded(px(7.))
                .bg(rgb(p.control))
                .border_1()
                .border_color(rgb(p.control_line))
                .child(Spinner::new().small())
                .child(text(i18n::tr("刷新中", "Refreshing"), 12., p.text_2))
                .into_any_element()
        } else {
            button("ai-cloud-refresh", i18n::tr("刷新", "Refresh"))
                .icon("refresh-cw")
                .height(28.)
                .on_click(cx.listener(|this, _, window, cx| this.refresh_cloud_ai_quota(window, cx)))
                .build(p)
                .into_any_element()
        };

        // 额度已用完态（清晰红色条 + 管理员 CLI 扩容提示 + 快捷切换）
        if exhausted {
            return col()
                .gap(px(13.))
                .child(
                    col()
                        .p(px(14.))
                        .gap(px(10.))
                        .rounded(px(11.))
                        .bg(rgb(p.tile))
                        .border_1()
                        .border_color(rgb(p.tile_line))
                        .child(
                            row()
                                .justify_between()
                                .child(
                                    row()
                                        .gap(px(8.))
                                        .child(icon("cloud", 16., p.danger))
                                        .child(
                                            text(email, 13.5, p.text)
                                                .font_weight(FontWeight::SEMIBOLD),
                                        ),
                                )
                                .child(
                                    row()
                                        .flex_none()
                                        .h(px(21.))
                                        .px(px(8.))
                                        .rounded_full()
                                        .bg(rgb(p.danger_soft))
                                        .child(
                                            text(
                                                i18n::tr("额度已用完", "Quota exhausted"),
                                                11.,
                                                p.danger_text,
                                            )
                                            .font_weight(FontWeight::MEDIUM),
                                        ),
                                ),
                        )
                        .child(
                            row()
                                .justify_between()
                                .items_baseline()
                                .child(
                                    row()
                                        .gap(px(6.))
                                        .items_baseline()
                                        .child(
                                            text("0", 24., p.danger_text)
                                                .font_weight(FontWeight::BOLD),
                                        )
                                        .child(text(
                                            match i18n::live() {
                                                Lang::ZhCn => format!("/ {} 次剩余", q.quota_limit),
                                                Lang::En => format!("/ {} remaining", q.quota_limit),
                                            },
                                            12.5,
                                            p.text_3,
                                        )),
                                )
                                .child(text(
                                    match i18n::live() {
                                        Lang::ZhCn => format!(
                                            "累计消耗 {} tokens",
                                            format_tokens_compact(q.tokens_used)
                                        ),
                                        Lang::En => format!(
                                            "{} tokens used total",
                                            format_tokens_compact(q.tokens_used)
                                        ),
                                    },
                                    12.,
                                    p.text_3,
                                )),
                        )
                        .child(
                            div()
                                .w_full()
                                .h(px(7.))
                                .rounded_full()
                                .bg(rgb(p.danger)),
                        )
                        .child(
                            row()
                                .items_start()
                                .px(px(10.))
                                .py(px(8.))
                                .gap(px(7.))
                                .rounded(px(8.))
                                .bg(rgb(p.danger_soft))
                                .child(icon("triangle-alert", 14., p.danger).mt(px(1.)))
                                .child(
                                    text(
                                        i18n::tr(
                                            "云端 AI 额度已用完。管理员可在服务端执行 violetterm-server quota set 增加额度，或立即切换免费本地指南 / 自带 API Key。",
                                            "Cloud AI quota exhausted. Your admin can run `violetterm-server quota set` on the server to raise the limit, or switch to the free Local Guide or a Custom Model.",
                                        ),
                                        12.,
                                        p.danger_text,
                                    )
                                    .flex_1()
                                    .min_w_0(),
                                ),
                        ),
                )
                .children(problem(p, &modal.cloud_error))
                .children(problem(p, &modal.error))
                .child(
                    row()
                        .justify_between()
                        .gap(px(8.))
                        .child(
                            row()
                                .gap(px(8.))
                                .child(
                                    button(
                                        "ai-exhausted-local",
                                        i18n::tr("切回本地指南", "Switch to Local Guide"),
                                    )
                                    .icon("book-open")
                                    .height(34.)
                                    .on_click(cx.listener(|this, _, window, cx| {
                                        this.switch_ai_mode(AiMode::Local, window, cx);
                                        this.close_dialog(window, cx);
                                    }))
                                    .build(p),
                                )
                                .child(
                                    button(
                                        "ai-exhausted-custom",
                                        i18n::tr("配自定义模型", "Use Custom Model"),
                                    )
                                    .icon("globe")
                                    .height(34.)
                                    .on_click(cx.listener(|this, _, window, cx| {
                                        this.pick_ai_settings_tab(
                                            AiSettingsTab::Custom,
                                            window,
                                            cx,
                                        )
                                    }))
                                    .build(p),
                                ),
                        )
                        .child(refresh_btn),
                );
        }

        // 正常可用态（额度进度条 + 可选模型胶囊 + 最近消耗明细 + 主机概况开关 + 保存启用）
        let model_pills = row()
            .flex_wrap()
            .gap(px(8.))
            .children(q.models.iter().enumerate().map(|(i, m)| {
                let on = *m == selected_model;
                let m_pick = m.clone();
                let label = if i == 0 {
                    match i18n::live() {
                        Lang::ZhCn => format!("{m}（推荐）"),
                        Lang::En => format!("{m} (Recommended)"),
                    }
                } else {
                    m.clone()
                };
                row()
                    .id(("ai-cloud-model", i))
                    .h(px(28.))
                    .px(px(11.))
                    .gap(px(5.))
                    .rounded(px(7.))
                    .border_1()
                    .cursor_pointer()
                    .map(|this| {
                        if on {
                            this.bg(rgb(p.active)).border_color(rgb(p.primary))
                        } else {
                            this.bg(rgb(p.control))
                                .border_color(rgb(p.control_line))
                                .hover(move |s| s.bg(rgb(hover)))
                        }
                    })
                    .child(icon("sparkles", 12.5, if on { p.primary } else { p.text_2 }))
                    .child(
                        text(label, 12., if on { p.primary } else { p.text_2 })
                            .font_weight(FontWeight::MEDIUM),
                    )
                    .on_click(cx.listener(move |this, _, _, cx| {
                        this.select_cloud_model(m_pick.clone(), cx)
                    }))
            }));

        let usage_box: AnyElement = if q.recent.is_empty() {
            row()
                .px(px(12.))
                .py(px(10.))
                .rounded(px(9.))
                .bg(rgb(p.card))
                .border_1()
                .border_color(rgb(p.line))
                .child(text(
                    i18n::tr(
                        "暂无云端 AI 使用记录，启用后发起提问会实时显示明细。",
                        "No Cloud AI usage yet. Requests will appear here in real time once enabled.",
                    ),
                    12.,
                    p.text_3,
                ))
                .into_any_element()
        } else {
            let shown = q.recent.iter().take(4);
            col()
                .rounded(px(9.))
                .overflow_hidden()
                .bg(rgb(p.card))
                .border_1()
                .border_color(rgb(p.line))
                .children(shown.enumerate().map(|(i, item)| {
                    row()
                        .px(px(11.))
                        .py(px(7.))
                        .gap(px(10.))
                        .when(i > 0, |this| this.border_t_1().border_color(rgb(p.line)))
                        .child(
                            text(format_usage_time(item.created_at), 11.5, p.text_3)
                                .w(px(88.))
                                .flex_none(),
                        )
                        .child(
                            text(item.model.clone(), 11.5, p.text)
                                .font_family(MONO)
                                .flex_1()
                                .min_w_0()
                                .truncate(),
                        )
                        .child(
                            text(format!("{} tokens", format_tokens(item.total_tokens)), 11.5, p.text_3)
                                .flex_none(),
                        )
                        .child(
                            text(
                                match i18n::live() {
                                    Lang::ZhCn => format!("-{} 次", item.quota_cost.max(1)),
                                    Lang::En => format!("-{} req", item.quota_cost.max(1)),
                                },
                                12.,
                                p.text_2,
                            )
                            .font_weight(FontWeight::SEMIBOLD)
                            .flex_none(),
                        )
                }))
                .into_any_element()
        };

        col()
            .gap(px(12.))
            .child(
                col()
                    .p(px(14.))
                    .gap(px(10.))
                    .rounded(px(11.))
                    .bg(rgb(p.tile))
                    .border_1()
                    .border_color(rgb(p.tile_line))
                    .child(
                        row()
                            .justify_between()
                            .gap(px(10.))
                            .child(
                                row()
                                    .flex_1()
                                    .min_w_0()
                                    .gap(px(8.))
                                    .child(icon("cloud", 16., p.primary))
                                    .child(
                                        text(email, 13.5, p.text)
                                            .font_weight(FontWeight::SEMIBOLD)
                                            .truncate(),
                                    )
                                    .child(
                                        row()
                                            .flex_none()
                                            .h(px(21.))
                                            .px(px(8.))
                                            .gap(px(4.))
                                            .rounded_full()
                                            .bg(rgb(p.ok_soft))
                                            .child(icon("circle-check", 11., p.ok_text))
                                            .child(
                                                text(
                                                    i18n::tr("免配 API Key", "No API key needed"),
                                                    11.,
                                                    p.ok_text,
                                                )
                                                .font_weight(FontWeight::MEDIUM),
                                            ),
                                    ),
                            )
                            .child(refresh_btn),
                    )
                    .child(
                        row()
                            .justify_between()
                            .items_baseline()
                            .child(
                                row()
                                    .gap(px(7.))
                                    .items_baseline()
                                    .child(
                                        text(q.quota_remaining.to_string(), 24., p.text)
                                            .font_weight(FontWeight::BOLD),
                                    )
                                    .child(text(
                                        match i18n::live() {
                                            Lang::ZhCn => format!("/ {} 次剩余", q.quota_limit),
                                            Lang::En => format!("/ {} remaining", q.quota_limit),
                                        },
                                        12.5,
                                        p.text_3,
                                    )),
                            )
                            .child(text(
                                match i18n::live() {
                                    Lang::ZhCn => format!(
                                        "已用 {} 次 · 累计 {} tokens",
                                        q.quota_used,
                                        format_tokens_compact(q.tokens_used)
                                    ),
                                    Lang::En => format!(
                                        "{} used · {} tokens total",
                                        q.quota_used,
                                        format_tokens_compact(q.tokens_used)
                                    ),
                                },
                                12.,
                                p.text_3,
                            )),
                    )
                    .child(
                        div()
                            .w_full()
                            .h(px(7.))
                            .rounded_full()
                            .bg(rgb(p.field_line))
                            .overflow_hidden()
                            .child(
                                div()
                                    .h_full()
                                    .w(gpui::relative(ratio))
                                    .rounded_full()
                                    .bg(rgb(bar_color)),
                            ),
                    )
                    .when(!q.models.is_empty(), |this| {
                        this.child(
                            col()
                                .gap(px(6.))
                                .pt(px(2.))
                                .child(text(
                                    i18n::tr("选择服务端提供的模型", "Choose a server-provided model"),
                                    11.5,
                                    p.text_3,
                                ))
                                .child(model_pills),
                        )
                    })
                    .child(
                        row()
                            .px(px(9.))
                            .py(px(7.))
                            .gap(px(6.))
                            .rounded(px(8.))
                            .bg(rgb(p.card))
                            .border_1()
                            .border_color(rgb(p.line))
                            .child(icon("shield-check", 14., p.ok))
                            .child(
                                text(
                                    match i18n::live() {
                                        Lang::ZhCn => format!(
                                            "经你自建同步服务器中转（{server_url}），无需在本机填 API Key。"
                                        ),
                                        Lang::En => format!(
                                            "Relayed through your sync server ({server_url}) — no local API key required."
                                        ),
                                    },
                                    11.5,
                                    p.text_2,
                                )
                                .flex_1()
                                .min_w_0(),
                            ),
                    ),
            )
            .child(
                col()
                    .gap(px(6.))
                    .child(
                        row()
                            .justify_between()
                            .gap(px(8.))
                            .child(
                                text(i18n::tr("最近消耗明细", "Recent Usage"), 12.5, p.text)
                                    .font_weight(FontWeight::SEMIBOLD),
                            )
                            .child(text(
                                i18n::tr(
                                    "管理员可通过 server CLI 随时调整额度",
                                    "Admins can adjust quota via server CLI",
                                ),
                                11.5,
                                p.text_3,
                            )),
                    )
                    .child(usage_box),
            )
            .child(
                row()
                    .px(px(14.))
                    .py(px(10.))
                    .gap(px(12.))
                    .items_start()
                    .rounded(px(10.))
                    .bg(rgb(p.tile))
                    .border_1()
                    .border_color(rgb(p.tile_line))
                    .child(
                        col()
                            .flex_1()
                            .min_w_0()
                            .gap(px(2.))
                            .child(
                                text(
                                    i18n::tr("默认附带主机概况", "Attach host context by default"),
                                    13.,
                                    p.text,
                                )
                                .font_weight(FontWeight::MEDIUM),
                            )
                            .child(text(copy::get().ai_ctx_desc, 11.5, p.text_3)),
                    )
                    .child(
                        Switch::new("ai-cloud-default-ctx")
                            .checked(modal.include_context)
                            .on_click(cx.listener(|this, on: &bool, _, cx| {
                                if let Some(Dialog::AiSettings(modal)) = &mut this.dialog
                                    && !modal.saving
                                {
                                    modal.include_context = *on;
                                    cx.notify();
                                }
                            })),
                    ),
            )
            .children(problem(p, &modal.cloud_error))
            .children(problem(p, &modal.error))
            .child(
                row()
                    .justify_between()
                    .gap(px(10.))
                    .pt(px(2.))
                    .child(
                        row()
                            .id("ai-cloud-goto-account")
                            .px(px(6.))
                            .py(px(3.))
                            .rounded(px(6.))
                            .cursor_pointer()
                            .hover({
                                let hover = p.active;
                                move |s| s.bg(rgb(hover))
                            })
                            .child(
                                text(
                                    i18n::tr("去个人中心管理账号", "Manage Account"),
                                    12.5,
                                    p.primary,
                                )
                                .font_weight(FontWeight::MEDIUM),
                            )
                            .on_click(cx.listener(|this, _, window, cx| {
                                this.dialog = None;
                                this.open_account(window, cx);
                            })),
                    )
                    .child(
                        row()
                            .flex_none()
                            .gap(px(10.))
                            .child(
                                button("ai-cancel", i18n::tr("取消", "Cancel"))
                                    .height(34.)
                                    .on_click(cx.listener(|this, _, window, cx| {
                                        this.close_dialog(window, cx)
                                    }))
                                    .build(p),
                            )
                            .child(
                                button(
                                    "ai-save-cloud",
                                    i18n::tr("保存并启用云端 AI", "Save & Enable Cloud AI"),
                                )
                                .icon("cloud")
                                .primary()
                                .height(34.)
                                .on_click(cx.listener(|this, _, window, cx| {
                                    this.save_ai_settings(window, cx)
                                }))
                                .build(p),
                            ),
                    ),
            )
    }
}

fn infer_provider_name(current: &str, norm_url: &str) -> String {
    if let Some(preset) = PRESETS
        .iter()
        .find(|p| normalize_ai_url(p.base_url) == norm_url)
    {
        return preset.display_name().to_string();
    }
    let cur = current.trim();
    if !cur.is_empty()
        && !PRESETS.iter().any(|p| p.matches_name(cur))
        && !ai::is_default_provider_name(cur)
    {
        return cur.to_string();
    }
    if ai::is_loopback_url(norm_url) {
        i18n::tr("本机模型", "Local Model").to_string()
    } else {
        i18n::tr("自定义模型", "Custom Model").to_string()
    }
}
