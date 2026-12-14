use crate::sanitize::{sanitize_error_detail, sanitize_filename, sanitize_web_url};
use rusqlite::{params, Connection};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use sha2::{Digest, Sha256};
use std::collections::HashMap;
use std::path::Path;
use std::sync::Mutex;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

/// 完整对话/快照持久化模式（默认 memory_only，绝不隐式落盘明文快照）
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SnapshotMode {
    #[default]
    MemoryOnly,
    EphemeralSqlite,
    Disabled,
}

#[derive(Debug, Clone)]
pub struct StorageConfig {
    pub sqlite_path: String,
    pub snapshot_mode: SnapshotMode,
    pub snapshot_ttl_secs: u64,
    pub hash_session_ids_in_db: bool,
}

impl Default for StorageConfig {
    fn default() -> Self {
        Self {
            sqlite_path: "./data/webbridge.db".into(),
            snapshot_mode: SnapshotMode::MemoryOnly,
            snapshot_ttl_secs: 86_400,
            hash_session_ids_in_db: false,
        }
    }
}

#[derive(Debug, Clone)]
pub struct TurnAuditRecord {
    pub request_id: String,
    pub idempotency_key: Option<String>,
    pub session_id: Option<String>,
    pub tab_id: Option<String>,
    pub protocol: String,
    pub route_target: String,
    pub diff_kind: Option<String>,
    pub token_accuracy: String,
    pub input_tokens: Option<i64>,
    pub output_tokens: Option<i64>,
    pub attach_count: i64,
    pub tool_call_count: i64,
    pub degraded_features: Option<String>,
    pub ttft_ms: Option<i64>,
    pub total_ms: Option<i64>,
    pub lifecycle_end_state: String,
    pub error_code: Option<String>,
    pub error_summary: Option<String>,
}

struct MemorySnapshotEntry {
    session_id: String,
    payload: Value,
    expires_at: Instant,
}

/// SQLite WAL 脱敏元数据审计存储 + 分级响应快照缓存
pub struct SessionStore {
    conn: Mutex<Connection>,
    config: StorageConfig,
    mem_snapshots: Mutex<HashMap<String, MemorySnapshotEntry>>,
}

impl SessionStore {
    pub fn open(config: StorageConfig) -> Result<Self, String> {
        if config.sqlite_path != ":memory:" {
            if let Some(parent) = Path::new(&config.sqlite_path).parent() {
                if !parent.as_os_str().is_empty() {
                    std::fs::create_dir_all(parent)
                        .map_err(|e| format!("failed to create sqlite dir: {e}"))?;
                }
            }
        }
        let conn = if config.sqlite_path == ":memory:" {
            Connection::open_in_memory()
        } else {
            Connection::open(&config.sqlite_path)
        }
        .map_err(|e| format!("failed to open sqlite: {e}"))?;

        conn.execute_batch(
            r#"
            PRAGMA journal_mode = WAL;
            PRAGMA synchronous = NORMAL;
            PRAGMA foreign_keys = ON;

            CREATE TABLE IF NOT EXISTS sessions (
                id                  TEXT PRIMARY KEY,
                user_scope          TEXT NOT NULL,
                external_session_id TEXT,
                agent_id            TEXT NOT NULL DEFAULT 'main',
                parent_session_id   TEXT,
                parent_agent_id     TEXT,
                provider_id         TEXT NOT NULL,
                model_alias         TEXT NOT NULL,
                state               TEXT NOT NULL,
                created_at_ms       INTEGER NOT NULL,
                updated_at_ms       INTEGER NOT NULL
            );
            CREATE INDEX IF NOT EXISTS idx_sessions_route ON sessions(user_scope, external_session_id, agent_id);

            CREATE TABLE IF NOT EXISTS session_tabs (
                tab_id              TEXT PRIMARY KEY,
                session_id          TEXT NOT NULL REFERENCES sessions(id) ON DELETE CASCADE,
                web_session_id      TEXT,
                web_url_sanitized   TEXT NOT NULL,
                nonce               TEXT NOT NULL,
                turn_count          INTEGER NOT NULL DEFAULT 0,
                est_tokens          INTEGER NOT NULL DEFAULT 0,
                avg_cdp_eval_ms     INTEGER NOT NULL DEFAULT 0,
                lease_request_id    TEXT,
                status              TEXT NOT NULL,
                last_used_ms        INTEGER NOT NULL
            );

            CREATE TABLE IF NOT EXISTS message_hashes (
                tab_id              TEXT NOT NULL REFERENCES session_tabs(tab_id) ON DELETE CASCADE,
                seq                 INTEGER NOT NULL,
                rolling_hash        TEXT NOT NULL,
                role                TEXT NOT NULL,
                est_tokens          INTEGER NOT NULL,
                PRIMARY KEY (tab_id, seq)
            );
            CREATE INDEX IF NOT EXISTS idx_hashes_lookup ON message_hashes(rolling_hash);

            CREATE TABLE IF NOT EXISTS response_snapshots (
                response_id         TEXT PRIMARY KEY,
                session_id          TEXT NOT NULL,
                canonical_json      TEXT NOT NULL,
                expires_at_ms       INTEGER NOT NULL,
                created_at_ms       INTEGER NOT NULL
            );

            CREATE TABLE IF NOT EXISTS attachments (
                id                  TEXT PRIMARY KEY,
                request_id          TEXT NOT NULL,
                session_id          TEXT NOT NULL,
                call_id             TEXT,
                filename_sanitized  TEXT NOT NULL,
                byte_len            INTEGER NOT NULL,
                local_deleted       INTEGER NOT NULL DEFAULT 0,
                remote_retained     INTEGER NOT NULL DEFAULT 1,
                created_at_ms       INTEGER NOT NULL
            );

            CREATE TABLE IF NOT EXISTS turn_audit_logs (
                request_id          TEXT PRIMARY KEY,
                idempotency_key     TEXT,
                session_id          TEXT,
                tab_id              TEXT,
                protocol            TEXT NOT NULL,
                route_target        TEXT NOT NULL,
                diff_kind           TEXT,
                token_accuracy      TEXT NOT NULL,
                input_tokens        INTEGER,
                output_tokens       INTEGER,
                attach_count        INTEGER NOT NULL DEFAULT 0,
                tool_call_count     INTEGER NOT NULL DEFAULT 0,
                degraded_features   TEXT,
                ttft_ms             INTEGER,
                total_ms            INTEGER,
                lifecycle_end_state TEXT NOT NULL,
                error_code          TEXT,
                error_summary       TEXT,
                created_at_ms       INTEGER NOT NULL
            );
            "#,
        )
        .map_err(|e| format!("failed to initialize sqlite schema: {e}"))?;

        Ok(Self {
            conn: Mutex::new(conn),
            config,
            mem_snapshots: Mutex::new(HashMap::new()),
        })
    }

    pub fn snapshot_mode(&self) -> SnapshotMode {
        self.config.snapshot_mode
    }

    /// 保存响应快照（默认 memory_only 不落盘；ephemeral_sqlite 带 expires_at_ms；disabled 跳过）
    pub fn save_response_snapshot(
        &self,
        response_id: &str,
        session_id: &str,
        payload: Value,
    ) -> Result<(), String> {
        match self.config.snapshot_mode {
            SnapshotMode::Disabled => Ok(()),
            SnapshotMode::MemoryOnly => {
                let mut map = self.mem_snapshots.lock().unwrap();
                let now = Instant::now();
                map.retain(|_, v| v.expires_at > now);
                map.insert(
                    response_id.to_string(),
                    MemorySnapshotEntry {
                        session_id: session_id.to_string(),
                        payload,
                        expires_at: now + Duration::from_secs(self.config.snapshot_ttl_secs),
                    },
                );
                Ok(())
            }
            SnapshotMode::EphemeralSqlite => {
                let now_ms = now_epoch_ms();
                let expires_ms = now_ms + (self.config.snapshot_ttl_secs as i64) * 1000;
                let conn = self.conn.lock().unwrap();
                conn.execute(
                    "INSERT OR REPLACE INTO response_snapshots (response_id, session_id, canonical_json, expires_at_ms, created_at_ms) VALUES (?1, ?2, ?3, ?4, ?5)",
                    params![response_id, session_id, payload.to_string(), expires_ms, now_ms],
                )
                .map_err(|e| format!("save_response_snapshot failed: {e}"))?;
                Ok(())
            }
        }
    }

    /// 按 response_id 查询响应快照（支持 Codex previous_response_id 续接）
    pub fn load_response_snapshot(&self, response_id: &str) -> Option<(String, Value)> {
        match self.config.snapshot_mode {
            SnapshotMode::Disabled => None,
            SnapshotMode::MemoryOnly => {
                let mut map = self.mem_snapshots.lock().unwrap();
                let now = Instant::now();
                if let Some(entry) = map.get(response_id) {
                    if entry.expires_at > now {
                        return Some((entry.session_id.clone(), entry.payload.clone()));
                    }
                }
                map.remove(response_id);
                None
            }
            SnapshotMode::EphemeralSqlite => {
                let now_ms = now_epoch_ms();
                let conn = self.conn.lock().unwrap();
                let mut stmt = conn
                    .prepare("SELECT session_id, canonical_json FROM response_snapshots WHERE response_id = ?1 AND expires_at_ms > ?2")
                    .ok()?;
                stmt.query_row(params![response_id, now_ms], |row| {
                    let sid: String = row.get(0)?;
                    let raw: String = row.get(1)?;
                    Ok((sid, raw))
                })
                .ok()
                .and_then(|(sid, raw)| serde_json::from_str(&raw).ok().map(|v| (sid, v)))
            }
        }
    }

    pub fn record_session_and_tab(
        &self,
        session_id: &str,
        user_scope: &str,
        external_session_id: Option<&str>,
        agent_id: &str,
        provider_id: &str,
        model_alias: &str,
        tab_id: &str,
        raw_web_url: &str,
        nonce: &str,
    ) -> Result<(), String> {
        let now_ms = now_epoch_ms();
        let ext_stored = external_session_id.map(|s| {
            if self.config.hash_session_ids_in_db {
                let mut h = Sha256::new();
                h.update(s.as_bytes());
                hex::encode(h.finalize())
            } else {
                s.to_string()
            }
        });
        let url_sanitized = sanitize_web_url(raw_web_url);
        let conn = self.conn.lock().unwrap();
        conn.execute(
            "INSERT OR REPLACE INTO sessions (id, user_scope, external_session_id, agent_id, provider_id, model_alias, state, created_at_ms, updated_at_ms) VALUES (?1, ?2, ?3, ?4, ?5, ?6, 'active', ?7, ?7)",
            params![session_id, user_scope, ext_stored, agent_id, provider_id, model_alias, now_ms],
        )
        .map_err(|e| format!("record_session failed: {e}"))?;

        conn.execute(
            "INSERT OR REPLACE INTO session_tabs (tab_id, session_id, web_url_sanitized, nonce, status, last_used_ms) VALUES (?1, ?2, ?3, ?4, 'idle', ?5)",
            params![tab_id, session_id, url_sanitized, nonce, now_ms],
        )
        .map_err(|e| format!("record_tab failed: {e}"))?;
        Ok(())
    }

    pub fn record_attachment(
        &self,
        id: &str,
        request_id: &str,
        session_id: &str,
        raw_filename: &str,
        byte_len: i64,
        local_deleted: bool,
    ) -> Result<(), String> {
        let now_ms = now_epoch_ms();
        let filename_sanitized = sanitize_filename(raw_filename);
        let conn = self.conn.lock().unwrap();
        conn.execute(
            "INSERT OR REPLACE INTO attachments (id, request_id, session_id, filename_sanitized, byte_len, local_deleted, remote_retained, created_at_ms) VALUES (?1, ?2, ?3, ?4, ?5, ?6, 1, ?7)",
            params![id, request_id, session_id, filename_sanitized, byte_len, if local_deleted { 1 } else { 0 }, now_ms],
        )
        .map_err(|e| format!("record_attachment failed: {e}"))?;
        Ok(())
    }

    pub fn record_turn_audit(&self, rec: &TurnAuditRecord) -> Result<(), String> {
        let now_ms = now_epoch_ms();
        let err_sanitized = rec
            .error_summary
            .as_deref()
            .map(sanitize_error_detail);
        let conn = self.conn.lock().unwrap();
        conn.execute(
            "INSERT OR REPLACE INTO turn_audit_logs (
                request_id, idempotency_key, session_id, tab_id, protocol, route_target,
                diff_kind, token_accuracy, input_tokens, output_tokens, attach_count,
                tool_call_count, degraded_features, ttft_ms, total_ms, lifecycle_end_state,
                error_code, error_summary, created_at_ms
            ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15, ?16, ?17, ?18, ?19)",
            params![
                rec.request_id,
                rec.idempotency_key,
                rec.session_id,
                rec.tab_id,
                rec.protocol,
                rec.route_target,
                rec.diff_kind,
                rec.token_accuracy,
                rec.input_tokens,
                rec.output_tokens,
                rec.attach_count,
                rec.tool_call_count,
                rec.degraded_features,
                rec.ttft_ms,
                rec.total_ms,
                rec.lifecycle_end_state,
                rec.error_code,
                err_sanitized,
                now_ms
            ],
        )
        .map_err(|e| format!("record_turn_audit failed: {e}"))?;
        Ok(())
    }

    pub fn sqlite_snapshot_row_count(&self) -> usize {
        let conn = self.conn.lock().unwrap();
        conn.query_row("SELECT COUNT(*) FROM response_snapshots", [], |r| {
            r.get::<_, i64>(0)
        })
        .unwrap_or(0) as usize
    }

    pub fn audit_row_count(&self) -> usize {
        let conn = self.conn.lock().unwrap();
        conn.query_row("SELECT COUNT(*) FROM turn_audit_logs", [], |r| {
            r.get::<_, i64>(0)
        })
        .unwrap_or(0) as usize
    }
}

fn now_epoch_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as i64
}
