//! SQLite 存储层：用户、会话令牌哈希与乐观锁密文同步仓库。
//! 服务器只存密码的 Argon2id 哈希、会话令牌的 SHA-256 哈希和客户端发来的端到端密文，绝不接触明文主口令或同步明文。

use anyhow::{Context as _, Result};
use rusqlite::{Connection, OptionalExtension as _, TransactionBehavior, params};
use serde::{Deserialize, Serialize};
use std::{
    path::Path,
    sync::Mutex,
    time::{SystemTime, UNIX_EPOCH},
};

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

pub fn now_secs() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_secs() as i64)
}

impl Db {
    pub fn open(path: &Path) -> Result<Self> {
        if let Some(parent) = path.parent()
            && !parent.as_os_str().is_empty()
        {
            std::fs::create_dir_all(parent)
                .with_context(|| format!("无法创建数据目录：{}", parent.display()))?;
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt as _;
                let _ = std::fs::set_permissions(parent, std::fs::Permissions::from_mode(0o700));
            }
        }
        let conn = Connection::open(path)
            .with_context(|| format!("打不开 SQLite 数据库：{}", path.display()))?;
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
                ai_quota_cents INTEGER NOT NULL DEFAULT 0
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
            "#,
        )?;
        Ok(Self {
            conn: Mutex::new(conn),
        })
    }

    pub fn create_user(&self, email: &str, password_hash: &str) -> Result<Option<UserRow>> {
        let now = now_secs();
        let conn = self.conn.lock().unwrap_or_else(|e| e.into_inner());
        let res = conn.execute(
            "INSERT INTO users (email, password_hash, created_at) VALUES (?1, ?2, ?3)",
            params![email, password_hash, now],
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
        // 顺手清理过期会话，并限制单用户最多同时保活 16 个设备令牌。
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
