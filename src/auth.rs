mod rbac;

use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use serde_json::Value;
use thiserror::Error;

pub use rbac::{
    ApiKeyRecord, ApiScope, CallerIdentity, ClientKeyIdentity, GeneratedClientKey, NewApiKeyRecord,
    generate_client_api_key, hash_api_key, normalize_allowed_plugins, normalize_scopes,
};

pub const SERVICE_PROFILE_FILE_NAME: &str = "service-profile.json";

#[derive(Debug, Error)]
pub enum AuthError {
    #[error("failed to create auth data directory {path}: {source}")]
    CreateDir {
        path: PathBuf,
        #[source]
        source: std::io::Error,
    },
    #[error("failed to read service profile {path}: {source}")]
    ReadProfile {
        path: PathBuf,
        #[source]
        source: std::io::Error,
    },
    #[error("invalid service profile JSON in {path}: {source}")]
    ParseProfile {
        path: PathBuf,
        #[source]
        source: serde_json::Error,
    },
    #[error("invalid service profile in {path}: {reason}")]
    InvalidProfile { path: PathBuf, reason: String },
    #[error("failed to write service profile {path}: {source}")]
    WriteProfile {
        path: PathBuf,
        #[source]
        source: std::io::Error,
    },
    #[error("failed to generate random API key: {0}")]
    KeyGeneration(String),
}

/// Canonical FastWindow v5 `service-app` connection profile stored at
/// `<data_dir>/service-profile.json` (`{"port": 9380, "key": "..."}`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ServiceProfile {
    pub port: u16,
    pub key: String,
}

#[derive(Debug, Clone)]
pub struct AuthConfig {
    pub profile: ServiceProfile,
    pub profile_path: PathBuf,
}

struct ParsedExistingProfile {
    port: Option<u16>,
    key: Option<String>,
    needs_rewrite: bool,
}

impl AuthConfig {
    /// Load or bootstrap `<data_dir>/service-profile.json`.
    ///
    /// Authority order (aligned with FastWindow v5 `service-app` contract):
    /// - Port: explicit `port_override` (env / `launch.local.json`) > existing profile `port` > `default_port`.
    /// - Key: explicit `env_api_key` > existing profile `key` (or legacy `api_key`, migrated on write) > generated 64-hex key.
    ///
    /// Existing corrupt profiles fail fast without silent overwrite.
    pub fn load_or_init(
        data_dir: &Path,
        default_port: u16,
        port_override: Option<u16>,
        env_api_key: Option<&str>,
    ) -> Result<Self, AuthError> {
        let profile_path = data_dir.join(SERVICE_PROFILE_FILE_NAME);
        if default_port == 0 {
            return Err(AuthError::InvalidProfile {
                path: profile_path,
                reason: "default port must be between 1 and 65535".to_string(),
            });
        }
        if port_override == Some(0) {
            return Err(AuthError::InvalidProfile {
                path: profile_path,
                reason: "override port must be between 1 and 65535".to_string(),
            });
        }

        fs::create_dir_all(data_dir).map_err(|source| AuthError::CreateDir {
            path: data_dir.to_path_buf(),
            source,
        })?;

        let env_key = env_api_key
            .map(str::trim)
            .filter(|k| !k.is_empty())
            .map(str::to_string);

        let existing = match fs::read_to_string(&profile_path) {
            Ok(raw) => Some(parse_existing_profile(&profile_path, &raw)?),
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => None,
            Err(source) => {
                return Err(AuthError::ReadProfile {
                    path: profile_path,
                    source,
                });
            }
        };

        let (port, key, should_write) = match existing {
            Some(prev) => {
                let port = port_override.or(prev.port).unwrap_or(default_port);
                let (key, generated) = match env_key {
                    Some(k) => (k, false),
                    None => match prev.key.as_ref() {
                        Some(k) => (k.clone(), false),
                        None => (generate_hex_api_key()?, true),
                    },
                };
                let changed = prev.needs_rewrite
                    || generated
                    || prev.port != Some(port)
                    || prev.key.as_deref() != Some(key.as_str());
                (port, key, changed)
            }
            None => {
                let port = port_override.unwrap_or(default_port);
                let key = match env_key {
                    Some(k) => k,
                    None => generate_hex_api_key()?,
                };
                (port, key, true)
            }
        };

        let profile = ServiceProfile { port, key };
        if should_write {
            write_profile_atomic(&profile_path, &profile)?;
        }
        Ok(Self {
            profile,
            profile_path,
        })
    }

    pub fn port(&self) -> u16 {
        self.profile.port
    }

    pub fn api_key(&self) -> &str {
        &self.profile.key
    }

    pub fn verify_token(&self, candidate: &str) -> bool {
        constant_time_eq(self.profile.key.as_bytes(), candidate.as_bytes())
    }
}

fn parse_existing_profile(path: &Path, raw: &str) -> Result<ParsedExistingProfile, AuthError> {
    let clean = raw.strip_prefix('\u{feff}').unwrap_or(raw);
    let doc: Value = serde_json::from_str(clean).map_err(|source| AuthError::ParseProfile {
        path: path.to_path_buf(),
        source,
    })?;
    let Some(obj) = doc.as_object() else {
        return Err(AuthError::InvalidProfile {
            path: path.to_path_buf(),
            reason: "service profile must be a JSON object".to_string(),
        });
    };

    let port = match obj.get("port") {
        Some(value) => Some(parse_profile_port(path, value)?),
        None => None,
    };

    let (key, migrated_legacy_key) = match obj.get("key") {
        Some(value) => (Some(parse_profile_key(path, "key", value)?), false),
        None => match obj.get("api_key") {
            Some(value) => (Some(parse_profile_key(path, "api_key", value)?), true),
            None => (None, false),
        },
    };

    let has_non_canonical_keys = obj.keys().any(|k| k != "port" && k != "key");
    Ok(ParsedExistingProfile {
        port,
        key,
        needs_rewrite: migrated_legacy_key || has_non_canonical_keys,
    })
}

fn parse_profile_port(path: &Path, value: &Value) -> Result<u16, AuthError> {
    let Some(raw_port) = value.as_u64() else {
        return Err(AuthError::InvalidProfile {
            path: path.to_path_buf(),
            reason: "port must be an integer between 1 and 65535".to_string(),
        });
    };
    if raw_port == 0 || raw_port > u64::from(u16::MAX) {
        return Err(AuthError::InvalidProfile {
            path: path.to_path_buf(),
            reason: format!("port must be between 1 and 65535, got {raw_port}"),
        });
    }
    Ok(raw_port as u16)
}

fn parse_profile_key(path: &Path, field: &str, value: &Value) -> Result<String, AuthError> {
    let Some(text) = value.as_str() else {
        return Err(AuthError::InvalidProfile {
            path: path.to_path_buf(),
            reason: format!("{field} must be a non-empty string"),
        });
    };
    let trimmed = text.trim();
    if trimmed.is_empty() {
        return Err(AuthError::InvalidProfile {
            path: path.to_path_buf(),
            reason: format!("{field} must not be empty"),
        });
    }
    Ok(trimmed.to_string())
}

pub fn extract_bearer_token<'a>(
    header: Option<&'a str>,
    query_token: Option<&'a str>,
) -> Option<&'a str> {
    if let Some(raw_header) = header {
        let trimmed = raw_header.trim();
        if trimmed.len() >= 7 && trimmed[..7].eq_ignore_ascii_case("bearer ") {
            let token = trimmed[7..].trim();
            if !token.is_empty() {
                return Some(token);
            }
        }
    }
    if let Some(raw_query) = query_token {
        let token = raw_query.trim();
        if !token.is_empty() {
            return Some(token);
        }
    }
    None
}

fn generate_hex_api_key() -> Result<String, AuthError> {
    let mut bytes = [0u8; 32];
    getrandom::fill(&mut bytes).map_err(|err| AuthError::KeyGeneration(err.to_string()))?;
    let mut hex = String::with_capacity(64);
    for byte in bytes {
        use std::fmt::Write as _;
        let _ = write!(&mut hex, "{byte:02x}");
    }
    Ok(hex)
}

fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    let max_len = a.len().max(b.len());
    let mut diff = a.len() ^ b.len();
    for idx in 0..max_len {
        let left = a.get(idx).copied().unwrap_or(0);
        let right = b.get(idx).copied().unwrap_or(0);
        diff |= usize::from(left ^ right);
    }
    std::hint::black_box(diff) == 0 && !a.is_empty()
}

fn write_profile_atomic(path: &Path, profile: &ServiceProfile) -> Result<(), AuthError> {
    let parent = path.parent().unwrap_or_else(|| Path::new("."));
    let mut nonce = [0u8; 8];
    let _ = getrandom::fill(&mut nonce);
    let tmp_name = format!(
        ".service-profile.tmp.{}.{:02x}{:02x}{:02x}{:02x}",
        std::process::id(),
        nonce[0],
        nonce[1],
        nonce[2],
        nonce[3]
    );
    let tmp_path = parent.join(tmp_name);

    let json = serde_json::to_string_pretty(profile).map_err(|source| AuthError::WriteProfile {
        path: path.to_path_buf(),
        source: std::io::Error::other(source),
    })?;

    let write_res = (|| -> std::io::Result<()> {
        let mut opts = OpenOptions::new();
        opts.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            opts.mode(0o600);
        }
        let mut file = opts.open(&tmp_path)?;
        file.write_all(json.as_bytes())?;
        file.write_all(b"\n")?;
        file.sync_all()?;
        drop(file);

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(&tmp_path, fs::Permissions::from_mode(0o600))?;
        }

        fs::rename(&tmp_path, path)?;
        Ok(())
    })();

    if let Err(source) = write_res {
        let _ = fs::remove_file(&tmp_path);
        return Err(AuthError::WriteProfile {
            path: path.to_path_buf(),
            source,
        });
    }

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::TempDir;

    #[test]
    fn generates_canonical_fastwindow_profile_and_reuses_persisted_port_and_key() {
        let tmp = TempDir::new().unwrap();
        let auth1 = AuthConfig::load_or_init(tmp.path(), 9380, None, None).unwrap();
        assert_eq!(auth1.port(), 9380);
        assert_eq!(auth1.api_key().len(), 64);
        assert!(
            auth1
                .api_key()
                .chars()
                .all(|c| matches!(c, '0'..='9' | 'a'..='f'))
        );
        assert!(auth1.profile_path.is_file());

        let raw: Value =
            serde_json::from_str(&fs::read_to_string(&auth1.profile_path).unwrap()).unwrap();
        let obj = raw.as_object().unwrap();
        assert_eq!(obj.len(), 2);
        assert_eq!(obj["port"], 9380);
        assert_eq!(obj["key"], auth1.api_key());
        assert!(!obj.contains_key("api_key"));

        // Simulate FastWindow editing port & key in service-profile.json before restart.
        fs::write(
            &auth1.profile_path,
            r#"{ "port": 19888, "key": "  fw-edited-key  " }"#,
        )
        .unwrap();

        let auth2 = AuthConfig::load_or_init(tmp.path(), 9380, None, None).unwrap();
        assert_eq!(auth2.port(), 19888);
        assert_eq!(auth2.api_key(), "fw-edited-key");

        // Explicit port override takes precedence and updates persisted port while keeping key.
        let auth3 = AuthConfig::load_or_init(tmp.path(), 9380, Some(19999), None).unwrap();
        assert_eq!(auth3.port(), 19999);
        assert_eq!(auth3.api_key(), "fw-edited-key");

        let saved: ServiceProfile =
            serde_json::from_str(&fs::read_to_string(&auth3.profile_path).unwrap()).unwrap();
        assert_eq!(saved, auth3.profile);
    }

    #[test]
    fn migrates_legacy_api_key_profile_and_strips_bom() {
        let tmp = TempDir::new().unwrap();
        let profile_path = tmp.path().join(SERVICE_PROFILE_FILE_NAME);
        fs::write(
            &profile_path,
            "\u{feff}{\"api_key\":\"legacy-secret-token\",\"port\":9412,\"instance_suffix\":\"old\"}",
        )
        .unwrap();

        let auth = AuthConfig::load_or_init(tmp.path(), 9380, None, None).unwrap();
        assert_eq!(auth.port(), 9412);
        assert_eq!(auth.api_key(), "legacy-secret-token");

        let rewritten: Value =
            serde_json::from_str(&fs::read_to_string(&profile_path).unwrap()).unwrap();
        let obj = rewritten.as_object().unwrap();
        assert_eq!(obj.len(), 2);
        assert_eq!(obj["port"], 9412);
        assert_eq!(obj["key"], "legacy-secret-token");
        assert!(!obj.contains_key("api_key"));
    }

    #[test]
    fn completes_partial_profile_from_pre_boot_fastwindow_edit() {
        let tmp_port = TempDir::new().unwrap();
        let port_only_path = tmp_port.path().join(SERVICE_PROFILE_FILE_NAME);
        fs::write(&port_only_path, r#"{ "port": 19555 }"#).unwrap();

        let auth_port = AuthConfig::load_or_init(tmp_port.path(), 9380, None, None).unwrap();
        assert_eq!(auth_port.port(), 19555);
        assert_eq!(auth_port.api_key().len(), 64);

        let tmp_key = TempDir::new().unwrap();
        let key_only_path = tmp_key.path().join(SERVICE_PROFILE_FILE_NAME);
        fs::write(&key_only_path, r#"{ "key": "pre-set-key" }"#).unwrap();

        let auth_key = AuthConfig::load_or_init(tmp_key.path(), 9380, None, None).unwrap();
        assert_eq!(auth_key.port(), 9380);
        assert_eq!(auth_key.api_key(), "pre-set-key");
    }

    #[test]
    fn fails_fast_on_corrupt_or_invalid_profile_without_overwriting() {
        for bad in [
            "",
            "{ broken",
            "[]",
            "null",
            r#"{"port":0,"key":"valid"}"#,
            r#"{"port":65536,"key":"valid"}"#,
            r#"{"port":"9380","key":"valid"}"#,
            r#"{"port":9380,"key":""}"#,
            r#"{"port":9380,"key":"   "}"#,
            r#"{"port":9380,"key":123}"#,
            r#"{"port":9380,"api_key":"   "}"#,
        ] {
            let tmp = TempDir::new().unwrap();
            let profile_path = tmp.path().join(SERVICE_PROFILE_FILE_NAME);
            fs::write(&profile_path, bad).unwrap();

            let err = AuthConfig::load_or_init(tmp.path(), 9380, None, None).unwrap_err();
            assert!(!err.to_string().is_empty(), "expected failure for {bad}");
            assert_eq!(
                fs::read_to_string(&profile_path).unwrap(),
                bad,
                "corrupt profile must not be overwritten for {bad}"
            );
        }
    }

    #[test]
    fn env_api_key_overrides_and_persists_profile() {
        let tmp = TempDir::new().unwrap();
        let auth1 = AuthConfig::load_or_init(tmp.path(), 9380, None, None).unwrap();
        let auth2 =
            AuthConfig::load_or_init(tmp.path(), 9380, Some(9381), Some("env-override-key"))
                .unwrap();

        assert_ne!(auth1.api_key(), auth2.api_key());
        assert_eq!(auth2.port(), 9381);
        assert_eq!(auth2.api_key(), "env-override-key");

        let auth3 = AuthConfig::load_or_init(tmp.path(), 9380, None, None).unwrap();
        assert_eq!(auth3.port(), 9381);
        assert_eq!(auth3.api_key(), "env-override-key");
    }

    #[test]
    fn constant_time_verify_and_bearer_extraction() {
        let tmp = TempDir::new().unwrap();
        let auth = AuthConfig::load_or_init(tmp.path(), 9380, None, Some("my-secret-123")).unwrap();

        assert!(auth.verify_token("my-secret-123"));
        assert!(!auth.verify_token("my-secret-124"));
        assert!(!auth.verify_token("my-secret"));
        assert!(!auth.verify_token(""));

        assert_eq!(
            extract_bearer_token(Some("Bearer my-secret-123"), None),
            Some("my-secret-123")
        );
        assert_eq!(
            extract_bearer_token(Some("  bearer   tok-1  "), Some("fallback")),
            Some("tok-1")
        );
        assert_eq!(
            extract_bearer_token(Some("Basic abc"), Some("sse-token")),
            Some("sse-token")
        );
        assert_eq!(extract_bearer_token(None, Some("  ")), None);
        assert_eq!(extract_bearer_token(None, None), None);
    }
}
