use std::path::{Path, PathBuf};
use std::str::FromStr;

use url::{Host, Url};

pub const DEFAULT_PORT: u16 = 9380;
pub const DEFAULT_IDLE_TTL_SECS: u64 = 0;
pub const DEFAULT_ELICITATION_TIMEOUT_SECS: u64 = 300;
pub const DEFAULT_MAX_ATTACHMENT_BYTES: usize = 10 * 1024 * 1024;
pub const DEFAULT_PLUGIN_HEARTBEAT_INTERVAL_SECS: u64 = 15;
pub const DEFAULT_PLUGIN_HEARTBEAT_TIMEOUT_SECS: u64 = 10;
pub const DEFAULT_PLUGIN_STORE_INDEX_URL: &str = "https://raw.githubusercontent.com/eucli-projects/eucli-agent-scheduler-plugins/main/registry/index.json";
pub const DEFAULT_PLUGIN_STORE_ALLOWED_HOSTS: &[&str] = &[
    "github.com",
    "objects.githubusercontent.com",
    "raw.githubusercontent.com",
    "release-assets.githubusercontent.com",
];

pub fn default_plugin_store_allowed_hosts() -> Vec<String> {
    DEFAULT_PLUGIN_STORE_ALLOWED_HOSTS
        .iter()
        .map(|host| (*host).to_string())
        .collect()
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ServerConfig {
    pub host: String,
    pub port: u16,
    /// Explicit port override supplied via environment or `launch.local.json`.
    /// When `None`, `<data_dir>/service-profile.json` owns the persisted port.
    pub port_override: Option<u16>,
    pub data_dir: PathBuf,
    pub instance_suffix: Option<String>,
    pub api_key: Option<String>,
    pub default_idle_ttl_secs: u64,
    pub default_permission_timeout_secs: u64,
    pub default_elicitation_timeout_secs: u64,
    pub max_attachment_bytes: usize,
    pub plugin_store_index_url: Option<String>,
    pub plugin_store_allowed_hosts: Vec<String>,
    pub plugin_heartbeat_interval_secs: u64,
    pub plugin_heartbeat_timeout_secs: u64,
}

/// Default data directory anchored next to the running executable.
pub fn default_data_dir() -> PathBuf {
    default_data_dir_for_exe(std::env::current_exe().ok().as_deref())
}

/// Resolves `<exe_dir>/data` anchored next to the running executable.
/// Matches FastWindow v5 `service-app` layout (`<apps>/<id>/package/data/service-profile.json`),
/// where store overlay updates preserve the `data/` directory inside `package/`.
/// Falls back to relative `data` when no usable executable directory is available.
pub fn default_data_dir_for_exe(exe_path: Option<&Path>) -> PathBuf {
    let Some(dir) = exe_path
        .and_then(Path::parent)
        .filter(|dir| !dir.as_os_str().is_empty())
    else {
        return PathBuf::from("data");
    };
    dir.join("data")
}

impl Default for ServerConfig {
    fn default() -> Self {
        Self {
            host: "127.0.0.1".to_string(),
            port: DEFAULT_PORT,
            port_override: None,
            data_dir: default_data_dir(),
            instance_suffix: None,
            api_key: None,
            default_idle_ttl_secs: DEFAULT_IDLE_TTL_SECS,
            default_permission_timeout_secs: 300,
            default_elicitation_timeout_secs: DEFAULT_ELICITATION_TIMEOUT_SECS,
            max_attachment_bytes: DEFAULT_MAX_ATTACHMENT_BYTES,
            plugin_store_index_url: Some(DEFAULT_PLUGIN_STORE_INDEX_URL.to_string()),
            plugin_store_allowed_hosts: default_plugin_store_allowed_hosts(),
            plugin_heartbeat_interval_secs: DEFAULT_PLUGIN_HEARTBEAT_INTERVAL_SECS,
            plugin_heartbeat_timeout_secs: DEFAULT_PLUGIN_HEARTBEAT_TIMEOUT_SECS,
        }
    }
}

pub fn validate_instance_suffix(raw: &str) -> Result<String, String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err("instance suffix must not be empty".to_string());
    }
    let mut chars = trimmed.chars();
    let Some(first) = chars.next() else {
        return Err("instance suffix must not be empty".to_string());
    };
    if !first.is_ascii_alphanumeric() {
        return Err(format!(
            "invalid instance suffix '{trimmed}': must start with ASCII alphanumeric"
        ));
    }
    if !chars.all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-')) {
        return Err(format!(
            "invalid instance suffix '{trimmed}': only ASCII alphanumeric and . _ - are allowed"
        ));
    }
    Ok(trimmed.to_string())
}

fn non_empty_env<F>(get_env: &F, keys: &[&str]) -> Option<String>
where
    F: Fn(&str) -> Option<String>,
{
    keys.iter()
        .find_map(|key| get_env(key).filter(|v| !v.trim().is_empty()))
}

fn parse_non_negative<T, F>(get_env: &F, key: &str, default: T) -> Result<T, String>
where
    T: FromStr,
    F: Fn(&str) -> Option<String>,
{
    let Some(raw) = non_empty_env(get_env, &[key]) else {
        return Ok(default);
    };
    raw.trim()
        .parse()
        .map_err(|_| format!("invalid {key} '{raw}': expected non-negative integer"))
}

fn parse_positive<T, F>(get_env: &F, key: &str, default: T) -> Result<T, String>
where
    T: FromStr + PartialEq + From<u8>,
    F: Fn(&str) -> Option<String>,
{
    let Some(raw) = non_empty_env(get_env, &[key]) else {
        return Ok(default);
    };
    let parsed: T = raw
        .trim()
        .parse()
        .map_err(|_| format!("invalid {key} '{raw}': expected positive integer"))?;
    if parsed == T::from(0u8) {
        return Err(format!("invalid {key} '{raw}': must be at least 1"));
    }
    Ok(parsed)
}

fn parse_store_index_url<F>(get_env: &F, key: &str) -> Result<Option<String>, String>
where
    F: Fn(&str) -> Option<String>,
{
    let Some(raw) = non_empty_env(get_env, &[key]) else {
        return Ok(Some(DEFAULT_PLUGIN_STORE_INDEX_URL.to_string()));
    };
    let trimmed = raw.trim();
    if trimmed.eq_ignore_ascii_case("none")
        || trimmed.eq_ignore_ascii_case("off")
        || trimmed.eq_ignore_ascii_case("disabled")
    {
        return Ok(None);
    }
    let parsed = Url::parse(trimmed).map_err(|err| format!("invalid {key} '{raw}': {err}"))?;
    if !matches!(parsed.scheme(), "http" | "https") || parsed.host_str().is_none() {
        return Err(format!(
            "invalid {key} '{raw}': expected http(s) URL with host"
        ));
    }
    Ok(Some(trimmed.to_string()))
}

fn parse_store_allowed_hosts<F>(get_env: &F, key: &str) -> Result<Vec<String>, String>
where
    F: Fn(&str) -> Option<String>,
{
    let Some(raw) = non_empty_env(get_env, &[key]) else {
        return Ok(default_plugin_store_allowed_hosts());
    };
    let mut hosts = Vec::new();
    for entry in raw.split(',') {
        let host = entry.trim().to_ascii_lowercase();
        if host.is_empty() {
            return Err(format!("invalid {key} '{raw}': empty host entry"));
        }
        Host::parse(&host).map_err(|err| format!("invalid {key} host '{host}': {err}"))?;
        hosts.push(host);
    }
    Ok(hosts)
}

pub fn load_config_from_env<F>(get_env: F) -> Result<ServerConfig, String>
where
    F: Fn(&str) -> Option<String>,
{
    load_config_from_env_with_exe(get_env, std::env::current_exe().ok().as_deref())
}

pub fn load_config_from_env_with_exe<F>(
    get_env: F,
    exe_path: Option<&Path>,
) -> Result<ServerConfig, String>
where
    F: Fn(&str) -> Option<String>,
{
    let launch = crate::launch_config::LaunchConfig::load_for_exe(exe_path)?;

    let host = non_empty_env(&get_env, &["EUCLI_AGENT_SCHEDULER_HOST"])
        .map(|v| v.trim().to_string())
        .unwrap_or_else(|| "127.0.0.1".to_string());

    let port_override: Option<u16> = match non_empty_env(&get_env, &["EUCLI_AGENT_SCHEDULER_PORT"])
    {
        Some(port_raw) => {
            let parsed: u16 = port_raw
                .trim()
                .parse()
                .map_err(|_| format!("invalid port '{port_raw}'"))?;
            if parsed == 0 {
                return Err("port must be between 1 and 65535".to_string());
            }
            Some(parsed)
        }
        None => launch.port,
    };
    let port = port_override.unwrap_or(DEFAULT_PORT);

    let data_dir = non_empty_env(&get_env, &["EUCLI_AGENT_SCHEDULER_DATA_DIR"])
        .map(|v| PathBuf::from(v.trim()))
        .or(launch.data_dir)
        .unwrap_or_else(|| default_data_dir_for_exe(exe_path));

    let instance_suffix = match get_env("EUCLI_AGENT_SCHEDULER_INSTANCE_SUFFIX") {
        Some(v) => Some(validate_instance_suffix(&v)?),
        None => launch.instance,
    };

    let api_key =
        non_empty_env(&get_env, &["EUCLI_AGENT_SCHEDULER_API_KEY"]).map(|v| v.trim().to_string());

    let default_idle_ttl_secs: u64 = parse_non_negative(
        &get_env,
        "EUCLI_AGENT_SCHEDULER_IDLE_TTL_SECS",
        DEFAULT_IDLE_TTL_SECS,
    )?;
    let default_permission_timeout_secs: u64 = parse_positive(
        &get_env,
        "EUCLI_AGENT_SCHEDULER_PERMISSION_TIMEOUT_SECS",
        300,
    )?;
    let default_elicitation_timeout_secs: u64 = parse_positive(
        &get_env,
        "EUCLI_AGENT_SCHEDULER_ELICITATION_TIMEOUT_SECS",
        DEFAULT_ELICITATION_TIMEOUT_SECS,
    )?;
    let max_attachment_bytes: usize = parse_positive(
        &get_env,
        "EUCLI_AGENT_SCHEDULER_MAX_ATTACHMENT_BYTES",
        DEFAULT_MAX_ATTACHMENT_BYTES,
    )?;
    let plugin_store_index_url =
        parse_store_index_url(&get_env, "EUCLI_AGENT_SCHEDULER_STORE_INDEX_URL")?;
    let plugin_store_allowed_hosts =
        parse_store_allowed_hosts(&get_env, "EUCLI_AGENT_SCHEDULER_STORE_ALLOWED_HOSTS")?;
    let plugin_heartbeat_interval_secs: u64 = parse_positive(
        &get_env,
        "EUCLI_AGENT_SCHEDULER_PLUGIN_HEARTBEAT_SECS",
        DEFAULT_PLUGIN_HEARTBEAT_INTERVAL_SECS,
    )?;
    let plugin_heartbeat_timeout_secs: u64 = parse_positive(
        &get_env,
        "EUCLI_AGENT_SCHEDULER_PLUGIN_HEARTBEAT_TIMEOUT_SECS",
        DEFAULT_PLUGIN_HEARTBEAT_TIMEOUT_SECS,
    )?;

    Ok(ServerConfig {
        host,
        port,
        port_override,
        data_dir,
        instance_suffix,
        api_key,
        default_idle_ttl_secs,
        default_permission_timeout_secs,
        default_elicitation_timeout_secs,
        max_attachment_bytes,
        plugin_store_index_url,
        plugin_store_allowed_hosts,
        plugin_heartbeat_interval_secs,
        plugin_heartbeat_timeout_secs,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;
    use std::fs;
    use tempfile::tempdir;

    fn load_with(entries: &[(&str, &str)], exe: &Path) -> Result<ServerConfig, String> {
        let env: HashMap<&str, &str> = entries.iter().copied().collect();
        load_config_from_env_with_exe(|k| env.get(k).map(|s| (*s).to_string()), Some(exe))
    }

    #[test]
    fn rejects_invalid_instance_suffix_without_fallback() {
        for bad in ["", "   ", "../escape", "-leading-dash", "bad suffix"] {
            assert!(validate_instance_suffix(bad).is_err());
        }
        assert_eq!(
            validate_instance_suffix("001-onboard").unwrap(),
            "001-onboard"
        );
    }

    #[test]
    fn loads_defaults_when_env_is_empty() {
        let dir = tempdir().unwrap();
        let exe = dir.path().join("eucli-agent-scheduler");
        let cfg = load_with(&[], &exe).unwrap();
        assert_eq!(cfg.host, "127.0.0.1");
        assert_eq!(cfg.port, 9380);
        assert_eq!(cfg.port_override, None);
        assert_eq!(cfg.data_dir, dir.path().join("data"));
        assert_eq!(cfg.instance_suffix, None);
        assert_eq!(cfg.default_idle_ttl_secs, 0);
        assert_eq!(ServerConfig::default().default_idle_ttl_secs, 0);
        assert_eq!(cfg.default_elicitation_timeout_secs, 300);

        let explicit_zero =
            load_with(&[("EUCLI_AGENT_SCHEDULER_IDLE_TTL_SECS", "0")], &exe).unwrap();
        assert_eq!(explicit_zero.default_idle_ttl_secs, 0);
        assert_eq!(cfg.max_attachment_bytes, 10 * 1024 * 1024);
        assert_eq!(
            cfg.plugin_store_index_url.as_deref(),
            Some(DEFAULT_PLUGIN_STORE_INDEX_URL)
        );
        assert_eq!(
            cfg.plugin_store_allowed_hosts,
            default_plugin_store_allowed_hosts()
        );
        assert_eq!(cfg.plugin_heartbeat_interval_secs, 15);
        assert_eq!(cfg.plugin_heartbeat_timeout_secs, 10);
    }

    #[test]
    fn store_index_url_supports_explicit_disable() {
        let dir = tempdir().unwrap();
        let exe = dir.path().join("eucli-agent-scheduler");
        for sentinel in ["none", "OFF", "Disabled"] {
            let cfg =
                load_with(&[("EUCLI_AGENT_SCHEDULER_STORE_INDEX_URL", sentinel)], &exe).unwrap();
            assert_eq!(cfg.plugin_store_index_url, None);
        }
    }

    #[test]
    fn default_data_dir_anchors_to_executable_directory() {
        let exe = Path::new("/opt/eucli/eucli-agent-scheduler");
        let packaged = Path::new("/opt/eucli/package/eucli-agent-scheduler");
        assert_eq!(
            default_data_dir_for_exe(Some(exe)),
            PathBuf::from("/opt/eucli/data")
        );
        assert_eq!(
            default_data_dir_for_exe(Some(packaged)),
            PathBuf::from("/opt/eucli/package/data")
        );
        assert_eq!(default_data_dir_for_exe(None), PathBuf::from("data"));
        assert_eq!(
            default_data_dir_for_exe(Some(Path::new("eucli-agent-scheduler"))),
            PathBuf::from("data")
        );
        assert_eq!(
            load_with(&[], exe).unwrap().data_dir,
            PathBuf::from("/opt/eucli/data")
        );
        let cfg = load_with(&[("EUCLI_AGENT_SCHEDULER_DATA_DIR", "/custom/data")], exe).unwrap();
        assert_eq!(cfg.data_dir, PathBuf::from("/custom/data"));
    }

    #[test]
    fn loads_launch_config_adjacent_to_executable() {
        let dir = tempdir().unwrap();
        let data_dir = dir.path().join("isolated-data");
        let exe = dir.path().join("eucli-agent-scheduler");
        let launch_json = serde_json::json!({
            "instance": "001-smoke", "dataDir": data_dir.to_string_lossy(), "port": 20401
        })
        .to_string();
        fs::write(dir.path().join("launch.local.json"), launch_json).unwrap();
        let cfg = load_with(&[], &exe).unwrap();
        assert_eq!(cfg.port, 20401);
        assert_eq!(cfg.port_override, Some(20401));
        assert_eq!(cfg.data_dir, data_dir);
        assert_eq!(cfg.instance_suffix.as_deref(), Some("001-smoke"));
    }

    #[test]
    fn scheduler_env_overrides_launch_config() {
        let dir = tempdir().unwrap();
        let exe = dir.path().join("eucli-agent-scheduler");
        let launch_json = serde_json::json!({
            "instance": "from-launch",
            "dataDir": dir.path().join("from-launch").to_string_lossy(),
            "port": 20401
        })
        .to_string();
        fs::write(dir.path().join("launch.local.json"), launch_json).unwrap();

        let cfg = load_with(
            &[
                ("EUCLI_AGENT_SCHEDULER_HOST", "0.0.0.0"),
                ("EUCLI_AGENT_SCHEDULER_PORT", "9999"),
                ("EUCLI_AGENT_SCHEDULER_DATA_DIR", "/custom/data"),
                ("EUCLI_AGENT_SCHEDULER_INSTANCE_SUFFIX", "direct"),
                ("EUCLI_AGENT_SCHEDULER_API_KEY", "secret-key"),
                ("EUCLI_AGENT_SCHEDULER_IDLE_TTL_SECS", "600"),
                ("EUCLI_AGENT_SCHEDULER_PERMISSION_TIMEOUT_SECS", "120"),
                ("EUCLI_AGENT_SCHEDULER_ELICITATION_TIMEOUT_SECS", "180"),
                ("EUCLI_AGENT_SCHEDULER_MAX_ATTACHMENT_BYTES", "5242880"),
                (
                    "EUCLI_AGENT_SCHEDULER_STORE_INDEX_URL",
                    "https://raw.githubusercontent.com/eucli/index/main/plugins.json",
                ),
                (
                    "EUCLI_AGENT_SCHEDULER_STORE_ALLOWED_HOSTS",
                    "GitHub.com, 127.0.0.1",
                ),
                ("EUCLI_AGENT_SCHEDULER_PLUGIN_HEARTBEAT_SECS", "20"),
                ("EUCLI_AGENT_SCHEDULER_PLUGIN_HEARTBEAT_TIMEOUT_SECS", "5"),
            ],
            &exe,
        )
        .unwrap();
        assert_eq!(cfg.host, "0.0.0.0");
        assert_eq!(cfg.port, 9999);
        assert_eq!(cfg.port_override, Some(9999));
        assert_eq!(cfg.data_dir, PathBuf::from("/custom/data"));
        assert_eq!(cfg.instance_suffix.as_deref(), Some("direct"));
        assert_eq!(cfg.api_key.as_deref(), Some("secret-key"));
        assert_eq!(cfg.default_idle_ttl_secs, 600);
        assert_eq!(cfg.default_permission_timeout_secs, 120);
        assert_eq!(cfg.default_elicitation_timeout_secs, 180);
        assert_eq!(cfg.max_attachment_bytes, 5_242_880);
        assert_eq!(
            cfg.plugin_store_index_url.as_deref(),
            Some("https://raw.githubusercontent.com/eucli/index/main/plugins.json")
        );
        assert_eq!(
            cfg.plugin_store_allowed_hosts,
            vec!["github.com", "127.0.0.1"]
        );
        assert_eq!(cfg.plugin_heartbeat_interval_secs, 20);
        assert_eq!(cfg.plugin_heartbeat_timeout_secs, 5);
    }

    #[test]
    fn fails_config_load_on_invalid_suffix_or_numeric_fields() {
        let dir = tempdir().unwrap();
        let exe = dir.path().join("eucli-agent-scheduler");
        for pair in [
            ("EUCLI_AGENT_SCHEDULER_INSTANCE_SUFFIX", "../bad"),
            ("EUCLI_AGENT_SCHEDULER_PORT", "0"),
            ("EUCLI_AGENT_SCHEDULER_IDLE_TTL_SECS", "abc"),
            ("EUCLI_AGENT_SCHEDULER_ELICITATION_TIMEOUT_SECS", "0"),
            ("EUCLI_AGENT_SCHEDULER_MAX_ATTACHMENT_BYTES", "0"),
            ("EUCLI_AGENT_SCHEDULER_PLUGIN_HEARTBEAT_SECS", "0"),
            ("EUCLI_AGENT_SCHEDULER_PLUGIN_HEARTBEAT_TIMEOUT_SECS", "bad"),
            (
                "EUCLI_AGENT_SCHEDULER_STORE_INDEX_URL",
                "file:///etc/passwd",
            ),
            ("EUCLI_AGENT_SCHEDULER_STORE_INDEX_URL", "not a url"),
            (
                "EUCLI_AGENT_SCHEDULER_STORE_ALLOWED_HOSTS",
                "github.com,,bad",
            ),
            (
                "EUCLI_AGENT_SCHEDULER_STORE_ALLOWED_HOSTS",
                "https://github.com",
            ),
        ] {
            assert!(
                load_with(&[pair], &exe).is_err(),
                "expected {pair:?} to fail"
            );
        }
    }
}
