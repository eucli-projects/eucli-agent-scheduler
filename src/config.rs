use std::path::{Path, PathBuf};

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ServerConfig {
    pub host: String,
    pub port: u16,
    pub data_dir: PathBuf,
    pub instance_suffix: Option<String>,
    pub api_key: Option<String>,
    pub max_concurrent_sessions: usize,
    pub default_idle_ttl_secs: u64,
    pub default_permission_timeout_secs: u64,
    pub agents_file: Option<PathBuf>,
}

/// Default data directory anchored next to the running executable.
pub fn default_data_dir() -> PathBuf {
    default_data_dir_for_exe(std::env::current_exe().ok().as_deref())
}

/// Resolves `<exe_dir>/data`, falling back to a relative `data` directory when
/// no usable executable directory is available.
pub fn default_data_dir_for_exe(exe_path: Option<&Path>) -> PathBuf {
    exe_path
        .and_then(Path::parent)
        .filter(|dir| !dir.as_os_str().is_empty())
        .map_or_else(|| PathBuf::from("data"), |dir| dir.join("data"))
}

impl Default for ServerConfig {
    fn default() -> Self {
        Self {
            host: "127.0.0.1".to_string(),
            port: 9380,
            data_dir: default_data_dir(),
            instance_suffix: None,
            api_key: None,
            max_concurrent_sessions: 16,
            default_idle_ttl_secs: 1800,
            default_permission_timeout_secs: 300,
            agents_file: None,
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

fn parse_positive_usize<F>(get_env: &F, key: &str, default: usize) -> Result<usize, String>
where
    F: Fn(&str) -> Option<String>,
{
    let Some(raw) = non_empty_env(get_env, &[key]) else {
        return Ok(default);
    };
    let parsed: usize = raw
        .trim()
        .parse()
        .map_err(|_| format!("invalid {key} '{raw}': expected positive integer"))?;
    if parsed == 0 {
        return Err(format!("invalid {key} '{raw}': must be at least 1"));
    }
    Ok(parsed)
}

fn parse_positive_u64<F>(get_env: &F, key: &str, default: u64) -> Result<u64, String>
where
    F: Fn(&str) -> Option<String>,
{
    let Some(raw) = non_empty_env(get_env, &[key]) else {
        return Ok(default);
    };
    let parsed: u64 = raw
        .trim()
        .parse()
        .map_err(|_| format!("invalid {key} '{raw}': expected positive integer"))?;
    if parsed == 0 {
        return Err(format!("invalid {key} '{raw}': must be at least 1"));
    }
    Ok(parsed)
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
    let host = non_empty_env(&get_env, &["EUCLI_AGENT_SCHEDULER_HOST"])
        .map(|v| v.trim().to_string())
        .unwrap_or_else(|| "127.0.0.1".to_string());

    let port_raw = non_empty_env(
        &get_env,
        &["EUCLI_AGENT_SCHEDULER_PORT", "EUCLI_CF_PORT_BASE"],
    )
    .unwrap_or_else(|| "9380".to_string());
    let port: u16 = port_raw
        .trim()
        .parse()
        .map_err(|_| format!("invalid port '{port_raw}'"))?;
    if port == 0 {
        return Err("port must be between 1 and 65535".to_string());
    }

    let data_dir = non_empty_env(
        &get_env,
        &["EUCLI_AGENT_SCHEDULER_DATA_DIR", "EUCLI_CF_DATA_ROOT"],
    )
    .map(|v| PathBuf::from(v.trim()))
    .unwrap_or_else(|| default_data_dir_for_exe(exe_path));

    let raw_suffix = get_env("EUCLI_AGENT_SCHEDULER_INSTANCE_SUFFIX")
        .or_else(|| get_env("EUCLI_CF_INSTANCE_SUFFIX"));
    let instance_suffix = match raw_suffix {
        Some(v) => Some(validate_instance_suffix(&v)?),
        None => None,
    };

    let api_key = non_empty_env(&get_env, &["EUCLI_AGENT_SCHEDULER_API_KEY"])
        .map(|v| v.trim().to_string());

    let max_concurrent_sessions =
        parse_positive_usize(&get_env, "EUCLI_AGENT_SCHEDULER_MAX_SESSIONS", 16)?;
    let default_idle_ttl_secs =
        parse_positive_u64(&get_env, "EUCLI_AGENT_SCHEDULER_IDLE_TTL_SECS", 1800)?;
    let default_permission_timeout_secs = parse_positive_u64(
        &get_env,
        "EUCLI_AGENT_SCHEDULER_PERMISSION_TIMEOUT_SECS",
        300,
    )?;
    let agents_file =
        non_empty_env(&get_env, &["EUCLI_AGENT_SCHEDULER_AGENTS_FILE"])
            .map(|v| PathBuf::from(v.trim()));

    Ok(ServerConfig {
        host,
        port,
        data_dir,
        instance_suffix,
        api_key,
        max_concurrent_sessions,
        default_idle_ttl_secs,
        default_permission_timeout_secs,
        agents_file,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;

    #[test]
    fn rejects_invalid_instance_suffix_without_fallback() {
        assert!(validate_instance_suffix("").is_err());
        assert!(validate_instance_suffix("   ").is_err());
        assert!(validate_instance_suffix("../escape").is_err());
        assert!(validate_instance_suffix("-leading-dash").is_err());
        assert!(validate_instance_suffix("bad suffix").is_err());
        assert_eq!(
            validate_instance_suffix("001-onboard").unwrap(),
            "001-onboard"
        );
    }

    #[test]
    fn loads_defaults_when_env_is_empty() {
        let cfg = load_config_from_env(|_| None).unwrap();
        assert_eq!(cfg.data_dir, default_data_dir());
        assert_eq!(cfg, ServerConfig::default());
    }

    #[test]
    fn default_data_dir_anchors_to_executable_directory() {
        let exe = Path::new("/opt/eucli/eucli-agent-scheduler");
        assert_eq!(
            default_data_dir_for_exe(Some(exe)),
            PathBuf::from("/opt/eucli/data")
        );
        assert_eq!(default_data_dir_for_exe(None), PathBuf::from("data"));
        assert_eq!(
            default_data_dir_for_exe(Some(Path::new("eucli-agent-scheduler"))),
            PathBuf::from("data")
        );

        let cfg = load_config_from_env_with_exe(|_| None, Some(exe)).unwrap();
        assert_eq!(cfg.data_dir, default_data_dir_for_exe(Some(exe)));

        let scheduler_override =
            HashMap::from([("EUCLI_AGENT_SCHEDULER_DATA_DIR", "/custom/data")]);
        let cfg = load_config_from_env_with_exe(
            |k| scheduler_override.get(k).map(|s| s.to_string()),
            Some(exe),
        )
        .unwrap();
        assert_eq!(cfg.data_dir, PathBuf::from("/custom/data"));

        let cf_root_override = HashMap::from([("EUCLI_CF_DATA_ROOT", "/tmp/eucli-data")]);
        let cfg = load_config_from_env_with_exe(
            |k| cf_root_override.get(k).map(|s| s.to_string()),
            Some(exe),
        )
        .unwrap();
        assert_eq!(cfg.data_dir, PathBuf::from("/tmp/eucli-data"));
    }

    #[test]
    fn loads_eucli_cf_injected_env_and_scheduler_overrides() {
        let env = HashMap::from([
            ("EUCLI_AGENT_SCHEDULER_HOST", "0.0.0.0"),
            ("EUCLI_CF_PORT_BASE", "19401"),
            ("EUCLI_CF_DATA_ROOT", "/tmp/eucli-data"),
            ("EUCLI_CF_INSTANCE_SUFFIX", "001-smoke"),
            ("EUCLI_AGENT_SCHEDULER_API_KEY", "secret-key"),
            ("EUCLI_AGENT_SCHEDULER_MAX_SESSIONS", "32"),
            ("EUCLI_AGENT_SCHEDULER_IDLE_TTL_SECS", "600"),
            ("EUCLI_AGENT_SCHEDULER_PERMISSION_TIMEOUT_SECS", "120"),
            ("EUCLI_AGENT_SCHEDULER_AGENTS_FILE", "/etc/eucli/agents.toml"),
        ]);
        let cfg = load_config_from_env(|k| env.get(k).map(|s| s.to_string())).unwrap();
        assert_eq!(cfg.host, "0.0.0.0");
        assert_eq!(cfg.port, 19401);
        assert_eq!(cfg.data_dir, PathBuf::from("/tmp/eucli-data"));
        assert_eq!(cfg.instance_suffix.as_deref(), Some("001-smoke"));
        assert_eq!(cfg.api_key.as_deref(), Some("secret-key"));
        assert_eq!(cfg.max_concurrent_sessions, 32);
        assert_eq!(cfg.default_idle_ttl_secs, 600);
        assert_eq!(cfg.default_permission_timeout_secs, 120);
        assert_eq!(
            cfg.agents_file,
            Some(PathBuf::from("/etc/eucli/agents.toml"))
        );
    }

    #[test]
    fn scheduler_port_and_data_dir_override_cf_vars() {
        let env = HashMap::from([
            ("EUCLI_AGENT_SCHEDULER_PORT", "9999"),
            ("EUCLI_CF_PORT_BASE", "19401"),
            ("EUCLI_AGENT_SCHEDULER_DATA_DIR", "/custom/data"),
            ("EUCLI_CF_DATA_ROOT", "/tmp/eucli-data"),
            ("EUCLI_AGENT_SCHEDULER_INSTANCE_SUFFIX", "direct"),
            ("EUCLI_CF_INSTANCE_SUFFIX", "cf-fallback"),
        ]);
        let cfg = load_config_from_env(|k| env.get(k).map(|s| s.to_string())).unwrap();
        assert_eq!(cfg.port, 9999);
        assert_eq!(cfg.data_dir, PathBuf::from("/custom/data"));
        assert_eq!(cfg.instance_suffix.as_deref(), Some("direct"));
    }

    #[test]
    fn fails_config_load_on_invalid_suffix_or_numeric_fields() {
        let bad_suffix = HashMap::from([("EUCLI_CF_INSTANCE_SUFFIX", "../bad")]);
        assert!(load_config_from_env(|k| bad_suffix.get(k).map(|s| s.to_string())).is_err());

        let zero_port = HashMap::from([("EUCLI_AGENT_SCHEDULER_PORT", "0")]);
        assert!(load_config_from_env(|k| zero_port.get(k).map(|s| s.to_string())).is_err());

        let zero_sessions = HashMap::from([("EUCLI_AGENT_SCHEDULER_MAX_SESSIONS", "0")]);
        assert!(load_config_from_env(|k| zero_sessions.get(k).map(|s| s.to_string())).is_err());

        let bad_ttl = HashMap::from([("EUCLI_AGENT_SCHEDULER_IDLE_TTL_SECS", "abc")]);
        assert!(load_config_from_env(|k| bad_ttl.get(k).map(|s| s.to_string())).is_err());
    }
}
