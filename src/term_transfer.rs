//! 终端内联文件传输公共层（Zmodem `rz`/`sz` + `trzsz` `trz`/`tsz`）：
//! - 零分配快速路径流嗅探器（`StreamRouter`），传输期间屏蔽原始协议帧不污染终端画面；
//! - 有界双向字节管道（`WireChannel`），上限 64 MiB 防恶意刷流 OOM；
//! - 文件名清洗、防 `../` 路径穿越、`0600` `.part` 原子非覆盖落盘与 `PartGuard` 清理；
//! - 共享进度快照（`TransferState`）、上传队列收集与安全 Shell 路径转义。

use crate::{
    files::{self, Trouble},
    i18n::{self, Lang},
    transfer,
};
use futures::channel::oneshot;
use std::{
    collections::VecDeque,
    fs::{self, File},
    io,
    path::{Path, PathBuf},
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering},
    },
    time::{Duration, Instant},
};
use tokio::sync::mpsc;

/// 终端内联传输单向管道未消费字节上限（64 MiB），防止恶意远端撑爆内存。
pub const MAX_PIPE_BYTES: usize = 64 * 1024 * 1024;
/// 目录遍历与单批上传最大条目数。
pub const MAX_TRANSFER_ITEMS: usize = 10_000;
/// 目录最大嵌套深度。
pub const MAX_TRANSFER_DEPTH: usize = 32;
/// 预置拖拽上传路径的有效时长（秒）。
pub const STAGED_UPLOAD_TTL: Duration = Duration::from_secs(20);
/// 速度滑动统计窗口。
const SPEED_WINDOW: Duration = Duration::from_secs(3);

static NEXT_TRANSFER_ID: AtomicU64 = AtomicU64::new(1);

#[cfg(feature = "selftest")]
static SELFTEST_UPLOAD: Mutex<Option<Vec<PathBuf>>> = Mutex::new(None);
#[cfg(feature = "selftest")]
static SELFTEST_DL_DIR: Mutex<Option<PathBuf>> = Mutex::new(None);

#[cfg(feature = "selftest")]
pub fn set_selftest_upload_paths(paths: Option<Vec<PathBuf>>) {
    *SELFTEST_UPLOAD.lock().unwrap_or_else(|e| e.into_inner()) = paths;
}

#[cfg(feature = "selftest")]
pub fn take_selftest_upload_paths() -> Option<Vec<PathBuf>> {
    SELFTEST_UPLOAD.lock().unwrap_or_else(|e| e.into_inner()).take()
}

#[cfg(feature = "selftest")]
pub fn set_selftest_download_dir(dir: Option<PathBuf>) {
    *SELFTEST_DL_DIR.lock().unwrap_or_else(|e| e.into_inner()) = dir;
}

#[cfg(feature = "selftest")]
pub fn get_selftest_download_dir() -> Option<PathBuf> {
    SELFTEST_DL_DIR.lock().unwrap_or_else(|e| e.into_inner()).clone()
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TransferProto {
    Zmodem,
    Trzsz,
}

impl TransferProto {
    pub fn badge(self) -> &'static str {
        match self {
            Self::Zmodem => "ZMODEM",
            Self::Trzsz => "TRZSZ",
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TransferDir {
    Upload,
    Download,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TransferTrigger {
    ZmodemDownload,
    ZmodemUpload { can_fc32: bool },
    TrzszDownload { in_tmux: bool },
    TrzszUpload { allow_dir: bool, in_tmux: bool },
}

impl TransferTrigger {
    pub fn proto(self) -> TransferProto {
        match self {
            Self::ZmodemDownload | Self::ZmodemUpload { .. } => TransferProto::Zmodem,
            Self::TrzszDownload { .. } | Self::TrzszUpload { .. } => TransferProto::Trzsz,
        }
    }

    pub fn dir(self) -> TransferDir {
        match self {
            Self::ZmodemDownload | Self::TrzszDownload { .. } => TransferDir::Download,
            Self::ZmodemUpload { .. } | Self::TrzszUpload { .. } => TransferDir::Upload,
        }
    }

    pub fn allow_dir(self) -> bool {
        matches!(self, Self::TrzszUpload { allow_dir: true, .. })
    }

    pub fn in_tmux(self) -> bool {
        match self {
            Self::TrzszDownload { in_tmux } | Self::TrzszUpload { in_tmux, .. } => in_tmux,
            _ => false,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum TransferPhase {
    WaitingPicker,
    Running,
    Done { summary: String },
    Cancelled,
    Failed(String),
}

impl TransferPhase {
    pub fn is_active(&self) -> bool {
        matches!(self, Self::WaitingPicker | Self::Running)
    }
}

#[derive(Clone, Debug)]
pub struct TransferSnapshot {
    pub id: u64,
    pub proto: TransferProto,
    pub dir: TransferDir,
    pub in_tmux: bool,
    pub target_label: String,
    pub dest_dir: Option<PathBuf>,
    pub file_index: usize,
    pub file_total: usize,
    pub current_name: String,
    pub file_done: u64,
    pub file_size: u64,
    pub batch_done: u64,
    pub batch_total: u64,
    pub speed_bps: u64,
    pub eta_secs: Option<u64>,
    pub last_verified: Option<String>,
    pub phase: TransferPhase,
}

impl TransferSnapshot {
    pub fn percent(&self) -> f32 {
        let (done, total) = if self.file_size > 0 {
            (self.file_done, self.file_size)
        } else if self.batch_total > 0 {
            (self.batch_done, self.batch_total)
        } else {
            return if matches!(self.phase, TransferPhase::Done { .. }) {
                1.0
            } else {
                0.0
            };
        };
        (done as f32 / total as f32).clamp(0.0, 1.0)
    }
}

pub enum PickerReply {
    Upload(Vec<PathBuf>),
    Download(PathBuf),
    Cancel,
}

struct StateInner {
    snapshot: Option<TransferSnapshot>,
    samples: VecDeque<(Instant, u64)>,
    picker_tx: Option<oneshot::Sender<PickerReply>>,
    pending_wake: Option<Box<dyn Fn() + Send + Sync>>,
}

/// 线程安全的单会话内联传输状态（供协议任务更新进度、UI 渲染浮层与拖拽路由共用）。
pub struct TransferState {
    inner: Mutex<StateInner>,
    active: AtomicBool,
    cancelled: AtomicBool,
    cancel_tx: tokio::sync::watch::Sender<bool>,
}

impl Default for TransferState {
    fn default() -> Self {
        Self::new()
    }
}

impl TransferState {
    pub fn new() -> Self {
        let (cancel_tx, _) = tokio::sync::watch::channel(false);
        Self {
            inner: Mutex::new(StateInner {
                snapshot: None,
                samples: VecDeque::new(),
                picker_tx: None,
                pending_wake: None,
            }),
            active: AtomicBool::new(false),
            cancelled: AtomicBool::new(false),
            cancel_tx,
        }
    }

    pub fn cancel_rx(&self) -> tokio::sync::watch::Receiver<bool> {
        self.cancel_tx.subscribe()
    }

    pub fn current_id(&self) -> Option<u64> {
        self.inner
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .snapshot
            .as_ref()
            .map(|s| s.id)
    }

    pub fn set_wake(&self, wake: impl Fn() + Send + Sync + 'static) {
        self.inner
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .pending_wake = Some(Box::new(wake));
    }

    fn wake(&self) {
        if let Some(cb) = self
            .inner
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .pending_wake
            .as_ref()
        {
            cb();
        }
    }

    pub fn begin(
        &self,
        trigger: TransferTrigger,
        target_label: String,
        dest_dir: Option<PathBuf>,
        waiting_picker: bool,
    ) -> u64 {
        let id = NEXT_TRANSFER_ID.fetch_add(1, Ordering::Relaxed);
        self.cancelled.store(false, Ordering::Release);
        let _ = self.cancel_tx.send(false);
        self.active.store(true, Ordering::Release);
        let mut g = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        g.samples.clear();
        g.picker_tx = None;
        g.snapshot = Some(TransferSnapshot {
            id,
            proto: trigger.proto(),
            dir: trigger.dir(),
            in_tmux: trigger.in_tmux(),
            target_label,
            dest_dir,
            file_index: 0,
            file_total: 0,
            current_name: String::new(),
            file_done: 0,
            file_size: 0,
            batch_done: 0,
            batch_total: 0,
            speed_bps: 0,
            eta_secs: None,
            last_verified: None,
            phase: if waiting_picker {
                TransferPhase::WaitingPicker
            } else {
                TransferPhase::Running
            },
        });
        drop(g);
        self.wake();
        id
    }

    #[cfg(feature = "selftest")]
    pub fn set_pose_snapshot(&self, snap: TransferSnapshot) {
        self.active.store(snap.phase.is_active(), Ordering::Release);
        let mut g = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        g.snapshot = Some(snap);
        drop(g);
        self.wake();
    }

    pub fn is_active(&self) -> bool {
        self.active.load(Ordering::Acquire)
    }

    pub fn is_cancelled(&self) -> bool {
        self.cancelled.load(Ordering::Acquire)
    }

    pub fn request_cancel(&self) {
        self.cancelled.store(true, Ordering::Release);
        let _ = self.cancel_tx.send(true);
        let tx = {
            let mut g = self.inner.lock().unwrap_or_else(|e| e.into_inner());
            g.picker_tx.take()
        };
        if let Some(tx) = tx {
            let _ = tx.send(PickerReply::Cancel);
        }
        self.wake();
    }

    pub fn request_cancel_for(&self, tid: u64) {
        let matches = self
            .inner
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .snapshot
            .as_ref()
            .is_some_and(|s| s.id == tid);
        if matches {
            self.request_cancel();
        }
    }

    pub fn set_picker_tx(&self, tx: oneshot::Sender<PickerReply>) {
        if self.is_cancelled() {
            let _ = tx.send(PickerReply::Cancel);
            return;
        }
        self.inner
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .picker_tx = Some(tx);
    }

    pub fn try_supply_upload(&self, paths: Vec<PathBuf>) -> bool {
        self.try_supply_upload_inner(None, paths)
    }

    pub fn try_supply_upload_for(&self, tid: u64, paths: Vec<PathBuf>) -> bool {
        self.try_supply_upload_inner(Some(tid), paths)
    }

    fn try_supply_upload_inner(&self, tid: Option<u64>, paths: Vec<PathBuf>) -> bool {
        let tx = {
            let mut g = self.inner.lock().unwrap_or_else(|e| e.into_inner());
            let ok = g.snapshot.as_ref().is_some_and(|s| {
                tid.is_none_or(|want| s.id == want)
                    && s.dir == TransferDir::Upload
                    && s.phase == TransferPhase::WaitingPicker
            });
            if ok { g.picker_tx.take() } else { None }
        };
        if let Some(tx) = tx {
            tx.send(PickerReply::Upload(paths)).is_ok()
        } else {
            false
        }
    }

    pub fn try_supply_download_dir_for(&self, tid: u64, dir: PathBuf) -> bool {
        let tx = {
            let mut g = self.inner.lock().unwrap_or_else(|e| e.into_inner());
            let ok = g.snapshot.as_ref().is_some_and(|s| {
                s.id == tid
                    && s.dir == TransferDir::Download
                    && s.phase == TransferPhase::WaitingPicker
            });
            if ok { g.picker_tx.take() } else { None }
        };
        if let Some(tx) = tx {
            tx.send(PickerReply::Download(dir)).is_ok()
        } else {
            false
        }
    }

    pub fn snapshot(&self) -> Option<TransferSnapshot> {
        self.inner
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .snapshot
            .clone()
    }

    pub fn set_dest_dir(&self, dest: PathBuf) {
        let mut g = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(s) = &mut g.snapshot {
            s.target_label = short_dir_label(&dest);
            s.dest_dir = Some(dest);
            s.phase = TransferPhase::Running;
        }
        drop(g);
        self.wake();
    }

    pub fn set_running(&self, file_total: usize, batch_total: u64) {
        let mut g = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(s) = &mut g.snapshot {
            s.phase = TransferPhase::Running;
            s.file_total = file_total;
            s.batch_total = batch_total;
        }
        drop(g);
        self.wake();
    }

    pub fn start_file(&self, index: usize, total: usize, name: String, size: u64) {
        let mut g = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(s) = &mut g.snapshot {
            s.phase = TransferPhase::Running;
            s.file_index = index;
            if total > 0 {
                s.file_total = total;
            }
            s.current_name = name;
            s.file_done = 0;
            s.file_size = size;
        }
        drop(g);
        self.wake();
    }

    pub fn add_progress(&self, delta: u64) {
        let now = Instant::now();
        let mut g = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        let (batch_done, remain) = {
            let Some(s) = g.snapshot.as_mut() else {
                return;
            };
            s.file_done = s.file_done.saturating_add(delta);
            s.batch_done = s.batch_done.saturating_add(delta);
            let remain_file = s.file_size.saturating_sub(s.file_done);
            let remain_batch = if s.batch_total > 0 {
                s.batch_total.saturating_sub(s.batch_done)
            } else {
                remain_file
            };
            (s.batch_done, remain_batch.max(remain_file))
        };
        g.samples.push_back((now, batch_done));
        while g.samples.len() > 2
            && now.saturating_duration_since(g.samples[1].0) > SPEED_WINDOW
        {
            g.samples.pop_front();
        }
        let speed_update = match (g.samples.front(), g.samples.back()) {
            (Some((t0, b0)), Some((t1, b1))) => {
                let dt = t1.saturating_duration_since(*t0).as_secs_f64();
                if dt > 0.05 && b1 >= b0 {
                    let speed = ((b1 - b0) as f64 / dt) as u64;
                    Some((speed, (speed > 0 && remain > 0).then(|| remain / speed)))
                } else {
                    None
                }
            }
            _ => None,
        };
        if let (Some((speed, eta)), Some(s)) = (speed_update, g.snapshot.as_mut()) {
            s.speed_bps = speed;
            s.eta_secs = eta;
        }
        drop(g);
        self.wake();
    }

    pub fn set_verified(&self, note: String) {
        let mut g = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(s) = &mut g.snapshot {
            s.last_verified = Some(note);
        }
        drop(g);
        self.wake();
    }

    pub fn finish_for(&self, tid: u64, phase: TransferPhase) {
        let mut g = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        let matches = g.snapshot.as_ref().is_some_and(|s| s.id == tid);
        if !matches {
            return;
        }
        self.active.store(false, Ordering::Release);
        g.picker_tx = None;
        if let Some(s) = &mut g.snapshot {
            if matches!(phase, TransferPhase::Done { .. }) && s.file_size > 0 {
                s.file_done = s.file_size;
            }
            s.eta_secs = None;
            s.phase = phase;
        }
        drop(g);
        self.wake();
    }

    pub fn abort_on_disconnect(&self) {
        self.cancelled.store(true, Ordering::Release);
        let _ = self.cancel_tx.send(true);
        self.active.store(false, Ordering::Release);
        let tx = {
            let mut g = self.inner.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(s) = &mut g.snapshot
                && s.phase.is_active()
            {
                s.phase = TransferPhase::Failed(
                    i18n::tr("连接已断开", "Connection closed").into(),
                );
            }
            g.picker_tx.take()
        };
        if let Some(tx) = tx {
            let _ = tx.send(PickerReply::Cancel);
        }
        self.wake();
    }
}

/// 有界双向字节管道：真实会话对接终端 I/O，单元测试直接用 `new_pair()` 对接内存双端。
pub struct WireChannel {
    rx: mpsc::UnboundedReceiver<Vec<u8>>,
    tx: mpsc::UnboundedSender<Vec<u8>>,
    buf: Vec<u8>,
    pos: usize,
    pushback: Vec<u8>,
    cancel_rx: Option<tokio::sync::watch::Receiver<bool>>,
    queued: Arc<AtomicUsize>,
    overflow: Arc<AtomicBool>,
}

impl WireChannel {
    pub fn from_parts(
        rx: mpsc::UnboundedReceiver<Vec<u8>>,
        tx: mpsc::UnboundedSender<Vec<u8>>,
        queued: Arc<AtomicUsize>,
        overflow: Arc<AtomicBool>,
    ) -> Self {
        Self {
            rx,
            tx,
            buf: Vec::new(),
            pos: 0,
            pushback: Vec::new(),
            cancel_rx: None,
            queued,
            overflow,
        }
    }

    pub fn set_cancel_rx(&mut self, rx: tokio::sync::watch::Receiver<bool>) {
        self.cancel_rx = Some(rx);
    }

    pub fn unread_byte(&mut self, b: u8) {
        self.pushback.push(b);
    }

    #[cfg(test)]
    pub fn new_pair() -> (Self, Self) {
        let (a_tx, a_rx) = mpsc::unbounded_channel();
        let (b_tx, b_rx) = mpsc::unbounded_channel();
        let q1 = Arc::new(AtomicUsize::new(0));
        let o1 = Arc::new(AtomicBool::new(false));
        let q2 = Arc::new(AtomicUsize::new(0));
        let o2 = Arc::new(AtomicBool::new(false));
        (
            Self::from_parts(a_rx, b_tx, q1, o1),
            Self::from_parts(b_rx, a_tx, q2, o2),
        )
    }

    pub fn send_bytes(&self, data: Vec<u8>) -> Result<(), String> {
        if data.is_empty() {
            return Ok(());
        }
        self.tx
            .send(data)
            .map_err(|_| i18n::tr("连接已断开", "Connection closed").into())
    }

    fn pull_chunk(&mut self, chunk: Vec<u8>) {
        self.queued.fetch_sub(
            chunk.len().min(self.queued.load(Ordering::Relaxed)),
            Ordering::Relaxed,
        );
        self.buf = chunk;
        self.pos = 0;
    }

    pub async fn read_byte_timeout(&mut self, timeout: Duration) -> Result<Option<u8>, String> {
        if self.overflow.load(Ordering::Acquire) {
            return Err(i18n::tr(
                "传输缓冲区超限，已安全中止",
                "Transfer buffer exceeded limit; aborted safely",
            )
            .into());
        }
        if let Some(rx) = &self.cancel_rx
            && *rx.borrow()
        {
            return Ok(None);
        }
        if let Some(b) = self.pushback.pop() {
            return Ok(Some(b));
        }
        if self.pos < self.buf.len() {
            let b = self.buf[self.pos];
            self.pos += 1;
            return Ok(Some(b));
        }
        let recv = if let Some(cancel_rx) = &mut self.cancel_rx {
            tokio::select! {
                res = tokio::time::timeout(timeout, self.rx.recv()) => res,
                changed = cancel_rx.changed() => {
                    if changed.is_ok() && *cancel_rx.borrow() {
                        return Ok(None);
                    }
                    tokio::time::timeout(timeout, self.rx.recv()).await
                }
            }
        } else {
            tokio::time::timeout(timeout, self.rx.recv()).await
        };
        match recv {
            Ok(Some(chunk)) if !chunk.is_empty() => {
                self.pull_chunk(chunk);
                let b = self.buf[self.pos];
                self.pos += 1;
                Ok(Some(b))
            }
            Ok(Some(_)) => Ok(None),
            Ok(None) => Ok(None),
            Err(_) => Err(i18n::tr("等待远端响应超时", "Timed out waiting for remote peer").into()),
        }
    }

    pub fn peek_byte(&mut self) -> Option<u8> {
        if let Some(&b) = self.pushback.last() {
            return Some(b);
        }
        if self.overflow.load(Ordering::Acquire) {
            return None;
        }
        if self.pos < self.buf.len() {
            return Some(self.buf[self.pos]);
        }
        if let Ok(chunk) = self.rx.try_recv()
            && !chunk.is_empty()
        {
            self.pull_chunk(chunk);
            return Some(self.buf[self.pos]);
        }
        None
    }

    pub fn try_read_byte(&mut self) -> Option<u8> {
        if self.overflow.load(Ordering::Acquire) {
            return None;
        }
        if let Some(b) = self.pushback.pop() {
            return Some(b);
        }
        if self.pos < self.buf.len() {
            let b = self.buf[self.pos];
            self.pos += 1;
            return Some(b);
        }
        if let Ok(chunk) = self.rx.try_recv()
            && !chunk.is_empty()
        {
            self.pull_chunk(chunk);
            let b = self.buf[self.pos];
            self.pos += 1;
            return Some(b);
        }
        None
    }

    /// 排干末尾残余字节（最多等待 `dur`），避免 `OO` / 退出提示漏回终端。
    pub async fn drain_briefly(&mut self, dur: Duration) -> Vec<u8> {
        self.drain_until_marker(dur, &[]).await
    }

    /// 排干末尾残余字节，若 `marker` 非空则在收到退出标记（如 trzsz 的 `\x1b[?25h`）后立即返回。
    pub async fn drain_until_marker(&mut self, dur: Duration, marker: &[u8]) -> Vec<u8> {
        if self.overflow.load(Ordering::Acquire) {
            return Vec::new();
        }
        let mut out = Vec::new();
        while let Some(b) = self.pushback.pop() {
            out.push(b);
        }
        if self.pos < self.buf.len() {
            out.extend_from_slice(&self.buf[self.pos..]);
            self.buf.clear();
            self.pos = 0;
        }
        if !marker.is_empty() && find_subslice(&out, marker).is_some() {
            return out;
        }
        let deadline = tokio::time::Instant::now() + dur;
        loop {
            let remain = deadline.saturating_duration_since(tokio::time::Instant::now());
            if remain.is_zero() {
                break;
            }
            match tokio::time::timeout(remain, self.rx.recv()).await {
                Ok(Some(chunk)) => {
                    self.queued.fetch_sub(
                        chunk.len().min(self.queued.load(Ordering::Relaxed)),
                        Ordering::Relaxed,
                    );
                    out.extend_from_slice(&chunk);
                    if (!marker.is_empty() && find_subslice(&out, marker).is_some())
                        || out.len() >= 16_384
                    {
                        break;
                    }
                }
                _ => break,
            }
        }
        out
    }
}

struct ActivePipe {
    tx: mpsc::UnboundedSender<Vec<u8>>,
    queued: Arc<AtomicUsize>,
    overflow: Arc<AtomicBool>,
}

struct RouterInner {
    emitted_tail: [u8; 4],
    emitted_len: usize,
    tail: Vec<u8>,
    pipe: Option<ActivePipe>,
    pending: Option<(TransferTrigger, mpsc::UnboundedReceiver<Vec<u8>>, Arc<AtomicUsize>, Arc<AtomicBool>)>,
}

impl RouterInner {
    fn save_emitted(&mut self, slice: &[u8]) {
        if slice.is_empty() {
            return;
        }
        if slice.len() >= 4 {
            self.emitted_tail.copy_from_slice(&slice[slice.len() - 4..]);
            self.emitted_len = 4;
        } else {
            let keep = self.emitted_len.min(4 - slice.len());
            let drop = self.emitted_len - keep;
            if drop > 0 {
                self.emitted_tail.copy_within(drop..self.emitted_len, 0);
            }
            self.emitted_tail[keep..keep + slice.len()].copy_from_slice(slice);
            self.emitted_len = keep + slice.len();
        }
    }
}

fn erase_pre_emitted(slice: &[u8], emit: &mut impl FnMut(&[u8])) {
    let mut i = 0usize;
    let mut cols = 0usize;
    while i < slice.len() {
        if slice[i] == 0x1b && i + 1 < slice.len() && slice[i + 1] == b'7' {
            i += 2;
            continue;
        }
        if slice[i] == b'\r' {
            cols = 0;
            i += 1;
            continue;
        }
        if (0x20..=0x7e).contains(&slice[i]) {
            cols += 1;
        }
        i += 1;
    }
    if cols > 0 {
        let mut bs = Vec::with_capacity(cols * 3);
        for _ in 0..cols {
            bs.extend_from_slice(b"\x08 \x08");
        }
        emit(&bs);
    }
}

/// 终端字节流嗅探与分流器：
/// - 正常输出且无 `*` / `:` 字符时零堆分配直通渲染器；
/// - 识别到合法 CRC-16 的 Zmodem `ZRQINIT`/`ZRINIT` 或 `::TRZSZ:TRANSFER:[SRD]:...` 后接管字节流，
///   传输期间屏蔽原始帧不污染屏幕，结束或取消后立即恢复。
pub struct StreamRouter {
    inner: Mutex<RouterInner>,
}

impl Default for StreamRouter {
    fn default() -> Self {
        Self::new()
    }
}

const TRZSZ_PREFIX: &[u8] = b"::TRZSZ:TRANSFER:";
const MAX_TAIL_BYTES: usize = 160;

impl StreamRouter {
    pub fn new() -> Self {
        Self {
            inner: Mutex::new(RouterInner {
                emitted_tail: [0; 4],
                emitted_len: 0,
                tail: Vec::new(),
                pipe: None,
                pending: None,
            }),
        }
    }

    pub fn has_active_pipe(&self) -> bool {
        self.inner
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .pipe
            .is_some()
    }

    pub fn take_pending(
        &self,
    ) -> Option<(
        TransferTrigger,
        mpsc::UnboundedReceiver<Vec<u8>>,
        Arc<AtomicUsize>,
        Arc<AtomicBool>,
    )> {
        self.inner
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .pending
            .take()
    }

    pub fn release_pipe(&self) {
        let mut g = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        g.pipe = None;
        g.pending = None;
        g.tail.clear();
        g.emitted_len = 0;
    }

    /// 喂入一段远端输出字节：普通文本通过 `emit` 直通终端，命中协议头返回 `true` 提示 UI 拉起任务。
    pub fn ingest(&self, bytes: &[u8], mut emit: impl FnMut(&[u8])) -> bool {
        let mut g = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(pipe) = &mut g.pipe {
            if pipe.overflow.load(Ordering::Acquire) {
                // 溢出后继续丢弃原始帧直到传输任务收尾释放管道，绝不泄漏到终端画面。
                return false;
            }
            let new_q = pipe.queued.fetch_add(bytes.len(), Ordering::Relaxed) + bytes.len();
            if new_q > MAX_PIPE_BYTES {
                pipe.overflow.store(true, Ordering::Release);
                return false;
            }
            if pipe.tx.send(bytes.to_vec()).is_err() {
                g.pipe = None;
                g.save_emitted(bytes);
                emit(bytes);
            }
            return false;
        }
        // 零分配快路径：没有残留尾字节、前文未停在 `::`/`**` 边界，且不包含 `*` / `:`（ANSI ESC 也不再退出快路径）。
        let armed = g.emitted_len >= 2
            && matches!(
                &g.emitted_tail[g.emitted_len - 2..g.emitted_len],
                b"::" | b"**"
            );
        if g.tail.is_empty() && !armed && !bytes.contains(&b'*') && !bytes.contains(&b':') {
            g.save_emitted(bytes);
            emit(bytes);
            return false;
        }

        let already_emitted = g.emitted_len;
        let mut work = Vec::with_capacity(already_emitted + g.tail.len() + bytes.len());
        work.extend_from_slice(&g.emitted_tail[..already_emitted]);
        work.extend_from_slice(&g.tail);
        work.extend_from_slice(bytes);
        g.tail.clear();

        if let Some((prefix_end, pipe_start, trigger)) = scan_for_trigger(&work) {
            if prefix_end > already_emitted {
                emit(&work[already_emitted..prefix_end]);
            } else if prefix_end < already_emitted {
                erase_pre_emitted(&work[prefix_end..already_emitted], &mut emit);
            }
            g.emitted_len = 0;
            let (tx, rx) = mpsc::unbounded_channel();
            let queued = Arc::new(AtomicUsize::new(0));
            let overflow = Arc::new(AtomicBool::new(false));
            if pipe_start < work.len() {
                let initial = work[pipe_start..].to_vec();
                queued.store(initial.len(), Ordering::Relaxed);
                let _ = tx.send(initial);
            }
            g.pipe = Some(ActivePipe {
                tx,
                queued: queued.clone(),
                overflow: overflow.clone(),
            });
            g.pending = Some((trigger, rx, queued, overflow));
            return true;
        }

        let hold = unambiguous_partial_suffix_len(&work);
        let safe_end = work.len().saturating_sub(hold).max(already_emitted);
        if safe_end > already_emitted {
            emit(&work[already_emitted..safe_end]);
        }
        g.emitted_len = 0;
        g.save_emitted(&work[..safe_end]);
        if safe_end < work.len() {
            g.tail.extend_from_slice(&work[safe_end..]);
        }
        false
    }
}

/// 返回 `(终端保留前缀结束下标, 喂给协议管道的起始下标, 触发类型)`。
pub fn scan_for_trigger(data: &[u8]) -> Option<(usize, usize, TransferTrigger)> {
    // 1. 检测 trzsz：`[\x1b7]::TRZSZ:TRANSFER:[SRD]:<ver>:<id>\r*\n`（遍历所有出现位置，避免前文误字符遮蔽真实触发头）。
    let mut off = 0usize;
    while let Some(rel) = find_subslice(&data[off..], TRZSZ_PREFIX) {
        let pos = off + rel;
        if let Some((line_end, trigger)) = parse_trzsz_trigger(&data[pos..]) {
            let mut prefix_end = pos;
            // 剥离 `trz`/`tsz` 在协议头前紧邻发出的光标保存 `\x1b7`。
            if prefix_end >= 2 && &data[prefix_end - 2..prefix_end] == b"\x1b7" {
                prefix_end -= 2;
            }
            return Some((prefix_end, pos + line_end, trigger));
        }
        off = pos + 1;
    }

    // 2. 检测 Zmodem HEX / BIN32-independent 初始帧 `**\x18B00...` 或 `**\x18B01...`（校验 CRC-16）。
    let mut i = 0usize;
    while i + 4 <= data.len() {
        if data[i] == b'*' && data[i + 1] == b'*' && data[i + 2] == 0x18 {
            if let Some(trigger) = match_zmodem_init(&data[i..]) {
                let mut prefix_end = i;
                if prefix_end >= 3 && &data[prefix_end - 3..prefix_end] == b"rz\r" {
                    prefix_end -= 3;
                }
                return Some((prefix_end, i, trigger));
            }
            if data[i + 3] == b'*' {
                i += 1;
                continue;
            }
        }
        i += 1;
    }
    None
}

fn find_subslice(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    if needle.is_empty() || needle.len() > haystack.len() {
        return None;
    }
    haystack.windows(needle.len()).position(|w| w == needle)
}

/// 解析从 `::TRZSZ:TRANSFER:` 开始的触发行，返回 `(行结束偏移（含 \n）, TransferTrigger)`。
pub fn parse_trzsz_trigger(slice: &[u8]) -> Option<(usize, TransferTrigger)> {
    let rest = slice.strip_prefix(TRZSZ_PREFIX)?;
    let nl_pos = rest.iter().position(|&b| b == b'\n')?;
    let raw_line = &rest[..nl_pos];
    let trimmed = raw_line
        .iter()
        .position(|&b| b == b'\r')
        .map_or(raw_line, |r| &raw_line[..r]);
    let line_str = std::str::from_utf8(trimmed).ok()?;
    let mut parts = line_str.split(':');
    let mode = parts.next()?;
    let ver = parts.next()?;
    let id = parts.next()?;
    if !matches!(mode, "S" | "R" | "D") {
        return None;
    }
    if ver.is_empty()
        || !ver
            .bytes()
            .all(|b| b.is_ascii_digit() || b == b'.')
        || ver.split('.').count() < 2
    {
        return None;
    }
    if id.is_empty()
        || !id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-'))
    {
        return None;
    }
    let tail_id = parts.next().unwrap_or("");
    let in_tmux = tail_id == "10" || id.eq_ignore_ascii_case("tmux");
    let trigger = match mode {
        "S" => TransferTrigger::TrzszDownload { in_tmux },
        "R" => TransferTrigger::TrzszUpload {
            allow_dir: false,
            in_tmux,
        },
        "D" => TransferTrigger::TrzszUpload {
            allow_dir: true,
            in_tmux,
        },
        _ => return None,
    };
    Some((TRZSZ_PREFIX.len() + nl_pos + 1, trigger))
}

fn match_zmodem_init(slice: &[u8]) -> Option<TransferTrigger> {
    if slice.len() < 4 || slice[0] != b'*' || slice[1] != b'*' || slice[2] != 0x18 {
        return None;
    }
    if slice[3] == b'B' {
        // `**\x18B` + 14 个十六进制字符 = 18 字节
        if slice.len() < 18 {
            return None;
        }
        let hex = &slice[4..18];
        if !hex.iter().all(|b| b.is_ascii_hexdigit()) {
            return None;
        }
        let mut raw = [0u8; 7];
        for (idx, pair) in hex.chunks_exact(2).enumerate() {
            let s = std::str::from_utf8(pair).ok()?;
            raw[idx] = u8::from_str_radix(s, 16).ok()?;
        }
        let crc_calc = crate::zmodem::crc16_xmodem(&raw[..5]);
        let crc_got = u16::from_be_bytes([raw[5], raw[6]]);
        if crc_calc != crc_got {
            return None;
        }
        return match raw[0] {
            0x00 => Some(TransferTrigger::ZmodemDownload),
            0x01 => Some(TransferTrigger::ZmodemUpload {
                can_fc32: (raw[4] & 0x20) != 0,
            }),
            _ => None,
        };
    }
    None
}

/// 仅暂存明确无歧义的多字节协议头前缀，绝不扣留 `:`、`::`、`*`、`**`、`\x1b`、`rz` 等正常提示符字节。
fn unambiguous_partial_suffix_len(data: &[u8]) -> usize {
    let tail = if data.len() > MAX_TAIL_BYTES {
        &data[data.len() - MAX_TAIL_BYTES..]
    } else {
        data
    };
    let n = tail.len();
    // 未结束的 `::TRZSZ:TRANSFER:...` 行（倒序遍历所有 `::T`，避免前文如 `foo::Type` 遮蔽真实前缀）。
    let mut search_end = n;
    while let Some(pos) = tail[..search_end].windows(3).rposition(|w| w == b"::T") {
        let rest = &tail[pos..];
        let is_prefix = if rest.len() < TRZSZ_PREFIX.len() {
            TRZSZ_PREFIX.starts_with(rest)
        } else {
            rest.starts_with(TRZSZ_PREFIX) && !rest.contains(&b'\n')
        };
        if is_prefix {
            let start = if pos >= 2 && &tail[pos - 2..pos] == b"\x1b7" {
                pos - 2
            } else {
                pos
            };
            return (n - start).min(MAX_TAIL_BYTES);
        }
        search_end = pos;
    }
    // 未接收完的 `**\x18` 或 `**\x18B<hex...>`（最长 17 字节）。
    let z_max = n.min(17);
    for len in (3..=z_max).rev() {
        let suf = &tail[n - len..];
        if suf == b"**\x18"
            || (suf.starts_with(b"**\x18B")
                && suf.len() < 18
                && suf[4..].iter().all(|b| b.is_ascii_hexdigit()))
        {
            return len;
        }
    }
    0
}

/// 严格校验单个路径段（绝不允许 `/`、`\`、`.`、`..`、控制/BiDi 字符与 Windows 保留设备名）。
pub fn safe_component(raw: &str) -> Option<String> {
    if raw.is_empty() || raw == "." || raw == ".." || raw.contains(['/', '\\']) {
        return None;
    }
    let cleaned: String = raw
        .chars()
        .map(|c| {
            if c.is_control()
                || matches!(
                    c,
                    '\u{200b}'..='\u{200f}' | '\u{202a}'..='\u{202e}' | '\u{2066}'..='\u{2069}' | '\u{feff}'
                )
                || matches!(c, '<' | '>' | ':' | '"' | '|' | '?' | '*')
            {
                '_'
            } else {
                c
            }
        })
        .collect();
    let trimmed = cleaned.trim_start().trim_end_matches(['.', ' ']);
    if trimmed.is_empty() || trimmed == "." || trimmed == ".." {
        return None;
    }
    let stem = trimmed
        .split('.')
        .next()
        .unwrap_or("")
        .trim_end()
        .to_ascii_uppercase();
    let is_win_reserved = matches!(
        stem.as_str(),
        "CON"
            | "CONIN$"
            | "CONOUT$"
            | "CLOCK$"
            | "PRN"
            | "AUX"
            | "NUL"
            | "COM1"
            | "COM2"
            | "COM3"
            | "COM4"
            | "COM5"
            | "COM6"
            | "COM7"
            | "COM8"
            | "COM9"
            | "LPT1"
            | "LPT2"
            | "LPT3"
            | "LPT4"
            | "LPT5"
            | "LPT6"
            | "LPT7"
            | "LPT8"
            | "LPT9"
    );
    if is_win_reserved {
        return None;
    }
    if trimmed.len() <= 180 {
        return Some(trimmed.to_string());
    }
    // 超长文件名按字符边界截断并尽量保留后缀名。
    let (base, ext) = match trimmed.rfind('.') {
        Some(dot) if dot > 0 && trimmed.len() - dot <= 24 => (&trimmed[..dot], &trimmed[dot..]),
        _ => (trimmed, ""),
    };
    let keep = 180usize.saturating_sub(ext.len());
    let cut = base.floor_char_boundary(keep.min(base.len()));
    let short = format!("{}{}", base[..cut].trim_end_matches(['.', ' ']), ext);
    (!short.is_empty() && short != "." && short != "..").then_some(short)
}

/// 清洗单文件名（剥离任意前缀路径段），拦截目录穿越与非法字符。
pub fn safe_single_filename(raw: &str) -> String {
    let base = raw.rsplit(['/', '\\']).next().unwrap_or("");
    safe_component(base).unwrap_or_else(|| "downloaded-file.bin".into())
}

/// 为同名文件生成不冲突副本名（如 `a.tar.gz` -> `a (1).tar.gz`）。
pub fn numbered_name(clean_name: &str, n: usize) -> String {
    let (stem, ext) = if let Some(rest) = clean_name.strip_suffix(".tar.gz") {
        (rest, ".tar.gz")
    } else if let Some(rest) = clean_name.strip_suffix(".tar.xz") {
        (rest, ".tar.xz")
    } else if let Some(rest) = clean_name.strip_suffix(".tar.bz2") {
        (rest, ".tar.bz2")
    } else if let Some(dot) = clean_name.rfind('.')
        && dot > 0
        && clean_name.len() - dot <= 16
    {
        (&clean_name[..dot], &clean_name[dot..])
    } else {
        (clean_name, "")
    };
    format!("{stem} ({n}){ext}")
}

/// 校验目标下载目录不是软链且真实存在，并以 `0600` + `O_NOFOLLOW` + `create_new` 创建 `.part` 文件。
pub fn create_download_part_file(dest_dir: &Path, clean_name: &str) -> io::Result<(File, PathBuf)> {
    let meta = fs::symlink_metadata(dest_dir)?;
    if meta.file_type().is_symlink() || !meta.is_dir() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "destination is not a regular directory",
        ));
    }
    for _ in 0..8 {
        let part = dest_dir.join(transfer::part_name(clean_name));
        let mut opts = fs::OpenOptions::new();
        opts.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt as _;
            opts.mode(0o600).custom_flags(libc::O_NOFOLLOW);
        }
        match opts.open(&part) {
            Ok(file) => return Ok((file, part)),
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => continue,
            Err(e) => return Err(e),
        }
    }
    Err(io::Error::new(
        io::ErrorKind::AlreadyExists,
        "failed to create unique .part file",
    ))
}

/// 原子提交 `.part` 到目标目录，遇同名绝不静默覆盖（自动追加 ` (1)` / ` (2)`）。
pub fn commit_part_non_overwriting(
    part_path: &Path,
    dest_dir: &Path,
    clean_name: &str,
) -> Result<(PathBuf, String), String> {
    for n in 0..1000usize {
        let candidate = if n == 0 {
            clean_name.to_string()
        } else {
            numbered_name(clean_name, n)
        };
        let target = dest_dir.join(&candidate);
        match files::move_new(part_path, &target) {
            Ok(()) => return Ok((target, candidate)),
            Err(Trouble::Taken) => continue,
            Err(Trouble::Other(msg)) if msg.contains("exist") || msg.contains("存在") => continue,
            Err(why) => {
                let _ = fs::remove_file(part_path);
                return Err(format!("{why:?}"));
            }
        }
    }
    let _ = fs::remove_file(part_path);
    Err(i18n::tr("同名文件过多，无法保存", "Too many duplicate filenames").into())
}

/// 在下载目录内分配不冲突的顶层文件夹名（仅 `trzsz -d` 使用）。
pub fn allocate_non_overwriting_dir(dest_dir: &Path, base_name: &str) -> Result<String, String> {
    let meta = fs::symlink_metadata(dest_dir).map_err(|e| e.to_string())?;
    if meta.file_type().is_symlink() || !meta.is_dir() {
        return Err(i18n::tr("目标目录不安全", "Destination folder is unsafe").into());
    }
    for n in 0..1000usize {
        let candidate = if n == 0 {
            base_name.to_string()
        } else {
            format!("{base_name} ({n})")
        };
        let target = dest_dir.join(&candidate);
        if fs::symlink_metadata(&target).is_err() {
            match fs::create_dir(&target) {
                Ok(()) => return Ok(candidate),
                Err(e) if e.kind() == io::ErrorKind::AlreadyExists => continue,
                Err(e) => return Err(e.to_string()),
            }
        }
    }
    Err(i18n::tr("同名文件夹过多，无法创建", "Too many duplicate folders").into())
}

/// 析构时自动删除未提交的 `.part` 临时文件。
pub struct PartGuard(pub Option<PathBuf>);

impl PartGuard {
    pub fn disarm(&mut self) {
        self.0 = None;
    }
}

impl Drop for PartGuard {
    fn drop(&mut self) {
        if let Some(path) = self.0.take() {
            let _ = fs::remove_file(&path);
        }
    }
}

/// 供「仅填入转义文件路径」使用的 POSIX 单引号转义（剥除换行与控制字符，不带回车）。
pub fn shell_escape_paths(paths: &[PathBuf]) -> String {
    paths
        .iter()
        .map(|p| {
            let clean: String = p
                .to_string_lossy()
                .chars()
                .filter(|c| !c.is_control())
                .collect();
            let escaped = clean.replace('\'', "'\\''");
            format!("'{escaped}'")
        })
        .collect::<Vec<_>>()
        .join(" ")
}

/// 供浮层「打开目录」按钮安全打开本机文件夹（自测模式下直接跳过避免弹系统窗口）。
pub fn open_local_folder(dir: &Path) {
    #[cfg(feature = "selftest")]
    {
        let _ = dir;
    }
    #[cfg(not(feature = "selftest"))]
    {
        #[cfg(not(target_os = "windows"))]
        if !dir.is_absolute() {
            return;
        }
        let Ok(meta) = fs::symlink_metadata(dir) else {
            return;
        };
        if meta.file_type().is_symlink() || !meta.is_dir() {
            return;
        }
        #[cfg(target_os = "macos")]
        let mut cmd = {
            let mut c = std::process::Command::new("/usr/bin/open");
            c.arg(dir);
            c
        };
        #[cfg(target_os = "windows")]
        let mut cmd = {
            let mut c = std::process::Command::new("explorer.exe");
            c.arg(dir);
            c
        };
        #[cfg(not(any(target_os = "macos", target_os = "windows")))]
        let mut cmd = {
            let mut c = std::process::Command::new("xdg-open");
            c.arg(dir);
            c
        };
        if let Ok(mut child) = cmd
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .spawn()
        {
            let _ = std::thread::Builder::new()
                .name("open-dir-reap".into())
                .spawn(move || {
                    let _ = child.wait();
                });
        }
    }
}

pub fn short_dir_label(dir: &Path) -> String {
    if let Some(home) = std::env::home_dir()
        && let Ok(rest) = dir.strip_prefix(&home)
    {
        if rest.as_os_str().is_empty() {
            return "~".into();
        }
        return format!("~/{}", rest.to_string_lossy().replace('\\', "/"));
    }
    dir.to_string_lossy().into_owned()
}

pub fn format_bytes(bytes: u64) -> String {
    const KB: f64 = 1024.0;
    const MB: f64 = 1024.0 * KB;
    const GB: f64 = 1024.0 * MB;
    let b = bytes as f64;
    if b < KB {
        format!("{bytes} B")
    } else if b < MB {
        format!("{:.1} KB", b / KB)
    } else if b < GB {
        format!("{:.1} MB", b / MB)
    } else {
        format!("{:.2} GB", b / GB)
    }
}

pub fn format_speed(bps: u64) -> String {
    if bps == 0 {
        "—".into()
    } else {
        format!("{}/s", format_bytes(bps))
    }
}

pub fn format_eta(secs: Option<u64>) -> String {
    match (i18n::live(), secs) {
        (_, None) => String::new(),
        (Lang::ZhCn, Some(s)) if s < 60 => format!("剩 {s:02}s"),
        (Lang::ZhCn, Some(s)) => format!("剩 {}m{:02}s", s / 60, s % 60),
        (Lang::En, Some(s)) if s < 60 => format!("{s:02}s left"),
        (Lang::En, Some(s)) => format!("{}m{:02}s left", s / 60, s % 60),
    }
}

/// 待上传的一个文件或目录条目（已过滤软链接、限深与限量）。
#[derive(Clone, Debug)]
pub struct UploadItem {
    pub local_path: PathBuf,
    pub rel_parts: Vec<String>,
    pub path_id: u32,
    pub is_dir: bool,
    pub mtime_secs: u64,
    pub mode: u32,
}

pub fn collect_upload_items(paths: &[PathBuf], allow_dir: bool) -> Result<(Vec<UploadItem>, u64), String> {
    let mut items = Vec::new();
    let mut total_bytes = 0u64;
    for (idx, root) in paths.iter().enumerate() {
        let Ok(meta) = fs::symlink_metadata(root) else {
            continue;
        };
        if meta.file_type().is_symlink() {
            continue;
        }
        let Some(name_os) = root.file_name() else {
            continue;
        };
        let clean_name = safe_single_filename(&name_os.to_string_lossy());
        let path_id = idx as u32;
        if meta.is_dir() {
            if !allow_dir {
                continue;
            }
            walk_upload_dir(
                root,
                vec![clean_name],
                path_id,
                0,
                &mut items,
                &mut total_bytes,
            )?;
        } else if meta.is_file() {
            if items.len() >= MAX_TRANSFER_ITEMS {
                return Err(i18n::tr("单次上传条目超过上限（10,000）", "Upload exceeds 10,000 item limit").into());
            }
            total_bytes = total_bytes.saturating_add(meta.len());
            items.push(UploadItem {
                local_path: root.clone(),
                rel_parts: vec![clean_name],
                path_id,
                is_dir: false,
                mtime_secs: meta_mtime(&meta),
                mode: meta_mode(&meta),
            });
        }
    }
    Ok((items, total_bytes))
}

fn walk_upload_dir(
    dir: &Path,
    rel_parts: Vec<String>,
    path_id: u32,
    depth: usize,
    out: &mut Vec<UploadItem>,
    total_bytes: &mut u64,
) -> Result<(), String> {
    if depth > MAX_TRANSFER_DEPTH {
        return Err(i18n::tr("目录层级超过 32 层上限", "Directory nesting exceeds 32 levels").into());
    }
    if out.len() >= MAX_TRANSFER_ITEMS {
        return Err(i18n::tr("单次上传条目超过上限（10,000）", "Upload exceeds 10,000 item limit").into());
    }
    out.push(UploadItem {
        local_path: dir.to_path_buf(),
        rel_parts: rel_parts.clone(),
        path_id,
        is_dir: true,
        mtime_secs: 0,
        mode: 0o755,
    });
    let mut children: Vec<_> = fs::read_dir(dir)
        .map_err(|e| format!("{}: {e}", dir.display()))?
        .flatten()
        .collect();
    children.sort_by_key(|e| e.file_name());
    for entry in children {
        let p = entry.path();
        let Ok(meta) = fs::symlink_metadata(&p) else {
            continue;
        };
        if meta.file_type().is_symlink() {
            continue;
        }
        let Some(name) = entry.file_name().to_str().and_then(safe_component) else {
            continue;
        };
        let mut next_parts = rel_parts.clone();
        next_parts.push(name);
        if meta.is_dir() {
            walk_upload_dir(&p, next_parts, path_id, depth + 1, out, total_bytes)?;
        } else if meta.is_file() {
            if out.len() >= MAX_TRANSFER_ITEMS {
                return Err(i18n::tr("单次上传条目超过上限（10,000）", "Upload exceeds 10,000 item limit").into());
            }
            *total_bytes = total_bytes.saturating_add(meta.len());
            out.push(UploadItem {
                local_path: p,
                rel_parts: next_parts,
                path_id,
                is_dir: false,
                mtime_secs: meta_mtime(&meta),
                mode: meta_mode(&meta),
            });
        }
    }
    Ok(())
}

fn meta_mtime(meta: &fs::Metadata) -> u64 {
    meta.modified()
        .ok()
        .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
        .map_or(0, |d| d.as_secs())
}

fn meta_mode(meta: &fs::Metadata) -> u32 {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        meta.permissions().mode() & 0o777
    }
    #[cfg(not(unix))]
    {
        let _ = meta;
        0o644
    }
}

pub fn summarize_dropped_paths(paths: &[PathBuf]) -> (String, bool) {
    let mut total_bytes = 0u64;
    let mut has_dir = false;
    let mut first_name = String::new();
    let mut valid_count = 0usize;
    for path in paths {
        let Ok(meta) = fs::symlink_metadata(path) else {
            continue;
        };
        if valid_count == 0 {
            first_name = path
                .file_name()
                .map(|s| s.to_string_lossy().into_owned())
                .unwrap_or_else(|| path.to_string_lossy().into_owned());
        }
        valid_count += 1;
        if meta.is_dir() {
            has_dir = true;
        } else if meta.is_file() {
            total_bytes = total_bytes.saturating_add(meta.len());
        }
    }
    if valid_count == 0 {
        return (String::new(), false);
    }
    let label = if valid_count == 1 {
        if has_dir {
            match i18n::live() {
                Lang::ZhCn => format!("{first_name}（文件夹）"),
                Lang::En => format!("{first_name} (folder)"),
            }
        } else {
            format!("{first_name} ({})", format_bytes(total_bytes))
        }
    } else if has_dir {
        match i18n::live() {
            Lang::ZhCn => format!("{first_name} 等 {valid_count} 项"),
            Lang::En => format!("{first_name} +{} more", valid_count - 1),
        }
    } else {
        match i18n::live() {
            Lang::ZhCn => format!("{first_name} 等 {valid_count} 项 ({})", format_bytes(total_bytes)),
            Lang::En => format!(
                "{first_name} +{} more ({})",
                valid_count - 1,
                format_bytes(total_bytes)
            ),
        }
    };
    (label, has_dir)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sanitize_blocks_traversal_bidi_and_reserved() {
        assert_eq!(safe_component(".."), None);
        assert_eq!(safe_component("."), None);
        assert_eq!(safe_component("a/b"), None);
        assert_eq!(safe_component("CON"), None);
        assert_eq!(safe_component("nul.txt"), None);
        assert_eq!(safe_single_filename("../../etc/passwd"), "passwd");
        assert_eq!(safe_single_filename("..\\..\\evil.bat"), "evil.bat");
        assert_eq!(safe_single_filename("bad\u{202E}sh.txt"), "bad_sh.txt");
        assert_eq!(safe_single_filename(".."), "downloaded-file.bin");
        assert_eq!(numbered_name("backup.tar.gz", 2), "backup (2).tar.gz");
        assert_eq!(numbered_name("app.log", 1), "app (1).log");
    }

    #[test]
    fn shell_escape_quotes_spaces_and_single_quotes() {
        let out = shell_escape_paths(&[
            PathBuf::from("/tmp/my file.txt"),
            PathBuf::from("/tmp/it's\nwild.sh"),
        ]);
        assert_eq!(out, "'/tmp/my file.txt' '/tmp/it'\\''swild.sh'");
        assert!(!out.contains('\n') && !out.contains('\r'));
    }

    #[test]
    fn router_passes_plain_text_and_splits_split_chunk_triggers() {
        let router = StreamRouter::new();
        let mut seen = Vec::new();
        assert!(!router.ingest(b"ls -la\r\nhello world\r\n", |s| seen.extend_from_slice(s)));
        assert_eq!(seen, b"ls -la\r\nhello world\r\n");

        // 单字节 `:`（如 vim 命令模式）和 `*` 必须立即直通，绝不扣留。
        seen.clear();
        assert!(!router.ingest(b":", |s| seen.extend_from_slice(s)));
        assert_eq!(seen, b":");
        seen.clear();
        assert!(!router.ingest(b"host:~$ *", |s| seen.extend_from_slice(s)));
        assert_eq!(seen, b"host:~$ *");

        // 逐字节拆分的 trzsz 触发头仍可命中，且无残留管道。
        let trz_hdr = b"::TRZSZ:TRANSFER:S:1.1.8:0\r\n";
        let mut triggered = false;
        for &b in trz_hdr {
            if router.ingest(&[b], |_| {}) {
                triggered = true;
                break;
            }
        }
        assert!(triggered, "逐字节 trzsz 触发头未命中");
        assert!(matches!(
            router.take_pending().unwrap().0,
            TransferTrigger::TrzszDownload { .. }
        ));
        router.release_pipe();

        // 合法 CRC-16 的 Zmodem ZRQINIT 逐字节触发头；错 CRC 的必须直通。
        seen.clear();
        assert!(!router.ingest(b"**\x18B0000000000ffff", |s| seen.extend_from_slice(s)));
        assert_eq!(seen, b"**\x18B0000000000ffff");
        let init_hdr = crate::zmodem::encode_hex_header(0, [0, 0, 0, 0], false);
        let mut z_triggered = false;
        for &b in &init_hdr {
            if router.ingest(&[b], |_| {}) {
                z_triggered = true;
                break;
            }
        }
        assert!(z_triggered, "逐字节 Zmodem ZRQINIT 触发头未命中");
        let (ztrig, _, _, _) = router.take_pending().unwrap();
        assert_eq!(ztrig, TransferTrigger::ZmodemDownload);
        router.release_pipe();

        // 跨包拆分的 trzsz 触发头（整段带 \x1b7 前缀）。
        seen.clear();
        assert!(!router.ingest(b"prompt$ \x1b7::TRZSZ:TRAN", |s| seen.extend_from_slice(s)));
        assert!(router.ingest(b"SFER:S:1.1.8:9852472064900:50545\r\r\n#CFG:abc", |s| {
            seen.extend_from_slice(s)
        }));
        assert_eq!(seen, b"prompt$ ");
        let (trig, mut rx, _, _) = router.take_pending().unwrap();
        assert!(matches!(trig, TransferTrigger::TrzszDownload { .. }));
        assert_eq!(rx.try_recv().unwrap(), b"#CFG:abc");
    }
}
