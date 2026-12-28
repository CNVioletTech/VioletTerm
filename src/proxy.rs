//! 代理隧道：SOCKS5（RFC 1928 / 1929）和 HTTP CONNECT。
//! 返回已经打通到目标服务器的 TcpStream，直接交给 russh 握手；
//! 握手时严格不预读多余字节，确保不会吞掉后面的 SSH-2.0 横幅。

use crate::{
    i18n::{self, Lang},
    store::{ProxyKind, normalize_addr},
};
use std::{fmt, net::IpAddr};
use tokio::{
    io::{AsyncReadExt as _, AsyncWriteExt as _},
    net::TcpStream,
};

/// HTTP 代理响应头上限（防恶意代理无限发垃圾）。
const MAX_HTTP_HEADER: usize = 16 * 1024;

/// 连代理所需的完整信息。里面可能带密码，故意不实现 Debug。
#[derive(Clone)]
pub struct ProxyTarget {
    pub kind: ProxyKind,
    pub addr: String,
    pub port: u16,
    /// 有用户名时才做代理认证。
    pub auth: Option<(String, String)>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ProxyError {
    /// 连不上代理服务器本身。
    Connect(String),
    /// 代理需要认证，或者代理用户名、密码不对。
    Auth,
    /// 代理连上了，但代理拒绝或连不上目标服务器。
    Refused(String),
    /// 代理回的内容看不懂（比如协议类型选错）。
    Protocol(String),
}

impl fmt::Display for ProxyError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match (self, i18n::live()) {
            (Self::Connect(why), Lang::ZhCn) => write!(f, "连不上代理服务器：{why}"),
            (Self::Connect(why), Lang::En) => write!(f, "Cannot connect to proxy server: {why}"),
            (Self::Auth, Lang::ZhCn) => write!(f, "代理认证失败，请检查代理用户名和密码"),
            (Self::Auth, Lang::En) => {
                write!(f, "Proxy authentication failed. Check the proxy username and password.")
            }
            (Self::Refused(why), Lang::ZhCn) => write!(f, "代理连不上目标服务器：{why}"),
            (Self::Refused(why), Lang::En) => {
                write!(f, "Proxy could not reach target server: {why}")
            }
            (Self::Protocol(why), Lang::ZhCn) => {
                write!(f, "代理回应不对（检查代理类型是不是选错了）：{why}")
            }
            (Self::Protocol(why), Lang::En) => {
                write!(f, "Unexpected proxy response (check if the proxy type is correct): {why}")
            }
        }
    }
}

/// 截断并清理代理返回的原始错误文本，避免把超长垃圾或控制字符直接画到界面上。
fn sanitize_line(raw: &str, max_chars: usize) -> String {
    let mut out = String::new();
    for ch in raw.chars() {
        if out.chars().count() >= max_chars {
            out.push('…');
            break;
        }
        if ch.is_control() {
            out.push(' ');
        } else {
            out.push(ch);
        }
    }
    out.trim().to_string()
}

fn validate_target(raw: &str) -> Result<String, ProxyError> {
    let target = normalize_addr(raw);
    if target.is_empty() || target.chars().any(|c| c.is_whitespace() || c.is_control()) {
        return Err(ProxyError::Refused(
            i18n::tr("目标服务器地址不对", "Invalid target server address").into(),
        ));
    }
    if target.parse::<IpAddr>().is_err()
        && target.chars().any(|c| matches!(c, ':' | '/' | '[' | ']' | '\\'))
    {
        return Err(ProxyError::Refused(
            i18n::tr("目标服务器地址格式不对", "Invalid target server address format").into(),
        ));
    }
    Ok(target)
}

/// 通过代理打通到目标 `target_addr:target_port` 的 TCP 连接。
pub async fn connect(
    proxy: &ProxyTarget,
    target_addr: &str,
    target_port: u16,
) -> Result<TcpStream, ProxyError> {
    let target = validate_target(target_addr)?;
    let proxy_addr = normalize_addr(&proxy.addr);
    if proxy_addr.is_empty()
        || proxy_addr.chars().any(|c| c.is_whitespace() || c.is_control())
    {
        return Err(ProxyError::Connect(
            i18n::tr("代理地址没填对", "Invalid proxy address").into(),
        ));
    }
    let mut stream = TcpStream::connect((proxy_addr.as_str(), proxy.port))
        .await
        .map_err(|err| ProxyError::Connect(err.to_string()))?;
    let _ = stream.set_nodelay(true);

    match proxy.kind {
        ProxyKind::Socks5 => socks5_handshake(&mut stream, proxy, &target, target_port).await?,
        ProxyKind::Http => http_connect_handshake(&mut stream, proxy, &target, target_port).await?,
    }
    Ok(stream)
}

async fn socks5_handshake(
    stream: &mut TcpStream,
    proxy: &ProxyTarget,
    target_addr: &str,
    target_port: u16,
) -> Result<(), ProxyError> {
    let io_err = |err: std::io::Error| ProxyError::Connect(err.to_string());

    // 1. 协商认证方式。配了账密时把 0x02 放前面，免得双模式代理跳过认证。
    let greeting: &[u8] = if proxy.auth.is_some() {
        &[0x05, 0x02, 0x02, 0x00]
    } else {
        &[0x05, 0x01, 0x00]
    };
    stream.write_all(greeting).await.map_err(io_err)?;
    stream.flush().await.map_err(io_err)?;

    let mut reply = [0u8; 2];
    stream.read_exact(&mut reply).await.map_err(io_err)?;
    if reply[0] != 0x05 {
        return Err(ProxyError::Protocol(match i18n::live() {
            Lang::ZhCn => format!("不是 SOCKS5 协议（版本号 {}）", reply[0]),
            Lang::En => format!("Not a SOCKS5 server (version {})", reply[0]),
        }));
    }
    match reply[1] {
        0x00 => {}
        0x02 => {
            let Some((user, pass)) = &proxy.auth else {
                return Err(ProxyError::Auth);
            };
            let u = user.as_bytes();
            let p = pass.as_bytes();
            if u.len() > 255 || p.len() > 255 {
                return Err(ProxyError::Auth);
            }
            let mut auth_req = Vec::with_capacity(3 + u.len() + p.len());
            auth_req.push(0x01);
            auth_req.push(u.len() as u8);
            auth_req.extend_from_slice(u);
            auth_req.push(p.len() as u8);
            auth_req.extend_from_slice(p);
            stream.write_all(&auth_req).await.map_err(io_err)?;
            stream.flush().await.map_err(io_err)?;

            let mut auth_reply = [0u8; 2];
            stream.read_exact(&mut auth_reply).await.map_err(io_err)?;
            if auth_reply[0] != 0x01 || auth_reply[1] != 0x00 {
                return Err(ProxyError::Auth);
            }
        }
        0xff => return Err(ProxyError::Auth),
        other => {
            return Err(ProxyError::Protocol(match i18n::live() {
                Lang::ZhCn => format!("不支持的 SOCKS5 认证方式 {other}"),
                Lang::En => format!("Unsupported SOCKS5 authentication method {other}"),
            }));
        }
    }

    // 2. 发送 CONNECT 请求（域名由代理端解析，不泄露本机 DNS）。
    let mut req = Vec::with_capacity(32 + target_addr.len());
    req.extend_from_slice(&[0x05, 0x01, 0x00]);
    match target_addr.parse::<IpAddr>() {
        Ok(IpAddr::V4(v4)) => {
            req.push(0x01);
            req.extend_from_slice(&v4.octets());
        }
        Ok(IpAddr::V6(v6)) => {
            req.push(0x04);
            req.extend_from_slice(&v6.octets());
        }
        Err(_) => {
            let bytes = target_addr.as_bytes();
            if bytes.len() > 255 {
                return Err(ProxyError::Refused(
                    i18n::tr("目标域名过长", "Target domain name is too long").into(),
                ));
            }
            req.push(0x03);
            req.push(bytes.len() as u8);
            req.extend_from_slice(bytes);
        }
    }
    req.extend_from_slice(&target_port.to_be_bytes());
    stream.write_all(&req).await.map_err(io_err)?;
    stream.flush().await.map_err(io_err)?;

    // 3. 读完完整回复（包含 BND.ADDR + BND.PORT），正好停在目标数据流起点。
    let mut head = [0u8; 4];
    stream.read_exact(&mut head).await.map_err(io_err)?;
    if head[0] != 0x05 {
        return Err(ProxyError::Protocol(match i18n::live() {
            Lang::ZhCn => format!("SOCKS5 回复版本不对（{}）", head[0]),
            Lang::En => format!("Invalid SOCKS5 reply version ({})", head[0]),
        }));
    }
    if head[1] != 0x00 {
        return Err(ProxyError::Refused(socks5_reason(head[1]).into()));
    }
    match head[3] {
        0x01 => {
            let mut skip = [0u8; 4 + 2];
            stream.read_exact(&mut skip).await.map_err(io_err)?;
        }
        0x04 => {
            let mut skip = [0u8; 16 + 2];
            stream.read_exact(&mut skip).await.map_err(io_err)?;
        }
        0x03 => {
            let mut len = [0u8; 1];
            stream.read_exact(&mut len).await.map_err(io_err)?;
            let mut skip = vec![0u8; len[0] as usize + 2];
            stream.read_exact(&mut skip).await.map_err(io_err)?;
        }
        other => {
            return Err(ProxyError::Protocol(match i18n::live() {
                Lang::ZhCn => format!("不认识的 SOCKS5 地址类型 {other}"),
                Lang::En => format!("Unknown SOCKS5 address type {other}"),
            }));
        }
    }
    Ok(())
}

fn socks5_reason(code: u8) -> &'static str {
    match code {
        0x01 => i18n::tr("代理内部错误", "General SOCKS server failure"),
        0x02 => i18n::tr("代理规则不允许连接该地址", "Connection not allowed by proxy ruleset"),
        0x03 => i18n::tr("代理这边网络不可达", "Network unreachable from proxy"),
        0x04 => i18n::tr("代理找不到目标主机", "Target host unreachable from proxy"),
        0x05 => i18n::tr("目标服务器拒绝连接", "Connection refused by target server"),
        0x06 => i18n::tr("连接超时", "Connection timed out"),
        0x07 => i18n::tr("代理不支持 TCP 转发", "TCP forwarding not supported by proxy"),
        0x08 => i18n::tr("代理不支持这种地址格式", "Address type not supported by proxy"),
        _ => i18n::tr("代理拒绝了这次连接", "Connection refused by proxy"),
    }
}

async fn http_connect_handshake(
    stream: &mut TcpStream,
    proxy: &ProxyTarget,
    target_addr: &str,
    target_port: u16,
) -> Result<(), ProxyError> {
    let io_err = |err: std::io::Error| ProxyError::Connect(err.to_string());
    let authority = if target_addr.parse::<std::net::Ipv6Addr>().is_ok() {
        format!("[{target_addr}]:{target_port}")
    } else {
        format!("{target_addr}:{target_port}")
    };

    let mut req = format!("CONNECT {authority} HTTP/1.1\r\nHost: {authority}\r\n");
    if let Some((user, pass)) = &proxy.auth {
        if user.contains(':') || user.chars().any(char::is_control) || pass.chars().any(char::is_control) {
            return Err(ProxyError::Auth);
        }
        let token = encode_base64(format!("{user}:{pass}").as_bytes());
        req.push_str(&format!("Proxy-Authorization: Basic {token}\r\n"));
    }
    req.push_str("\r\n");
    stream.write_all(req.as_bytes()).await.map_err(io_err)?;
    stream.flush().await.map_err(io_err)?;

    // 逐字节读到 \r\n\r\n 为止，绝不预读，避免把服务器马上发过来的 SSH-2.0 吞掉。
    let mut header = Vec::with_capacity(256);
    let mut byte = [0u8; 1];
    loop {
        stream.read_exact(&mut byte).await.map_err(io_err)?;
        header.push(byte[0]);
        if header.ends_with(b"\r\n\r\n") {
            break;
        }
        if header.len() >= MAX_HTTP_HEADER {
            return Err(ProxyError::Protocol(
                i18n::tr("HTTP 代理响应头太长", "HTTP proxy response headers too large").into(),
            ));
        }
    }

    let text = String::from_utf8_lossy(&header);
    let first_line = text.split("\r\n").next().unwrap_or("");
    let safe_line = sanitize_line(first_line, 120);
    let mut parts = first_line.split(' ').filter(|s| !s.is_empty());
    let proto = parts.next().unwrap_or("");
    let code_str = parts.next().unwrap_or("");
    if !proto.starts_with("HTTP/1.") {
        return Err(ProxyError::Protocol(match i18n::live() {
            Lang::ZhCn => format!("不是 HTTP 代理回复：{safe_line}"),
            Lang::En => format!("Not an HTTP proxy response: {safe_line}"),
        }));
    }
    let code = (code_str.len() == 3 && code_str.bytes().all(|b| b.is_ascii_digit()))
        .then(|| code_str.parse::<u16>().ok())
        .flatten();
    match code {
        Some(200..=299) => Ok(()),
        Some(407) => Err(ProxyError::Auth),
        Some(status) => {
            let reason = sanitize_line(&parts.collect::<Vec<_>>().join(" "), 80);
            let detail = if reason.is_empty() {
                format!("HTTP {status}")
            } else {
                format!("HTTP {status} {reason}")
            };
            Err(ProxyError::Refused(detail))
        }
        None => Err(ProxyError::Protocol(match i18n::live() {
            Lang::ZhCn => format!("读不懂代理状态行：{safe_line}"),
            Lang::En => format!("Invalid proxy status line: {safe_line}"),
        })),
    }
}

fn encode_base64(input: &[u8]) -> String {
    const TABLE: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(input.len().div_ceil(3) * 4);
    for chunk in input.chunks(3) {
        let b0 = chunk[0] as u32;
        let b1 = chunk.get(1).copied().unwrap_or(0) as u32;
        let b2 = chunk.get(2).copied().unwrap_or(0) as u32;
        let n = (b0 << 16) | (b1 << 8) | b2;
        out.push(TABLE[((n >> 18) & 63) as usize] as char);
        out.push(TABLE[((n >> 12) & 63) as usize] as char);
        out.push(if chunk.len() > 1 { TABLE[((n >> 6) & 63) as usize] as char } else { '=' });
        out.push(if chunk.len() > 2 { TABLE[(n & 63) as usize] as char } else { '=' });
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::net::TcpListener;

    #[test]
    fn base64_matches_rfc4648() {
        assert_eq!(encode_base64(b""), "");
        assert_eq!(encode_base64(b"f"), "Zg==");
        assert_eq!(encode_base64(b"fo"), "Zm8=");
        assert_eq!(encode_base64(b"foo"), "Zm9v");
        assert_eq!(encode_base64(b"ops:secret123"), "b3BzOnNlY3JldDEyMw==");
    }

    #[tokio::test]
    async fn socks5_auth_and_domain_tunnel_preserve_ssh_banner() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let server = tokio::spawn(async move {
            let (mut s, _) = listener.accept().await.unwrap();
            let mut g = [0u8; 4];
            s.read_exact(&mut g).await.unwrap();
            assert_eq!(&g, &[0x05, 0x02, 0x02, 0x00]);
            // 要求用户名密码认证
            s.write_all(&[0x05, 0x02]).await.unwrap();
            let mut ah = [0u8; 2];
            s.read_exact(&mut ah).await.unwrap();
            let mut u = vec![0u8; ah[1] as usize];
            s.read_exact(&mut u).await.unwrap();
            let mut pl = [0u8; 1];
            s.read_exact(&mut pl).await.unwrap();
            let mut p = vec![0u8; pl[0] as usize];
            s.read_exact(&mut p).await.unwrap();
            assert_eq!(u, b"alice");
            assert_eq!(p, b"s3cr3t");
            s.write_all(&[0x01, 0x00]).await.unwrap();

            // 读取 CONNECT 域名请求
            let mut req = [0u8; 4];
            s.read_exact(&mut req).await.unwrap();
            assert_eq!(&req, &[0x05, 0x01, 0x00, 0x03]);
            let mut dl = [0u8; 1];
            s.read_exact(&mut dl).await.unwrap();
            let mut dom = vec![0u8; dl[0] as usize];
            s.read_exact(&mut dom).await.unwrap();
            assert_eq!(dom, b"db.internal");
            let mut tp = [0u8; 2];
            s.read_exact(&mut tp).await.unwrap();
            assert_eq!(u16::from_be_bytes(tp), 2222);

            // 回复成功并立刻紧跟着发 SSH 横幅，验证不会吞字节。
            s.write_all(&[0x05, 0x00, 0x00, 0x01, 127, 0, 0, 1, 0x00, 0x16]).await.unwrap();
            s.write_all(b"SSH-2.0-Test\r\n").await.unwrap();
        });

        let target = ProxyTarget {
            kind: ProxyKind::Socks5,
            addr: "127.0.0.1".into(),
            port,
            auth: Some(("alice".into(), "s3cr3t".into())),
        };
        let mut stream = connect(&target, "db.internal", 2222).await.unwrap();
        let mut banner = [0u8; 14];
        stream.read_exact(&mut banner).await.unwrap();
        assert_eq!(&banner, b"SSH-2.0-Test\r\n");
        server.await.unwrap();
    }

    #[tokio::test]
    async fn socks5_reports_auth_failure_and_refusal() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let server = tokio::spawn(async move {
            let (mut s, _) = listener.accept().await.unwrap();
            let mut g = [0u8; 3];
            s.read_exact(&mut g).await.unwrap();
            s.write_all(&[0x05, 0xff]).await.unwrap();
        });
        let target = ProxyTarget { kind: ProxyKind::Socks5, addr: "127.0.0.1".into(), port, auth: None };
        assert_eq!(connect(&target, "127.0.0.1", 22).await.unwrap_err(), ProxyError::Auth);
        server.await.unwrap();
    }

    #[tokio::test]
    async fn http_connect_auth_ipv6_and_exact_banner_boundary() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let server = tokio::spawn(async move {
            let (mut s, _) = listener.accept().await.unwrap();
            let mut req = Vec::new();
            let mut b = [0u8; 1];
            while !req.ends_with(b"\r\n\r\n") {
                s.read_exact(&mut b).await.unwrap();
                req.push(b[0]);
            }
            let text = String::from_utf8(req).unwrap();
            assert!(text.starts_with("CONNECT [::1]:22 HTTP/1.1\r\n"));
            assert!(text.contains("Proxy-Authorization: Basic b3BzOnNlY3JldDEyMw==\r\n"));
            // 响应头和 SSH 横幅合在同一个包里发出去，检验逐字节读不会吞横幅。
            s.write_all(b"HTTP/1.1 200 Connection Established\r\nX-Test: 1\r\n\r\nSSH-2.0-HttpProxy\r\n")
                .await
                .unwrap();
        });

        let target = ProxyTarget {
            kind: ProxyKind::Http,
            addr: "127.0.0.1".into(),
            port,
            auth: Some(("ops".into(), "secret123".into())),
        };
        let mut stream = connect(&target, "::1", 22).await.unwrap();
        let mut banner = [0u8; 19];
        stream.read_exact(&mut banner).await.unwrap();
        assert_eq!(&banner, b"SSH-2.0-HttpProxy\r\n");
        server.await.unwrap();
    }

    #[tokio::test]
    async fn http_connect_407_and_crlf_rejected() {
        let target = ProxyTarget { kind: ProxyKind::Http, addr: "127.0.0.1".into(), port: 1, auth: None };
        assert!(matches!(
            connect(&target, "evil.com\r\nInjected: 1", 22).await,
            Err(ProxyError::Refused(_))
        ));

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let server = tokio::spawn(async move {
            let (mut s, _) = listener.accept().await.unwrap();
            let mut buf = [0u8; 256];
            let _ = s.read(&mut buf).await;
            s.write_all(b"HTTP/1.1 407 Proxy Authentication Required\r\n\r\n").await.unwrap();
        });
        let target = ProxyTarget { kind: ProxyKind::Http, addr: "127.0.0.1".into(), port, auth: None };
        assert_eq!(connect(&target, "example.com", 22).await.unwrap_err(), ProxyError::Auth);
        server.await.unwrap();
    }

    #[tokio::test]
    async fn validates_targets_and_malformed_http_status_lines() {
        let dummy = ProxyTarget { kind: ProxyKind::Http, addr: "127.0.0.1".into(), port: 1, auth: None };
        for bad in ["", "[]", "host:80", "a/b", "bad\nhost"] {
            assert!(
                matches!(connect(&dummy, bad, 22).await, Err(ProxyError::Refused(_))),
                "should reject {bad:?}"
            );
        }

        // 状态码不是严格 3 位数字（如 +200）必须拒掉，且超长/带控制字符的状态行会被清洗截断。
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let server = tokio::spawn(async move {
            let (mut s, _) = listener.accept().await.unwrap();
            let mut buf = [0u8; 256];
            let _ = s.read(&mut buf).await;
            let junk = "X".repeat(300);
            let resp = format!("HTTP/1.1 +200 \x07{junk}\r\n\r\n");
            s.write_all(resp.as_bytes()).await.unwrap();
        });
        let target = ProxyTarget { kind: ProxyKind::Http, addr: "127.0.0.1".into(), port, auth: None };
        let err = connect(&target, "example.com", 22).await.unwrap_err();
        match err {
            ProxyError::Protocol(msg) => {
                assert!(!msg.contains('\x07'));
                assert!(msg.chars().count() < 160);
            }
            other => panic!("unexpected error: {other:?}"),
        }
        server.await.unwrap();
    }
}
