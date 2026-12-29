pub mod api;
pub mod attachments;
pub mod auth;
pub mod cli;
pub mod config;
pub mod driver;
pub mod event;
pub mod launch_config;
pub mod manager;
pub mod plugin;
pub mod session;
pub mod store;
pub mod workflow;

pub use api::{ApiError, AppState, HealthResponse, build_router};
pub use config::{ServerConfig, load_config_from_env, validate_instance_suffix};

#[cfg(test)]
mod tests {
    use std::sync::Arc;
    use std::time::Duration;

    use axum::body::Body;
    use axum::http::{Request, StatusCode};
    use http_body_util::BodyExt;
    use serde_json::Value;
    use tempfile::tempdir;
    use tower::ServiceExt;

    use super::*;
    use crate::attachments::AttachmentStore;
    use crate::auth::AuthConfig;
    use crate::manager::SessionManager;
    use crate::plugin::HostLifecycleHooks;
    use crate::plugin::driver::PluginAgentDriver;
    use crate::plugin::host::PluginHost;
    use crate::plugin::lifecycle::PluginLifecycleManager;
    use crate::plugin::store_index::StoreIndexClient;
    use crate::store::Store;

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
            config.port_override,
            Some("test-token"),
        )
        .unwrap();
        let host_version = env!("CARGO_PKG_VERSION").to_string();
        let plugin_host = PluginHost::new(
            config.data_dir.clone(),
            host_version.clone(),
            Duration::from_secs(config.plugin_heartbeat_interval_secs),
            Duration::from_secs(config.plugin_heartbeat_timeout_secs),
        )
        .unwrap();
        let attachments = AttachmentStore::from_data_dir_with_limit(
            &config.data_dir,
            config.max_attachment_bytes,
        );
        let store = Store::open_in_memory().unwrap();
        let driver = Arc::new(PluginAgentDriver::new(plugin_host.clone()));
        let manager = SessionManager::new(
            config.clone(),
            plugin_host.clone(),
            attachments,
            store,
            driver,
        )
        .unwrap();
        let store_client = StoreIndexClient::new(
            config.plugin_store_index_url.clone(),
            config.plugin_store_allowed_hosts.clone(),
        );
        let hooks = Arc::new(HostLifecycleHooks::new(plugin_host.clone(), None));
        let lifecycle = Arc::new(PluginLifecycleManager::new(
            config.data_dir.clone(),
            host_version,
            store_client,
            hooks,
        ));

        let state = Arc::new(AppState::new(config, auth, manager, plugin_host, lifecycle));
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
