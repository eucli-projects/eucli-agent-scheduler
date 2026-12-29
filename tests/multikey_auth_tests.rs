use std::io::{Cursor, Write};
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use axum::Router;
use axum::body::Body;
use axum::http::{Request, StatusCode};
use eucli_agent_scheduler::attachments::AttachmentStore;
use eucli_agent_scheduler::auth::AuthConfig;
use eucli_agent_scheduler::config::ServerConfig;
use eucli_agent_scheduler::manager::SessionManager;
use eucli_agent_scheduler::plugin::driver::PluginAgentDriver;
use eucli_agent_scheduler::plugin::host::PluginHost;
use eucli_agent_scheduler::plugin::lifecycle::PluginLifecycleManager;
use eucli_agent_scheduler::plugin::manifest::{
    PLUGIN_PROTOCOL_VERSION, PluginCapabilities, PluginManifest,
};
use eucli_agent_scheduler::plugin::store_index::StoreIndexClient;
use eucli_agent_scheduler::plugin::{DrainSessionsHook, HostLifecycleHooks};
use eucli_agent_scheduler::store::Store;
use eucli_agent_scheduler::{AppState, build_router};
use http_body_util::BodyExt;
use serde_json::{Value, json};
use tempfile::TempDir;
use tower::ServiceExt;
use zip::ZipWriter;
use zip::write::SimpleFileOptions;

const MASTER_TOKEN: &str = "test-master-token-multikey";

fn target_binary_rel() -> &'static str {
    if cfg!(windows) {
        "bin/mock_agent_plugin.exe"
    } else {
        "bin/mock_agent_plugin"
    }
}

fn build_mock_plugin_zip(id: &str) -> Vec<u8> {
    let caps: PluginCapabilities = serde_json::from_value(json!({
        "resume": true, "multimodalImage": true, "steering": true, "elicitation": true,
        "configOptions": true, "commands": true, "plan": true, "usage": true
    }))
    .unwrap();
    let manifest: PluginManifest = serde_json::from_value(json!({
        "protocolVersion": PLUGIN_PROTOCOL_VERSION,
        "id": id,
        "name": format!("Mock Plugin {id}"),
        "description": "Multi-key test plugin",
        "version": "0.1.0",
        "schedulerCompatibility": ">=0.2.0, <1.0.0",
        "hosting": { "resident": true, "start": "lazy", "restart": "on-failure", "stopTimeoutMs": 2000 },
        "binaries": [{ "os": std::env::consts::OS, "arch": std::env::consts::ARCH, "path": target_binary_rel() }],
        "capabilities": caps
    }))
    .unwrap();
    let bin_bytes = std::fs::read(PathBuf::from(env!("CARGO_BIN_EXE_mock_agent_plugin")))
        .expect("read mock_agent_plugin binary");
    let mut cursor = Cursor::new(Vec::new());
    {
        let mut zip = ZipWriter::new(&mut cursor);
        let file_opts = SimpleFileOptions::default().unix_permissions(0o644);
        let exec_opts = SimpleFileOptions::default().unix_permissions(0o755);
        zip.start_file("manifest.json", file_opts).unwrap();
        zip.write_all(&serde_json::to_vec_pretty(&manifest).unwrap())
            .unwrap();
        zip.start_file("config.json", file_opts).unwrap();
        zip.write_all(b"{}").unwrap();
        zip.start_file(target_binary_rel(), exec_opts).unwrap();
        zip.write_all(&bin_bytes).unwrap();
        zip.finish().unwrap();
    }
    cursor.into_inner()
}

struct MultiKeyHarness {
    _dir: TempDir,
    workspace: TempDir,
    app: Router,
    state: Arc<AppState>,
}

impl MultiKeyHarness {
    fn new() -> Self {
        let dir = TempDir::new().unwrap();
        let workspace = TempDir::new().unwrap();
        let config = ServerConfig {
            host: "127.0.0.1".into(),
            port: 19410,
            data_dir: dir.path().to_path_buf(),
            instance_suffix: Some("multikey-test".into()),
            api_key: Some(MASTER_TOKEN.into()),
            default_idle_ttl_secs: 300,
            default_permission_timeout_secs: 30,
            default_elicitation_timeout_secs: 30,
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
        let attachments = AttachmentStore::from_data_dir_with_limit(
            &config.data_dir,
            config.max_attachment_bytes,
        );
        let store = Store::open(config.data_dir.join("scheduler.db")).unwrap();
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
        let app = build_router(Arc::clone(&state));
        Self {
            _dir: dir,
            workspace,
            app,
            state,
        }
    }

    async fn import_plugin(&self, id: &str) {
        let zip = build_mock_plugin_zip(id);
        let req = Request::builder()
            .method("POST")
            .uri("/v1/plugins/import")
            .header("Authorization", format!("Bearer {MASTER_TOKEN}"))
            .header("Content-Type", "application/zip")
            .body(Body::from(zip))
            .unwrap();
        let (status, body) = self.send(req).await;
        assert_eq!(status, StatusCode::OK, "import {id} failed: {body}");
    }

    async fn send(&self, req: Request<Body>) -> (StatusCode, Value) {
        let resp = self.app.clone().oneshot(req).await.unwrap();
        let status = resp.status();
        let bytes = resp.into_body().collect().await.unwrap().to_bytes();
        let json = serde_json::from_slice(&bytes)
            .unwrap_or_else(|e| panic!("invalid JSON ({e}): {}", String::from_utf8_lossy(&bytes)));
        (status, json)
    }

    async fn req(
        &self,
        method: &str,
        uri: &str,
        token: Option<&str>,
        body: Option<Value>,
    ) -> (StatusCode, Value) {
        let mut builder = Request::builder().method(method).uri(uri);
        if let Some(tok) = token {
            builder = builder.header("Authorization", format!("Bearer {tok}"));
        }
        let req = match body {
            Some(val) => builder
                .header("Content-Type", "application/json")
                .body(Body::from(serde_json::to_vec(&val).unwrap()))
                .unwrap(),
            None => builder.body(Body::empty()).unwrap(),
        };
        self.send(req).await
    }

    async fn create_key(&self, payload: Value) -> (String, String, Value) {
        let (status, body) = self
            .req("POST", "/v1/keys", Some(MASTER_TOKEN), Some(payload))
            .await;
        assert_eq!(status, StatusCode::CREATED, "create key failed: {body}");
        let key = body["key"].as_str().unwrap().to_string();
        let id = body["record"]["id"].as_str().unwrap().to_string();
        (id, key, body)
    }

    async fn wait_session_state(&self, token: &str, sid: &str, expected: &str) -> Value {
        for _ in 0..250 {
            let (status, detail) = self
                .req("GET", &format!("/v1/sessions/{sid}"), Some(token), None)
                .await;
            assert_eq!(status, StatusCode::OK, "get session {sid} failed: {detail}");
            if detail["record"]["state"] == expected {
                return detail;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        panic!("timed out waiting for session {sid} -> {expected}");
    }

    async fn shutdown(&self) {
        self.state.manager.shutdown().await;
        self.state.plugin_host.shutdown_all().await;
    }
}

#[tokio::test]
async fn removes_artificial_session_concurrency_cap() {
    let h = MultiKeyHarness::new();
    h.import_plugin("mock-uncapped").await;

    // Previously capped at 16; spawn 24 concurrent sessions without any artificial limit rejection.
    let mut ids = Vec::with_capacity(24);
    for _ in 0..24 {
        let (status, created) = h
            .req(
                "POST",
                "/v1/sessions",
                Some(MASTER_TOKEN),
                Some(json!({
                    "plugin_id": "mock-uncapped",
                    "cwd": h.workspace.path()
                })),
            )
            .await;
        assert_eq!(
            status,
            StatusCode::CREATED,
            "session create failed: {created}"
        );
        ids.push(created["record"]["id"].as_str().unwrap().to_string());
    }

    let (_, health) = h.req("GET", "/health", None, None).await;
    assert_eq!(health["active_sessions"], 24);

    for sid in &ids {
        h.wait_session_state(MASTER_TOKEN, sid, "idle").await;
    }
    h.shutdown().await;
}

#[tokio::test]
async fn multi_key_crud_isolation_allowed_plugins_revocation_and_master_global_approval() {
    let h = MultiKeyHarness::new();
    h.import_plugin("mock-alpha").await;
    h.import_plugin("mock-beta").await;

    // 1. Create scoped external client keys via Master Key.
    let (key_a_id, key_a, created_a) = h
        .create_key(json!({
            "name": "client-a",
            "scopes": ["own_sessions"],
            "allowed_plugins": ["mock-alpha"]
        }))
        .await;
    assert!(key_a.starts_with("eas_"));
    assert_eq!(created_a["record"]["name"], "client-a");
    assert_eq!(
        created_a["record"]["allowed_plugins"],
        json!(["mock-alpha"])
    );

    let (key_b_id, key_b, _) = h
        .create_key(json!({
            "name": "client-b",
            "scopes": ["own_sessions"]
        }))
        .await;
    let (_, key_ops, _) = h
        .create_key(json!({
            "name": "ops-all-sessions",
            "scopes": ["all_sessions"]
        }))
        .await;

    // 2. Listing keys returns metadata only (never plaintext or hash); non-manage_keys gets 403.
    let (status, listed) = h.req("GET", "/v1/keys", Some(MASTER_TOKEN), None).await;
    assert_eq!(status, StatusCode::OK);
    let listed_raw = listed.to_string();
    assert!(!listed_raw.contains(&key_a));
    assert!(!listed_raw.contains(&key_b));
    assert_eq!(listed["keys"].as_array().unwrap().len(), 3);

    assert_eq!(
        h.req("GET", "/v1/keys", Some(&key_a), None).await.0,
        StatusCode::FORBIDDEN
    );
    assert_eq!(
        h.req(
            "POST",
            "/v1/keys",
            Some(&key_a),
            Some(json!({ "name": "x" }))
        )
        .await
        .0,
        StatusCode::FORBIDDEN
    );
    assert_eq!(
        h.req("PUT", "/v1/plugins/mock-alpha/disable", Some(&key_a), None)
            .await
            .0,
        StatusCode::FORBIDDEN
    );

    // 3. allowed_plugins enforces 403 on disallowed plugin for both plugin lookup and session creation.
    let (status, plugins_a) = h.req("GET", "/v1/plugins", Some(&key_a), None).await;
    assert_eq!(status, StatusCode::OK);
    let visible_ids: Vec<&str> = plugins_a["plugins"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|p| p["id"].as_str())
        .collect();
    assert_eq!(visible_ids, vec!["mock-alpha"]);
    assert_eq!(
        h.req("GET", "/v1/plugins/mock-beta", Some(&key_a), None)
            .await
            .0,
        StatusCode::FORBIDDEN
    );
    let (status, denied) = h
        .req(
            "POST",
            "/v1/sessions",
            Some(&key_a),
            Some(json!({ "plugin_id": "mock-beta", "cwd": h.workspace.path() })),
        )
        .await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    assert_eq!(denied["error"]["code"], "forbidden");

    // 4. Client A and Client B each create sessions; strict ownership isolation enforced.
    let (status, sess_a) = h
        .req(
            "POST",
            "/v1/sessions",
            Some(&key_a),
            Some(json!({
                "plugin_id": "mock-alpha",
                "cwd": h.workspace.path(),
                "permission_policy": "manual"
            })),
        )
        .await;
    assert_eq!(status, StatusCode::CREATED);
    assert_eq!(sess_a["record"]["owner_key_id"], key_a_id);
    let sid_a = sess_a["record"]["id"].as_str().unwrap().to_string();

    let (status, sess_b) = h
        .req(
            "POST",
            "/v1/sessions",
            Some(&key_b),
            Some(json!({ "plugin_id": "mock-beta", "cwd": h.workspace.path() })),
        )
        .await;
    assert_eq!(status, StatusCode::CREATED);
    assert_eq!(sess_b["record"]["owner_key_id"], key_b_id);
    let sid_b = sess_b["record"]["id"].as_str().unwrap().to_string();

    // Master session has no owner_key_id.
    let (status, sess_m) = h
        .req(
            "POST",
            "/v1/sessions",
            Some(MASTER_TOKEN),
            Some(json!({ "plugin_id": "mock-alpha", "cwd": h.workspace.path() })),
        )
        .await;
    assert_eq!(status, StatusCode::CREATED);
    assert!(sess_m["record"]["owner_key_id"].is_null());
    let sid_m = sess_m["record"]["id"].as_str().unwrap().to_string();

    // Listing sessions is isolated per own_sessions key, while Master & all_sessions see all 3.
    let (_, list_a) = h.req("GET", "/v1/sessions", Some(&key_a), None).await;
    let ids_a: Vec<&str> = list_a["sessions"]
        .as_array()
        .unwrap()
        .iter()
        .map(|s| s["record"]["id"].as_str().unwrap())
        .collect();
    assert_eq!(ids_a, vec![sid_a.as_str()]);

    let (_, list_ops) = h.req("GET", "/v1/sessions", Some(&key_ops), None).await;
    assert_eq!(list_ops["sessions"].as_array().unwrap().len(), 3);

    // Cross-owner access returns 403.
    for target in [&sid_b, &sid_m] {
        assert_eq!(
            h.req("GET", &format!("/v1/sessions/{target}"), Some(&key_a), None)
                .await
                .0,
            StatusCode::FORBIDDEN
        );
        assert_eq!(
            h.req(
                "POST",
                &format!("/v1/sessions/{target}/prompts"),
                Some(&key_a),
                Some(json!({ "text": "hijack" }))
            )
            .await
            .0,
            StatusCode::FORBIDDEN
        );
        assert_eq!(
            h.req(
                "DELETE",
                &format!("/v1/sessions/{target}"),
                Some(&key_a),
                None
            )
            .await
            .0,
            StatusCode::FORBIDDEN
        );
    }

    // 5. Client A triggers ASK_PERMISSION + ASK_FORM; Client B cannot intervene (403),
    //    while Master Key & all_sessions key globally inspect & approve!
    h.wait_session_state(&key_a, &sid_a, "idle").await;
    let (status, _) = h
        .req(
            "POST",
            &format!("/v1/sessions/{sid_a}/prompts"),
            Some(&key_a),
            Some(json!({ "text": "ASK_PERMISSION ASK_FORM" })),
        )
        .await;
    assert_eq!(status, StatusCode::ACCEPTED);

    let wait_perm = h
        .wait_session_state(MASTER_TOKEN, &sid_a, "waiting_permission")
        .await;
    let perm_id = wait_perm["snapshot"]["pending_permissions"][0]["request_id"]
        .as_str()
        .unwrap()
        .to_string();

    // Client B cannot approve Client A's permission.
    assert_eq!(
        h.req(
            "POST",
            &format!("/v1/sessions/{sid_a}/permissions/{perm_id}"),
            Some(&key_b),
            Some(json!({ "allow": true }))
        )
        .await
        .0,
        StatusCode::FORBIDDEN
    );

    // Master Key globally approves Client A's pending permission.
    let (status, perm_resp) = h
        .req(
            "POST",
            &format!("/v1/sessions/{sid_a}/permissions/{perm_id}"),
            Some(MASTER_TOKEN),
            Some(json!({ "allow": true, "option_id": "allow_once" })),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "master approve failed: {perm_resp}");

    // Next, wait for ASK_FORM elicitation and let `all_sessions` key globally submit it!
    let wait_form = h
        .wait_session_state(&key_ops, &sid_a, "waiting_input")
        .await;
    let elic_id = wait_form["snapshot"]["pending_elicitation"]["request_id"]
        .as_str()
        .unwrap()
        .to_string();
    assert_eq!(
        h.req(
            "POST",
            &format!("/v1/sessions/{sid_a}/elicitations/{elic_id}"),
            Some(&key_b),
            Some(json!({ "status": "cancelled" }))
        )
        .await
        .0,
        StatusCode::FORBIDDEN
    );
    let (status, elic_resp) = h
        .req(
            "POST",
            &format!("/v1/sessions/{sid_a}/elicitations/{elic_id}"),
            Some(&key_ops),
            Some(json!({
                "status": "submitted",
                "answers": { "project_name": "global-ops", "env": "prod" }
            })),
        )
        .await;
    assert_eq!(
        status,
        StatusCode::OK,
        "ops submit form failed: {elic_resp}"
    );

    let done = h.wait_session_state(&key_a, &sid_a, "idle").await;
    let preview = done["snapshot"]["assistant_text_preview"]
        .as_str()
        .unwrap_or("");
    assert!(preview.contains("permission=allowed"), "preview: {preview}");
    assert!(preview.contains("global-ops"), "preview: {preview}");

    // 6. Revoking a client key immediately rejects requests with 401 Unauthorized.
    let (status, rev) = h
        .req(
            "DELETE",
            &format!("/v1/keys/{key_a_id}"),
            Some(MASTER_TOKEN),
            None,
        )
        .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(rev["revoked"], true);
    assert!(rev["record"]["revoked_at"].is_string());

    let (status, unauth) = h.req("GET", "/v1/sessions", Some(&key_a), None).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
    assert_eq!(unauth["error"]["code"], "unauthorized");

    // Health remains public without any token.
    let (status, health) = h.req("GET", "/health", None, None).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(health["status"], "ok");

    h.shutdown().await;
}
