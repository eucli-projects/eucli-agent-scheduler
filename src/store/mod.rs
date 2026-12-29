mod api_keys;
mod events;
mod migration;
mod sessions;
mod workflows;

use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, MutexGuard};

use rusqlite::Connection;
use thiserror::Error;

pub use api_keys::ApiKeyAuthResult;
pub use migration::CURRENT_SCHEMA_VERSION;
pub use sessions::{NewSessionRecord, SessionRecord};
pub use workflows::NodeRunUpdate;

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
    #[error(
        "unsupported database schema version {found} (maximum supported: {max_supported}); upgrade scheduler before opening this database"
    )]
    UnsupportedSchemaVersion { found: u32, max_supported: u32 },
    #[error("failed to create verified migration backup at {path}: {reason}")]
    MigrationBackupFailed { path: PathBuf, reason: String },
    #[error("store mutex poisoned")]
    Poisoned,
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
        Self::init_connection(conn, Some(path))
    }

    pub fn open_in_memory() -> Result<Self, StoreError> {
        let conn = Connection::open_in_memory()?;
        Self::init_connection(conn, None)
    }

    fn init_connection(mut conn: Connection, db_path: Option<&Path>) -> Result<Self, StoreError> {
        migration::initialize_and_migrate(&mut conn, db_path)?;
        Ok(Self {
            conn: Arc::new(Mutex::new(conn)),
        })
    }

    pub fn schema_version(&self) -> Result<u32, StoreError> {
        let conn = self.lock_conn()?;
        migration::read_user_version(&conn)
    }

    pub(crate) fn lock_conn(&self) -> Result<MutexGuard<'_, Connection>, StoreError> {
        self.conn.lock().map_err(|_| StoreError::Poisoned)
    }
}

pub(crate) fn to_i64(val: u64, field: &str) -> Result<i64, StoreError> {
    i64::try_from(val).map_err(|_| StoreError::CorruptData(format!("{field} exceeds i64::MAX")))
}
