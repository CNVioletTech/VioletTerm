//! 纯 Rust Zmodem（`rz`/`sz`）协议状态机：
//! - 复用 `Cargo.lock` 已有的 `crc32fast = "=1.5.6"` 计算 CRC-32，自写 CRC-16/XMODEM；
//! - 支持 ZHEX / ZBIN / ZBIN32 帧头、ZDLE 转义全字节透传、`ZRPOS` 断点/错包重传与 `ZCAN` 快速中止；
//! - 所有接收文件名经 `safe_single_filename` 清洗并采用 `0600` `.part` 原子非覆盖落盘。

use crate::{
    i18n::{self, Lang},
    term_transfer::{
        self, PartGuard, TransferPhase, TransferState, WireChannel, commit_part_non_overwriting,
        create_download_part_file, format_bytes, safe_single_filename,
    },
};
use crc32fast::Hasher as Crc32Hasher;
use std::{
    fs::{self, File},
    io::{Read as _, Seek as _, SeekFrom, Write as _},
    path::Path,
    time::Duration,
};

pub const ZPAD: u8 = b'*';
pub const ZDLE: u8 = 0x18;
pub const ZBIN: u8 = b'A';
pub const ZHEX: u8 = b'B';
pub const ZBIN32: u8 = b'C';

pub const ZRQINIT: u8 = 0;
pub const ZRINIT: u8 = 1;
pub const ZSINIT: u8 = 2;
pub const ZACK: u8 = 3;
pub const ZFILE: u8 = 4;
pub const ZSKIP: u8 = 5;
pub const ZNAK: u8 = 6;
pub const ZABORT: u8 = 7;
pub const ZFIN: u8 = 8;
pub const ZRPOS: u8 = 9;
pub const ZDATA: u8 = 10;
pub const ZEOF: u8 = 11;
pub const ZFERR: u8 = 12;
pub const ZCRC: u8 = 13;
pub const ZCHALLENGE: u8 = 14;
pub const ZCAN: u8 = 16;

pub const ZCRCE: u8 = b'h';
pub const ZCRCG: u8 = b'i';
pub const ZCRCQ: u8 = b'j';
pub const ZCRCW: u8 = b'k';
pub const ZRUB0: u8 = b'l';
pub const ZRUB1: u8 = b'm';

pub const CANFDX: u8 = 0x01;
pub const CANOVIO: u8 = 0x02;
pub const CANFC32: u8 = 0x20;

const XON: u8 = 0x11;
const MAX_SUBPACKET: usize = 65_536;
const SEND_CHUNK: usize = 8 * 1024;
const FRAME_TIMEOUT: Duration = Duration::from_secs(25);
const MAX_RETRIES: usize = 5;

/// 主动中止 Zmodem 会话并让远端 `rz`/`sz` 立即退出回到 Shell 的标准序列。
pub const ZMODEM_ABORT: &[u8] = b"\x18\x18\x18\x18\x18\x18\x18\x18\x08\x08\x08\x08\x08\x08\x08\x08\x08\x08";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ZHeader {
    pub kind: u8,
    pub data: [u8; 4],
}

impl ZHeader {
    pub fn pos(self) -> u32 {
        u32::from_le_bytes(self.data)
    }
}

pub fn crc16_xmodem(bytes: &[u8]) -> u16 {
    let mut crc: u16 = 0;
    for &b in bytes {
        crc ^= (b as u16) << 8;
        for _ in 0..8 {
            crc = if crc & 0x8000 != 0 {
                (crc << 1) ^ 0x1021
            } else {
                crc << 1
            };
        }
    }
    crc
}

pub fn crc32_with_end(bytes: &[u8], frame_end: u8) -> u32 {
    let mut h = Crc32Hasher::new();
    h.update(bytes);
    h.update(&[frame_end]);
    h.finalize()
}

pub fn crc32_bytes(bytes: &[u8]) -> u32 {
    let mut h = Crc32Hasher::new();
    h.update(bytes);
    h.finalize()
}

pub fn zdle_escape(bytes: &[u8], out: &mut Vec<u8>) {
    for &b in bytes {
        if b == ZDLE {
            out.push(ZDLE);
            out.push(b ^ 0x40);
        } else if (b & 0x60) == 0 {
            // 转义全部 C0 (0x00..=0x1f) 与 C1 (0x80..=0x9f)，穿透 SSH / 串口 / XON-XOFF。
            out.push(ZDLE);
            out.push(b ^ 0x40);
        } else if b == 0x7f {
            out.push(ZDLE);
            out.push(ZRUB0);
        } else if b == 0xff {
            out.push(ZDLE);
            out.push(ZRUB1);
        } else {
            out.push(b);
        }
    }
}

pub fn encode_hex_header(kind: u8, data: [u8; 4], send_xon: bool) -> Vec<u8> {
    let body = [kind, data[0], data[1], data[2], data[3]];
    let crc = crc16_xmodem(&body).to_be_bytes();
    let mut out = Vec::with_capacity(22);
    out.extend_from_slice(&[ZPAD, ZPAD, ZDLE, ZHEX]);
    for b in body.iter().chain(crc.iter()) {
        const HEX: &[u8; 16] = b"0123456789abcdef";
        out.push(HEX[(b >> 4) as usize]);
        out.push(HEX[(b & 0x0f) as usize]);
    }
    out.extend_from_slice(b"\r\n");
    if send_xon && kind != ZFIN && kind != ZACK {
        out.push(XON);
    }
    out
}

pub fn encode_bin_header(kind: u8, data: [u8; 4], use_crc32: bool) -> Vec<u8> {
    let body = [kind, data[0], data[1], data[2], data[3]];
    let mut out = Vec::with_capacity(24);
    out.extend_from_slice(&[ZPAD, ZDLE, if use_crc32 { ZBIN32 } else { ZBIN }]);
    zdle_escape(&body, &mut out);
    if use_crc32 {
        let crc = crc32_bytes(&body).to_le_bytes();
        zdle_escape(&crc, &mut out);
    } else {
        let crc = crc16_xmodem(&body).to_be_bytes();
        zdle_escape(&crc, &mut out);
    }
    out
}

pub fn encode_subpacket(payload: &[u8], frame_end: u8, use_crc32: bool) -> Vec<u8> {
    let mut out = Vec::with_capacity(payload.len() + 16);
    zdle_escape(payload, &mut out);
    out.push(ZDLE);
    out.push(frame_end);
    if use_crc32 {
        let crc = crc32_with_end(payload, frame_end).to_le_bytes();
        zdle_escape(&crc, &mut out);
    } else {
        let mut crc_in = Vec::with_capacity(payload.len() + 1);
        crc_in.extend_from_slice(payload);
        crc_in.push(frame_end);
        let crc = crc16_xmodem(&crc_in).to_be_bytes();
        zdle_escape(&crc, &mut out);
    }
    out
}

enum SubRead {
    Ok { data: Vec<u8>, frame_end: u8 },
    BadCrc,
    Cancelled,
}

enum ReadByte {
    Byte(u8),
    CancelSeq,
}

struct ZReader<'a> {
    wire: &'a mut WireChannel,
    state: &'a TransferState,
    can_count: usize,
}

impl<'a> ZReader<'a> {
    fn new(wire: &'a mut WireChannel, state: &'a TransferState) -> Self {
        Self {
            wire,
            state,
            can_count: 0,
        }
    }

    async fn next_raw(&mut self) -> Result<ReadByte, String> {
        self.next_raw_timeout(FRAME_TIMEOUT).await
    }

    async fn next_raw_timeout(&mut self, timeout: Duration) -> Result<ReadByte, String> {
        if self.state.is_cancelled() {
            return Ok(ReadByte::CancelSeq);
        }
        let Some(b) = self.wire.read_byte_timeout(timeout).await? else {
            if self.state.is_cancelled() {
                return Ok(ReadByte::CancelSeq);
            }
            return Err(i18n::tr("远端提前关闭了连接", "Remote peer closed connection").into());
        };
        if b == ZDLE {
            self.can_count += 1;
            if self.can_count >= 5 {
                return Ok(ReadByte::CancelSeq);
            }
        } else {
            self.can_count = 0;
        }
        Ok(ReadByte::Byte(b))
    }

    async fn next_zdle(&mut self) -> Result<ZdleByte, String> {
        let b = match self.next_raw().await? {
            ReadByte::Byte(b) => b,
            ReadByte::CancelSeq => return Ok(ZdleByte::Cancel),
        };
        if b != ZDLE {
            return Ok(ZdleByte::Data(b));
        }
        let esc = match self.next_raw().await? {
            ReadByte::Byte(b) => b,
            ReadByte::CancelSeq => return Ok(ZdleByte::Cancel),
        };
        let out = match esc {
            ZCRCE | ZCRCG | ZCRCQ | ZCRCW => ZdleByte::FrameEnd(esc),
            ZRUB0 => ZdleByte::Data(0x7f),
            ZRUB1 => ZdleByte::Data(0xff),
            c if (c & 0x60) == 0x40 => ZdleByte::Data(c ^ 0x40),
            c => ZdleByte::Data(c),
        };
        Ok(out)
    }

    async fn read_hex_byte(&mut self) -> Result<Option<u8>, String> {
        let mut hex = [0u8; 2];
        for slot in &mut hex {
            match self.next_raw().await? {
                ReadByte::Byte(b) if b.is_ascii_hexdigit() => *slot = b,
                ReadByte::CancelSeq => return Ok(None),
                ReadByte::Byte(_) => return Err("bad hex digit".into()),
            }
        }
        let s = std::str::from_utf8(&hex).map_err(|_| "bad hex")?;
        u8::from_str_radix(s, 16)
            .map(Some)
            .map_err(|_| "bad hex".into())
    }

    async fn read_header(&mut self) -> Result<(ZHeader, Option<bool>), String> {
        self.read_header_timeout(FRAME_TIMEOUT).await
    }

    async fn read_header_timeout(
        &mut self,
        timeout: Duration,
    ) -> Result<(ZHeader, Option<bool>), String> {
        let deadline = tokio::time::Instant::now() + timeout;
        let rem = || {
            deadline.saturating_duration_since(tokio::time::Instant::now())
        };
        loop {
            let b = match self.next_raw_timeout(rem()).await? {
                ReadByte::Byte(b) => b,
                ReadByte::CancelSeq => {
                    return Ok((ZHeader { kind: ZCAN, data: [0; 4] }, None));
                }
            };
            if b != ZPAD {
                continue;
            }
            let mut next = match self.next_raw_timeout(rem()).await? {
                ReadByte::Byte(b) => b,
                ReadByte::CancelSeq => {
                    return Ok((ZHeader { kind: ZCAN, data: [0; 4] }, None));
                }
            };
            while next == ZPAD {
                next = match self.next_raw_timeout(rem()).await? {
                    ReadByte::Byte(b) => b,
                    ReadByte::CancelSeq => {
                        return Ok((ZHeader { kind: ZCAN, data: [0; 4] }, None));
                    }
                };
            }
            if next != ZDLE {
                continue;
            }
            let fmt = match self.next_raw_timeout(rem()).await? {
                ReadByte::Byte(b) => b,
                ReadByte::CancelSeq => {
                    return Ok((ZHeader { kind: ZCAN, data: [0; 4] }, None));
                }
            };
            // `ZDLE` 紧跟着的字节若又是 `ZDLE`，已计入 `can_count`。
            match fmt {
                ZHEX => {
                    let mut raw = [0u8; 7];
                    let mut cancelled = false;
                    for slot in &mut raw {
                        match self.read_hex_byte().await {
                            Ok(Some(v)) => *slot = v,
                            Ok(None) => {
                                cancelled = true;
                                break;
                            }
                            Err(_) => return Ok((ZHeader { kind: ZNAK, data: [0; 4] }, None)),
                        }
                    }
                    if cancelled {
                        return Ok((ZHeader { kind: ZCAN, data: [0; 4] }, None));
                    }
                    // 吃掉末尾的 \r、\n 与可选的 XON；遇非分隔符立即回退绝不丢字节。
                    while let Some(peek) = self.wire.try_read_byte() {
                        if matches!(peek, b'\r' | b'\n' | 0x8a | XON) {
                            continue;
                        }
                        self.wire.unread_byte(peek);
                        break;
                    }
                    let crc_calc = crc16_xmodem(&raw[..5]);
                    let crc_got = u16::from_be_bytes([raw[5], raw[6]]);
                    if crc_calc != crc_got {
                        return Ok((ZHeader { kind: ZNAK, data: [0; 4] }, None));
                    }
                    return Ok((
                        ZHeader {
                            kind: raw[0],
                            data: [raw[1], raw[2], raw[3], raw[4]],
                        },
                        None,
                    ));
                }
                ZBIN => {
                    let mut raw = [0u8; 7];
                    for slot in &mut raw {
                        match self.next_zdle().await? {
                            ZdleByte::Data(v) => *slot = v,
                            ZdleByte::Cancel => {
                                return Ok((ZHeader { kind: ZCAN, data: [0; 4] }, Some(false)));
                            }
                            ZdleByte::FrameEnd(_) => {
                                return Ok((ZHeader { kind: ZNAK, data: [0; 4] }, Some(false)));
                            }
                        }
                    }
                    let crc_calc = crc16_xmodem(&raw[..5]);
                    let crc_got = u16::from_be_bytes([raw[5], raw[6]]);
                    if crc_calc != crc_got {
                        return Ok((ZHeader { kind: ZNAK, data: [0; 4] }, Some(false)));
                    }
                    return Ok((
                        ZHeader {
                            kind: raw[0],
                            data: [raw[1], raw[2], raw[3], raw[4]],
                        },
                        Some(false),
                    ));
                }
                ZBIN32 => {
                    let mut raw = [0u8; 9];
                    for slot in &mut raw {
                        match self.next_zdle().await? {
                            ZdleByte::Data(v) => *slot = v,
                            ZdleByte::Cancel => {
                                return Ok((ZHeader { kind: ZCAN, data: [0; 4] }, Some(true)));
                            }
                            ZdleByte::FrameEnd(_) => {
                                return Ok((ZHeader { kind: ZNAK, data: [0; 4] }, Some(true)));
                            }
                        }
                    }
                    let crc_calc = crc32_bytes(&raw[..5]);
                    let crc_got = u32::from_le_bytes([raw[5], raw[6], raw[7], raw[8]]);
                    if crc_calc != crc_got {
                        return Ok((ZHeader { kind: ZNAK, data: [0; 4] }, Some(true)));
                    }
                    return Ok((
                        ZHeader {
                            kind: raw[0],
                            data: [raw[1], raw[2], raw[3], raw[4]],
                        },
                        Some(true),
                    ));
                }
                _ => continue,
            }
        }
    }

    async fn read_subpacket(&mut self, use_crc32: bool) -> Result<SubRead, String> {
        let mut data = Vec::with_capacity(1024);
        let frame_end = loop {
            match self.next_zdle().await? {
                ZdleByte::Data(b) => {
                    if data.len() >= MAX_SUBPACKET {
                        return Err(i18n::tr(
                            "Zmodem 数据子包超出安全上限",
                            "Zmodem subpacket exceeded safety limit",
                        )
                        .into());
                    }
                    data.push(b);
                }
                ZdleByte::FrameEnd(end) => break end,
                ZdleByte::Cancel => return Ok(SubRead::Cancelled),
            }
        };
        if use_crc32 {
            let mut crc_raw = [0u8; 4];
            for slot in &mut crc_raw {
                match self.next_zdle().await? {
                    ZdleByte::Data(b) => *slot = b,
                    ZdleByte::Cancel => return Ok(SubRead::Cancelled),
                    ZdleByte::FrameEnd(_) => return Ok(SubRead::BadCrc),
                }
            }
            let calc = crc32_with_end(&data, frame_end);
            let got = u32::from_le_bytes(crc_raw);
            if calc != got {
                return Ok(SubRead::BadCrc);
            }
        } else {
            let mut crc_raw = [0u8; 2];
            for slot in &mut crc_raw {
                match self.next_zdle().await? {
                    ZdleByte::Data(b) => *slot = b,
                    ZdleByte::Cancel => return Ok(SubRead::Cancelled),
                    ZdleByte::FrameEnd(_) => return Ok(SubRead::BadCrc),
                }
            }
            let mut check = Vec::with_capacity(data.len() + 1);
            check.extend_from_slice(&data);
            check.push(frame_end);
            let calc = crc16_xmodem(&check);
            let got = u16::from_be_bytes(crc_raw);
            if calc != got {
                return Ok(SubRead::BadCrc);
            }
        }
        Ok(SubRead::Ok { data, frame_end })
    }
}

enum ZdleByte {
    Data(u8),
    FrameEnd(u8),
    Cancel,
}

fn parse_zfile_meta(data: &[u8]) -> (String, u64, usize) {
    let nul = data.iter().position(|&b| b == 0).unwrap_or(data.len());
    let raw_name = String::from_utf8_lossy(&data[..nul]).into_owned();
    let clean = safe_single_filename(&raw_name);
    let mut size = 0u64;
    let mut total_files = 0usize;
    if nul + 1 < data.len() {
        let rest = &data[nul + 1..];
        let rest_end = rest.iter().position(|&b| b == 0).unwrap_or(rest.len());
        let meta_str = String::from_utf8_lossy(&rest[..rest_end]);
        let fields: Vec<&str> = meta_str.split_whitespace().collect();
        if let Some(s) = fields.first() {
            size = s.parse::<u64>().unwrap_or(0);
        }
        if let Some(rem_files) = fields.get(4) {
            total_files = rem_files.parse::<usize>().unwrap_or(0);
        }
    }
    (clean, size, total_files)
}

async fn finish_cancel(zr: &mut ZReader<'_>) -> Result<(TransferPhase, Vec<u8>), String> {
    if zr.state.is_cancelled() {
        let _ = zr.wire.send_bytes(ZMODEM_ABORT.to_vec());
    }
    let tail = zr.wire.drain_briefly(Duration::from_millis(250)).await;
    Ok((TransferPhase::Cancelled, tail))
}

/// 接收远端 `sz` 发送的一个或多个文件到 `dest_dir`（绝不覆盖同名文件、绝不路径穿越）。
pub async fn run_download(
    mut wire: WireChannel,
    dest_dir: &Path,
    state: &TransferState,
) -> Result<(TransferPhase, Vec<u8>), String> {
    let mut zr = ZReader::new(&mut wire, state);
    // 消费触发阶段送入的初始 ZRQINIT（若存在）并回复 ZRINIT。
    zr.wire.send_bytes(encode_hex_header(
        ZRINIT,
        [0, 0, 0, CANFDX | CANOVIO | CANFC32],
        true,
    ))?;

    let mut received_files = 0usize;
    let mut total_files_hint = 0usize;
    let mut use_crc32 = true;
    let mut retries = 0usize;
    let mut skip_initial_zrqinit = true;

    let mut current_file: Option<(File, PartGuard, String, u64, u64)> = None;

    loop {
        if state.is_cancelled() {
            let _ = zr.wire.send_bytes(ZMODEM_ABORT.to_vec());
            let tail = zr.wire.drain_briefly(Duration::from_millis(200)).await;
            return Ok((TransferPhase::Cancelled, tail));
        }
        let (hdr, hdr_crc32) = zr.read_header().await?;
        let last_hdr_kind = hdr.kind;
        if hdr.kind != ZRQINIT {
            skip_initial_zrqinit = false;
        }
        match hdr.kind {
            ZCAN | ZABORT | ZFERR => {
                return finish_cancel(&mut zr).await;
            }
            ZNAK => {
                retries += 1;
                if retries > MAX_RETRIES {
                    let _ = zr.wire.send_bytes(ZMODEM_ABORT.to_vec());
                    return Err(i18n::tr("Zmodem 校验连续失败", "Zmodem repeated CRC errors").into());
                }
                if let Some((.., written, _)) = &current_file {
                    zr.wire
                        .send_bytes(encode_hex_header(ZRPOS, (*written as u32).to_le_bytes(), true))?;
                } else {
                    zr.wire.send_bytes(encode_hex_header(
                        ZRINIT,
                        [0, 0, 0, CANFDX | CANOVIO | CANFC32],
                        true,
                    ))?;
                }
            }
            ZRQINIT => {
                if skip_initial_zrqinit {
                    skip_initial_zrqinit = false;
                    continue;
                }
                zr.wire.send_bytes(encode_hex_header(
                    ZRINIT,
                    [0, 0, 0, CANFDX | CANOVIO | CANFC32],
                    true,
                ))?;
            }
            ZSINIT => {
                match zr.read_subpacket(hdr_crc32.unwrap_or(use_crc32)).await? {
                    SubRead::Cancelled => {
                        return finish_cancel(&mut zr).await;
                    }
                    _ => {
                        zr.wire.send_bytes(encode_hex_header(ZACK, [0; 4], false))?;
                    }
                }
            }
            ZCHALLENGE => {
                zr.wire.send_bytes(encode_hex_header(ZACK, hdr.data, false))?;
            }
            ZFILE => {
                let f_crc32 = hdr_crc32.unwrap_or(use_crc32);
                use_crc32 = f_crc32;
                let sub = match zr.read_subpacket(f_crc32).await? {
                    SubRead::Ok { data, .. } => data,
                    SubRead::BadCrc => {
                        retries += 1;
                        if retries > MAX_RETRIES {
                            let _ = zr.wire.send_bytes(ZMODEM_ABORT.to_vec());
                            return Err("ZFILE CRC error".into());
                        }
                        zr.wire.send_bytes(encode_hex_header(ZNAK, [0; 4], true))?;
                        continue;
                    }
                    SubRead::Cancelled => {
                        return finish_cancel(&mut zr).await;
                    }
                };
                let (clean_name, file_size, rem_files) = parse_zfile_meta(&sub);
                if file_size > u32::MAX as u64 {
                    let _ = zr.wire.send_bytes(ZMODEM_ABORT.to_vec());
                    return Err(i18n::tr(
                        "Zmodem 协议仅支持 4 GiB 以下文件，请改用 trzsz",
                        "Zmodem only supports files under 4 GiB; use trzsz instead",
                    )
                    .into());
                }
                if total_files_hint == 0 && rem_files > 0 {
                    total_files_hint = received_files + rem_files;
                }
                let (file, part_path) = create_download_part_file(dest_dir, &clean_name)
                    .map_err(|e| format!("{}: {e}", dest_dir.display()))?;
                current_file = Some((
                    file,
                    PartGuard(Some(part_path)),
                    clean_name.clone(),
                    0,
                    file_size,
                ));
                state.start_file(
                    received_files + 1,
                    total_files_hint.max(received_files + 1),
                    clean_name,
                    file_size,
                );
                retries = 0;
                zr.wire
                    .send_bytes(encode_hex_header(ZRPOS, [0; 4], true))?;
            }
            ZDATA => {
                if let Some(c32) = hdr_crc32 {
                    use_crc32 = c32;
                }
                let offset = hdr.pos() as u64;
                let Some((file, _, _, written, _)) = current_file.as_mut() else {
                    zr.wire
                        .send_bytes(encode_hex_header(ZSKIP, [0; 4], true))?;
                    continue;
                };
                if offset != *written {
                    retries += 1;
                    if retries > MAX_RETRIES {
                        let _ = zr.wire.send_bytes(ZMODEM_ABORT.to_vec());
                        return Err("ZDATA offset mismatch".into());
                    }
                    zr.wire.send_bytes(encode_hex_header(
                        ZRPOS,
                        (*written as u32).to_le_bytes(),
                        true,
                    ))?;
                    continue;
                }
                let mut stream_err = false;
                loop {
                    if state.is_cancelled() {
                        let _ = zr.wire.send_bytes(ZMODEM_ABORT.to_vec());
                        let tail = zr.wire.drain_briefly(Duration::from_millis(200)).await;
                        return Ok((TransferPhase::Cancelled, tail));
                    }
                    match zr.read_subpacket(use_crc32).await? {
                        SubRead::Ok { data, frame_end } => {
                            if !data.is_empty() {
                                file.write_all(&data).map_err(|e| e.to_string())?;
                                let chunk_len = data.len() as u64;
                                *written = written.saturating_add(chunk_len);
                                state.add_progress(chunk_len);
                            }
                            retries = 0;
                            match frame_end {
                                ZCRCG => continue,
                                ZCRCQ => {
                                    zr.wire.send_bytes(encode_hex_header(
                                        ZACK,
                                        (*written as u32).to_le_bytes(),
                                        false,
                                    ))?;
                                    continue;
                                }
                                ZCRCW => {
                                    zr.wire.send_bytes(encode_hex_header(
                                        ZACK,
                                        (*written as u32).to_le_bytes(),
                                        true,
                                    ))?;
                                    break;
                                }
                                ZCRCE => break,
                                _ => break,
                            }
                        }
                        SubRead::BadCrc => {
                            stream_err = true;
                            break;
                        }
                        SubRead::Cancelled => {
                            return finish_cancel(&mut zr).await;
                        }
                    }
                }
                if stream_err {
                    retries += 1;
                    if retries > MAX_RETRIES {
                        let _ = zr.wire.send_bytes(ZMODEM_ABORT.to_vec());
                        return Err(i18n::tr("Zmodem 数据校验多次失败", "Zmodem CRC error limit exceeded").into());
                    }
                    zr.wire.send_bytes(encode_hex_header(
                        ZRPOS,
                        (*written as u32).to_le_bytes(),
                        true,
                    ))?;
                }
            }
            ZEOF => {
                let end_pos = hdr.pos() as u64;
                let Some((mut file, mut guard, clean_name, written, _)) = current_file.take() else {
                    zr.wire.send_bytes(encode_hex_header(
                        ZRINIT,
                        [0, 0, 0, CANFDX | CANOVIO | CANFC32],
                        true,
                    ))?;
                    continue;
                };
                if end_pos != written {
                    current_file = Some((file, guard, clean_name, written, end_pos));
                    retries += 1;
                    if retries > MAX_RETRIES {
                        let _ = zr.wire.send_bytes(ZMODEM_ABORT.to_vec());
                        return Err("ZEOF length mismatch".into());
                    }
                    zr.wire.send_bytes(encode_hex_header(
                        ZRPOS,
                        (written as u32).to_le_bytes(),
                        true,
                    ))?;
                    continue;
                }
                file.flush().map_err(|e| e.to_string())?;
                drop(file);
                let part_path = guard.0.clone().ok_or("missing part path")?;
                let (_, final_name) = commit_part_non_overwriting(&part_path, dest_dir, &clean_name)?;
                guard.disarm();
                received_files += 1;
                let crc_lbl = if use_crc32 { "CRC-32" } else { "CRC-16" };
                state.set_verified(match i18n::live() {
                    Lang::ZhCn => format!(
                        "{final_name} ({}) · {crc_lbl} 校验通过 · 已开启防 ../ 目录穿越",
                        format_bytes(written)
                    ),
                    Lang::En => format!(
                        "{final_name} ({}) · {crc_lbl} verified · path traversal blocked",
                        format_bytes(written)
                    ),
                });
                zr.wire.send_bytes(encode_hex_header(
                    ZRINIT,
                    [0, 0, 0, CANFDX | CANOVIO | CANFC32],
                    true,
                ))?;
            }
            ZFIN => {
                zr.wire.send_bytes(encode_hex_header(ZFIN, [0; 4], false))?;
                let tail = zr.wire.drain_briefly(Duration::from_millis(350)).await;
                let tail = strip_leading_oo(tail);
                let summary = match i18n::live() {
                    Lang::ZhCn => format!("Zmodem 下载完成（{received_files} 个文件）"),
                    Lang::En => format!("Zmodem download complete ({received_files} file(s))"),
                };
                return Ok((TransferPhase::Done { summary }, tail));
            }
            _ => {
                if last_hdr_kind == ZNAK {
                    continue;
                }
                let _ = zr.wire.send_bytes(ZMODEM_ABORT.to_vec());
                return Err(format!("unexpected Zmodem header {last_hdr_kind}"));
            }
        }
    }
}

fn strip_leading_oo(bytes: Vec<u8>) -> Vec<u8> {
    if bytes.starts_with(b"OO") {
        bytes[2..].to_vec()
    } else {
        bytes
    }
}

/// 向远端 `rz` 发送一个或多个本地普通文件。
pub async fn run_upload(
    mut wire: WireChannel,
    paths: &[std::path::PathBuf],
    state: &TransferState,
) -> Result<(TransferPhase, Vec<u8>), String> {
    let (items, total_bytes) = term_transfer::collect_upload_items(paths, false)?;
    if items.is_empty() {
        let _ = wire.send_bytes(encode_hex_header(ZFIN, [0; 4], false));
        let tail = wire.drain_briefly(Duration::from_millis(250)).await;
        return Ok((TransferPhase::Cancelled, tail));
    }
    let mut zr = ZReader::new(&mut wire, state);
    // 消费触发阶段送入的 ZRINIT。
    let (first, _) = zr.read_header().await?;
    let use_crc32 = if first.kind == ZRINIT {
        (first.data[3] & CANFC32) != 0
    } else if first.kind == ZCAN {
        return Ok((TransferPhase::Cancelled, Vec::new()));
    } else {
        true
    };
    state.set_running(items.len(), total_bytes);

    let mut sent_files = 0usize;
    let mut bytes_left = total_bytes;
    let files_total = items.len();
    for (idx, item) in items.iter().enumerate() {
        if state.is_cancelled() {
            let _ = zr.wire.send_bytes(ZMODEM_ABORT.to_vec());
            let tail = zr.wire.drain_briefly(Duration::from_millis(200)).await;
            return Ok((TransferPhase::Cancelled, tail));
        }
        let mut file = open_upload_file(&item.local_path)?;
        let len = file.metadata().map_err(|e| e.to_string())?.len();
        if len > u32::MAX as u64 {
            let _ = zr.wire.send_bytes(ZMODEM_ABORT.to_vec());
            return Err(i18n::tr(
                "Zmodem 协议仅支持 4 GiB 以下文件，请改用 trzsz",
                "Zmodem only supports files under 4 GiB; use trzsz instead",
            )
            .into());
        }
        let name = item.rel_parts.last().cloned().unwrap_or_else(|| "file.bin".into());
        state.start_file(idx + 1, files_total, name.clone(), len);

        let files_left = files_total - idx;
        let meta = format!(
            "{name}\0{len} {:o} {:o} 0 {files_left} {bytes_left}\0",
            item.mtime_secs, item.mode
        );
        let mut pkt = encode_bin_header(ZFILE, [0, 0, 0, 1], use_crc32);
        pkt.extend_from_slice(&encode_subpacket(meta.as_bytes(), ZCRCW, use_crc32));
        zr.wire.send_bytes(pkt)?;

        let mut retries = 0usize;
        let mut file_done = false;
        let mut pending_hdr: Option<ZHeader> = None;
        while !file_done {
            if state.is_cancelled() {
                let _ = zr.wire.send_bytes(ZMODEM_ABORT.to_vec());
                let tail = zr.wire.drain_briefly(Duration::from_millis(200)).await;
                return Ok((TransferPhase::Cancelled, tail));
            }
            let hdr = if let Some(h) = pending_hdr.take() {
                h
            } else {
                zr.read_header().await?.0
            };
            match hdr.kind {
                ZCAN | ZABORT | ZFERR => {
                    return finish_cancel(&mut zr).await;
                }
                ZSKIP => {
                    file_done = true;
                }
                ZRINIT => {
                    let mut retry_pkt = encode_bin_header(ZFILE, [0, 0, 0, 1], use_crc32);
                    retry_pkt.extend_from_slice(&encode_subpacket(meta.as_bytes(), ZCRCW, use_crc32));
                    zr.wire.send_bytes(retry_pkt)?;
                }
                ZCRC => {
                    file.seek(SeekFrom::Start(0)).map_err(|e| e.to_string())?;
                    let mut h = Crc32Hasher::new();
                    let mut buf = [0u8; 8192];
                    loop {
                        let n = file.read(&mut buf).map_err(|e| e.to_string())?;
                        if n == 0 {
                            break;
                        }
                        h.update(&buf[..n]);
                    }
                    zr.wire
                        .send_bytes(encode_bin_header(ZCRC, h.finalize().to_le_bytes(), use_crc32))?;
                }
                ZRPOS => {
                    let start = (hdr.pos() as u64).min(len);
                    file.seek(SeekFrom::Start(start)).map_err(|e| e.to_string())?;
                    zr.wire
                        .send_bytes(encode_bin_header(ZDATA, (start as u32).to_le_bytes(), use_crc32))?;
                    let mut sent_pos = start;
                    let mut buf = vec![0u8; SEND_CHUNK];
                    let mut interrupted = false;
                    let mut chunk_idx = 0usize;
                    while sent_pos < len {
                        if state.is_cancelled() {
                            let _ = zr.wire.send_bytes(ZMODEM_ABORT.to_vec());
                            let tail = zr.wire.drain_briefly(Duration::from_millis(200)).await;
                            return Ok((TransferPhase::Cancelled, tail));
                        }
                        let n = file.read(&mut buf).map_err(|e| e.to_string())?;
                        if n == 0 {
                            break;
                        }
                        sent_pos = sent_pos.saturating_add(n as u64);
                        let end_flag = if sent_pos >= len { ZCRCE } else { ZCRCG };
                        zr.wire
                            .send_bytes(encode_subpacket(&buf[..n], end_flag, use_crc32))?;
                        state.add_progress(n as u64);
                        chunk_idx += 1;
                        if chunk_idx % 8 == 0 {
                            tokio::task::yield_now().await;
                        }
                        // 只嗅探不丢弃字节：若对端回发 ZPAD/ZDLE（如 ZRPOS/ZCAN），立即退出发送循环解析响应帧。
                        if let Some(peek) = zr.wire.peek_byte()
                            && matches!(peek, ZDLE | ZPAD)
                        {
                            interrupted = true;
                            break;
                        }
                    }
                    if interrupted {
                        let (ack, _) = zr.read_header().await?;
                        pending_hdr = Some(ack);
                        continue;
                    }
                    zr.wire
                        .send_bytes(encode_bin_header(ZEOF, (sent_pos as u32).to_le_bytes(), use_crc32))?;
                    let (ack, _) = zr.read_header().await?;
                    match ack.kind {
                        ZRINIT => {
                            sent_files += 1;
                            bytes_left = bytes_left.saturating_sub(len);
                            let crc_lbl = if use_crc32 { "CRC-32" } else { "CRC-16" };
                            state.set_verified(match i18n::live() {
                                Lang::ZhCn => format!("{name} ({}) · {crc_lbl} 上传完成", format_bytes(len)),
                                Lang::En => format!("{name} ({}) · {crc_lbl} uploaded", format_bytes(len)),
                            });
                            file_done = true;
                        }
                        ZRPOS => {
                            retries += 1;
                            if retries > MAX_RETRIES {
                                let _ = zr.wire.send_bytes(ZMODEM_ABORT.to_vec());
                                return Err("Zmodem repeated ZRPOS".into());
                            }
                            pending_hdr = Some(ack);
                        }
                        ZCAN | ZABORT | ZFERR => {
                            return finish_cancel(&mut zr).await;
                        }
                        _ => {
                            retries += 1;
                            if retries > MAX_RETRIES {
                                return Err("unexpected reply after ZEOF".into());
                            }
                        }
                    }
                }
                _ => {
                    retries += 1;
                    if retries > MAX_RETRIES {
                        let _ = zr.wire.send_bytes(ZMODEM_ABORT.to_vec());
                        return Err("unexpected header in Zmodem upload".into());
                    }
                }
            }
        }
    }
    zr.wire.send_bytes(encode_hex_header(ZFIN, [0; 4], false))?;
    let fin_deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    loop {
        let remain = fin_deadline.saturating_duration_since(tokio::time::Instant::now());
        if remain.is_zero() {
            break;
        }
        match zr.read_header_timeout(remain).await {
            Ok((hdr, _)) if matches!(hdr.kind, ZFIN | ZCAN) => break,
            Ok(_) => continue,
            Err(_) => break,
        }
    }
    let _ = zr.wire.send_bytes(b"OO".to_vec());
    let tail = zr.wire.drain_briefly(Duration::from_millis(200)).await;
    let summary = match i18n::live() {
        Lang::ZhCn => format!("Zmodem 上传完成（{sent_files} 个文件）"),
        Lang::En => format!("Zmodem upload complete ({sent_files} file(s))"),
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
    let meta = f.metadata().map_err(|e| e.to_string())?;
    if !meta.is_file() {
        return Err(i18n::tr("仅支持上传普通文件", "Only regular files are supported").into());
    }
    Ok(f)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn crc16_and_hex_header_match_lrzsz_vectors() {
        assert_eq!(crc16_xmodem(&[0x01, 0, 0, 0, 0x23]), 0xbe50);
        assert_eq!(crc16_xmodem(&[0, 0, 0, 0, 0]), 0x0000);
        assert_eq!(crc16_xmodem(b"123456789"), 0x31c3);
        assert_eq!(
            encode_hex_header(ZRINIT, [0, 0, 0, 0x23], true),
            b"**\x18B0100000023be50\r\n\x11"
        );
    }

    #[test]
    fn zdle_roundtrip_escapes_all_control_and_del_bytes() {
        let all: Vec<u8> = (0u8..=255).collect();
        let pkt = encode_subpacket(&all, ZCRCW, true);
        let mut i = 0usize;
        let mut decoded = Vec::new();
        while i < pkt.len() {
            let b = pkt[i];
            i += 1;
            if b == ZDLE {
                let e = pkt[i];
                i += 1;
                match e {
                    ZCRCW => break,
                    ZRUB0 => decoded.push(0x7f),
                    ZRUB1 => decoded.push(0xff),
                    c => decoded.push(c ^ 0x40),
                }
            } else {
                decoded.push(b);
            }
        }
        assert_eq!(decoded, all);
    }

    #[tokio::test]
    async fn zmodem_upload_and_download_multi_file_crc32_and_malicious_filename() {
        let base = std::env::temp_dir().join(format!("vt-zm-test-{}", std::process::id()));
        let _ = fs::remove_dir_all(&base);
        let src = base.join("src");
        let dst = base.join("dst");
        fs::create_dir_all(&src).unwrap();
        fs::create_dir_all(&dst).unwrap();

        let mut payload = vec![0x00, 0x18, 0x11, 0x13, 0x7f, 0xff, 0x80, 0x9b];
        payload.extend(std::iter::repeat_n(b"VioletTerm-Zmodem!\n", 1024).flatten());
        let src_file = src.join("pwn.sh");
        fs::write(&src_file, &payload).unwrap();
        // 预先放一个同名文件验证不会静默覆盖。
        fs::write(dst.join("pwn.sh"), b"existing").unwrap();

        let (mut tx_wire, rx_wire) = WireChannel::new_pair();
        let rx_state = TransferState::new();
        let tx_state = TransferState::new();
        rx_state.begin(term_transfer::TransferTrigger::ZmodemDownload, "dst".into(), Some(dst.clone()), false);
        tx_state.begin(term_transfer::TransferTrigger::ZmodemUpload { can_fc32: true }, "up".into(), None, false);

        // 模拟发端发 `../../evil/pwn.sh` 并带完整 CRC-32。
        tx_wire.send_bytes(encode_hex_header(ZRQINIT, [0; 4], false)).unwrap();
        let dst_c = dst.clone();
        let rx_task = tokio::spawn(async move { run_download(rx_wire, &dst_c, &rx_state).await });
        let tx_task = tokio::spawn(async move {
            let mut zr = ZReader::new(&mut tx_wire, &tx_state);
            assert_eq!(zr.read_header().await.unwrap().0.kind, ZRINIT);
            let meta = format!("../../evil/pwn.sh\0{} 0 644 0 1 {}\0", payload.len(), payload.len());
            let mut pkt = encode_bin_header(ZFILE, [0, 0, 0, 1], true);
            pkt.extend_from_slice(&encode_subpacket(meta.as_bytes(), ZCRCW, true));
            zr.wire.send_bytes(pkt).unwrap();
            assert_eq!(zr.read_header().await.unwrap().0.kind, ZRPOS);
            zr.wire.send_bytes(encode_bin_header(ZDATA, [0; 4], true)).unwrap();
            zr.wire
                .send_bytes(encode_subpacket(&payload, ZCRCE, true))
                .unwrap();
            zr.wire
                .send_bytes(encode_bin_header(ZEOF, (payload.len() as u32).to_le_bytes(), true))
                .unwrap();
            assert_eq!(zr.read_header().await.unwrap().0.kind, ZRINIT);
            zr.wire.send_bytes(encode_hex_header(ZFIN, [0; 4], false)).unwrap();
            assert_eq!(zr.read_header().await.unwrap().0.kind, ZFIN);
            zr.wire.send_bytes(b"OO".to_vec()).unwrap();
            payload
        });

        let (dl_res, orig) = tokio::join!(rx_task, tx_task);
        let (phase, _) = dl_res.unwrap().unwrap();
        assert!(matches!(phase, TransferPhase::Done { .. }));
        assert_eq!(fs::read(dst.join("pwn.sh")).unwrap(), b"existing");
        assert_eq!(fs::read(dst.join("pwn (1).sh")).unwrap(), orig.unwrap());
        let _ = fs::remove_dir_all(&base);
    }
}
