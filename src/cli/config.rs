//! Client configuration loading, persistence, and connection resolution for
//! the `eucli-as` command-line client.
//!
//! The module owns three responsibilities:
//! 1. Locating, reading, and atomically persisting the local client config file.
//! 2. Discovering the server-generated `service-profile.json` (port + API key).
//! 3. Resolving the effective server URL and API key through a strict precedence
//!    chain: command-line overrides > environment > config file > service
//!    profile > built-in defaults.

use std::fs::{self, OpenOptions};
use std::io::{ErrorKind, Write};
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::auth::ServiceProfile;
use crate::cli::CliError;

/// Environment variable selecting the local client config file.
const ENV_CONFIG: &str = "EUCLI_AS_CONFIG";
/// Environment variable selecting a `service-profile.json` file.
const ENV_PROFILE: &str = "EUCLI_AS_PROFILE";
/// Environment variable overriding the server base URL.
const ENV_SERVER: &str = "EUCLI_AS_SERVER";
/// Primary environment variable overriding the API key.
const ENV_KEY: &str = "EUCLI_AS_KEY";
/// Fallback environment variable overriding the API key.
const ENV_SCHEDULER_KEY: &str = "EUCLI_AGENT_SCHEDULER_API_KEY";
/// Data-root environment variables searched for a generated service profile.
const ENV_DATA_DIRS: [&str; 2] = ["EUCLI_AGENT_SCHEDULER_DATA_DIR", "EUCLI_CF_DATA_ROOT"];
/// Profile file name written by the server inside its data directory.
const SERVICE_PROFILE_FILE: &str = "service-profile.json";
/// Local data directory used when the server runs from the current directory.
const LOCAL_DATA_DIR: &str = ".eucli-agent-scheduler-data";
/// Server base URL used when nothing else is configured.
const DEFAULT_SERVER: &str = "http://127.0.0.1:9380";
/// Config file used when no user config directory can be determined.
const FALLBACK_CONFIG_FILE: &str = ".eucli-as-config.json";

/// Contents of the local client config file (`eucli-as client set ...`).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ClientConfigFile {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub server: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub api_key: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub profile_path: Option<PathBuf>,
}

/// Connection settings supplied directly on the command line.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ClientOverrides {
    pub config_path: Option<PathBuf>,
    pub server: Option<String>,
    pub api_key: Option<String>,
    pub profile_path: Option<PathBuf>,
}

/// Effective connection settings after applying the precedence chain.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResolvedConnection {
    /// Normalized base URL without a trailing `/` (e.g. `http://127.0.0.1:9380`).
    pub server: String,
    pub api_key: Option<String>,
    pub config_path: PathBuf,
    pub profile_path: Option<PathBuf>,
}

impl ResolvedConnection {
    /// Return the API key, or fail with actionable guidance when it is absent.
    pub fn require_api_key(&self) -> Result<&str, CliError> {
        match self.api_key.as_deref() {
            Some(key) if !key.trim().is_empty() => Ok(key),
            _ => Err(CliError::Config(
                "missing API key: pass --key, set EUCLI_AS_KEY, run 'eucli-as client set key <KEY>', or point --profile to service-profile.json"
                    .to_string(),
            )),
        }
    }
}

/// Masked, serializable view of the local client config for `client show`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ClientConfigView {
    pub config_path: PathBuf,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub server: Option<String>,
    pub has_api_key: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub api_key_preview: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub profile_path: Option<PathBuf>,
}

// ---------------------------------------------------------------------------
// Default config path
// ---------------------------------------------------------------------------

/// Resolve the default local config path from the process environment.
pub fn default_config_path() -> PathBuf {
    default_config_path_with(|name| std::env::var(name).ok())
}

/// Resolve the default local config path from an injectable environment lookup.
///
/// Precedence: `EUCLI_AS_CONFIG`, then the platform user config directory, then
/// a relative fallback file.
pub fn default_config_path_with<F>(get_env: F) -> PathBuf
where
    F: Fn(&str) -> Option<String>,
{
    if let Some(explicit) = env_value(&get_env, ENV_CONFIG) {
        return PathBuf::from(explicit);
    }

    if cfg!(windows) {
        if let Some(appdata) = env_value(&get_env, "APPDATA") {
            return config_file_in(PathBuf::from(appdata));
        }
        if let Some(userprofile) = env_value(&get_env, "USERPROFILE") {
            return config_file_in(PathBuf::from(userprofile).join(".config"));
        }
    } else {
        if let Some(xdg) = env_value(&get_env, "XDG_CONFIG_HOME") {
            return config_file_in(PathBuf::from(xdg));
        }
        if let Some(home) = env_value(&get_env, "HOME") {
            return config_file_in(PathBuf::from(home).join(".config"));
        }
    }

    PathBuf::from(FALLBACK_CONFIG_FILE)
}

fn config_file_in(base: impl AsRef<Path>) -> PathBuf {
    base.as_ref().join("eucli-as").join("config.json")
}

// ---------------------------------------------------------------------------
// URL normalization
// ---------------------------------------------------------------------------

/// Validate and normalize a server base URL.
///
/// The result is trimmed, keeps its `http://` or `https://` scheme, and never
/// ends with `/`.
pub fn normalize_server_url(raw: &str) -> Result<String, CliError> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err(CliError::InvalidArgument(
            "server URL must not be empty".to_string(),
        ));
    }

    let rest = match trimmed
        .strip_prefix("http://")
        .or_else(|| trimmed.strip_prefix("https://"))
    {
        Some(rest) => rest,
        None => {
            return Err(CliError::InvalidArgument(format!(
                "server URL must start with http:// or https:// (got {trimmed})"
            )));
        }
    };
    let scheme = &trimmed[..trimmed.len() - rest.len()];

    let rest = rest.trim_end_matches('/');
    if rest.is_empty() {
        return Err(CliError::InvalidArgument(
            "server URL must include a host".to_string(),
        ));
    }

    Ok(format!("{scheme}{rest}"))
}

// ---------------------------------------------------------------------------
// Config file persistence
// ---------------------------------------------------------------------------

/// Load the local config file, treating a missing file as an empty config.
pub fn load_config_file(path: &Path) -> Result<ClientConfigFile, CliError> {
    match fs::read_to_string(path) {
        Ok(raw) => serde_json::from_str(&raw).map_err(|source| {
            CliError::Config(format!(
                "invalid config JSON in {}: {source}",
                path.display()
            ))
        }),
        Err(source) if source.kind() == ErrorKind::NotFound => Ok(ClientConfigFile::default()),
        Err(source) => Err(CliError::Config(format!(
            "failed to read config file {}: {source}",
            path.display()
        ))),
    }
}

/// Persist the local config file via a temporary file and an atomic rename.
///
/// Parent directories are created on demand and the file is restricted to the
/// owner (`0o600`) on Unix.
pub fn save_config_file(path: &Path, cfg: &ClientConfigFile) -> Result<(), CliError> {
    if let Some(parent) = path
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
    {
        fs::create_dir_all(parent).map_err(|source| write_config_error(path, source))?;
    }

    let json = serde_json::to_string_pretty(cfg)?;
    let tmp_path = temp_path_for(path);

    if let Err(source) = write_temp_file(&tmp_path, &json) {
        let _ = fs::remove_file(&tmp_path);
        return Err(write_config_error(path, source));
    }

    // Windows rejects `rename` when the destination exists; remove it first.
    #[cfg(windows)]
    {
        if path.exists()
            && let Err(source) = fs::remove_file(path)
        {
            let _ = fs::remove_file(&tmp_path);
            return Err(write_config_error(path, source));
        }
    }

    if let Err(source) = fs::rename(&tmp_path, path) {
        let _ = fs::remove_file(&tmp_path);
        return Err(write_config_error(path, source));
    }

    Ok(())
}

fn write_config_error(path: &Path, source: std::io::Error) -> CliError {
    CliError::Config(format!(
        "failed to write config file {}: {source}",
        path.display()
    ))
}

fn temp_path_for(path: &Path) -> PathBuf {
    let mut raw = path.as_os_str().to_os_string();
    raw.push(format!(".tmp.{}", std::process::id()));
    PathBuf::from(raw)
}

fn write_temp_file(path: &Path, contents: &str) -> std::io::Result<()> {
    let mut options = OpenOptions::new();
    options.write(true).create(true).truncate(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt as _;
        options.mode(0o600);
    }

    let mut file = options.open(path)?;
    file.write_all(contents.as_bytes())?;
    file.write_all(b"\n")?;
    file.sync_all()
}

// ---------------------------------------------------------------------------
// Masking and display
// ---------------------------------------------------------------------------

/// Mask an API key for display: the first four and last four characters of
/// keys longer than eight characters, `****` otherwise.
pub fn mask_api_key(key: &str) -> String {
    let chars: Vec<char> = key.chars().collect();
    if chars.len() <= 8 {
        return "****".to_string();
    }
    let head: String = chars[..4].iter().collect();
    let tail: String = chars[chars.len() - 4..].iter().collect();
    format!("{head}...{tail}")
}

/// Build the masked config view emitted by `client show` / `client set`.
pub fn build_config_view(path: PathBuf, cfg: &ClientConfigFile) -> ClientConfigView {
    let api_key = cfg.api_key.as_deref().and_then(trimmed_ref);
    ClientConfigView {
        config_path: path,
        server: cfg
            .server
            .as_deref()
            .and_then(trimmed_ref)
            .map(str::to_string),
        has_api_key: api_key.is_some(),
        api_key_preview: api_key.map(mask_api_key),
        profile_path: cfg.profile_path.clone(),
    }
}

// ---------------------------------------------------------------------------
// Connection resolution
// ---------------------------------------------------------------------------

/// Resolve the effective connection settings from the process environment.
pub fn resolve_connection(overrides: &ClientOverrides) -> Result<ResolvedConnection, CliError> {
    resolve_connection_with(overrides, |name| std::env::var(name).ok())
}

/// Resolve the effective connection settings from an injectable environment.
///
/// Precedence for both the server URL and the API key is:
/// command-line override > environment > config file > service profile >
/// built-in default (server) / none (API key).
pub fn resolve_connection_with<F>(
    overrides: &ClientOverrides,
    get_env: F,
) -> Result<ResolvedConnection, CliError>
where
    F: Fn(&str) -> Option<String>,
{
    let config_path = overrides
        .config_path
        .clone()
        .unwrap_or_else(|| default_config_path_with(&get_env));
    let cfg = load_config_file(&config_path)?;

    let (profile_path, profile) = match load_selected_profile(overrides, &cfg, &get_env)? {
        Some((path, profile)) => (Some(path), Some(profile)),
        None => (None, None),
    };

    let server = normalize_server_url(&select_server(overrides, &cfg, profile.as_ref(), &get_env))?;
    let api_key = select_api_key(overrides, &cfg, profile.as_ref(), &get_env);

    Ok(ResolvedConnection {
        server,
        api_key,
        config_path,
        profile_path,
    })
}

/// Locate and load the service profile, if one is configured or discoverable.
///
/// Explicitly configured paths (override, environment, or config file) must
/// exist and parse; auto-discovered paths are only read when present.
fn load_selected_profile<F>(
    overrides: &ClientOverrides,
    cfg: &ClientConfigFile,
    get_env: &F,
) -> Result<Option<(PathBuf, ServiceProfile)>, CliError>
where
    F: Fn(&str) -> Option<String>,
{
    if let Some(path) = explicit_profile_path(overrides, cfg, get_env) {
        let profile = read_service_profile(&path)?;
        return Ok(Some((path, profile)));
    }

    match discover_profile_path(get_env) {
        Some(path) => {
            let profile = read_service_profile(&path)?;
            Ok(Some((path, profile)))
        }
        None => Ok(None),
    }
}

fn explicit_profile_path<F>(
    overrides: &ClientOverrides,
    cfg: &ClientConfigFile,
    get_env: &F,
) -> Option<PathBuf>
where
    F: Fn(&str) -> Option<String>,
{
    overrides
        .profile_path
        .clone()
        .filter(|path| !path.as_os_str().is_empty())
        .or_else(|| env_value(get_env, ENV_PROFILE).map(PathBuf::from))
        .or_else(|| {
            cfg.profile_path
                .clone()
                .filter(|path| !path.as_os_str().is_empty())
        })
}

fn discover_profile_path<F>(get_env: &F) -> Option<PathBuf>
where
    F: Fn(&str) -> Option<String>,
{
    for var in ENV_DATA_DIRS {
        if let Some(dir) = env_value(get_env, var) {
            let candidate = PathBuf::from(dir).join(SERVICE_PROFILE_FILE);
            if candidate.is_file() {
                return Some(candidate);
            }
        }
    }

    let local = PathBuf::from(LOCAL_DATA_DIR).join(SERVICE_PROFILE_FILE);
    local.is_file().then_some(local)
}

fn read_service_profile(path: &Path) -> Result<ServiceProfile, CliError> {
    let raw = fs::read_to_string(path).map_err(|source| {
        CliError::Config(format!(
            "failed to read service profile {}: {source}",
            path.display()
        ))
    })?;
    serde_json::from_str(&raw).map_err(|source| {
        CliError::Config(format!(
            "invalid service profile JSON in {}: {source}",
            path.display()
        ))
    })
}

fn select_server<F>(
    overrides: &ClientOverrides,
    cfg: &ClientConfigFile,
    profile: Option<&ServiceProfile>,
    get_env: &F,
) -> String
where
    F: Fn(&str) -> Option<String>,
{
    let profile_server = profile.map(|profile| format!("http://127.0.0.1:{}", profile.port));
    first_present([
        overrides.server.as_deref().and_then(trimmed_owned),
        env_value(get_env, ENV_SERVER),
        cfg.server.as_deref().and_then(trimmed_owned),
        profile_server,
    ])
    .unwrap_or_else(|| DEFAULT_SERVER.to_string())
}

fn select_api_key<F>(
    overrides: &ClientOverrides,
    cfg: &ClientConfigFile,
    profile: Option<&ServiceProfile>,
    get_env: &F,
) -> Option<String>
where
    F: Fn(&str) -> Option<String>,
{
    let profile_key = profile
        .map(|profile| profile.api_key.as_str())
        .and_then(trimmed_owned);
    first_present([
        overrides.api_key.as_deref().and_then(trimmed_owned),
        env_value(get_env, ENV_KEY),
        env_value(get_env, ENV_SCHEDULER_KEY),
        cfg.api_key.as_deref().and_then(trimmed_owned),
        profile_key,
    ])
}

fn first_present(candidates: impl IntoIterator<Item = Option<String>>) -> Option<String> {
    candidates.into_iter().flatten().next()
}

// ---------------------------------------------------------------------------
// Small string helpers
// ---------------------------------------------------------------------------

fn env_value<F>(get_env: &F, name: &str) -> Option<String>
where
    F: Fn(&str) -> Option<String>,
{
    get_env(name).and_then(|value| trimmed_owned(&value))
}

fn trimmed_ref(value: &str) -> Option<&str> {
    let trimmed = value.trim();
    if trimmed.is_empty() {
        None
    } else {
        Some(trimmed)
    }
}

fn trimmed_owned(value: &str) -> Option<String> {
    trimmed_ref(value).map(str::to_string)
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::TempDir;

    fn env_map<'a>(pairs: &'a [(&'a str, &'a str)]) -> impl Fn(&str) -> Option<String> + 'a {
        move |name| {
            pairs
                .iter()
                .find(|(key, _)| *key == name)
                .map(|(_, value)| (*value).to_string())
        }
    }

    fn no_env(_: &str) -> Option<String> {
        None
    }

    fn read_dir_names(dir: &Path) -> Vec<std::ffi::OsString> {
        let mut names: Vec<_> = fs::read_dir(dir)
            .unwrap()
            .map(|entry| entry.unwrap().file_name())
            .collect();
        names.sort();
        names
    }

    #[test]
    fn normalize_server_url_trims_and_rejects_bad_scheme() {
        assert_eq!(
            normalize_server_url("  http://127.0.0.1:9380/  ").unwrap(),
            "http://127.0.0.1:9380"
        );
        assert_eq!(
            normalize_server_url("https://scheduler.example///").unwrap(),
            "https://scheduler.example"
        );
        assert_eq!(
            normalize_server_url("http://127.0.0.1:9380/api/").unwrap(),
            "http://127.0.0.1:9380/api"
        );

        assert!(matches!(
            normalize_server_url("   "),
            Err(CliError::InvalidArgument(_))
        ));
        assert!(matches!(
            normalize_server_url("127.0.0.1:9380"),
            Err(CliError::InvalidArgument(_))
        ));
        assert!(matches!(
            normalize_server_url("ftp://127.0.0.1"),
            Err(CliError::InvalidArgument(_))
        ));
        assert!(matches!(
            normalize_server_url("http://"),
            Err(CliError::InvalidArgument(_))
        ));
        assert!(matches!(
            normalize_server_url("http:///"),
            Err(CliError::InvalidArgument(_))
        ));
    }

    #[test]
    fn save_and_load_config_file_roundtrip_and_missing_defaults() {
        let tmp = TempDir::new().unwrap();
        let dir = tmp.path().join("nested");
        let path = dir.join("config.json");

        assert_eq!(
            load_config_file(&path).unwrap(),
            ClientConfigFile::default()
        );

        let cfg = ClientConfigFile {
            server: Some("http://127.0.0.1:9380".to_string()),
            api_key: Some("secret-key-value".to_string()),
            profile_path: Some(tmp.path().join("service-profile.json")),
        };
        save_config_file(&path, &cfg).unwrap();
        assert_eq!(load_config_file(&path).unwrap(), cfg);

        let overwritten = ClientConfigFile {
            server: Some("https://scheduler.example".to_string()),
            api_key: None,
            profile_path: None,
        };
        save_config_file(&path, &overwritten).unwrap();
        assert_eq!(load_config_file(&path).unwrap(), overwritten);
        assert_eq!(
            read_dir_names(&dir),
            vec![std::ffi::OsString::from("config.json")]
        );

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            let mode = fs::metadata(&path).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode, 0o600);
        }

        fs::write(&path, "{not valid json").unwrap();
        assert!(matches!(load_config_file(&path), Err(CliError::Config(_))));
    }

    #[test]
    fn resolve_connection_respects_priority_chain() {
        let tmp = TempDir::new().unwrap();
        let config_path = tmp.path().join("config.json");
        fs::write(
            &config_path,
            r#"{"server":"http://config-host:7000","api_key":"config-key-0001"}"#,
        )
        .unwrap();

        let data_dir = tmp.path().join("data");
        fs::create_dir(&data_dir).unwrap();
        let discovered_profile = data_dir.join(SERVICE_PROFILE_FILE);
        fs::write(
            &discovered_profile,
            r#"{"api_key":"profile-key-0001","port":9123}"#,
        )
        .unwrap();
        let data_dir_str = data_dir.to_str().unwrap();

        // 1. Command-line overrides beat every other source.
        let overrides = ClientOverrides {
            config_path: Some(config_path.clone()),
            server: Some("  http://cli-host:9000/  ".to_string()),
            api_key: Some("cli-key-0001".to_string()),
            profile_path: None,
        };
        let env = [
            ("EUCLI_AGENT_SCHEDULER_DATA_DIR", data_dir_str),
            ("EUCLI_AS_SERVER", "http://env-host:8000"),
            ("EUCLI_AS_KEY", "env-key-0001"),
        ];
        let resolved = resolve_connection_with(&overrides, env_map(&env)).unwrap();
        assert_eq!(resolved.server, "http://cli-host:9000");
        assert_eq!(resolved.api_key.as_deref(), Some("cli-key-0001"));
        assert_eq!(resolved.config_path, config_path);
        assert_eq!(
            resolved.profile_path.as_deref(),
            Some(discovered_profile.as_path())
        );

        // 2. Environment beats the config file and the service profile.
        let overrides = ClientOverrides {
            config_path: Some(config_path.clone()),
            ..ClientOverrides::default()
        };
        let resolved = resolve_connection_with(&overrides, env_map(&env)).unwrap();
        assert_eq!(resolved.server, "http://env-host:8000");
        assert_eq!(resolved.api_key.as_deref(), Some("env-key-0001"));

        // `EUCLI_AS_KEY` wins over `EUCLI_AGENT_SCHEDULER_API_KEY`.
        let env_with_fallback_key = [
            ("EUCLI_AGENT_SCHEDULER_DATA_DIR", data_dir_str),
            ("EUCLI_AS_SERVER", "http://env-host:8000"),
            ("EUCLI_AS_KEY", "env-key-0001"),
            ("EUCLI_AGENT_SCHEDULER_API_KEY", "scheduler-key-0001"),
        ];
        let resolved =
            resolve_connection_with(&overrides, env_map(&env_with_fallback_key)).unwrap();
        assert_eq!(resolved.api_key.as_deref(), Some("env-key-0001"));

        // The scheduler fallback key is used when `EUCLI_AS_KEY` is absent.
        let env_fallback_key = [
            ("EUCLI_AGENT_SCHEDULER_DATA_DIR", data_dir_str),
            ("EUCLI_AS_SERVER", "http://env-host:8000"),
            ("EUCLI_AGENT_SCHEDULER_API_KEY", "scheduler-key-0001"),
        ];
        let resolved = resolve_connection_with(&overrides, env_map(&env_fallback_key)).unwrap();
        assert_eq!(resolved.api_key.as_deref(), Some("scheduler-key-0001"));

        // 3. Config file beats the service profile.
        let env_data_only = [("EUCLI_AGENT_SCHEDULER_DATA_DIR", data_dir_str)];
        let resolved = resolve_connection_with(&overrides, env_map(&env_data_only)).unwrap();
        assert_eq!(resolved.server, "http://config-host:7000");
        assert_eq!(resolved.api_key.as_deref(), Some("config-key-0001"));
        assert_eq!(
            resolved.profile_path.as_deref(),
            Some(discovered_profile.as_path())
        );

        // 4. Service profile beats the built-in default when the config is empty.
        let empty_config_path = tmp.path().join("absent.json");
        let overrides = ClientOverrides {
            config_path: Some(empty_config_path.clone()),
            ..ClientOverrides::default()
        };
        let resolved = resolve_connection_with(&overrides, env_map(&env_data_only)).unwrap();
        assert_eq!(resolved.server, "http://127.0.0.1:9123");
        assert_eq!(resolved.api_key.as_deref(), Some("profile-key-0001"));
        assert_eq!(
            resolved.profile_path.as_deref(),
            Some(discovered_profile.as_path())
        );

        // 5. Built-in defaults when nothing is configured anywhere.
        let resolved = resolve_connection_with(&overrides, no_env).unwrap();
        assert_eq!(resolved.server, DEFAULT_SERVER);
        assert_eq!(resolved.api_key, None);
        assert_eq!(resolved.profile_path, None);
    }

    #[test]
    fn resolve_connection_reads_port_and_key_from_explicit_profile() {
        let tmp = TempDir::new().unwrap();
        let config_path = tmp.path().join("config.json");
        let profile_path = tmp.path().join(SERVICE_PROFILE_FILE);
        fs::write(
            &profile_path,
            r#"{"api_key":" explicit-profile-key ","port":9555}"#,
        )
        .unwrap();

        let overrides = ClientOverrides {
            config_path: Some(config_path.clone()),
            profile_path: Some(profile_path.clone()),
            ..ClientOverrides::default()
        };
        let resolved = resolve_connection_with(&overrides, no_env).unwrap();
        assert_eq!(resolved.server, "http://127.0.0.1:9555");
        assert_eq!(resolved.api_key.as_deref(), Some("explicit-profile-key"));
        assert_eq!(resolved.profile_path, Some(profile_path.clone()));

        // An explicit override wins over an explicit environment profile path.
        let broken_profile = tmp.path().join("broken-profile.json");
        fs::write(&broken_profile, "{}").unwrap();
        let env = [("EUCLI_AS_PROFILE", broken_profile.to_str().unwrap())];
        let resolved = resolve_connection_with(&overrides, env_map(&env)).unwrap();
        assert_eq!(resolved.profile_path, Some(profile_path.clone()));
        assert_eq!(resolved.api_key.as_deref(), Some("explicit-profile-key"));

        // An explicit environment profile path must exist and parse.
        let overrides = ClientOverrides {
            config_path: Some(config_path.clone()),
            ..ClientOverrides::default()
        };
        let env = [("EUCLI_AS_PROFILE", broken_profile.to_str().unwrap())];
        assert!(matches!(
            resolve_connection_with(&overrides, env_map(&env)),
            Err(CliError::Config(_))
        ));
        let missing_profile = tmp.path().join("missing-profile.json");
        let env = [("EUCLI_AS_PROFILE", missing_profile.to_str().unwrap())];
        assert!(matches!(
            resolve_connection_with(&overrides, env_map(&env)),
            Err(CliError::Config(_))
        ));

        // A profile path stored in the config file is explicit as well.
        fs::write(
            &config_path,
            serde_json::json!({ "profile_path": missing_profile }).to_string(),
        )
        .unwrap();
        assert!(matches!(
            resolve_connection_with(&overrides, no_env),
            Err(CliError::Config(_))
        ));

        // A missing override profile path is rejected instead of being ignored.
        let overrides = ClientOverrides {
            config_path: Some(config_path),
            profile_path: Some(missing_profile),
            ..ClientOverrides::default()
        };
        assert!(matches!(
            resolve_connection_with(&overrides, no_env),
            Err(CliError::Config(_))
        ));
    }

    #[test]
    fn mask_api_key_handles_short_and_long_keys() {
        assert_eq!(mask_api_key(""), "****");
        assert_eq!(mask_api_key("12345678"), "****");
        assert_eq!(mask_api_key("123456789"), "1234...6789");
        assert_eq!(
            mask_api_key("0123456789abcdef0123456789abcdef"),
            "0123...cdef"
        );
        // Length is measured in characters, so multi-byte keys never panic.
        assert_eq!(mask_api_key("密钥密钥密钥"), "****");
    }

    #[test]
    fn build_config_view_masks_api_key_and_omits_absent_fields() {
        let cfg = ClientConfigFile {
            server: Some(" http://127.0.0.1:9380 ".to_string()),
            api_key: Some("super-secret-key".to_string()),
            profile_path: None,
        };
        let view = build_config_view(PathBuf::from("config.json"), &cfg);
        assert_eq!(view.server.as_deref(), Some("http://127.0.0.1:9380"));
        assert!(view.has_api_key);
        assert_eq!(view.api_key_preview.as_deref(), Some("supe...-key"));
        assert_eq!(view.profile_path, None);

        let view = build_config_view(PathBuf::from("config.json"), &ClientConfigFile::default());
        assert!(!view.has_api_key);
        assert_eq!(view.api_key_preview, None);
        let json = serde_json::to_value(&view).unwrap();
        assert!(json.get("server").is_none());
        assert!(json.get("api_key_preview").is_none());
        assert!(json.get("profile_path").is_none());
    }

    #[test]
    fn default_config_path_with_respects_env_priority() {
        let env = [("EUCLI_AS_CONFIG", "custom/config.json")];
        assert_eq!(
            default_config_path_with(env_map(&env)),
            PathBuf::from("custom/config.json")
        );

        #[cfg(windows)]
        {
            let appdata = r"C:\Users\demo\AppData\Roaming";
            let env = [("APPDATA", appdata)];
            assert_eq!(
                default_config_path_with(env_map(&env)),
                PathBuf::from(appdata).join("eucli-as").join("config.json")
            );

            let userprofile = r"C:\Users\demo";
            let env = [("USERPROFILE", userprofile)];
            assert_eq!(
                default_config_path_with(env_map(&env)),
                PathBuf::from(userprofile)
                    .join(".config")
                    .join("eucli-as")
                    .join("config.json")
            );
        }

        #[cfg(not(windows))]
        {
            let xdg = "/home/demo/.config";
            let env = [("XDG_CONFIG_HOME", xdg)];
            assert_eq!(
                default_config_path_with(env_map(&env)),
                PathBuf::from(xdg).join("eucli-as").join("config.json")
            );

            let home = "/home/demo";
            let env = [("HOME", home)];
            assert_eq!(
                default_config_path_with(env_map(&env)),
                PathBuf::from(home)
                    .join(".config")
                    .join("eucli-as")
                    .join("config.json")
            );
        }

        assert_eq!(
            default_config_path_with(no_env),
            PathBuf::from(FALLBACK_CONFIG_FILE)
        );
    }

    #[test]
    fn require_api_key_errors_clearly_when_absent() {
        let base = ResolvedConnection {
            server: DEFAULT_SERVER.to_string(),
            api_key: None,
            config_path: PathBuf::from("config.json"),
            profile_path: None,
        };

        match base.require_api_key() {
            Err(CliError::Config(message)) => {
                assert!(message.contains("missing API key"));
                assert!(message.contains("EUCLI_AS_KEY"));
                assert!(message.contains("client set key"));
                assert!(message.contains("service-profile.json"));
            }
            other => panic!("expected a config error, got {other:?}"),
        }

        let blank = ResolvedConnection {
            api_key: Some("   ".to_string()),
            ..base.clone()
        };
        assert!(matches!(blank.require_api_key(), Err(CliError::Config(_))));

        let with_key = ResolvedConnection {
            api_key: Some("abc123".to_string()),
            ..base
        };
        assert_eq!(with_key.require_api_key().unwrap(), "abc123");
    }
}
