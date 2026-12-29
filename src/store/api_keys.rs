use rusqlite::{OptionalExtension, TransactionBehavior, params};

use crate::auth::{ApiKeyRecord, ApiScope, NewApiKeyRecord};
use crate::event::now_rfc3339;

use super::{Store, StoreError};

const API_KEY_SELECT_COLS: &str = "
    id, key_prefix, name, scopes_json, allowed_plugins_json,
    created_at, revoked_at, last_used_at
";

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ApiKeyAuthResult {
    NotFound,
    Revoked,
    Active(ApiKeyRecord),
}

impl Store {
    pub fn insert_api_key(&self, record: &NewApiKeyRecord) -> Result<ApiKeyRecord, StoreError> {
        let now = now_rfc3339();
        let scopes_json = serde_json::to_string(&record.scopes)?;
        let allowed_plugins_json = record
            .allowed_plugins
            .as_ref()
            .map(serde_json::to_string)
            .transpose()?;

        let conn = self.lock_conn()?;
        conn.execute(
            "
            INSERT INTO api_keys (
                id, key_prefix, key_hash, name, scopes_json, allowed_plugins_json,
                created_at, revoked_at, last_used_at
            ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, NULL, NULL)
            ",
            params![
                record.id,
                record.key_prefix,
                record.key_hash,
                record.name,
                scopes_json,
                allowed_plugins_json,
                now,
            ],
        )?;

        Ok(ApiKeyRecord {
            id: record.id.clone(),
            key_prefix: record.key_prefix.clone(),
            name: record.name.clone(),
            scopes: record.scopes.clone(),
            allowed_plugins: record.allowed_plugins.clone(),
            created_at: now,
            revoked_at: None,
            last_used_at: None,
        })
    }

    pub fn get_api_key(&self, id: &str) -> Result<Option<ApiKeyRecord>, StoreError> {
        let conn = self.lock_conn()?;
        let query = format!("SELECT {API_KEY_SELECT_COLS} FROM api_keys WHERE id = ?1");
        let mut stmt = conn.prepare(&query)?;
        stmt.query_row(params![id], row_to_api_key)
            .optional()
            .map_err(StoreError::from)
    }

    pub fn list_api_keys(&self) -> Result<Vec<ApiKeyRecord>, StoreError> {
        let conn = self.lock_conn()?;
        let query =
            format!("SELECT {API_KEY_SELECT_COLS} FROM api_keys ORDER BY created_at DESC, id ASC");
        let mut stmt = conn.prepare(&query)?;
        let rows = stmt.query_map([], row_to_api_key)?;
        let mut keys = Vec::new();
        for row in rows {
            keys.push(row?);
        }
        Ok(keys)
    }

    /// Marks an API key as revoked (idempotent if already revoked). Returns `None` if unknown.
    pub fn revoke_api_key(&self, id: &str) -> Result<Option<ApiKeyRecord>, StoreError> {
        let now = now_rfc3339();
        let mut conn = self.lock_conn()?;
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let query = format!("SELECT {API_KEY_SELECT_COLS} FROM api_keys WHERE id = ?1");
        let existing: Option<ApiKeyRecord> = tx
            .query_row(&query, params![id], row_to_api_key)
            .optional()?;
        let Some(mut record) = existing else {
            return Ok(None);
        };
        if record.revoked_at.is_none() {
            tx.execute(
                "UPDATE api_keys SET revoked_at = ?1 WHERE id = ?2",
                params![now, id],
            )?;
            record.revoked_at = Some(now);
        }
        tx.commit()?;
        Ok(Some(record))
    }

    /// Authenticates a client key by its SHA-256 hash and updates `last_used_at` when active.
    pub fn authenticate_api_key(&self, key_hash: &str) -> Result<ApiKeyAuthResult, StoreError> {
        let now = now_rfc3339();
        let mut conn = self.lock_conn()?;
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let query = format!("SELECT {API_KEY_SELECT_COLS} FROM api_keys WHERE key_hash = ?1");
        let existing: Option<ApiKeyRecord> = tx
            .query_row(&query, params![key_hash], row_to_api_key)
            .optional()?;
        let Some(mut record) = existing else {
            return Ok(ApiKeyAuthResult::NotFound);
        };
        if record.revoked_at.is_some() {
            return Ok(ApiKeyAuthResult::Revoked);
        }
        tx.execute(
            "UPDATE api_keys SET last_used_at = ?1 WHERE id = ?2",
            params![now, record.id],
        )?;
        tx.commit()?;
        record.last_used_at = Some(now);
        Ok(ApiKeyAuthResult::Active(record))
    }
}

fn row_to_api_key(row: &rusqlite::Row<'_>) -> rusqlite::Result<ApiKeyRecord> {
    let scopes_raw: String = row.get(3)?;
    let scopes: Vec<ApiScope> = serde_json::from_str(&scopes_raw).map_err(|err| {
        rusqlite::Error::FromSqlConversionFailure(3, rusqlite::types::Type::Text, err.into())
    })?;
    let allowed_raw: Option<String> = row.get(4)?;
    let allowed_plugins: Option<Vec<String>> = allowed_raw
        .as_deref()
        .map(serde_json::from_str)
        .transpose()
        .map_err(|err| {
            rusqlite::Error::FromSqlConversionFailure(4, rusqlite::types::Type::Text, err.into())
        })?;
    Ok(ApiKeyRecord {
        id: row.get(0)?,
        key_prefix: row.get(1)?,
        name: row.get(2)?,
        scopes,
        allowed_plugins,
        created_at: row.get(5)?,
        revoked_at: row.get(6)?,
        last_used_at: row.get(7)?,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::auth::generate_client_api_key;
    use crate::store::Store;

    #[test]
    fn stores_only_sha256_hash_authenticates_tracks_usage_and_revokes() {
        let store = Store::open_in_memory().unwrap();
        let generated = generate_client_api_key().unwrap();

        let inserted = store
            .insert_api_key(&NewApiKeyRecord {
                id: "k-1".into(),
                key_prefix: generated.key_prefix.clone(),
                key_hash: generated.key_hash.clone(),
                name: "ci-runner".into(),
                scopes: vec![ApiScope::OwnSessions, ApiScope::ManagePlugins],
                allowed_plugins: Some(vec!["mock-a".into()]),
            })
            .unwrap();
        assert_eq!(inserted.id, "k-1");
        assert_eq!(inserted.key_prefix, generated.key_prefix);
        assert_eq!(inserted.revoked_at, None);
        assert_eq!(inserted.last_used_at, None);

        // Verify plaintext is never persisted anywhere in api_keys.
        {
            let conn = store.lock_conn().unwrap();
            let stored_hash: String = conn
                .query_row(
                    "SELECT key_hash FROM api_keys WHERE id = 'k-1'",
                    [],
                    |row| row.get(0),
                )
                .unwrap();
            assert_eq!(stored_hash, generated.key_hash);
            assert_ne!(stored_hash, generated.plaintext);
        }

        // Authenticate active key -> Active + updates last_used_at.
        let authed = store.authenticate_api_key(&generated.key_hash).unwrap();
        let ApiKeyAuthResult::Active(rec) = authed else {
            panic!("expected active key");
        };
        assert_eq!(rec.id, "k-1");
        assert!(rec.last_used_at.is_some());
        assert_eq!(rec.allowed_plugins, Some(vec!["mock-a".into()]));

        // Unknown hash -> NotFound.
        assert_eq!(
            store.authenticate_api_key("0".repeat(64).as_str()).unwrap(),
            ApiKeyAuthResult::NotFound
        );

        // List keys returns metadata.
        let listed = store.list_api_keys().unwrap();
        assert_eq!(listed.len(), 1);
        assert_eq!(listed[0].id, "k-1");
        assert!(listed[0].last_used_at.is_some());

        // Revoke -> idempotent, immediately blocks authentication.
        let revoked = store.revoke_api_key("k-1").unwrap().unwrap();
        assert!(revoked.is_revoked());
        let revoked_again = store.revoke_api_key("k-1").unwrap().unwrap();
        assert_eq!(revoked_again.revoked_at, revoked.revoked_at);
        assert_eq!(
            store.authenticate_api_key(&generated.key_hash).unwrap(),
            ApiKeyAuthResult::Revoked
        );

        assert!(store.revoke_api_key("missing").unwrap().is_none());
    }
}
