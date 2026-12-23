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
    r#"echo "@net $i"; if [ -n "$i" ]; then grep -F "$i:" /proc/net/dev; else cat /proc/net/dev; fi; "#,
    r#"echo "@disk"; $d 2>/dev/null; echo "@end"; "#,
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
    pub net: Option<Net>,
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
}

/// 从开机起一直往上加的数，两次相减才有意义。
#[derive(Clone, Debug, Default, PartialEq)]
struct Counters {
    uptime: f64,
    busy: u64,
    all: u64,
    net: Option<(String, [u64; 2])>,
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
        match timeout_at(Instant::now() + PATIENCE, pipe.channel.data(&b"\n"[..])).await {
            Ok(Ok(())) => {}
            Ok(Err(_)) => return Trouble::Lost,
            Err(_) => return Trouble::Silent,
        }
        let answer = match pipe.answer().await {
            Ok(answer) => answer,
            Err(why) => return why,
        };
        let Some((mut reading, now)) = read(&answer) else {
            return Trouble::Silent;
        };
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

/// 服务器给的名字，太长的截断。
fn short(name: &str) -> String {
    name.chars().take(200).collect()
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
    let (mut part, mut route) = ("", "");
    let mut memory = Memory::default();
    let mut nets = Vec::new();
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
            (part, route) = name.split_once(' ').unwrap_or((name, ""));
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
            "net" => nets.extend(net(line).filter(|(name, _)| route.is_empty() || name == route)),
            "disk" if line.starts_with("Filesystem") => {
                typed = line.split_whitespace().nth(1) == Some("Type")
            }
            "disk" => reading.disks.extend(disk(line, typed)),
            _ => {}
        }
    }
    if now.all == 0 {
        return None;
    }
    reading.memory = memory.usage()?;
    // 没有默认路由时，挑收发最多的那块网卡。
    now.net = nets.into_iter().max_by_key(|(_, [got, sent])| got.saturating_add(*sent));
    reading.net = now.net.clone().map(|(name, _)| Net { name, speed: None });
    tidy(&mut reading.disks);
    Some((reading, now))
}

/// 和上一次比，算出 CPU 占用和网速。
fn compare(reading: &mut Reading, before: &Counters, now: &Counters) {
    // 数变小了说明服务器那边重新数过，这一次就不算。
    let all = now.all.checked_sub(before.all).filter(|all| *all > 0);
    let busy = now.busy.checked_sub(before.busy);
    reading.cpu = all.zip(busy).map(|(all, busy)| (busy as f64 / all as f64).min(1.) as f32);

    let took = now.uptime - before.uptime;
    let speed = |now: u64, before: u64| Some((now.checked_sub(before)? as f64 / took) as u64);
    if let (Some(net), Some((name, new)), Some((was, old))) =
        (&mut reading.net, &now.net, &before.net)
        && name == was
        && took > 0.
    {
        net.speed = speed(new[0], old[0]).zip(speed(new[1], old[1])).map(|(got, sent)| [got, sent]);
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
            _ => {}
        }
    }

    fn usage(&self) -> Option<Usage> {
        let left = self.available.unwrap_or(self.spare.saturating_sub(self.shared));
        let used = self.total.saturating_sub(left);
        (self.total > 0).then_some(Usage { used: used * 1024, total: self.total * 1024 })
    }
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
    (keep && usage.total > 0).then(|| Disk { source: short(source), at: short(at), usage, percent })
}

/// 同一个设备挂在好几处时只留路径最短的那处。`/` 排第一，其余按路径排。
fn tidy(disks: &mut Vec<Disk>) {
    disks.sort_by_key(|disk| disk.at.len());
    let mut seen = HashSet::new();
    disks.retain(|disk| !disk.source.starts_with("/dev/") || seen.insert(disk.source.clone()));
    disks.sort_by(|a, b| (a.at != "/", &a.at).cmp(&(b.at != "/", &b.at)));
    disks.truncate(MOST_DISKS);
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
