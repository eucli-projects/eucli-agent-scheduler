use std::path::PathBuf;
use std::sync::Arc;

use axum::{Json, Router, extract::State, routing::get};
use serde::Serialize;

#[derive(Debug, Clone)]
pub struct ServerConfig {
    pub host: String,
    pub port: u16,
    pub data_dir: PathBuf,
    pub instance_suffix: Option<String>,
}

#[derive(Debug, Clone)]
pub struct AppState {
    pub config: ServerConfig,
}

#[derive(Debug, Serialize, PartialEq, Eq)]
pub struct HealthResponse {
    pub status: &'static str,
    pub service: &'static str,
    pub version: &'static str,
    pub instance_suffix: Option<String>,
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

pub fn load_config_from_env<F>(get_env: F) -> Result<ServerConfig, String>
where
    F: Fn(&str) -> Option<String>,
{
    let host = get_env("EUCLI_AGENT_SCHEDULER_HOST")
        .filter(|v| !v.trim().is_empty())
        .unwrap_or_else(|| "127.0.0.1".to_string());

    let port_raw = get_env("EUCLI_AGENT_SCHEDULER_PORT")
        .or_else(|| get_env("EUCLI_CF_PORT_BASE"))
        .unwrap_or_else(|| "9380".to_string());
    let port: u16 = port_raw
        .trim()
        .parse()
        .map_err(|_| format!("invalid port '{port_raw}'"))?;
    if port == 0 {
        return Err("port must be between 1 and 65535".to_string());
    }

    let data_dir = get_env("EUCLI_AGENT_SCHEDULER_DATA_DIR")
        .or_else(|| get_env("EUCLI_CF_DATA_ROOT"))
        .filter(|v| !v.trim().is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from(".eucli-agent-scheduler-data"));

    let raw_suffix = get_env("EUCLI_AGENT_SCHEDULER_INSTANCE_SUFFIX")
        .or_else(|| get_env("EUCLI_CF_INSTANCE_SUFFIX"));
    let instance_suffix = match raw_suffix {
        Some(v) => Some(validate_instance_suffix(&v)?),
        None => None,
    };

    Ok(ServerConfig {
        host,
        port,
        data_dir,
        instance_suffix,
    })
}

pub fn build_router(state: Arc<AppState>) -> Router {
    Router::new()
        .route("/health", get(health_handler))
        .with_state(state)
}

async fn health_handler(State(state): State<Arc<AppState>>) -> Json<HealthResponse> {
    Json(HealthResponse {
        status: "ok",
        service: "eucli-agent-scheduler",
        version: env!("CARGO_PKG_VERSION"),
        instance_suffix: state.config.instance_suffix.clone(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::body::Body;
    use axum::http::{Request, StatusCode};
    use std::collections::HashMap;
    use tower::ServiceExt;

    #[test]
    fn rejects_invalid_instance_suffix_without_fallback() {
        assert!(validate_instance_suffix("").is_err());
        assert!(validate_instance_suffix("../escape").is_err());
        assert!(validate_instance_suffix("bad suffix").is_err());
        assert_eq!(
            validate_instance_suffix("001-onboard").unwrap(),
            "001-onboard"
        );
    }

    #[test]
    fn loads_eucli_cf_injected_env() {
        let env = HashMap::from([
            ("EUCLI_CF_PORT_BASE", "19401"),
            ("EUCLI_CF_DATA_ROOT", "/tmp/eucli-data"),
            ("EUCLI_CF_INSTANCE_SUFFIX", "001-smoke"),
        ]);
        let cfg = load_config_from_env(|k| env.get(k).map(|s| s.to_string())).unwrap();
        assert_eq!(cfg.host, "127.0.0.1");
        assert_eq!(cfg.port, 19401);
        assert_eq!(cfg.data_dir, PathBuf::from("/tmp/eucli-data"));
        assert_eq!(cfg.instance_suffix.as_deref(), Some("001-smoke"));
    }

    #[test]
    fn fails_config_load_on_invalid_suffix() {
        let env = HashMap::from([("EUCLI_CF_INSTANCE_SUFFIX", "../bad")]);
        assert!(load_config_from_env(|k| env.get(k).map(|s| s.to_string())).is_err());
    }

    #[tokio::test]
    async fn health_endpoint_returns_ok_json() {
        let state = Arc::new(AppState {
            config: ServerConfig {
                host: "127.0.0.1".to_string(),
                port: 19401,
                data_dir: PathBuf::from("."),
                instance_suffix: Some("test-suffix".to_string()),
            },
        });
        let app = build_router(state);
        let resp = app
            .oneshot(
                Request::builder()
                    .uri("/health")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
    }
}
