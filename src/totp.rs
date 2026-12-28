//! RFC 6238（TOTP）与 RFC 4226（HOTP 动态截断）纯 Rust 实现。
//! 直接复用 `ring::hmac` 与 `zeroize::Zeroizing`，零新增第三方依赖。
//! 支持原始 Base32 密钥与标准 `otpauth://totp/` URI；原始密钥仅保存在系统钥匙串里，绝不落明文配置盘。

use crate::i18n::{self, Lang};
use ring::hmac;
use std::time::{SystemTime, UNIX_EPOCH};
use zeroize::Zeroizing;

const MAX_SECRET_BYTES: usize = 128;
const MAX_INPUT_LEN: usize = 2048;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TotpAlg {
    Sha1,
    Sha256,
    Sha512,
}

impl TotpAlg {
    fn as_str(self) -> &'static str {
        match self {
            Self::Sha1 => "SHA1",
            Self::Sha256 => "SHA256",
            Self::Sha512 => "SHA512",
        }
    }

    fn parse(raw: &str) -> Result<Self, String> {
        match raw.trim().to_ascii_uppercase().as_str() {
            "" | "SHA1" | "SHA-1" => Ok(Self::Sha1),
            "SHA256" | "SHA-256" => Ok(Self::Sha256),
            "SHA512" | "SHA-512" => Ok(Self::Sha512),
            other => Err(match i18n::live() {
                Lang::ZhCn => format!("不支持的 TOTP 摘要算法：{other}（仅支持 SHA1 / SHA256 / SHA512）"),
                Lang::En => format!("Unsupported TOTP algorithm: {other} (use SHA1 / SHA256 / SHA512)"),
            }),
        }
    }
}

struct ParsedTotp {
    key: Zeroizing<Vec<u8>>,
    secret_b32: Zeroizing<String>,
    digits: u32,
    period: u64,
    alg: TotpAlg,
    from_uri: bool,
}

fn b32_value(byte: u8) -> Option<u8> {
    match byte.to_ascii_uppercase() {
        b'A'..=b'Z' => Some(byte.to_ascii_uppercase() - b'A'),
        b'2'..=b'7' => Some(byte - b'2' + 26),
        _ => None,
    }
}

fn decode_base32(raw: &str) -> Result<(Zeroizing<Vec<u8>>, Zeroizing<String>), String> {
    if raw.len() > MAX_INPUT_LEN {
        return Err(i18n::tr(
            "TOTP 密钥过长（最多 2048 字符）",
            "TOTP secret is too long (max 2048 characters)",
        )
        .into());
    }
    let mut clean = Zeroizing::new(String::with_capacity(raw.len()));
    let mut seen_pad = false;
    for ch in raw.chars() {
        if matches!(ch, ' ' | '\t' | '\r' | '\n' | '-') {
            continue;
        }
        if ch == '=' {
            seen_pad = true;
            continue;
        }
        if seen_pad {
            return Err(i18n::tr(
                "TOTP 密钥格式不对（填充符 = 只能出现在末尾）",
                "Invalid TOTP secret format ('=' padding may only appear at the end)",
            )
            .into());
        }
        if !ch.is_ascii() || b32_value(ch as u8).is_none() {
            return Err(i18n::tr(
                "TOTP 密钥只能包含 Base32 字符（A-Z、2-7）",
                "TOTP secret must contain only Base32 characters (A-Z, 2-7)",
            )
            .into());
        }
        clean.push(ch.to_ascii_uppercase());
    }
    if clean.is_empty() {
        return Err(i18n::tr("TOTP 密钥不能为空", "TOTP secret cannot be empty").into());
    }
    let mut out = Zeroizing::new(Vec::with_capacity(clean.len() * 5 / 8));
    let mut acc: u32 = 0;
    let mut bits: u8 = 0;
    for b in clean.bytes() {
        let Some(val) = b32_value(b) else {
            return Err(i18n::tr("TOTP 密钥格式不对", "Invalid TOTP secret format").into());
        };
        acc = (acc << 5) | val as u32;
        bits += 5;
        if bits >= 8 {
            bits -= 8;
            out.push(((acc >> bits) & 0xff) as u8);
            if out.len() > MAX_SECRET_BYTES {
                return Err(i18n::tr(
                    "TOTP 密钥长度超出上限（最多 128 字节）",
                    "TOTP secret exceeds maximum size (128 bytes)",
                )
                .into());
            }
        }
    }
    if out.is_empty() {
        return Err(i18n::tr("TOTP 密钥太短，无法解码", "TOTP secret is too short").into());
    }
    Ok((out, clean))
}

fn parse_totp(raw: &str) -> Result<ParsedTotp, String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err(i18n::tr("TOTP 密钥不能为空", "TOTP secret cannot be empty").into());
    }
    if trimmed.len() > MAX_INPUT_LEN {
        return Err(i18n::tr(
            "TOTP 密钥或链接过长（最多 2048 字符）",
            "TOTP secret or URI is too long (max 2048 characters)",
        )
        .into());
    }
    if trimmed
        .get(..10)
        .is_some_and(|prefix| prefix.eq_ignore_ascii_case("otpauth://"))
    {
        if trimmed.eq_ignore_ascii_case("otpauth://hotp")
            || trimmed
                .get(..15)
                .is_some_and(|prefix| prefix.eq_ignore_ascii_case("otpauth://hotp/"))
        {
            return Err(i18n::tr(
                "仅支持基于时间的 TOTP 密钥，不支持计数器 HOTP",
                "Only time-based TOTP secrets are supported (HOTP is not supported)",
            )
            .into());
        }
        let parsed = reqwest::Url::parse(trimmed).map_err(|_| {
            i18n::tr("otpauth:// 链接格式不正确", "Invalid otpauth:// URI format").to_string()
        })?;
        if parsed.scheme() != "otpauth" || parsed.host_str() != Some("totp") {
            return Err(i18n::tr(
                "仅支持 otpauth://totp/ 格式的动态口令链接",
                "Only otpauth://totp/ URIs are supported",
            )
            .into());
        }
        let mut secret: Option<Zeroizing<String>> = None;
        let mut digits: u32 = 6;
        let mut period: u64 = 30;
        let mut alg = TotpAlg::Sha1;
        for (k, v) in parsed.query_pairs() {
            match k.to_ascii_lowercase().as_str() {
                "secret" => secret = Some(Zeroizing::new(v.into_owned())),
                "digits" => {
                    let d = v.trim().parse::<u32>().map_err(|_| {
                        i18n::tr("TOTP 位数必须为 6 到 8 之间的数字", "TOTP digits must be between 6 and 8").to_string()
                    })?;
                    if !(6..=8).contains(&d) {
                        return Err(i18n::tr(
                            "TOTP 位数必须为 6 到 8 之间的数字",
                            "TOTP digits must be between 6 and 8",
                        )
                        .into());
                    }
                    digits = d;
                }
                "period" => {
                    let p = v.trim().parse::<u64>().map_err(|_| {
                        i18n::tr("TOTP 周期必须为 15 到 120 秒", "TOTP period must be between 15 and 120 seconds").to_string()
                    })?;
                    if !(15..=120).contains(&p) {
                        return Err(i18n::tr(
                            "TOTP 周期必须为 15 到 120 秒",
                            "TOTP period must be between 15 and 120 seconds",
                        )
                        .into());
                    }
                    period = p;
                }
                "algorithm" => alg = TotpAlg::parse(&v)?,
                _ => {}
            }
        }
        let Some(secret_raw) = secret else {
            return Err(i18n::tr(
                "otpauth:// 链接里缺少 secret 参数",
                "otpauth:// URI is missing the secret parameter",
            )
            .into());
        };
        let (key, secret_b32) = decode_base32(&secret_raw)?;
        return Ok(ParsedTotp {
            key,
            secret_b32,
            digits,
            period,
            alg,
            from_uri: true,
        });
    }
    let (key, secret_b32) = decode_base32(trimmed)?;
    Ok(ParsedTotp {
        key,
        secret_b32,
        digits: 6,
        period: 30,
        alg: TotpAlg::Sha1,
        from_uri: false,
    })
}

/// 校验并规范化用户输入的 Base32 密钥或 `otpauth://totp/` 链接，结果可直接写入系统钥匙串。
pub fn validate_and_normalize(raw: &str) -> Result<String, String> {
    let parsed = parse_totp(raw)?;
    if !parsed.from_uri || (parsed.digits == 6 && parsed.period == 30 && parsed.alg == TotpAlg::Sha1)
    {
        return Ok(parsed.secret_b32.to_string());
    }
    Ok(format!(
        "otpauth://totp/?secret={}&digits={}&period={}&algorithm={}",
        parsed.secret_b32.as_str(),
        parsed.digits,
        parsed.period,
        parsed.alg.as_str()
    ))
}

/// 按指定 Unix 时间戳（秒）计算动态验证码及当前时间窗剩余秒数。
pub fn generate_at(raw_secret: &str, unix_secs: u64) -> Result<(String, u64), String> {
    let parsed = parse_totp(raw_secret)?;
    let counter = unix_secs / parsed.period;
    let remaining = parsed.period - (unix_secs % parsed.period);
    let msg = counter.to_be_bytes();
    let algo = match parsed.alg {
        TotpAlg::Sha1 => hmac::HMAC_SHA1_FOR_LEGACY_USE_ONLY,
        TotpAlg::Sha256 => hmac::HMAC_SHA256,
        TotpAlg::Sha512 => hmac::HMAC_SHA512,
    };
    let key = hmac::Key::new(algo, &parsed.key);
    let tag = hmac::sign(&key, &msg);
    let bytes = tag.as_ref();
    let offset = (bytes[bytes.len() - 1] & 0x0f) as usize;
    let bin = ((bytes[offset] as u32 & 0x7f) << 24)
        | ((bytes[offset + 1] as u32) << 16)
        | ((bytes[offset + 2] as u32) << 8)
        | (bytes[offset + 3] as u32);
    let modulo = 10u32.pow(parsed.digits);
    let code = format!("{:0width$}", bin % modulo, width = parsed.digits as usize);
    Ok((code, remaining))
}

/// 按本机当前系统时间计算动态验证码及剩余秒数。
pub fn generate_now(raw_secret: &str) -> Result<(String, u64), String> {
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_secs());
    generate_at(raw_secret, now)
}

/// 把 6 位验证码格式化为 `482 915` 便于肉眼核对（其它位数原样返回）。
#[cfg(test)]
pub fn format_display_code(code: &str) -> String {
    if code.len() == 6 && code.bytes().all(|b| b.is_ascii_digit()) {
        format!("{} {}", &code[..3], &code[3..])
    } else {
        code.to_string()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rfc6238_test_vectors_sha1_sha256_sha512() {
        // RFC 6238 Appendix B: ASCII "12345678901234567890" Base32
        let sha1_secret = "GEZDGNBVGY3TQOJQGEZDGNBVGY3TQOJQ";
        assert_eq!(
            generate_at(
                &format!("otpauth://totp/demo?secret={sha1_secret}&digits=8&algorithm=SHA1"),
                59
            )
            .unwrap(),
            ("94287082".into(), 1)
        );
        assert_eq!(
            generate_at(
                &format!("otpauth://totp/demo?secret={sha1_secret}&digits=8&algorithm=SHA1"),
                1_111_111_109
            )
            .unwrap()
            .0,
            "07081804"
        );
        assert_eq!(
            generate_at(
                &format!("otpauth://totp/demo?secret={sha1_secret}&digits=8&algorithm=SHA1"),
                1_234_567_890
            )
            .unwrap()
            .0,
            "89005924"
        );
        assert_eq!(
            generate_at(
                &format!("otpauth://totp/demo?secret={sha1_secret}&digits=8&algorithm=SHA1"),
                2_000_000_000
            )
            .unwrap()
            .0,
            "69279037"
        );

        // RFC 6238 SHA256 (32 bytes = "12345678901234567890123456789012")
        let sha256_secret = "GEZDGNBVGY3TQOJQGEZDGNBVGY3TQOJQGEZDGNBVGY3TQOJQGEZA";
        assert_eq!(
            generate_at(
                &format!("otpauth://totp/demo?secret={sha256_secret}&digits=8&algorithm=SHA256"),
                59
            )
            .unwrap()
            .0,
            "46119246"
        );

        // RFC 6238 SHA512 (64 bytes)
        let sha512_secret = "GEZDGNBVGY3TQOJQGEZDGNBVGY3TQOJQGEZDGNBVGY3TQOJQGEZDGNBVGY3TQOJQGEZDGNBVGY3TQOJQGEZDGNBVGY3TQOJQGEZDGNA";
        assert_eq!(
            generate_at(
                &format!("otpauth://totp/demo?secret={sha512_secret}&digits=8&algorithm=SHA512"),
                59
            )
            .unwrap()
            .0,
            "90693936"
        );
    }

    #[test]
    fn normalizes_spaced_base32_and_rejects_invalid_or_hotp() {
        assert_eq!(
            validate_and_normalize("jbsw y3dp-ehpk 3pxp==").unwrap(),
            "JBSWY3DPEHPK3PXP"
        );
        assert_eq!(
            validate_and_normalize("otpauth://totp/Ops:ops@example.com?secret=jbswy3dpehpk3pxp&issuer=Ops").unwrap(),
            "JBSWY3DPEHPK3PXP"
        );
        let uri = validate_and_normalize(
            "otpauth://totp/Ops?secret=jbswy3dpehpk3pxp&digits=8&period=60&algorithm=sha256",
        )
        .unwrap();
        assert_eq!(
            uri,
            "otpauth://totp/?secret=JBSWY3DPEHPK3PXP&digits=8&period=60&algorithm=SHA256"
        );
        assert!(validate_and_normalize("").is_err());
        assert!(validate_and_normalize("not-base32!0189").is_err());
        assert!(validate_and_normalize("JBSW=Y3DPEHPK3PXP").is_err());
        assert!(validate_and_normalize(&"A".repeat(2049)).is_err());
        assert!(validate_and_normalize("otpauth://hotp/a?secret=JBSWY3DPEHPK3PXP").is_err());
        assert!(validate_and_normalize("otpauth://totp/a?secret=JBSWY3DPEHPK3PXP&digits=4").is_err());
        assert!(validate_and_normalize("otpauth://totp/a?secret=JBSWY3DPEHPK3PXP&period=5").is_err());
        assert_eq!(format_display_code("482915"), "482 915");
    }
}
