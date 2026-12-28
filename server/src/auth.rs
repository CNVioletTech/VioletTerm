//! 认证密码学与防暴力破解限流：
//! - 密码用 Argon2id（OWASP 推荐参数）加随机盐哈希，启动时预热假哈希消除首次不存在邮箱的时序差；
//! - 邀请码比较先做 SHA-256 再常时间比对，不泄露长度；
//! - 会话令牌为 32 字节 CSPRNG 随机值，数据库里只存 SHA-256 哈希；
//! - 限流器严格设硬上限并按周期清理，防止伪造键把内存或 CPU 打爆。

use crate::ServerLang;
use argon2::{
    Algorithm, Argon2, Params, Version,
    password_hash::{PasswordHash, PasswordHasher as _, PasswordVerifier as _, SaltString},
};
use rand::RngCore as _;
use sha2::{Digest as _, Sha256};
use std::{
    collections::{HashMap, VecDeque},
    sync::{Mutex, OnceLock},
    time::{Duration, Instant},
};
use subtle::ConstantTimeEq as _;

const MAX_RATE_BUCKETS: usize = 8_192;
const PRUNE_INTERVAL: Duration = Duration::from_secs(10);

static DUMMY_HASH: OnceLock<String> = OnceLock::new();

fn argon2_instance() -> Argon2<'static> {
    // OWASP 2024 推荐登录最低门槛：19 MiB, t=2, p=1，兼顾安全性与轻量 1C1G VPS 响应速度。
    let params = Params::new(19 * 1024, 2, 1, Some(32)).expect("valid argon2 params");
    Argon2::new(Algorithm::Argon2id, Version::V0x13, params)
}

/// 服务启动时预计算一次假哈希，避免第一个不存在邮箱登录请求跑两遍 Argon2id 暴露冷启动时序差。
pub fn init_dummy_hash() {
    let _ = DUMMY_HASH.get_or_init(|| {
        hash_password("dummy-password-for-constant-timing").expect("dummy hash")
    });
}

pub fn normalize_email(raw: &str, lang: ServerLang) -> Result<String, &'static str> {
    let email = raw.trim().to_ascii_lowercase();
    if email.len() < 5 || email.len() > 160 {
        return Err(lang.tr("邮箱格式不对", "Invalid email address"));
    }
    if email.chars().any(|c| c.is_whitespace() || c.is_control()) {
        return Err(lang.tr(
            "邮箱不能包含空格或控制字符",
            "Email cannot contain spaces or control characters",
        ));
    }
    let Some((local, domain)) = email.split_once('@') else {
        return Err(lang.tr("邮箱格式不对", "Invalid email address"));
    };
    if local.is_empty()
        || domain.is_empty()
        || domain.contains('@')
        || !domain.contains('.')
        || domain.starts_with('.')
        || domain.ends_with('.')
        || domain.contains("..")
    {
        return Err(lang.tr("邮箱格式不对", "Invalid email address"));
    }
    Ok(email)
}

pub fn validate_password(password: &str, lang: ServerLang) -> Result<(), &'static str> {
    let chars = password.chars().count();
    if chars < 8 {
        return Err(lang.tr(
            "登录密码至少需要 8 位",
            "Password must be at least 8 characters",
        ));
    }
    if password.len() > 128 {
        return Err(lang.tr(
            "登录密码不能超过 128 字节",
            "Password cannot exceed 128 bytes",
        ));
    }
    Ok(())
}

pub fn hash_password(password: &str) -> anyhow::Result<String> {
    let mut salt_bytes = [0u8; 16];
    rand::rngs::OsRng.fill_bytes(&mut salt_bytes);
    let salt = SaltString::encode_b64(&salt_bytes)
        .map_err(|err| anyhow::anyhow!("failed to encode password salt: {err}"))?;
    let hash = argon2_instance()
        .hash_password(password.as_bytes(), &salt)
        .map_err(|err| anyhow::anyhow!("failed to hash password: {err}"))?
        .to_string();
    Ok(hash)
}

pub fn verify_password(password: &str, stored_hash: Option<&str>) -> bool {
    let target = match stored_hash {
        Some(h) => h,
        None => DUMMY_HASH.get_or_init(|| {
            hash_password("dummy-password-for-constant-timing").expect("dummy hash")
        }),
    };
    let Ok(parsed) = PasswordHash::new(target) else {
        return false;
    };
    let matched = argon2_instance()
        .verify_password(password.as_bytes(), &parsed)
        .is_ok();
    stored_hash.is_some() && matched
}

/// 先哈希成定长 32 字节再常时间比对，避免长度不同短路泄露邀请码长度。
pub fn constant_time_eq(a: &str, b: &str) -> bool {
    let da = Sha256::digest(a.as_bytes());
    let db = Sha256::digest(b.as_bytes());
    da.as_slice().ct_eq(db.as_slice()).into()
}

pub fn generate_token() -> (String, String) {
    let mut bytes = [0u8; 32];
    rand::rngs::OsRng.fill_bytes(&mut bytes);
    let raw = hex_encode(&bytes);
    let hash = hash_token(&raw);
    (raw, hash)
}

pub fn hash_token(raw_token: &str) -> String {
    let digest = Sha256::digest(raw_token.as_bytes());
    hex_encode(&digest)
}

fn hex_encode(bytes: &[u8]) -> String {
    let mut out = String::with_capacity(bytes.len() * 2);
    for b in bytes {
        use std::fmt::Write as _;
        let _ = write!(&mut out, "{b:02x}");
    }
    out
}

struct LimiterState {
    buckets: HashMap<String, VecDeque<Instant>>,
    last_prune: Instant,
}

/// 带硬内存上限与周期清理的内存滑动窗口限流器：防止认证接口被爆破或伪造键打爆内存/CPU。
pub struct RateLimiter {
    window: Duration,
    max_hits: usize,
    inner: Mutex<LimiterState>,
}

impl RateLimiter {
    pub fn new(window: Duration, max_hits: usize) -> Self {
        Self {
            window,
            max_hits,
            inner: Mutex::new(LimiterState {
                buckets: HashMap::new(),
                last_prune: Instant::now(),
            }),
        }
    }

    pub fn allow(&self, key: &str) -> bool {
        let now = Instant::now();
        let mut st = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        if st.buckets.len() >= MAX_RATE_BUCKETS / 2
            && now.duration_since(st.last_prune) >= PRUNE_INTERVAL
        {
            st.last_prune = now;
            let win = self.window;
            st.buckets.retain(|_, q| {
                while q.front().is_some_and(|t| now.duration_since(*t) >= win) {
                    q.pop_front();
                }
                !q.is_empty()
            });
        }
        if !st.buckets.contains_key(key) && st.buckets.len() >= MAX_RATE_BUCKETS {
            // 极端洪水下桶满直接限流新键，绝不 OOM 或 O(N^2) 锁死全局互斥锁。
            return false;
        }
        let q = st.buckets.entry(key.to_string()).or_default();
        while q.front().is_some_and(|t| now.duration_since(*t) >= self.window) {
            q.pop_front();
        }
        if q.len() >= self.max_hits {
            return false;
        }
        q.push_back(now);
        true
    }
}
