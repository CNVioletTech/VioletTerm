//! SQLite 存储层：用户、会话令牌哈希、乐观锁密文同步仓库与云端 AI 额度/消耗明细。
//! 服务器只存密码的 Argon2id 哈希、会话令牌的 SHA-256 哈希和客户端发来的端到端密文，绝不接触明文主口令或同步明文。

use crate::{ServerLang, detect_cli_lang};
use anyhow::{Context as _, Result};
use rusqlite::{Connection, OptionalExtension as _, TransactionBehavior, params};
use serde::{Deserialize, Serialize};
use std::{
    path::Path,
    sync::Mutex,
    time::{SystemTime, UNIX_EPOCH},
};

pub const DEFAULT_AI_QUOTA: u64 = 200;
pub const MAX_AI_QUOTA: u64 = 1_000_000;

pub struct Db {
    conn: Mutex<Connection>,
}

#[derive(Clone, Debug)]
pub struct UserRow {
    pub id: i64,
    pub email: String,
    pub password_hash: String,
    pub created_at: i64,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct VaultMeta {
    pub version: u64,
    pub updated_at: i64,
    pub size_bytes: usize,
    pub includes_secrets: bool,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct VaultRecord {
    pub version: u64,
    pub salt_b64: String,
    pub kdf_params: serde_json::Value,
    pub nonce_b64: String,
    pub ciphertext_b64: String,
    pub includes_secrets: bool,
    pub updated_at: i64,
    pub client_meta: String,
}

#[derive(Clone, Debug)]
pub struct PutVaultInput {
    pub base_version: u64,
    pub force: bool,
    pub salt_b64: String,
    pub kdf_params_json: String,
    pub nonce_b64: String,
    pub ciphertext_b64: String,
    pub includes_secrets: bool,
    pub client_meta: String,
}

pub enum PutVaultResult {
    Saved(VaultMeta),
    Conflict(Option<VaultRecord>),
}

#[derive(Clone, Copy, Debug, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct AiQuotaSnapshot {
    pub quota_limit: u64,
    pub quota_used: u64,
    pub quota_remaining: u64,
    pub tokens_used: u64,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct AiUsageRow {
    pub id: i64,
    pub model: String,
    pub prompt_tokens: u64,
    pub completion_tokens: u64,
    pub total_tokens: u64,
    pub quota_cost: u64,
    pub created_at: i64,
}

#[derive(Clone, Debug)]
pub struct UserQuotaSummary {
    pub email: String,
    pub quota_limit: u64,
    pub quota_used: u64,
    pub quota_remaining: u64,
    pub tokens_used: u64,
}

pub fn now_secs() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_secs() as i64)
}

fn ensure_column(conn: &Connection, table: &str, column: &str, definition: &str) -> Result<()> {
    let mut stmt = conn.prepare(&format!("PRAGMA table_info({table})"))?;
    let mut rows = stmt.query([])?;
    while let Some(row) = rows.next()? {
        let name: String = row.get(1)?;
        if name.eq_ignore_ascii_case(column) {
            return Ok(());
        }
    }
    drop(rows);
    drop(stmt);
    conn.execute(&format!("ALTER TABLE {table} ADD COLUMN {column} {definition}"), [])?;
    Ok(())
}

impl Db {
    pub fn open(path: &Path) -> Result<Self> {
        let lang = detect_cli_lang();
        if let Some(parent) = path.parent()
            && !parent.as_os_str().is_empty()
        {
            std::fs::create_dir_all(parent).with_context(|| match lang {
                ServerLang::Zh => format!("无法创建数据目录：{}", parent.display()),
                ServerLang::En => format!("Failed to create data directory: {}", parent.display()),
            })?;
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt as _;
                let _ = std::fs::set_permissions(parent, std::fs::Permissions::from_mode(0o700));
            }
        }
        let conn = Connection::open(path).with_context(|| match lang {
            ServerLang::Zh => format!("打不开 SQLite 数据库：{}", path.display()),
            ServerLang::En => format!("Failed to open SQLite database: {}", path.display()),
        })?;
        conn.pragma_update(None, "journal_mode", "WAL")?;
        conn.pragma_update(None, "foreign_keys", "ON")?;
        conn.pragma_update(None, "busy_timeout", 5000)?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            for suffix in ["", "-wal", "-shm"] {
                let p = if suffix.is_empty() {
                    path.to_path_buf()
                } else {
                    let mut os = path.as_os_str().to_os_string();
                    os.push(suffix);
                    std::path::PathBuf::from(os)
                };
                if p.exists() {
                    let _ = std::fs::set_permissions(&p, std::fs::Permissions::from_mode(0o600));
                }
            }
        }
        conn.execute_batch(
            r#"
            CREATE TABLE IF NOT EXISTS users (
                id INTEGER PRIMARY KEY AUTOINCREMENT,
                email TEXT NOT NULL UNIQUE COLLATE NOCASE,
                password_hash TEXT NOT NULL,
                created_at INTEGER NOT NULL,
                ai_quota_cents INTEGER NOT NULL DEFAULT 0,
                ai_quota_limit INTEGER NOT NULL DEFAULT 200,
                ai_quota_used INTEGER NOT NULL DEFAULT 0,
                ai_tokens_used INTEGER NOT NULL DEFAULT 0
            );
            CREATE TABLE IF NOT EXISTS sessions (
                token_hash TEXT PRIMARY KEY,
                user_id INTEGER NOT NULL REFERENCES users(id) ON DELETE CASCADE,
                created_at INTEGER NOT NULL,
                expires_at INTEGER NOT NULL
            );
            CREATE INDEX IF NOT EXISTS idx_sessions_user ON sessions(user_id);
            CREATE INDEX IF NOT EXISTS idx_sessions_exp ON sessions(expires_at);
            CREATE TABLE IF NOT EXISTS vaults (
                user_id INTEGER PRIMARY KEY REFERENCES users(id) ON DELETE CASCADE,
                version INTEGER NOT NULL,
                salt_b64 TEXT NOT NULL,
                kdf_params TEXT NOT NULL,
                nonce_b64 TEXT NOT NULL,
                ciphertext_b64 TEXT NOT NULL,
                includes_secrets INTEGER NOT NULL DEFAULT 0,
                updated_at INTEGER NOT NULL,
                client_meta TEXT NOT NULL DEFAULT ''
            );
            CREATE TABLE IF NOT EXISTS ai_usage (
                id INTEGER PRIMARY KEY AUTOINCREMENT,
                user_id INTEGER NOT NULL REFERENCES users(id) ON DELETE CASCADE,
                model TEXT NOT NULL,
                prompt_tokens INTEGER NOT NULL DEFAULT 0,
                completion_tokens INTEGER NOT NULL DEFAULT 0,
                total_tokens INTEGER NOT NULL DEFAULT 0,
                quota_cost INTEGER NOT NULL DEFAULT 1,
                created_at INTEGER NOT NULL
            );
            CREATE INDEX IF NOT EXISTS idx_ai_usage_user ON ai_usage(user_id, id DESC);
            "#,
        )?;
        // 兼容第三批已建好的旧库，幂等补齐云端 AI 额度列。
        ensure_column(&conn, "users", "ai_quota_limit", "INTEGER NOT NULL DEFAULT 200")?;
        ensure_column(&conn, "users", "ai_quota_used", "INTEGER NOT NULL DEFAULT 0")?;
        ensure_column(&conn, "users", "ai_tokens_used", "INTEGER NOT NULL DEFAULT 0")?;
        Ok(Self {
            conn: Mutex::new(conn),
        })
    }

    pub fn create_user(
        &self,
        email: &str,
        password_hash: &str,
        default_quota: u64,
    ) -> Result<Option<UserRow>> {
        let now = now_secs();
        let quota_limit = default_quota.min(MAX_AI_QUOTA) as i64;
        let conn = self.conn.lock().unwrap_or_else(|e| e.into_inner());
        let res = conn.execute(
            "INSERT INTO users (email, password_hash, created_at, ai_quota_limit) VALUES (?1, ?2, ?3, ?4)",
            params![email, password_hash, now, quota_limit],
        );
        match res {
            Ok(_) => {
                let id = conn.last_insert_rowid();
                Ok(Some(UserRow {
                    id,
                    email: email.to_string(),
                    password_hash: password_hash.to_string(),
                    created_at: now,
                }))
            }
            Err(rusqlite::Error::SqliteFailure(err, _))
                if err.code == rusqlite::ErrorCode::ConstraintViolation =>
            {
                Ok(None)
            }
            Err(err) => Err(err.into()),
        }
    }

    pub fn find_user_by_email(&self, email: &str) -> Result<Option<UserRow>> {
        let conn = self.conn.lock().unwrap_or_else(|e| e.into_inner());
        conn.query_row(
            "SELECT id, email, password_hash, created_at FROM users WHERE email = ?1",
            params![email],
            |row| {
                Ok(UserRow {
                    id: row.get(0)?,
                    email: row.get(1)?,
                    password_hash: row.get(2)?,
                    created_at: row.get(3)?,
                })
            },
        )
        .optional()
        .map_err(Into::into)
    }

    pub fn create_session(&self, user_id: i64, token_hash: &str, ttl_secs: i64) -> Result<i64> {
        let now = now_secs();
        let expires_at = now.saturating_add(ttl_secs);
        let conn = self.conn.lock().unwrap_or_else(|e| e.into_inner());
        let _ = conn.execute("DELETE FROM sessions WHERE expires_at <= ?1", params![now]);
        conn.execute(
            "INSERT INTO sessions (token_hash, user_id, created_at, expires_at) VALUES (?1, ?2, ?3, ?4)",
            params![token_hash, user_id, now, expires_at],
        )?;
        let _ = conn.execute(
            "DELETE FROM sessions WHERE user_id = ?1 AND token_hash NOT IN (
                SELECT token_hash FROM sessions WHERE user_id = ?1 ORDER BY created_at DESC, rowid DESC LIMIT 16
             )",
            params![user_id],
        );
        Ok(expires_at)
    }

    pub fn verify_session(&self, token_hash: &str) -> Result<Option<UserRow>> {
        let now = now_secs();
        let conn = self.conn.lock().unwrap_or_else(|e| e.into_inner());
        conn.query_row(
            "SELECT u.id, u.email, u.password_hash, u.created_at
             FROM sessions s
             JOIN users u ON u.id = s.user_id
             WHERE s.token_hash = ?1 AND s.expires_at > ?2",
            params![token_hash, now],
            |row| {
                Ok(UserRow {
                    id: row.get(0)?,
                    email: row.get(1)?,
                    password_hash: row.get(2)?,
                    created_at: row.get(3)?,
                })
            },
        )
        .optional()
        .map_err(Into::into)
    }

    pub fn delete_session(&self, token_hash: &str) -> Result<()> {
        let conn = self.conn.lock().unwrap_or_else(|e| e.into_inner());
        conn.execute("DELETE FROM sessions WHERE token_hash = ?1", params![token_hash])?;
        Ok(())
    }

    pub fn get_vault_meta(&self, user_id: i64) -> Result<Option<VaultMeta>> {
        let conn = self.conn.lock().unwrap_or_else(|e| e.into_inner());
        conn.query_row(
            "SELECT version, updated_at, length(ciphertext_b64), includes_secrets
             FROM vaults WHERE user_id = ?1",
            params![user_id],
            |row| {
                let version: i64 = row.get(0)?;
                let updated_at: i64 = row.get(1)?;
                let b64_len: i64 = row.get(2)?;
                let inc: i64 = row.get(3)?;
                Ok(VaultMeta {
                    version: version.max(0) as u64,
                    updated_at,
                    size_bytes: ((b64_len.max(0) as usize) * 3) / 4,
                    includes_secrets: inc != 0,
                })
            },
        )
        .optional()
        .map_err(Into::into)
    }

    pub fn get_vault(&self, user_id: i64) -> Result<Option<VaultRecord>> {
        let conn = self.conn.lock().unwrap_or_else(|e| e.into_inner());
        read_vault_in(&conn, user_id)
    }

    /// 原子乐观锁写入密文仓库：版本对不上且未设 force 时直接返回最新云端密文，供客户端弹出冲突处理。
    pub fn put_vault(&self, user_id: i64, input: PutVaultInput) -> Result<PutVaultResult> {
        let now = now_secs();
        let mut conn = self.conn.lock().unwrap_or_else(|e| e.into_inner());
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let existing = read_vault_in(&tx, user_id)?;
        let size_bytes = (input.ciphertext_b64.len() * 3) / 4;
        let inc_i = i64::from(input.includes_secrets);

        match existing {
            None => {
                if !input.force && input.base_version != 0 {
                    tx.commit()?;
                    return Ok(PutVaultResult::Conflict(None));
                }
                tx.execute(
                    "INSERT INTO vaults
                     (user_id, version, salt_b64, kdf_params, nonce_b64, ciphertext_b64, includes_secrets, updated_at, client_meta)
                     VALUES (?1, 1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
                    params![
                        user_id,
                        input.salt_b64,
                        input.kdf_params_json,
                        input.nonce_b64,
                        input.ciphertext_b64,
                        inc_i,
                        now,
                        input.client_meta
                    ],
                )?;
                tx.commit()?;
                Ok(PutVaultResult::Saved(VaultMeta {
                    version: 1,
                    updated_at: now,
                    size_bytes,
                    includes_secrets: input.includes_secrets,
                }))
            }
            Some(current) => {
                if !input.force && input.base_version != current.version {
                    tx.commit()?;
                    return Ok(PutVaultResult::Conflict(Some(current)));
                }
                let next_ver = current.version.saturating_add(1);
                tx.execute(
                    "UPDATE vaults
                     SET version = ?2, salt_b64 = ?3, kdf_params = ?4, nonce_b64 = ?5,
                         ciphertext_b64 = ?6, includes_secrets = ?7, updated_at = ?8, client_meta = ?9
                     WHERE user_id = ?1",
                    params![
                        user_id,
                        next_ver as i64,
                        input.salt_b64,
                        input.kdf_params_json,
                        input.nonce_b64,
                        input.ciphertext_b64,
                        inc_i,
                        now,
                        input.client_meta
                    ],
                )?;
                tx.commit()?;
                Ok(PutVaultResult::Saved(VaultMeta {
                    version: next_ver,
                    updated_at: now,
                    size_bytes,
                    includes_secrets: input.includes_secrets,
                }))
            }
        }
    }

    // ────────────────────────── 云端 AI 额度与消耗明细 ──────────────────────────

    pub fn get_ai_quota(&self, user_id: i64) -> Result<AiQuotaSnapshot> {
        let conn = self.conn.lock().unwrap_or_else(|e| e.into_inner());
        read_quota_in(&conn, user_id)
    }

    pub fn list_ai_usage(&self, user_id: i64, limit: usize) -> Result<Vec<AiUsageRow>> {
        let conn = self.conn.lock().unwrap_or_else(|e| e.into_inner());
        let mut stmt = conn.prepare(
            "SELECT id, model, prompt_tokens, completion_tokens, total_tokens, quota_cost, created_at
             FROM ai_usage WHERE user_id = ?1 ORDER BY id DESC LIMIT ?2",
        )?;
        let rows = stmt.query_map(params![user_id, limit.min(50) as i64], |row| {
            Ok(AiUsageRow {
                id: row.get(0)?,
                model: row.get(1)?,
                prompt_tokens: row.get::<_, i64>(2)?.max(0) as u64,
                completion_tokens: row.get::<_, i64>(3)?.max(0) as u64,
                total_tokens: row.get::<_, i64>(4)?.max(0) as u64,
                quota_cost: row.get::<_, i64>(5)?.max(0) as u64,
                created_at: row.get(6)?,
            })
        })?;
        let mut out = Vec::new();
        for r in rows {
            out.push(r?);
        }
        Ok(out)
    }

    /// 原子预扣 1 次 AI 额度：成功返回 `Ok(Ok(after))`，额度耗尽返回 `Ok(Err(current))`。
    pub fn reserve_ai_quota(&self, user_id: i64) -> Result<std::result::Result<AiQuotaSnapshot, AiQuotaSnapshot>> {
        let mut conn = self.conn.lock().unwrap_or_else(|e| e.into_inner());
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let cur = read_quota_in(&tx, user_id)?;
        if cur.quota_used >= cur.quota_limit {
            tx.commit()?;
            return Ok(Err(cur));
        }
        tx.execute(
            "UPDATE users SET ai_quota_used = ai_quota_used + 1 WHERE id = ?1",
            params![user_id],
        )?;
        let after = read_quota_in(&tx, user_id)?;
        tx.commit()?;
        Ok(Ok(after))
    }

    /// 上游失败或未输出正文时退还预扣的 1 次额度。
    pub fn refund_ai_quota(&self, user_id: i64) -> Result<AiQuotaSnapshot> {
        let mut conn = self.conn.lock().unwrap_or_else(|e| e.into_inner());
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        tx.execute(
            "UPDATE users SET ai_quota_used = MAX(0, ai_quota_used - 1) WHERE id = ?1",
            params![user_id],
        )?;
        let after = read_quota_in(&tx, user_id)?;
        tx.commit()?;
        Ok(after)
    }

    /// 记录一次成功完成的 AI 请求消耗并保留最近 50 条明细。
    pub fn record_ai_usage(
        &self,
        user_id: i64,
        model: &str,
        prompt_tokens: u64,
        completion_tokens: u64,
        total_tokens: u64,
    ) -> Result<AiQuotaSnapshot> {
        const MAX_REQ_TOKENS: u64 = 100_000_000;
        let pt = prompt_tokens.min(MAX_REQ_TOKENS);
        let ct = completion_tokens.min(MAX_REQ_TOKENS);
        let tt = total_tokens.min(MAX_REQ_TOKENS);
        let now = now_secs();
        let mut conn = self.conn.lock().unwrap_or_else(|e| e.into_inner());
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let cur_tokens: i64 = tx.query_row(
            "SELECT ai_tokens_used FROM users WHERE id = ?1",
            params![user_id],
            |r| r.get(0),
        )?;
        let next_tokens = (cur_tokens.max(0) as u64)
            .saturating_add(tt)
            .min(i64::MAX as u64) as i64;
        tx.execute(
            "UPDATE users SET ai_tokens_used = ?2 WHERE id = ?1",
            params![user_id, next_tokens],
        )?;
        tx.execute(
            "INSERT INTO ai_usage (user_id, model, prompt_tokens, completion_tokens, total_tokens, quota_cost, created_at)
             VALUES (?1, ?2, ?3, ?4, ?5, 1, ?6)",
            params![user_id, model, pt as i64, ct as i64, tt as i64, now],
        )?;
        let _ = tx.execute(
            "DELETE FROM ai_usage WHERE user_id = ?1 AND id NOT IN (
                SELECT id FROM ai_usage WHERE user_id = ?1 ORDER BY id DESC LIMIT 50
             )",
            params![user_id],
        );
        let snap = read_quota_in(&tx, user_id)?;
        tx.commit()?;
        Ok(snap)
    }

    // ────────────────────────── 管理员 CLI 额度操作 ──────────────────────────

    pub fn list_all_quotas(&self) -> Result<Vec<UserQuotaSummary>> {
        let conn = self.conn.lock().unwrap_or_else(|e| e.into_inner());
        let mut stmt = conn.prepare(
            "SELECT email, ai_quota_limit, ai_quota_used, ai_tokens_used FROM users ORDER BY id ASC",
        )?;
        let rows = stmt.query_map([], |row| {
            let limit = row.get::<_, i64>(1)?.max(0) as u64;
            let used = row.get::<_, i64>(2)?.max(0) as u64;
            let tokens = row.get::<_, i64>(3)?.max(0) as u64;
            Ok(UserQuotaSummary {
                email: row.get(0)?,
                quota_limit: limit,
                quota_used: used,
                quota_remaining: limit.saturating_sub(used),
                tokens_used: tokens,
            })
        })?;
        let mut out = Vec::new();
        for r in rows {
            out.push(r?);
        }
        Ok(out)
    }

    pub fn set_user_quota(&self, email: &str, new_limit: u64) -> Result<Option<AiQuotaSnapshot>> {
        let limit = new_limit.min(MAX_AI_QUOTA) as i64;
        let mut conn = self.conn.lock().unwrap_or_else(|e| e.into_inner());
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let changed = tx.execute(
            "UPDATE users SET ai_quota_limit = ?2 WHERE email = ?1",
            params![email.trim().to_ascii_lowercase(), limit],
        )?;
        if changed == 0 {
            tx.commit()?;
            return Ok(None);
        }
        let uid: i64 = tx.query_row(
            "SELECT id FROM users WHERE email = ?1",
            params![email.trim().to_ascii_lowercase()],
            |r| r.get(0),
        )?;
        let snap = read_quota_in(&tx, uid)?;
        tx.commit()?;
        Ok(Some(snap))
    }

    pub fn add_user_quota(&self, email: &str, delta: i64) -> Result<Option<AiQuotaSnapshot>> {
        let mut conn = self.conn.lock().unwrap_or_else(|e| e.into_inner());
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let uid_opt: Option<(i64, i64)> = tx
            .query_row(
                "SELECT id, ai_quota_limit FROM users WHERE email = ?1",
                params![email.trim().to_ascii_lowercase()],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .optional()?;
        let Some((uid, cur_limit)) = uid_opt else {
            tx.commit()?;
            return Ok(None);
        };
        let next = cur_limit.saturating_add(delta).clamp(0, MAX_AI_QUOTA as i64);
        tx.execute(
            "UPDATE users SET ai_quota_limit = ?2 WHERE id = ?1",
            params![uid, next],
        )?;
        let snap = read_quota_in(&tx, uid)?;
        tx.commit()?;
        Ok(Some(snap))
    }

    pub fn reset_user_quota_used(&self, email: &str) -> Result<Option<AiQuotaSnapshot>> {
        let mut conn = self.conn.lock().unwrap_or_else(|e| e.into_inner());
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let changed = tx.execute(
            "UPDATE users SET ai_quota_used = 0 WHERE email = ?1",
            params![email.trim().to_ascii_lowercase()],
        )?;
        if changed == 0 {
            tx.commit()?;
            return Ok(None);
        }
        let uid: i64 = tx.query_row(
            "SELECT id FROM users WHERE email = ?1",
            params![email.trim().to_ascii_lowercase()],
            |r| r.get(0),
        )?;
        let snap = read_quota_in(&tx, uid)?;
        tx.commit()?;
        Ok(Some(snap))
    }
}

fn read_quota_in(conn: &Connection, user_id: i64) -> Result<AiQuotaSnapshot> {
    conn.query_row(
        "SELECT ai_quota_limit, ai_quota_used, ai_tokens_used FROM users WHERE id = ?1",
        params![user_id],
        |row| {
            let limit = row.get::<_, i64>(0)?.max(0) as u64;
            let used = row.get::<_, i64>(1)?.max(0) as u64;
            let tokens = row.get::<_, i64>(2)?.max(0) as u64;
            Ok(AiQuotaSnapshot {
                quota_limit: limit,
                quota_used: used,
                quota_remaining: limit.saturating_sub(used),
                tokens_used: tokens,
            })
        },
    )
    .map_err(Into::into)
}

fn read_vault_in(conn: &Connection, user_id: i64) -> Result<Option<VaultRecord>> {
    conn.query_row(
        "SELECT version, salt_b64, kdf_params, nonce_b64, ciphertext_b64, includes_secrets, updated_at, client_meta
         FROM vaults WHERE user_id = ?1",
        params![user_id],
        |row| {
            let version: i64 = row.get(0)?;
            let salt_b64: String = row.get(1)?;
            let kdf_str: String = row.get(2)?;
            let nonce_b64: String = row.get(3)?;
            let ciphertext_b64: String = row.get(4)?;
            let inc: i64 = row.get(5)?;
            let updated_at: i64 = row.get(6)?;
            let client_meta: String = row.get(7)?;
            let kdf_params = serde_json::from_str(&kdf_str).unwrap_or(serde_json::Value::Null);
            Ok(VaultRecord {
                version: version.max(0) as u64,
                salt_b64,
                kdf_params,
                nonce_b64,
                ciphertext_b64,
                includes_secrets: inc != 0,
                updated_at,
                client_meta,
            })
        },
    )
    .optional()
    .map_err(Into::into)
}
