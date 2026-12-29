//! End-to-end CORS regression tests ensuring Tauri WebView and local loopback
//! clients can connect, preflight, authenticate, and stream SSE without CORS blocks,
//! while untrusted external web origins remain strictly blocked.

use std::sync::Arc;
use std::time::Duration;

use axum::Router;
use axum::body::Body;
use axum::http::{Method, Request, StatusCode};
use eucli_agent_scheduler::attachments::AttachmentStore;
use eucli_agent_scheduler::auth::AuthConfig;
use eucli_agent_scheduler::config::ServerConfig;
use eucli_agent_scheduler::manager::SessionManager;
use eucli_agent_scheduler::plugin::driver::PluginAgentDriver;
use eucli_agent_scheduler::plugin::host::PluginHost;
use eucli_agent_scheduler::plugin::lifecycle::PluginLifecycleManager;
use eucli_agent_scheduler::plugin::store_index::StoreIndexClient;
use eucli_agent_scheduler::plugin::{DrainSessionsHook, HostLifecycleHooks};
use eucli_agent_scheduler::store::Store;
use eucli_agent_scheduler::{AppState, build_router};
use tempfile::TempDir;
use tower::ServiceExt;

const TEST_TOKEN: &str = "cors-test-master-token";

fn build_test_app() -> (TempDir, Router) {
    let dir = TempDir::new().unwrap();
    let config = ServerConfig {
        host: "127.0.0.1".into(),
        port: 19480,
        data_dir: dir.path().to_path_buf(),
        api_key: Some(TEST_TOKEN.into()),
        ..ServerConfig::default()
    };
    let auth = AuthConfig::load_or_init(
        &config.data_dir,
        config.port,
        config.port_override,
        config.api_key.as_deref(),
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
    let attachments =
        AttachmentStore::from_data_dir_with_limit(&config.data_dir, config.max_attachment_bytes);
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
    let drain_mgr = manager.clone();
    let drain_hook: DrainSessionsHook = Arc::new(move |plugin_id: String| {
        let mgr = drain_mgr.clone();
        Box::pin(async move {
            mgr.drain_sessions_for_plugin(&plugin_id)
                .await
                .map(|_| ())
                .map_err(|e| e.to_string())
        })
    });
    let store_client = StoreIndexClient::new(
        config.plugin_store_index_url.clone(),
        config.plugin_store_allowed_hosts.clone(),
    );
    let hooks = Arc::new(HostLifecycleHooks::new(
        plugin_host.clone(),
        Some(drain_hook),
    ));
    let lifecycle = Arc::new(PluginLifecycleManager::new(
        config.data_dir.clone(),
        host_version,
        store_client,
        hooks,
    ));
    let state = Arc::new(AppState::new(config, auth, manager, plugin_host, lifecycle));
    (dir, build_router(state))
}

#[tokio::test]
async fn tauri_and_loopback_origins_pass_health_preflight_auth_and_error_cors() {
    let (_dir, app) = build_test_app();

    // 1. /health from Tauri Windows WebView2 origin
    let health_res = app
        .clone()
        .oneshot(
            Request::builder()
                .method(Method::GET)
                .uri("/health")
                .header("origin", "http://tauri.localhost")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(health_res.status(), StatusCode::OK);
    assert_eq!(
        health_res
            .headers()
            .get("access-control-allow-origin")
            .unwrap(),
        "http://tauri.localhost"
    );
    assert!(
        health_res
            .headers()
            .get("vary")
            .unwrap()
            .to_str()
            .unwrap()
            .contains("Origin")
    );

    // 2. OPTIONS preflight for authenticated /v1/plugins & SSE headers (NO Authorization header)
    let preflight = app
        .clone()
        .oneshot(
            Request::builder()
                .method(Method::OPTIONS)
                .uri("/v1/plugins")
                .header("origin", "http://tauri.localhost")
                .header("access-control-request-method", "GET")
                .header(
                    "access-control-request-headers",
                    "authorization, content-type, cache-control, last-event-id",
                )
                .header("access-control-request-private-network", "true")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(preflight.status(), StatusCode::NO_CONTENT);
    assert_eq!(
        preflight
            .headers()
            .get("access-control-allow-origin")
            .unwrap(),
        "http://tauri.localhost"
    );
    let allow_headers = preflight
        .headers()
        .get("access-control-allow-headers")
        .unwrap()
        .to_str()
        .unwrap()
        .to_ascii_lowercase();
    for needed in [
        "authorization",
        "content-type",
        "accept",
        "cache-control",
        "last-event-id",
    ] {
        assert!(
            allow_headers.contains(needed),
            "missing allowed header {needed}: {allow_headers}"
        );
    }
    assert_eq!(
        preflight
            .headers()
            .get("access-control-allow-private-network")
            .unwrap(),
        "true"
    );

    // 3. Authenticated GET /v1/plugins from Vite dev origin http://127.0.0.1:1444
    let authed = app
        .clone()
        .oneshot(
            Request::builder()
                .method(Method::GET)
                .uri("/v1/plugins")
                .header("origin", "http://127.0.0.1:1444")
                .header("authorization", format!("Bearer {TEST_TOKEN}"))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(authed.status(), StatusCode::OK);
    assert_eq!(
        authed.headers().get("access-control-allow-origin").unwrap(),
        "http://127.0.0.1:1444"
    );

    // 4. 401 Unauthorized response still carries CORS header so WebView can show real auth error
    let unauthed = app
        .clone()
        .oneshot(
            Request::builder()
                .method(Method::GET)
                .uri("/v1/plugins")
                .header("origin", "http://tauri.localhost")
                .header("authorization", "Bearer wrong-key")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(unauthed.status(), StatusCode::UNAUTHORIZED);
    assert_eq!(
        unauthed
            .headers()
            .get("access-control-allow-origin")
            .unwrap(),
        "http://tauri.localhost"
    );
}

#[tokio::test]
async fn untrusted_external_origins_are_blocked_on_preflight_and_never_echoed() {
    let (_dir, app) = build_test_app();

    let preflight = app
        .clone()
        .oneshot(
            Request::builder()
                .method(Method::OPTIONS)
                .uri("/v1/plugins")
                .header("origin", "https://evil.example.com")
                .header("access-control-request-method", "GET")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(preflight.status(), StatusCode::FORBIDDEN);
    assert!(
        preflight
            .headers()
            .get("access-control-allow-origin")
            .is_none()
    );

    let health = app
        .oneshot(
            Request::builder()
                .method(Method::GET)
                .uri("/health")
                .header("origin", "http://localhost@evil.example.com")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(health.status(), StatusCode::OK);
    assert!(
        health
            .headers()
            .get("access-control-allow-origin")
            .is_none()
    );
}
