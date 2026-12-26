//! 本机保存的东西：主机、分组和服务器指纹。密码不在这里，在系统钥匙串里（见 secret.rs）。

use crate::theme::ThemeId;
use anyhow::{Context as _, Result};
use russh::keys::{HashAlg, PublicKey};
use serde::{Deserialize, Serialize};
use std::{
    fs,
    io::Write as _,
    path::{Path, PathBuf},
};

/// 数据目录。测试时用环境变量指到临时目录，免得动到真数据。
pub fn data_dir() -> PathBuf {
    if let Some(dir) = std::env::var_os("SSH_TOOL_DATA_DIR") {
        return PathBuf::from(dir);
    }
    dirs::data_dir()
        .unwrap_or_else(|| PathBuf::from("."))
        .join("ssh-tool")
}

pub const DEFAULT_GROUP: &str = "默认分组";

/// 用什么登录。密码和密钥口令都不在这里，在系统钥匙串里（见 secret.rs）。
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Auth {
    #[default]
    Password,
    /// 密钥文件的位置。只记位置，不抄内容。
    Key(String),
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Host {
    /// 保存时由 HostStore 编号，0 表示还没保存过。
    pub id: u64,
    pub name: String,
    pub addr: String,
    pub port: u16,
    pub user: String,
    pub group: String,
    #[serde(default)]
    pub auth: Auth,
    /// 密码或口令要不要存进系统钥匙串。
    #[serde(default)]
    pub remember: bool,
    /// 上次连上的时间，从 1970 年起的秒数。
    #[serde(default)]
    pub last: Option<u64>,
}

/// 先写到旁边的临时文件再改名，写到一半断电也不会弄坏原文件。
fn write_atomic(path: &Path, bytes: &[u8]) -> Result<()> {
    if let Some(dir) = path.parent() {
        fs::create_dir_all(dir)?;
    }
    let tmp = path.with_extension("tmp");
    let mut file = fs::File::create(&tmp)?;
    file.write_all(bytes)?;
    file.sync_all()?;
    drop(file);
    fs::rename(&tmp, path)?;
    Ok(())
}

#[derive(Clone, Default, Serialize, Deserialize)]
struct Saved {
    next_id: u64,
    /// 除了“默认分组”以外的分组，空的也留着。
    groups: Vec<String>,
    hosts: Vec<Host>,
}

/// 主机和分组。每次改动都先写进文件，写成了才算数。
pub struct HostStore {
    path: PathBuf,
    saved: Saved,
}

impl HostStore {
    pub fn open(dir: &Path) -> Result<Self> {
        let path = dir.join("hosts.json");
        let saved = match fs::read(&path) {
            Ok(bytes) => serde_json::from_slice(&bytes)
                .with_context(|| format!("主机列表读不懂：{}", path.display()))?,
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => Saved::default(),
            Err(err) => return Err(err.into()),
        };
        Ok(Self { path, saved })
    }

    pub fn empty(dir: &Path) -> Self {
        Self {
            path: dir.join("hosts.json"),
            saved: Saved::default(),
        }
    }

    fn change<T>(&mut self, edit: impl FnOnce(&mut Saved) -> T) -> Result<T> {
        let mut next = self.saved.clone();
        let out = edit(&mut next);
        write_atomic(&self.path, &serde_json::to_vec_pretty(&next)?)?;
        self.saved = next;
        Ok(out)
    }

    pub fn hosts(&self) -> &[Host] {
        &self.saved.hosts
    }

    pub fn get(&self, id: u64) -> Option<&Host> {
        self.saved.hosts.iter().find(|host| host.id == id)
    }

    /// 所有分组和各有几台，默认分组排第一。
    pub fn groups(&self) -> Vec<(String, usize)> {
        let count = |name: &str| self.saved.hosts.iter().filter(|h| h.group == name).count();
        std::iter::once(DEFAULT_GROUP)
            .chain(self.saved.groups.iter().map(String::as_str))
            .map(|name| (name.to_string(), count(name)))
            .collect()
    }

    /// 连上过的主机，最近的在前。
    pub fn recent(&self) -> Vec<&Host> {
        let mut recent: Vec<_> = self.saved.hosts.iter().filter(|h| h.last.is_some()).collect();
        recent.sort_by_key(|host| std::cmp::Reverse(host.last));
        recent
    }

    /// 新主机（编号 0）加到最后，老主机原地替换。返回带编号的主机。
    pub fn put(&mut self, mut host: Host) -> Result<Host> {
        self.change(|saved| {
            if host.group != DEFAULT_GROUP && !saved.groups.contains(&host.group) {
                saved.groups.push(host.group.clone());
            }
            match saved.hosts.iter_mut().find(|h| h.id == host.id) {
                Some(old) => *old = host.clone(),
                None => {
                    saved.next_id += 1;
                    host.id = saved.next_id;
                    saved.hosts.push(host.clone());
                }
            }
            host
        })
    }

    /// 批量新增主机（导入配置用），只原子写盘一次。
    pub fn put_many(&mut self, hosts: Vec<Host>) -> Result<Vec<Host>> {
        if hosts.is_empty() {
            return Ok(Vec::new());
        }
        self.change(|saved| {
            let mut added = Vec::with_capacity(hosts.len());
            for mut host in hosts {
                if host.group != DEFAULT_GROUP && !saved.groups.contains(&host.group) {
                    saved.groups.push(host.group.clone());
                }
                saved.next_id += 1;
                host.id = saved.next_id;
                saved.hosts.push(host.clone());
                added.push(host);
            }
            added
        })
    }

    /// 照着一台再加一台，紧挨着放在它下面。没有这台就什么都不做。
    pub fn duplicate(&mut self, id: u64) -> Result<Option<Host>> {
        let Some(at) = self.saved.hosts.iter().position(|host| host.id == id) else {
            return Ok(None);
        };
        let base = format!("{} 副本", self.saved.hosts[at].name);
        let name = std::iter::once(base.clone())
            .chain((2..).map(|n| format!("{base} {n}")))
            .find(|name| self.saved.hosts.iter().all(|host| host.name != *name));
        self.change(|saved| {
            saved.next_id += 1;
            let copy = Host {
                id: saved.next_id,
                name: name.unwrap_or(base),
                last: None,
                ..saved.hosts[at].clone()
            };
            saved.hosts.insert(at + 1, copy.clone());
            Some(copy)
        })
    }

    pub fn remove(&mut self, id: u64) -> Result<()> {
        self.change(|saved| saved.hosts.retain(|host| host.id != id))
    }

    pub fn touch(&mut self, id: u64, now: u64) -> Result<()> {
        self.change(|saved| {
            if let Some(host) = saved.hosts.iter_mut().find(|h| h.id == id) {
                host.last = Some(now);
            }
        })
    }

    /// 名字空着或已经有了就不加，返回 false。
    pub fn add_group(&mut self, name: &str) -> Result<bool> {
        if name.is_empty() || self.groups().iter().any(|(have, _)| have == name) {
            return Ok(false);
        }
        self.change(|saved| saved.groups.push(name.to_string()))?;
        Ok(true)
    }

    /// 默认分组不能改名；新名字空着或和别的分组重名也不行，返回 false。
    pub fn rename_group(&mut self, old: &str, new: &str) -> Result<bool> {
        let taken = self.groups().iter().any(|(have, _)| have == new);
        if old == DEFAULT_GROUP || new.is_empty() || taken {
            return Ok(false);
        }
        self.change(|saved| {
            saved.groups.iter_mut().filter(|g| *g == old).for_each(|g| *g = new.to_string());
            for host in saved.hosts.iter_mut().filter(|h| h.group == old) {
                host.group = new.to_string();
            }
        })?;
        Ok(true)
    }

    /// 删分组不删主机，里面的主机挪到默认分组。
    pub fn remove_group(&mut self, name: &str) -> Result<()> {
        self.change(|saved| {
            saved.groups.retain(|group| group != name);
            for host in saved.hosts.iter_mut().filter(|h| h.group == name) {
                host.group = DEFAULT_GROUP.to_string();
            }
        })
    }
}

/// 一条快捷命令。不加密，弹窗里说清楚了别写密码。
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct Shortcut {
    /// 保存时由 ShortcutStore 编号，0 表示还没保存过。
    pub id: u64,
    /// 可以空着，那就显示命令本身。
    pub name: String,
    pub command: String,
}

impl Shortcut {
    pub fn label(&self) -> &str {
        if self.name.is_empty() { &self.command } else { &self.name }
    }

    /// 填进终端的样子。文件可能被人手改过，换行一定要去掉，不然填进去就等于按了回车。
    pub fn line(&self) -> String {
        self.command.replace(char::is_control, " ")
    }
}

#[derive(Clone, Serialize, Deserialize)]
struct Shortcuts {
    next_id: u64,
    list: Vec<Shortcut>,
}

impl Default for Shortcuts {
    fn default() -> Self {
        let list = ["df -h", "free -h", "uptime", "ls -lah"].into_iter().zip(1..);
        let list = list.map(|(command, id)| Shortcut { id, name: String::new(), command: command.into() });
        Self { next_id: 4, list: list.collect() }
    }
}

/// 快捷命令，所有主机共用。每次改动都先写进文件，写成了才算数。
pub struct ShortcutStore {
    path: PathBuf,
    saved: Shortcuts,
    /// 读不出来的原因。这时先用自带的几条，但不许保存，免得盖掉原文件。
    broken: Option<String>,
}

impl ShortcutStore {
    pub fn open(dir: &Path) -> Self {
        let path = dir.join("shortcuts.json");
        let (saved, broken) = match fs::read(&path) {
            Ok(bytes) => match serde_json::from_slice::<Shortcuts>(&bytes) {
                Ok(mut saved) => {
                    // 编号只在软件开着时有用，每次重新编：文件可能被人手改过，
                    // 编号重了的话，点这条会填出那条，删一条会少两条。
                    for (shortcut, id) in saved.list.iter_mut().zip(1..) {
                        shortcut.id = id;
                    }
                    saved.next_id = saved.list.len() as u64;
                    (saved, None)
                }
                Err(err) => (Shortcuts::default(), Some(format!("快捷命令的文件读不懂：{err}"))),
            },
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => (Shortcuts::default(), None),
            Err(err) => (Shortcuts::default(), Some(err.to_string())),
        };
        Self { path, saved, broken }
    }

    pub fn list(&self) -> &[Shortcut] {
        &self.saved.list
    }

    pub fn get(&self, id: u64) -> Option<&Shortcut> {
        self.saved.list.iter().find(|shortcut| shortcut.id == id)
    }

    fn change(&mut self, edit: impl FnOnce(&mut Shortcuts)) -> Result<()> {
        if let Some(why) = &self.broken {
            anyhow::bail!("{why}");
        }
        let mut next = self.saved.clone();
        edit(&mut next);
        write_atomic(&self.path, &serde_json::to_vec_pretty(&next)?)?;
        self.saved = next;
        Ok(())
    }

    /// 新的（编号 0）加到最后，老的原地替换。
    pub fn put(&mut self, mut shortcut: Shortcut) -> Result<()> {
        self.change(|saved| {
            match saved.list.iter_mut().find(|old| old.id == shortcut.id) {
                Some(old) => *old = shortcut,
                None => {
                    saved.next_id += 1;
                    shortcut.id = saved.next_id;
                    saved.list.push(shortcut);
                }
            }
        })
    }

    pub fn remove(&mut self, id: u64) -> Result<()> {
        self.change(|saved| saved.list.retain(|shortcut| shortcut.id != id))
    }
}

/// 用户自己调的东西。
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct Settings {
    /// 终端字号，没调过就是空。
    pub font_size: Option<u8>,
    /// 是否跟随系统明暗自动换主题。
    pub follow_system: bool,
    /// 不跟随系统时用的主题。
    #[serde(deserialize_with = "theme_or_cloud")]
    pub theme: ThemeId,
    /// 跟随系统时，系统浅色用的主题。
    #[serde(deserialize_with = "theme_or_cloud")]
    pub light_theme: ThemeId,
    /// 跟随系统时，系统深色用的主题。
    #[serde(deserialize_with = "theme_or_deepsea")]
    pub dark_theme: ThemeId,
}

fn theme_or_cloud<'de, D: serde::Deserializer<'de>>(d: D) -> std::result::Result<ThemeId, D::Error> {
    Ok(serde_json::Value::deserialize(d)
        .ok()
        .and_then(|v| serde_json::from_value(v).ok())
        .unwrap_or(ThemeId::Cloud))
}

fn theme_or_deepsea<'de, D: serde::Deserializer<'de>>(d: D) -> std::result::Result<ThemeId, D::Error> {
    Ok(serde_json::Value::deserialize(d)
        .ok()
        .and_then(|v| serde_json::from_value(v).ok())
        .unwrap_or(ThemeId::Deepsea))
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            font_size: None,
            follow_system: false,
            theme: ThemeId::Cloud,
            light_theme: ThemeId::Cloud,
            dark_theme: ThemeId::Deepsea,
        }
    }
}

impl Settings {
    /// 读不出来就用默认的，不为这个打扰用户。
    pub fn open(dir: &Path) -> Self {
        let mut settings: Self = fs::read(dir.join("settings.json"))
            .ok()
            .and_then(|bytes| serde_json::from_slice(&bytes).ok())
            .unwrap_or_default();
        settings.sanitize();
        settings
    }

    /// 文件可能被人手改过：浅色槽只留浅色，深色槽只留深色，字号夹在 10 到 28 之间。
    fn sanitize(&mut self) {
        self.font_size = self.font_size.map(|size| size.clamp(10, 28));
        if self.light_theme.is_dark() {
            self.light_theme = ThemeId::Cloud;
        }
        if !self.dark_theme.is_dark() {
            self.dark_theme = ThemeId::Deepsea;
        }
    }

    pub fn resolved_theme(&self, system_dark: bool) -> ThemeId {
        if self.follow_system {
            if system_dark { self.dark_theme } else { self.light_theme }
        } else {
            self.theme
        }
    }

    pub fn save(&self, dir: &Path) -> Result<()> {
        write_atomic(&dir.join("settings.json"), &serde_json::to_vec_pretty(self)?)
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum KeyCheck {
    Known,
    Unknown,
    /// 和上次记下的不一样。里面是上次的指纹。
    Changed { saved: String },
}

/// 认识的服务器。一行一台：`[地址]:端口 算法 公钥`，和 OpenSSH 的 known_hosts 一个写法。
#[derive(Clone)]
pub struct KnownHosts {
    path: PathBuf,
}

impl KnownHosts {
    pub fn open(dir: &Path) -> Self {
        Self {
            path: dir.join("known_hosts"),
        }
    }

    fn label(addr: &str, port: u16) -> String {
        format!("[{}]:{port}", addr.to_ascii_lowercase())
    }

    /// 文件读不出来或某一行看不懂时返回错误，不当成“没见过”放过去。
    pub fn check(&self, addr: &str, port: u16, key: &PublicKey) -> Result<KeyCheck> {
        let text = match fs::read_to_string(&self.path) {
            Ok(text) => text,
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(KeyCheck::Unknown),
            Err(err) => return Err(err.into()),
        };
        let label = Self::label(addr, port);
        let mut saved = None;
        for line in text.lines() {
            let Some((host, rest)) = line.split_once(' ') else {
                continue;
            };
            if host != label {
                continue;
            }
            let known = PublicKey::from_openssh(rest).context("记下的服务器指纹读不懂")?;
            if known.key_data() == key.key_data() {
                return Ok(KeyCheck::Known);
            }
            saved = Some(fingerprint(&known));
        }
        Ok(match saved {
            Some(saved) => KeyCheck::Changed { saved },
            None => KeyCheck::Unknown,
        })
    }

    pub fn remember(&self, addr: &str, port: u16, key: &PublicKey) -> Result<()> {
        let mut text = match fs::read_to_string(&self.path) {
            Ok(text) => text,
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => String::new(),
            Err(err) => return Err(err.into()),
        };
        if !text.is_empty() && !text.ends_with('\n') {
            text.push('\n');
        }
        // 去掉公钥后面的备注，只留算法和公钥本身。
        let key = key.to_openssh()?;
        let key = key.split(' ').take(2).collect::<Vec<_>>().join(" ");
        text.push_str(&format!("{} {key}\n", Self::label(addr, port)));
        write_atomic(&self.path, text.as_bytes())
    }
}

pub fn fingerprint(key: &PublicKey) -> String {
    key.fingerprint(HashAlg::Sha256).to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    // 只有公钥，是专门为测试生成的，没有对应的服务器。
    const KEY_A: &str =
        "ssh-ed25519 AAAAC3NzaC1lZDI1NTE5AAAAIAABAgMEBQYHCAkKCwwNDg8QERITFBUWFxgZGhscHR4f";
    const KEY_B: &str =
        "ssh-ed25519 AAAAC3NzaC1lZDI1NTE5AAAAIB8eHRwbGhkYFxYVFBMSERAPDg0MCwoJCAcGBQQDAgEA";

    fn temp(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("ssh-tool-{name}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let _ = fs::remove_file(&dir);
        dir
    }

    #[test]
    fn host_key_first_seen_then_known_then_changed() {
        let dir = temp("known");
        let known = KnownHosts::open(&dir);
        let a = PublicKey::from_openssh(KEY_A).unwrap();
        let b = PublicKey::from_openssh(KEY_B).unwrap();

        assert_eq!(known.check("Example.com", 22, &a).unwrap(), KeyCheck::Unknown);
        known.remember("Example.com", 22, &a).unwrap();
        assert_eq!(known.check("example.com", 22, &a).unwrap(), KeyCheck::Known);
        // 换了端口就是另一台，要重新确认。
        assert_eq!(known.check("example.com", 2222, &a).unwrap(), KeyCheck::Unknown);
        assert_eq!(
            known.check("example.com", 22, &b).unwrap(),
            KeyCheck::Changed { saved: fingerprint(&a) }
        );
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn broken_record_is_an_error_not_unknown() {
        let dir = temp("broken");
        fs::create_dir_all(&dir).unwrap();
        fs::write(dir.join("known_hosts"), "[example.com]:22 ssh-ed25519 ???\n").unwrap();
        let known = KnownHosts::open(&dir);
        let a = PublicKey::from_openssh(KEY_A).unwrap();
        assert!(known.check("example.com", 22, &a).is_err());
        fs::remove_dir_all(dir).unwrap();
    }

    fn host(name: &str, group: &str) -> Host {
        Host {
            id: 0,
            name: name.into(),
            addr: "example.com".into(),
            port: 22,
            user: "ops".into(),
            group: group.into(),
            auth: Auth::Key("/tmp/key".into()),
            remember: true,
            last: None,
        }
    }

    #[test]
    fn hosts_survive_reopening() {
        let dir = temp("hosts");
        let mut store = HostStore::open(&dir).unwrap();
        let a = store.put(host("甲", DEFAULT_GROUP)).unwrap();
        let b = store.put(host("乙", "生产")).unwrap();
        assert_ne!(a.id, b.id);
        store.put(Host { name: "甲改".into(), ..a.clone() }).unwrap();
        store.touch(b.id, 100).unwrap();
        store.touch(a.id, 200).unwrap();

        let mut store = HostStore::open(&dir).unwrap();
        assert_eq!(store.get(a.id).unwrap().name, "甲改");
        let recent: Vec<_> = store.recent().iter().map(|h| h.id).collect();
        assert_eq!(recent, [a.id, b.id]);

        // 删掉的编号不再用，免得新主机被当成老主机。
        store.remove(b.id).unwrap();
        let c = store.put(host("丙", DEFAULT_GROUP)).unwrap();
        assert!(c.id > b.id);

        // 批量导入一次写盘并自动创建分组。
        let added = store
            .put_many(vec![host("批一", "导入组"), host("批二", "导入组")])
            .unwrap();
        assert_eq!(added.len(), 2);
        assert!(added[1].id > added[0].id);
        let reopened = HostStore::open(&dir).unwrap();
        assert!(reopened.groups().iter().any(|(g, n)| g == "导入组" && *n == 2));
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn a_copy_sits_right_below_and_is_a_new_host() {
        let dir = temp("copy");
        let mut store = HostStore::open(&dir).unwrap();
        let a = store.put(host("甲", "生产")).unwrap();
        let b = store.put(host("乙", DEFAULT_GROUP)).unwrap();
        store.touch(a.id, 100).unwrap();
        let first = store.duplicate(a.id).unwrap().unwrap();
        let second = store.duplicate(a.id).unwrap().unwrap();
        assert!(store.duplicate(999).unwrap().is_none());

        let store = HostStore::open(&dir).unwrap();
        let names: Vec<_> = store.hosts().iter().map(|h| h.name.as_str()).collect();
        assert_eq!(names, ["甲", "甲 副本 2", "甲 副本", "乙"]);
        assert!(first.id > b.id && second.id > first.id);
        // 除了编号、名字和“上次连上”，别的都一样。
        assert_eq!(first, Host { id: first.id, name: first.name.clone(), last: None, ..a });
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn groups_rename_and_remove_keep_hosts() {
        let dir = temp("groups");
        let mut store = HostStore::open(&dir).unwrap();
        let a = store.put(host("甲", "生产")).unwrap();
        assert!(store.add_group("空的").unwrap());
        assert!(!store.add_group("生产").unwrap());
        assert!(!store.rename_group("空的", "生产").unwrap());
        assert!(!store.rename_group(DEFAULT_GROUP, "别的").unwrap());

        assert!(store.rename_group("生产", "线上").unwrap());
        assert_eq!(store.get(a.id).unwrap().group, "线上");
        store.remove_group("线上").unwrap();
        assert_eq!(store.get(a.id).unwrap().group, DEFAULT_GROUP);
        let groups = HostStore::open(&dir).unwrap().groups();
        assert_eq!(groups, [(DEFAULT_GROUP.to_string(), 1), ("空的".to_string(), 0)]);
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn failed_save_changes_nothing() {
        let dir = temp("readonly");
        fs::write(&dir, "这里是个文件，建不了文件夹").unwrap();
        let mut store = HostStore::empty(&dir);
        assert!(store.put(host("甲", DEFAULT_GROUP)).is_err());
        assert!(store.hosts().is_empty());
        fs::remove_file(dir).unwrap();
    }

    #[test]
    fn shortcuts_are_kept_and_never_run_themselves() {
        let dir = temp("shortcuts");
        let mut store = ShortcutStore::open(&dir);
        assert_eq!(store.list().len(), 4);
        store.remove(2).unwrap();
        store.put(Shortcut { id: 0, name: "看日志".into(), command: "tail -f a.log".into() }).unwrap();
        store.put(Shortcut { id: 1, name: String::new(), command: "df -h /".into() }).unwrap();

        let mut store = ShortcutStore::open(&dir);
        let labels: Vec<_> = store.list().iter().map(|one| (one.id, one.label())).collect();
        assert_eq!(labels, [(1, "df -h /"), (2, "uptime"), (3, "ls -lah"), (4, "看日志")]);
        // 全删光也算数，下次打开不会又冒出来。
        (1..=4).for_each(|id| store.remove(id).unwrap());
        assert!(ShortcutStore::open(&dir).list().is_empty());

        // 手改过，编号重了、是 0、没写：一条不少，也不会点这条填出那条。
        let edited = r#"{"next_id": 1, "list": [{"id": 1, "command": "a"}, {"id": 1, "command": "b"},
            {"id": 0, "command": "c"}, {"command": "d"}]}"#;
        fs::write(dir.join("shortcuts.json"), edited).unwrap();
        let mut store = ShortcutStore::open(&dir);
        store.put(Shortcut { command: "e".into(), ..Default::default() }).unwrap();
        store.remove(2).unwrap();
        let all: Vec<_> = store.list().iter().map(|one| &store.get(one.id).unwrap().command[..]).collect();
        assert_eq!(all, ["a", "c", "d", "e"]);

        // 文件坏了：先用自带的，但不能把它盖掉。
        fs::write(dir.join("shortcuts.json"), "{oops").unwrap();
        let mut store = ShortcutStore::open(&dir);
        assert_eq!(store.list().len(), 4);
        assert!(store.remove(1).is_err() && store.list().len() == 4);
        assert_eq!(fs::read(dir.join("shortcuts.json")).unwrap(), b"{oops");
        fs::remove_dir_all(&dir).unwrap();

        let sly = Shortcut { command: "ls\nrm x\r".into(), ..Default::default() };
        assert_eq!(sly.line(), "ls rm x ");
    }

    #[test]
    fn settings_keep_themes_and_handle_old_or_edited_files() {
        let dir = temp("settings");
        fs::create_dir_all(&dir).unwrap();
        // 旧版文件只有 font_size，主题应回落到默认值。
        fs::write(dir.join("settings.json"), r#"{"font_size": 16}"#).unwrap();
        let old = Settings::open(&dir);
        assert_eq!(old.font_size, Some(16));
        assert!(!old.follow_system);
        assert_eq!(old.theme, ThemeId::Cloud);
        assert_eq!(old.light_theme, ThemeId::Cloud);
        assert_eq!(old.dark_theme, ThemeId::Deepsea);
        assert_eq!(old.resolved_theme(false), ThemeId::Cloud);
        assert_eq!(old.resolved_theme(true), ThemeId::Cloud);

        // 跟随系统并挑一套浅色、一套深色。
        let custom = Settings {
            font_size: Some(15),
            follow_system: true,
            theme: ThemeId::Sand,
            light_theme: ThemeId::Sand,
            dark_theme: ThemeId::Mint,
        };
        custom.save(&dir).unwrap();
        let loaded = Settings::open(&dir);
        assert_eq!(loaded, custom);
        assert_eq!(loaded.resolved_theme(false), ThemeId::Sand);
        assert_eq!(loaded.resolved_theme(true), ThemeId::Mint);

        // 手改错乱的浅/深色槽、不认识的主题名、越界字号都会被兜底纠正，不会连累其他字段。
        fs::write(
            dir.join("settings.json"),
            r#"{"font_size": 200, "follow_system": true, "theme": "typo", "light_theme": "mint", "dark_theme": "sand"}"#,
        )
        .unwrap();
        let fixed = Settings::open(&dir);
        assert_eq!(fixed.font_size, Some(28));
        assert_eq!(fixed.theme, ThemeId::Cloud);
        assert_eq!(fixed.light_theme, ThemeId::Cloud);
        assert_eq!(fixed.dark_theme, ThemeId::Deepsea);
        fs::remove_dir_all(&dir).unwrap();
    }
}
