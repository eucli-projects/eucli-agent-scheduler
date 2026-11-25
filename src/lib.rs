pub mod acp_driver;
pub mod acp_map;
pub mod agents;
pub mod api;
pub mod auth;
pub mod config;
pub mod driver;
pub mod event;
pub mod manager;
pub mod session;
pub mod store;

pub use api::{AppState, HealthResponse, build_router};
pub use config::{ServerConfig, load_config_from_env, validate_instance_suffix};

#[cfg(test)]
mod tests {
    use super::*;
    use axum::body::Body;
    use axum::http::{Request, StatusCode};
    use std::path::PathBuf;
    use std::sync::Arc;
    use tower::ServiceExt;

    #[tokio::test]
    async fn health_endpoint_returns_ok_json() {
        let state = Arc::new(AppState {
            config: ServerConfig {
                host: "127.0.0.1".to_string(),
                port: 19401,
                data_dir: PathBuf::from("."),
                instance_suffix: Some("test-suffix".to_string()),
                ..ServerConfig::default()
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
