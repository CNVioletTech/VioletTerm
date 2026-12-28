//! 本机 SSH Agent 连接与状态检测（零新增第三方包，复用 `russh::keys::agent::client`）。
//! - Mac / Unix：连接 `SSH_AUTH_SOCK` 对应的 Unix Domain Socket；
//! - Windows：优先连接 `\\.\pipe\openssh-ssh-agent` 命名管道，未命中时尝试 Pageant；
//! 兼容系统 `ssh-agent`、1Password SSH Agent 与硬件安全密钥。

use crate::i18n;
#[cfg(any(unix, test, feature = "selftest"))]
use crate::i18n::Lang;
use russh::keys::agent::client::{AgentClient, AgentStream};
use std::time::Duration;

pub type DynAgentStream = Box<dyn AgentStream + Send + Unpin>;
pub type DynAgentClient = AgentClient<DynAgentStream>;

const CONNECT_TIMEOUT: Duration = Duration::from_secs(3);
#[cfg(windows)]
const WINDOWS_AGENT_PIPE: &str = r"\\.\pipe\openssh-ssh-agent";

#[cfg(any(test, feature = "selftest"))]
static TEST_AGENT_PATH: std::sync::Mutex<Option<String>> = std::sync::Mutex::new(None);

#[cfg(feature = "selftest")]
pub fn set_test_agent_path(path: Option<String>) {
    *TEST_AGENT_PATH.lock().unwrap_or_else(|e| e.into_inner()) = path;
}

#[cfg(any(test, feature = "selftest"))]
fn test_agent_path() -> Option<String> {
    TEST_AGENT_PATH.lock().unwrap_or_else(|e| e.into_inner()).clone()
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum AgentStatus {
    Ready(String),
    Unavailable(String),
}

/// 快速非阻塞检测本机 SSH Agent 是否就绪（用于新建/编辑连接弹窗状态条）。
pub fn detect_status() -> AgentStatus {
    #[cfg(any(test, feature = "selftest"))]
    if let Some(path) = test_agent_path() {
        return AgentStatus::Ready(match i18n::live() {
            Lang::ZhCn => format!("已就绪：已连接测试 SSH Agent（{path}）"),
            Lang::En => format!("Ready: test SSH Agent configured ({path})"),
        });
    }

    #[cfg(unix)]
    {
        match std::env::var_os("SSH_AUTH_SOCK") {
            Some(val) if !val.is_empty() => {
                let path = std::path::Path::new(&val);
                if std::fs::metadata(path).is_ok() {
                    AgentStatus::Ready(
                        i18n::tr(
                            "已就绪：检测到本机 SSH_AUTH_SOCK（兼容 ssh-agent / 1Password / 硬件密钥）",
                            "Ready: SSH_AUTH_SOCK detected (ssh-agent / 1Password / hardware keys)",
                        )
                        .into(),
                    )
                } else {
                    AgentStatus::Unavailable(
                        i18n::tr(
                            "SSH_AUTH_SOCK 指向的套接字不存在，请确认 ssh-agent 或 1Password 正在运行",
                            "SSH_AUTH_SOCK socket does not exist — check that ssh-agent or 1Password is running",
                        )
                        .into(),
                    )
                }
            }
            _ => AgentStatus::Unavailable(
                i18n::tr(
                    "未检测到 SSH_AUTH_SOCK，请先启动 ssh-agent 或启用 1Password SSH Agent",
                    "SSH_AUTH_SOCK is not set — start ssh-agent or enable 1Password SSH Agent",
                )
                .into(),
            ),
        }
    }

    #[cfg(windows)]
    {
        if std::fs::metadata(WINDOWS_AGENT_PIPE).is_ok() {
            AgentStatus::Ready(
                i18n::tr(
                    "已就绪：检测到 Windows OpenSSH Agent 命名管道",
                    "Ready: Windows OpenSSH Agent named pipe detected",
                )
                .into(),
            )
        } else {
            AgentStatus::Unavailable(
                i18n::tr(
                    "未检测到 openssh-ssh-agent 管道（连接时也会尝试 Pageant）",
                    "OpenSSH Agent pipe not found (Pageant will also be tried on connect)",
                )
                .into(),
            )
        }
    }
}

/// 连接本机 SSH Agent 并返回类型擦除后的原始流（供 `ForwardAgent` 通道双向中继）。
pub async fn connect_stream() -> Result<DynAgentStream, String> {
    let client = connect_client().await?;
    Ok(client.into_inner())
}

/// 连接本机 SSH Agent 客户端（用于 `authenticate_publickey_with`）。
pub async fn connect_client() -> Result<DynAgentClient, String> {
    #[cfg(unix)]
    {
        #[cfg(any(test, feature = "selftest"))]
        let sock_path = test_agent_path().or_else(|| {
            std::env::var("SSH_AUTH_SOCK")
                .ok()
                .filter(|s| !s.trim().is_empty())
        });
        #[cfg(not(any(test, feature = "selftest")))]
        let sock_path = std::env::var("SSH_AUTH_SOCK")
            .ok()
            .filter(|s| !s.trim().is_empty());

        let Some(path) = sock_path else {
            return Err(i18n::tr(
                "未设置 SSH_AUTH_SOCK，找不到本机 SSH Agent",
                "SSH_AUTH_SOCK is not set; local SSH Agent not found",
            )
            .into());
        };
        let res = tokio::time::timeout(CONNECT_TIMEOUT, AgentClient::connect_uds(&path))
            .await
            .map_err(|_| {
                i18n::tr("连接本机 SSH Agent 超时", "Timed out connecting to local SSH Agent")
                    .to_string()
            })?;
        let client = res.map_err(|err| match i18n::live() {
            Lang::ZhCn => format!("连不上本机 SSH Agent：{err}"),
            Lang::En => format!("Failed to connect to local SSH Agent: {err}"),
        })?;
        Ok(client.dynamic())
    }

    #[cfg(windows)]
    {
        #[cfg(any(test, feature = "selftest"))]
        if let Some(path) = test_agent_path() {
            let res = tokio::time::timeout(CONNECT_TIMEOUT, AgentClient::connect_named_pipe(&path))
                .await
                .map_err(|_| {
                    i18n::tr("连接测试 SSH Agent 超时", "Timed out connecting to test SSH Agent")
                        .to_string()
                })?;
            let client = res.map_err(|err| match i18n::live() {
                Lang::ZhCn => format!("连不上测试 SSH Agent：{err}"),
                Lang::En => format!("Failed to connect to test SSH Agent: {err}"),
            })?;
            return Ok(client.dynamic());
        }

        if let Ok(Ok(client)) =
            tokio::time::timeout(CONNECT_TIMEOUT, AgentClient::connect_named_pipe(WINDOWS_AGENT_PIPE))
                .await
        {
            return Ok(client.dynamic());
        }
        if let Ok(Ok(client)) =
            tokio::time::timeout(CONNECT_TIMEOUT, AgentClient::connect_pageant()).await
        {
            return Ok(client.dynamic());
        }
        Err(i18n::tr(
            "找不到可用的 SSH Agent（请启动 OpenSSH Authentication Agent 服务或 Pageant）",
            "No usable SSH Agent found (start OpenSSH Authentication Agent or Pageant)",
        )
        .into())
    }
}
