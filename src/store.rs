//! 本机保存的东西：主机列表和服务器指纹。这一版不保存任何密码。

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
        .join("ssh-tool-proto")
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Host {
    pub name: String,
    pub addr: String,
    pub port: u16,
    pub user: String,
    pub group: String,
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

pub struct HostStore {
    path: PathBuf,
    pub hosts: Vec<Host>,
}

impl HostStore {
    pub fn open(dir: &Path) -> Result<Self> {
        let path = dir.join("hosts.json");
        let hosts = match fs::read(&path) {
            Ok(bytes) => serde_json::from_slice(&bytes)
                .with_context(|| format!("主机列表读不懂：{}", path.display()))?,
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => Vec::new(),
            Err(err) => return Err(err.into()),
        };
        Ok(Self { path, hosts })
    }

    pub fn empty(dir: &Path) -> Self {
        Self {
            path: dir.join("hosts.json"),
            hosts: Vec::new(),
        }
    }

    pub fn add(&mut self, host: Host) -> Result<()> {
        self.hosts.push(host);
        let saved = write_atomic(&self.path, &serde_json::to_vec_pretty(&self.hosts)?);
        if saved.is_err() {
            self.hosts.pop();
        }
        saved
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

    #[test]
    fn hosts_round_trip() {
        let dir = temp("hosts");
        let host = Host {
            name: "测试机".into(),
            addr: "example.com".into(),
            port: 22,
            user: "ops".into(),
            group: "默认分组".into(),
        };
        HostStore::open(&dir).unwrap().add(host.clone()).unwrap();
        assert_eq!(HostStore::open(&dir).unwrap().hosts, vec![host]);
        fs::remove_dir_all(dir).unwrap();
    }
}
