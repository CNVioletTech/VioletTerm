//! 上传和下载。先传到旁边一个 `.part` 结尾的临时文件，核对过大小再换成正式名字，
//! 所以中途断线或取消，都不会留下一个看着完整的坏文件。

use crate::{
    files::{DEEPEST, Entry, Kind, Lane, Leftover, Place, Sftp, Side, Trouble, blocking, mode_of, move_new},
    ssh::runtime,
};
use futures::{
    StreamExt as _, TryStreamExt as _,
    channel::{mpsc as ui_mpsc, oneshot},
    stream::{self, FuturesOrdered, FuturesUnordered},
};
use russh_sftp::{
    client::error::Error as SftpError,
    protocol::{FileAttributes, OpenFlags, SftpHandle, SftpString, StatusCode},
};
use std::{
    collections::HashMap,
    fs::{self, File},
    io::{self, Read as _, Write as _},
    path::Path,
    sync::{
        Arc, Condvar, Mutex, OnceLock,
        atomic::{AtomicU8, AtomicU64, AtomicUsize, Ordering},
    },
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};
use tokio::sync::{Semaphore, mpsc, watch};

/// 一块数据多大。服务器都认 32 KB。
const CHUNK: usize = 32 * 1024;
/// 一次从磁盘读多少。
const GULP: u64 = 256 * 1024;
/// 传文件夹时，里面同时传几个文件。小文件多的时候快很多。
const FILES_AT_ONCE: usize = 8;
/// 下载时最多超前要这么多块。
const AHEAD: usize = 128;
/// 一次最多传这么多个文件。正常用不到，防服务器没完没了地给。
const MOST_FILES: usize = 2_000_000;
/// 断线后最多花几秒去删半截文件。
const CLEANUP: Duration = Duration::from_secs(5);

/// 一次传输走到哪一步了。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
pub enum Stage {
    Waiting,
    /// 正在数文件夹里有多少东西。
    Counting,
    Moving,
}

/// 界面和后台共用的进度表。
pub struct Meter {
    done: AtomicU64,
    total: AtomicU64,
    stage: AtomicU8,
    stop: watch::Sender<bool>,
    /// 断线时没来得及收拾的，重新连上后再收拾。
    left: Mutex<Vec<Leftover>>,
}

impl Meter {
    pub fn new(total: u64) -> Arc<Self> {
        Arc::new(Self {
            done: AtomicU64::new(0),
            total: AtomicU64::new(total),
            stage: AtomicU8::new(Stage::Waiting as u8),
            stop: watch::Sender::new(false),
            left: Mutex::default(),
        })
    }

    pub fn done(&self) -> u64 {
        self.done.load(Ordering::Relaxed)
    }

    pub fn total(&self) -> u64 {
        self.total.load(Ordering::Relaxed)
    }

    pub fn stage(&self) -> Stage {
        match self.stage.load(Ordering::Relaxed) {
            0 => Stage::Waiting,
            1 => Stage::Counting,
            _ => Stage::Moving,
        }
    }

    pub fn stop(&self) {
        self.stop.send_replace(true);
    }

    fn is_stopped(&self) -> bool {
        *self.stop.borrow()
    }

    pub fn take_left(&self) -> Vec<Leftover> {
        std::mem::take(&mut self.left.lock().unwrap())
    }

    async fn stopped(&self) {
        let _ = self.stop.subscribe().wait_for(|stop| *stop).await;
    }

    fn add(&self, bytes: u64) {
        self.done.fetch_add(bytes, Ordering::Relaxed);
    }

    fn enter(&self, stage: Stage) {
        self.stage.store(stage as u8, Ordering::Relaxed);
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Answer {
    Skip,
    KeepBoth,
    Overwrite,
}

/// 目标位置有同名文件，等用户决定。
pub struct Question {
    pub from: Entry,
    pub there: Entry,
    pub reply: oneshot::Sender<Answer>,
}

#[derive(Debug, Default, PartialEq, Eq)]
pub struct Report {
    pub sent: usize,
    /// 用户选了“跳过”的。
    pub skipped: usize,
    /// 管道、设备这类传不了的。
    pub odd: usize,
    /// 文件夹里没传成的几个，和其中第一个的名字、原因。
    pub failed: usize,
    pub first: Option<(String, Trouble)>,
}

/// 传一个文件或一个文件夹。
pub struct Job {
    pub lane: Arc<Lane>,
    /// 同时只传几个，其余排队。
    pub turn: Arc<Semaphore>,
    pub from: Entry,
    /// 放到哪个文件夹里。
    pub to: Place,
    pub meter: Arc<Meter>,
    /// 界面上的哪一行，提问时带上。
    pub row: usize,
    pub claimed: Arc<Claimed>,
    pub ask: ui_mpsc::UnboundedSender<(usize, Question)>,
}

fn active_jobs() -> &'static (Mutex<usize>, Condvar) {
    static JOBS: OnceLock<(Mutex<usize>, Condvar)> = OnceLock::new();
    JOBS.get_or_init(|| (Mutex::new(0), Condvar::new()))
}

struct ActiveJob;

impl ActiveJob {
    fn enter() -> Self {
        let (count, _) = active_jobs();
        *count.lock().unwrap() += 1;
        Self
    }
}

impl Drop for ActiveJob {
    fn drop(&mut self) {
        let (count, wake) = active_jobs();
        let mut n = count.lock().unwrap();
        *n = n.saturating_sub(1);
        if *n == 0 {
            wake.notify_all();
        }
    }
}

/// 后台还有没有未收尾的传输（包括删 .part）。
pub fn is_idle() -> bool {
    *active_jobs().0.lock().unwrap() == 0
}

/// 等正在跑的传输任务全部收尾（包括删掉服务器上的 .part 文件），最多等 timeout。
pub fn wait_idle(timeout: Duration) {
    let (count, wake) = active_jobs();
    let deadline = Instant::now() + timeout;
    let mut n = count.lock().unwrap();
    while *n > 0 {
        let Some(left) = deadline.checked_duration_since(Instant::now()) else {
            break;
        };
        let (guard, wait) = wake.wait_timeout(n, left).unwrap();
        n = guard;
        if wait.timed_out() {
            break;
        }
    }
}

/// 开始传。不等结果也会传完；要停就叫 meter 停，停之前会把半截文件删掉。
pub fn start(job: Job) -> oneshot::Receiver<Result<Report, Trouble>> {
    let (tell, end) = oneshot::channel();
    let active = ActiveJob::enter();
    runtime().spawn(async move {
        let _active = active;
        let _ = tell.send(job.run().await);
    });
    end
}

#[derive(Default)]
struct Plan {
    /// 要建的文件夹和它的权限，一层一层来，外面的在前。
    folders: Vec<Vec<(Place, Option<u32>)>>,
    files: Vec<(Entry, Place)>,
    odd: usize,
    failed: Vec<(String, Trouble)>,
}

/// 往下走的一个文件夹。
struct Step {
    from: Place,
    to: Place,
    mode: Option<u32>,
    real: Place,
    /// 走到这里之前，每次顺着链接跳走时人在哪。用来发现绕圈。
    trail: Vec<Place>,
}

/// 一起传的这一批已经用掉的名字，和是谁用的。服务器分大小写、本地磁盘不分时，
/// README 和 readme 会落到同一个文件上，第二个要另起名字，不能盖掉刚传好的。
#[derive(Default)]
pub struct Claimed(Mutex<HashMap<Place, Place>>);

impl Claimed {
    /// 占下 to 给 from 用。自己占过的（重试时）还算自己的。
    fn take(&self, to: &Place, from: &Place) -> bool {
        let key = match to {
            Place::Local(path) => Place::Local(path.to_string_lossy().to_lowercase().into()),
            Place::Remote(_) => to.clone(),
        };
        self.0.lock().unwrap().entry(key).or_insert_with(|| from.clone()) == from
    }
}

impl Job {
    async fn or_stop<T>(&self, work: impl Future<Output = Result<T, Trouble>>) -> Result<T, Trouble> {
        tokio::select! {
            biased;
            _ = self.meter.stopped() => Err(Trouble::Stopped),
            got = work => got,
        }
    }

    async fn run(&self) -> Result<Report, Trouble> {
        self.lane.note(self.work().await)
    }

    async fn work(&self) -> Result<Report, Trouble> {
        let turn = async { self.turn.acquire().await.map_err(|_| Trouble::Stopped) };
        let _turn = self.or_stop(turn).await?;
        self.meter.enter(Stage::Counting);
        self.or_stop(async { Ok(self.lane.wake().await) }).await?;
        let plan = self.or_stop(self.plan()).await?;
        let total = plan.files.iter().map(|(from, _)| from.size).sum();
        self.meter.total.store(total, Ordering::Relaxed);
        let there = self.or_stop(self.make_folders(&plan)).await?;
        self.meter.enter(Stage::Moving);

        let alone = plan.folders.is_empty();
        let (sent, skipped) = (AtomicUsize::new(0), AtomicUsize::new(0));
        let failed = Mutex::new(plan.failed);
        let fatal = Mutex::new(None);
        let each = |(from, to): &(Entry, Place)| {
            let (from, to) = (from.clone(), to.clone());
            let (sent, skipped, failed, fatal) = (&sent, &skipped, &failed, &fatal);
            let there = &there;
            async move {
                match self.one(&from, to, there).await {
                    Ok(true) => _ = sent.fetch_add(1, Ordering::Relaxed),
                    Ok(false) => _ = skipped.fetch_add(1, Ordering::Relaxed),
                    // 断线、磁盘满，后面的也不用试了；别的只是这一个不行。
                    Err(why @ (Trouble::Lost | Trouble::Full | Trouble::Stopped)) => {
                        fatal.lock().unwrap().get_or_insert(why);
                        self.meter.stop();
                    }
                    Err(why) => failed.lock().unwrap().push((from.name.clone(), why)),
                }
            }
        };
        stream::iter(&plan.files).for_each_concurrent(FILES_AT_ONCE, each).await;

        if let Some(why) = fatal.into_inner().unwrap() {
            return Err(why);
        }
        let mut failed = failed.into_inner().unwrap();
        if alone && let Some((_, why)) = failed.pop() {
            return Err(why);
        }
        Ok(Report {
            sent: sent.into_inner(),
            skipped: skipped.into_inner(),
            odd: plan.odd,
            failed: failed.len(),
            first: failed.into_iter().next(),
        })
    }

    /// 数清楚要传哪些。链接当成它指向的东西传，绕回自己的不跟。
    async fn plan(&self) -> Result<Plan, Trouble> {
        // 列表可能是一会儿之前的，先看一眼现在的样子。
        let from = &self.from.place;
        let now = self.lane.info(from).await?.ok_or(Trouble::Missing(from.side()))?;
        let to = self.to.receive(&self.from);
        let mut plan = Plan::default();
        let mut level = match now.kind {
            Kind::Other => return Err(Trouble::Odd),
            Kind::File => {
                plan.files.push((Entry { name: self.from.name.clone(), ..now }, to));
                return Ok(plan);
            }
            Kind::Folder => {
                let real = self.lane.real(from).await?;
                vec![Step { from: from.clone(), to, mode: now.mode, real, trail: Vec::new() }]
            }
        };
        while !level.is_empty() {
            if plan.folders.len() > DEEPEST || plan.files.len() > MOST_FILES {
                return Err(Trouble::Huge);
            }
            plan.folders.push(level.iter().map(|step| (step.to.clone(), step.mode)).collect());
            let look = |step: Step| async move {
                let found = self.lane.list(&step.from).await;
                (step, found)
            };
            let looked: Vec<_> =
                stream::iter(level).map(look).buffer_unordered(FILES_AT_ONCE).collect().await;
            level = Vec::new();
            for (step, found) in looked {
                let found = match found {
                    Ok(found) => found,
                    Err(Trouble::Lost) => return Err(Trouble::Lost),
                    Err(why) => {
                        plan.failed.push((step.from.shown(), why));
                        continue;
                    }
                };
                for entry in found {
                    let to = step.to.receive(&entry);
                    match entry.kind {
                        Kind::File => plan.files.push((entry, to)),
                        Kind::Other => plan.odd += 1,
                        Kind::Folder => {
                            let mut trail = step.trail.clone();
                            let real = if entry.link {
                                let real = self.lane.real(&entry.place).await?;
                                trail.push(step.real.clone());
                                if trail.iter().any(|past| past.is_inside(&real)) {
                                    continue;
                                }
                                real
                            } else {
                                step.real.join(&entry.name)
                            };
                            let mode = entry.mode;
                            level.push(Step { from: entry.place, to, mode, real, trail });
                        }
                    }
                }
            }
        }
        Ok(plan)
    }

    /// 建好文件夹。原来就有的合在一起，顺便记下服务器上里面已经有什么，省得一个个问。
    async fn make_folders(&self, plan: &Plan) -> Result<HashMap<Place, Entry>, Trouble> {
        let mut there = HashMap::new();
        for level in &plan.folders {
            let make = |(to, mode): &(Place, Option<u32>)| {
                let (to, mode) = (to.clone(), *mode);
                async move {
                    let Err(why) = self.lane.make_folder(&to, mode).await else {
                        return Ok(Vec::new());
                    };
                    match self.lane.info(&to).await? {
                        Some(old) if old.kind != Kind::Folder => Err(Trouble::Clash),
                        Some(_) if to.side() == Side::Remote => self.lane.list(&to).await,
                        Some(_) => Ok(Vec::new()),
                        None => Err(why),
                    }
                }
            };
            let found: Vec<_> =
                stream::iter(level).map(make).buffer_unordered(FILES_AT_ONCE).try_collect().await?;
            there.extend(found.into_iter().flatten().map(|entry| (entry.place.clone(), entry)));
        }
        Ok(there)
    }

    /// 传一个文件。用户选了跳过就返回 false。
    async fn one(
        &self,
        from: &Entry,
        mut to: Place,
        there: &HashMap<Place, Entry>,
    ) -> Result<bool, Trouble> {
        if self.meter.is_stopped() {
            return Err(Trouble::Stopped);
        }
        let mine = self.claimed.take(&to, &from.place);
        if !mine {
            to = self.or_stop(self.free_name(&to, &from.place)).await?;
        }
        let old = match to.side() {
            _ if !mine => None,
            // 传文件夹时已经看过了。
            Side::Remote if self.from.kind == Kind::Folder => there.get(&to).cloned(),
            _ => self.or_stop(self.lane.info(&to)).await?,
        };
        let mut replace = false;
        if let Some(old) = old {
            if old.kind != Kind::File {
                return Err(Trouble::Clash);
            }
            match self.or_stop(self.ask(from, old)).await? {
                Answer::Overwrite => replace = true,
                Answer::KeepBoth => to = self.or_stop(self.free_name(&to, &from.place)).await?,
                Answer::Skip => {
                    self.meter.total.fetch_sub(from.size, Ordering::Relaxed);
                    return Ok(false);
                }
            }
        }
        match (&from.place, &to) {
            (Place::Local(path), Place::Remote(to)) => self.upload(path, to, replace).await?,
            (Place::Remote(path), Place::Local(to)) => self.download(path, to, replace).await?,
            _ => unreachable!(
                "{}",
                crate::i18n::tr(
                    "只在本地和服务器之间传",
                    "transfers only happen between local and remote",
                )
            ),
        }
        Ok(true)
    }

    async fn ask(&self, from: &Entry, there: Entry) -> Result<Answer, Trouble> {
        let (reply, answer) = oneshot::channel();
        let question = Question { from: from.clone(), there, reply };
        let _ = self.ask.unbounded_send((self.row, question));
        answer.await.map_err(|_| Trouble::Stopped)
    }

    async fn free_name(&self, taken: &Place, from: &Place) -> Result<Place, Trouble> {
        let folder = taken.parent().ok_or(Trouble::Refused)?;
        let shown = taken.shown();
        let name = shown.rsplit(['/', '\\']).next().unwrap_or(&shown);
        for number in 1.. {
            let next = folder.join(&numbered(name, number));
            if self.lane.info(&next).await?.is_none() && self.claimed.take(&next, from) {
                return Ok(next);
            }
        }
        unreachable!()
    }

    async fn upload(&self, from: &Path, to: &SftpString, replace: bool) -> Result<(), Trouble> {
        let sftp = self.or_stop(self.lane.sftp()).await?;
        // 盖掉一个链接时，换的是它指向的那个文件，链接本身留着。
        let to = if replace { self.or_stop(sftp.real(to)).await? } else { to.clone() };
        let to = &to;
        let old = match replace {
            true => Some(self.or_stop(async { Ok(sftp.raw.stat(to).await?.attrs) }).await?),
            false => None,
        };
        let path = from.to_path_buf();
        let (file, size, mode, modified) = blocking(move || {
            let file = File::open(path)?;
            let seen = file.metadata()?;
            Ok((file, seen.len(), mode_of(&seen), seen.modified().ok()))
        })
        .await?;
        // 盖掉旧文件时沿用它的权限，免得网站突然读不了。
        let mode = old.as_ref().and_then(|old| old.permissions).or(mode);
        let looks = FileAttributes { permissions: mode.map(|mode| mode & 0o777), ..Default::default() };

        let part = beside(to);
        let flags = OpenFlags::WRITE | OpenFlags::CREATE | OpenFlags::EXCLUDE;
        let handle = match sftp.raw.open(&part, flags, looks).await {
            Ok(made) => made.handle,
            Err(err) => {
                // 断线了，不知道服务器建了没有，重连后去看一眼。
                let why = err.into();
                if why == Trouble::Lost {
                    self.meter.left.lock().unwrap().push(Leftover::Part(part));
                }
                return Err(why);
            }
        };
        let moved = self.or_stop(self.push(&sftp, &handle, file)).await;
        let mut open = true;
        let finish = async {
            let sent = moved?;
            // 传着传着本地的文件变短了。变长的不算，正在写的日志就是这样。
            if sent < size {
                return Err(Trouble::Short);
            }
            if let Some(old) = &old {
                // 不是管理员就换不了主人，换不了算了。先换主人再定权限，反过来会丢掉特殊权限。
                let owner = FileAttributes { uid: old.uid, gid: old.gid, ..Default::default() };
                let _ = sftp.raw.fsetstat(&handle, owner).await;
                let bits = old.permissions.map(|mode| mode & 0o7777);
                let looks = FileAttributes { permissions: bits, ..Default::default() };
                let _ = sftp.raw.fsetstat(&handle, looks).await;
            }
            let when = modified
                .and_then(|time| time.duration_since(UNIX_EPOCH).ok())
                .and_then(|time| u32::try_from(time.as_secs()).ok());
            let times = FileAttributes { atime: when, mtime: when, ..Default::default() };
            let (_, seen) = tokio::join!(sftp.raw.fsetstat(&handle, times), sftp.raw.fstat(&handle));
            if seen?.attrs.size.is_some_and(|size| size != sent) {
                return Err(Trouble::Short);
            }
            // 关过的不能再关一次：服务器可能已经把这个号给了同时在传的另一个文件。
            open = false;
            sftp.raw.close(&handle).await?;
            match replace {
                true => sftp.replace(&part, to, &self.meter.left).await,
                false => sftp.rename(&part, to).await,
            }
        };
        let end = finish.await;
        // 旧文件还没安顿好时，要靠临时文件在不在来判断走到了哪一步，留着一起收拾。
        let busy = |left: &Leftover| matches!(left, Leftover::Old { part: with, .. } if *with == part);
        let busy = self.meter.left.lock().unwrap().iter().any(busy);
        if end.is_err() && !busy {
            let clean = async {
                if open {
                    let _ = sftp.raw.close(&handle).await;
                }
                sftp.raw.remove(&part).await
            };
            match tokio::time::timeout(CLEANUP, clean).await {
                Ok(Ok(_)) => {}
                Ok(Err(SftpError::Status(gone))) if gone.status_code == StatusCode::NoSuchFile => {}
                _ => self.meter.left.lock().unwrap().push(Leftover::Part(part)),
            }
        }
        end
    }

    async fn push(&self, sftp: &Sftp, handle: &SftpHandle, mut file: File) -> Result<u64, Trouble> {
        let (tx, mut rx) = mpsc::channel::<io::Result<Vec<u8>>>(1);
        tokio::task::spawn_blocking(move || {
            loop {
                let mut gulp = Vec::with_capacity(GULP as usize);
                let read = (&mut file).take(GULP).read_to_end(&mut gulp).map(|_| gulp);
                if matches!(&read, Ok(gulp) if gulp.is_empty()) {
                    return;
                }
                let failed = read.is_err();
                if tx.blocking_send(read).is_err() || failed {
                    return;
                }
            }
        });
        let mut flying = FuturesUnordered::new();
        let (mut gulp, mut at, mut offset, mut more) = (Vec::new(), 0, 0, true);
        loop {
            tokio::select! {
                biased;
                Some(sent) = flying.next(), if !flying.is_empty() => self.meter.add(sent?),
                seat = self.lane.flow.take(), if at < gulp.len() => {
                    let chunk = &gulp[at..gulp.len().min(at + CHUNK)];
                    let size = chunk.len() as u64;
                    let sent = sftp.raw.write_nowait(handle, offset, chunk)?;
                    flying.push(async move {
                        let sent = sent.await;
                        seat.done();
                        sent.map(|_| size)
                    });
                    at += chunk.len();
                    offset += size;
                }
                next = rx.recv(), if at == gulp.len() && more => match next {
                    Some(next) => (gulp, at) = (next?, 0),
                    None => more = false,
                },
                else => return Ok(offset),
            }
        }
    }

    async fn download(
        &self,
        from: &SftpString,
        to: &Path,
        replace: bool,
    ) -> Result<(), Trouble> {
        let sftp = self.or_stop(self.lane.sftp()).await?;
        let open = async {
            Ok(sftp.raw.open(from, OpenFlags::READ, FileAttributes::empty()).await?.handle)
        };
        let handle = self.or_stop(open).await?;
        // 列表可能是一会儿之前的，大小、时间、权限都以打开的这个为准。
        let seen = self.or_stop(async { Ok(sftp.raw.fstat(&handle).await?.attrs) }).await;
        let seen = match seen {
            Ok(seen) => seen,
            Err(why) => {
                let _ = tokio::time::timeout(CLEANUP, sftp.raw.close(handle)).await;
                return Err(why);
            }
        };
        let size = seen.size.unwrap_or(0);
        // 盖掉旧文件时先只让自己读写，放好之前再换成旧文件的权限。
        let mode = if replace { Some(0o600) } else { seen.permissions };
        let to = to.to_path_buf();
        let made = blocking(move || {
            let to = if replace { fs::canonicalize(to)? } else { to };
            let name = to.file_name().unwrap_or_default().to_string_lossy();
            let part = to.with_file_name(part_name(&name));
            let mut how = File::options();
            how.write(true).create_new(true);
            #[cfg(unix)]
            if let Some(mode) = mode {
                // 系统会按用户自己的习惯（umask）再收紧一点。
                std::os::unix::fs::OpenOptionsExt::mode(&mut how, mode & 0o777);
            }
            #[cfg(not(unix))]
            let _ = mode;
            Ok((how.open(&part)?, part, to))
        })
        .await;
        let end = match made {
            Err(why) => Err(why),
            Ok((file, part, to)) => {
                let pulled = self.or_stop(self.pull(&sftp, &handle, size, file)).await;
                let modified = seen.mtime;
                blocking(move || {
                    let end = pulled.and_then(|file| put_down(file, &part, &to, modified, replace));
                    if end.is_err() {
                        let _ = fs::remove_file(&part);
                    }
                    end
                })
                .await
            }
        };
        let _ = tokio::time::timeout(CLEANUP, sftp.raw.close(handle)).await;
        end
    }

    async fn pull(
        &self,
        sftp: &Sftp,
        handle: &SftpHandle,
        size: u64,
        mut file: File,
    ) -> Result<File, Trouble> {
        let (tx, mut rx) = mpsc::channel::<Vec<u8>>(8);
        let writing = tokio::task::spawn_blocking(move || -> io::Result<(File, u64)> {
            let mut wrote = 0;
            while let Some(data) = rx.blocking_recv() {
                file.write_all(&data)?;
                wrote += data.len() as u64;
            }
            Ok((file, wrote))
        });
        let mut flying = FuturesOrdered::new();
        let (mut offset, mut end) = (0, false);
        loop {
            // 大小写着 0 的不一定真是空的（比如 /proc 里的），一块一块读到头。
            let known = size > 0;
            let more = !end && if known { offset < size } else { flying.is_empty() };
            tokio::select! {
                biased;
                Some(got) = flying.next(), if !flying.is_empty() => {
                    let (asked, data): (usize, Vec<u8>) = got?;
                    if end || data.is_empty() {
                        end = true;
                        continue;
                    }
                    end = data.len() < asked;
                    self.meter.add(data.len() as u64);
                    // 写不进磁盘了，原因在 writing 里。
                    if tx.send(data).await.is_err() {
                        break;
                    }
                }
                // 前面一块迟迟不来时，后面到了的要先存着，不能没完没了地存。
                seat = self.lane.flow.take(), if more && flying.len() < AHEAD => {
                    let ask = if known { (size - offset).min(CHUNK as u64) } else { CHUNK as u64 };
                    let start = offset;
                    flying.push_back(async move {
                        let got = read_full(sftp, handle, start, ask as usize).await;
                        seat.done();
                        got.map(|data| (ask as usize, data))
                    });
                    offset += ask;
                }
                else => break,
            }
        }
        drop(tx);
        match writing.await {
            Ok(written) => match written? {
                // 传着传着服务器上的文件变短了。
                (_, wrote) if size > 0 && wrote != size => Err(Trouble::Short),
                (file, _) => Ok(file),
            },
            Err(err) => Err(Trouble::Other(err.to_string())),
        }
    }
}

/// 读满这一段，除非文件到头了。服务器一次可以少给。
async fn read_full(
    sftp: &Sftp,
    handle: &SftpHandle,
    offset: u64,
    size: usize,
) -> Result<Vec<u8>, SftpError> {
    let mut all = Vec::new();
    while all.len() < size {
        let rest = (size - all.len()) as u32;
        match sftp.raw.read(handle, offset + all.len() as u64, rest).await {
            Ok(got) if got.data.is_empty() => break,
            Ok(got) if all.is_empty() => all = got.data,
            Ok(got) => all.extend(got.data),
            Err(SftpError::Status(end)) if end.status_code == StatusCode::Eof => break,
            Err(err) => return Err(err),
        }
    }
    Ok(all)
}

/// 下载完了：改好时间，换成正式名字。
fn put_down(
    file: File,
    part: &Path,
    to: &Path,
    modified: Option<u32>,
    replace: bool,
) -> Result<(), Trouble> {
    if let Some(time) = modified {
        // 时间改不了不算失败。
        let _ = file.set_modified(UNIX_EPOCH + Duration::from_secs(time.into()));
    }
    // 网络盘满了、断了，有时到真正写进去这一步才报出来。这时候旧文件还在。
    flush(&file)?;
    drop(file);
    if !replace {
        // 传的时候冒出来一个同名的，不能悄悄盖掉。
        return move_new(part, to);
    }
    if let Ok(old) = fs::metadata(to) {
        let _ = fs::set_permissions(part, old.permissions());
    }
    Ok(fs::rename(part, to)?)
}

/// 让系统把内容真正写进磁盘。有的磁盘不支持，不算错。
pub(crate) fn flush(file: &File) -> io::Result<()> {
    #[cfg(unix)]
    let done = rustix::fs::fsync(file).map_err(io::Error::from);
    #[cfg(not(unix))]
    let done = file.sync_all();
    match done {
        Err(err) if matches!(err.kind(), io::ErrorKind::Unsupported | io::ErrorKind::InvalidInput) => Ok(()),
        done => done,
    }
}

/// 临时文件的名字。带上随机的几位，同时传同名文件也不会打架。
pub(crate) fn part_name(name: &str) -> String {
    static NEXT: AtomicU64 = AtomicU64::new(0);
    let now = SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default().as_nanos() as u64;
    let mark = (now / 1000).wrapping_mul(31).wrapping_add(NEXT.fetch_add(1, Ordering::Relaxed));
    // 文件名最长 255 字节，给后面留够。
    let short = &name[..name.floor_char_boundary(200)];
    format!(".{short}.{:08x}.part", mark as u32)
}

pub(crate) fn beside(to: &SftpString) -> SftpString {
    let cut = to.iter().rposition(|byte| *byte == b'/').map_or(0, |cut| cut + 1);
    let name = String::from_utf8_lossy(&to[cut..]);
    [&to[..cut], part_name(&name).as_bytes()].concat().into()
}

/// `app.conf` → `app (1).conf`，`site.tar.gz` → `site (1).tar.gz`。
fn numbered(name: &str, number: usize) -> String {
    // 开头的点是隐藏文件，不是后缀。
    let cut = match name.rfind('.') {
        Some(0) | None => name.len(),
        Some(cut) => name[..cut].strip_suffix(".tar").filter(|s| !s.is_empty()).map_or(cut, str::len),
    };
    format!("{} ({number}){}", &name[..cut], &name[cut..])
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn numbers_go_before_the_ending() {
        for (name, want) in [
            ("app.conf", "app (1).conf"),
            ("site.tar.gz", "site (1).tar.gz"),
            (".env", ".env (1)"),
            ("Makefile", "Makefile (1)"),
            (".tar.gz", ".tar (1).gz"),
            ("说明.md", "说明 (1).md"),
        ] {
            assert_eq!(numbered(name, 1), want);
        }
    }

    #[test]
    fn local_names_that_differ_only_in_case_do_not_meet() {
        let claimed = Claimed::default();
        let (local, remote) = (Place::Local("/a".into()), Place::Remote("/a".into()));
        let (one, two) = (remote.join("1"), remote.join("2"));
        assert!(claimed.take(&local.join("README"), &one) && !claimed.take(&local.join("readme"), &two));
        // 重试的时候还是自己的。
        assert!(claimed.take(&local.join("README"), &one));
        assert!(claimed.take(&remote.join("README"), &one) && claimed.take(&remote.join("readme"), &two));
        assert!(!claimed.take(&remote.join("readme"), &one));
    }

    #[test]
    fn part_names_are_short_and_never_the_same() {
        let long = "长".repeat(85);
        let (one, two) = (part_name(&long), part_name(&long));
        assert!(one.len() <= 255 && one != two);
        assert!(one.starts_with(".长") && one.ends_with(".part"));
    }
}

/// 要和服务器来往的，用系统自带的 sftp-server 测，Windows 上没有能用的。
#[cfg(all(test, unix))]
mod with_server {
    use super::*;
    use crate::files::testing::*;
    use std::os::unix::fs::{PermissionsExt as _, symlink};

    /// 看着随机、其实每次一样的内容。错位、漏块都看得出来。
    fn noise(size: usize) -> Vec<u8> {
        let mut state = 0x2545_f491_4f6c_dd1d_u64 ^ size as u64;
        let mut all = Vec::with_capacity(size + 8);
        while all.len() < size {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            all.extend(state.to_le_bytes());
        }
        all.truncate(size);
        all
    }

    struct Desk {
        lane: Arc<Lane>,
        turn: Arc<Semaphore>,
        ask: ui_mpsc::UnboundedSender<(usize, Question)>,
        questions: ui_mpsc::UnboundedReceiver<(usize, Question)>,
        server: tokio::process::Child,
    }

    impl Desk {
        async fn new() -> Self {
            let (lane, server) = lane().await;
            let (ask, questions) = ui_mpsc::unbounded();
            Self { lane, turn: Arc::new(Semaphore::new(2)), ask, questions, server }
        }

        async fn job(&self, from: &Place, to: &Place) -> Job {
            Job {
                lane: self.lane.clone(),
                turn: self.turn.clone(),
                from: self.lane.info(from).await.unwrap().unwrap(),
                to: to.clone(),
                meter: Meter::new(0),
                row: 7,
                claimed: Arc::default(),
                ask: self.ask.clone(),
            }
        }

        async fn send(&self, from: &Place, to: &Place) -> Result<Report, Trouble> {
            self.job(from, to).await.run().await
        }

        /// 传一次，路上每个问题都这么回答。返回结果和问了几次。
        async fn answer(&mut self, from: &Place, to: &Place, answer: Answer) -> (Report, usize) {
            let mut end = start(self.job(from, to).await);
            let mut asked = 0;
            loop {
                tokio::select! {
                    end = &mut end => return (end.unwrap().unwrap(), asked),
                    Some((7, question)) = self.questions.next() => {
                        asked += 1;
                        question.reply.send(answer).unwrap();
                    }
                }
            }
        }
    }

    fn folders<const N: usize>(room: &Room, names: [&str; N]) {
        for name in names {
            fs::create_dir_all(room.0.join(name)).unwrap();
        }
    }

    fn names(room: &Room, folder: &str) -> Vec<String> {
        let all = fs::read_dir(room.0.join(folder)).unwrap();
        let mut all: Vec<_> =
            all.map(|item| item.unwrap().file_name().into_string().unwrap()).collect();
        all.sort();
        all
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn files_arrive_unchanged_both_ways() {
        let desk = Desk::new().await;
        let room = Room::new("round");
        folders(&room, ["up", "there", "back"]);
        let when = UNIX_EPOCH + Duration::from_secs(1_700_000_000);
        for size in [0, 1, CHUNK - 1, CHUNK, CHUNK * 3 + 5, 9_000_001] {
            let (name, data) = (format!("文件 {size}.bin"), noise(size));
            fs::write(room.0.join("up").join(&name), &data).unwrap();
            File::options().write(true).open(room.0.join("up").join(&name)).unwrap()
                .set_modified(when).unwrap();
            for (from, to) in [
                (room.local("up"), room.remote("there")),
                (room.remote("there"), room.local("back")),
            ] {
                let job = desk.job(&from.join(&name), &to).await;
                let meter = job.meter.clone();
                assert_eq!(job.run().await, Ok(Report { sent: 1, ..Default::default() }));
                assert_eq!((meter.done(), meter.total()), (size as u64, size as u64));
            }
            for end in ["there", "back"] {
                let path = room.0.join(end).join(&name);
                assert!(fs::read(&path).unwrap() == data, "{size} 字节的在 {end} 对不上");
                assert_eq!(fs::metadata(&path).unwrap().modified().unwrap(), when);
            }
        }
        // 没有剩下临时文件
        assert_eq!(names(&room, "there").len(), 6);
        assert_eq!(names(&room, "back").len(), 6);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn whole_folders_go_and_merge() {
        let mut desk = Desk::new().await;
        let room = Room::new("folder");
        folders(&room, ["site/a/b", "site/空的", "there", "back"]);
        for number in 0..60 {
            fs::write(room.0.join(format!("site/a/{number}.txt")), noise(number * 100)).unwrap();
        }
        fs::write(room.0.join("site/a/b/深.txt"), "deep").unwrap();
        let (site, there) = (room.local("site"), room.remote("there"));
        let (first, asked) = desk.answer(&site, &there, Answer::Skip).await;
        assert_eq!((first.sent, first.failed, asked), (61, 0, 0));
        assert_eq!(names(&room, "there/site"), ["a", "空的"]);

        // 再传一次：文件夹合在一起，每个文件都问。
        fs::remove_file(room.0.join("there/site/a/5.txt")).unwrap();
        let (again, asked) = desk.answer(&site, &there, Answer::Skip).await;
        assert_eq!((again.sent, again.skipped, asked), (1, 60, 60));

        let (back, _) = desk.answer(&room.remote("there/site"), &room.local("back"), Answer::Skip).await;
        assert_eq!(back.sent, 61);
        for number in 0..60 {
            let got = fs::read(room.0.join(format!("back/site/a/{number}.txt"))).unwrap();
            assert!(got == noise(number * 100));
        }
        let (again, asked) =
            desk.answer(&room.remote("there/site"), &room.local("back"), Answer::KeepBoth).await;
        assert_eq!((again.sent, asked), (61, 61));
        assert_eq!(names(&room, "back/site/a/b"), ["深 (1).txt", "深.txt"]);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn same_names_do_what_was_chosen() {
        let mut desk = Desk::new().await;
        for up in [true, false] {
            let room = Room::new(if up { "same-up" } else { "same-down" });
            folders(&room, ["from", "to"]);
            fs::write(room.0.join("from/a.conf"), "new").unwrap();
            fs::write(room.0.join("to/a.conf"), "old").unwrap();
            let read = |name: &str| fs::read_to_string(room.0.join("to").join(name)).unwrap();
            let (from, to) = match up {
                true => (room.local("from"), room.remote("to")),
                false => (room.remote("from"), room.local("to")),
            };
            let from = from.join("a.conf");
            let (skip, _) = desk.answer(&from, &to, Answer::Skip).await;
            assert_eq!((skip.sent, skip.skipped, read("a.conf").as_str()), (0, 1, "old"));
            desk.answer(&from, &to, Answer::KeepBoth).await;
            assert_eq!((read("a.conf").as_str(), read("a (1).conf").as_str()), ("old", "new"));
            desk.answer(&from, &to, Answer::Overwrite).await;
            assert_eq!(read("a.conf"), "new");
            assert_eq!(names(&room, "to"), ["a (1).conf", "a.conf"]);

            // 同名的是文件夹，盖不了
            fs::remove_file(room.0.join("to/a.conf")).unwrap();
            folders(&room, ["to/a.conf"]);
            assert_eq!(desk.send(&from, &to).await, Err(Trouble::Clash));
        }
    }

    /// 传到一半取消：旧文件原样，不留半截文件。
    #[tokio::test(flavor = "multi_thread")]
    async fn stopping_leaves_nothing_behind() {
        let mut desk = Desk::new().await;
        for up in [true, false] {
            let room = Room::new(if up { "stop-up" } else { "stop-down" });
            folders(&room, ["from", "to"]);
            File::create(room.0.join("from/big")).unwrap().set_len(2 << 30).unwrap();
            fs::write(room.0.join("to/big"), "old").unwrap();
            let (from, to) = match up {
                true => (room.local("from/big"), room.remote("to")),
                false => (room.remote("from/big"), room.local("to")),
            };
            let job = desk.job(&from, &to).await;
            let meter = job.meter.clone();
            let end = start(job);
            let (_, question) = desk.questions.next().await.unwrap();
            question.reply.send(Answer::Overwrite).unwrap();
            while meter.done() < 1 << 20 {
                tokio::time::sleep(Duration::from_millis(1)).await;
            }
            assert_eq!(names(&room, "to").len(), 2, "传的时候应该有个临时文件");
            meter.stop();
            assert_eq!(end.await.unwrap(), Err(Trouble::Stopped));
            assert!(meter.done() < 2 << 30);
            assert_eq!(names(&room, "to"), ["big"]);
            assert_eq!(fs::read_to_string(room.0.join("to/big")).unwrap(), "old");
            assert!(meter.take_left().is_empty());
        }
    }

    /// 传到一半断线：正式名字下没有东西，服务器上剩的半截文件记了下来。
    #[tokio::test(flavor = "multi_thread")]
    async fn losing_the_server_never_fakes_a_whole_file() {
        for up in [true, false] {
            let mut desk = Desk::new().await;
            let room = Room::new(if up { "lost-up" } else { "lost-down" });
            folders(&room, ["from", "to"]);
            File::create(room.0.join("from/big")).unwrap().set_len(2 << 30).unwrap();
            let (from, to) = match up {
                true => (room.local("from/big"), room.remote("to")),
                false => (room.remote("from/big"), room.local("to")),
            };
            let job = desk.job(&from, &to).await;
            let meter = job.meter.clone();
            let end = start(job);
            while meter.done() < 1 << 20 {
                tokio::time::sleep(Duration::from_millis(1)).await;
            }
            desk.server.kill().await.unwrap();
            assert_eq!(end.await.unwrap(), Err(Trouble::Lost));
            assert!(!room.0.join("to/big").exists());
            let left = meter.take_left();
            assert_eq!((left.len(), names(&room, "to").len()), if up { (1, 1) } else { (0, 0) });

            if up {
                let (again, _server) = lane().await;
                assert_eq!(again.sweep(left).await, []);
                assert!(names(&room, "to").is_empty());
            }
        }
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn one_bad_file_does_not_stop_the_rest() {
        let desk = Desk::new().await;
        let room = Room::new("bad");
        folders(&room, ["from", "to/from/b.txt"]);
        for name in ["a.txt", "b.txt", "c.txt"] {
            fs::write(room.0.join("from").join(name), name).unwrap();
        }
        let report = desk.send(&room.local("from"), &room.remote("to")).await.unwrap();
        assert_eq!((report.sent, report.failed), (2, 1));
        assert_eq!(report.first, Some(("b.txt".into(), Trouble::Clash)));
        let gone = desk.job(&room.local("from/a.txt"), &room.remote("to")).await;
        fs::remove_file(room.0.join("from/a.txt")).unwrap();
        assert_eq!(gone.run().await, Err(Trouble::Missing(Side::Local)));
    }

    fn chmod(path: &Path, mode: u32) {
        fs::set_permissions(path, fs::Permissions::from_mode(mode)).unwrap();
    }

    fn mode(path: &Path) -> u32 {
        fs::metadata(path).unwrap().permissions().mode() & 0o7777
    }

    /// 盖掉旧文件时，权限照旧，链接还是链接。
    #[tokio::test(flavor = "multi_thread")]
    async fn replacing_keeps_permissions_and_links() {
        let mut desk = Desk::new().await;
        for up in [true, false] {
            let room = Room::new(if up { "keep-up" } else { "keep-down" });
            folders(&room, ["from", "to", "real"]);
            fs::write(room.0.join("from/run"), "new").unwrap();
            fs::write(room.0.join("real/run"), "old").unwrap();
            chmod(&room.0.join("real/run"), 0o750);
            symlink("../real/run", room.0.join("to/run")).unwrap();
            let (from, to) = match up {
                true => (room.local("from/run"), room.remote("to")),
                false => (room.remote("from/run"), room.local("to")),
            };
            desk.answer(&from, &to, Answer::Overwrite).await;
            assert!(fs::symlink_metadata(room.0.join("to/run")).unwrap().is_symlink());
            assert_eq!(fs::read_to_string(room.0.join("real/run")).unwrap(), "new");
            assert_eq!(mode(&room.0.join("real/run")), 0o750);
        }
    }

    /// 只有自己能看的文件，传上去也只有自己能看。
    #[tokio::test(flavor = "multi_thread")]
    async fn private_files_stay_private() {
        let desk = Desk::new().await;
        let room = Room::new("private");
        folders(&room, ["to"]);
        for (name, bits) in [("secret", 0o600), ("run.sh", 0o755)] {
            fs::write(room.0.join(name), "x").unwrap();
            chmod(&room.0.join(name), bits);
            desk.send(&room.local(name), &room.remote("to")).await.unwrap();
            assert_eq!(mode(&room.0.join("to").join(name)), bits);
            folders(&room, ["back"]);
            desk.send(&room.remote(name), &room.local("back")).await.unwrap();
            assert_eq!(mode(&room.0.join("back").join(name)), bits);
        }
        folders(&room, ["keys"]);
        chmod(&room.0.join("keys"), 0o700);
        desk.send(&room.local("keys"), &room.remote("to")).await.unwrap();
        desk.send(&room.remote("keys"), &room.local("back")).await.unwrap();
        assert_eq!((mode(&room.0.join("to/keys")), mode(&room.0.join("back/keys"))), (0o700, 0o700));
    }

    /// 停在同名询问的时候，服务器上的文件换了：传的是现在这个，完完整整。
    #[tokio::test(flavor = "multi_thread")]
    async fn a_file_that_changed_meanwhile_is_still_whole() {
        let mut desk = Desk::new().await;
        for up in [true, false] {
            let room = Room::new(if up { "changed-up" } else { "changed-down" });
            folders(&room, ["from", "to"]);
            fs::write(room.0.join("from/a"), "short").unwrap();
            fs::write(room.0.join("to/a"), "old").unwrap();
            let (from, to) = match up {
                true => (room.local("from/a"), room.remote("to")),
                false => (room.remote("from/a"), room.local("to")),
            };
            let end = start(desk.job(&from, &to).await);
            let (_, question) = desk.questions.next().await.unwrap();
            fs::write(room.0.join("from/a"), noise(200_000)).unwrap();
            question.reply.send(Answer::Overwrite).unwrap();
            assert_eq!(end.await.unwrap().unwrap().sent, 1);
            assert!(fs::read(room.0.join("to/a")).unwrap() == noise(200_000));
        }
    }

    /// 一批里两个文件落到同一个名字上，就算选了“都覆盖”，也不能盖掉同一批刚传好的。
    #[tokio::test(flavor = "multi_thread")]
    async fn one_batch_never_overwrites_itself() {
        let desk = Desk::new().await;
        let room = Room::new("batch");
        folders(&room, ["1", "2", "to"]);
        fs::write(room.0.join("1/README"), "one").unwrap();
        fs::write(room.0.join("2/readme"), "two").unwrap();
        let claimed = Arc::<Claimed>::default();
        for from in ["1/README", "2/readme"] {
            let mut job = desk.job(&room.remote(from), &room.local("to")).await;
            job.claimed = claimed.clone();
            assert_eq!(job.run().await.unwrap().sent, 1);
        }
        assert_eq!(names(&room, "to"), ["README", "readme (1)"]);
        assert_eq!(fs::read_to_string(room.0.join("to/README")).unwrap(), "one");
    }

    /// 上传到一半本地的文件变短了：说没传成，服务器上什么都不留。
    #[tokio::test(flavor = "multi_thread")]
    async fn a_local_file_that_shrank_is_not_whole() {
        let desk = Desk::new().await;
        let room = Room::new("shrank-up");
        folders(&room, ["to"]);
        let path = room.0.join("log");
        File::create(&path).unwrap().set_len(2 << 30).unwrap();
        let job = desk.job(&room.local("log"), &room.remote("to")).await;
        let meter = job.meter.clone();
        let end = start(job);
        while meter.done() < 1 << 20 {
            tokio::time::sleep(Duration::from_millis(1)).await;
        }
        File::options().write(true).open(&path).unwrap().set_len(1000).unwrap();
        assert_eq!(end.await.unwrap(), Err(Trouble::Short));
        assert!(names(&room, "to").is_empty());
    }

    /// 传着传着服务器上的文件变短了，不能当成传完了。
    #[tokio::test(flavor = "multi_thread")]
    async fn a_file_that_shrank_is_not_whole() {
        let desk = Desk::new().await;
        let room = Room::new("shrank");
        fs::write(room.0.join("a"), noise(100_000)).unwrap();
        let job = desk.job(&room.remote("a"), &room.local("")).await;
        let sftp = desk.lane.sftp().await.unwrap();
        let Place::Remote(at) = room.remote("a") else { unreachable!() };
        let open = sftp.raw.open(&at, OpenFlags::READ, FileAttributes::empty()).await.unwrap();
        for (size, whole) in [(100_000, true), (100_001, false), (500_000, false)] {
            let file = File::create(room.0.join("b")).unwrap();
            let end = job.pull(&sftp, &open.handle, size, file).await;
            assert_eq!(end.map(|_| ()), if whole { Ok(()) } else { Err(Trouble::Short) });
        }
    }

    /// 不会“改名并盖掉”的服务器，也能换掉旧文件，不留多余的东西。
    #[tokio::test(flavor = "multi_thread")]
    async fn plain_servers_can_replace_too() {
        let mut desk = Desk::new().await;
        (desk.lane, desk.server) = lane_that(false).await;
        let room = Room::new("plain");
        folders(&room, ["to"]);
        fs::write(room.0.join("a"), "new").unwrap();
        fs::write(room.0.join("to/a"), "old").unwrap();
        desk.answer(&room.local("a"), &room.remote("to"), Answer::Overwrite).await;
        assert_eq!(fs::read_to_string(room.0.join("to/a")).unwrap(), "new");
        assert_eq!(names(&room, "to"), ["a"]);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn no_permission_is_said_plainly() {
        let desk = Desk::new().await;
        let room = Room::new("denied");
        folders(&room, ["to", "secret"]);
        fs::write(room.0.join("a"), "x").unwrap();
        chmod(&room.0.join("to"), 0o555);
        let (local, remote) = (Trouble::Denied(Side::Local), Trouble::Denied(Side::Remote));
        assert_eq!(desk.send(&room.local("a"), &room.remote("to")).await, Err(remote.clone()));
        assert_eq!(desk.send(&room.remote("a"), &room.local("to")).await, Err(local.clone()));
        chmod(&room.0.join("a"), 0o000);
        assert_eq!(desk.send(&room.local("a"), &room.remote("secret")).await, Err(local));
        assert_eq!(desk.send(&room.remote("a"), &room.local("secret")).await, Err(remote));
        assert!(names(&room, "secret").is_empty());
        chmod(&room.0.join("to"), 0o755);
    }

    /// 链接绕圈不会没完没了；管道不会把人卡住。
    #[tokio::test(flavor = "multi_thread")]
    async fn loops_and_pipes_are_harmless() {
        let desk = Desk::new().await;
        let room = Room::new("loops");
        folders(&room, ["site/a", "other", "to", "back"]);
        fs::write(room.0.join("site/a/1"), "1").unwrap();
        fs::write(room.0.join("other/2"), "2").unwrap();
        symlink("..", room.0.join("site/a/up")).unwrap();
        symlink("../other", room.0.join("site/other")).unwrap();
        symlink("../site", room.0.join("other/site")).unwrap();
        symlink("nowhere", room.0.join("site/broken")).unwrap();
        let pipe = room.0.join("site/pipe");
        assert!(std::process::Command::new("mkfifo").arg(&pipe).status().unwrap().success());
        for (from, to, end) in [
            (room.local("site"), room.remote("to"), "to"),
            (room.remote("site"), room.local("back"), "back"),
        ] {
            let report = desk.send(&from, &to).await.unwrap();
            assert_eq!((report.sent, report.odd, report.failed), (2, 2, 0), "{end}");
            assert_eq!(names(&room, &format!("{end}/site")), ["a", "other"]);
            assert_eq!(names(&room, &format!("{end}/site/other")), ["2"]);
        }
        assert_eq!(desk.send(&room.local("site/pipe"), &room.remote("to")).await, Err(Trouble::Odd));
    }
}
