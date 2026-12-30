use std::collections::BTreeMap;
use std::str::FromStr;

use rusqlite::{OptionalExtension, TransactionBehavior, params};
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::attachments::StoredAttachment;
use crate::event::{EventBody, PermissionPolicy, SessionState, now_rfc3339};

use super::{Store, StoreError, to_i64};

const SESSION_SELECT_COLS: &str = "
    id, plugin_id, cwd, state, options_json,
    permission_policy, idle_ttl_secs, external_session_id, pid,
    current_turn, last_seq, resume_count, last_error,
    created_at, updated_at, last_activity_at, owner_key_id
";

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SessionRecord {
    pub id: String,
    #[serde(alias = "agent")]
    pub plugin_id: String,
    pub cwd: String,
    pub state: SessionState,
    #[serde(default)]
    pub options: BTreeMap<String, Value>,
    pub permission_policy: PermissionPolicy,
    pub idle_ttl_secs: u64,
    #[serde(
        alias = "agent_session_id",
        default,
        skip_serializing_if = "Option::is_none"
    )]
    pub external_session_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pid: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub current_turn: Option<u64>,
    pub last_seq: u64,
    #[serde(default)]
    pub resume_count: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_error: Option<String>,
    pub created_at: String,
    pub updated_at: String,
    pub last_activity_at: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub owner_key_id: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct NewSessionRecord {
    pub id: String,
    #[serde(alias = "agent")]
    pub plugin_id: String,
    pub cwd: String,
    pub state: SessionState,
    #[serde(default)]
    pub options: BTreeMap<String, Value>,
    pub permission_policy: PermissionPolicy,
    pub idle_ttl_secs: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub owner_key_id: Option<String>,
}

impl Store {
    pub fn insert_session(&self, record: &NewSessionRecord) -> Result<SessionRecord, StoreError> {
        let now = now_rfc3339();
        let idle_ttl_i64 = to_i64(record.idle_ttl_secs, "idle_ttl_secs")?;
        let options_json = serde_json::to_string(&record.options)?;
        let conn = self.lock_conn()?;
        conn.execute(
            "
            INSERT INTO sessions (
                id, plugin_id, cwd, state, options_json,
                permission_policy, idle_ttl_secs, external_session_id, pid,
                current_turn, last_seq, resume_count, last_error,
                created_at, updated_at, last_activity_at, owner_key_id
            ) VALUES (
                ?1, ?2, ?3, ?4, ?5,
                ?6, ?7, NULL, NULL,
                NULL, 0, 0, NULL,
                ?8, ?8, ?8, ?9
            )
            ",
            params![
                record.id,
                record.plugin_id,
                record.cwd,
                record.state.as_str(),
                options_json,
                record.permission_policy.as_str(),
                idle_ttl_i64,
                now,
                record.owner_key_id,
            ],
        )?;

        Ok(SessionRecord {
            id: record.id.clone(),
            plugin_id: record.plugin_id.clone(),
            cwd: record.cwd.clone(),
            state: record.state,
            options: record.options.clone(),
            permission_policy: record.permission_policy,
            idle_ttl_secs: record.idle_ttl_secs,
            external_session_id: None,
            pid: None,
            current_turn: None,
            last_seq: 0,
            resume_count: 0,
            last_error: None,
            created_at: now.clone(),
            updated_at: now.clone(),
            last_activity_at: now,
            owner_key_id: record.owner_key_id.clone(),
        })
    }

    pub fn update_session_state(
        &self,
        id: &str,
        state: SessionState,
        current_turn: Option<u64>,
        pid: Option<u32>,
        external_session_id: Option<&str>,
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
                external_session_id = ?4,
                last_error = ?5,
                updated_at = ?6,
                last_activity_at = ?6
            WHERE id = ?7
            ",
            params![
                state.as_str(),
                turn_i64,
                pid_i64,
                external_session_id,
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

    /// Increments `resume_count`, clears `last_error`, and optionally updates
    /// `external_session_id` (preserving the existing ID when `None` is passed).
    pub fn mark_session_resumed(
        &self,
        id: &str,
        external_session_id: Option<&str>,
    ) -> Result<SessionRecord, StoreError> {
        let now = now_rfc3339();
        let mut conn = self.lock_conn()?;
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let changed = tx.execute(
            "
            UPDATE sessions
            SET resume_count = resume_count + 1,
                external_session_id = COALESCE(?1, external_session_id),
                last_error = NULL,
                updated_at = ?2,
                last_activity_at = ?2
            WHERE id = ?3
            ",
            params![external_session_id, now, id],
        )?;
        if changed == 0 {
            return Err(StoreError::NotFound(id.to_string()));
        }

        let query = format!("SELECT {SESSION_SELECT_COLS} FROM sessions WHERE id = ?1");
        let record = tx.query_row(&query, params![id], row_to_session)?;
        tx.commit()?;
        Ok(record)
    }

    pub fn update_session_options(
        &self,
        id: &str,
        options: &BTreeMap<String, Value>,
    ) -> Result<(), StoreError> {
        let now = now_rfc3339();
        let options_json = serde_json::to_string(options)?;
        let conn = self.lock_conn()?;
        let changed = conn.execute(
            "
            UPDATE sessions
            SET options_json = ?1,
                updated_at = ?2,
                last_activity_at = ?2
            WHERE id = ?3
            ",
            params![options_json, now, id],
        )?;
        if changed == 0 {
            return Err(StoreError::NotFound(id.to_string()));
        }
        Ok(())
    }

    pub fn update_session_settings(
        &self,
        id: &str,
        options: &BTreeMap<String, Value>,
        permission_policy: PermissionPolicy,
    ) -> Result<(), StoreError> {
        let now = now_rfc3339();
        let options_json = serde_json::to_string(options)?;
        let conn = self.lock_conn()?;
        let changed = conn.execute(
            "
            UPDATE sessions
            SET options_json = ?1,
                permission_policy = ?2,
                updated_at = ?3,
                last_activity_at = ?3
            WHERE id = ?4
            ",
            params![options_json, permission_policy.as_str(), now, id],
        )?;
        if changed == 0 {
            return Err(StoreError::NotFound(id.to_string()));
        }
        Ok(())
    }

    pub fn get_session(&self, id: &str) -> Result<Option<SessionRecord>, StoreError> {
        let conn = self.lock_conn()?;
        let query = format!("SELECT {SESSION_SELECT_COLS} FROM sessions WHERE id = ?1");
        let mut stmt = conn.prepare(&query)?;
        stmt.query_row(params![id], row_to_session)
            .optional()
            .map_err(StoreError::from)
    }

    pub fn list_sessions(
        &self,
        state_filter: Option<SessionState>,
    ) -> Result<Vec<SessionRecord>, StoreError> {
        self.list_sessions_by_owner(state_filter, None)
    }

    pub fn list_sessions_by_owner(
        &self,
        state_filter: Option<SessionState>,
        owner_key_id: Option<&str>,
    ) -> Result<Vec<SessionRecord>, StoreError> {
        let conn = self.lock_conn()?;
        let mut out = Vec::new();

        match (state_filter, owner_key_id) {
            (Some(state), Some(owner)) => {
                let query = format!(
                    "SELECT {SESSION_SELECT_COLS} FROM sessions WHERE state = ?1 AND owner_key_id = ?2 ORDER BY created_at DESC, id ASC"
                );
                let mut stmt = conn.prepare(&query)?;
                let rows = stmt.query_map(params![state.as_str(), owner], row_to_session)?;
                for row in rows {
                    out.push(row?);
                }
            }
            (Some(state), None) => {
                let query = format!(
                    "SELECT {SESSION_SELECT_COLS} FROM sessions WHERE state = ?1 ORDER BY created_at DESC, id ASC"
                );
                let mut stmt = conn.prepare(&query)?;
                let rows = stmt.query_map(params![state.as_str()], row_to_session)?;
                for row in rows {
                    out.push(row?);
                }
            }
            (None, Some(owner)) => {
                let query = format!(
                    "SELECT {SESSION_SELECT_COLS} FROM sessions WHERE owner_key_id = ?1 ORDER BY created_at DESC, id ASC"
                );
                let mut stmt = conn.prepare(&query)?;
                let rows = stmt.query_map(params![owner], row_to_session)?;
                for row in rows {
                    out.push(row?);
                }
            }
            (None, None) => {
                let query = format!(
                    "SELECT {SESSION_SELECT_COLS} FROM sessions ORDER BY created_at DESC, id ASC"
                );
                let mut stmt = conn.prepare(&query)?;
                let rows = stmt.query_map([], row_to_session)?;
                for row in rows {
                    out.push(row?);
                }
            }
        }

        Ok(out)
    }

    pub fn delete_session(&self, id: &str) -> Result<bool, StoreError> {
        let conn = self.lock_conn()?;
        let deleted = conn.execute("DELETE FROM sessions WHERE id = ?1", params![id])?;
        Ok(deleted > 0)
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
                WHERE state IN (
                    'starting', 'idle', 'running',
                    'waiting_permission', 'waiting_input', 'stopping'
                )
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

    pub fn upsert_attachment_record(
        &self,
        attachment: &StoredAttachment,
    ) -> Result<(), StoreError> {
        let now = now_rfc3339();
        let size_i64 = to_i64(attachment.size_bytes as u64, "size_bytes")?;
        let conn = self.lock_conn()?;
        conn.execute(
            "
            INSERT INTO attachments (id, mime_type, size_bytes, filename, created_at)
            VALUES (?1, ?2, ?3, ?4, ?5)
            ON CONFLICT(id) DO NOTHING
            ",
            params![
                attachment.id,
                attachment.mime_type,
                size_i64,
                attachment.filename,
                now
            ],
        )?;
        Ok(())
    }

    pub fn get_attachment_record(&self, id: &str) -> Result<Option<StoredAttachment>, StoreError> {
        let conn = self.lock_conn()?;
        let mut stmt = conn
            .prepare("SELECT id, mime_type, size_bytes, filename FROM attachments WHERE id = ?1")?;
        stmt.query_row(params![id], |row| {
            let size_i64: i64 = row.get(2)?;
            let size_bytes = usize::try_from(size_i64).map_err(|err| {
                rusqlite::Error::FromSqlConversionFailure(
                    2,
                    rusqlite::types::Type::Integer,
                    err.into(),
                )
            })?;
            Ok(StoredAttachment {
                id: row.get(0)?,
                mime_type: row.get(1)?,
                size_bytes,
                filename: row.get(3)?,
            })
        })
        .optional()
        .map_err(StoreError::from)
    }
}

fn row_to_session(row: &rusqlite::Row<'_>) -> rusqlite::Result<SessionRecord> {
    let state_raw: String = row.get(3)?;
    let state = SessionState::from_str(&state_raw).map_err(|err| {
        rusqlite::Error::FromSqlConversionFailure(3, rusqlite::types::Type::Text, err.into())
    })?;

    let options_raw: String = row.get(4)?;
    let options: BTreeMap<String, Value> = serde_json::from_str(&options_raw).map_err(|err| {
        rusqlite::Error::FromSqlConversionFailure(4, rusqlite::types::Type::Text, err.into())
    })?;

    let policy_raw: String = row.get(5)?;
    let permission_policy = PermissionPolicy::from_str(&policy_raw).map_err(|err| {
        rusqlite::Error::FromSqlConversionFailure(5, rusqlite::types::Type::Text, err.into())
    })?;

    let idle_ttl_i64: i64 = row.get(6)?;
    let idle_ttl_secs = u64::try_from(idle_ttl_i64).map_err(|err| {
        rusqlite::Error::FromSqlConversionFailure(6, rusqlite::types::Type::Integer, err.into())
    })?;

    let pid_i64: Option<i64> = row.get(8)?;
    let pid = pid_i64
        .map(|v| {
            u32::try_from(v).map_err(|err| {
                rusqlite::Error::FromSqlConversionFailure(
                    8,
                    rusqlite::types::Type::Integer,
                    err.into(),
                )
            })
        })
        .transpose()?;

    let turn_i64: Option<i64> = row.get(9)?;
    let current_turn = turn_i64
        .map(|v| {
            u64::try_from(v).map_err(|err| {
                rusqlite::Error::FromSqlConversionFailure(
                    9,
                    rusqlite::types::Type::Integer,
                    err.into(),
                )
            })
        })
        .transpose()?;

    let last_seq_i64: i64 = row.get(10)?;
    let last_seq = u64::try_from(last_seq_i64).map_err(|err| {
        rusqlite::Error::FromSqlConversionFailure(10, rusqlite::types::Type::Integer, err.into())
    })?;

    let resume_count_i64: i64 = row.get(11)?;
    let resume_count = u64::try_from(resume_count_i64).map_err(|err| {
        rusqlite::Error::FromSqlConversionFailure(11, rusqlite::types::Type::Integer, err.into())
    })?;

    Ok(SessionRecord {
        id: row.get(0)?,
        plugin_id: row.get(1)?,
        cwd: row.get(2)?,
        state,
        options,
        permission_policy,
        idle_ttl_secs,
        external_session_id: row.get(7)?,
        pid,
        current_turn,
        last_seq,
        resume_count,
        last_error: row.get(12)?,
        created_at: row.get(13)?,
        updated_at: row.get(14)?,
        last_activity_at: row.get(15)?,
        owner_key_id: row.get(16)?,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use tempfile::TempDir;

    fn sample_new_session(id: &str, state: SessionState) -> NewSessionRecord {
        NewSessionRecord {
            id: id.to_string(),
            plugin_id: "generic-acp".to_string(),
            cwd: "/workspace".to_string(),
            state,
            options: BTreeMap::from([
                ("model".to_string(), json!("gpt-5")),
                ("effort".to_string(), json!("high")),
            ]),
            permission_policy: PermissionPolicy::Manual,
            idle_ttl_secs: 1800,
            owner_key_id: None,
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
    fn session_crud_options_resume_and_filtering() {
        let store = Store::open_in_memory().unwrap();
        let s1 = store
            .insert_session(&sample_new_session("s1", SessionState::Starting))
            .unwrap();
        assert_eq!(s1.last_seq, 0);
        assert_eq!(s1.resume_count, 0);
        assert_eq!(s1.state, SessionState::Starting);
        assert_eq!(s1.options.get("model"), Some(&json!("gpt-5")));

        store
            .insert_session(&sample_new_session("s2", SessionState::Stopped))
            .unwrap();

        store
            .update_session_state(
                "s1",
                SessionState::Running,
                Some(1),
                Some(4321),
                Some("ext-sess-1"),
                Some("transient"),
            )
            .unwrap();

        let new_opts = BTreeMap::from([("model".to_string(), json!("claude-sonnet"))]);
        store.update_session_options("s1", &new_opts).unwrap();

        let updated_opts = BTreeMap::from([
            ("model".to_string(), json!("claude-opus")),
            ("effort".to_string(), json!("high")),
        ]);
        store
            .update_session_settings("s1", &updated_opts, PermissionPolicy::AutoApprove)
            .unwrap();
        let after_settings = store.get_session("s1").unwrap().unwrap();
        assert_eq!(after_settings.options, updated_opts);
        assert_eq!(
            after_settings.permission_policy,
            PermissionPolicy::AutoApprove
        );
        assert!(matches!(
            store.update_session_settings("missing", &updated_opts, PermissionPolicy::Manual),
            Err(StoreError::NotFound(_))
        ));

        store.update_session_options("s1", &new_opts).unwrap();

        let resumed = store.mark_session_resumed("s1", None).unwrap();
        assert_eq!(resumed.resume_count, 1);
        assert_eq!(resumed.external_session_id.as_deref(), Some("ext-sess-1"));
        assert_eq!(resumed.last_error, None);
        assert_eq!(resumed.options, new_opts);

        let resumed2 = store
            .mark_session_resumed("s1", Some("ext-sess-2"))
            .unwrap();
        assert_eq!(resumed2.resume_count, 2);
        assert_eq!(resumed2.external_session_id.as_deref(), Some("ext-sess-2"));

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
    fn mark_stale_running_sessions_stopped_covers_waiting_input_and_skips_terminal() {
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
                "s-perm",
                SessionState::WaitingPermission,
            ))
            .unwrap();
        store
            .insert_session(&sample_new_session("s-input", SessionState::WaitingInput))
            .unwrap();
        store
            .insert_session(&sample_new_session("s-err", SessionState::Error))
            .unwrap();

        let count = store
            .mark_stale_running_sessions_stopped("scheduler restarted")
            .unwrap();
        assert_eq!(count, 3);

        for id in ["s-run", "s-perm", "s-input"] {
            let rec = store.get_session(id).unwrap().unwrap();
            assert_eq!(rec.state, SessionState::Stopped);
            assert_eq!(rec.pid, None);
            assert_eq!(rec.last_seq, 1);
        }

        let s_err = store.get_session("s-err").unwrap().unwrap();
        assert_eq!(s_err.state, SessionState::Error);
        assert_eq!(s_err.last_seq, 0);
    }

    #[test]
    fn attachment_record_upsert_and_lookup() {
        let store = Store::open_in_memory().unwrap();
        let att = StoredAttachment {
            id: "a".repeat(64),
            mime_type: "image/png".into(),
            size_bytes: 512,
            filename: Some("clip.png".into()),
        };
        store.upsert_attachment_record(&att).unwrap();
        store.upsert_attachment_record(&att).unwrap();
        assert_eq!(store.get_attachment_record(&att.id).unwrap(), Some(att));
    }
}
