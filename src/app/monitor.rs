//! 深度监控页：概览（CPU / 内存+Swap / 多网卡 / 磁盘+IO）、进程与端口、Docker 容器与日志、NVIDIA GPU。
//! 概览复用单条长连接 3 秒读 `/proc`，切到终端仍保留最近 5 分钟曲线；
//! 进程端口 / Docker / GPU 仅在监控页可见且选中对应子页签时按需轮询，切走、断开或探测不到即刻停表。

use super::*;
use crate::{
    copy,
    i18n::{self, Lang},
    monitor::{
        self, Disk, DockerAction, DockerContainer, DockerProbe, EVERY, GpuDevice, GpuProbe,
        KillSignal, ListeningPort, News, ProcSort, ProcessInfo, ProcsPortsSnapshot, Reading,
        Trouble, Usage,
    },
    ssh::Link,
    theme::{self, Palette},
};
use files::{amount, size};
use gpui::{
    AnyElement, Bounds, Div, EventEmitter, FontWeight, LineCap, LineJoin, PathBuilder, PathStyle,
    Pixels, StrokeOptions, TextAlign, TextRun, canvas, fill, point, rgba, size as area,
};
use gpui_component::{
    Sizable as _,
    input::{Input, InputEvent, InputState},
    spinner::Spinner,
};
use std::collections::{HashSet, VecDeque};

/// 丢弃时自动 abort 后台 Tokio 任务，防止快速切页签遗留未关闭的 SSH 通道耗尽 MaxSessions。
struct AbortOnDrop<T>(tokio::task::JoinHandle<T>);
impl<T> Drop for AbortOnDrop<T> {
    fn drop(&mut self) {
        self.0.abort();
    }
}
impl<T> AbortOnDrop<T> {
    async fn join(mut self) -> Result<T, tokio::task::JoinError> {
        (&mut self.0).await
    }
}

/// 图上画多长时间，单位秒。
const SPAN: f64 = 300.;
/// 磁盘用到百分之几就提醒。
const NEARLY_FULL: u8 = 80;
/// 读着读着没回应了，自己再试几次。
const RETRIES: usize = 3;
/// 两次相隔超过这么多秒，曲线就断开，中间那段没读到，不能连成直线。
const GAP: f64 = 15.;
/// 深层轮询间隔。
const DEEP_EVERY_PROCS_GPU: Duration = Duration::from_secs(3);
const DEEP_EVERY_DOCKER: Duration = Duration::from_secs(4);

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(super) enum MonitorSubTab {
    #[default]
    Overview,
    ProcessesPorts,
    Docker,
    Gpu,
}

#[derive(Clone, Debug)]
pub(super) enum MonitorWish {
    OpenContainerShell { id: String, name: String },
}

#[derive(Clone, Debug)]
struct KillModal {
    pid: u32,
    user: String,
    command: String,
    signal: KillSignal,
    busy: bool,
    error: Option<String>,
}

#[derive(Clone, Debug)]
struct DockerModal {
    id: String,
    short_id: String,
    name: String,
    action: DockerAction,
    busy: bool,
    error: Option<String>,
}

/// 曲线上的一个点。时间用服务器的开机秒数，网络慢也不会把图拉歪。
struct Dot {
    at: f64,
    cpu: Option<f32>,
    memory: f32,
    speed: Option<[u64; 2]>,
    /// 各网卡速度快照，切下拉时立刻能画过去 5 分钟。
    net_speeds: Vec<(String, [u64; 2])>,
}

pub(super) struct Monitor {
    /// 没连上时是 None。
    link: Option<Arc<Link>>,
    system: SharedString,
    now: Option<Reading>,
    past: VecDeque<Dot>,
    trouble: Option<Trouble>,
    /// 服务器没回应，正在自己重试，图上是旧的。
    stale: bool,
    watching: Option<Task<()>>,

    // 视图状态
    is_visible: bool,
    sub_tab: MonitorSubTab,
    selected_nic: Option<String>,
    nic_menu_open: bool,

    // 深层按需轮询状态
    deep_gen: u64,
    deep_task: Option<Task<()>>,
    deep_loading: bool,
    deep_error: Option<String>,

    // 进程与端口
    proc_sort: ProcSort,
    procs_snap: Option<ProcsPortsSnapshot>,
    kill_modal: Option<KillModal>,
    proc_filter: Option<Entity<InputState>>,
    port_filter: Option<Entity<InputState>>,

    // Docker 容器
    docker_state: Option<DockerProbe>,
    selected_container: Option<String>,
    docker_logs: Vec<String>,
    docker_logs_gen: u64,
    docker_logs_loading: bool,
    docker_logs_error: Option<String>,
    docker_action_busy: HashSet<String>,
    docker_modal: Option<DockerModal>,
    docker_log_filter: Option<Entity<InputState>>,

    // NVIDIA GPU
    gpu_state: Option<GpuProbe>,

    // 反馈提示
    toast: Option<(String, bool)>,
    modal_flag: std::rc::Rc<std::cell::Cell<bool>>,
    _input_subs: Vec<Subscription>,
}

impl EventEmitter<MonitorWish> for Monitor {}

impl Monitor {
    pub fn new() -> Self {
        Self {
            link: None,
            system: "".into(),
            now: None,
            past: VecDeque::new(),
            trouble: None,
            stale: false,
            watching: None,
            is_visible: false,
            sub_tab: MonitorSubTab::Overview,
            selected_nic: None,
            nic_menu_open: false,
            deep_gen: 0,
            deep_task: None,
            deep_loading: false,
            deep_error: None,
            proc_sort: ProcSort::Cpu,
            procs_snap: None,
            kill_modal: None,
            proc_filter: None,
            port_filter: None,
            docker_state: None,
            selected_container: None,
            docker_logs: Vec::new(),
            docker_logs_gen: 0,
            docker_logs_loading: false,
            docker_logs_error: None,
            docker_action_busy: HashSet::new(),
            docker_modal: None,
            docker_log_filter: None,
            gpu_state: None,
            toast: None,
            modal_flag: std::rc::Rc::new(std::cell::Cell::new(false)),
            _input_subs: Vec::new(),
        }
    }

    pub fn connected(&mut self, link: Arc<Link>) {
        if self
            .link
            .as_ref()
            .is_some_and(|cur| Arc::ptr_eq(cur, &link))
        {
            return;
        }
        self.link = Some(link);
    }

    /// 放手，连接才断得开。图留着给人看，深层轮询立刻停止。
    pub fn disconnected(&mut self) {
        self.link = None;
        self.watching = None;
        self.trouble = None;
        self.stale = false;
        self.nic_menu_open = false;
        self.kill_modal = None;
        self.docker_modal = None;
        self.sync_modal_flag();
        self.stop_deep_poll();
    }

    pub fn rtt_ms(&self) -> Option<u32> {
        self.now.as_ref().and_then(|r| r.rtt_ms)
    }

    pub fn swap(&self) -> Option<Usage> {
        self.now.as_ref().map(|r| r.swap)
    }

    pub fn disk_io(&self) -> Option<[u64; 2]> {
        self.now.as_ref().and_then(|r| r.disk_io)
    }

    pub fn is_deep_polling(&self) -> bool {
        self.deep_task.is_some()
    }

    /// 页面露出来了：还没开始读概览就开始，且若当前在深层子页签则恢复按需轮询。
    pub fn shown(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.is_visible = true;
        self.ensure_inputs(window, cx);
        if self.watching.is_none() && self.trouble.is_none() {
            self.start(cx);
        }
        if self.sub_tab != MonitorSubTab::Overview
            && self.deep_task.is_none()
            && !self.is_current_deep_absent()
        {
            self.start_deep_poll(cx);
        }
        cx.notify();
    }

    /// 页面不可见（切到终端/文件/首页/别的标签页）：概览后台继续保留曲线，深层轮询立刻停止。
    pub fn hidden(&mut self, cx: &mut Context<Self>) {
        if !self.is_visible && self.deep_task.is_none() && !self.nic_menu_open {
            return;
        }
        self.is_visible = false;
        self.nic_menu_open = false;
        self.stop_deep_poll();
        cx.notify();
    }

    pub fn modal_flag(&self) -> std::rc::Rc<std::cell::Cell<bool>> {
        self.modal_flag.clone()
    }

    fn sync_modal_flag(&self) {
        self.modal_flag
            .set(self.kill_modal.is_some() || self.docker_modal.is_some());
    }

    pub fn dismiss_modal(&mut self, cx: &mut Context<Self>) -> bool {
        if let Some(m) = &self.kill_modal {
            if !m.busy {
                self.kill_modal = None;
                self.sync_modal_flag();
                cx.notify();
            }
            return true;
        }
        if let Some(m) = &self.docker_modal {
            if !m.busy {
                self.docker_modal = None;
                self.sync_modal_flag();
                cx.notify();
            }
            return true;
        }
        if self.nic_menu_open {
            self.nic_menu_open = false;
            cx.notify();
            return true;
        }
        false
    }

    fn stop_deep_poll(&mut self) {
        self.deep_gen = self.deep_gen.wrapping_add(1);
        self.docker_logs_gen = self.docker_logs_gen.wrapping_add(1);
        self.deep_task = None;
        self.deep_loading = false;
        self.docker_logs_loading = false;
    }

    fn is_current_deep_absent(&self) -> bool {
        match self.sub_tab {
            MonitorSubTab::Overview => false,
            MonitorSubTab::ProcessesPorts => false,
            MonitorSubTab::Docker => matches!(
                self.docker_state,
                Some(DockerProbe::NotInstalled | DockerProbe::Unavailable(_))
            ),
            MonitorSubTab::Gpu => matches!(self.gpu_state, Some(GpuProbe::NotAvailable)),
        }
    }

    fn ensure_inputs(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.proc_filter.is_some() {
            return;
        }
        let mk = |hint: &'static str, window: &mut Window, cx: &mut Context<Self>| {
            let e = cx.new(|cx| InputState::new(window, cx).placeholder(hint));
            let sub = cx.subscribe(&e, |_, _, ev: &InputEvent, cx| {
                if matches!(ev, InputEvent::Change) {
                    cx.notify();
                }
            });
            (e, sub)
        };
        let (pf, s1) = mk(
            i18n::tr("筛选 PID / 用户 / 命令…", "Filter PID / user / command…"),
            window,
            cx,
        );
        let (ptf, s2) = mk(
            i18n::tr("搜索 :端口 或进程名…", "Search :port or process…"),
            window,
            cx,
        );
        let (dlf, s3) = mk(
            i18n::tr("过滤日志关键词…", "Filter log keywords…"),
            window,
            cx,
        );
        self.proc_filter = Some(pf);
        self.port_filter = Some(ptf);
        self.docker_log_filter = Some(dlf);
        self._input_subs.extend([s1, s2, s3]);
    }

    pub fn refresh_placeholders(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(inp) = &self.proc_filter {
            let hint = i18n::tr("筛选 PID / 用户 / 命令…", "Filter PID / user / command…");
            inp.update(cx, |s, cx| s.set_placeholder(hint, window, cx));
        }
        if let Some(inp) = &self.port_filter {
            let hint = i18n::tr("搜索 :端口 或进程名…", "Search :port or process…");
            inp.update(cx, |s, cx| s.set_placeholder(hint, window, cx));
        }
        if let Some(inp) = &self.docker_log_filter {
            let hint = i18n::tr("过滤日志关键词…", "Filter log keywords…");
            inp.update(cx, |s, cx| s.set_placeholder(hint, window, cx));
        }
    }

    pub fn set_sub_tab(&mut self, tab: MonitorSubTab, cx: &mut Context<Self>) {
        if self.sub_tab == tab {
            return;
        }
        self.sub_tab = tab;
        self.nic_menu_open = false;
        self.toast = None;
        self.deep_error = None;
        self.stop_deep_poll();
        if tab != MonitorSubTab::Overview && self.is_visible && !self.is_current_deep_absent() {
            self.start_deep_poll(cx);
        }
        cx.notify();
    }

    fn force_refresh_deep(&mut self, cx: &mut Context<Self>) {
        self.toast = None;
        self.deep_error = None;
        if self.sub_tab == MonitorSubTab::Docker {
            self.docker_state = None;
        } else if self.sub_tab == MonitorSubTab::Gpu {
            self.gpu_state = None;
        }
        self.stop_deep_poll();
        if self.is_visible && self.sub_tab != MonitorSubTab::Overview && self.link.is_some() {
            self.start_deep_poll(cx);
        }
        cx.notify();
    }

    /// 动作成功后静默重拉当前深层数据，不清空列表以免整屏闪白。
    fn refresh_deep_silent(&mut self, cx: &mut Context<Self>) {
        self.stop_deep_poll();
        if self.is_visible && self.sub_tab != MonitorSubTab::Overview && self.link.is_some() {
            self.start_deep_poll(cx);
        }
        cx.notify();
    }

    fn start_deep_poll(&mut self, cx: &mut Context<Self>) {
        let Some(link) = self.link.clone() else {
            return;
        };
        let tab = self.sub_tab;
        if tab == MonitorSubTab::Overview {
            return;
        }
        self.deep_gen = self.deep_gen.wrapping_add(1);
        let poll_gen = self.deep_gen;
        self.deep_loading = true;
        self.deep_error = None;
        let every = match tab {
            MonitorSubTab::Docker => DEEP_EVERY_DOCKER,
            _ => DEEP_EVERY_PROCS_GPU,
        };
        self.deep_task = Some(cx.spawn(async move |this, cx| {
            loop {
                let keep_going = match tab {
                    MonitorSubTab::Overview => false,
                    MonitorSubTab::ProcessesPorts => {
                        let l = link.clone();
                        let res = AbortOnDrop(
                            crate::ssh::runtime()
                                .spawn(async move { monitor::probe_processes_and_ports(l).await }),
                        )
                        .join()
                        .await
                        .unwrap_or_else(|e| Err(e.to_string()));
                        this.update(cx, |this, cx| {
                            if this.deep_gen != poll_gen || !this.is_visible {
                                return false;
                            }
                            this.deep_loading = false;
                            match res {
                                Ok(snap) => {
                                    this.deep_error = None;
                                    this.procs_snap = Some(snap);
                                }
                                Err(err) => {
                                    this.deep_error = Some(err);
                                }
                            }
                            cx.notify();
                            true
                        })
                        .unwrap_or(false)
                    }
                    MonitorSubTab::Docker => {
                        let l = link.clone();
                        let res = AbortOnDrop(
                            crate::ssh::runtime()
                                .spawn(async move { monitor::probe_docker(l).await }),
                        )
                        .join()
                        .await
                        .unwrap_or_else(|e| Err(e.to_string()));
                        let selected: Result<Option<(String, u64)>, ()> = this
                            .update(cx, |this, cx| {
                                if this.deep_gen != poll_gen || !this.is_visible {
                                    return Err(());
                                }
                                this.deep_loading = false;
                                match res {
                                    Ok(DockerProbe::NotInstalled) => {
                                        this.docker_state = Some(DockerProbe::NotInstalled);
                                        this.selected_container = None;
                                        this.docker_logs.clear();
                                        this.docker_logs_loading = false;
                                        this.deep_task = None;
                                        cx.notify();
                                        return Err(());
                                    }
                                    Ok(DockerProbe::Unavailable(msg)) => {
                                        this.docker_state = Some(DockerProbe::Unavailable(msg));
                                        this.selected_container = None;
                                        this.docker_logs.clear();
                                        this.docker_logs_loading = false;
                                        this.deep_task = None;
                                        cx.notify();
                                        return Err(());
                                    }
                                    Ok(DockerProbe::Ready(list)) => {
                                        this.deep_error = None;
                                        let still = this.selected_container.as_ref().is_some_and(
                                            |sid| list.iter().any(|c| &c.id == sid),
                                        );
                                        if !still {
                                            this.selected_container =
                                                list.first().map(|c| c.id.clone());
                                            this.docker_logs.clear();
                                            this.docker_logs_loading = false;
                                        }
                                        let cur = this.selected_container.clone().map(|cid| {
                                            this.docker_logs_gen =
                                                this.docker_logs_gen.wrapping_add(1);
                                            (cid, this.docker_logs_gen)
                                        });
                                        this.docker_state = Some(DockerProbe::Ready(list));
                                        cx.notify();
                                        Ok(cur)
                                    }
                                    Err(err) => {
                                        this.deep_error = Some(err);
                                        cx.notify();
                                        Ok(None)
                                    }
                                }
                            })
                            .unwrap_or(Err(()));
                        match selected {
                            Err(()) => false,
                            Ok(Some((cid, logs_gen))) => {
                                let l2 = link.clone();
                                let cid_bg = cid.clone();
                                let logs_res = AbortOnDrop(
                                    crate::ssh::runtime().spawn(async move {
                                        monitor::fetch_docker_logs(l2, &cid_bg, 200).await
                                    }),
                                )
                                .join()
                                .await
                                .unwrap_or_else(|e| Err(e.to_string()));
                                this.update(cx, |this, cx| {
                                    if this.deep_gen != poll_gen || !this.is_visible {
                                        return false;
                                    }
                                    // 若在拉日志期间用户切到了别的容器，丢弃过期结果但继续轮询。
                                    if this.docker_logs_gen != logs_gen
                                        || this.selected_container.as_deref() != Some(cid.as_str())
                                    {
                                        return true;
                                    }
                                    this.docker_logs_loading = false;
                                    match logs_res {
                                        Ok(lines) => {
                                            this.docker_logs_error = None;
                                            this.docker_logs = lines;
                                        }
                                        Err(e) => {
                                            this.docker_logs_error = Some(e);
                                        }
                                    }
                                    cx.notify();
                                    true
                                })
                                .unwrap_or(false)
                            }
                            Ok(None) => true,
                        }
                    }
                    MonitorSubTab::Gpu => {
                        let l = link.clone();
                        let res = AbortOnDrop(
                            crate::ssh::runtime()
                                .spawn(async move { monitor::probe_nvidia_gpus(l).await }),
                        )
                        .join()
                        .await
                        .unwrap_or_else(|e| Err(e.to_string()));
                        this.update(cx, |this, cx| {
                            if this.deep_gen != poll_gen || !this.is_visible {
                                return false;
                            }
                            this.deep_loading = false;
                            match res {
                                Ok(GpuProbe::NotAvailable) => {
                                    this.gpu_state = Some(GpuProbe::NotAvailable);
                                    this.deep_task = None;
                                    cx.notify();
                                    return false;
                                }
                                Ok(GpuProbe::Ready(devs)) => {
                                    this.deep_error = None;
                                    this.gpu_state = Some(GpuProbe::Ready(devs));
                                }
                                Err(err) => {
                                    this.deep_error = Some(err);
                                }
                            }
                            cx.notify();
                            true
                        })
                        .unwrap_or(false)
                    }
                };
                if !keep_going {
                    return;
                }
                cx.background_executor().timer(every).await;
                let alive = this
                    .update(cx, |this, _| this.deep_gen == poll_gen && this.is_visible)
                    .unwrap_or(false);
                if !alive {
                    return;
                }
            }
        }));
    }

    fn fetch_selected_logs(&mut self, cid: String, cx: &mut Context<Self>) {
        let Some(link) = self.link.clone() else {
            return;
        };
        if self.selected_container.as_deref() != Some(cid.as_str()) {
            self.docker_logs.clear();
        }
        self.selected_container = Some(cid.clone());
        self.docker_logs_gen = self.docker_logs_gen.wrapping_add(1);
        let logs_gen = self.docker_logs_gen;
        self.docker_logs_loading = true;
        self.docker_logs_error = None;
        let poll_gen = self.deep_gen;
        cx.spawn(async move |this, cx| {
            let cid_bg = cid.clone();
            let res = AbortOnDrop(
                crate::ssh::runtime()
                    .spawn(async move { monitor::fetch_docker_logs(link, &cid_bg, 200).await }),
            )
            .join()
            .await
            .unwrap_or_else(|e| Err(e.to_string()));
            let _ = this.update(cx, |this, cx| {
                if this.deep_gen != poll_gen
                    || this.docker_logs_gen != logs_gen
                    || this.selected_container.as_deref() != Some(cid.as_str())
                {
                    return;
                }
                this.docker_logs_loading = false;
                match res {
                    Ok(lines) => {
                        this.docker_logs_error = None;
                        this.docker_logs = lines;
                    }
                    Err(e) => {
                        this.docker_logs_error = Some(e);
                    }
                }
                cx.notify();
            });
        })
        .detach();
        cx.notify();
    }

    fn confirm_kill_process(&mut self, cx: &mut Context<Self>) {
        let Some(modal) = &mut self.kill_modal else {
            return;
        };
        if modal.busy {
            return;
        }
        let Some(link) = self.link.clone() else {
            modal.error = Some(i18n::tr("连接已断开", "Connection closed").into());
            cx.notify();
            return;
        };
        let pid = modal.pid;
        let signal = modal.signal;
        modal.busy = true;
        modal.error = None;
        cx.notify();
        cx.spawn(async move |this, cx| {
            let res = crate::ssh::runtime()
                .spawn(async move { monitor::kill_remote_process(link, pid, signal).await })
                .await
                .unwrap_or_else(|e| Err(e.to_string()));
            let _ = this.update(cx, |this, cx| {
                match res {
                    Ok(()) => {
                        this.kill_modal = None;
                        this.sync_modal_flag();
                        this.toast = Some((
                            match i18n::live() {
                                Lang::ZhCn => format!("已向 PID {pid} 发送 {}", signal.label()),
                                Lang::En => format!("Sent {} to PID {pid}", signal.label()),
                            },
                            false,
                        ));
                        this.refresh_deep_silent(cx);
                    }
                    Err(e) => {
                        if let Some(m) = &mut this.kill_modal {
                            m.busy = false;
                            m.error = Some(e);
                        }
                    }
                }
                cx.notify();
            });
        })
        .detach();
    }

    fn run_docker_action(&mut self, cid: String, name: String, action: DockerAction, cx: &mut Context<Self>) {
        let Some(link) = self.link.clone() else {
            return;
        };
        if !self.docker_action_busy.insert(cid.clone()) {
            return;
        }
        self.toast = None;
        cx.notify();
        cx.spawn(async move |this, cx| {
            let cid_bg = cid.clone();
            let res = AbortOnDrop(
                crate::ssh::runtime().spawn(async move {
                    monitor::control_docker_container(link, &cid_bg, action).await
                }),
            )
            .join()
            .await
            .unwrap_or_else(|e| Err(e.to_string()));
            let _ = this.update(cx, |this, cx| {
                this.docker_action_busy.remove(&cid);
                match res {
                    Ok(()) => {
                        if this
                            .docker_modal
                            .as_ref()
                            .is_some_and(|m| m.id == cid && m.action == action)
                        {
                            this.docker_modal = None;
                            this.sync_modal_flag();
                        }
                        let verb = match action {
                            DockerAction::Start => i18n::tr("启动", "Started"),
                            DockerAction::Stop => i18n::tr("停止", "Stopped"),
                            DockerAction::Restart => i18n::tr("重启", "Restarted"),
                        };
                        this.toast = Some((format!("{verb}: {name}"), false));
                        this.refresh_deep_silent(cx);
                    }
                    Err(err) => {
                        if let Some(m) = &mut this.docker_modal
                            && m.id == cid
                            && m.action == action
                        {
                            m.busy = false;
                            m.error = Some(err.clone());
                        }
                        this.toast = Some((err, true));
                    }
                }
                cx.notify();
            });
        })
        .detach();
    }

    pub fn start(&mut self, cx: &mut Context<Self>) {
        let Some(link) = self.link.clone() else {
            return;
        };
        self.trouble = None;
        self.watching = Some(cx.spawn(async move |this, cx| {
            // 一次都没读到过的不重试，直接说。
            let mut left = 0;
            loop {
                let (tell, mut news) = ui_mpsc::unbounded();
                let watching = monitor::watch(link.clone(), tell);
                while let Some(news) = news.next().await {
                    if matches!(news, News::Reading(_)) {
                        left = RETRIES;
                    }
                    if this.update(cx, |this, cx| this.heard(news, cx)).is_err() {
                        return;
                    }
                }
                let why = watching.await.unwrap_or(Trouble::Lost);
                let again = why == Trouble::Silent && left > 0;
                let told = this.update(cx, |this, cx| {
                    this.stale = again;
                    if !again {
                        this.trouble = Some(why).filter(|why| *why != Trouble::Lost);
                        this.watching = None;
                        this.stop_deep_poll();
                    }
                    cx.notify();
                });
                if told.is_err() || !again {
                    return;
                }
                left -= 1;
                cx.background_executor().timer(EVERY).await;
            }
        }));
        cx.notify();
    }

    fn heard(&mut self, news: News, cx: &mut Context<Self>) {
        match news {
            News::System(name) => self.system = name.into(),
            News::Reading(now) => {
                self.stale = false;
                self.add(now)
            }
        }
        cx.notify();
    }

    fn add(&mut self, now: Reading) {
        // 时间倒着走，说明服务器重启过，前面的接不上了。
        if self.past.back().is_some_and(|last| last.at > now.uptime) {
            self.past.clear();
        }
        let net_speeds: Vec<(String, [u64; 2])> = now
            .nets
            .iter()
            .filter_map(|n| Some((n.name.clone(), n.speed?)))
            .collect();
        self.past.push_back(Dot {
            at: now.uptime,
            cpu: now.cpu,
            memory: now.memory.part(),
            speed: now.net.as_ref().and_then(|net| net.speed),
            net_speeds,
        });
        while self.past.front().is_some_and(|dot| now.uptime - dot.at > SPAN) {
            self.past.pop_front();
        }
        if let Some(sel) = &self.selected_nic
            && !now.nets.iter().any(|n| &n.name == sel)
        {
            self.selected_nic = None;
        }
        if now.nets.len() <= 1 {
            self.nic_menu_open = false;
        }
        self.now = Some(now);
    }

    pub fn trouble(&self) -> Option<Trouble> {
        self.trouble
    }

    /// 一条曲线：离现在多少秒、多高（0 到 1）。空着的地方断开。
    fn line(&self, height: impl Fn(&Dot) -> Option<f32>) -> Vec<Vec<(f32, f32)>> {
        let end = self.past.back().map_or(0., |dot| dot.at);
        let mut pieces = vec![Vec::new()];
        let mut before = end;
        for dot in &self.past {
            if dot.at - before > GAP {
                pieces.push(Vec::new());
            }
            before = dot.at;
            match height(dot) {
                Some(height) => {
                    let piece = pieces.last_mut().expect("至少有一段");
                    piece.push(((1. - (end - dot.at) / SPAN) as f32, height.clamp(0., 1.)));
                }
                None if pieces.last().is_some_and(Vec::is_empty) => {}
                None => pieces.push(Vec::new()),
            }
        }
        pieces.retain(|piece| !piece.is_empty());
        pieces
    }

    fn active_net_name<'a>(&'a self, now: &'a Reading) -> Option<&'a str> {
        if let Some(sel) = self.selected_nic.as_deref()
            && now.nets.iter().any(|n| n.name == sel)
        {
            return Some(sel);
        }
        now.net
            .as_ref()
            .map(|n| n.name.as_str())
            .or_else(|| now.nets.first().map(|n| n.name.as_str()))
    }

    fn cpu(&self, p: &'static Palette, now: &Reading) -> Div {
        let about = match i18n::live() {
            Lang::ZhCn => format!("{} 核 · 负载 {}", now.cores, now.load.join(" / ")),
            Lang::En => format!("{} cores · Load {}", now.cores, now.load.join(" / ")),
        };
        let line = Line { color: p.chart_cpu, filled: true, pieces: self.line(|dot| dot.cpu) };
        block(p, "cpu", "CPU", about, big(p, now.cpu)).child(chart(p, PERCENT.map(Into::into), vec![line]))
    }

    fn memory(&self, p: &'static Palette, now: &Reading) -> Div {
        let about = match i18n::live() {
            Lang::ZhCn => format!("已用 {}，共 {}", size(now.memory.used), size(now.memory.total)),
            Lang::En => format!("{} / {}", size(now.memory.used), size(now.memory.total)),
        };
        let pieces = self.line(|dot| Some(dot.memory));
        let line = Line { color: p.chart_mem, filled: true, pieces };
        let swap_bar = if now.swap.total > 0 {
            let pct = (now.swap.part().clamp(0., 1.) * 100.).round() as u8;
            row()
                .flex_none()
                .pt(px(6.))
                .gap(px(8.))
                .child(text("Swap", 11.5, p.text_2).flex_none().font_weight(FontWeight::MEDIUM))
                .child(
                    div()
                        .flex_1()
                        .h(px(5.))
                        .rounded(px(3.))
                        .overflow_hidden()
                        .bg(rgb(p.chart_track))
                        .child(
                            div()
                                .h_full()
                                .rounded(px(3.))
                                .w(gpui::relative(now.swap.part().clamp(0., 1.)))
                                .bg(rgb(if pct >= NEARLY_FULL { p.warn } else { p.chart_mem })),
                        ),
                )
                .child(text(amount(now.swap.used, now.swap.total), 11.5, p.text_3).flex_none())
                .child(text(format!("{pct}%"), 11.5, p.text_2).flex_none())
        } else {
            row()
                .flex_none()
                .pt(px(6.))
                .gap(px(8.))
                .child(text("Swap", 11.5, p.text_3).flex_none())
                .child(text(i18n::tr("未启用", "Disabled"), 11.5, p.text_3))
        };
        block(p, "memory-stick", i18n::tr("内存", "Memory"), about, big(p, Some(now.memory.part())))
            .child(chart(p, PERCENT.map(Into::into), vec![line]))
            .child(swap_bar)
    }

    fn network(&self, p: &'static Palette, now: &Reading, cx: &mut Context<Self>) -> Div {
        let active_name = self.active_net_name(now).map(str::to_string);
        let speed_of = |dot: &Dot| -> Option<[u64; 2]> {
            if let Some(ref name) = active_name
                && let Some((_, sp)) = dot.net_speeds.iter().find(|(n, _)| n == name)
            {
                return Some(*sp);
            }
            if active_name.as_deref() == now.net.as_ref().map(|n| n.name.as_str()) {
                return dot.speed;
            }
            None
        };
        let most = self.past.iter().filter_map(speed_of).flatten().max();
        let top = ceiling(most.unwrap_or(0));
        let line = |which: usize, color, filled| Line {
            color,
            filled,
            pieces: self.line(|dot| Some((speed_of(dot)?[which] as f64 / top as f64) as f32)),
        };
        let speed = active_name
            .as_deref()
            .and_then(|name| now.nets.iter().find(|n| n.name == name))
            .map(|n| n.speed)
            .unwrap_or_else(|| now.net.as_ref().and_then(|net| net.speed));
        let value = |label: &'static str, which: usize, color: u32| {
            let speed = speed.map_or("—".into(), |speed| format!("{}/s", size(speed[which])));
            row()
                .flex_none()
                .gap(px(6.))
                .child(div().w(px(12.)).h(px(3.)).rounded(px(2.)).bg(rgb(color)))
                .child(text(label, 12., p.text_2))
                .child(text(speed, 13., p.text).font_weight(FontWeight::SEMIBOLD))
        };
        let right = row()
            .flex_none()
            .gap(px(16.))
            .child(value(i18n::tr("收", "Rx"), 0, p.chart_rx))
            .child(value(i18n::tr("发", "Tx"), 1, p.chart_tx));
        let name = active_name
            .clone()
            .unwrap_or_else(|| i18n::tr("没找到网卡", "No NIC found").into());
        let has_multi = now.nets.len() > 1;
        let nic_selector: AnyElement = if has_multi {
            let hover = p.active;
            row()
                .id("nic-select-btn")
                .flex_none()
                .h(px(22.))
                .px(px(8.))
                .gap(px(4.))
                .rounded(px(6.))
                .bg(rgb(p.tile))
                .border_1()
                .border_color(rgb(if self.nic_menu_open { p.primary } else { p.line }))
                .cursor_pointer()
                .hover(move |s| s.bg(rgb(hover)))
                .child(text(name, 11.5, p.text).font_family(MONO))
                .child(icon("chevron-down", 12., p.text_2))
                .on_click(cx.listener(|this, _, _, cx| {
                    this.nic_menu_open = !this.nic_menu_open;
                    cx.notify();
                }))
                .into_any_element()
        } else {
            text(name, 12., p.text_3)
                .font_family(MONO)
                .flex_none()
                .into_any_element()
        };

        let menu_open = has_multi && self.nic_menu_open;
        let menu_items: Vec<AnyElement> = if menu_open {
            let cur_name = active_name.as_deref().unwrap_or("");
            now.nets
                .iter()
                .enumerate()
                .map(|(idx, n)| {
                    let is_sel = n.name == cur_name;
                    let pick_name = n.name.clone();
                    let sp_lbl = n
                        .speed
                        .map(|[rx, tx]| format!("↓ {}/s  ↑ {}/s", size(rx), size(tx)))
                        .unwrap_or_else(|| "—".into());
                    let hover = p.active;
                    row()
                        .id(("nic-opt", idx))
                        .w_full()
                        .h(px(30.))
                        .px(px(10.))
                        .gap(px(10.))
                        .rounded(px(6.))
                        .cursor_pointer()
                        .when(is_sel, |d| d.bg(rgb(p.active)))
                        .hover(move |s| s.bg(rgb(hover)))
                        .child(
                            text(n.name.clone(), 12., if is_sel { p.primary } else { p.text })
                                .font_family(MONO)
                                .font_weight(if is_sel {
                                    FontWeight::SEMIBOLD
                                } else {
                                    FontWeight::NORMAL
                                })
                                .flex_1()
                                .min_w_0()
                                .truncate(),
                        )
                        .child(text(sp_lbl, 11., p.text_3).flex_none())
                        .on_click(cx.listener(move |this, _, _, cx| {
                            this.selected_nic = Some(pick_name.clone());
                            this.nic_menu_open = false;
                            cx.notify();
                        }))
                        .into_any_element()
                })
                .collect()
        } else {
            Vec::new()
        };

        card(p)
            .relative()
            .flex_1()
            .min_w_0()
            .min_h_0()
            .pt(px(14.))
            .px(px(16.))
            .pb(px(12.))
            .child(
                row()
                    .flex_none()
                    .h(px(26.))
                    .gap(px(8.))
                    .child(icon("network", 17., p.text_2))
                    .child(
                        text(i18n::tr("网络", "Network"), 13.5, p.text)
                            .flex_none()
                            .font_weight(FontWeight::SEMIBOLD),
                    )
                    .child(nic_selector)
                    .child(div().flex_1().min_w_0())
                    .child(right),
            )
            .child(chart(
                p,
                [
                    format!("{}/s", round(top)).into(),
                    format!("{}/s", round(top / 2)).into(),
                    "0".into(),
                ],
                vec![line(0, p.chart_rx, true), line(1, p.chart_tx, false)],
            ))
            .when(menu_open, |d| {
                d.child(
                    div()
                        .id("nic-menu-backdrop")
                        .absolute()
                        .inset_0()
                        .on_click(cx.listener(|this, _, _, cx| {
                            this.nic_menu_open = false;
                            cx.notify();
                        })),
                )
                .child(
                    col()
                        .id("nic-menu-pop")
                        .absolute()
                        .top(px(44.))
                        .left(px(64.))
                        .w(px(270.))
                        .max_h(px(200.))
                        .overflow_y_scroll()
                        .p(px(5.))
                        .gap(px(2.))
                        .rounded(px(9.))
                        .bg(rgb(p.pop))
                        .border_1()
                        .border_color(rgb(p.line))
                        .shadow(shadow(p.shadow_menu, 4., 16.))
                        .children(menu_items),
                )
            })
    }

    fn disks(&self, p: &'static Palette, now: &Reading) -> Div {
        let about = match i18n::live() {
            Lang::ZhCn => format!("{} 个挂载点", now.disks.len()),
            Lang::En => {
                let n = now.disks.len();
                if n == 1 { "1 mount".into() } else { format!("{n} mounts") }
            }
        };
        let io_right: AnyElement = if let Some([r, w]) = now.disk_io {
            row()
                .flex_none()
                .h(px(22.))
                .px(px(8.))
                .gap(px(8.))
                .rounded(px(6.))
                .bg(rgb(p.tile))
                .child(
                    text(
                        format!(
                            "{} {}/s",
                            i18n::tr("读", "R"),
                            size(r)
                        ),
                        11.5,
                        p.text_2,
                    )
                    .font_weight(FontWeight::MEDIUM),
                )
                .child(
                    text(
                        format!(
                            "{} {}/s",
                            i18n::tr("写", "W"),
                            size(w)
                        ),
                        11.5,
                        p.text_2,
                    )
                    .font_weight(FontWeight::MEDIUM),
                )
                .into_any_element()
        } else {
            div().into_any_element()
        };
        block(p, "hard-drive", i18n::tr("磁盘", "Disks"), about, io_right).child(
            col()
                .id("disks")
                .flex_1()
                .min_h_0()
                .overflow_y_scroll()
                .pt(px(14.))
                .gap(px(18.))
                .children(now.disks.iter().map(|d| disk(p, d))),
        )
    }

    fn render_top_bar(&self, p: &'static Palette, cx: &mut Context<Self>) -> Div {
        let seg = |tab: MonitorSubTab, ic: &'static str, lbl: &'static str, id: &'static str| {
            let on = self.sub_tab == tab;
            let hover = p.active;
            row()
                .id(id)
                .flex_none()
                .h(px(28.))
                .px(px(10.))
                .gap(px(5.))
                .rounded(px(7.))
                .cursor_pointer()
                .map(|d| {
                    if on {
                        d.bg(rgb(p.card)).shadow(shadow(p.shadow_tab, 1., 4.))
                    } else {
                        d.hover(move |s| s.bg(rgb(hover)))
                    }
                })
                .child(icon(ic, 13.5, if on { p.primary } else { p.text_2 }))
                .child(
                    text(lbl, 12., if on { p.primary } else { p.text_2 })
                        .font_weight(if on { FontWeight::SEMIBOLD } else { FontWeight::MEDIUM }),
                )
                .on_click(cx.listener(move |this, _, _, cx| this.set_sub_tab(tab, cx)))
        };

        let rtt_pill: AnyElement = if let Some(ms) = self.rtt_ms() {
            let (bg, fg) = if ms < 80 {
                (p.ok_soft, p.ok_text)
            } else if ms < 200 {
                (p.warn_soft, p.warn_text)
            } else {
                (p.danger_soft, p.danger_text)
            };
            row()
                .flex_none()
                .h(px(22.))
                .px(px(8.))
                .gap(px(5.))
                .rounded(px(6.))
                .bg(rgb(bg))
                .child(div().size(px(6.)).rounded_full().bg(rgb(fg)))
                .child(text(format!("SSH RTT {ms} ms"), 11., fg).font_weight(FontWeight::MEDIUM))
                .into_any_element()
        } else {
            div().into_any_element()
        };

        let sys_about = self.now.as_ref().map_or_else(String::new, |now| match i18n::live() {
            Lang::ZhCn => format!("{} · 已运行 {}", self.system, lasted(now.uptime)),
            Lang::En => format!("{} · Up {}", self.system, lasted(now.uptime)),
        });

        let c = copy::get();
        let right_note = if self.sub_tab == MonitorSubTab::Overview {
            if self.stale {
                text(c.monitor_stale, 11.5, p.warn_text).flex_none()
            } else {
                text(c.monitor_note, 11.5, p.text_3).flex_none()
            }
        } else if self.deep_task.is_some() {
            text(
                i18n::tr("按需探测中 · 切走即停", "On-demand · stops on switch"),
                11.5,
                p.primary,
            )
            .flex_none()
        } else {
            text(
                i18n::tr("已停止轮询", "Polling stopped"),
                11.5,
                p.text_3,
            )
            .flex_none()
        };

        row()
            .flex_none()
            .h(px(46.))
            .px(px(2.))
            .gap(px(10.))
            .child(
                row()
                    .flex_none()
                    .p(px(3.))
                    .gap(px(2.))
                    .rounded(px(9.))
                    .bg(rgb(p.field))
                    .border_1()
                    .border_color(rgb(p.field_line))
                    .child(seg(MonitorSubTab::Overview, "gauge", i18n::tr("概览", "Overview"), "mon-tab-overview"))
                    .child(seg(
                        MonitorSubTab::ProcessesPorts,
                        "list-checks",
                        i18n::tr("进程与端口", "Procs & Ports"),
                        "mon-tab-procs",
                    ))
                    .child(seg(
                        MonitorSubTab::Docker,
                        "container",
                        i18n::tr("Docker 容器", "Docker"),
                        "mon-tab-docker",
                    ))
                    .child(seg(
                        MonitorSubTab::Gpu,
                        "microchip",
                        "NVIDIA GPU",
                        "mon-tab-gpu",
                    )),
            )
            .child(text(sys_about, 11.5, p.text_3).flex_1().min_w_0().truncate())
            .child(rtt_pill)
            .child(right_note)
            .when(self.sub_tab != MonitorSubTab::Overview, |d| {
                d.child(
                    clickable(p, icon_button(p, "mon-deep-refresh", "refresh-cw", 14.5))
                        .on_click(cx.listener(|this, _, _, cx| this.force_refresh_deep(cx))),
                )
            })
    }

    fn render_procs_ports(&self, p: &'static Palette, cx: &mut Context<Self>) -> Div {
        let Some(snap) = &self.procs_snap else {
            return col()
                .flex_1()
                .min_h_0()
                .items_center()
                .justify_center()
                .gap(px(8.))
                .when_some(self.deep_error.clone(), |d, err| {
                    d.child(icon("triangle-alert", 22., p.warn_text))
                        .child(text(err, 13., p.text_2))
                })
                .when(self.deep_error.is_none(), |d| {
                    d.child(
                        row()
                            .gap(px(8.))
                            .child(Spinner::new().small())
                            .child(text(
                                i18n::tr("正在读取进程与端口…", "Loading processes & ports…"),
                                13.,
                                p.text_2,
                            )),
                    )
                });
        };

        let proc_q = self
            .proc_filter
            .as_ref()
            .map(|e| e.read(cx).value().trim().to_ascii_lowercase())
            .unwrap_or_default();
        let port_q = self
            .port_filter
            .as_ref()
            .map(|e| e.read(cx).value().trim().to_ascii_lowercase())
            .unwrap_or_default();
        let port_q_clean = port_q.strip_prefix(':').unwrap_or(&port_q);

        let mut procs: Vec<&ProcessInfo> = snap
            .processes
            .iter()
            .filter(|pr| {
                proc_q.is_empty()
                    || pr.pid.to_string().contains(&proc_q)
                    || pr.user.to_ascii_lowercase().contains(&proc_q)
                    || pr.command.to_ascii_lowercase().contains(&proc_q)
            })
            .collect();
        match self.proc_sort {
            ProcSort::Cpu => procs.sort_by(|a, b| {
                b.cpu
                    .partial_cmp(&a.cpu)
                    .unwrap_or(std::cmp::Ordering::Equal)
                    .then_with(|| b.rss_kb.cmp(&a.rss_kb))
            }),
            ProcSort::Mem => procs.sort_by(|a, b| {
                b.mem
                    .partial_cmp(&a.mem)
                    .unwrap_or(std::cmp::Ordering::Equal)
                    .then_with(|| b.rss_kb.cmp(&a.rss_kb))
            }),
        }

        let ports: Vec<&ListeningPort> = snap
            .ports
            .iter()
            .filter(|pt| {
                port_q_clean.is_empty()
                    || pt.port.to_string().contains(port_q_clean)
                    || pt.process.to_ascii_lowercase().contains(port_q_clean)
                    || pt.addr.to_ascii_lowercase().contains(port_q_clean)
                    || pt.proto.contains(port_q_clean)
            })
            .collect();

        let sort_pill = |sort: ProcSort, lbl: &'static str, id: &'static str| {
            let on = self.proc_sort == sort;
            row()
                .id(id)
                .flex_none()
                .h(px(24.))
                .px(px(8.))
                .rounded(px(6.))
                .cursor_pointer()
                .bg(rgb(if on { p.active } else { p.tile }))
                .child(
                    text(lbl, 11., if on { p.primary } else { p.text_2 })
                        .font_weight(if on { FontWeight::SEMIBOLD } else { FontWeight::MEDIUM }),
                )
                .on_click(cx.listener(move |this, _, _, cx| {
                    this.proc_sort = sort;
                    cx.notify();
                }))
        };

        let left_card = card(p)
            .flex_basis(px(0.))
            .flex_grow(1.28)
            .flex_shrink_1()
            .min_w_0()
            .min_h_0()
            .p(px(12.))
            .gap(px(8.))
            .child(
                row()
                    .flex_none()
                    .gap(px(8.))
                    .child(icon("cpu", 15., p.text_2))
                    .child(
                        text(
                            match i18n::live() {
                                Lang::ZhCn => format!("进程（{}）", procs.len()),
                                Lang::En => format!("Processes ({})", procs.len()),
                            },
                            13.,
                            p.text,
                        )
                        .font_weight(FontWeight::SEMIBOLD)
                        .flex_none(),
                    )
                    .child(sort_pill(ProcSort::Cpu, "CPU%", "proc-sort-cpu"))
                    .child(sort_pill(ProcSort::Mem, i18n::tr("内存", "Mem"), "proc-sort-mem"))
                    .child(div().flex_1().min_w_0())
                    .when_some(self.proc_filter.clone(), |r, inp| {
                        r.child(div().w(px(180.)).child(Input::new(&inp).small()))
                    }),
            )
            .child(
                row()
                    .flex_none()
                    .h(px(24.))
                    .px(px(6.))
                    .gap(px(6.))
                    .border_b_1()
                    .border_color(rgb(p.line))
                    .child(text("PID", 11., p.text_3).w(px(54.)).flex_none())
                    .child(text(i18n::tr("用户", "User"), 11., p.text_3).w(px(66.)).flex_none())
                    .child(text("CPU", 11., p.text_3).w(px(46.)).text_right().flex_none())
                    .child(text(i18n::tr("内存", "Mem"), 11., p.text_3).w(px(72.)).pr(px(10.)).text_right().flex_none())
                    .child(text(i18n::tr("命令", "Command"), 11., p.text_3).flex_1().min_w_0())
                    .child(text(i18n::tr("操作", "Act"), 11., p.text_3).w(px(48.)).text_right().flex_none()),
            )
            .child(
                col()
                    .id("proc-list")
                    .flex_1()
                    .min_h_0()
                    .overflow_y_scroll()
                    .children(procs.into_iter().take(200).enumerate().map(|(i, pr)| {
                        let pid = pr.pid;
                        let protected = monitor::validate_kill_pid(pid).is_err();
                        let row_bg = if i % 2 == 1 { p.row_alt } else { p.card };
                        let mem_str = if pr.rss_kb > 0 {
                            size(pr.rss_kb.saturating_mul(1024))
                        } else if pr.mem > 0. {
                            format!("{:.1}%", pr.mem)
                        } else {
                            "—".into()
                        };
                        let user_c = pr.user.clone();
                        let cmd_c = pr.command.clone();
                        row()
                            .h(px(28.))
                            .px(px(6.))
                            .gap(px(6.))
                            .rounded(px(4.))
                            .bg(rgb(row_bg))
                            .child(
                                text(pid.to_string(), 11.5, p.text_2)
                                    .font_family(MONO)
                                    .w(px(54.))
                                    .flex_none(),
                            )
                            .child(
                                text(pr.user.clone(), 11.5, p.text_2)
                                    .w(px(66.))
                                    .flex_none()
                                    .truncate(),
                            )
                            .child(
                                text(
                                    format!("{:.1}%", pr.cpu),
                                    11.5,
                                    if pr.cpu >= 50. { p.warn_text } else { p.text },
                                )
                                .font_family(MONO)
                                .w(px(46.))
                                .text_right()
                                .flex_none(),
                            )
                            .child(
                                text(mem_str, 11.5, p.text_2)
                                    .font_family(MONO)
                                    .w(px(72.))
                                    .pr(px(10.))
                                    .text_right()
                                    .flex_none(),
                            )
                            .child(
                                text(pr.command.clone(), 11.5, p.text)
                                    .font_family(MONO)
                                    .flex_1()
                                    .min_w_0()
                                    .truncate(),
                            )
                            .child(
                                div().w(px(48.)).flex().justify_end().flex_none().child(
                                    if protected {
                                        row()
                                            .h(px(20.))
                                            .px(px(6.))
                                            .rounded(px(4.))
                                            .bg(rgb(p.badge))
                                            .child(icon("ban", 11., p.text_off))
                                            .into_any_element()
                                    } else {
                                        let hover = p.danger_soft;
                                        row()
                                            .id(("kill-proc", pid as usize))
                                            .h(px(20.))
                                            .px(px(6.))
                                            .rounded(px(4.))
                                            .cursor_pointer()
                                            .bg(rgb(p.tile))
                                            .hover(move |s| s.bg(rgb(hover)))
                                            .child(text(i18n::tr("结束", "Kill"), 10.5, p.danger_text))
                                            .on_click(cx.listener(move |this, _, _, cx| {
                                                this.kill_modal = Some(KillModal {
                                                    pid,
                                                    user: user_c.clone(),
                                                    command: cmd_c.clone(),
                                                    signal: KillSignal::Term,
                                                    busy: false,
                                                    error: None,
                                                });
                                                this.sync_modal_flag();
                                                cx.notify();
                                            }))
                                            .into_any_element()
                                    },
                                ),
                            )
                    })),
            );

        let right_card = card(p)
            .flex_basis(px(0.))
            .flex_grow(1.0)
            .flex_shrink_1()
            .min_w_0()
            .min_h_0()
            .p(px(12.))
            .gap(px(8.))
            .child(
                row()
                    .flex_none()
                    .gap(px(8.))
                    .child(icon("network", 15., p.text_2))
                    .child(
                        text(
                            match i18n::live() {
                                Lang::ZhCn => format!("监听端口（{}）", ports.len()),
                                Lang::En => format!("Listening Ports ({})", ports.len()),
                            },
                            13.,
                            p.text,
                        )
                        .font_weight(FontWeight::SEMIBOLD)
                        .flex_none(),
                    )
                    .child(
                        row()
                            .h(px(19.))
                            .px(px(6.))
                            .rounded(px(4.))
                            .bg(rgb(p.tile))
                            .child(text(snap.port_tool.clone(), 10.5, p.text_3).font_family(MONO)),
                    )
                    .child(div().flex_1().min_w_0())
                    .when_some(self.port_filter.clone(), |r, inp| {
                        r.child(div().w(px(170.)).child(Input::new(&inp).small()))
                    }),
            )
            .when(snap.has_hidden_pids, |d| {
                d.child(
                    row()
                        .flex_none()
                        .px(px(8.))
                        .py(px(5.))
                        .gap(px(6.))
                        .rounded(px(6.))
                        .bg(rgb(p.warn_soft))
                        .child(icon("triangle-alert", 13., p.warn_text))
                        .child(
                            text(
                                i18n::tr(
                                    "当前为非 root 用户，部分系统端口不显示所属 PID 与进程名",
                                    "Non-root user: some system ports hide PID/process name",
                                ),
                                11.,
                                p.warn_text,
                            )
                            .truncate(),
                        ),
                )
            })
            .child(
                row()
                    .flex_none()
                    .h(px(24.))
                    .px(px(6.))
                    .gap(px(6.))
                    .border_b_1()
                    .border_color(rgb(p.line))
                    .child(text(i18n::tr("协议", "Proto"), 11., p.text_3).w(px(44.)).flex_none())
                    .child(text(i18n::tr("地址:端口", "Address:Port"), 11., p.text_3).flex_1().min_w_0())
                    .child(text("PID", 11., p.text_3).w(px(54.)).text_right().flex_none())
                    .child(text(i18n::tr("进程", "Process"), 11., p.text_3).w(px(96.)).flex_none()),
            )
            .child(
                col()
                    .id("port-list")
                    .flex_1()
                    .min_h_0()
                    .overflow_y_scroll()
                    .when(ports.is_empty(), |d| {
                        d.child(
                            div().py(px(24.)).flex().justify_center().child(text(
                                i18n::tr("没有匹配的监听端口", "No matching listening ports"),
                                12.,
                                p.text_3,
                            )),
                        )
                    })
                    .children(ports.into_iter().enumerate().map(|(i, pt)| {
                        let row_bg = if i % 2 == 1 { p.row_alt } else { p.card };
                        let proto_col = if pt.proto.starts_with("tcp") { p.primary } else { p.ok_text };
                        row()
                            .h(px(28.))
                            .px(px(6.))
                            .gap(px(6.))
                            .rounded(px(4.))
                            .bg(rgb(row_bg))
                            .child(
                                text(pt.proto.to_ascii_uppercase(), 10.5, proto_col)
                                    .font_family(MONO)
                                    .font_weight(FontWeight::SEMIBOLD)
                                    .w(px(44.))
                                    .flex_none(),
                            )
                            .child(
                                text(format!("{}:{}", pt.addr, pt.port), 11.5, p.text)
                                    .font_family(MONO)
                                    .flex_1()
                                    .min_w_0()
                                    .truncate(),
                            )
                            .child(
                                text(
                                    pt.pid.map_or("—".into(), |v| v.to_string()),
                                    11.5,
                                    p.text_2,
                                )
                                .font_family(MONO)
                                .w(px(54.))
                                .text_right()
                                .flex_none(),
                            )
                            .child(
                                text(
                                    if pt.process.is_empty() {
                                        "—".into()
                                    } else {
                                        pt.process.clone()
                                    },
                                    11.5,
                                    p.text_2,
                                )
                                .font_family(MONO)
                                .w(px(96.))
                                .flex_none()
                                .truncate(),
                            )
                    })),
            );

        col()
            .flex_1()
            .min_h_0()
            .gap(px(8.))
            .when_some(self.toast.clone(), |d, (msg, is_err)| {
                d.child(toast_strip(p, msg, is_err))
            })
            .when_some(self.deep_error.clone(), |d, err| {
                d.child(toast_strip(p, err, true))
            })
            .child(
                div()
                    .flex()
                    .flex_1()
                    .w_full()
                    .min_w_0()
                    .min_h_0()
                    .gap(px(12.))
                    .child(left_card)
                    .child(right_card),
            )
    }

    fn render_docker(&self, p: &'static Palette, cx: &mut Context<Self>) -> Div {
        match &self.docker_state {
            None => {
                if let Some(err) = self.deep_error.clone() {
                    return empty_state_card(
                        p,
                        "triangle-alert",
                        i18n::tr("Docker 探测失败", "Docker probe failed"),
                        err,
                        i18n::tr("重试", "Retry"),
                        cx.listener(|this, _, _, cx| this.force_refresh_deep(cx)),
                    );
                }
                return col().flex_1().min_h_0().items_center().justify_center().child(
                    row()
                        .gap(px(8.))
                        .child(Spinner::new().small())
                        .child(text(
                            i18n::tr("正在探测 Docker 容器…", "Probing Docker containers…"),
                            13.,
                            p.text_2,
                        )),
                );
            }
            Some(DockerProbe::NotInstalled) => {
                return empty_state_card(
                    p,
                    "container",
                    i18n::tr("未检测到 Docker", "Docker not installed"),
                    i18n::tr(
                        "服务器上没有安装 docker 命令，深层轮询已自动停止。",
                        "docker CLI was not found on this server. Deep polling has stopped.",
                    )
                    .into(),
                    i18n::tr("重新探测", "Probe Again"),
                    cx.listener(|this, _, _, cx| this.force_refresh_deep(cx)),
                );
            }
            Some(DockerProbe::Unavailable(reason)) => {
                return empty_state_card(
                    p,
                    "triangle-alert",
                    i18n::tr("无法连接 Docker 服务", "Docker daemon unavailable"),
                    format!(
                        "{reason}\n{}",
                        i18n::tr("深层轮询已自动停止。", "Deep polling has stopped.")
                    ),
                    i18n::tr("重试", "Retry"),
                    cx.listener(|this, _, _, cx| this.force_refresh_deep(cx)),
                );
            }
            Some(DockerProbe::Ready(containers)) => {
                let selected = self
                    .selected_container
                    .as_deref()
                    .and_then(|sid| containers.iter().find(|c| c.id == sid))
                    .or_else(|| containers.first());
                let log_q = self
                    .docker_log_filter
                    .as_ref()
                    .map(|e| e.read(cx).value().trim().to_ascii_lowercase())
                    .unwrap_or_default();
                let filtered_logs: Vec<&String> = self
                    .docker_logs
                    .iter()
                    .filter(|l| log_q.is_empty() || l.to_ascii_lowercase().contains(&log_q))
                    .collect();
                let copy_blob = filtered_logs
                    .iter()
                    .map(|l| l.as_str())
                    .collect::<Vec<_>>()
                    .join("\n");

                let list_col = card(p)
                    .flex_basis(px(0.))
                    .flex_grow(0.95)
                    .flex_shrink_1()
                    .min_w_0()
                    .min_h_0()
                    .p(px(12.))
                    .gap(px(8.))
                    .child(
                        row()
                            .flex_none()
                            .gap(px(8.))
                            .child(icon("container", 15., p.text_2))
                            .child(
                                text(
                                    match i18n::live() {
                                        Lang::ZhCn => format!("容器列表（{}）", containers.len()),
                                        Lang::En => format!("Containers ({})", containers.len()),
                                    },
                                    13.,
                                    p.text,
                                )
                                .font_weight(FontWeight::SEMIBOLD),
                            ),
                    )
                    .child(
                        col()
                            .id("docker-list")
                            .flex_1()
                            .min_h_0()
                            .overflow_y_scroll()
                            .gap(px(8.))
                            .when(containers.is_empty(), |d| {
                                d.child(
                                    div().py(px(28.)).flex().justify_center().child(text(
                                        i18n::tr("当前没有任何容器", "No containers found"),
                                        12.5,
                                        p.text_3,
                                    )),
                                )
                            })
                            .children(containers.iter().enumerate().map(|(idx, c)| {
                                self.render_docker_card(p, idx, c, selected.is_some_and(|s| s.id == c.id), cx)
                            })),
                    );

                let sel_id = selected.map(|c| c.id.clone());
                let sel_title = selected.map_or_else(
                    || i18n::tr("选择容器查看日志", "Select a container").into(),
                    |c| format!("{} · {}", c.name, c.short_id),
                );
                let logs_col = card(p)
                    .flex_basis(px(0.))
                    .flex_grow(1.25)
                    .flex_shrink_1()
                    .min_w_0()
                    .min_h_0()
                    .p(px(12.))
                    .gap(px(8.))
                    .child(
                        row()
                            .flex_none()
                            .gap(px(8.))
                            .child(icon("scroll-text", 15., p.text_2))
                            .child(
                                text(sel_title, 12.5, p.text)
                                    .font_weight(FontWeight::SEMIBOLD)
                                    .flex_1()
                                    .min_w_0()
                                    .truncate(),
                            )
                            .when_some(self.docker_log_filter.clone(), |r, inp| {
                                r.child(div().w(px(160.)).child(Input::new(&inp).small()))
                            })
                            .child(
                                clickable(p, icon_button(p, "docker-log-copy", "copy", 14.))
                                    .on_click(cx.listener(move |this, _, _, cx| {
                                        cx.write_to_clipboard(gpui::ClipboardItem::new_string(
                                            copy_blob.clone(),
                                        ));
                                        this.toast = Some((
                                            i18n::tr("已复制日志到剪贴板", "Logs copied").into(),
                                            false,
                                        ));
                                        cx.notify();
                                    })),
                            )
                            .when_some(sel_id, |r, cid| {
                                r.child(
                                    clickable(p, icon_button(p, "docker-log-refresh", "refresh-cw", 14.))
                                        .on_click(cx.listener(move |this, _, _, cx| {
                                            this.fetch_selected_logs(cid.clone(), cx);
                                        })),
                                )
                            }),
                    )
                    .child(
                        col()
                            .id("docker-logs-box")
                            .flex_1()
                            .min_h_0()
                            .overflow_y_scroll()
                            .p(px(10.))
                            .gap(px(3.))
                            .rounded(px(8.))
                            .bg(rgb(p.term_bg))
                            .border_1()
                            .border_color(rgb(p.line))
                            .when(self.docker_logs_loading, |d| {
                                d.child(
                                    row()
                                        .gap(px(6.))
                                        .child(Spinner::new().small())
                                        .child(text(i18n::tr("读取日志中…", "Loading logs…"), 12., p.text_3)),
                                )
                            })
                            .when_some(self.docker_logs_error.clone(), |d, e| {
                                d.child(text(e, 11.5, p.danger_text).font_family(MONO))
                            })
                            .when(
                                !self.docker_logs_loading
                                    && self.docker_logs_error.is_none()
                                    && filtered_logs.is_empty(),
                                |d| {
                                    d.child(text(
                                        i18n::tr("暂无匹配日志", "No matching log lines"),
                                        12.,
                                        p.text_3,
                                    ))
                                },
                            )
                            .children(filtered_logs.into_iter().map(|line| {
                                let upper = line.to_ascii_uppercase();
                                let col_hex = if upper.contains("[ERROR]")
                                    || upper.contains("ERROR:")
                                    || upper.contains("FATAL")
                                    || upper.contains("EXCEPTION")
                                {
                                    p.danger_text
                                } else if upper.contains("[WARN]") || upper.contains("WARN:") {
                                    p.warn_text
                                } else if upper.contains("[INFO]") || upper.contains("INFO:") {
                                    p.primary
                                } else {
                                    p.text_2
                                };
                                text(line.clone(), 11.5, col_hex)
                                    .font_family(MONO)
                                    .whitespace_normal()
                            })),
                    );

                col()
                    .flex_1()
                    .min_h_0()
                    .gap(px(8.))
                    .when_some(self.toast.clone(), |d, (msg, is_err)| {
                        d.child(toast_strip(p, msg, is_err))
                    })
                    .when_some(self.deep_error.clone(), |d, err| {
                        d.child(toast_strip(p, err, true))
                    })
                    .child(
                        div()
                            .flex()
                            .flex_1()
                            .w_full()
                            .min_w_0()
                            .min_h_0()
                            .gap(px(12.))
                            .child(list_col)
                            .child(logs_col),
                    )
            }
        }
    }

    fn render_docker_card(
        &self,
        p: &'static Palette,
        idx: usize,
        c: &DockerContainer,
        is_selected: bool,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let running = c.state == "running";
        let (st_bg, st_fg) = if running {
            (p.ok_soft, p.ok_text)
        } else if matches!(c.state.as_str(), "restarting" | "paused") {
            (p.warn_soft, p.warn_text)
        } else {
            (p.badge, p.text_3)
        };
        let busy = self.docker_action_busy.contains(&c.id);
        let cid_sel = c.id.clone();
        let cid_shell = c.id.clone();
        let name_shell = c.name.clone();
        let cid_start = c.id.clone();
        let name_start = c.name.clone();
        let cid_stop = c.id.clone();
        let short_stop = c.short_id.clone();
        let name_stop = c.name.clone();
        let cid_restart = c.id.clone();
        let short_restart = c.short_id.clone();
        let name_restart = c.name.clone();
        let metrics = if running {
            let cpu = c.cpu.map_or("—".into(), |v| format!("{v:.1}%"));
            let mem = if c.mem_usage.is_empty() {
                "—".into()
            } else {
                c.mem_usage.clone()
            };
            format!("CPU {cpu} · {mem}")
        } else {
            c.status.clone()
        };

        let mini_btn = |id: (&'static str, usize), label: &'static str, bg: u32, fg: u32| {
            row()
                .id(id)
                .flex_none()
                .h(px(22.))
                .px(px(8.))
                .gap(px(4.))
                .rounded(px(5.))
                .bg(rgb(bg))
                .cursor_pointer()
                .child(text(label, 11., fg).font_weight(FontWeight::MEDIUM))
        };

        col()
            .id(("docker-card", idx))
            .flex_none()
            .p(px(10.))
            .gap(px(6.))
            .rounded(px(9.))
            .border_1()
            .border_color(rgb(if is_selected { p.primary } else { p.line }))
            .bg(rgb(if is_selected { p.active } else { p.control }))
            .cursor_pointer()
            .on_click(cx.listener(move |this, _, _, cx| {
                this.fetch_selected_logs(cid_sel.clone(), cx);
            }))
            .child(
                row()
                    .gap(px(8.))
                    .child(
                        row()
                            .flex_none()
                            .h(px(18.))
                            .px(px(6.))
                            .rounded(px(4.))
                            .bg(rgb(st_bg))
                            .child(text(c.state.clone(), 10.5, st_fg).font_weight(FontWeight::SEMIBOLD)),
                    )
                    .child(
                        text(c.name.clone(), 13., p.text)
                            .font_weight(FontWeight::SEMIBOLD)
                            .flex_1()
                            .min_w_0()
                            .truncate(),
                    )
                    .child(text(c.short_id.clone(), 10.5, p.text_3).font_family(MONO).flex_none()),
            )
            .child(
                text(c.image.clone(), 11.5, p.text_2)
                    .font_family(MONO)
                    .truncate(),
            )
            .when(!c.ports.is_empty(), |d| {
                d.child(text(c.ports.clone(), 11., p.text_3).font_family(MONO).truncate())
            })
            .child(
                row()
                    .gap(px(6.))
                    .child(
                        text(metrics, 11., p.text_2)
                            .font_family(MONO)
                            .flex_1()
                            .min_w_0()
                            .truncate(),
                    )
                    .when(busy, |r| r.child(Spinner::new().small()))
                    .when(!busy && running, |r| {
                        r.child(
                            mini_btn(
                                ("docker-shell", idx),
                                i18n::tr("分屏终端", "Split"),
                                p.primary_b,
                                ON_PRIMARY,
                            )
                            .on_click(cx.listener(move |this, _, _, cx| {
                                cx.stop_propagation();
                                this.request_open_container_shell(
                                    cid_shell.clone(),
                                    name_shell.clone(),
                                    cx,
                                );
                            })),
                        )
                        .child(
                            mini_btn(
                                ("docker-restart", idx),
                                i18n::tr("重启", "Restart"),
                                p.tile,
                                p.text_2,
                            )
                            .on_click(cx.listener(move |this, _, _, cx| {
                                cx.stop_propagation();
                                this.docker_modal = Some(DockerModal {
                                    id: cid_restart.clone(),
                                    short_id: short_restart.clone(),
                                    name: name_restart.clone(),
                                    action: DockerAction::Restart,
                                    busy: false,
                                    error: None,
                                });
                                this.sync_modal_flag();
                                cx.notify();
                            })),
                        )
                        .child(
                            mini_btn(
                                ("docker-stop", idx),
                                i18n::tr("停止", "Stop"),
                                p.danger_soft,
                                p.danger_text,
                            )
                            .on_click(cx.listener(move |this, _, _, cx| {
                                cx.stop_propagation();
                                this.docker_modal = Some(DockerModal {
                                    id: cid_stop.clone(),
                                    short_id: short_stop.clone(),
                                    name: name_stop.clone(),
                                    action: DockerAction::Stop,
                                    busy: false,
                                    error: None,
                                });
                                this.sync_modal_flag();
                                cx.notify();
                            })),
                        )
                    })
                    .when(!busy && !running, |r| {
                        r.child(
                            mini_btn(
                                ("docker-start", idx),
                                i18n::tr("启动", "Start"),
                                p.ok_soft,
                                p.ok_text,
                            )
                            .on_click(cx.listener(move |this, _, _, cx| {
                                cx.stop_propagation();
                                this.run_docker_action(
                                    cid_start.clone(),
                                    name_start.clone(),
                                    DockerAction::Start,
                                    cx,
                                );
                            })),
                        )
                    }),
            )
            .into_any_element()
    }

    pub fn request_open_container_shell(
        &mut self,
        cid: String,
        name: String,
        cx: &mut Context<Self>,
    ) {
        cx.emit(MonitorWish::OpenContainerShell { id: cid, name });
    }

    fn render_gpu(&self, p: &'static Palette, cx: &mut Context<Self>) -> AnyElement {
        match &self.gpu_state {
            None => {
                if let Some(err) = self.deep_error.clone() {
                    return empty_state_card(
                        p,
                        "triangle-alert",
                        i18n::tr("GPU 探测失败", "GPU probe failed"),
                        err,
                        i18n::tr("重试", "Retry"),
                        cx.listener(|this, _, _, cx| this.force_refresh_deep(cx)),
                    )
                    .into_any_element();
                }
                col().flex_1().min_h_0().items_center().justify_center().child(
                    row()
                        .gap(px(8.))
                        .child(Spinner::new().small())
                        .child(text(
                            i18n::tr("正在探测 NVIDIA GPU…", "Probing NVIDIA GPUs…"),
                            13.,
                            p.text_2,
                        )),
                )
                .into_any_element()
            }
            Some(GpuProbe::NotAvailable) => empty_state_card(
                p,
                "microchip",
                i18n::tr("未检测到 NVIDIA GPU", "No NVIDIA GPU detected"),
                i18n::tr(
                    "服务器上没有可用的 nvidia-smi，深层轮询已自动停止。",
                    "nvidia-smi is unavailable on this server. Deep polling has stopped.",
                )
                .into(),
                i18n::tr("重新探测", "Probe Again"),
                cx.listener(|this, _, _, cx| this.force_refresh_deep(cx)),
            )
            .into_any_element(),
            Some(GpuProbe::Ready(devices)) => {
                let mut rows = Vec::new();
                for pair in devices.chunks(2) {
                    let mut r = div().flex().w_full().gap(px(12.)).items_stretch();
                    for dev in pair {
                        r = r.child(gpu_card(p, dev));
                    }
                    if pair.len() == 1 {
                        r = r.child(div().flex_1().min_w_0());
                    }
                    rows.push(r);
                }
                col()
                    .flex_1()
                    .min_h_0()
                    .gap(px(8.))
                    .when_some(self.deep_error.clone(), |d, err| {
                        d.child(toast_strip(p, err, true))
                    })
                    .child(
                        col()
                            .id("gpu-grid")
                            .flex_1()
                            .min_h_0()
                            .overflow_y_scroll()
                            .gap(px(12.))
                            .children(rows),
                    )
                    .into_any_element()
            }
        }
    }

    fn render_kill_modal(&self, p: &'static Palette, modal: &KillModal, cx: &mut Context<Self>) -> AnyElement {
        let sig_btn = |sig: KillSignal, id: &'static str| {
            let on = modal.signal == sig;
            row()
                .id(id)
                .flex_1()
                .h(px(32.))
                .justify_center()
                .rounded(px(7.))
                .border_1()
                .border_color(rgb(if on {
                    if sig == KillSignal::Kill { p.danger } else { p.primary }
                } else {
                    p.line
                }))
                .bg(rgb(if on {
                    if sig == KillSignal::Kill { p.danger_soft } else { p.active }
                } else {
                    p.control
                }))
                .cursor_pointer()
                .child(
                    text(
                        sig.label(),
                        12.,
                        if on {
                            if sig == KillSignal::Kill { p.danger_text } else { p.primary }
                        } else {
                            p.text_2
                        },
                    )
                    .font_family(MONO)
                    .font_weight(FontWeight::SEMIBOLD),
                )
                .on_click(cx.listener(move |this, _, _, cx| {
                    if let Some(m) = &mut this.kill_modal {
                        m.signal = sig;
                        cx.notify();
                    }
                }))
        };
        div()
            .id("kill-modal-backdrop")
            .absolute()
            .inset_0()
            .flex()
            .items_center()
            .justify_center()
            .bg(rgba(p.overlay))
            .on_click(cx.listener(|this, _, _, cx| {
                this.dismiss_modal(cx);
            }))
            .child(
                col()
                    .id("kill-modal-card")
                    .on_click(|_, _, cx| cx.stop_propagation())
                    .w(px(420.))
                    .p(px(20.))
                    .gap(px(14.))
                    .rounded(px(12.))
                    .bg(rgb(p.pop))
                    .border_1()
                    .border_color(rgb(p.line))
                    .shadow(shadow(p.shadow_dialog, 8., 28.))
                    .child(
                        row()
                            .gap(px(8.))
                            .child(icon("circle-stop", 18., p.danger_text))
                            .child(
                                text(
                                    match i18n::live() {
                                        Lang::ZhCn => format!("结束进程 PID {}", modal.pid),
                                        Lang::En => format!("Terminate Process PID {}", modal.pid),
                                    },
                                    15.,
                                    p.text,
                                )
                                .font_weight(FontWeight::SEMIBOLD),
                            ),
                    )
                    .child(
                        col()
                            .p(px(10.))
                            .gap(px(4.))
                            .rounded(px(8.))
                            .bg(rgb(p.field))
                            .child(text(format!("{} · PID {}", modal.user, modal.pid), 11.5, p.text_2).font_family(MONO))
                            .child(text(modal.command.clone(), 11.5, p.text).font_family(MONO).whitespace_normal()),
                    )
                    .child(
                        row()
                            .gap(px(8.))
                            .child(sig_btn(KillSignal::Term, "kill-sig-term"))
                            .child(sig_btn(KillSignal::Kill, "kill-sig-kill")),
                    )
                    .when_some(modal.error.clone(), |d, err| {
                        d.child(text(err, 12., p.danger_text))
                    })
                    .child(
                        row()
                            .justify_end()
                            .gap(px(8.))
                            .child(
                                row()
                                    .id("kill-cancel")
                                    .h(px(32.))
                                    .px(px(14.))
                                    .rounded(px(7.))
                                    .bg(rgb(p.tile))
                                    .cursor_pointer()
                                    .child(text(i18n::tr("取消", "Cancel"), 12.5, p.text))
                                    .on_click(cx.listener(|this, _, _, cx| {
                                        if this.kill_modal.as_ref().is_some_and(|m| m.busy) {
                                            return;
                                        }
                                        this.kill_modal = None;
                                        this.sync_modal_flag();
                                        cx.notify();
                                    })),
                            )
                            .child(
                                row()
                                    .id("kill-confirm")
                                    .h(px(32.))
                                    .px(px(14.))
                                    .gap(px(6.))
                                    .rounded(px(7.))
                                    .bg(rgb(p.danger_fill))
                                    .cursor_pointer()
                                    .when(modal.busy, |r| r.child(Spinner::new().small()))
                                    .child(text(
                                        i18n::tr("发送信号", "Send Signal"),
                                        12.5,
                                        ON_PRIMARY,
                                    ).font_weight(FontWeight::SEMIBOLD))
                                    .on_click(cx.listener(|this, _, _, cx| {
                                        this.confirm_kill_process(cx);
                                    })),
                            ),
                    ),
            )
            .into_any_element()
    }

    fn render_docker_modal(
        &self,
        p: &'static Palette,
        modal: &DockerModal,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let title = match modal.action {
            DockerAction::Stop => i18n::tr("确认停止容器", "Stop Container?"),
            DockerAction::Restart => i18n::tr("确认重启容器", "Restart Container?"),
            DockerAction::Start => i18n::tr("确认启动容器", "Start Container?"),
        };
        let is_stop = modal.action == DockerAction::Stop;
        let cid = modal.id.clone();
        let name = modal.name.clone();
        let action = modal.action;
        div()
            .id("docker-modal-backdrop")
            .absolute()
            .inset_0()
            .flex()
            .items_center()
            .justify_center()
            .bg(rgba(p.overlay))
            .on_click(cx.listener(|this, _, _, cx| {
                this.dismiss_modal(cx);
            }))
            .child(
                col()
                    .id("docker-modal-card")
                    .on_click(|_, _, cx| cx.stop_propagation())
                    .w(px(390.))
                    .p(px(20.))
                    .gap(px(14.))
                    .rounded(px(12.))
                    .bg(rgb(p.pop))
                    .border_1()
                    .border_color(rgb(p.line))
                    .shadow(shadow(p.shadow_dialog, 8., 28.))
                    .child(
                        text(title, 15., p.text).font_weight(FontWeight::SEMIBOLD),
                    )
                    .child(
                        text(
                            format!("{} ({})", modal.name, modal.short_id),
                            12.5,
                            p.text_2,
                        )
                        .font_family(MONO),
                    )
                    .when_some(modal.error.clone(), |d, e| {
                        d.child(text(e, 12., p.danger_text))
                    })
                    .child(
                        row()
                            .justify_end()
                            .gap(px(8.))
                            .child(
                                row()
                                    .id("docker-modal-cancel")
                                    .h(px(32.))
                                    .px(px(14.))
                                    .rounded(px(7.))
                                    .bg(rgb(p.tile))
                                    .cursor_pointer()
                                    .child(text(i18n::tr("取消", "Cancel"), 12.5, p.text))
                                    .on_click(cx.listener(|this, _, _, cx| {
                                        if this.docker_modal.as_ref().is_some_and(|m| m.busy) {
                                            return;
                                        }
                                        this.docker_modal = None;
                                        this.sync_modal_flag();
                                        cx.notify();
                                    })),
                            )
                            .child(
                                row()
                                    .id("docker-modal-confirm")
                                    .h(px(32.))
                                    .px(px(14.))
                                    .gap(px(6.))
                                    .rounded(px(7.))
                                    .bg(rgb(if is_stop { p.danger_fill } else { p.primary_b }))
                                    .cursor_pointer()
                                    .when(modal.busy, |r| r.child(Spinner::new().small()))
                                    .child(
                                        text(
                                            if is_stop {
                                                i18n::tr("停止容器", "Stop")
                                            } else {
                                                i18n::tr("确认重启", "Restart")
                                            },
                                            12.5,
                                            ON_PRIMARY,
                                        )
                                        .font_weight(FontWeight::SEMIBOLD),
                                    )
                                    .on_click(cx.listener(move |this, _, _, cx| {
                                        if let Some(m) = &mut this.docker_modal {
                                            if m.busy {
                                                return;
                                            }
                                            m.busy = true;
                                            m.error = None;
                                        }
                                        this.run_docker_action(
                                            cid.clone(),
                                            name.clone(),
                                            action,
                                            cx,
                                        );
                                    })),
                            ),
                    ),
            )
            .into_any_element()
    }
}

impl Render for Monitor {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        self.sync_modal_flag();
        let p = theme::current(cx);
        let c = copy::get();
        let page = col().relative().size_full().bg(rgb(p.page));
        let Some(now) = self.now.clone() else {
            let page = page.items_center().justify_center();
            if self.link.is_none() {
                return page.child(text(c.monitor_needs_host, 13., p.text_2));
            }
            return page.child(
                row()
                    .gap(px(8.))
                    .child(Spinner::new().small())
                    .child(text(i18n::tr("正在读取", "Loading…"), 13., p.text_2)),
            );
        };
        let pair = || row().flex_1().min_h_0().items_stretch().gap(px(12.));
        let content: AnyElement = match self.sub_tab {
            MonitorSubTab::Overview => col()
                .flex_1()
                .min_h_0()
                .gap(px(12.))
                .child(pair().child(self.cpu(p, &now)).child(self.memory(p, &now)))
                .child(pair().child(self.network(p, &now, cx)).child(self.disks(p, &now)))
                .into_any_element(),
            MonitorSubTab::ProcessesPorts => self.render_procs_ports(p, cx).into_any_element(),
            MonitorSubTab::Docker => self.render_docker(p, cx).into_any_element(),
            MonitorSubTab::Gpu => self.render_gpu(p, cx),
        };
        page.px(px(12.))
            .pb(px(12.))
            .child(self.render_top_bar(p, cx))
            .child(content)
            .when_some(self.kill_modal.as_ref(), |d, modal| {
                d.child(self.render_kill_modal(p, modal, cx))
            })
            .when_some(self.docker_modal.as_ref(), |d, modal| {
                d.child(self.render_docker_modal(p, modal, cx))
            })
    }
}

fn empty_state_card(
    p: &'static Palette,
    ic: &'static str,
    title: &'static str,
    body: String,
    btn_lbl: &'static str,
    on_click: impl Fn(&ClickEvent, &mut Window, &mut App) + 'static,
) -> Div {
    div()
        .flex()
        .flex_1()
        .min_h_0()
        .items_center()
        .justify_center()
        .child(
            col()
                .w(px(380.))
                .p(px(28.))
                .gap(px(10.))
                .items_center()
                .rounded(px(12.))
                .bg(rgb(p.card))
                .border_1()
                .border_color(rgb(p.line))
                .child(
                    row()
                        .size(px(44.))
                        .justify_center()
                        .rounded(px(12.))
                        .bg(rgb(p.tile))
                        .child(icon(ic, 22., p.text_2)),
                )
                .child(text(title, 15., p.text).font_weight(FontWeight::SEMIBOLD))
                .child(
                    text(body, 12.5, p.text_3)
                        .text_center()
                        .whitespace_normal(),
                )
                .child(
                    row()
                        .id("mon-empty-retry")
                        .mt(px(4.))
                        .h(px(32.))
                        .px(px(16.))
                        .rounded(px(7.))
                        .bg(rgb(p.active))
                        .cursor_pointer()
                        .child(text(btn_lbl, 12.5, p.primary).font_weight(FontWeight::MEDIUM))
                        .on_click(on_click),
                ),
        )
}

fn toast_strip(p: &'static Palette, msg: String, is_err: bool) -> Div {
    let (bg, fg) = if is_err {
        (p.danger_soft, p.danger_text)
    } else {
        (p.ok_soft, p.ok_text)
    };
    row()
        .flex_none()
        .px(px(12.))
        .py(px(6.))
        .gap(px(6.))
        .rounded(px(7.))
        .bg(rgb(bg))
        .child(icon(
            if is_err { "triangle-alert" } else { "circle-check" },
            14.,
            fg,
        ))
        .child(text(msg, 12., fg).truncate())
}

fn gpu_card(p: &'static Palette, dev: &GpuDevice) -> Div {
    let temp_colors = |t: u32| {
        if t < 70 {
            (p.ok_soft, p.ok_text)
        } else if t < 85 {
            (p.warn_soft, p.warn_text)
        } else {
            (p.danger_soft, p.danger_text)
        }
    };
    let vram_frac = if dev.mem_total_mib == 0 {
        0.
    } else {
        (dev.mem_used_mib as f64 / dev.mem_total_mib as f64).clamp(0., 1.) as f32
    };
    let util_frac = f32::from(dev.util_pct.unwrap_or(0).min(100)) / 100.;
    let power_lbl = match (dev.power_w, dev.power_limit_w) {
        (Some(w), Some(lim)) => format!("{w:.0} / {lim:.0} W"),
        (Some(w), None) => format!("{w:.0} W"),
        _ => "— W".into(),
    };
    let vram_lbl = format!(
        "{:.1} / {:.1} GiB",
        dev.mem_used_mib as f64 / 1024.,
        dev.mem_total_mib as f64 / 1024.
    );

    card(p)
        .flex_1()
        .min_w_0()
        .p(px(16.))
        .gap(px(12.))
        .child(
            row()
                .gap(px(8.))
                .child(icon("microchip", 17., p.primary))
                .child(
                    text(format!("GPU {} · {}", dev.index, dev.name), 13.5, p.text)
                        .font_weight(FontWeight::SEMIBOLD)
                        .flex_1()
                        .min_w_0()
                        .truncate(),
                )
                .when_some(dev.temp_c, |r, t| {
                    let (bg, fg) = temp_colors(t);
                    r.child(
                        row()
                            .flex_none()
                            .h(px(22.))
                            .px(px(7.))
                            .gap(px(3.))
                            .rounded(px(6.))
                            .bg(rgb(bg))
                            .child(icon("thermometer", 12., fg))
                            .child(text(format!("{t}°C"), 11.5, fg).font_weight(FontWeight::MEDIUM)),
                    )
                })
                .child(
                    row()
                        .flex_none()
                        .h(px(22.))
                        .px(px(7.))
                        .gap(px(3.))
                        .rounded(px(6.))
                        .bg(rgb(p.tile))
                        .child(icon("power", 12., p.text_2))
                        .child(text(power_lbl, 11.5, p.text_2).font_family(MONO)),
                ),
        )
        .child(
            col()
                .gap(px(5.))
                .child(
                    row()
                        .justify_between()
                        .child(text(i18n::tr("核心利用率", "Core Utilization"), 12., p.text_2))
                        .child(
                            text(
                                dev.util_pct.map_or("—".into(), |u| format!("{u}%")),
                                12.5,
                                p.text,
                            )
                            .font_weight(FontWeight::SEMIBOLD),
                        ),
                )
                .child(
                    div().h(px(7.)).rounded(px(4.)).overflow_hidden().bg(rgb(p.chart_track)).child(
                        div()
                            .h_full()
                            .rounded(px(4.))
                            .w(gpui::relative(util_frac))
                            .bg(rgb(p.chart_cpu)),
                    ),
                ),
        )
        .child(
            col()
                .gap(px(5.))
                .child(
                    row()
                        .justify_between()
                        .child(text(i18n::tr("显存使用", "VRAM Usage"), 12., p.text_2))
                        .child(text(vram_lbl, 12., p.text).font_family(MONO)),
                )
                .child(
                    div().h(px(7.)).rounded(px(4.)).overflow_hidden().bg(rgb(p.chart_track)).child(
                        div()
                            .h_full()
                            .rounded(px(4.))
                            .w(gpui::relative(vram_frac))
                            .bg(rgb(if vram_frac >= 0.9 { p.warn } else { p.chart_mem })),
                    ),
                ),
        )
        .child(
            col()
                .gap(px(4.))
                .pt(px(6.))
                .border_t_1()
                .border_color(rgb(p.line))
                .child(text(
                    i18n::tr("计算进程", "Compute Processes"),
                    11.5,
                    p.text_3,
                ))
                .when(dev.apps.is_empty(), |d| {
                    d.child(text(
                        i18n::tr("当前无计算任务", "No active compute processes"),
                        11.5,
                        p.text_3,
                    ))
                })
                .children(dev.apps.iter().map(|app| {
                    row()
                        .gap(px(8.))
                        .child(
                            text(app.pid.to_string(), 11.5, p.text_2)
                                .font_family(MONO)
                                .w(px(54.))
                                .flex_none(),
                        )
                        .child(
                            text(app.name.clone(), 11.5, p.text)
                                .font_family(MONO)
                                .flex_1()
                                .min_w_0()
                                .truncate(),
                        )
                        .child(
                            text(format!("{} MiB", app.used_mib), 11.5, p.text_2)
                                .font_family(MONO)
                                .flex_none(),
                        )
                })),
        )
}

fn block(
    p: &Palette,
    sign: &str,
    name: &'static str,
    about: impl Into<SharedString>,
    right: impl IntoElement,
) -> Div {
    card(p).flex_1().min_w_0().min_h_0().pt(px(14.)).px(px(16.)).pb(px(12.)).child(
        row()
            .flex_none()
            .h(px(26.))
            .gap(px(8.))
            .child(icon(sign, 17., p.text_2))
            .child(text(name, 13.5, p.text).flex_none().font_weight(FontWeight::SEMIBOLD))
            .child(text(about, 12., p.text_3).flex_1().min_w_0().pl(px(4.)).truncate())
            .child(right),
    )
}

/// 右上角的大百分比。
fn big(p: &Palette, part: Option<f32>) -> Div {
    let value = part.map_or("—".into(), |part| format!("{:.0}%", part * 100.));
    text(value, 20., p.text).flex_none().font_weight(FontWeight::SEMIBOLD)
}

fn disk(p: &Palette, disk: &Disk) -> Div {
    let full = disk.percent >= NEARLY_FULL;
    let usage = disk.usage;
    let io_tag = disk
        .io_speed
        .map(|[r, w]| format!("R {}/s · W {}/s", size(r), size(w)));
    col()
        .flex_none()
        .gap(px(6.))
        .child(
            row()
                .gap(px(8.))
                .child(text(disk.at.clone(), 12.5, p.text).font_family(MONO).min_w_0().truncate())
                .child(text(disk.source.clone(), 11.5, p.text_3).flex_1().min_w_0().truncate())
                .when_some(io_tag, |r, s| {
                    r.child(text(s, 10.5, p.text_3).font_family(MONO).flex_none())
                })
                .when(full, |this| {
                    this.child(icon("triangle-alert", 14., p.warn_text))
                        .child(text(i18n::tr("快满了", "Low space"), 12., p.warn_text).flex_none())
                })
                .child(text(amount(usage.used, usage.total), 12., p.text_3).flex_none())
                .child(
                    text(format!("{}%", disk.percent), 12.5, p.text)
                        .flex_none()
                        .w(px(36.))
                        .text_right()
                        .font_weight(FontWeight::MEDIUM),
                ),
        )
        .child(
            div().h(px(6.)).rounded(px(3.)).overflow_hidden().bg(rgb(p.chart_track)).child(
                div()
                    .h_full()
                    .rounded(px(3.))
                    .w(gpui::relative(f32::from(disk.percent.min(100)) / 100.))
                    .bg(rgb(if full { p.warn } else { p.chart_cpu })),
            ),
        )
}

/// `12 天 4 小时`、`4 小时 28 分钟`、`28 分钟`。
fn lasted(seconds: f64) -> String {
    let minutes = seconds as u64 / 60;
    let (days, hours, minutes) = (minutes / 1440, minutes / 60 % 24, minutes % 60);
    match i18n::live() {
        Lang::ZhCn => match (days, hours) {
            (0, 0) => format!("{minutes} 分钟"),
            (0, _) => format!("{hours} 小时 {minutes} 分钟"),
            _ => format!("{days} 天 {hours} 小时"),
        },
        Lang::En => match (days, hours) {
            (0, 0) => format!("{minutes}m"),
            (0, _) => format!("{hours}h {minutes}m"),
            _ => format!("{days}d {hours}h"),
        },
    }
}

/// 网速图最上面那条线是多少：翻倍着往上找，刻度才总是整数。
fn ceiling(most: u64) -> u64 {
    most.clamp(1024, 1 << 50).next_power_of_two()
}

/// 整数带单位，只给 `ceiling` 出来的数用：`512 KB`、`8 MB`。
fn round(bytes: u64) -> String {
    let unit = bytes.max(1).ilog2() / 10;
    format!("{} {}", bytes >> (unit * 10), ["B", "KB", "MB", "GB", "TB", "PB"][unit as usize])
}

const PERCENT: [&str; 3] = ["100%", "50%", "0"];

struct Line {
    color: u32,
    /// 下面铺一层浅色。
    filled: bool,
    pieces: Vec<Vec<(f32, f32)>>,
}

/// 5 分钟的曲线图。marks 是最上、中间、最下三条线的刻度。
fn chart(p: &'static Palette, marks: [SharedString; 3], lines: Vec<Line>) -> Div {
    let paint = move |bounds: Bounds<Pixels>, _, window: &mut Window, cx: &mut App| {
        let font = window.text_style().font();
        let mut label = |content: SharedString| {
            let run = TextRun {
                len: content.len(),
                font: font.clone(),
                color: rgb(p.text_3).into(),
                background_color: None,
                underline: None,
                strikethrough: None,
            };
            window.text_system().shape_line(content, px(11.), &[run], None)
        };
        let marks = marks.map(&mut label);
        let times = [
            i18n::tr("5 分钟前", "5m ago"),
            "4",
            "3",
            "2",
            "1",
            i18n::tr("现在", "Now"),
        ]
        .map(|time| label(time.into()));

        let widest = marks.iter().map(|mark| mark.width).fold(px(38.), Pixels::max);
        let (left, right) = (bounds.left() + widest + px(8.), bounds.right() - px(6.));
        let (top, bottom) = (bounds.top() + px(8.), bounds.bottom() - px(22.));
        let (width, height) = (right - left, bottom - top);
        if width <= px(0.) || height <= px(0.) {
            return;
        }
        let tall = px(16.);
        for (index, mark) in marks.iter().enumerate() {
            let y = top + height * (index as f32 / 2.);
            let line = Bounds::new(point(left, y - px(0.5)), area(width, px(1.)));
            window.paint_quad(fill(line, rgb(p.chart_grid)));
            let at = point(left - px(8.) - mark.width, y - tall / 2.);
            let _ = mark.paint(at, tall, TextAlign::Left, None, window, cx);
        }
        for (index, time) in times.iter().enumerate() {
            // 头尾两个字贴着边，中间的居中对着刻度。
            let back = [0., 0.5, 0.5, 0.5, 0.5, 1.][index];
            let x = left + width * (index as f32 / 5.) - time.width * back;
            let _ = time.paint(point(x, bottom + px(6.)), tall, TextAlign::Left, None, window, cx);
        }

        let place = |&(x, y): &(f32, f32)| point(left + width * x, bottom - height * y);
        for line in &lines {
            for piece in &line.pieces {
                draw(piece.iter().map(place).collect(), line, bottom, window);
            }
        }
        // 圆点最后画，不被另一条线压住。
        for line in &lines {
            if let Some(end) = line.pieces.last().and_then(|piece| piece.last()).filter(|end| end.0 >= 1.) {
                dot(place(end), line.color, p.card, window);
            }
        }
    };
    div().flex_1().min_h_0().pt(px(8.)).child(canvas(|_, _, _| (), paint).size_full())
}

fn draw(points: Vec<gpui::Point<Pixels>>, line: &Line, bottom: Pixels, window: &mut Window) {
    let [first, .., last] = points[..] else {
        return;
    };
    let trace = |path: &mut PathBuilder| {
        path.move_to(first);
        points[1..].iter().for_each(|at| path.line_to(*at));
    };
    if line.filled {
        let mut under = PathBuilder::fill();
        trace(&mut under);
        under.line_to(point(last.x, bottom));
        under.line_to(point(first.x, bottom));
        under.close();
        if let Ok(under) = under.build() {
            window.paint_path(under, rgba(line.color << 8 | 0x1f));
        }
    }
    let mut path = PathBuilder::stroke(px(2.)).with_style(PathStyle::Stroke(StrokeOptions {
        line_width: 2.,
        line_cap: LineCap::Round,
        line_join: LineJoin::Round,
        ..Default::default()
    }));
    trace(&mut path);
    if let Ok(path) = path.build() {
        window.paint_path(path, rgb(line.color));
    }
}

/// 最新的那个点，外面留一圈卡片底色。
fn dot(at: gpui::Point<Pixels>, color: u32, ring: u32, window: &mut Window) {
    for (radius, color) in [(5., ring), (3., color)] {
        let corner = point(at.x - px(radius), at.y - px(radius));
        let circle = Bounds::new(corner, area(px(radius * 2.), px(radius * 2.)));
        window.paint_quad(fill(circle, rgb(color)).corner_radii(px(radius)));
    }
}

/// 给验收用：不连服务器，直接塞进 5 分钟的数或深层快照。
#[cfg(feature = "selftest")]
impl Monitor {
    pub fn pretend(&mut self, system: &str, readings: Vec<Reading>) {
        self.system = system.to_string().into();
        readings.into_iter().for_each(|reading| self.add(reading));
    }

    pub fn pretend_procs(&mut self, snap: ProcsPortsSnapshot) {
        self.procs_snap = Some(snap);
    }

    pub fn pretend_docker(&mut self, state: DockerProbe, selected: Option<String>, logs: Vec<String>) {
        self.docker_state = Some(state);
        self.selected_container = selected;
        self.docker_logs = logs;
    }

    pub fn pretend_gpus(&mut self, state: GpuProbe) {
        self.gpu_state = Some(state);
    }

    pub fn open_kill_modal_for_test(&mut self, pid: u32, user: &str, command: &str) {
        self.kill_modal = Some(KillModal {
            pid,
            user: user.to_string(),
            command: command.to_string(),
            signal: KillSignal::Term,
            busy: false,
            error: None,
        });
        self.sync_modal_flag();
    }

    pub fn set_nic_menu_open(&mut self, open: bool) {
        self.nic_menu_open = open;
    }

    pub fn now(&self) -> Option<&Reading> {
        self.now.as_ref()
    }

    pub fn dots(&self) -> usize {
        self.past.len()
    }

    /// 不再读了，画面停在现在的样子。
    pub fn freeze(&mut self) {
        self.watching = None;
        self.stop_deep_poll();
    }

    pub fn is_stale(&self) -> bool {
        self.stale
    }

    pub fn is_watching(&self) -> bool {
        self.watching.is_some()
    }

    pub fn procs_snapshot(&self) -> Option<&ProcsPortsSnapshot> {
        self.procs_snap.as_ref()
    }

    pub fn docker_state(&self) -> Option<&DockerProbe> {
        self.docker_state.as_ref()
    }

    pub fn gpu_state(&self) -> Option<&GpuProbe> {
        self.gpu_state.as_ref()
    }

    pub fn docker_logs(&self) -> &[String] {
        &self.docker_logs
    }

    pub fn send_kill_for_test(&mut self, pid: u32, signal: KillSignal, cx: &mut Context<Self>) {
        self.kill_modal = Some(KillModal {
            pid,
            user: String::new(),
            command: String::new(),
            signal,
            busy: false,
            error: None,
        });
        self.sync_modal_flag();
        self.confirm_kill_process(cx);
    }

    pub fn run_docker_for_test(&mut self, cid: String, name: String, action: DockerAction, cx: &mut Context<Self>) {
        self.run_docker_action(cid, name, action, cx);
    }

    pub fn force_refresh_for_test(&mut self, cx: &mut Context<Self>) {
        self.force_refresh_deep(cx);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::monitor::{Net, Usage};

    fn reading(at: f64, cpu: Option<f32>) -> Reading {
        let net = Net { name: "eth0".into(), speed: cpu.map(|_| [1, 2]) };
        let memory = Usage { used: 1, total: 4 };
        Reading { uptime: at, cpu, memory, net: Some(net), ..Default::default() }
    }

    #[test]
    fn only_the_last_five_minutes_are_kept() {
        let mut monitor = Monitor::new();
        monitor.add(reading(1000., None));
        for beat in 1..=150 {
            monitor.add(reading(1000. + beat as f64 * 3., Some(0.5)));
        }
        assert_eq!(monitor.past.len(), 101);
        let line = monitor.line(|dot| dot.cpu);
        assert_eq!(line.len(), 1);
        assert_eq!((line[0][0], line[0][100]), ((0., 0.5), (1., 0.5)));

        // 重启以后从头画。
        monitor.add(reading(5., None));
        assert_eq!(monitor.past.len(), 1);
        assert!(monitor.line(|dot| dot.cpu).is_empty());
    }

    #[test]
    fn missing_numbers_leave_a_gap() {
        let mut monitor = Monitor::new();
        for (at, cpu) in [(0., None), (3., Some(0.1)), (6., None), (9., None), (12., Some(0.2))] {
            monitor.add(reading(at, cpu));
        }
        let lengths: Vec<_> = monitor.line(|dot| dot.cpu).iter().map(Vec::len).collect();
        assert_eq!(lengths, [1, 1]);
        assert_eq!(monitor.line(|dot| Some(dot.memory))[0].len(), 5);

        // 服务器卡了一阵，那段没读到，内存也不能连成一条直线。
        monitor.add(reading(60., None));
        monitor.add(reading(63., Some(0.3)));
        let lengths: Vec<_> = monitor.line(|dot| Some(dot.memory)).iter().map(Vec::len).collect();
        assert_eq!(lengths, [5, 2]);
    }

    #[test]
    fn numbers_read_like_the_drafts() {
        assert_eq!(lasted(1_052_880.5), "12 天 4 小时");
        assert_eq!(lasted(16_100.), "4 小时 28 分钟");
        assert_eq!(lasted(59.), "0 分钟");
        let mark = |most| (round(ceiling(most)), round(ceiling(most) / 2));
        assert_eq!(mark(6_500_000), ("8 MB".into(), "4 MB".into()));
        assert_eq!(mark(1_000_000), ("1 MB".into(), "512 KB".into()));
        assert_eq!(mark(0), ("1 KB".into(), "512 B".into()));
        assert_eq!(round(ceiling(u64::MAX)), "1 PB");
    }
}
