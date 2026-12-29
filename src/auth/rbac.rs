use std::fmt;
use std::str::FromStr;

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use super::AuthError;

const CLIENT_KEY_PREFIX: &str = "eas_";
const KEY_DISPLAY_PREFIX_CHARS: usize = 12;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ApiScope {
    OwnSessions,
    AllSessions,
    ManagePlugins,
    ManageKeys,
}

impl ApiScope {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::OwnSessions => "own_sessions",
            Self::AllSessions => "all_sessions",
            Self::ManagePlugins => "manage_plugins",
            Self::ManageKeys => "manage_keys",
        }
    }
}

impl fmt::Display for ApiScope {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl FromStr for ApiScope {
    type Err = String;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s.trim() {
            "own_sessions" => Ok(Self::OwnSessions),
            "all_sessions" => Ok(Self::AllSessions),
            "manage_plugins" => Ok(Self::ManagePlugins),
            "manage_keys" => Ok(Self::ManageKeys),
            other => Err(format!("unknown API key scope '{other}'")),
        }
    }
}

/// Public metadata for a persisted client API key. Never contains plaintext secret or hash.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ApiKeyRecord {
    pub id: String,
    pub key_prefix: String,
    pub name: String,
    pub scopes: Vec<ApiScope>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub allowed_plugins: Option<Vec<String>>,
    pub created_at: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub revoked_at: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_used_at: Option<String>,
}

impl ApiKeyRecord {
    pub fn is_revoked(&self) -> bool {
        self.revoked_at.is_some()
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NewApiKeyRecord {
    pub id: String,
    pub key_prefix: String,
    pub key_hash: String,
    pub name: String,
    pub scopes: Vec<ApiScope>,
    pub allowed_plugins: Option<Vec<String>>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GeneratedClientKey {
    pub plaintext: String,
    pub key_prefix: String,
    pub key_hash: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ClientKeyIdentity {
    pub id: String,
    pub name: String,
    pub scopes: Vec<ApiScope>,
    pub allowed_plugins: Option<Vec<String>>,
}

impl From<ApiKeyRecord> for ClientKeyIdentity {
    fn from(record: ApiKeyRecord) -> Self {
        Self {
            id: record.id,
            name: record.name,
            scopes: record.scopes,
            allowed_plugins: record.allowed_plugins,
        }
    }
}

/// Authenticated caller identity attached to every `/v1/*` request.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CallerIdentity {
    /// Master key loaded from `<data_dir>/service-profile.json` (unrestricted full control).
    Master,
    /// Scoped external client key stored as SHA-256 hash in SQLite.
    Client(ClientKeyIdentity),
}

impl CallerIdentity {
    pub fn is_master(&self) -> bool {
        matches!(self, Self::Master)
    }

    pub fn owner_key_id(&self) -> Option<&str> {
        match self {
            Self::Master => None,
            Self::Client(client) => Some(client.id.as_str()),
        }
    }

    pub fn has_scope(&self, scope: ApiScope) -> bool {
        match self {
            Self::Master => true,
            Self::Client(client) => client.scopes.contains(&scope),
        }
    }

    pub fn can_manage_keys(&self) -> bool {
        self.has_scope(ApiScope::ManageKeys)
    }

    pub fn can_manage_plugins(&self) -> bool {
        self.has_scope(ApiScope::ManagePlugins)
    }

    pub fn can_access_all_sessions(&self) -> bool {
        self.has_scope(ApiScope::AllSessions)
    }

    pub fn can_create_sessions(&self) -> bool {
        self.has_scope(ApiScope::OwnSessions) || self.has_scope(ApiScope::AllSessions)
    }

    pub fn can_access_owned(&self, owner_key_id: Option<&str>) -> bool {
        if self.can_access_all_sessions() {
            return true;
        }
        if !self.has_scope(ApiScope::OwnSessions) {
            return false;
        }
        match (self.owner_key_id(), owner_key_id) {
            (Some(caller_id), Some(resource_owner)) => caller_id == resource_owner,
            _ => false,
        }
    }

    pub fn can_use_plugin(&self, plugin_id: &str) -> bool {
        match self {
            Self::Master => true,
            Self::Client(client) => match &client.allowed_plugins {
                None => true,
                Some(allowed) => allowed.iter().any(|p| p == plugin_id),
            },
        }
    }
}

pub fn hash_api_key(plaintext: &str) -> String {
    let digest = Sha256::digest(plaintext.as_bytes());
    let mut hex = String::with_capacity(64);
    for byte in digest {
        use std::fmt::Write as _;
        let _ = write!(&mut hex, "{byte:02x}");
    }
    hex
}

pub fn generate_client_api_key() -> Result<GeneratedClientKey, AuthError> {
    let mut bytes = [0u8; 32];
    getrandom::fill(&mut bytes).map_err(|err| AuthError::KeyGeneration(err.to_string()))?;
    let mut plaintext = String::with_capacity(CLIENT_KEY_PREFIX.len() + 64);
    plaintext.push_str(CLIENT_KEY_PREFIX);
    for byte in bytes {
        use std::fmt::Write as _;
        let _ = write!(&mut plaintext, "{byte:02x}");
    }
    let key_prefix = plaintext.chars().take(KEY_DISPLAY_PREFIX_CHARS).collect();
    let key_hash = hash_api_key(&plaintext);
    Ok(GeneratedClientKey {
        plaintext,
        key_prefix,
        key_hash,
    })
}

pub fn normalize_scopes(scopes: Option<Vec<ApiScope>>) -> Result<Vec<ApiScope>, String> {
    let raw = scopes.unwrap_or_else(|| vec![ApiScope::OwnSessions]);
    if raw.is_empty() {
        return Err("scopes must contain at least one scope".to_string());
    }
    let mut out = Vec::with_capacity(raw.len());
    for scope in raw {
        if !out.contains(&scope) {
            out.push(scope);
        }
    }
    Ok(out)
}

pub fn normalize_allowed_plugins(
    allowed: Option<Vec<String>>,
) -> Result<Option<Vec<String>>, String> {
    let Some(list) = allowed else {
        return Ok(None);
    };
    let mut out = Vec::with_capacity(list.len());
    for entry in list {
        let trimmed = entry.trim();
        if trimmed.is_empty() {
            return Err("allowed_plugins entries must not be empty".to_string());
        }
        if !out.iter().any(|existing| existing == trimmed) {
            out.push(trimmed.to_string());
        }
    }
    Ok(Some(out))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn generates_unique_client_keys_with_sha256_hash_and_prefix() {
        let k1 = generate_client_api_key().unwrap();
        let k2 = generate_client_api_key().unwrap();

        assert_ne!(k1.plaintext, k2.plaintext);
        assert_ne!(k1.key_hash, k2.key_hash);
        assert!(k1.plaintext.starts_with(CLIENT_KEY_PREFIX));
        assert_eq!(k1.plaintext.len(), CLIENT_KEY_PREFIX.len() + 64);
        assert_eq!(k1.key_prefix.len(), KEY_DISPLAY_PREFIX_CHARS);
        assert!(k1.plaintext.starts_with(&k1.key_prefix));
        assert_eq!(k1.key_hash.len(), 64);
        assert_eq!(hash_api_key(&k1.plaintext), k1.key_hash);
    }

    #[test]
    fn caller_identity_enforces_scopes_ownership_and_plugin_allowlist() {
        let master = CallerIdentity::Master;
        assert!(master.is_master());
        assert_eq!(master.owner_key_id(), None);
        assert!(master.can_manage_keys());
        assert!(master.can_manage_plugins());
        assert!(master.can_access_all_sessions());
        assert!(master.can_access_owned(None));
        assert!(master.can_access_owned(Some("key-a")));
        assert!(master.can_use_plugin("any-plugin"));

        let own_only = CallerIdentity::Client(ClientKeyIdentity {
            id: "key-a".into(),
            name: "client-a".into(),
            scopes: vec![ApiScope::OwnSessions],
            allowed_plugins: Some(vec!["mock-a".into()]),
        });
        assert!(!own_only.is_master());
        assert_eq!(own_only.owner_key_id(), Some("key-a"));
        assert!(!own_only.can_manage_keys());
        assert!(!own_only.can_manage_plugins());
        assert!(!own_only.can_access_all_sessions());
        assert!(own_only.can_create_sessions());
        assert!(own_only.can_access_owned(Some("key-a")));
        assert!(!own_only.can_access_owned(Some("key-b")));
        assert!(!own_only.can_access_owned(None));
        assert!(own_only.can_use_plugin("mock-a"));
        assert!(!own_only.can_use_plugin("mock-b"));

        let admin_sessions = CallerIdentity::Client(ClientKeyIdentity {
            id: "key-ops".into(),
            name: "ops".into(),
            scopes: vec![ApiScope::AllSessions],
            allowed_plugins: None,
        });
        assert!(admin_sessions.can_access_all_sessions());
        assert!(admin_sessions.can_access_owned(None));
        assert!(admin_sessions.can_access_owned(Some("key-a")));
        assert!(!admin_sessions.can_manage_keys());
        assert!(admin_sessions.can_use_plugin("anything"));
    }

    #[test]
    fn scope_and_allowed_plugins_normalization_rejects_empty_values() {
        assert_eq!(normalize_scopes(None).unwrap(), vec![ApiScope::OwnSessions]);
        assert!(normalize_scopes(Some(vec![])).is_err());
        assert_eq!(
            normalize_scopes(Some(vec![ApiScope::OwnSessions, ApiScope::OwnSessions])).unwrap(),
            vec![ApiScope::OwnSessions]
        );
        assert_eq!(normalize_allowed_plugins(None).unwrap(), None);
        assert!(normalize_allowed_plugins(Some(vec!["  ".into()])).is_err());
        assert_eq!(
            normalize_allowed_plugins(Some(vec![" p1 ".into(), "p2".into(), "p1".into()])).unwrap(),
            Some(vec!["p1".into(), "p2".into()])
        );
    }
}
