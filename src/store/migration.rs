use std::collections::{BTreeMap, HashSet};
use std::fs;
use std::path::{Path, PathBuf};

use chrono::Utc;
use rusqlite::{Connection, OpenFlags, OptionalExtension, TransactionBehavior, params};
use serde_json::Value;

use super::StoreError;

pub const CURRENT_SCHEMA_VERSION: u32 = 2;

const V2_SCHEMA_SQL: &str = "
CREATE TABLE IF NOT EXISTS sessions (
    id TEXT PRIMARY KEY,
    plugin_id TEXT NOT NULL,
    cwd TEXT NOT NULL,
    state TEXT NOT NULL,
    options_json TEXT NOT NULL DEFAULT '{}',
    permission_policy TEXT NOT NULL,
    idle_ttl_secs INTEGER NOT NULL,
    external_session_id TEXT,
    pid INTEGER,
    current_turn INTEGER,
    last_seq INTEGER NOT NULL DEFAULT 0,
    resume_count INTEGER NOT NULL DEFAULT 0,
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

CREATE TABLE IF NOT EXISTS attachments (
    id TEXT PRIMARY KEY,
    mime_type TEXT NOT NULL,
    size_bytes INTEGER NOT NULL,
    filename TEXT,
    created_at TEXT NOT NULL
);
";

pub(crate) fn initialize_and_migrate(
    conn: &mut Connection,
    db_path: Option<&Path>,
) -> Result<(), StoreError> {
    conn.execute_batch(
        "
        PRAGMA journal_mode = WAL;
        PRAGMA synchronous = NORMAL;
        PRAGMA foreign_keys = ON;
        PRAGMA busy_timeout = 5000;
        ",
    )?;

    let found = read_user_version(conn)?;
    if found > CURRENT_SCHEMA_VERSION {
        return Err(StoreError::UnsupportedSchemaVersion {
            found,
            max_supported: CURRENT_SCHEMA_VERSION,
        });
    }
    if found == CURRENT_SCHEMA_VERSION {
        return Ok(());
    }

    let has_sessions_table = table_exists(conn, "sessions")?;
    if found == 0 && !has_sessions_table {
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        tx.execute_batch(V2_SCHEMA_SQL)?;
        tx.pragma_update(None, "user_version", CURRENT_SCHEMA_VERSION)?;
        tx.commit()?;
        return Ok(());
    }

    if let Some(path) = db_path {
        create_verified_v1_backup(conn, path)?;
    }

    migrate_v1_to_v2(conn)
}

pub(crate) fn read_user_version(conn: &Connection) -> Result<u32, StoreError> {
    let raw: i64 = conn.pragma_query_value(None, "user_version", |row| row.get(0))?;
    u32::try_from(raw)
        .map_err(|_| StoreError::CorruptData(format!("invalid sqlite user_version: {raw}")))
}

fn table_exists(conn: &Connection, name: &str) -> Result<bool, StoreError> {
    let found: Option<i64> = conn
        .query_row(
            "SELECT 1 FROM sqlite_master WHERE type = 'table' AND name = ?1",
            params![name],
            |row| row.get(0),
        )
        .optional()?;
    Ok(found.is_some())
}

fn table_columns(conn: &Connection, table: &str) -> Result<HashSet<String>, StoreError> {
    let mut stmt = conn.prepare(&format!("PRAGMA table_info({table})"))?;
    let rows = stmt.query_map([], |row| row.get::<_, String>(1))?;
    let mut cols = HashSet::new();
    for row in rows {
        cols.insert(row?);
    }
    Ok(cols)
}

fn create_verified_v1_backup(conn: &Connection, db_path: &Path) -> Result<PathBuf, StoreError> {
    let ts = Utc::now().format("%Y%m%dT%H%M%S%3fZ");
    let mut backup_os = db_path.as_os_str().to_os_string();
    backup_os.push(format!(".v1.bak.{ts}"));
    let backup_path = PathBuf::from(backup_os);

    let backup_str = backup_path
        .to_str()
        .ok_or_else(|| StoreError::MigrationBackupFailed {
            path: backup_path.clone(),
            reason: "backup path is not valid UTF-8".to_string(),
        })?;

    // VACUUM INTO creates an atomic, standalone single-file snapshot (including
    // any WAL-resident commits) without generating -wal/-shm sidecars.
    conn.execute("VACUUM INTO ?1", params![backup_str])
        .map_err(|err| StoreError::MigrationBackupFailed {
            path: backup_path.clone(),
            reason: format!("VACUUM INTO failed: {err}"),
        })?;

    let backup_len = fs::metadata(&backup_path)
        .map_err(|err| StoreError::MigrationBackupFailed {
            path: backup_path.clone(),
            reason: format!("failed to stat backup file: {err}"),
        })?
        .len();
    if backup_len == 0 {
        return Err(StoreError::MigrationBackupFailed {
            path: backup_path,
            reason: "backup file is empty".to_string(),
        });
    }

    let check_conn = Connection::open_with_flags(&backup_path, OpenFlags::SQLITE_OPEN_READ_ONLY)
        .map_err(|err| StoreError::MigrationBackupFailed {
            path: backup_path.clone(),
            reason: format!("failed to open backup for verification: {err}"),
        })?;
    let integrity: String = check_conn
        .query_row("PRAGMA quick_check;", [], |row| row.get(0))
        .map_err(|err| StoreError::MigrationBackupFailed {
            path: backup_path.clone(),
            reason: format!("backup quick_check failed: {err}"),
        })?;
    drop(check_conn);

    if integrity.to_lowercase() != "ok" {
        return Err(StoreError::MigrationBackupFailed {
            path: backup_path,
            reason: format!("backup integrity check returned '{integrity}'"),
        });
    }

    Ok(backup_path)
}

fn migrate_v1_to_v2(conn: &mut Connection) -> Result<(), StoreError> {
    let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
    let cols = table_columns(&tx, "sessions")?;

    if cols.contains("agent") && !cols.contains("plugin_id") {
        tx.execute_batch("ALTER TABLE sessions RENAME COLUMN agent TO plugin_id;")?;
    }
    if cols.contains("agent_session_id") && !cols.contains("external_session_id") {
        tx.execute_batch(
            "ALTER TABLE sessions RENAME COLUMN agent_session_id TO external_session_id;",
        )?;
    }
    if !cols.contains("options_json") {
        tx.execute_batch(
            "ALTER TABLE sessions ADD COLUMN options_json TEXT NOT NULL DEFAULT '{}';",
        )?;
    }
    if !cols.contains("resume_count") {
        tx.execute_batch(
            "ALTER TABLE sessions ADD COLUMN resume_count INTEGER NOT NULL DEFAULT 0;",
        )?;
    }

    let has_model = cols.contains("model");
    let has_effort = cols.contains("effort");
    let has_mode = cols.contains("mode");

    if has_model || has_effort || has_mode {
        let model_expr = if has_model { "model" } else { "NULL" };
        let effort_expr = if has_effort { "effort" } else { "NULL" };
        let mode_expr = if has_mode { "mode" } else { "NULL" };
        let query = format!(
            "SELECT id, {model_expr}, {effort_expr}, {mode_expr}, options_json FROM sessions"
        );
        let rows_to_update: Vec<(String, String)> = {
            let mut stmt = tx.prepare(&query)?;
            let mapped = stmt.query_map([], |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, Option<String>>(1)?,
                    row.get::<_, Option<String>>(2)?,
                    row.get::<_, Option<String>>(3)?,
                    row.get::<_, String>(4)?,
                ))
            })?;
            let mut updates = Vec::new();
            for item in mapped {
                let (id, model, effort, mode, existing_json) = item?;
                let mut opts: BTreeMap<String, Value> = serde_json::from_str(&existing_json)?;
                let mut changed = false;
                if let Some(m) = model
                    && !opts.contains_key("model")
                {
                    opts.insert("model".to_string(), Value::String(m));
                    changed = true;
                }
                if let Some(e) = effort
                    && !opts.contains_key("effort")
                {
                    opts.insert("effort".to_string(), Value::String(e));
                    changed = true;
                }
                if let Some(m) = mode
                    && !opts.contains_key("mode")
                {
                    opts.insert("mode".to_string(), Value::String(m));
                    changed = true;
                }
                if changed {
                    updates.push((id, serde_json::to_string(&opts)?));
                }
            }
            updates
        };

        for (id, options_json) in rows_to_update {
            tx.execute(
                "UPDATE sessions SET options_json = ?1 WHERE id = ?2",
                params![options_json, id],
            )?;
        }

        if has_model {
            tx.execute_batch("ALTER TABLE sessions DROP COLUMN model;")?;
        }
        if has_effort {
            tx.execute_batch("ALTER TABLE sessions DROP COLUMN effort;")?;
        }
        if has_mode {
            tx.execute_batch("ALTER TABLE sessions DROP COLUMN mode;")?;
        }
    }

    tx.execute_batch(
        "
        CREATE INDEX IF NOT EXISTS idx_sessions_state ON sessions(state);
        CREATE INDEX IF NOT EXISTS idx_sessions_updated_at ON sessions(updated_at);
        CREATE INDEX IF NOT EXISTS idx_events_session_seq ON events(session_id, seq);

        CREATE TABLE IF NOT EXISTS attachments (
            id TEXT PRIMARY KEY,
            mime_type TEXT NOT NULL,
            size_bytes INTEGER NOT NULL,
            filename TEXT,
            created_at TEXT NOT NULL
        );
        ",
    )?;

    tx.pragma_update(None, "user_version", CURRENT_SCHEMA_VERSION)?;
    tx.commit()?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::event::{EventBody, PermissionPolicy, SessionState};
    use crate::store::Store;
    use serde_json::json;
    use tempfile::tempdir;

    fn seed_legacy_v1_database(path: &Path, user_version: Option<u32>) {
        let conn = Connection::open(path).unwrap();
        conn.execute_batch(
            "
            PRAGMA journal_mode = WAL;
            PRAGMA foreign_keys = ON;
            CREATE TABLE sessions (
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
            CREATE TABLE events (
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
            ",
        )
        .unwrap();

        conn.execute(
            "
            INSERT INTO sessions (
                id, agent, cwd, state, model, effort, mode,
                permission_policy, idle_ttl_secs, agent_session_id, pid,
                current_turn, last_seq, last_error, created_at, updated_at, last_activity_at
            ) VALUES (
                's-legacy', 'codex', '/repo', 'stopped', 'gpt-5', 'high', 'workspace',
                'manual', 1800, 'ext-legacy-1', NULL,
                2, 1, NULL, '2026-11-01T00:00:00.000Z', '2026-11-01T00:01:00.000Z', '2026-11-01T00:01:00.000Z'
            )
            ",
            [],
        )
        .unwrap();

        conn.execute(
            "
            INSERT INTO events (session_id, seq, ts, turn, event_type, body_json, raw_json)
            VALUES (
                's-legacy', 1, '2026-11-01T00:00:01.000Z', NULL, 'session.started',
                '{\"type\":\"session.started\",\"agent\":\"codex\",\"cwd\":\"/repo\",\"agent_session_id\":\"ext-legacy-1\"}',
                NULL
            )
            ",
            [],
        )
        .unwrap();

        if let Some(ver) = user_version {
            conn.pragma_update(None, "user_version", ver).unwrap();
        }
    }

    #[test]
    fn fresh_database_initializes_directly_at_v2_without_backup() {
        let dir = tempdir().unwrap();
        let db_path = dir.path().join("scheduler.db");

        let store = Store::open(&db_path).unwrap();
        assert_eq!(store.schema_version().unwrap(), CURRENT_SCHEMA_VERSION);

        let backups: Vec<_> = fs::read_dir(dir.path())
            .unwrap()
            .filter_map(|e| e.ok())
            .filter(|e| e.file_name().to_string_lossy().contains(".v1.bak."))
            .collect();
        assert!(backups.is_empty());
    }

    #[test]
    fn migrates_legacy_v1_db_with_verified_backup_and_preserves_data() {
        let dir = tempdir().unwrap();
        let db_path = dir.path().join("scheduler.db");
        seed_legacy_v1_database(&db_path, None);

        let store = Store::open(&db_path).unwrap();
        assert_eq!(store.schema_version().unwrap(), CURRENT_SCHEMA_VERSION);

        let backups: Vec<_> = fs::read_dir(dir.path())
            .unwrap()
            .filter_map(|e| e.ok())
            .filter(|e| e.file_name().to_string_lossy().contains(".v1.bak."))
            .collect();
        assert_eq!(backups.len(), 1);
        assert!(backups[0].metadata().unwrap().len() > 0);

        // Backup preserves the untouched v1 schema and legacy row data.
        let bak_conn =
            Connection::open_with_flags(backups[0].path(), OpenFlags::SQLITE_OPEN_READ_ONLY)
                .unwrap();
        let (bak_agent, bak_model): (String, Option<String>) = bak_conn
            .query_row(
                "SELECT agent, model FROM sessions WHERE id = 's-legacy'",
                [],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .unwrap();
        assert_eq!(bak_agent, "codex");
        assert_eq!(bak_model.as_deref(), Some("gpt-5"));
        drop(bak_conn);

        let session = store.get_session("s-legacy").unwrap().unwrap();
        assert_eq!(session.plugin_id, "codex");
        assert_eq!(session.external_session_id.as_deref(), Some("ext-legacy-1"));
        assert_eq!(session.resume_count, 0);
        assert_eq!(session.state, SessionState::Stopped);
        assert_eq!(session.permission_policy, PermissionPolicy::Manual);
        assert_eq!(session.options.get("model"), Some(&json!("gpt-5")));
        assert_eq!(session.options.get("effort"), Some(&json!("high")));
        assert_eq!(session.options.get("mode"), Some(&json!("workspace")));

        // Legacy v1 events decode cleanly into v2 EventBody.
        let events = store.list_events("s-legacy", 0, 10, false).unwrap();
        assert_eq!(events.len(), 1);
        assert_eq!(
            events[0].body,
            EventBody::SessionStarted {
                plugin_id: "codex".into(),
                cwd: "/repo".into(),
                external_session_id: Some("ext-legacy-1".into()),
                plugin_version: None,
                pid: None,
            }
        );

        // Re-opening at v2 does not create additional backups.
        drop(store);
        let reopened = Store::open(&db_path).unwrap();
        assert_eq!(reopened.schema_version().unwrap(), CURRENT_SCHEMA_VERSION);
        let backups_after: Vec<_> = fs::read_dir(dir.path())
            .unwrap()
            .filter_map(|e| e.ok())
            .filter(|e| e.file_name().to_string_lossy().contains(".v1.bak."))
            .collect();
        assert_eq!(backups_after.len(), 1);

        // Foreign key cascade still removes events on session delete.
        assert!(reopened.delete_session("s-legacy").unwrap());
        assert!(
            reopened
                .list_events("s-legacy", 0, 10, false)
                .unwrap()
                .is_empty()
        );
    }

    #[test]
    fn migrates_explicit_user_version_1_database() {
        let dir = tempdir().unwrap();
        let db_path = dir.path().join("v1-tagged.db");
        seed_legacy_v1_database(&db_path, Some(1));

        let store = Store::open(&db_path).unwrap();
        assert_eq!(store.schema_version().unwrap(), CURRENT_SCHEMA_VERSION);
        let session = store.get_session("s-legacy").unwrap().unwrap();
        assert_eq!(session.plugin_id, "codex");
        assert_eq!(session.options.get("model"), Some(&json!("gpt-5")));
    }

    #[test]
    fn fails_fast_on_future_schema_version() {
        let dir = tempdir().unwrap();
        let db_path = dir.path().join("future.db");
        {
            let conn = Connection::open(&db_path).unwrap();
            conn.pragma_update(None, "user_version", 99u32).unwrap();
        }

        let err = Store::open(&db_path).unwrap_err();
        assert!(matches!(
            err,
            StoreError::UnsupportedSchemaVersion {
                found: 99,
                max_supported: CURRENT_SCHEMA_VERSION
            }
        ));
    }
}
