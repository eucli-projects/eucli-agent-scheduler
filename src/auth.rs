use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use thiserror::Error;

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
    #[error("failed to write service profile {path}: {source}")]
    WriteProfile {
        path: PathBuf,
        #[source]
        source: std::io::Error,
    },
    #[error("failed to generate random API key: {0}")]
    KeyGeneration(String),
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ServiceProfile {
    pub api_key: String,
    pub port: u16,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub instance_suffix: Option<String>,
}

#[derive(Debug, Clone)]
pub struct AuthConfig {
    pub profile: ServiceProfile,
    pub profile_path: PathBuf,
}

impl AuthConfig {
    pub fn load_or_init(
        data_dir: &Path,
        port: u16,
        instance_suffix: Option<String>,
        env_api_key: Option<&str>,
    ) -> Result<Self, AuthError> {
        fs::create_dir_all(data_dir).map_err(|source| AuthError::CreateDir {
            path: data_dir.to_path_buf(),
            source,
        })?;

        let profile_path = data_dir.join("service-profile.json");

        if let Some(env_key) = env_api_key.map(str::trim).filter(|k| !k.is_empty()) {
            let profile = ServiceProfile {
                api_key: env_key.to_string(),
                port,
                instance_suffix,
            };
            write_profile_atomic(&profile_path, &profile)?;
            return Ok(Self {
                profile,
                profile_path,
            });
        }

        let existing =
            match fs::read_to_string(&profile_path) {
                Ok(raw) => Some(serde_json::from_str::<ServiceProfile>(&raw).map_err(
                    |source| AuthError::ParseProfile {
                        path: profile_path.clone(),
                        source,
                    },
                )?),
                Err(err) if err.kind() == std::io::ErrorKind::NotFound => None,
                Err(source) => {
                    return Err(AuthError::ReadProfile {
                        path: profile_path,
                        source,
                    });
                }
            };

        if let Some(prev) = existing {
            let trimmed_key = prev.api_key.trim();
            if !trimmed_key.is_empty() {
                let profile = ServiceProfile {
                    api_key: trimmed_key.to_string(),
                    port,
                    instance_suffix,
                };
                if profile != prev {
                    write_profile_atomic(&profile_path, &profile)?;
                }
                return Ok(Self {
                    profile,
                    profile_path,
                });
            }
        }

        let api_key = generate_hex_api_key()?;
        let profile = ServiceProfile {
            api_key,
            port,
            instance_suffix,
        };
        write_profile_atomic(&profile_path, &profile)?;
        Ok(Self {
            profile,
            profile_path,
        })
    }

    pub fn api_key(&self) -> &str {
        &self.profile.api_key
    }

    pub fn verify_token(&self, candidate: &str) -> bool {
        constant_time_eq(self.profile.api_key.as_bytes(), candidate.as_bytes())
    }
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
    fn generates_and_reuses_api_key_in_service_profile() {
        let tmp = TempDir::new().unwrap();
        let auth1 = AuthConfig::load_or_init(tmp.path(), 9380, Some("s1".into()), None).unwrap();
        assert_eq!(auth1.api_key().len(), 64);
        assert!(
            auth1
                .api_key()
                .chars()
                .all(|c| matches!(c, '0'..='9' | 'a'..='f'))
        );
        assert!(auth1.profile_path.is_file());

        // Second init without env key reuses existing key and updates port/suffix if changed.
        let auth2 = AuthConfig::load_or_init(tmp.path(), 9400, Some("s2".into()), None).unwrap();
        assert_eq!(auth2.api_key(), auth1.api_key());
        assert_eq!(auth2.profile.port, 9400);
        assert_eq!(auth2.profile.instance_suffix.as_deref(), Some("s2"));

        let saved: ServiceProfile =
            serde_json::from_str(&fs::read_to_string(&auth2.profile_path).unwrap()).unwrap();
        assert_eq!(saved, auth2.profile);
    }

    #[test]
    fn regenerates_when_existing_profile_has_empty_key() {
        let tmp = TempDir::new().unwrap();
        let profile_path = tmp.path().join("service-profile.json");
        fs::write(&profile_path, r#"{"api_key":"   ","port":9380}"#).unwrap();

        let auth = AuthConfig::load_or_init(tmp.path(), 9380, None, None).unwrap();
        assert_eq!(auth.api_key().len(), 64);
        assert_ne!(auth.api_key().trim(), "");
    }

    #[test]
    fn env_api_key_overrides_and_persists_profile() {
        let tmp = TempDir::new().unwrap();
        let auth1 = AuthConfig::load_or_init(tmp.path(), 9380, None, None).unwrap();
        let auth2 =
            AuthConfig::load_or_init(tmp.path(), 9381, Some("x".into()), Some("env-override-key"))
                .unwrap();

        assert_ne!(auth1.api_key(), auth2.api_key());
        assert_eq!(auth2.api_key(), "env-override-key");

        let auth3 = AuthConfig::load_or_init(tmp.path(), 9381, Some("x".into()), None).unwrap();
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
