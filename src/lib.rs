pub mod acp_driver;
pub mod acp_map;
pub mod agents;
pub mod api;
pub mod auth;
pub mod cli;
pub mod config;
pub mod driver;
pub mod event;
pub mod launch_config;
pub mod manager;
pub mod session;
pub mod store;

pub use api::{ApiError, AppState, HealthResponse, build_router};
pub use config::{ServerConfig, load_config_from_env, validate_instance_suffix};

#[cfg(test)]
mod tests {
    use super::*;
    use crate::acp_driver::AcpDriver;
    use crate::agents::AgentRegistry;
    use crate::auth::AuthConfig;
    use crate::manager::SessionManager;
    use crate::store::Store;
    use axum::body::Body;
    use axum::http::{Request, StatusCode};
    use http_body_util::BodyExt;
    use serde_json::Value;
    use std::sync::Arc;
    use tempfile::tempdir;
    use tower::ServiceExt;

    #[tokio::test]
    async fn health_endpoint_returns_ok_json() {
        let dir = tempdir().unwrap();
        let config = ServerConfig {
            host: "127.0.0.1".to_string(),
            port: 19401,
            data_dir: dir.path().to_path_buf(),
            instance_suffix: Some("test-suffix".to_string()),
            ..ServerConfig::default()
        };
        let auth = AuthConfig::load_or_init(
            &config.data_dir,
            config.port,
            config.instance_suffix.clone(),
            Some("test-token"),
        )
        .unwrap();
        let registry = AgentRegistry::builtin().unwrap();
        let store = Store::open_in_memory().unwrap();
        let manager =
            SessionManager::new(config.clone(), registry, store, Arc::new(AcpDriver)).unwrap();
        let state = Arc::new(AppState::new(config, auth, manager));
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
        let bytes = resp.into_body().collect().await.unwrap().to_bytes();
        let body: Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(body["status"], "ok");
        assert_eq!(body["service"], "eucli-agent-scheduler");
        assert_eq!(body["instance_suffix"], "test-suffix");
        assert_eq!(body["active_sessions"], 0);
    }
}
