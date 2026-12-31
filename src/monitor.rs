//! 监控的底层：在服务器上跑一小段脚本，要一次给一次，把给回来的数字读懂。画面在 app/monitor.rs。
//! 只用服务器自带的东西读 /proc 和 df，不往服务器上放文件；通道一关脚本就跟着结束。

use crate::{
    files::{Background, Trouble as Stopped, background},
    ssh::Link,
};
use futures::channel::mpsc::UnboundedSender;
use russh::{Channel, ChannelMsg, client::Msg};
use std::{collections::HashSet, sync::Arc, time::Duration};
use tokio::time::{Instant, sleep_until, timeout_at};

/// 隔多久要一次。改了的话，监控页右上角那句“每 3 秒”也要改。
pub const EVERY: Duration = Duration::from_secs(3);
/// 服务器多久不回应就不等了。
const PATIENCE: Duration = Duration::from_secs(20);
/// 一次最多收这么多，防服务器没完没了地给。
const MOST: usize = 512 * 1024;
/// 最多列这么多块盘。
const MOST_DISKS: usize = 200;
/// 最多列这么多块网卡。
const MAX_NETS: usize = 32;
/// 深层按需探测的超时时间与最大缓冲字节数。
const DEEP_TIMEOUT: Duration = Duration::from_secs(12);
const DEEP_MAX_BYTES: usize = 512 * 1024;
const DEEP_MAX_ERR_BYTES: usize = 16 * 1024;
/// 容器日志最多保留的行数与每行字符数。
pub const MAX_LOG_LINES: usize = 400;
pub const MAX_LOG_COLS: usize = 512;

/// 服务器上的登录 shell 不一定是哪一种（bash、fish、csh 都有），所以整段包在单引号里交给 sh：
/// 里面不能有单引号、反斜杠、感叹号和换行。
/// 每读到一行就报一次数；我们这头断了它就读不到东西，自己结束。
/// df 尽量只看本机的盘：网络盘的服务器要是没了，df 会一直卡着。
const SCRIPT: &str = concat!(
    "exec sh -c 'export LC_ALL=C; ",
    r#"d="df -kP"; for f in -klPT -kPT; do df $f / >/dev/null 2>&1 && d="df $f" && break; done; "#,
    r#"echo; echo "@system $(uname -s)"; cat /etc/os-release 2>/dev/null; echo; echo "@end"; "#,
    "while read -r go; do ",
    r#"i=; while read -r a b c; do [ "$b" = 00000000 ] && i=$a && break; done 2>/dev/null </proc/net/route; "#,
    r#"echo "@cpu"; grep ^cpu /proc/stat; "#,
    r#"echo "@load"; cat /proc/loadavg /proc/uptime; "#,
    r#"echo "@memory"; cat /proc/meminfo; "#,
    r#"echo "@net $i"; cat /proc/net/dev; "#,
    r#"echo "@disk"; $d 2>/dev/null; "#,
    r#"echo "@io"; cat /proc/diskstats 2>/dev/null; echo "@end"; "#,
    "done'",
);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Trouble {
    NotLinux,
    /// 不让跑命令，或者不回应。
    Silent,
    /// 连接断了。会话那边会说，这里不用再说一遍。
    Lost,
}

/// 底层 → 界面
#[derive(Debug, PartialEq)]
pub enum News {
    /// 系统名字，像 `Ubuntu 24.04`。
    System(String),
    Reading(Reading),
}

/// 某一刻的情况。
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Reading {
    pub cores: usize,
    /// 最近 1、5、15 分钟的负载，照服务器写的显示。
    pub load: [String; 3],
    /// 开机多少秒了。
    pub uptime: f64,
    /// 0 到 1。第一次没有上一次可比，是空的。
    pub cpu: Option<f32>,
    pub memory: Usage,
    pub swap: Usage,
    /// 本轮监控心跳的 SSH 往返耗时（毫秒）。
    pub rtt_ms: Option<u32>,
    /// 默认路由网卡（无默认路由时取收发最多的网卡），保持与既有逻辑和验收一致。
    pub net: Option<Net>,
    /// 全部非 `lo` 网卡（默认路由网卡排第一），供下拉切换。
    pub nets: Vec<Net>,
    /// 整机物理磁盘总读写速度 `[read_Bps, write_Bps]`；第一次无对比或计数回退时为空。
    pub disk_io: Option<[u64; 2]>,
    pub disks: Vec<Disk>,
}

/// 用了多少、一共多少，单位字节。
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Usage {
    pub used: u64,
    pub total: u64,
}

impl Usage {
    /// 0 到 1。
    pub fn part(&self) -> f32 {
        if self.total == 0 { 0. } else { (self.used as f64 / self.total as f64) as f32 }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Net {
    pub name: String,
    /// 每秒收、发多少字节。第一次没有上一次可比，是空的。
    pub speed: Option<[u64; 2]>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Disk {
    pub source: String,
    pub at: String,
    pub usage: Usage,
    /// 照 df 算的百分比，和用户自己敲 df 看到的一样。
    pub percent: u8,
    /// 该挂载点对应设备（或所属整盘）的实时 `[read_Bps, write_Bps]`。
    pub io_speed: Option<[u64; 2]>,
}

/// 从开机起一直往上加的数，两次相减才有意义。
#[derive(Clone, Debug, Default, PartialEq)]
struct Counters {
    uptime: f64,
    busy: u64,
    all: u64,
    net: Option<(String, [u64; 2])>,
    nets: Vec<(String, [u64; 2])>,
    /// `/proc/diskstats` 全部物理设备 `[sectors_read, sectors_written]`。
    disk_raw: Vec<(String, [u64; 2])>,
    /// 仅整盘合计 `[sectors_read, sectors_written]`（排除子分区以免双倍统计）。
    disk_total: Option<[u64; 2]>,
}

/// 一直看着，直到丢掉返回的东西、连接断开或者出错。
pub fn watch(link: Arc<Link>, news: UnboundedSender<News>) -> Background<Trouble> {
    background(async move { Ok::<_, Stopped>(follow(&link, &news).await) })
}

async fn follow(link: &Link, news: &UnboundedSender<News>) -> Trouble {
    let patience = Instant::now() + PATIENCE;
    let mut pipe = match timeout_at(patience, link.run(SCRIPT)).await {
        Ok(Ok(channel)) => Pipe { channel, kept: Vec::new() },
        Ok(Err(russh::Error::ChannelOpenFailure(_))) | Err(_) => return Trouble::Silent,
        Ok(Err(_)) => return Trouble::Lost,
    };
    let why = talk(&mut pipe, news).await;
    // 不看了就关掉，别让脚本在服务器上空等。
    let _ = pipe.channel.close().await;
    why
}

async fn talk(pipe: &mut Pipe, news: &UnboundedSender<News>) -> Trouble {
    let hello = match pipe.answer().await {
        Ok(hello) => hello,
        Err(Trouble::Silent) if is_windows(&pipe.kept) => return Trouble::NotLinux,
        Err(why) => return why,
    };
    let Some(system) = system(&hello) else {
        return Trouble::NotLinux;
    };
    if news.unbounded_send(News::System(system)).is_err() {
        return Trouble::Lost;
    }

    let mut before = None;
    let mut next = Instant::now();
    loop {
        sleep_until(next).await;
        // 头两次挨得近一点，用户不用干等 3 秒才看到 CPU 和网速。
        next = Instant::now() + if before.is_none() { EVERY / 3 } else { EVERY };
        let ping_at = Instant::now();
        match timeout_at(Instant::now() + PATIENCE, pipe.channel.data(&b"\n"[..])).await {
            Ok(Ok(())) => {}
            Ok(Err(_)) => return Trouble::Lost,
            Err(_) => return Trouble::Silent,
        }
        let answer = match pipe.answer().await {
            Ok(answer) => answer,
            Err(why) => return why,
        };
        let rtt_ms = u32::try_from(ping_at.elapsed().as_millis()).unwrap_or(u32::MAX);
        let Some((mut reading, now)) = read(&answer) else {
            return Trouble::Silent;
        };
        reading.rtt_ms = Some(rtt_ms);
        if let Some(before) = &before {
            compare(&mut reading, before, &now);
        }
        before = Some(now);
        if news.unbounded_send(News::Reading(reading)).is_err() {
            return Trouble::Lost;
        }
    }
}

struct Pipe {
    channel: Channel<Msg>,
    /// 收到了还没用的。
    kept: Vec<u8>,
}

impl Pipe {
    /// 等到一整段，也就是单独一行 `@end` 为止。
    async fn answer(&mut self) -> Result<String, Trouble> {
        const END: &[u8] = b"\n@end\n";
        let patience = Instant::now() + PATIENCE;
        // 从哪里接着找。找过的不再找，服务器一个字一个字地给也不费事。
        let mut from = 0;
        loop {
            if let Some(at) = self.kept[from..].windows(END.len()).position(|part| part == END) {
                let at = from + at;
                let rest = self.kept.split_off(at + END.len());
                let answer = std::mem::replace(&mut self.kept, rest);
                return Ok(String::from_utf8_lossy(&answer).into_owned());
            }
            if self.kept.len() > MOST || Instant::now() > patience {
                return Err(Trouble::Silent);
            }
            from = self.kept.len().saturating_sub(END.len() - 1);
            match timeout_at(patience, self.channel.wait()).await {
                Ok(Some(ChannelMsg::Data { data } | ChannelMsg::ExtendedData { data, .. })) => {
                    self.kept.extend_from_slice(&data)
                }
                // 命令自己结束了、不让跑，或者一直没有下文。
                Ok(Some(ChannelMsg::Failure | ChannelMsg::Close)) | Err(_) => {
                    return Err(Trouble::Silent);
                }
                Ok(Some(_)) => {}
                Ok(None) => return Err(Trouble::Lost),
            }
        }
    }
}

/// Windows 的命令行看不懂 `exec` 时的抱怨。提示语会翻译，带引号的命令名和错误编号不会。
/// 别的抱怨（不让跑命令、密码过期）说不准是什么系统，不能当成“不是 Linux”。
fn is_windows(said: &[u8]) -> bool {
    let said = String::from_utf8_lossy(said);
    ["'exec'", "CommandNotFoundException"].iter().any(|sign| said.contains(sign))
}

/// 服务器给的名字，去掉 ANSI/BiDi/控制字符并截断。
fn short(name: &str) -> String {
    clean_remote_field(name, 200)
}

/// 系统名字；不是 Linux 就没有。
fn system(hello: &str) -> Option<String> {
    let kernel = hello.lines().find_map(|line| line.strip_prefix("@system "))?;
    if kernel.trim() != "Linux" {
        return None;
    }
    let get = |key: &str| {
        let value = hello.lines().find_map(|line| line.strip_prefix(key)?.strip_prefix('='))?;
        let value = value.trim().trim_matches(['"', '\'']);
        (!value.is_empty()).then(|| short(value))
    };
    Some(match (get("NAME"), get("VERSION_ID")) {
        (Some(name), Some(version)) => format!("{name} {version}"),
        (Some(name), None) => name,
        (None, _) => "Linux".into(),
    })
}

/// 读懂一段回答。缺了 CPU 或内存就算没读到，别的缺了就空着。
fn read(answer: &str) -> Option<(Reading, Counters)> {
    let mut reading = Reading::default();
    let mut now = Counters::default();
    let mut part = "";
    let mut default_route_nic = String::new();
    let mut memory = Memory::default();
    let mut all_nets = Vec::new();
    let mut typed = false;
    let mut load = answer.lines();
    // 负载和开机时间各占一行，都在 @load 下面。
    load.find(|line| *line == "@load")?;
    let words = load.next()?.split_whitespace();
    reading.load = words.take(3).map(short).collect::<Vec<_>>().try_into().ok()?;
    now.uptime = load.next()?.split_whitespace().next()?.parse().ok()?;
    if !now.uptime.is_finite() || now.uptime < 0. {
        return None;
    }
    reading.uptime = now.uptime;

    for line in answer.lines() {
        if let Some(name) = line.strip_prefix('@') {
            let (sec, route) = name.split_once(' ').unwrap_or((name, ""));
            part = sec;
            if part == "net" {
                default_route_nic = route.trim().to_string();
            }
            continue;
        }
        match part {
            "cpu" => {
                let mut words = line.split_whitespace();
                if words.next()? != "cpu" {
                    reading.cores += 1;
                    continue;
                }
                // 用户、nice、系统、空闲、等磁盘、硬中断、软中断、被抢走。
                // 后面的“给虚拟机用的”已经算在前两个里了。
                let times: Vec<u64> = words.take(8).map_while(|word| word.parse().ok()).collect();
                let idle: u64 = times.iter().skip(3).take(2).sum();
                now.all = times.iter().sum();
                now.busy = now.all - idle;
            }
            "memory" => memory.read(line),
            "net" => all_nets.extend(net(line)),
            "disk" if line.starts_with("Filesystem") => {
                typed = line.split_whitespace().nth(1) == Some("Type")
            }
            "disk" => reading.disks.extend(disk(line, typed)),
            "io" => now.disk_raw.extend(diskstat(line)),
            _ => {}
        }
    }
    if now.all == 0 {
        return None;
    }
    reading.memory = memory.usage()?;
    reading.swap = memory.swap_usage();

    // 保留默认路由网卡（无默认路由时挑收发最多的）作为 `reading.net`，同时输出全部非 lo 网卡供下拉切换。
    let primary_name = if !default_route_nic.is_empty()
        && all_nets.iter().any(|(n, _)| n == &default_route_nic)
    {
        Some(default_route_nic)
    } else {
        all_nets
            .iter()
            .max_by_key(|(_, [got, sent])| got.saturating_add(*sent))
            .map(|(n, _)| n.clone())
    };
    now.net = primary_name
        .as_ref()
        .and_then(|pn| all_nets.iter().find(|(n, _)| n == pn).cloned());
    all_nets.sort_by(|a, b| {
        let a_pri = primary_name.as_deref() == Some(a.0.as_str());
        let b_pri = primary_name.as_deref() == Some(b.0.as_str());
        (!a_pri, &a.0).cmp(&(!b_pri, &b.0))
    });
    all_nets.truncate(MAX_NETS);
    reading.nets = all_nets
        .iter()
        .map(|(name, _)| Net { name: name.clone(), speed: None })
        .collect();
    now.nets = all_nets;
    reading.net = now.net.clone().map(|(name, _)| Net { name, speed: None });

    now.disk_total = sum_whole_disk_sectors(&now.disk_raw);
    tidy(&mut reading.disks);
    Some((reading, now))
}

/// 和上一次比，算出 CPU 占用、各网卡网速和磁盘读写速率。
fn compare(reading: &mut Reading, before: &Counters, now: &Counters) {
    // 数变小了说明服务器那边重新数过，这一次就不算。
    let all = now.all.checked_sub(before.all).filter(|all| *all > 0);
    let busy = now.busy.checked_sub(before.busy);
    reading.cpu = all.zip(busy).map(|(all, busy)| (busy as f64 / all as f64).min(1.) as f32);

    let took = now.uptime - before.uptime;
    if took <= 0. {
        return;
    }
    let speed = |now: u64, before: u64| Some((now.checked_sub(before)? as f64 / took) as u64);
    let sector_speed = |now: u64, before: u64| {
        let delta = now.checked_sub(before)?;
        Some((delta.saturating_mul(512) as f64 / took) as u64)
    };
    if let (Some(net), Some((name, new)), Some((was, old))) =
        (&mut reading.net, &now.net, &before.net)
        && name == was
    {
        net.speed = speed(new[0], old[0]).zip(speed(new[1], old[1])).map(|(got, sent)| [got, sent]);
    }
    for net in &mut reading.nets {
        if let (Some((_, new)), Some((_, old))) = (
            now.nets.iter().find(|(n, _)| n == &net.name),
            before.nets.iter().find(|(n, _)| n == &net.name),
        ) {
            net.speed =
                speed(new[0], old[0]).zip(speed(new[1], old[1])).map(|(got, sent)| [got, sent]);
        }
    }
    if let (Some(new_t), Some(old_t)) = (now.disk_total, before.disk_total) {
        reading.disk_io = sector_speed(new_t[0], old_t[0])
            .zip(sector_speed(new_t[1], old_t[1]))
            .map(|(r, w)| [r, w]);
    }
    for d in &mut reading.disks {
        let dev_name = d.source.strip_prefix("/dev/").unwrap_or("");
        if dev_name.is_empty() {
            continue;
        }
        let matched = now
            .disk_raw
            .iter()
            .find(|(n, _)| n == dev_name)
            .or_else(|| {
                let parent = parent_disk_name(dev_name)?;
                now.disk_raw.iter().find(|(n, _)| n == parent)
            });
        if let Some((key, new_s)) = matched
            && let Some((_, old_s)) = before.disk_raw.iter().find(|(n, _)| n == key)
        {
            d.io_speed = sector_speed(new_s[0], old_s[0])
                .zip(sector_speed(new_s[1], old_s[1]))
                .map(|(r, w)| [r, w]);
        }
    }
}

/// `/proc/meminfo` 里用得上的几行，单位 KB。
#[derive(Default)]
struct Memory {
    total: u64,
    available: Option<u64>,
    /// 老系统没有“还能用多少”，拿空闲的加上随时能腾出来的凑。
    spare: u64,
    shared: u64,
    swap_total: u64,
    swap_free: u64,
}

impl Memory {
    fn read(&mut self, line: &str) {
        let Some((name, value)) = line.split_once(':') else {
            return;
        };
        let value = value.split_whitespace().next().and_then(|value| value.parse().ok());
        let value: u64 = value.unwrap_or(0);
        match name {
            "MemTotal" => self.total = value,
            "MemAvailable" => self.available = Some(value),
            "MemFree" | "Buffers" | "Cached" | "SReclaimable" => self.spare += value,
            "Shmem" => self.shared = value,
            "SwapTotal" => self.swap_total = value,
            "SwapFree" => self.swap_free = value,
            _ => {}
        }
    }

    fn usage(&self) -> Option<Usage> {
        let left = self.available.unwrap_or(self.spare.saturating_sub(self.shared));
        let used = self.total.saturating_sub(left);
        (self.total > 0).then_some(Usage { used: used * 1024, total: self.total * 1024 })
    }

    fn swap_usage(&self) -> Usage {
        let used = self.swap_total.saturating_sub(self.swap_free);
        Usage {
            used: used.saturating_mul(1024),
            total: self.swap_total.saturating_mul(1024),
        }
    }
}

/// 解析 `/proc/diskstats` 一行，返回 `(device_name, [sectors_read, sectors_written])`。
fn diskstat(line: &str) -> Option<(String, [u64; 2])> {
    let mut parts = line.split_whitespace();
    let _major = parts.next()?;
    let _minor = parts.next()?;
    let name = parts.next()?;
    if name.starts_with("loop")
        || name.starts_with("ram")
        || name.starts_with("zram")
        || name.starts_with("fd")
        || name.starts_with("sr")
    {
        return None;
    }
    let nums: Vec<u64> = parts.map_while(|p| p.parse().ok()).collect();
    // 第 3 列（idx 2）为读扇区数，第 7 列（idx 6）为写扇区数。
    (nums.len() >= 7).then(|| (short(name), [nums[2], nums[6]]))
}

/// 判断子分区对应的父整盘名（如 `vda1 -> vda`、`nvme0n1p1 -> nvme0n1`、`mmcblk0p2 -> mmcblk0`）。
fn parent_disk_name(name: &str) -> Option<&str> {
    if let Some((prefix, rest)) = name.rsplit_once('p')
        && !rest.is_empty()
        && rest.bytes().all(|b| b.is_ascii_digit())
        && (prefix.starts_with("nvme")
            || prefix.starts_with("mmcblk")
            || prefix.starts_with("nbd")
            || prefix.starts_with("md"))
    {
        return Some(prefix);
    }
    let stripped = name.trim_end_matches(|c: char| c.is_ascii_digit());
    if stripped.len() < name.len()
        && !stripped.is_empty()
        && !stripped.starts_with("nvme")
        && !stripped.starts_with("mmcblk")
        && !stripped.starts_with("nbd")
        && !stripped.starts_with("md")
        && !stripped.starts_with("dm-")
    {
        Some(stripped)
    } else {
        None
    }
}

/// 整机磁盘扇区合计：若父整盘已存在则跳过子分区；若存在物理整盘则跳过 LVM/RAID (`dm-*`/`md*`) 以免双倍统计。
fn sum_whole_disk_sectors(raw: &[(String, [u64; 2])]) -> Option<[u64; 2]> {
    if raw.is_empty() {
        return None;
    }
    let names: HashSet<&str> = raw.iter().map(|(n, _)| n.as_str()).collect();
    let has_physical = raw
        .iter()
        .any(|(n, _)| !n.starts_with("dm-") && !n.starts_with("md"));
    let mut sum = [0u64, 0u64];
    let mut any = false;
    for (name, [r, w]) in raw {
        if has_physical && (name.starts_with("dm-") || name.starts_with("md")) {
            continue;
        }
        if let Some(parent) = parent_disk_name(name)
            && names.contains(parent)
        {
            continue;
        }
        sum[0] = sum[0].saturating_add(*r);
        sum[1] = sum[1].saturating_add(*w);
        any = true;
    }
    any.then_some(sum)
}

/// `  eth0: 收的字节 …另外 7 项… 发的字节 …`。本机自己和自己说话的 lo 不算。
fn net(line: &str) -> Option<(String, [u64; 2])> {
    let (name, numbers) = line.rsplit_once(':')?;
    let numbers: Vec<u64> = numbers.split_whitespace().map_while(|n| n.parse().ok()).collect();
    let name = name.trim();
    (name != "lo" && numbers.len() >= 9).then(|| (short(name), [numbers[0], numbers[8]]))
}

/// df 的一行：`设备 [类型] 总数 已用 可用 百分比 挂载点`。挂载点里可能有空格。
fn disk(line: &str, typed: bool) -> Option<Disk> {
    let mut rest = line;
    let mut word = || {
        rest = rest.trim_start();
        let end = rest.find(' ')?;
        let (word, after) = rest.split_at(end);
        rest = after;
        Some(word)
    };
    let source = word()?;
    let kind = if typed { word()? } else { "" };
    let [total, used, _free] = [word()?, word()?, word()?].map(|word| word.parse::<u64>().ok());
    let percent = word()?.strip_suffix('%')?.parse().ok()?;
    let at = rest.trim_start();
    let usage = Usage { used: used?.saturating_mul(1024), total: total?.saturating_mul(1024) };

    // 只要真的盘。snap 的安装包、只读光盘永远是满的，算进来只会吓人；
    // 容器会把几个单独的文件也算成“盘”。
    let real = source.starts_with("/dev/") && !source.starts_with("/dev/loop");
    let packed = ["squashfs", "iso9660", "udf", "erofs"].contains(&kind);
    let single = ["/etc/hosts", "/etc/hostname", "/etc/resolv.conf"].contains(&at);
    let keep = at == "/" || (real || kind == "zfs") && !packed && !single;
    (keep && usage.total > 0).then(|| Disk {
        source: short(source),
        at: short(at),
        usage,
        percent,
        io_speed: None,
    })
}

/// 同一个设备挂在好几处时只留路径最短的那处。`/` 排第一，其余按路径排。
fn tidy(disks: &mut Vec<Disk>) {
    disks.sort_by_key(|disk| disk.at.len());
    let mut seen = HashSet::new();
    disks.retain(|disk| !disk.source.starts_with("/dev/") || seen.insert(disk.source.clone()));
    disks.sort_by(|a, b| (a.at != "/", &a.at).cmp(&(b.at != "/", &b.at)));
    disks.truncate(MOST_DISKS);
}

// ---------------------------------------------------------------------------
// 深度按需监控：进程与端口、Docker 容器与日志、NVIDIA GPU
// ---------------------------------------------------------------------------

/// 去掉 ANSI 转义序列（含 8-bit C1 CSI 与 DCS/SOS/PM/APC），并对未终止序列做长度与换行封顶。
fn strip_ansi_sequences(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    let mut chars = raw.chars().peekable();
    while let Some(c) = chars.next() {
        if c == '\x1b' {
            match chars.peek().copied() {
                Some('[') => {
                    chars.next();
                    let mut n = 0usize;
                    while let Some(&nc) = chars.peek() {
                        if nc == '\n' || nc == '\r' || n >= 64 {
                            break;
                        }
                        chars.next();
                        n += 1;
                        if ('@'..='~').contains(&nc) {
                            break;
                        }
                        if !(0x20..=0x3F).contains(&(nc as u32)) {
                            break;
                        }
                    }
                }
                Some(']' | 'P' | 'X' | '^' | '_') => {
                    chars.next();
                    let mut prev = '\0';
                    let mut n = 0usize;
                    while let Some(&nc) = chars.peek() {
                        if nc == '\n' || nc == '\r' || n >= 256 {
                            break;
                        }
                        chars.next();
                        n += 1;
                        if nc == '\x07' || (prev == '\x1b' && nc == '\\') {
                            break;
                        }
                        prev = nc;
                    }
                }
                Some(_) => {
                    chars.next();
                }
                None => {}
            }
            continue;
        }
        if c == '\u{009B}' {
            let mut n = 0usize;
            while let Some(&nc) = chars.peek() {
                if nc == '\n' || nc == '\r' || n >= 64 {
                    break;
                }
                chars.next();
                n += 1;
                if ('@'..='~').contains(&nc) || !(0x20..=0x3F).contains(&(nc as u32)) {
                    break;
                }
            }
            continue;
        }
        out.push(c);
    }
    out
}

fn is_spoof_or_ctrl(c: char) -> bool {
    c.is_control()
        || matches!(
            c,
            '\u{00AD}'
                | '\u{061C}'
                | '\u{200B}'..='\u{200F}'
                | '\u{2028}'..='\u{202E}'
                | '\u{2060}'..='\u{2069}'
                | '\u{FEFF}'
                | '\u{E0000}'..='\u{E007F}'
        )
}

/// 清理远端单行字段：去 ANSI、控制字符、BiDi/零宽字符，并限制最大字符数。
pub fn clean_remote_field(raw: &str, max_chars: usize) -> String {
    let stripped = strip_ansi_sequences(raw);
    let cleaned: String = stripped
        .chars()
        .map(|c| if c == '\t' || c == '\r' || c == '\n' { ' ' } else { c })
        .filter(|&c| !is_spoof_or_ctrl(c))
        .collect();
    cleaned.trim().chars().take(max_chars).collect()
}

/// 清理远端日志多行文本：去 ANSI 与欺骗字符，使用有界队列只保留最后 `max_lines` 行，每行最多 `max_cols` 字符。
pub fn strip_ansi_and_spoof(raw: &str, max_lines: usize, max_cols: usize) -> Vec<String> {
    if max_lines == 0 {
        return Vec::new();
    }
    let stripped = strip_ansi_sequences(raw);
    let mut ring = std::collections::VecDeque::with_capacity(max_lines.min(128));
    for line in stripped.lines() {
        let line = line.trim_end_matches('\r');
        let cleaned: String = line
            .chars()
            .map(|c| if c == '\t' { ' ' } else { c })
            .filter(|&c| !is_spoof_or_ctrl(c))
            .take(max_cols)
            .collect();
        if ring.len() == max_lines {
            ring.pop_front();
        }
        ring.push_back(cleaned);
    }
    ring.into_iter().collect()
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum KillSignal {
    Term,
    Kill,
}

impl KillSignal {
    pub fn number(self) -> u8 {
        match self {
            Self::Term => 15,
            Self::Kill => 9,
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::Term => "SIGTERM (-15)",
            Self::Kill => "SIGKILL (-9)",
        }
    }
}

/// 强校验进程 PID，严禁向 <=1 或 >i32::MAX（防止有符号 `pid_t` 回绕成 `-1` 误杀全员）发信号。
pub fn validate_kill_pid(pid: u32) -> Result<u32, String> {
    if pid <= 1 || pid > i32::MAX as u32 {
        return Err(crate::i18n::tr(
            "安全限制：PID 越界或属于系统核心进程（≤1），已拦截",
            "Refused: PID out of safe range (must be 2..=i32::MAX)",
        )
        .into());
    }
    Ok(pid)
}

/// 强校验 Docker 容器 ID：仅允许 12..=64 位小写十六进制字符，杜绝命令注入。
pub fn validate_hex_container_id(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    if !(12..=64).contains(&trimmed.len()) {
        return None;
    }
    trimmed
        .bytes()
        .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
        .then(|| trimmed.to_string())
}

async fn run_command_bounded(
    link: &Link,
    cmd: &str,
    max_bytes: usize,
    limit: Duration,
) -> Result<(String, String, Option<u32>), String> {
    let deadline = Instant::now() + limit;
    let mut channel = timeout_at(deadline, link.run(cmd))
        .await
        .map_err(|_| crate::i18n::tr("远端命令执行超时", "Remote command timed out").to_string())?
        .map_err(|e| e.to_string())?;
    let mut stdout = Vec::new();
    let mut stderr = Vec::new();
    let mut exit_code = None;
    loop {
        if Instant::now() > deadline {
            let _ = tokio::time::timeout(Duration::from_secs(2), channel.close()).await;
            return Err(crate::i18n::tr("远端命令执行超时", "Remote command timed out").into());
        }
        match timeout_at(deadline, channel.wait()).await {
            Ok(Some(ChannelMsg::Data { data })) => {
                let left = max_bytes.saturating_sub(stdout.len());
                if left > 0 {
                    let take = data.len().min(left);
                    stdout.extend_from_slice(&data[..take]);
                }
                if stdout.len() >= max_bytes {
                    break;
                }
            }
            Ok(Some(ChannelMsg::ExtendedData { data, .. })) => {
                let left = DEEP_MAX_ERR_BYTES.saturating_sub(stderr.len());
                if left > 0 {
                    let take = data.len().min(left);
                    stderr.extend_from_slice(&data[..take]);
                }
            }
            Ok(Some(ChannelMsg::ExitStatus { exit_status })) => {
                exit_code = Some(exit_status);
            }
            Ok(Some(ChannelMsg::Eof | ChannelMsg::Close | ChannelMsg::Failure)) | Ok(None) => break,
            Ok(Some(_)) => {}
            Err(_) => {
                let _ = tokio::time::timeout(Duration::from_secs(2), channel.close()).await;
                return Err(crate::i18n::tr("远端命令执行超时", "Remote command timed out").into());
            }
        }
    }
    let _ = tokio::time::timeout(Duration::from_secs(2), channel.close()).await;
    Ok((
        String::from_utf8_lossy(&stdout).into_owned(),
        String::from_utf8_lossy(&stderr).into_owned(),
        exit_code,
    ))
}

// --- 进程与端口 ---

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ProcSort {
    Cpu,
    Mem,
}

#[derive(Clone, Debug, PartialEq)]
pub struct ProcessInfo {
    pub pid: u32,
    pub user: String,
    pub cpu: f32,
    pub mem: f32,
    pub rss_kb: u64,
    pub command: String,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ListeningPort {
    pub proto: String,
    pub addr: String,
    pub port: u16,
    pub pid: Option<u32>,
    pub process: String,
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct ProcsPortsSnapshot {
    pub processes: Vec<ProcessInfo>,
    pub ports: Vec<ListeningPort>,
    pub is_root: bool,
    pub port_tool: String,
    pub has_hidden_pids: bool,
}

// 注意：所有按需探测命令绝不包含 "@system" 字面量，以免干扰日常验收计数。
const PROCS_PORTS_CMD: &str = concat!(
    "sh -c 'export LC_ALL=C; ",
    r#"echo "@UID"; id -u 2>/dev/null || echo 1; "#,
    r#"echo "@PS"; if ps -eo pid=,user=,pcpu=,pmem=,rss=,args= >/dev/null 2>&1; then ps -eo pid=,user=,pcpu=,pmem=,rss=,args= 2>/dev/null; "#,
    r#"elif ps -o pid,user,rss,args >/dev/null 2>&1; then echo "@PSBB"; ps -o pid,user,rss,args 2>/dev/null; "#,
    r#"else echo "@PSBB_MIN"; ps -o pid,user,args 2>/dev/null; fi; "#,
    r#"echo "@PORT"; if command -v ss >/dev/null 2>&1; then echo "@TOOL ss"; ss -tulpn 2>/dev/null; "#,
    r#"elif command -v netstat >/dev/null 2>&1; then echo "@TOOL netstat"; netstat -tulpn 2>/dev/null; "#,
    r#"else echo "@TOOL none"; fi'"#,
);

pub async fn probe_processes_and_ports(link: Arc<Link>) -> Result<ProcsPortsSnapshot, String> {
    let (stdout, _stderr, _code) =
        run_command_bounded(&link, PROCS_PORTS_CMD, DEEP_MAX_BYTES, DEEP_TIMEOUT).await?;
    Ok(parse_procs_ports(&stdout))
}

pub async fn kill_remote_process(
    link: Arc<Link>,
    pid: u32,
    signal: KillSignal,
) -> Result<(), String> {
    let pid = validate_kill_pid(pid)?;
    let cmd = format!("kill -{} {pid}", signal.number());
    let (stdout, stderr, code) =
        run_command_bounded(&link, &cmd, 16 * 1024, DEEP_TIMEOUT).await?;
    if code == Some(0) {
        return Ok(());
    }
    let detail = clean_remote_field(if stderr.trim().is_empty() { &stdout } else { &stderr }, 200);
    if detail.is_empty() {
        Err(crate::i18n::tr("无法结束该进程（可能权限不足或已退出）", "Failed to signal process (permission denied or exited)").into())
    } else {
        Err(detail)
    }
}

fn parse_procs_ports(raw: &str) -> ProcsPortsSnapshot {
    let mut section = "";
    let mut busybox = false;
    let mut busybox_min = false;
    let mut is_root = false;
    let mut port_tool = "none".to_string();
    let mut processes = Vec::new();
    let mut ports = Vec::new();

    for line in raw.lines() {
        let trimmed = line.trim();
        if trimmed == "@UID" {
            section = "uid";
            continue;
        }
        if trimmed == "@PS" {
            section = "ps";
            continue;
        }
        if trimmed == "@PSBB" {
            busybox = true;
            continue;
        }
        if trimmed == "@PSBB_MIN" {
            busybox_min = true;
            continue;
        }
        if trimmed == "@PORT" {
            section = "port";
            continue;
        }
        if let Some(tool) = trimmed.strip_prefix("@TOOL ") {
            port_tool = clean_remote_field(tool, 16);
            continue;
        }
        match section {
            "uid" => {
                if let Ok(uid) = trimmed.parse::<u32>() {
                    is_root = uid == 0;
                }
            }
            "ps" => {
                if let Some(p) = parse_ps_line(line, busybox, busybox_min) {
                    processes.push(p);
                }
            }
            "port" => {
                let parsed = match port_tool.as_str() {
                    "ss" => parse_ss_line(line),
                    "netstat" => parse_netstat_line(line),
                    _ => None,
                };
                if let Some(port) = parsed {
                    ports.push(port);
                }
            }
            _ => {}
        }
    }

    // 保留 CPU 前 200 与内存/RSS 前 200 的并集，以免低 CPU 的高内存数据库被截掉。
    let mut keep_pids = HashSet::new();
    let mut by_cpu: Vec<usize> = (0..processes.len()).collect();
    by_cpu.sort_by(|&a, &b| {
        processes[b]
            .cpu
            .partial_cmp(&processes[a].cpu)
            .unwrap_or(std::cmp::Ordering::Equal)
            .then_with(|| processes[b].rss_kb.cmp(&processes[a].rss_kb))
    });
    for idx in by_cpu.into_iter().take(200) {
        keep_pids.insert(processes[idx].pid);
    }
    let mut by_mem: Vec<usize> = (0..processes.len()).collect();
    by_mem.sort_by(|&a, &b| {
        processes[b]
            .mem
            .partial_cmp(&processes[a].mem)
            .unwrap_or(std::cmp::Ordering::Equal)
            .then_with(|| processes[b].rss_kb.cmp(&processes[a].rss_kb))
    });
    for idx in by_mem.into_iter().take(200) {
        keep_pids.insert(processes[idx].pid);
    }
    processes.retain(|p| keep_pids.contains(&p.pid));
    processes.sort_by(|a, b| {
        b.cpu
            .partial_cmp(&a.cpu)
            .unwrap_or(std::cmp::Ordering::Equal)
            .then_with(|| b.rss_kb.cmp(&a.rss_kb))
            .then_with(|| a.pid.cmp(&b.pid))
    });

    ports.sort_by(|a, b| (a.port, &a.proto, &a.addr).cmp(&(b.port, &b.proto, &b.addr)));
    ports.dedup_by(|a, b| a.proto == b.proto && a.addr == b.addr && a.port == b.port && a.pid == b.pid);
    ports.truncate(300);
    let has_hidden_pids = !is_root && ports.iter().any(|p| p.pid.is_none());

    ProcsPortsSnapshot {
        processes,
        ports,
        is_root,
        port_tool,
        has_hidden_pids,
    }
}

fn parse_ps_line(line: &str, busybox: bool, busybox_min: bool) -> Option<ProcessInfo> {
    let mut rest = line.trim_start();
    let mut take_tok = || {
        rest = rest.trim_start();
        if rest.is_empty() {
            return None;
        }
        let end = rest.find(char::is_whitespace).unwrap_or(rest.len());
        let (tok, after) = rest.split_at(end);
        rest = after;
        Some(tok)
    };
    let pid: u32 = take_tok()?.parse().ok()?;
    let user = clean_remote_field(take_tok()?, 32);
    if busybox_min {
        let command = clean_remote_field(rest, 240);
        return (!command.is_empty()).then_some(ProcessInfo {
            pid,
            user,
            cpu: 0.,
            mem: 0.,
            rss_kb: 0,
            command,
        });
    }
    if busybox {
        let rss_tok = take_tok()?;
        let rss_kb = parse_busybox_size_kb(rss_tok).unwrap_or(0);
        let command = clean_remote_field(rest, 240);
        return (!command.is_empty()).then_some(ProcessInfo {
            pid,
            user,
            cpu: 0.,
            mem: 0.,
            rss_kb,
            command,
        });
    }
    let cpu: f32 = take_tok()?.parse().ok()?;
    let mem: f32 = take_tok()?.parse().ok()?;
    let rss_kb: u64 = take_tok()?.parse().ok()?;
    let command = clean_remote_field(rest, 240);
    (!command.is_empty()).then_some(ProcessInfo {
        pid,
        user,
        cpu: if cpu.is_finite() { cpu.max(0.) } else { 0. },
        mem: if mem.is_finite() { mem.max(0.) } else { 0. },
        rss_kb,
        command,
    })
}

fn parse_busybox_size_kb(raw: &str) -> Option<u64> {
    let s = raw.trim();
    if let Ok(v) = s.parse::<u64>() {
        return Some(v);
    }
    let suf = s.chars().next_back()?;
    let num = s.strip_suffix(suf)?;
    let val: u64 = num.parse().ok()?;
    match suf {
        'k' | 'K' => Some(val),
        'm' | 'M' => Some(val.saturating_mul(1024)),
        'g' | 'G' => Some(val.saturating_mul(1024 * 1024)),
        _ => None,
    }
}

fn split_addr_port(endpoint: &str) -> Option<(String, u16)> {
    let ep = endpoint.trim();
    let (addr, port_str) = ep.rsplit_once(':')?;
    let port: u16 = port_str.parse().ok()?;
    let addr = addr.trim_matches(['[', ']']);
    Some((clean_remote_field(addr, 64), port))
}

fn parse_ss_line(line: &str) -> Option<ListeningPort> {
    let parts: Vec<&str> = line.split_whitespace().collect();
    if parts.len() < 5 {
        return None;
    }
    let proto = parts[0].to_ascii_lowercase();
    let state = parts[1];
    if proto.starts_with("tcp") && state != "LISTEN" {
        return None;
    }
    if proto.starts_with("udp") && !matches!(state, "UNCONN" | "LISTEN") {
        return None;
    }
    let (addr, port) = split_addr_port(parts[4])?;
    let proc_blob = if parts.len() > 6 { parts[6..].join(" ") } else { String::new() };
    let (pid, process) = parse_ss_users(&proc_blob);
    Some(ListeningPort {
        proto: clean_remote_field(&proto, 8),
        addr,
        port,
        pid,
        process,
    })
}

fn parse_ss_users(blob: &str) -> (Option<u32>, String) {
    let Some((_, after_open)) = blob.split_once("((\"") else {
        return (None, String::new());
    };
    let Some((raw_name, after_quote)) = after_open.split_once('"') else {
        return (None, String::new());
    };
    let name = clean_remote_field(raw_name, 48);
    let pid = after_quote.split_once("pid=").and_then(|(_, after)| {
        let digits: String = after.chars().take_while(|c| c.is_ascii_digit()).collect();
        digits.parse::<u32>().ok()
    });
    (pid, name)
}

fn parse_netstat_line(line: &str) -> Option<ListeningPort> {
    let parts: Vec<&str> = line.split_whitespace().collect();
    if parts.len() < 6 {
        return None;
    }
    let proto = parts[0].to_ascii_lowercase();
    if !proto.starts_with("tcp") && !proto.starts_with("udp") {
        return None;
    }
    let (local_idx, pid_idx) = if proto.starts_with("tcp") {
        if parts[5] != "LISTEN" {
            return None;
        }
        (3, 6)
    } else {
        let st = parts[5].to_ascii_uppercase();
        if matches!(
            st.as_str(),
            "ESTABLISHED" | "SYN_SENT" | "SYN_RECV" | "TIME_WAIT" | "CLOSE_WAIT" | "CLOSING" | "FIN_WAIT1" | "FIN_WAIT2"
        ) {
            return None;
        }
        let idx = if parts.len() >= 7 && !parts[5].contains('/') && parts[5].chars().all(|c| c.is_ascii_alphabetic() || c == '_') {
            6
        } else {
            5
        };
        (3, idx)
    };
    let (addr, port) = split_addr_port(parts.get(local_idx)?)?;
    let raw_pid_prog = parts.get(pid_idx).copied().unwrap_or("-");
    let (pid, process) = if raw_pid_prog == "-" {
        (None, String::new())
    } else if let Some((p, prog)) = raw_pid_prog.split_once('/') {
        (p.parse::<u32>().ok(), clean_remote_field(prog, 48))
    } else {
        (None, clean_remote_field(raw_pid_prog, 48))
    };
    Some(ListeningPort {
        proto: clean_remote_field(&proto, 8),
        addr,
        port,
        pid,
        process,
    })
}

// --- Docker 容器 ---

#[derive(Clone, Debug, PartialEq)]
pub struct DockerContainer {
    pub id: String,
    pub short_id: String,
    pub name: String,
    pub image: String,
    pub state: String,
    pub status: String,
    pub ports: String,
    pub cpu: Option<f32>,
    pub mem_usage: String,
    pub mem_percent: Option<f32>,
}

#[derive(Clone, Debug, PartialEq)]
pub enum DockerProbe {
    NotInstalled,
    Unavailable(String),
    Ready(Vec<DockerContainer>),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DockerAction {
    Start,
    Stop,
    Restart,
}

impl DockerAction {
    fn verb(self) -> &'static str {
        match self {
            Self::Start => "start",
            Self::Stop => "stop",
            Self::Restart => "restart",
        }
    }
}

// 在系统 PATH 之后附加 $HOME/.local/bin（避免空 PATH/HOME 产生前导/尾随冒号），既不遮蔽系统 docker 也能兼容 rootless/用户目录安装。
const DOCKER_PROBE_CMD: &str = concat!(
    r#"sh -c 'if [ -n "$HOME" ]; then PATH="${PATH:+$PATH:}$HOME/.local/bin"; fi; export LC_ALL=C PATH; "#,
    r#"if ! command -v docker >/dev/null 2>&1; then echo "@NODOCKER"; exit 0; fi; "#,
    r#"echo "@PS"; out=$(docker ps -a --no-trunc --format "{{.ID}}\t{{.Names}}\t{{.Image}}\t{{.State}}\t{{.Status}}\t{{.Ports}}" 2>&1); "#,
    r#"rc=$?; echo "@PSRC $rc"; printf "%s\n" "$out"; "#,
    r#"if [ "$rc" -eq 0 ]; then echo "@STATS"; docker stats --no-stream --no-trunc --format "{{.ID}}\t{{.CPUPerc}}\t{{.MemUsage}}\t{{.MemPerc}}" 2>/dev/null || true; fi'"#,
);

pub async fn probe_docker(link: Arc<Link>) -> Result<DockerProbe, String> {
    let (stdout, stderr, code) =
        run_command_bounded(&link, DOCKER_PROBE_CMD, DEEP_MAX_BYTES, DEEP_TIMEOUT).await?;
    if stdout.trim().is_empty() && code.is_some_and(|c| c != 0) {
        return Err(clean_remote_field(&stderr, 220));
    }
    Ok(parse_docker_probe(&stdout))
}

pub async fn fetch_docker_logs(
    link: Arc<Link>,
    container_id: &str,
    tail: u32,
) -> Result<Vec<String>, String> {
    let cid = validate_hex_container_id(container_id)
        .ok_or_else(|| crate::i18n::tr("容器 ID 格式不合法", "Invalid container ID").to_string())?;
    let tail = tail.clamp(10, MAX_LOG_LINES as u32);
    let cmd = format!(
        r#"sh -c 'if [ -n "$HOME" ]; then PATH="${{PATH:+$PATH:}}$HOME/.local/bin"; fi; export LC_ALL=C PATH; docker logs --tail {tail} {cid} 2>&1'"#
    );
    let (stdout, stderr, code) =
        run_command_bounded(&link, &cmd, DEEP_MAX_BYTES, DEEP_TIMEOUT).await?;
    if let Some(c) = code
        && c != 0
        && stdout.is_empty()
    {
        return Err(clean_remote_field(&stderr, 200));
    }
    let body = if stdout.is_empty() { &stderr } else { &stdout };
    Ok(strip_ansi_and_spoof(body, MAX_LOG_LINES, MAX_LOG_COLS))
}

pub async fn control_docker_container(
    link: Arc<Link>,
    container_id: &str,
    action: DockerAction,
) -> Result<(), String> {
    let cid = validate_hex_container_id(container_id)
        .ok_or_else(|| crate::i18n::tr("容器 ID 格式不合法", "Invalid container ID").to_string())?;
    let cmd = format!(
        r#"sh -c 'if [ -n "$HOME" ]; then PATH="${{PATH:+$PATH:}}$HOME/.local/bin"; fi; export LC_ALL=C PATH; docker {} {cid}'"#,
        action.verb()
    );
    let (stdout, stderr, code) =
        run_command_bounded(&link, &cmd, 16 * 1024, DEEP_TIMEOUT).await?;
    if code == Some(0) {
        return Ok(());
    }
    let detail = clean_remote_field(if stderr.trim().is_empty() { &stdout } else { &stderr }, 220);
    if detail.is_empty() {
        Err(crate::i18n::tr("容器操作失败", "Container action failed").into())
    } else {
        Err(detail)
    }
}

fn parse_pct(raw: &str) -> Option<f32> {
    let s = raw.trim().trim_end_matches('%');
    let v: f32 = s.parse().ok()?;
    v.is_finite().then_some(v.max(0.))
}

fn parse_docker_probe(raw: &str) -> DockerProbe {
    let mut section = "";
    let mut ps_rc: Option<i32> = None;
    let mut ps_lines = Vec::new();
    let mut stats_lines = Vec::new();

    for line in raw.lines() {
        if section.is_empty() && line.trim() == "@NODOCKER" {
            return DockerProbe::NotInstalled;
        }
        if line.trim() == "@PS" {
            section = "ps";
            continue;
        }
        if let Some(rc) = line.trim().strip_prefix("@PSRC ") {
            ps_rc = rc.trim().parse().ok();
            continue;
        }
        if line.trim() == "@STATS" {
            section = "stats";
            continue;
        }
        match section {
            "ps" => {
                if !line.trim().is_empty() {
                    ps_lines.push(line);
                }
            }
            "stats" => {
                if !line.trim().is_empty() {
                    stats_lines.push(line);
                }
            }
            _ => {}
        }
    }

    match ps_rc {
        None => return DockerProbe::NotInstalled,
        Some(rc) if rc != 0 => {
            let reason = clean_remote_field(&ps_lines.join(" "), 240);
            return DockerProbe::Unavailable(if reason.is_empty() {
                crate::i18n::tr("Docker 服务未启动或当前用户无权限", "Docker daemon unavailable or permission denied").into()
            } else {
                reason
            });
        }
        Some(_) => {}
    }

    let mut stats = Vec::new();
    for line in stats_lines {
        let cols: Vec<&str> = line.split('\t').collect();
        if cols.len() < 4 {
            continue;
        }
        let Some(id) = validate_hex_container_id(cols[0]) else {
            continue;
        };
        stats.push((
            id,
            parse_pct(cols[1]),
            clean_remote_field(cols[2], 64),
            parse_pct(cols[3]),
        ));
    }

    let mut containers = Vec::new();
    for line in ps_lines {
        let cols: Vec<&str> = line.split('\t').collect();
        if cols.len() < 5 {
            continue;
        }
        let Some(id) = validate_hex_container_id(cols[0]) else {
            continue;
        };
        let short_id: String = id.chars().take(12).collect();
        let name = clean_remote_field(cols[1].trim_start_matches('/'), 80);
        let image = clean_remote_field(cols[2], 120);
        let state = clean_remote_field(cols[3], 24).to_ascii_lowercase();
        let status = clean_remote_field(cols[4], 80);
        let ports = cols.get(5).map(|p| clean_remote_field(p, 160)).unwrap_or_default();
        let matched = stats
            .iter()
            .find(|(sid, _, _, _)| sid == &id)
            .or_else(|| {
                stats
                    .iter()
                    .find(|(sid, _, _, _)| sid.starts_with(&short_id) || id.starts_with(sid.as_str()))
            });
        let (cpu, mem_usage, mem_percent) = matched.map_or((None, String::new(), None), |s| {
            (s.1, s.2.clone(), s.3)
        });
        containers.push(DockerContainer {
            id,
            short_id,
            name,
            image,
            state,
            status,
            ports,
            cpu,
            mem_usage,
            mem_percent,
        });
    }
    containers.sort_by(|a, b| {
        let rank = |s: &str| match s {
            "running" => 0u8,
            "restarting" | "paused" => 1,
            _ => 2,
        };
        (rank(&a.state), &a.name).cmp(&(rank(&b.state), &b.name))
    });
    containers.truncate(200);
    DockerProbe::Ready(containers)
}

// --- NVIDIA GPU ---

#[derive(Clone, Debug, PartialEq)]
pub struct GpuApp {
    pub pid: u32,
    pub name: String,
    pub used_mib: u64,
}

#[derive(Clone, Debug, PartialEq)]
pub struct GpuDevice {
    pub index: u32,
    pub uuid: String,
    pub name: String,
    pub temp_c: Option<u32>,
    pub power_w: Option<f32>,
    pub power_limit_w: Option<f32>,
    pub util_pct: Option<u8>,
    pub mem_used_mib: u64,
    pub mem_total_mib: u64,
    pub apps: Vec<GpuApp>,
}

#[derive(Clone, Debug, PartialEq)]
pub enum GpuProbe {
    NotAvailable,
    Ready(Vec<GpuDevice>),
}

const GPU_PROBE_CMD: &str = concat!(
    r#"sh -c 'if [ -n "$HOME" ]; then PATH="${PATH:+$PATH:}$HOME/.local/bin"; fi; export LC_ALL=C PATH; "#,
    r#"if ! command -v nvidia-smi >/dev/null 2>&1; then echo "@NOGPU"; exit 0; fi; "#,
    r#"echo "@GPU"; out=$(nvidia-smi --query-gpu=index,uuid,name,temperature.gpu,power.draw,power.limit,utilization.gpu,memory.used,memory.total --format=csv,noheader,nounits 2>&1); "#,
    r#"rc=$?; echo "@GPURC $rc"; printf "%s\n" "$out"; "#,
    r#"if [ "$rc" -eq 0 ]; then echo "@APPS"; nvidia-smi --query-compute-apps=gpu_uuid,pid,process_name,used_gpu_memory --format=csv,noheader,nounits 2>/dev/null || true; fi'"#,
);

pub async fn probe_nvidia_gpus(link: Arc<Link>) -> Result<GpuProbe, String> {
    let (stdout, stderr, code) =
        run_command_bounded(&link, GPU_PROBE_CMD, DEEP_MAX_BYTES, DEEP_TIMEOUT).await?;
    if stdout.trim().is_empty() && code.is_some_and(|c| c != 0) {
        return Err(clean_remote_field(&stderr, 220));
    }
    Ok(parse_gpu_probe(&stdout))
}

fn split_csv(line: &str) -> Vec<String> {
    let mut fields = Vec::new();
    let mut cur = String::new();
    let mut in_quotes = false;
    let mut chars = line.chars().peekable();
    while let Some(c) = chars.next() {
        match c {
            '"' => {
                if in_quotes && chars.peek() == Some(&'"') {
                    chars.next();
                    cur.push('"');
                } else {
                    in_quotes = !in_quotes;
                }
            }
            ',' if !in_quotes => {
                fields.push(cur.trim().to_string());
                cur.clear();
            }
            _ => cur.push(c),
        }
    }
    fields.push(cur.trim().to_string());
    fields
}

fn parse_gpu_opt_f32(raw: &str) -> Option<f32> {
    let s = raw.trim();
    if s.is_empty() || s.starts_with('[') {
        return None;
    }
    let v: f32 = s.parse().ok()?;
    v.is_finite().then_some(v.max(0.))
}

fn parse_gpu_opt_u64(raw: &str) -> Option<u64> {
    let s = raw.trim();
    if s.is_empty() || s.starts_with('[') {
        return None;
    }
    s.parse::<u64>().ok()
}

fn parse_gpu_probe(raw: &str) -> GpuProbe {
    let mut section = "";
    let mut gpu_rc: Option<i32> = None;
    let mut gpu_lines = Vec::new();
    let mut app_lines = Vec::new();

    for line in raw.lines() {
        let t = line.trim();
        if t == "@NOGPU" {
            return GpuProbe::NotAvailable;
        }
        if t == "@GPU" {
            section = "gpu";
            continue;
        }
        if let Some(rc) = t.strip_prefix("@GPURC ") {
            gpu_rc = rc.trim().parse().ok();
            continue;
        }
        if t == "@APPS" {
            section = "apps";
            continue;
        }
        if t.is_empty() {
            continue;
        }
        match section {
            "gpu" => gpu_lines.push(line),
            "apps" => app_lines.push(line),
            _ => {}
        }
    }

    if gpu_rc != Some(0) {
        return GpuProbe::NotAvailable;
    }

    let mut devices = Vec::new();
    for line in gpu_lines {
        let cols = split_csv(line);
        if cols.len() < 9 {
            continue;
        }
        let Ok(index) = cols[0].parse::<u32>() else {
            continue;
        };
        devices.push(GpuDevice {
            index,
            uuid: clean_remote_field(&cols[1], 80),
            name: clean_remote_field(&cols[2], 80),
            temp_c: parse_gpu_opt_u64(&cols[3]).and_then(|v| u32::try_from(v).ok()),
            power_w: parse_gpu_opt_f32(&cols[4]),
            power_limit_w: parse_gpu_opt_f32(&cols[5]),
            util_pct: parse_gpu_opt_u64(&cols[6]).map(|v| v.min(100) as u8),
            mem_used_mib: parse_gpu_opt_u64(&cols[7]).unwrap_or(0),
            mem_total_mib: parse_gpu_opt_u64(&cols[8]).unwrap_or(0),
            apps: Vec::new(),
        });
    }
    if devices.is_empty() {
        return GpuProbe::NotAvailable;
    }
    devices.truncate(32);

    for line in app_lines {
        let cols = split_csv(line);
        if cols.len() < 4 {
            continue;
        }
        let uuid = clean_remote_field(&cols[0], 80);
        let Ok(pid) = cols[1].parse::<u32>() else {
            continue;
        };
        let used_mib = parse_gpu_opt_u64(cols.last().map(String::as_str).unwrap_or("")).unwrap_or(0);
        let proc_name = cols[2..cols.len() - 1].join(", ");
        let app = GpuApp {
            pid,
            name: clean_remote_field(&proc_name, 120),
            used_mib,
        };
        if let Some(dev) = devices.iter_mut().find(|d| d.uuid == uuid)
            && dev.apps.len() < 32
        {
            dev.apps.push(app);
        }
    }

    GpuProbe::Ready(devices)
}

#[cfg(test)]
mod tests {
    use super::*;

    const FIRST: &str = "@cpu
cpu  1000 0 500 8000 500 0 0 0 0 0
cpu0 500 0 250 4000 250 0 0 0 0 0
cpu1 500 0 250 4000 250 0 0 0 0 0
@load
0.42 0.51 0.48 1/123 4567
1052880.50 4000000.00
@memory
MemTotal:        8388608 kB
MemFree:         1000000 kB
MemAvailable:    6291456 kB
Buffers:          100000 kB
Cached:          2000000 kB
@net eth0
  eth0: 1000000 10 0 0 0 0 0 0 500000 20 0 0 0 0 0 0
veth-eth0: 9 9 9 9 9 9 9 9 9 9 9 9 9 9 9 9
@disk
Filesystem     Type     1024-blocks      Used Available Capacity Mounted on
udev           devtmpfs     4000000         0   4000000       0% /dev
/dev/vda1      ext4        83886080  30408704  53477376      37% /
/dev/loop3     squashfs       65536     65536         0     100% /snap/core/1
/dev/vda1      ext4        83886080  30408704  53477376      37% /var/lib/docker/x
/dev/vdb1      xfs        524288000 432013312  92274688      83% /data
/dev/vdc1      ext4      2147483648 966367641 118111600      45% /mnt/my backup
tank/home      zfs         10485760   1048576   9437184      10% /home
tmpfs          tmpfs         800000      1000    799000       1% /run
@end
";

    #[test]
    fn one_answer_is_understood() {
        let (reading, _) = read(FIRST).unwrap();
        assert_eq!(reading.cores, 2);
        assert_eq!(reading.load, ["0.42", "0.51", "0.48"]);
        assert_eq!(reading.uptime, 1052880.5);
        assert_eq!(reading.memory, Usage { used: 2 << 30, total: 8 << 30 });
        assert_eq!(reading.cpu, None);
        assert_eq!(reading.net, Some(Net { name: "eth0".into(), speed: None }));
        let disks: Vec<_> = reading.disks.iter().map(|d| (&d.at[..], d.percent)).collect();
        assert_eq!(disks, [("/", 37), ("/data", 83), ("/home", 10), ("/mnt/my backup", 45)]);
    }

    #[test]
    fn two_answers_give_speeds() {
        let next = FIRST
            .replace("cpu  1000 0 500 8000 500", "cpu  1300 0 600 8500 600")
            .replace("1052880.50", "1052882.50")
            .replace("eth0: 1000000", "eth0: 3000000")
            .replace(" 500000 20", " 700000 20");
        let (_, before) = read(FIRST).unwrap();
        let (mut reading, now) = read(&next).unwrap();
        compare(&mut reading, &before, &now);
        assert_eq!(reading.cpu, Some(0.4));
        assert_eq!(reading.net.unwrap().speed, Some([1_000_000, 100_000]));

        // 倒着比：数变小了，宁可不说也不瞎说。
        let (mut reading, _) = read(FIRST).unwrap();
        compare(&mut reading, &now, &before);
        assert_eq!((reading.cpu, reading.net.unwrap().speed), (None, None));
    }

    #[test]
    fn plain_df_and_old_kernels_work_too() {
        let old = FIRST
            .lines()
            .filter(|line| !line.starts_with("MemAvailable"))
            .map(|line| line.replace("Filesystem     Type    ", "Filesystem"))
            .map(|line| line.replace(" ext4 ", " ").replace(" xfs ", " ").replace("@net eth0", "@net "))
            .collect::<Vec<_>>()
            .join("\n");
        let (reading, _) = read(&old).unwrap();
        assert_eq!(reading.memory.used, (8388608 - 3100000) * 1024);
        assert_eq!(reading.net.unwrap().name, "eth0");
        let disks: Vec<_> = reading.disks.iter().map(|d| &d.at[..]).collect();
        assert_eq!(disks, ["/", "/data", "/mnt/my backup"]);
    }

    #[test]
    fn containers_show_only_their_root() {
        let line = "overlay overlay 61202244 11053600 47007316 19% /";
        assert_eq!(disk(line, true).unwrap().percent, 19);
        assert_eq!(disk("/dev/vda1 ext4 61202244 11053600 47007316 19% /etc/hosts", true), None);
        assert_eq!(disk("shm tmpfs 65536 0 65536 0% /dev/shm", true), None);
        assert_eq!(disk("", true), None);
    }

    #[test]
    fn broken_answers_are_not_guessed_at() {
        for bad in ["", "@end\n", "@cpu\n@load\n\n@end\n", "@cpu\ncpu 1 2\n@load\n0.1 0.2 0.3\n5 5\n@end\n"] {
            assert_eq!(read(bad), None, "{bad:?}");
        }
    }

    #[test]
    fn odd_servers_are_named_only_when_sure() {
        assert!(is_windows("'exec' is not recognized as an internal or external command,".as_bytes()));
        assert!(is_windows(b"+ FullyQualifiedErrorId : CommandNotFoundException"));
        // Linux 上不让跑命令的几种说法。
        for said in ["rbash: line 1: exec: restricted", "This account is currently not available.", ""] {
            assert!(!is_windows(said.as_bytes()));
        }
    }

    #[test]
    fn a_hostile_server_cannot_flood_the_page() {
        let mut answer = FIRST.replace("@end\n", "").replace("1052880.50", "10");
        for number in 0..3000 {
            answer += &format!("/dev/x{number} ext4 {} 1 1 1% /{}\n", u64::MAX, "长".repeat(900));
        }
        let (reading, _) = read(&answer).unwrap();
        assert_eq!(reading.disks.len(), MOST_DISKS);
        assert!(reading.disks.iter().all(|disk| disk.at.chars().count() <= 200));
        for uptime in ["NaN", "inf", "-5"] {
            assert!(read(&FIRST.replace("1052880.50", uptime)).is_none());
        }
    }

    #[test]
    fn systems_have_short_names() {
        let on = |text: &str| system(&format!("欢迎光临\n\n@system {text}\n@end\n"));
        assert_eq!(on("Linux\nNAME=\"Ubuntu\"\nVERSION_ID=\"24.04\"").as_deref(), Some("Ubuntu 24.04"));
        assert_eq!(on("Linux\nPRETTY_NAME=\"x\"\nNAME='Arch Linux'").as_deref(), Some("Arch Linux"));
        assert_eq!(on("Linux").as_deref(), Some("Linux"));
        assert_eq!(on("Darwin"), None);
        assert_eq!(system("'exec' is not recognized"), None);
    }

    #[test]
    fn the_script_survives_any_shell() {
        let inside = SCRIPT.strip_prefix("exec sh -c '").and_then(|rest| rest.strip_suffix('\''));
        assert!(!inside.unwrap().contains(['\'', '\\', '!', '\n']));
        for cmd in [PROCS_PORTS_CMD, DOCKER_PROBE_CMD, GPU_PROBE_CMD] {
            assert!(!cmd.contains("@system"), "deep probe must not contain @system: {cmd}");
        }
    }

    #[test]
    fn swap_multinic_and_disk_io_parse_and_dedup() {
        let s1 = "\
@cpu
cpu  1000 0 500 8000 500 0 0 0 0 0
cpu0 500 0 250 4000 250 0 0 0 0 0
@load
0.20 0.30 0.40 1/80 100
1000.00 2000.00
@memory
MemTotal:        8388608 kB
MemAvailable:    4194304 kB
SwapTotal:       2097152 kB
SwapFree:        1572864 kB
@net eth0
  lo: 100 1 0 0 0 0 0 0 100 1 0 0 0 0 0 0
  ens3: 50000 10 0 0 0 0 0 0 20000 10 0 0 0 0 0 0
  eth0: 1000 1 0 0 0 0 0 0 500 1 0 0 0 0 0 0
@disk
Filesystem Type 1024-blocks Used Available Capacity Mounted on
/dev/vda1 ext4 41943040 10485760 31457280 25% /
/dev/nvme0n1p1 ext4 83886080 20971520 62914560 25% /data
@io
   7       0 loop0 999 0 999 0 999 0 999 0 0 0 0
   252     0 vda 10 0 200 0 10 0 100 0 0 0 0
   252     1 vda1 10 0 180 0 10 0 80 0 0 0 0
   259     0 nvme0n1 10 0 400 0 10 0 200 0 0 0 0
   259     1 nvme0n1p1 10 0 360 0 10 0 160 0 0 0 0
@end
";
        let s2 = "\
@cpu
cpu  1200 0 600 8700 500 0 0 0 0 0
cpu0 600 0 300 4350 250 0 0 0 0 0
@load
0.20 0.30 0.40 1/80 100
1002.00 2004.00
@memory
MemTotal:        8388608 kB
MemAvailable:    4194304 kB
SwapTotal:       2097152 kB
SwapFree:        1572864 kB
@net eth0
  lo: 200 2 0 0 0 0 0 0 200 2 0 0 0 0 0 0
  ens3: 54000 11 0 0 0 0 0 0 22000 11 0 0 0 0 0 0
  eth0: 5000 2 0 0 0 0 0 0 2500 2 0 0 0 0 0 0
@disk
Filesystem Type 1024-blocks Used Available Capacity Mounted on
/dev/vda1 ext4 41943040 10485760 31457280 25% /
/dev/nvme0n1p1 ext4 83886080 20971520 62914560 25% /data
@io
   7       0 loop0 9999 0 9999 0 9999 0 9999 0 0 0 0
   252     0 vda 20 0 240 0 20 0 120 0 0 0 0
   252     1 vda1 20 0 200 0 20 0 90 0 0 0 0
   259     0 nvme0n1 20 0 460 0 20 0 220 0 0 0 0
   259     1 nvme0n1p1 20 0 400 0 20 0 180 0 0 0 0
@end
";
        let (r1, c1) = read(s1).unwrap();
        assert_eq!(r1.swap, Usage { used: 512 << 20, total: 2 << 30 });
        assert_eq!(r1.net.as_ref().unwrap().name, "eth0");
        assert_eq!(
            r1.nets.iter().map(|n| n.name.as_str()).collect::<Vec<_>>(),
            vec!["eth0", "ens3"]
        );
        let (mut r2, c2) = read(s2).unwrap();
        compare(&mut r2, &c1, &c2);
        assert_eq!(r2.net.as_ref().unwrap().speed, Some([2000, 1000]));
        assert_eq!(r2.nets[1].speed, Some([2000, 1000]));
        // 整机 I/O 仅合计整盘 vda(40r,20w) + nvme0n1(60r,20w) = (100r,40w) 扇区 / 2s * 512B。
        assert_eq!(r2.disk_io, Some([25_600, 10_240]));
        // 单盘优先取分区自身：vda1(20r,10w)/2s*512B，nvme0n1p1(40r,20w)/2s*512B。
        assert_eq!(r2.disks[0].io_speed, Some([5_120, 2_560]));
        assert_eq!(r2.disks[1].io_speed, Some([10_240, 5_120]));
    }

    #[test]
    fn validators_and_sanitizers_block_injection_and_spoof() {
        assert!(validate_kill_pid(0).is_err());
        assert!(validate_kill_pid(1).is_err());
        assert!(validate_kill_pid(u32::MAX).is_err());
        assert!(validate_kill_pid(i32::MAX as u32 + 1).is_err());
        assert_eq!(validate_kill_pid(2).unwrap(), 2);
        assert_eq!(parse_busybox_size_kb("12中"), None);
        assert_eq!(parse_busybox_size_kb("4m"), Some(4096));
        assert_eq!(validate_hex_container_id("0123456789ab").as_deref(), Some("0123456789ab"));
        assert_eq!(validate_hex_container_id(&"a".repeat(64)).as_deref(), Some("a".repeat(64).as_str()));
        for bad in ["", "0123456789a", "ABCDEF012345", "0123456789ab;id", "0123456789ab$(id)"] {
            assert_eq!(validate_hex_container_id(bad), None, "{bad:?}");
        }
        assert_eq!(clean_remote_field("\x1b[31mhi\x1b[0m\u{202E}\u{061C}ok\n!", 20), "hiok !");
        // 未终止的 CSI/OSC 不能吞掉后续换行与日志。
        let unterminated = "\x1b[31\n[ERROR] kept\n\x1b]0;no-bel\n[WARN] also-kept";
        assert_eq!(
            strip_ansi_and_spoof(unterminated, 10, 64),
            vec!["", "[ERROR] kept", "", "[WARN] also-kept"]
        );
        // 含 `,pid=1` 的恶意进程名不能伪造 PID。
        let spoof_ss = parse_ss_users("users:((\"evil,pid=1\",pid=999,fd=3))");
        assert_eq!(spoof_ss, (Some(999), "evil,pid=1".into()));
        // LVM dm-0 与物理盘并存时不双倍累加。
        let raw_io = vec![
            ("sda".into(), [100, 50]),
            ("sda1".into(), [80, 40]),
            ("dm-0".into(), [80, 40]),
        ];
        assert_eq!(sum_whole_disk_sectors(&raw_io), Some([100, 50]));
        // nvidia-smi 进程名包含未转义逗号时仍能正确提取显存。
        let gpu_comma = "@GPU\n@GPURC 0\n0, GPU-1, \"NVIDIA \"\"RTX\"\" 5090\", 60, 200, 500, 50, 1024, 32607\n@APPS\nGPU-1, 77, python3 foo,bar.py, 4096\n";
        let GpuProbe::Ready(devs) = parse_gpu_probe(gpu_comma) else { panic!("expected gpu"); };
        assert_eq!(devs[0].apps[0].name, "python3 foo, bar.py");
        assert_eq!(devs[0].apps[0].used_mib, 4096);
        let lines = strip_ansi_and_spoof("\x1b[32m[INFO]\x1b[0m one\nline2\nline3", 2, 10);
        assert_eq!(lines, vec!["line2", "line3"]);
    }

    #[test]
    fn gnu_busybox_ps_and_ss_netstat_parse() {
        let gnu = "\
@UID
1000
@PS
  123 root     12.5  3.2 262144 /usr/sbin/nginx -g daemon off;
  456 tester    0.1  8.5 700000 postgres: writer
@PORT
@TOOL ss
tcp LISTEN 0 511 0.0.0.0:443 0.0.0.0:* users:((\"nginx\",pid=123,fd=6))
tcp LISTEN 0 128 [::]:22 [::]:*
udp UNCONN 0 0 127.0.0.1:5353 0.0.0.0:*
";
        let snap = parse_procs_ports(gnu);
        assert!(!snap.is_root);
        assert!(snap.has_hidden_pids);
        assert_eq!(snap.processes.len(), 2);
        assert_eq!(snap.processes[0].pid, 123);
        assert_eq!(snap.ports.len(), 3);
        assert_eq!(snap.ports[0].port, 22);
        assert_eq!(snap.ports[1].port, 443);
        assert_eq!(snap.ports[1].pid, Some(123));
        assert_eq!(snap.ports[1].process, "nginx");

        let bb = "\
@UID
0
@PS
@PSBB
PID USER RSS COMMAND
  1 root 1024 /sbin/init
 88 tester 2m python3 -m http.server 18089
@PORT
@TOOL netstat
Proto Recv-Q Send-Q Local Address Foreign Address State PID/Program name
tcp 0 0 127.0.0.1:18089 0.0.0.0:* LISTEN 88/python3
udp 0 0 0.0.0.0:5353 0.0.0.0:* 99/dnsmasq
";
        let snap = parse_procs_ports(bb);
        assert!(snap.is_root);
        assert!(!snap.has_hidden_pids);
        assert_eq!(snap.processes.len(), 2);
        assert_eq!(snap.processes[0].pid, 88);
        assert_eq!(snap.processes[0].rss_kb, 2048);
        assert_eq!(snap.processes[1].pid, 1);
        assert_eq!(snap.ports.len(), 2);
        assert_eq!(snap.ports[1].port, 18089);
        assert_eq!(snap.ports[1].pid, Some(88));
        assert_eq!(snap.ports[1].process, "python3");
    }

    #[test]
    fn docker_and_gpu_probes_join_cleanly() {
        let id1 = "1111111111111111111111111111111111111111111111111111111111111111";
        let id2 = "2222222222222222222222222222222222222222222222222222222222222222";
        let docker_raw = format!(
            "@PS\n@PSRC 0\n\
             {id2}\tapi\texample/api:1\texited\tExited (0) 2m ago\t\n\
             {id1}\tweb\tnginx:1.27\trunning\tUp 3h\t0.0.0.0:8080->80/tcp\n\
             @STATS\n\
             {id1}\t12.34%\t128MiB / 4GiB\t3.12%\n"
        );
        let DockerProbe::Ready(list) = parse_docker_probe(&docker_raw) else {
            panic!("expected ready docker list");
        };
        assert_eq!(list.len(), 2);
        assert_eq!(list[0].name, "web");
        assert_eq!(list[0].cpu, Some(12.34));
        assert_eq!(list[0].mem_usage, "128MiB / 4GiB");
        assert_eq!(list[1].name, "api");
        assert_eq!(list[1].cpu, None);
        assert_eq!(parse_docker_probe("@NODOCKER\n"), DockerProbe::NotInstalled);
        assert!(matches!(
            parse_docker_probe("@PS\n@PSRC 1\npermission denied\n"),
            DockerProbe::Unavailable(_)
        ));

        let gpu_raw = "\
@GPU
@GPURC 0
0, GPU-aaaa, \"NVIDIA RTX 5090\", 62, 320.5, 575.0, 88, 18432, 32607
1, GPU-bbbb, NVIDIA L40S, [N/A], 70.0, 350.0, 12, 1024, 46068
@APPS
GPU-aaaa, 4321, /usr/bin/python3, 16384
";
        let GpuProbe::Ready(gpus) = parse_gpu_probe(gpu_raw) else {
            panic!("expected ready gpu list");
        };
        assert_eq!(gpus.len(), 2);
        assert_eq!(gpus[0].name, "NVIDIA RTX 5090");
        assert_eq!(gpus[0].temp_c, Some(62));
        assert_eq!(gpus[0].apps.len(), 1);
        assert_eq!(gpus[0].apps[0].pid, 4321);
        assert_eq!(gpus[1].temp_c, None);
        assert_eq!(parse_gpu_probe("@NOGPU\n"), GpuProbe::NotAvailable);
    }

    /// 这台电脑是 Mac，脚本应该老实说自己不是 Linux；输入断了它要自己结束。
    #[cfg(target_os = "macos")]
    #[test]
    fn the_script_ends_with_its_input() {
        let run = std::process::Command::new("/bin/sh")
            .args(["-c", SCRIPT])
            .stdin(std::process::Stdio::null())
            .output()
            .unwrap();
        assert!(run.status.success() || run.status.code() == Some(1), "{:?}", run.status);
        let hello = String::from_utf8(run.stdout).unwrap();
        assert!(hello.contains("\n@system Darwin\n") && hello.ends_with("\n@end\n"), "{hello}");
        assert_eq!(system(&hello), None);
    }
}
