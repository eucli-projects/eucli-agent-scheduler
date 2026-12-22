use std::path::Path;
use std::str::FromStr;
use std::sync::{Arc, Mutex};

use rusqlite::{Connection, OptionalExtension, TransactionBehavior, params};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use thiserror::Error;

use crate::event::{EVENT_VERSION, Event, EventBody, PermissionPolicy, SessionState, now_rfc3339};

#[derive(Debug, Error)]
pub enum StoreError {
    #[error("io error: {0}")]
    Io(#[from] std::io::Error),
    #[error("sqlite error: {0}")]
    Sqlite(#[from] rusqlite::Error),
    #[error("json error: {0}")]
    Json(#[from] serde_json::Error),
    #[error("session not found: {0}")]
    NotFound(String),
    #[error("corrupt data in store: {0}")]
    CorruptData(String),
    #[error("store mutex poisoned")]
    Poisoned,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionRecord {
    pub id: String,
    pub agent: String,
    pub cwd: String,
    pub state: SessionState,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub effort: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mode: Option<String>,
    pub permission_policy: PermissionPolicy,
    pub idle_ttl_secs: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub agent_session_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pid: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub current_turn: Option<u64>,
    pub last_seq: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_error: Option<String>,
    pub created_at: String,
    pub updated_at: String,
    pub last_activity_at: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct NewSessionRecord {
    pub id: String,
    pub agent: String,
    pub cwd: String,
    pub state: SessionState,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub effort: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mode: Option<String>,
    pub permission_policy: PermissionPolicy,
    pub idle_ttl_secs: u64,
}

#[derive(Clone)]
pub struct Store {
    conn: Arc<Mutex<Connection>>,
}

impl std::fmt::Debug for Store {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Store").finish_non_exhaustive()
    }
}

impl Store {
    pub fn open(path: impl AsRef<Path>) -> Result<Self, StoreError> {
        let path = path.as_ref();
        if let Some(parent) = path.parent()
            && !parent.as_os_str().is_empty()
        {
            std::fs::create_dir_all(parent)?;
        }
        let conn = Connection::open(path)?;
        Self::init_connection(conn)
    }

    pub fn open_in_memory() -> Result<Self, StoreError> {
        let conn = Connection::open_in_memory()?;
        Self::init_connection(conn)
    }

    fn init_connection(conn: Connection) -> Result<Self, StoreError> {
        conn.execute_batch(
            "
            PRAGMA journal_mode = WAL;
            PRAGMA synchronous = NORMAL;
            PRAGMA foreign_keys = ON;
            PRAGMA busy_timeout = 5000;

            CREATE TABLE IF NOT EXISTS sessions (
                id TEXT PRIMARY KEY,
                agent TEXT NOT NULL,
                cwd TEXT NOT NULL,
                state TEXT NOT NULL,
                model TEXT,
                effort TEXT,
                mode TEXT,
                permission_policy TEXT NOT NULL,
                idle_ttl_secs INTEGER NOT NULL,
                agent_session_id TEXT,
                pid INTEGER,
                current_turn INTEGER,
                last_seq INTEGER NOT NULL DEFAULT 0,
                last_error TEXT,
                created_at TEXT NOT NULL,
                updated_at TEXT NOT NULL,
                last_activity_at TEXT NOT NULL
            );

            CREATE INDEX IF NOT EXISTS idx_sessions_state ON sessions(state);
            CREATE INDEX IF NOT EXISTS idx_sessions_updated_at ON sessions(updated_at);

            CREATE TABLE IF NOT EXISTS events (
                session_id TEXT NOT NULL,
                seq INTEGER NOT NULL,
                ts TEXT NOT NULL,
                turn INTEGER,
                event_type TEXT NOT NULL,
                body_json TEXT NOT NULL,
                raw_json TEXT,
                PRIMARY KEY (session_id, seq),
                FOREIGN KEY (session_id) REFERENCES sessions(id) ON DELETE CASCADE
            );

            CREATE INDEX IF NOT EXISTS idx_events_session_seq ON events(session_id, seq);
            ",
        )?;

        Ok(Self {
            conn: Arc::new(Mutex::new(conn)),
        })
    }

    fn lock_conn(&self) -> Result<std::sync::MutexGuard<'_, Connection>, StoreError> {
        self.conn.lock().map_err(|_| StoreError::Poisoned)
    }

    pub fn insert_session(&self, record: &NewSessionRecord) -> Result<SessionRecord, StoreError> {
        let now = now_rfc3339();
        let idle_ttl_i64 = to_i64(record.idle_ttl_secs, "idle_ttl_secs")?;
        let conn = self.lock_conn()?;
        conn.execute(
            "
            INSERT INTO sessions (
                id, agent, cwd, state, model, effort, mode,
                permission_policy, idle_ttl_secs, agent_session_id, pid,
                current_turn, last_seq, last_error, created_at, updated_at, last_activity_at
            ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, NULL, NULL, NULL, 0, NULL, ?10, ?10, ?10)
            ",
            params![
                record.id,
                record.agent,
                record.cwd,
                record.state.as_str(),
                record.model,
                record.effort,
                record.mode,
                record.permission_policy.as_str(),
                idle_ttl_i64,
                now,
            ],
        )?;

        Ok(SessionRecord {
            id: record.id.clone(),
            agent: record.agent.clone(),
            cwd: record.cwd.clone(),
            state: record.state,
            model: record.model.clone(),
            effort: record.effort.clone(),
            mode: record.mode.clone(),
            permission_policy: record.permission_policy,
            idle_ttl_secs: record.idle_ttl_secs,
            agent_session_id: None,
            pid: None,
            current_turn: None,
            last_seq: 0,
            last_error: None,
            created_at: now.clone(),
            updated_at: now.clone(),
            last_activity_at: now,
        })
    }

    pub fn update_session_state(
        &self,
        id: &str,
        state: SessionState,
        current_turn: Option<u64>,
        pid: Option<u32>,
        agent_session_id: Option<&str>,
        last_error: Option<&str>,
    ) -> Result<(), StoreError> {
        let now = now_rfc3339();
        let turn_i64 = current_turn
            .map(|t| to_i64(t, "current_turn"))
            .transpose()?;
        let pid_i64 = pid.map(i64::from);

        let conn = self.lock_conn()?;
        let changed = conn.execute(
            "
            UPDATE sessions
            SET state = ?1,
                current_turn = ?2,
                pid = ?3,
                agent_session_id = ?4,
                last_error = ?5,
                updated_at = ?6,
                last_activity_at = ?6
            WHERE id = ?7
            ",
            params![
                state.as_str(),
                turn_i64,
                pid_i64,
                agent_session_id,
                last_error,
                now,
                id,
            ],
        )?;
        if changed == 0 {
            return Err(StoreError::NotFound(id.to_string()));
        }
        Ok(())
    }

    pub fn get_session(&self, id: &str) -> Result<Option<SessionRecord>, StoreError> {
        let conn = self.lock_conn()?;
        let mut stmt = conn.prepare(
            "
            SELECT id, agent, cwd, state, model, effort, mode,
                   permission_policy, idle_ttl_secs, agent_session_id, pid,
                   current_turn, last_seq, last_error, created_at, updated_at, last_activity_at
            FROM sessions
            WHERE id = ?1
            ",
        )?;
        stmt.query_row(params![id], row_to_session)
            .optional()
            .map_err(StoreError::from)
    }

    pub fn list_sessions(
        &self,
        state_filter: Option<SessionState>,
    ) -> Result<Vec<SessionRecord>, StoreError> {
        let conn = self.lock_conn()?;
        let mut out = Vec::new();

        if let Some(state) = state_filter {
            let mut stmt = conn.prepare(
                "
                SELECT id, agent, cwd, state, model, effort, mode,
                       permission_policy, idle_ttl_secs, agent_session_id, pid,
                       current_turn, last_seq, last_error, created_at, updated_at, last_activity_at
                FROM sessions
                WHERE state = ?1
                ORDER BY created_at DESC, id ASC
                ",
            )?;
            let rows = stmt.query_map(params![state.as_str()], row_to_session)?;
            for row in rows {
                out.push(row?);
            }
        } else {
            let mut stmt = conn.prepare(
                "
                SELECT id, agent, cwd, state, model, effort, mode,
                       permission_policy, idle_ttl_secs, agent_session_id, pid,
                       current_turn, last_seq, last_error, created_at, updated_at, last_activity_at
                FROM sessions
                ORDER BY created_at DESC, id ASC
                ",
            )?;
            let rows = stmt.query_map([], row_to_session)?;
            for row in rows {
                out.push(row?);
            }
        }

        Ok(out)
    }

    pub fn delete_session(&self, id: &str) -> Result<bool, StoreError> {
        let conn = self.lock_conn()?;
        let deleted = conn.execute("DELETE FROM sessions WHERE id = ?1", params![id])?;
        Ok(deleted > 0)
    }

    pub fn append_event(
        &self,
        session_id: &str,
        turn: Option<u64>,
        body: EventBody,
        raw: Option<Value>,
    ) -> Result<Event, StoreError> {
        let ts = now_rfc3339();
        let event_type = body.event_type();
        let body_json = serde_json::to_string(&body)?;
        let raw_json = raw.as_ref().map(serde_json::to_string).transpose()?;
        let turn_i64 = turn.map(|t| to_i64(t, "turn")).transpose()?;

        let mut conn = self.lock_conn()?;
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;

        let last_seq_i64: Option<i64> = tx
            .query_row(
                "SELECT last_seq FROM sessions WHERE id = ?1",
                params![session_id],
                |row| row.get(0),
            )
            .optional()?;
        let Some(last_seq_i64) = last_seq_i64 else {
            return Err(StoreError::NotFound(session_id.to_string()));
        };

        let last_seq = u64::try_from(last_seq_i64)
            .map_err(|_| StoreError::CorruptData(format!("negative last_seq {last_seq_i64}")))?;
        let next_seq = last_seq
            .checked_add(1)
            .ok_or_else(|| StoreError::CorruptData("event seq overflow".to_string()))?;
        let next_seq_i64 = to_i64(next_seq, "seq")?;

        tx.execute(
            "
            INSERT INTO events (session_id, seq, ts, turn, event_type, body_json, raw_json)
            VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)
            ",
            params![
                session_id,
                next_seq_i64,
                ts,
                turn_i64,
                event_type,
                body_json,
                raw_json,
            ],
        )?;

        tx.execute(
            "
            UPDATE sessions
            SET last_seq = ?1,
                last_activity_at = ?2,
                updated_at = ?2
            WHERE id = ?3
            ",
            params![next_seq_i64, ts, session_id],
        )?;

        tx.commit()?;

        Ok(Event {
            v: EVENT_VERSION,
            seq: next_seq,
            ts,
            session_id: session_id.to_string(),
            turn,
            body,
            raw,
        })
    }

    pub fn list_events(
        &self,
        session_id: &str,
        after_seq: u64,
        limit: usize,
        include_raw: bool,
    ) -> Result<Vec<Event>, StoreError> {
        if limit == 0 {
            return Ok(Vec::new());
        }
        let after_seq_i64 = to_i64(after_seq, "after_seq")?;
        let limit_i64 = i64::try_from(limit).unwrap_or(i64::MAX);

        let conn = self.lock_conn()?;
        let mut stmt = conn.prepare(
            "
            SELECT seq, ts, turn, body_json, raw_json
            FROM events
            WHERE session_id = ?1 AND seq > ?2
            ORDER BY seq ASC
            LIMIT ?3
            ",
        )?;

        let rows = stmt.query_map(params![session_id, after_seq_i64, limit_i64], |row| {
            let seq_i64: i64 = row.get(0)?;
            let ts: String = row.get(1)?;
            let turn_i64: Option<i64> = row.get(2)?;
            let body_json: String = row.get(3)?;
            let raw_json: Option<String> = row.get(4)?;
            Ok((seq_i64, ts, turn_i64, body_json, raw_json))
        })?;

        let mut events = Vec::new();
        for row in rows {
            let (seq_i64, ts, turn_i64, body_json, raw_json) = row?;
            let seq = u64::try_from(seq_i64)
                .map_err(|_| StoreError::CorruptData(format!("negative event seq {seq_i64}")))?;
            let turn = turn_i64
                .map(|t| {
                    u64::try_from(t)
                        .map_err(|_| StoreError::CorruptData(format!("negative turn {t}")))
                })
                .transpose()?;
            let body: EventBody = serde_json::from_str(&body_json)?;
            let raw = if include_raw {
                raw_json.as_deref().map(serde_json::from_str).transpose()?
            } else {
                None
            };
            events.push(Event {
                v: EVENT_VERSION,
                seq,
                ts,
                session_id: session_id.to_string(),
                turn,
                body,
                raw,
            });
        }

        Ok(events)
    }

    pub fn mark_stale_running_sessions_stopped(&self, reason: &str) -> Result<usize, StoreError> {
        let ts = now_rfc3339();
        let body = EventBody::SessionStopped {
            reason: reason.to_string(),
        };
        let event_type = body.event_type();
        let body_json = serde_json::to_string(&body)?;

        let mut conn = self.lock_conn()?;
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;

        let stale: Vec<(String, i64, Option<i64>)> = {
            let mut stmt = tx.prepare(
                "
                SELECT id, last_seq, current_turn
                FROM sessions
                WHERE state IN ('starting', 'idle', 'running', 'waiting_permission', 'stopping')
                ",
            )?;
            let rows = stmt.query_map([], |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)))?;
            let mut items = Vec::new();
            for row in rows {
                items.push(row?);
            }
            items
        };

        let count = stale.len();
        for (session_id, last_seq_i64, current_turn) in stale {
            let last_seq = u64::try_from(last_seq_i64).map_err(|_| {
                StoreError::CorruptData(format!("negative last_seq {last_seq_i64}"))
            })?;
            let next_seq = last_seq
                .checked_add(1)
                .ok_or_else(|| StoreError::CorruptData("event seq overflow".to_string()))?;
            let next_seq_i64 = to_i64(next_seq, "seq")?;

            tx.execute(
                "
                INSERT INTO events (session_id, seq, ts, turn, event_type, body_json, raw_json)
                VALUES (?1, ?2, ?3, ?4, ?5, ?6, NULL)
                ",
                params![
                    session_id,
                    next_seq_i64,
                    ts,
                    current_turn,
                    event_type,
                    body_json
                ],
            )?;

            tx.execute(
                "
                UPDATE sessions
                SET state = 'stopped',
                    pid = NULL,
                    last_seq = ?1,
                    updated_at = ?2,
                    last_activity_at = ?2
                WHERE id = ?3
                ",
                params![next_seq_i64, ts, session_id],
            )?;
        }

        tx.commit()?;
        Ok(count)
    }
}

fn row_to_session(row: &rusqlite::Row<'_>) -> rusqlite::Result<SessionRecord> {
    let state_raw: String = row.get(3)?;
    let state = SessionState::from_str(&state_raw).map_err(|err| {
        rusqlite::Error::FromSqlConversionFailure(3, rusqlite::types::Type::Text, err.into())
    })?;

    let policy_raw: String = row.get(7)?;
    let permission_policy = PermissionPolicy::from_str(&policy_raw).map_err(|err| {
        rusqlite::Error::FromSqlConversionFailure(7, rusqlite::types::Type::Text, err.into())
    })?;

    let idle_ttl_i64: i64 = row.get(8)?;
    let idle_ttl_secs = u64::try_from(idle_ttl_i64).map_err(|err| {
        rusqlite::Error::FromSqlConversionFailure(8, rusqlite::types::Type::Integer, err.into())
    })?;

    let pid_i64: Option<i64> = row.get(10)?;
    let pid = pid_i64
        .map(|v| {
            u32::try_from(v).map_err(|err| {
                rusqlite::Error::FromSqlConversionFailure(
                    10,
                    rusqlite::types::Type::Integer,
                    err.into(),
                )
            })
        })
        .transpose()?;

    let turn_i64: Option<i64> = row.get(11)?;
    let current_turn = turn_i64
        .map(|v| {
            u64::try_from(v).map_err(|err| {
                rusqlite::Error::FromSqlConversionFailure(
                    11,
                    rusqlite::types::Type::Integer,
                    err.into(),
                )
            })
        })
        .transpose()?;

    let last_seq_i64: i64 = row.get(12)?;
    let last_seq = u64::try_from(last_seq_i64).map_err(|err| {
        rusqlite::Error::FromSqlConversionFailure(12, rusqlite::types::Type::Integer, err.into())
    })?;

    Ok(SessionRecord {
        id: row.get(0)?,
        agent: row.get(1)?,
        cwd: row.get(2)?,
        state,
        model: row.get(4)?,
        effort: row.get(5)?,
        mode: row.get(6)?,
        permission_policy,
        idle_ttl_secs,
        agent_session_id: row.get(9)?,
        pid,
        current_turn,
        last_seq,
        last_error: row.get(13)?,
        created_at: row.get(14)?,
        updated_at: row.get(15)?,
        last_activity_at: row.get(16)?,
    })
}

fn to_i64(val: u64, field: &str) -> Result<i64, StoreError> {
    i64::try_from(val).map_err(|_| StoreError::CorruptData(format!("{field} exceeds i64::MAX")))
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::TempDir;

    fn sample_new_session(id: &str, state: SessionState) -> NewSessionRecord {
        NewSessionRecord {
            id: id.to_string(),
            agent: "codex".to_string(),
            cwd: "/workspace".to_string(),
            state,
            model: Some("gpt-5".to_string()),
            effort: Some("high".to_string()),
            mode: Some("workspace".to_string()),
            permission_policy: PermissionPolicy::Manual,
            idle_ttl_secs: 1800,
        }
    }

    #[test]
    fn wal_mode_is_enabled_for_file_backed_store() {
        let tmp = TempDir::new().unwrap();
        let db_path = tmp.path().join("scheduler.db");
        let store = Store::open(&db_path).unwrap();
        let conn = store.lock_conn().unwrap();
        let mode: String = conn
            .query_row("PRAGMA journal_mode;", [], |row| row.get(0))
            .unwrap();
        assert_eq!(mode.to_lowercase(), "wal");
    }

    #[test]
    fn session_crud_and_state_filtering() {
        let store = Store::open_in_memory().unwrap();
        let s1 = store
            .insert_session(&sample_new_session("s1", SessionState::Starting))
            .unwrap();
        assert_eq!(s1.last_seq, 0);
        assert_eq!(s1.state, SessionState::Starting);

        store
            .insert_session(&sample_new_session("s2", SessionState::Stopped))
            .unwrap();

        store
            .update_session_state(
                "s1",
                SessionState::Running,
                Some(1),
                Some(4321),
                Some("acp-sess-1"),
                None,
            )
            .unwrap();

        let fetched = store.get_session("s1").unwrap().unwrap();
        assert_eq!(fetched.state, SessionState::Running);
        assert_eq!(fetched.current_turn, Some(1));
        assert_eq!(fetched.pid, Some(4321));
        assert_eq!(fetched.agent_session_id.as_deref(), Some("acp-sess-1"));

        let running = store.list_sessions(Some(SessionState::Running)).unwrap();
        assert_eq!(running.len(), 1);
        assert_eq!(running[0].id, "s1");

        let all = store.list_sessions(None).unwrap();
        assert_eq!(all.len(), 2);

        assert!(store.delete_session("s2").unwrap());
        assert!(!store.delete_session("s2").unwrap());
        assert!(store.get_session("s2").unwrap().is_none());
    }

    #[test]
    fn append_event_increments_seq_atomically_and_supports_pagination_and_raw_filter() {
        let store = Store::open_in_memory().unwrap();
        store
            .insert_session(&sample_new_session("s1", SessionState::Idle))
            .unwrap();

        let e1 = store
            .append_event(
                "s1",
                Some(1),
                EventBody::TurnStarted {
                    prompt: "hello".into(),
                },
                Some(serde_json::json!({"jsonrpc": "2.0", "id": 1})),
            )
            .unwrap();
        let e2 = store
            .append_event(
                "s1",
                Some(1),
                EventBody::MessageDelta {
                    text: "world".into(),
                },
                Some(serde_json::json!({"chunk": 1})),
            )
            .unwrap();
        let e3 = store
            .append_event(
                "s1",
                Some(1),
                EventBody::SessionNotice { text: "ok".into() },
                None,
            )
            .unwrap();

        assert_eq!(e1.seq, 1);
        assert_eq!(e2.seq, 2);
        assert_eq!(e3.seq, 3);

        let rec = store.get_session("s1").unwrap().unwrap();
        assert_eq!(rec.last_seq, 3);

        let page1 = store.list_events("s1", 0, 2, false).unwrap();
        assert_eq!(page1.len(), 2);
        assert_eq!(page1[0].seq, 1);
        assert_eq!(page1[1].seq, 2);
        assert!(page1[0].raw.is_none());

        let page2 = store.list_events("s1", 1, 10, true).unwrap();
        assert_eq!(page2.len(), 2);
        assert_eq!(page2[0].seq, 2);
        assert_eq!(page2[0].raw, Some(serde_json::json!({"chunk": 1})));
        assert_eq!(page2[1].seq, 3);

        // Cascade delete removes events too.
        assert!(store.delete_session("s1").unwrap());
        assert!(store.list_events("s1", 0, 10, true).unwrap().is_empty());
    }

    #[test]
    fn mark_stale_running_sessions_stopped_updates_only_non_terminal_sessions() {
        let store = Store::open_in_memory().unwrap();
        store
            .insert_session(&sample_new_session("s-run", SessionState::Starting))
            .unwrap();
        store
            .update_session_state(
                "s-run",
                SessionState::Running,
                Some(2),
                Some(999),
                None,
                None,
            )
            .unwrap();

        store
            .insert_session(&sample_new_session(
                "s-wait",
                SessionState::WaitingPermission,
            ))
            .unwrap();
        store
            .insert_session(&sample_new_session("s-err", SessionState::Error))
            .unwrap();

        let count = store
            .mark_stale_running_sessions_stopped("scheduler restarted")
            .unwrap();
        assert_eq!(count, 2);

        let s_run = store.get_session("s-run").unwrap().unwrap();
        assert_eq!(s_run.state, SessionState::Stopped);
        assert_eq!(s_run.pid, None);
        assert_eq!(s_run.last_seq, 1);

        let events = store.list_events("s-run", 0, 10, false).unwrap();
        assert_eq!(events.len(), 1);
        assert_eq!(events[0].turn, Some(2));
        assert_eq!(
            events[0].body,
            EventBody::SessionStopped {
                reason: "scheduler restarted".to_string()
            }
        );

        let s_wait = store.get_session("s-wait").unwrap().unwrap();
        assert_eq!(s_wait.state, SessionState::Stopped);

        let s_err = store.get_session("s-err").unwrap().unwrap();
        assert_eq!(s_err.state, SessionState::Error);
        assert_eq!(s_err.last_seq, 0);
    }
}
