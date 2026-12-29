//! 纯 Rust `trzsz`（`trz`/`tsz`，兼容 `tmux` 与跳板机）协议引擎：
//! - 复用 `Cargo.lock` 已有的 `flate2 = "=1.1.11"`（zlib）与 `base64 = "=0.22.1"`；
//! - 自写流式 RFC 1321 MD5（零堆分配），校验整文件完整性；
//! - `zb_decode` 强制 `take(max_out + 1)` 拦截 zlib 压缩炸弹；
//! - 目录传输逐段严格执行 `safe_component` 防 `../` 目录穿越与软链逃逸。

use crate::{
    i18n::{self, Lang},
    term_transfer::{
        self, PartGuard, TransferPhase, TransferState, WireChannel, allocate_non_overwriting_dir,
        commit_part_non_overwriting, create_download_part_file, format_bytes, safe_component,
        safe_single_filename,
    },
};
use base64::{Engine as _, engine::general_purpose::STANDARD as B64};
use flate2::{Compression, read::ZlibDecoder, write::ZlibEncoder};
use serde::{Deserialize, Serialize};
use std::{
    collections::HashMap,
    fs::{self, File},
    io::{Read as _, Write as _},
    path::Path,
    time::Duration,
};

const MAX_ITEMS: usize = 10_000;
const MAX_LINE_BYTES: usize = 24 * 1024 * 1024;
const MAX_CHUNK_SIZE: usize = 512 * 1024;
const MAX_FILE_SIZE: u64 = 64 * 1024 * 1024 * 1024;
const DEFAULT_TIMEOUT_SECS: u64 = 25;

#[derive(Clone, Debug, Deserialize, Default)]
struct TrzszCfg {
    #[serde(default)]
    directory: bool,
    #[serde(default = "default_bufsize")]
    bufsize: usize,
    #[serde(default = "default_timeout")]
    timeout: u64,
    #[serde(default)]
    binary: bool,
}

fn default_bufsize() -> usize {
    MAX_CHUNK_SIZE
}

fn default_timeout() -> u64 {
    DEFAULT_TIMEOUT_SECS
}

#[derive(Clone, Debug, Serialize, Deserialize)]
struct DirEntryHeader {
    path_id: u32,
    path_name: Vec<String>,
    is_dir: bool,
}

/// 流式 RFC 1321 MD5 摘要器（固定 64 字节缓冲，零堆分配）。
pub struct Md5Hasher {
    state: [u32; 4],
    buf: [u8; 64],
    buf_len: usize,
    total_len: u64,
}

impl Default for Md5Hasher {
    fn default() -> Self {
        Self::new()
    }
}

impl Md5Hasher {
    pub fn new() -> Self {
        Self {
            state: [0x6745_2301, 0xefcd_ab89, 0x98ba_dcfe, 0x1032_5476],
            buf: [0u8; 64],
            buf_len: 0,
            total_len: 0,
        }
    }

    pub fn update(&mut self, mut input: &[u8]) {
        self.total_len = self.total_len.wrapping_add(input.len() as u64);
        if self.buf_len > 0 {
            let take = (64 - self.buf_len).min(input.len());
            self.buf[self.buf_len..self.buf_len + take].copy_from_slice(&input[..take]);
            self.buf_len += take;
            input = &input[take..];
            if self.buf_len == 64 {
                let block = self.buf;
                self.compress(&block);
                self.buf_len = 0;
            }
        }
        while input.len() >= 64 {
            let block: [u8; 64] = input[..64].try_into().unwrap();
            self.compress(&block);
            input = &input[64..];
        }
        if !input.is_empty() {
            self.buf[..input.len()].copy_from_slice(input);
            self.buf_len = input.len();
        }
    }

    pub fn finalize(mut self) -> [u8; 16] {
        let bit_len = self.total_len.wrapping_mul(8);
        self.buf[self.buf_len] = 0x80;
        self.buf_len += 1;
        if self.buf_len > 56 {
            for b in &mut self.buf[self.buf_len..] {
                *b = 0;
            }
            let block = self.buf;
            self.compress(&block);
            self.buf_len = 0;
        }
        for b in &mut self.buf[self.buf_len..56] {
            *b = 0;
        }
        self.buf[56..64].copy_from_slice(&bit_len.to_le_bytes());
        let block = self.buf;
        self.compress(&block);

        let mut out = [0u8; 16];
        for (i, w) in self.state.iter().enumerate() {
            out[i * 4..i * 4 + 4].copy_from_slice(&w.to_le_bytes());
        }
        out
    }

    fn compress(&mut self, chunk: &[u8; 64]) {
        const S: [u32; 64] = [
            7, 12, 17, 22, 7, 12, 17, 22, 7, 12, 17, 22, 7, 12, 17, 22,
            5, 9, 14, 20, 5, 9, 14, 20, 5, 9, 14, 20, 5, 9, 14, 20,
            4, 11, 16, 23, 4, 11, 16, 23, 4, 11, 16, 23, 4, 11, 16, 23,
            6, 10, 15, 21, 6, 10, 15, 21, 6, 10, 15, 21, 6, 10, 15, 21,
        ];
        const K: [u32; 64] = [
            0xd76aa478, 0xe8c7b756, 0x242070db, 0xc1bdceee, 0xf57c0faf, 0x4787c62a, 0xa8304613, 0xfd469501,
            0x698098d8, 0x8b44f7af, 0xffff5bb1, 0x895cd7be, 0x6b901122, 0xfd987193, 0xa679438e, 0x49b40821,
            0xf61e2562, 0xc040b340, 0x265e5a51, 0xe9b6c7aa, 0xd62f105d, 0x02441453, 0xd8a1e681, 0xe7d3fbc8,
            0x21e1cde6, 0xc33707d6, 0xf4d50d87, 0x455a14ed, 0xa9e3e905, 0xfcefa3f8, 0x676f02d9, 0x8d2a4c8a,
            0xfffa3942, 0x8771f681, 0x6d9d6122, 0xfde5380c, 0xa4beea44, 0x4bdecfa9, 0xf6bb4b60, 0xbebfbc70,
            0x289b7ec6, 0xeaa127fa, 0xd4ef3085, 0x04881d05, 0xd9d4d039, 0xe6db99e5, 0x1fa27cf8, 0xc4ac5665,
            0xf4292244, 0x432aff97, 0xab9423a7, 0xfc93a039, 0x655b59c3, 0x8f0ccc92, 0xffeff47d, 0x85845dd1,
            0x6fa87e4f, 0xfe2ce6e0, 0xa3014314, 0x4e0811a1, 0xf7537e82, 0xbd3af235, 0x2ad7d2bb, 0xeb86d391,
        ];
        let mut m = [0u32; 16];
        for i in 0..16 {
            m[i] = u32::from_le_bytes(chunk[i * 4..i * 4 + 4].try_into().unwrap());
        }
        let [mut a, mut b, mut c, mut d] = self.state;
        for i in 0..64 {
            let (f, g) = match i {
                0..=15 => ((b & c) | ((!b) & d), i),
                16..=31 => ((d & b) | ((!d) & c), (5 * i + 1) % 16),
                32..=47 => (b ^ c ^ d, (3 * i + 5) % 16),
                _ => (c ^ (b | (!d)), (7 * i) % 16),
            };
            let sum = f.wrapping_add(a).wrapping_add(K[i]).wrapping_add(m[g]);
            a = d;
            d = c;
            c = b;
            b = b.wrapping_add(sum.rotate_left(S[i]));
        }
        self.state[0] = self.state[0].wrapping_add(a);
        self.state[1] = self.state[1].wrapping_add(b);
        self.state[2] = self.state[2].wrapping_add(c);
        self.state[3] = self.state[3].wrapping_add(d);
    }
}

pub fn zb_encode(data: &[u8]) -> Result<String, String> {
    let mut enc = ZlibEncoder::new(Vec::new(), Compression::fast());
    enc.write_all(data).map_err(|e| e.to_string())?;
    let compressed = enc.finish().map_err(|e| e.to_string())?;
    Ok(B64.encode(compressed))
}

/// 带输出字节硬上限的 Base64 + zlib 解码，拦截恶意压缩炸弹。
pub fn zb_decode(b64: &str, max_out: usize) -> Result<Vec<u8>, String> {
    let trimmed = b64.trim();
    if trimmed.len() > max_out.saturating_mul(2).saturating_add(4096) {
        return Err(i18n::tr(
            "trzsz 编码数据超过安全上限，已拦截",
            "trzsz encoded chunk exceeded safety limit",
        )
        .into());
    }
    let raw = B64
        .decode(trimmed)
        .map_err(|e| format!("bad trzsz base64: {e}"))?;
    let dec = ZlibDecoder::new(&raw[..]);
    let mut out = Vec::with_capacity(raw.len().min(max_out));
    dec.take((max_out as u64).saturating_add(1))
        .read_to_end(&mut out)
        .map_err(|e| format!("bad trzsz zlib: {e}"))?;
    if out.len() > max_out {
        return Err(i18n::tr(
            "trzsz 解压数据超过安全上限，已拦截",
            "trzsz decompressed chunk exceeded safety limit",
        )
        .into());
    }
    Ok(out)
}

fn send_tag(wire: &WireChannel, tag: &str, value: &str) -> Result<(), String> {
    wire.send_bytes(format!("{tag}:{value}\n").into_bytes())
}

fn send_act(wire: &WireChannel, confirm: bool) -> Result<(), String> {
    let body = serde_json::json!({
        "lang": "rs",
        "confirm": confirm,
        "version": "1.1.8",
        "support_dir": true,
        "binary": false,
    });
    let enc = zb_encode(body.to_string().as_bytes())?;
    send_tag(wire, "#ACT", &enc)
}

fn send_fail(wire: &WireChannel, msg: &str) {
    if let Ok(enc) = zb_encode(msg.as_bytes()) {
        let _ = send_tag(wire, "#fail", &enc);
    }
}

fn send_exit(wire: &WireChannel, msg: &str) {
    if let Ok(enc) = zb_encode(msg.as_bytes()) {
        let _ = send_tag(wire, "#EXIT", &enc);
    }
}

const KNOWN_TAGS: [&str; 11] = [
    "#ACT:", "#CFG:", "#NUM:", "#NAME:", "#SIZE:", "#DATA:", "#MD5:", "#SUCC:", "#EXIT:", "#FAIL:",
    "#fail:",
];

/// 读取一条 `trzsz` 控制/数据行，自动忽略 `tmux` 或终端重绘插在 `#TAG:` 前的杂字符。
async fn read_tag_line(
    wire: &mut WireChannel,
    state: &TransferState,
    timeout: Duration,
) -> Result<(String, String), String> {
    const MAX_SKIPPED_BYTES: usize = 1024 * 1024;
    let mut skipped_bytes = 0usize;
    loop {
        if state.is_cancelled() {
            return Err("__CANCELLED__".into());
        }
        let deadline = tokio::time::Instant::now() + timeout;
        let mut line = Vec::new();
        loop {
            if state.is_cancelled() {
                return Err("__CANCELLED__".into());
            }
            let remain = deadline.saturating_duration_since(tokio::time::Instant::now());
            if remain.is_zero() {
                return Err(i18n::tr("等待远端响应超时", "Timed out waiting for remote peer").into());
            }
            let Some(b) = wire.read_byte_timeout(remain).await? else {
                if state.is_cancelled() {
                    return Err("__CANCELLED__".into());
                }
                return Err(i18n::tr("远端提前关闭了连接", "Remote peer closed connection").into());
            };
            if b == b'\n' {
                break;
            }
            if b == b'\r' {
                continue;
            }
            if line.len() >= MAX_LINE_BYTES {
                return Err(i18n::tr("trzsz 协议行过大，已安全中止", "trzsz frame line too large").into());
            }
            line.push(b);
        }
        if line.is_empty() {
            continue;
        }
        let s = match std::str::from_utf8(&line) {
            Ok(s) => s,
            Err(_) => {
                skipped_bytes = skipped_bytes.saturating_add(line.len());
                if skipped_bytes > MAX_SKIPPED_BYTES {
                    return Err(i18n::tr("远端连续发送无效协议数据，已中止", "Too much invalid trzsz data").into());
                }
                continue;
            }
        };
        let Some((pos, tag)) = KNOWN_TAGS
            .iter()
            .filter_map(|t| s.find(t).map(|p| (p, *t)))
            .min_by_key(|(p, _)| *p)
        else {
            skipped_bytes = skipped_bytes.saturating_add(line.len());
            if skipped_bytes > MAX_SKIPPED_BYTES {
                return Err(i18n::tr("远端连续发送无效协议数据，已中止", "Too much invalid trzsz data").into());
            }
            continue;
        };
        let val = s[pos + tag.len()..].trim();
        if tag.eq_ignore_ascii_case("#fail:") {
            let reason = zb_decode(val, 4096)
                .ok()
                .and_then(|b| String::from_utf8(b).ok())
                .unwrap_or_else(|| "Remote aborted".into());
            return Err(reason);
        }
        if tag == "#EXIT:" {
            let reason = zb_decode(val, 4096)
                .ok()
                .and_then(|b| String::from_utf8(b).ok())
                .unwrap_or_default();
            return Ok(("#EXIT".into(), reason));
        }
        let key = tag.trim_end_matches(':').to_string();
        return Ok((key, val.to_string()));
    }
}

/// 取消 `trzsz` 会话（通知远端干净退回 Shell）。
pub async fn cancel_handshake(mut wire: WireChannel) -> Vec<u8> {
    let _ = send_act(&wire, false);
    wire.drain_briefly(Duration::from_millis(250)).await
}

/// 接收远端 `tsz` / `tsz -d` 下载到本地 `dest_dir`（校验 zlib 上限、MD5 与逐段防 `../` 穿越）。
pub async fn run_download(
    mut wire: WireChannel,
    dest_dir: &Path,
    state: &TransferState,
) -> Result<(TransferPhase, Vec<u8>), String> {
    send_act(&wire, true)?;
    let (cfg_tag, cfg_val) =
        read_tag_line(&mut wire, state, Duration::from_secs(DEFAULT_TIMEOUT_SECS)).await?;
    if cfg_tag == "#EXIT" {
        return Ok((TransferPhase::Cancelled, wire.drain_briefly(Duration::from_millis(200)).await));
    }
    if cfg_tag != "#CFG" {
        return Err(format!("expected #CFG, got {cfg_tag}"));
    }
    let cfg_bytes = zb_decode(&cfg_val, 16_384)?;
    let cfg: TrzszCfg = serde_json::from_slice(&cfg_bytes).map_err(|e| format!("bad #CFG: {e}"))?;
    if cfg.binary {
        send_fail(&wire, "Binary mode not supported");
        return Err("unsupported trzsz binary mode".into());
    }
    let timeout = Duration::from_secs(cfg.timeout.clamp(5, 120));

    let (num_tag, num_val) = match read_tag_line(&mut wire, state, timeout).await {
        Ok(pair) => pair,
        Err(e) if e == "__CANCELLED__" => {
            send_fail(&wire, "Cancelled");
            return Ok((TransferPhase::Cancelled, wire.drain_briefly(Duration::from_millis(200)).await));
        }
        Err(e) => return Err(e),
    };
    if num_tag == "#EXIT" {
        return Ok((TransferPhase::Cancelled, wire.drain_briefly(Duration::from_millis(200)).await));
    }
    if num_tag != "#NUM" {
        return Err(format!("expected #NUM, got {num_tag}"));
    }
    let total = num_val
        .parse::<usize>()
        .map_err(|_| "bad #NUM")?;
    if total == 0 || total > MAX_ITEMS {
        send_fail(&wire, "Invalid item count");
        return Err(i18n::tr("trzsz 文件数量异常", "Invalid trzsz item count").into());
    }
    send_tag(&wire, "#SUCC", &total.to_string())?;
    state.set_running(total, 0);

    let mut root_map: HashMap<u32, String> = HashMap::new();
    let mut saved_files = 0usize;

    for idx in 0..total {
        let (name_tag, name_val) = match read_tag_line(&mut wire, state, timeout).await {
            Ok(pair) => pair,
            Err(e) if e == "__CANCELLED__" => {
                send_fail(&wire, "Cancelled");
                return Ok((TransferPhase::Cancelled, wire.drain_briefly(Duration::from_millis(200)).await));
            }
            Err(e) => return Err(e),
        };
        if name_tag == "#EXIT" {
            return Ok((TransferPhase::Cancelled, wire.drain_briefly(Duration::from_millis(200)).await));
        }
        if name_tag != "#NAME" {
            return Err(format!("expected #NAME, got {name_tag}"));
        }
        let name_bytes = zb_decode(&name_val, 16_384)?;
        let name_str = String::from_utf8(name_bytes).map_err(|_| "non-utf8 filename")?;

        let (target_dir, clean_file_name, ack_name, is_dir) = if cfg.directory {
            let info: DirEntryHeader =
                serde_json::from_str(&name_str).map_err(|e| format!("bad dir header: {e}"))?;
            if info.path_name.is_empty() || info.path_name.len() > 34 {
                send_fail(&wire, "Unsafe path rejected");
                return Err(i18n::tr("检测到异常目录深度，已拦截", "Unsafe directory path rejected").into());
            }
            let mut safe_segs = Vec::with_capacity(info.path_name.len());
            for seg in &info.path_name {
                let Some(s) = safe_component(seg) else {
                    send_fail(&wire, "Unsafe path rejected");
                    return Err(i18n::tr(
                        "远端文件名包含非法路径穿越字符，已拦截",
                        "Unsafe path traversal segment rejected",
                    )
                    .into());
                };
                safe_segs.push(s);
            }
            if !info.is_dir && safe_segs.len() == 1 {
                // 根级单文件绝不写入 root_map，防止伪造目录项污染后续路径并绕过软链检查。
                let single = safe_segs[0].clone();
                (dest_dir.to_path_buf(), single.clone(), single, false)
            } else {
                let mapped_root = match root_map.get(&info.path_id) {
                    Some(existing) => {
                        let root_path = dest_dir.join(existing);
                        let m = fs::symlink_metadata(&root_path)
                            .map_err(|e| format!("missing root dir: {e}"))?;
                        if m.file_type().is_symlink() || !m.is_dir() {
                            send_fail(&wire, "Unsafe symlink target");
                            return Err("unsafe symlink in destination root".into());
                        }
                        existing.clone()
                    }
                    None if info.is_dir => {
                        let allocated = allocate_non_overwriting_dir(dest_dir, &safe_segs[0])?;
                        root_map.insert(info.path_id, allocated.clone());
                        allocated
                    }
                    None => {
                        send_fail(&wire, "Missing parent directory");
                        return Err("trzsz directory entry arrived without allocated root directory".into());
                    }
                };
                let mut rel = dest_dir.join(&mapped_root);
                if info.is_dir {
                    for seg in &safe_segs[1..] {
                        rel.push(seg);
                        if let Ok(m) = fs::symlink_metadata(&rel) {
                            if m.file_type().is_symlink() || !m.is_dir() {
                                send_fail(&wire, "Unsafe symlink target");
                                return Err("unsafe symlink in destination".into());
                            }
                        } else {
                            fs::create_dir(&rel).map_err(|e| e.to_string())?;
                        }
                    }
                    (rel, String::new(), mapped_root, true)
                } else {
                    for seg in &safe_segs[1..safe_segs.len() - 1] {
                        rel.push(seg);
                        if let Ok(m) = fs::symlink_metadata(&rel) {
                            if m.file_type().is_symlink() || !m.is_dir() {
                                send_fail(&wire, "Unsafe symlink target");
                                return Err("unsafe symlink in destination".into());
                            }
                        } else {
                            fs::create_dir(&rel).map_err(|e| e.to_string())?;
                        }
                    }
                    (rel, safe_segs.last().unwrap().clone(), mapped_root, false)
                }
            }
        } else {
            let clean = safe_single_filename(&name_str);
            (dest_dir.to_path_buf(), clean.clone(), clean, false)
        };
        send_tag(&wire, "#SUCC", &zb_encode(ack_name.as_bytes())?)?;
        if is_dir {
            continue;
        }

        let (sz_tag, sz_val) = match read_tag_line(&mut wire, state, timeout).await {
            Ok(pair) => pair,
            Err(e) if e == "__CANCELLED__" => {
                send_fail(&wire, "Cancelled");
                return Ok((TransferPhase::Cancelled, wire.drain_briefly(Duration::from_millis(200)).await));
            }
            Err(e) => return Err(e),
        };
        if sz_tag == "#EXIT" {
            return Ok((TransferPhase::Cancelled, wire.drain_briefly(Duration::from_millis(200)).await));
        }
        if sz_tag != "#SIZE" {
            return Err(format!("expected #SIZE, got {sz_tag}"));
        }
        let file_size = sz_val.parse::<u64>().map_err(|_| "bad #SIZE")?;
        if file_size > MAX_FILE_SIZE {
            send_fail(&wire, "File exceeds 64 GiB cap");
            return Err(i18n::tr("文件超过 64 GiB 上限", "File exceeds 64 GiB limit").into());
        }
        send_tag(&wire, "#SUCC", &file_size.to_string())?;
        state.start_file(idx + 1, total, clean_file_name.clone(), file_size);

        // 先声明 guard 再声明 file：Rust 按逆序析构，确保 Windows 下先关句柄再删 `.part`。
        let (opened_file, part_path) = create_download_part_file(&target_dir, &clean_file_name)
            .map_err(|e| format!("{}: {e}", target_dir.display()))?;
        let mut guard = PartGuard(Some(part_path.clone()));
        let mut file = opened_file;
        let mut hasher = Md5Hasher::new();
        let mut got = 0u64;
        while got < file_size {
            let (dt_tag, dt_val) = match read_tag_line(&mut wire, state, timeout).await {
                Ok(pair) => pair,
                Err(e) if e == "__CANCELLED__" => {
                    send_fail(&wire, "Cancelled");
                    return Ok((TransferPhase::Cancelled, wire.drain_briefly(Duration::from_millis(200)).await));
                }
                Err(e) => return Err(e),
            };
            if dt_tag == "#EXIT" {
                return Ok((TransferPhase::Cancelled, wire.drain_briefly(Duration::from_millis(200)).await));
            }
            if dt_tag != "#DATA" {
                return Err(format!("expected #DATA, got {dt_tag}"));
            }
            let max_chunk = (file_size - got).min(16 * 1024 * 1024) as usize;
            let chunk = zb_decode(&dt_val, max_chunk)?;
            if chunk.is_empty() {
                send_fail(&wire, "Empty chunk");
                return Err("empty #DATA chunk".into());
            }
            file.write_all(&chunk).map_err(|e| e.to_string())?;
            hasher.update(&chunk);
            got = got.saturating_add(chunk.len() as u64);
            state.add_progress(chunk.len() as u64);
            send_tag(&wire, "#SUCC", &chunk.len().to_string())?;
        }
        let (md5_tag, md5_val) = match read_tag_line(&mut wire, state, timeout).await {
            Ok(pair) => pair,
            Err(e) if e == "__CANCELLED__" => {
                send_fail(&wire, "Cancelled");
                return Ok((TransferPhase::Cancelled, wire.drain_briefly(Duration::from_millis(200)).await));
            }
            Err(e) => return Err(e),
        };
        if md5_tag == "#EXIT" {
            return Ok((TransferPhase::Cancelled, wire.drain_briefly(Duration::from_millis(200)).await));
        }
        if md5_tag != "#MD5" {
            return Err(format!("expected #MD5, got {md5_tag}"));
        }
        let expected_md5 = zb_decode(&md5_val, 64)?;
        let actual_md5 = hasher.finalize();
        if expected_md5.as_slice() != actual_md5 {
            send_fail(&wire, "MD5 mismatch");
            return Err(i18n::tr("MD5 校验不一致，已丢弃损坏文件", "MD5 mismatch; discarded corrupt file").into());
        }
        file.flush().map_err(|e| e.to_string())?;
        drop(file);
        let (_, final_name) =
            commit_part_non_overwriting(&part_path, &target_dir, &clean_file_name)?;
        guard.disarm();
        saved_files += 1;
        state.set_verified(match i18n::live() {
            Lang::ZhCn => format!(
                "{final_name} ({}) · zlib + MD5 校验通过 · 已开启防 ../ 目录穿越",
                format_bytes(file_size)
            ),
            Lang::En => format!(
                "{final_name} ({}) · zlib + MD5 verified · path traversal blocked",
                format_bytes(file_size)
            ),
        });
        send_tag(&wire, "#SUCC", &zb_encode(&actual_md5)?)?;
    }
    send_exit(&wire, &format!("Saved {saved_files} file(s)"));
    // 等待 trzsz-svr 完成 clean_input(0.5) 并输出 `\x1b[?25h` 恢复终端，再留 90ms 等其守护线程释放 stdin。
    let mut tail = wire
        .drain_until_marker(Duration::from_millis(900), b"\x1b[?25h")
        .await;
    tail.extend_from_slice(&wire.drain_briefly(Duration::from_millis(90)).await);
    let summary = match i18n::live() {
        Lang::ZhCn => format!("trzsz 下载完成（{saved_files} 个文件，MD5 全部通过）"),
        Lang::En => format!("trzsz download complete ({saved_files} file(s), MD5 verified)"),
    };
    Ok((TransferPhase::Done { summary }, tail))
}

/// 向远端 `trz` / `trz -d` 上传文件或目录。
pub async fn run_upload(
    mut wire: WireChannel,
    paths: &[std::path::PathBuf],
    allow_dir: bool,
    state: &TransferState,
) -> Result<(TransferPhase, Vec<u8>), String> {
    let (items, total_bytes) = term_transfer::collect_upload_items(paths, allow_dir)?;
    if items.is_empty() {
        let tail = cancel_handshake(wire).await;
        return Ok((TransferPhase::Cancelled, tail));
    }
    send_act(&wire, true)?;
    let (cfg_tag, cfg_val) =
        read_tag_line(&mut wire, state, Duration::from_secs(DEFAULT_TIMEOUT_SECS)).await?;
    if cfg_tag == "#EXIT" {
        return Ok((TransferPhase::Cancelled, wire.drain_briefly(Duration::from_millis(200)).await));
    }
    if cfg_tag != "#CFG" {
        return Err(format!("expected #CFG, got {cfg_tag}"));
    }
    let cfg_bytes = zb_decode(&cfg_val, 16_384)?;
    let cfg: TrzszCfg = serde_json::from_slice(&cfg_bytes).map_err(|e| format!("bad #CFG: {e}"))?;
    if cfg.binary {
        send_fail(&wire, "Binary mode not supported");
        return Err("unsupported trzsz binary mode".into());
    }
    let chunk_size = cfg.bufsize.clamp(1024, MAX_CHUNK_SIZE);
    let timeout = Duration::from_secs(cfg.timeout.clamp(5, 120));

    state.set_running(items.len(), total_bytes);
    send_tag(&wire, "#NUM", &items.len().to_string())?;
    let (t, v) = read_tag_line(&mut wire, state, timeout).await?;
    if t != "#SUCC" || v.parse::<usize>().ok() != Some(items.len()) {
        return Err("remote rejected #NUM".into());
    }

    let mut uploaded_files = 0usize;
    let total_items = items.len();
    for (idx, item) in items.iter().enumerate() {
        if state.is_cancelled() {
            send_fail(&wire, "Cancelled");
            return Ok((TransferPhase::Cancelled, wire.drain_briefly(Duration::from_millis(200)).await));
        }
        let name_payload = if cfg.directory {
            let hdr = DirEntryHeader {
                path_id: item.path_id,
                path_name: item.rel_parts.clone(),
                is_dir: item.is_dir,
            };
            serde_json::to_string(&hdr).map_err(|e| e.to_string())?
        } else {
            item.rel_parts
                .last()
                .cloned()
                .unwrap_or_else(|| "file.bin".into())
        };
        send_tag(&wire, "#NAME", &zb_encode(name_payload.as_bytes())?)?;
        let (nt, _) = read_tag_line(&mut wire, state, timeout).await?;
        if nt != "#SUCC" {
            return Err("remote rejected #NAME".into());
        }
        if item.is_dir {
            continue;
        }
        let mut file = open_upload_file(&item.local_path)?;
        let file_size = file.metadata().map_err(|e| e.to_string())?.len();
        let display_name = item.rel_parts.last().cloned().unwrap_or_default();
        state.start_file(idx + 1, total_items, display_name.clone(), file_size);

        send_tag(&wire, "#SIZE", &file_size.to_string())?;
        let (st, _) = read_tag_line(&mut wire, state, timeout).await?;
        if st != "#SUCC" {
            return Err("remote rejected #SIZE".into());
        }
        let mut hasher = Md5Hasher::new();
        let mut buf = vec![0u8; chunk_size];
        let mut sent = 0u64;
        while sent < file_size {
            if state.is_cancelled() {
                send_fail(&wire, "Cancelled");
                return Ok((TransferPhase::Cancelled, wire.drain_briefly(Duration::from_millis(200)).await));
            }
            let want = ((file_size - sent) as usize).min(buf.len());
            let n = file.read(&mut buf[..want]).map_err(|e| e.to_string())?;
            if n == 0 {
                send_fail(&wire, "Local file shrank during upload");
                return Err(i18n::tr("上传途中本地文件变短，已中止", "Local file shrank during upload").into());
            }
            hasher.update(&buf[..n]);
            send_tag(&wire, "#DATA", &zb_encode(&buf[..n])?)?;
            let (dt, dv) = read_tag_line(&mut wire, state, timeout).await?;
            if dt != "#SUCC" || dv.parse::<usize>().ok() != Some(n) {
                return Err("remote rejected #DATA chunk".into());
            }
            sent = sent.saturating_add(n as u64);
            state.add_progress(n as u64);
        }
        let digest = hasher.finalize();
        send_tag(&wire, "#MD5", &zb_encode(&digest)?)?;
        let (mt, mv) = read_tag_line(&mut wire, state, timeout).await?;
        if mt != "#SUCC" || zb_decode(&mv, 64)?.as_slice() != digest {
            return Err(i18n::tr("远端 MD5 校验失败", "Remote MD5 verification failed").into());
        }
        uploaded_files += 1;
        state.set_verified(match i18n::live() {
            Lang::ZhCn => format!("{display_name} ({}) · zlib + MD5 已核验", format_bytes(file_size)),
            Lang::En => format!("{display_name} ({}) · zlib + MD5 verified", format_bytes(file_size)),
        });
    }
    send_exit(&wire, &format!("Uploaded {uploaded_files} file(s)"));
    let mut tail = wire
        .drain_until_marker(Duration::from_millis(900), b"\x1b[?25h")
        .await;
    tail.extend_from_slice(&wire.drain_briefly(Duration::from_millis(90)).await);
    let summary = match i18n::live() {
        Lang::ZhCn => format!("trzsz 上传完成（{uploaded_files} 个文件）"),
        Lang::En => format!("trzsz upload complete ({uploaded_files} file(s))"),
    };
    Ok((TransferPhase::Done { summary }, tail))
}

fn open_upload_file(path: &Path) -> Result<File, String> {
    let mut opts = fs::OpenOptions::new();
    opts.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt as _;
        opts.custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK);
    }
    let f = opts.open(path).map_err(|e| format!("{}: {e}", path.display()))?;
    if !f.metadata().map_err(|e| e.to_string())?.is_file() {
        return Err(i18n::tr("仅支持上传普通文件", "Only regular files are supported").into());
    }
    Ok(f)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn hex(bytes: &[u8]) -> String {
        bytes.iter().map(|b| format!("{b:02x}")).collect()
    }

    #[test]
    fn streaming_md5_matches_rfc1321_across_chunk_boundaries() {
        assert_eq!(hex(&Md5Hasher::new().finalize()), "d41d8cd98f00b204e9800998ecf8427e");
        let mut h = Md5Hasher::new();
        h.update(b"a");
        h.update(b"bc");
        assert_eq!(hex(&h.finalize()), "900150983cd24fb0d6963f7d28e17f72");
        let big = vec![0x5au8; 150_000];
        let mut h1 = Md5Hasher::new();
        h1.update(&big);
        let mut h2 = Md5Hasher::new();
        for c in big.chunks(61) {
            h2.update(c);
        }
        assert_eq!(h1.finalize(), h2.finalize());
    }

    #[test]
    fn zb_decode_caps_decompressed_size_against_zip_bomb() {
        let bomb = vec![0u8; 100 * 1024];
        let encoded = zb_encode(&bomb).unwrap();
        assert!(zb_decode(&encoded, 4096).is_err());
        assert_eq!(zb_decode(&encoded, 100 * 1024).unwrap().len(), 100 * 1024);
    }

    #[test]
    fn trigger_parser_handles_modes_tmux_and_cursor_save() {
        let s = term_transfer::scan_for_trigger(b"hi\x1b7::TRZSZ:TRANSFER:S:1.1.8:9852472064900:50545\r\r\n");
        assert_eq!(
            s,
            Some((
                2,
                51,
                term_transfer::TransferTrigger::TrzszDownload { in_tmux: false }
            ))
        );
        let d = term_transfer::scan_for_trigger(b"::TRZSZ:TRANSFER:D:1.1.8:123:10\n");
        assert_eq!(
            d.unwrap().2,
            term_transfer::TransferTrigger::TrzszUpload {
                allow_dir: true,
                in_tmux: true
            }
        );
    }

    #[tokio::test]
    async fn trzsz_file_and_directory_roundtrip_blocks_traversal_and_verifies_md5() {
        let base = std::env::temp_dir().join(format!("vt-trz-test-{}", std::process::id()));
        let _ = fs::remove_dir_all(&base);
        let dst = base.join("dl");
        fs::create_dir_all(&dst).unwrap();

        // 1. 合法目录 + 文件（中间夹带 tmux 重绘前缀）
        let (cli_wire, mut srv_wire) = WireChannel::new_pair();
        let st2 = TransferState::new();
        st2.begin(term_transfer::TransferTrigger::TrzszDownload { in_tmux: true }, "dl".into(), Some(dst.clone()), false);
        let payload = b"trzsz nested dir payload!\n";
        let mut md5 = Md5Hasher::new();
        md5.update(payload);
        let digest = md5.finalize();
        let dst2 = dst.clone();
        let cli2 = tokio::spawn(async move { run_download(cli_wire, &dst2, &st2).await });
        let dummy = TransferState::new();
        let (t, _) = read_tag_line(&mut srv_wire, &dummy, Duration::from_secs(5)).await.unwrap();
        assert_eq!(t, "#ACT");
        send_tag(&srv_wire, "#CFG", &zb_encode(br#"{"directory":true,"bufsize":1024,"timeout":10}"#).unwrap()).unwrap();
        send_tag(&srv_wire, "#NUM", "2").unwrap();
        assert_eq!(read_tag_line(&mut srv_wire, &dummy, Duration::from_secs(5)).await.unwrap().0, "#SUCC");
        let d_hdr = serde_json::json!({"path_id":0,"path_name":["pkg"],"is_dir":true});
        send_tag(&srv_wire, "#NAME", &zb_encode(d_hdr.to_string().as_bytes()).unwrap()).unwrap();
        assert_eq!(read_tag_line(&mut srv_wire, &dummy, Duration::from_secs(5)).await.unwrap().0, "#SUCC");
        let f_hdr = serde_json::json!({"path_id":0,"path_name":["pkg","run.sh"],"is_dir":false});
        send_tag(&srv_wire, "#NAME", &zb_encode(f_hdr.to_string().as_bytes()).unwrap()).unwrap();
        assert_eq!(read_tag_line(&mut srv_wire, &dummy, Duration::from_secs(5)).await.unwrap().0, "#SUCC");
        send_tag(&srv_wire, "#SIZE", &payload.len().to_string()).unwrap();
        assert_eq!(read_tag_line(&mut srv_wire, &dummy, Duration::from_secs(5)).await.unwrap().0, "#SUCC");
        srv_wire.send_bytes(format!("\x1b[2K#DATA:{}\n", zb_encode(payload).unwrap()).into_bytes()).unwrap();
        assert_eq!(read_tag_line(&mut srv_wire, &dummy, Duration::from_secs(5)).await.unwrap().0, "#SUCC");
        send_tag(&srv_wire, "#MD5", &zb_encode(&digest).unwrap()).unwrap();
        assert_eq!(read_tag_line(&mut srv_wire, &dummy, Duration::from_secs(5)).await.unwrap().0, "#SUCC");
        let (phase, _) = cli2.await.unwrap().unwrap();
        assert!(matches!(phase, TransferPhase::Done { .. }));
        assert_eq!(fs::read(dst.join("pkg/run.sh")).unwrap(), payload);

        // 2. 恶意 `..` 路径穿越必须被拒
        let (cli_wire, mut srv_wire) = WireChannel::new_pair();
        let st3 = TransferState::new();
        st3.begin(term_transfer::TransferTrigger::TrzszDownload { in_tmux: false }, "dl".into(), Some(dst.clone()), false);
        let dst3 = dst.clone();
        let cli3 = tokio::spawn(async move { run_download(cli_wire, &dst3, &st3).await });
        assert_eq!(read_tag_line(&mut srv_wire, &dummy, Duration::from_secs(5)).await.unwrap().0, "#ACT");
        send_tag(&srv_wire, "#CFG", &zb_encode(br#"{"directory":true,"bufsize":1024,"timeout":10}"#).unwrap()).unwrap();
        send_tag(&srv_wire, "#NUM", "1").unwrap();
        assert_eq!(read_tag_line(&mut srv_wire, &dummy, Duration::from_secs(5)).await.unwrap().0, "#SUCC");
        let bad = serde_json::json!({"path_id":0,"path_name":["..","evil.sh"],"is_dir":false});
        send_tag(&srv_wire, "#NAME", &zb_encode(bad.to_string().as_bytes()).unwrap()).unwrap();
        assert!(cli3.await.unwrap().is_err());
        assert!(!base.join("evil.sh").exists());
        let _ = fs::remove_dir_all(&base);
    }
}
