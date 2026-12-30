use std::io::{Cursor, Write};
use std::path::PathBuf;
use std::process::Stdio;
use std::sync::Arc;
use std::time::Duration;

use axum::Router;
use axum::body::Body;
use axum::http::{Method, Request, StatusCode};
use eucli_agent_scheduler::attachments::AttachmentStore;
use eucli_agent_scheduler::auth::AuthConfig;
use eucli_agent_scheduler::config::ServerConfig;
use eucli_agent_scheduler::event::PermissionPolicy;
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
use tokio::net::TcpListener;
use tokio::process::Command;
use tower::ServiceExt;
use zip::ZipWriter;
use zip::write::SimpleFileOptions;

const MASTER_TOKEN: &str = "test-master-token-hot-update";

fn current_target_binary_rel() -> &'static str {
    if cfg!(windows) {
        "bin/mock_agent_plugin.exe"
    } else {
        "bin/mock_agent_plugin"
    }
}

fn full_caps() -> PluginCapabilities {
    serde_json::from_value(json!({
        "resume": true, "multimodalImage": true, "steering": true, "elicitation": true,
        "configOptions": true, "commands": true, "plan": true, "usage": true
    }))
    .unwrap()
}

fn build_mock_plugin_zip(
    id: &str,
    version: &str,
    default_config: Value,
    config_schema: Option<Value>,
) -> Vec<u8> {
    let manifest: PluginManifest = serde_json::from_value(json!({
        "protocolVersion": PLUGIN_PROTOCOL_VERSION,
        "id": id,
        "name": format!("Mock Plugin {id}"),
        "description": "Integration test plugin",
        "version": version,
        "schedulerCompatibility": ">=0.2.0, <1.0.0",
        "hosting": { "resident": true, "start": "lazy", "restart": "on-failure", "stopTimeoutMs": 3000 },
        "binaries": [{ "os": std::env::consts::OS, "arch": std::env::consts::ARCH, "path": current_target_binary_rel() }],
        "capabilities": full_caps(),
        "configSchema": config_schema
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
        zip.write_all(&serde_json::to_vec_pretty(&default_config).unwrap())
            .unwrap();
        zip.start_file(current_target_binary_rel(), exec_opts)
            .unwrap();
        zip.write_all(&bin_bytes).unwrap();
        zip.finish().unwrap();
    }
    cursor.into_inner()
}

struct TestHarness {
    _tmp: TempDir,
    data_dir: PathBuf,
    cwd: PathBuf,
    state: Arc<AppState>,
    router: Router,
}

impl TestHarness {
    fn new() -> Self {
        let tmp = TempDir::new().unwrap();
        let data_dir = tmp.path().join("data");
        let cwd = tmp.path().join("work");
        std::fs::create_dir_all(&data_dir).unwrap();
        std::fs::create_dir_all(&cwd).unwrap();

        let config = ServerConfig {
            host: "127.0.0.1".into(),
            port: 19450,
            data_dir: data_dir.clone(),
            ..ServerConfig::default()
        };
        let auth =
            AuthConfig::load_or_init(&data_dir, config.port, None, Some(MASTER_TOKEN)).unwrap();
        let host_version = env!("CARGO_PKG_VERSION").to_string();
        let plugin_host = PluginHost::new(
            data_dir.clone(),
            host_version.clone(),
            Duration::from_secs(config.plugin_heartbeat_interval_secs),
            Duration::from_secs(config.plugin_heartbeat_timeout_secs),
        )
        .unwrap();
        let attachments =
            AttachmentStore::from_data_dir_with_limit(&data_dir, config.max_attachment_bytes);
        let store = Store::open(data_dir.join("scheduler.db")).unwrap();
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
        let drain_mgr = manager.clone();
        let drain_hook: DrainSessionsHook = Arc::new(move |plugin_id| {
            let mgr = drain_mgr.clone();
            Box::pin(async move {
                mgr.drain_sessions_for_plugin(&plugin_id)
                    .await
                    .map(|_| ())
                    .map_err(|e| e.to_string())
            })
        });
        let hooks = Arc::new(HostLifecycleHooks::new(
            plugin_host.clone(),
            Some(drain_hook),
        ));
        let lifecycle = Arc::new(PluginLifecycleManager::new(
            data_dir.clone(),
            host_version,
            store_client,
            hooks,
        ));
        let state = Arc::new(AppState::new(config, auth, manager, plugin_host, lifecycle));
        let router = build_router(Arc::clone(&state));
        Self {
            _tmp: tmp,
            data_dir,
            cwd,
            state,
            router,
        }
    }

    async fn req_json(
        &self,
        method: Method,
        uri: &str,
        token: Option<&str>,
        body: Option<Value>,
    ) -> (StatusCode, Value) {
        let mut builder = Request::builder().method(method).uri(uri);
        if let Some(tok) = token {
            builder = builder.header("authorization", format!("Bearer {tok}"));
        }
        let body = match body {
            Some(v) => {
                builder = builder.header("content-type", "application/json");
                Body::from(serde_json::to_vec(&v).unwrap())
            }
            None => Body::empty(),
        };
        let resp = self
            .router
            .clone()
            .oneshot(builder.body(body).unwrap())
            .await
            .unwrap();
        let status = resp.status();
        let bytes = resp.into_body().collect().await.unwrap().to_bytes();
        let parsed = serde_json::from_slice(&bytes)
            .unwrap_or_else(|_| json!({ "raw": String::from_utf8_lossy(&bytes) }));
        (status, parsed)
    }

    async fn import_zip(&self, zip_bytes: Vec<u8>) -> (StatusCode, Value) {
        let req = Request::builder()
            .method(Method::POST)
            .uri("/v1/plugins/import")
            .header("authorization", format!("Bearer {MASTER_TOKEN}"))
            .header("content-type", "application/zip")
            .body(Body::from(zip_bytes))
            .unwrap();
        let resp = self.router.clone().oneshot(req).await.unwrap();
        let status = resp.status();
        let bytes = resp.into_body().collect().await.unwrap().to_bytes();
        (status, serde_json::from_slice(&bytes).unwrap())
    }

    async fn wait_session_state(&self, sid: &str, target: &str) -> Value {
        let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
        loop {
            let (status, body) = self
                .req_json(
                    Method::GET,
                    &format!("/v1/sessions/{sid}"),
                    Some(MASTER_TOKEN),
                    None,
                )
                .await;
            assert_eq!(status, StatusCode::OK);
            if body["record"]["state"] == target {
                return body;
            }
            assert!(
                tokio::time::Instant::now() < deadline,
                "timed out waiting for session {sid} to reach state '{target}', last: {body}"
            );
            tokio::time::sleep(Duration::from_millis(30)).await;
        }
    }

    async fn wait_turn_finished(&self, sid: &str, turn: u64) -> Vec<Value> {
        let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
        loop {
            let (status, body) = self
                .req_json(
                    Method::GET,
                    &format!("/v1/sessions/{sid}/events?after_seq=0&limit=500"),
                    Some(MASTER_TOKEN),
                    None,
                )
                .await;
            assert_eq!(status, StatusCode::OK);
            let events = body["events"].as_array().unwrap().clone();
            if events
                .iter()
                .any(|e| e["type"] == "turn.finished" && e["turn"] == turn)
            {
                return events;
            }
            assert!(
                tokio::time::Instant::now() < deadline,
                "timed out waiting for turn {turn} finished on {sid}, events: {events:?}"
            );
            tokio::time::sleep(Duration::from_millis(30)).await;
        }
    }

    async fn shutdown(&self) {
        self.state.manager.shutdown().await;
        self.state.plugin_host.shutdown_all().await;
    }
}

#[tokio::test]
async fn plugin_summary_exposes_config_schema_and_default_config_across_all_endpoints() {
    let h = TestHarness::new();
    let schema = json!({
        "type": "object",
        "required": ["boxUrl"],
        "additionalProperties": false,
        "properties": {
            "boxUrl": { "type": "string", "title": "Box URL" },
            "boxApiKey": { "type": "string", "title": "Box API Key" },
            "mode": { "type": "string", "enum": ["fast", "accurate"] }
        }
    });
    let default_cfg = json!({
        "boxUrl": "http://127.0.0.1:8787",
        "mode": "fast"
    });
    let zip_with_schema = build_mock_plugin_zip(
        "box-mock",
        "0.1.0",
        default_cfg.clone(),
        Some(schema.clone()),
    );
    let (status, imported) = h.import_zip(zip_with_schema).await;
    assert_eq!(status, StatusCode::OK, "import failed: {imported}");
    assert_eq!(imported["plugin"]["config_schema"], schema);
    assert_eq!(imported["plugin"]["default_config"], default_cfg);

    let zip_empty = build_mock_plugin_zip("plain-mock", "0.1.0", json!({}), None);
    let (status, plain_imported) = h.import_zip(zip_empty).await;
    assert_eq!(
        status,
        StatusCode::OK,
        "plain import failed: {plain_imported}"
    );
    assert!(plain_imported["plugin"].get("config_schema").is_none());
    assert!(plain_imported["plugin"].get("default_config").is_none());

    // GET /v1/plugins
    let (status, list) = h
        .req_json(Method::GET, "/v1/plugins", Some(MASTER_TOKEN), None)
        .await;
    assert_eq!(status, StatusCode::OK);
    let box_entry = list["plugins"]
        .as_array()
        .unwrap()
        .iter()
        .find(|p| p["id"] == "box-mock")
        .unwrap();
    assert_eq!(box_entry["config_schema"], schema);
    assert_eq!(box_entry["default_config"], default_cfg);

    // GET /v1/plugins/{id}
    let (status, detail) = h
        .req_json(
            Method::GET,
            "/v1/plugins/box-mock",
            Some(MASTER_TOKEN),
            None,
        )
        .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(detail["plugin"]["config_schema"], schema);
    assert_eq!(detail["plugin"]["default_config"], default_cfg);

    // PUT /v1/plugins/{id}/config preserves default_config & config_schema while updating user_config
    let (status, updated) = h
        .req_json(
            Method::PUT,
            "/v1/plugins/box-mock/config",
            Some(MASTER_TOKEN),
            Some(json!({ "config": { "boxApiKey": "secret-123", "mode": "accurate" } })),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "update config failed: {updated}");
    assert_eq!(updated["plugin"]["config_schema"], schema);
    assert_eq!(updated["plugin"]["default_config"], default_cfg);
    assert_eq!(
        updated["plugin"]["user_config"],
        json!({ "boxApiKey": "secret-123", "mode": "accurate" })
    );

    // PUT /v1/plugins/{id}/disable & /enable both preserve config_schema and default_config
    let (status, disabled) = h
        .req_json(
            Method::PUT,
            "/v1/plugins/box-mock/disable",
            Some(MASTER_TOKEN),
            None,
        )
        .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(disabled["plugin"]["enabled"], false);
    assert_eq!(disabled["plugin"]["config_schema"], schema);
    assert_eq!(disabled["plugin"]["default_config"], default_cfg);

    let (status, enabled) = h
        .req_json(
            Method::PUT,
            "/v1/plugins/box-mock/enable",
            Some(MASTER_TOKEN),
            None,
        )
        .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(enabled["plugin"]["enabled"], true);
    assert_eq!(enabled["plugin"]["config_schema"], schema);
    assert_eq!(enabled["plugin"]["default_config"], default_cfg);

    // Reloading PluginHost from disk preserves config_schema & default_config
    let reloaded = PluginHost::new(
        h.data_dir.clone(),
        env!("CARGO_PKG_VERSION").to_string(),
        Duration::from_secs(15),
        Duration::from_secs(10),
    )
    .unwrap();
    let summary = reloaded.get_plugin("box-mock").unwrap();
    let summary_json = serde_json::to_value(&summary).unwrap();
    assert_eq!(summary_json["config_schema"], schema);
    assert_eq!(summary_json["default_config"], default_cfg);

    h.shutdown().await;
}

#[tokio::test]
async fn session_hot_update_live_options_policy_persistence_events_and_rejection() {
    let h = TestHarness::new();
    let zip = build_mock_plugin_zip("mock-agent", "0.1.0", json!({}), None);
    let (status, _) = h.import_zip(zip).await;
    assert_eq!(status, StatusCode::OK);

    let (status, created) = h
        .req_json(
            Method::POST,
            "/v1/sessions",
            Some(MASTER_TOKEN),
            Some(json!({
                "plugin_id": "mock-agent",
                "cwd": h.cwd,
                "options": { "model": "mock-pro" },
                "permission_policy": "manual"
            })),
        )
        .await;
    assert_eq!(status, StatusCode::CREATED, "create failed: {created}");
    let sid = created["record"]["id"].as_str().unwrap().to_string();
    h.wait_session_state(&sid, "idle").await;

    // Empty PATCH fails fast with 400 invalid_input
    let (status, err_body) = h
        .req_json(
            Method::PATCH,
            &format!("/v1/sessions/{sid}"),
            Some(MASTER_TOKEN),
            Some(json!({})),
        )
        .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "body: {err_body}");
    assert_eq!(err_body["error"]["code"], "invalid_input");

    // Hot-update model, effort, and permission_policy
    let (status, patched) = h
        .req_json(
            Method::PATCH,
            &format!("/v1/sessions/{sid}"),
            Some(MASTER_TOKEN),
            Some(json!({
                "options": { "model": "mock-fast", "effort": "high" },
                "permission_policy": "auto_approve"
            })),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "patch failed: {patched}");
    assert_eq!(patched["record"]["options"]["model"], "mock-fast");
    assert_eq!(patched["record"]["options"]["effort"], "high");
    assert_eq!(patched["record"]["permission_policy"], "auto_approve");

    let snap_opts = patched["snapshot"]["options"].as_array().unwrap();
    let model_desc = snap_opts.iter().find(|o| o["id"] == "model").unwrap();
    let effort_desc = snap_opts.iter().find(|o| o["id"] == "effort").unwrap();
    assert_eq!(model_desc["current_value"], "mock-fast");
    assert_eq!(effort_desc["current_value"], "high");

    // Verify SQLite persistence
    let stored = h.state.store.get_session(&sid).unwrap().unwrap();
    assert_eq!(stored.options.get("model"), Some(&json!("mock-fast")));
    assert_eq!(stored.options.get("effort"), Some(&json!("high")));
    assert_eq!(stored.permission_policy, PermissionPolicy::AutoApprove);

    // Verify ConfigChanged and OptionsUpdated events (without duplicate options.updated)
    let (status, ev_body) = h
        .req_json(
            Method::GET,
            &format!("/v1/sessions/{sid}/events?after_seq=0&limit=200"),
            Some(MASTER_TOKEN),
            None,
        )
        .await;
    assert_eq!(status, StatusCode::OK);
    let events = ev_body["events"].as_array().unwrap();
    let config_changes: Vec<(&str, &str)> = events
        .iter()
        .filter(|e| e["type"] == "config.changed")
        .map(|e| (e["option"].as_str().unwrap(), e["value"].as_str().unwrap()))
        .collect();
    assert!(config_changes.contains(&("model", "mock-fast")));
    assert!(config_changes.contains(&("effort", "high")));
    assert!(config_changes.contains(&("permission_policy", "auto_approve")));
    let options_updated_count = events
        .iter()
        .filter(|e| e["type"] == "options.updated")
        .count();
    // 1 on session start + 1 on PATCH (never duplicated!)
    assert_eq!(
        options_updated_count, 2,
        "expected exactly 2 options.updated events (open + patch), got {options_updated_count}"
    );

    // Send prompt verifying BOTH live auto_approve AND live applied_options inside plugin subprocess
    let (status, prompt_res) = h
        .req_json(
            Method::POST,
            &format!("/v1/sessions/{sid}/prompts"),
            Some(MASTER_TOKEN),
            Some(json!({ "text": "ASK_PERMISSION ECHO_OPTIONS" })),
        )
        .await;
    assert_eq!(status, StatusCode::ACCEPTED);
    let turn = prompt_res["turn"].as_u64().unwrap();
    let turn_events = h.wait_turn_finished(&sid, turn).await;
    let delta_text: String = turn_events
        .iter()
        .filter(|e| e["type"] == "message.delta" && e["turn"] == turn)
        .filter_map(|e| e["text"].as_str())
        .collect();
    assert!(
        delta_text.contains("permission=allowed"),
        "expected hot-updated auto_approve to allow permission, got: {delta_text}"
    );
    assert!(
        delta_text.contains(r#""model":"mock-fast""#) && delta_text.contains(r#""effort":"high""#),
        "expected plugin subprocess to hold updated options, got: {delta_text}"
    );

    // Plugin rejection fails fast and does NOT mutate stored options or permission_policy
    let (status, rej_body) = h
        .req_json(
            Method::PATCH,
            &format!("/v1/sessions/{sid}"),
            Some(MASTER_TOKEN),
            Some(json!({
                "options": { "sandbox": "strict" },
                "permission_policy": "auto_deny"
            })),
        )
        .await;
    assert_eq!(
        status,
        StatusCode::BAD_REQUEST,
        "expected rejection: {rej_body}"
    );
    let after_rej = h.state.store.get_session(&sid).unwrap().unwrap();
    assert!(!after_rej.options.contains_key("sandbox"));
    assert_eq!(after_rej.permission_policy, PermissionPolicy::AutoApprove);

    // Non-blocking mid-turn update while a turn is actively running
    let (status, slow_res) = h
        .req_json(
            Method::POST,
            &format!("/v1/sessions/{sid}/prompts"),
            Some(MASTER_TOKEN),
            Some(json!({ "text": "SLOW_STEER mid-turn check" })),
        )
        .await;
    assert_eq!(status, StatusCode::ACCEPTED);
    let slow_turn = slow_res["turn"].as_u64().unwrap();
    h.wait_session_state(&sid, "running").await;

    let (status, mid_patch) = h
        .req_json(
            Method::PATCH,
            &format!("/v1/sessions/{sid}"),
            Some(MASTER_TOKEN),
            Some(json!({ "options": { "mode": "plan" } })),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "mid-turn patch failed: {mid_patch}");
    assert_eq!(mid_patch["record"]["state"], "running");
    assert_eq!(mid_patch["record"]["options"]["mode"], "plan");
    h.wait_turn_finished(&sid, slow_turn).await;

    h.shutdown().await;
}

#[tokio::test]
async fn session_hot_update_legacy_plugin_allows_policy_only_and_rejects_options() {
    let h = TestHarness::new();
    let zip = build_mock_plugin_zip(
        "legacy-mock",
        "0.1.0",
        json!({ "legacyNoSessionUpdate": true }),
        None,
    );
    let (status, _) = h.import_zip(zip).await;
    assert_eq!(status, StatusCode::OK);

    let (status, created) = h
        .req_json(
            Method::POST,
            "/v1/sessions",
            Some(MASTER_TOKEN),
            Some(json!({
                "plugin_id": "legacy-mock",
                "cwd": h.cwd,
                "permission_policy": "manual"
            })),
        )
        .await;
    assert_eq!(status, StatusCode::CREATED);
    let sid = created["record"]["id"].as_str().unwrap().to_string();
    h.wait_session_state(&sid, "idle").await;

    // Policy-only update against legacy plugin succeeds because SessionRuntime enforces policy
    let (status, patched) = h
        .req_json(
            Method::PATCH,
            &format!("/v1/sessions/{sid}"),
            Some(MASTER_TOKEN),
            Some(json!({ "permission_policy": "auto_approve" })),
        )
        .await;
    assert_eq!(
        status,
        StatusCode::OK,
        "legacy policy-only update failed: {patched}"
    );
    assert_eq!(patched["record"]["permission_policy"], "auto_approve");

    // Verify new policy is enforced in live runtime
    let (status, prompt_res) = h
        .req_json(
            Method::POST,
            &format!("/v1/sessions/{sid}/prompts"),
            Some(MASTER_TOKEN),
            Some(json!({ "text": "ASK_PERMISSION" })),
        )
        .await;
    assert_eq!(status, StatusCode::ACCEPTED);
    let turn = prompt_res["turn"].as_u64().unwrap();
    let events = h.wait_turn_finished(&sid, turn).await;
    let delta: String = events
        .iter()
        .filter(|e| e["type"] == "message.delta" && e["turn"] == turn)
        .filter_map(|e| e["text"].as_str())
        .collect();
    assert!(delta.contains("permission=allowed"), "got: {delta}");

    // Non-empty options against legacy plugin MUST fail fast and never fake success
    let (status, err_body) = h
        .req_json(
            Method::PATCH,
            &format!("/v1/sessions/{sid}"),
            Some(MASTER_TOKEN),
            Some(json!({ "options": { "model": "mock-fast" } })),
        )
        .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "body: {err_body}");
    assert_eq!(err_body["error"]["code"], "unsupported_capability");
    let rec = h.state.store.get_session(&sid).unwrap().unwrap();
    assert!(!rec.options.contains_key("model"));

    h.shutdown().await;
}

#[tokio::test]
async fn session_update_stopped_session_persists_and_applies_on_resume() {
    let h = TestHarness::new();
    let zip = build_mock_plugin_zip("mock-agent", "0.1.0", json!({}), None);
    let (status, _) = h.import_zip(zip).await;
    assert_eq!(status, StatusCode::OK);

    let (status, created) = h
        .req_json(
            Method::POST,
            "/v1/sessions",
            Some(MASTER_TOKEN),
            Some(json!({
                "plugin_id": "mock-agent",
                "cwd": h.cwd,
                "permission_policy": "manual"
            })),
        )
        .await;
    assert_eq!(status, StatusCode::CREATED);
    let sid = created["record"]["id"].as_str().unwrap().to_string();
    h.wait_session_state(&sid, "idle").await;

    // Stop session without purging
    let (status, _) = h
        .req_json(
            Method::DELETE,
            &format!("/v1/sessions/{sid}"),
            Some(MASTER_TOKEN),
            None,
        )
        .await;
    assert_eq!(status, StatusCode::OK);
    h.wait_session_state(&sid, "stopped").await;

    // Update stopped session
    let (status, patched) = h
        .req_json(
            Method::PATCH,
            &format!("/v1/sessions/{sid}"),
            Some(MASTER_TOKEN),
            Some(json!({
                "options": { "model": "mock-fast", "mode": "plan" },
                "permission_policy": "auto_approve"
            })),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "stopped patch failed: {patched}");
    assert_eq!(patched["record"]["state"], "stopped");
    assert_eq!(patched["record"]["options"]["model"], "mock-fast");
    assert_eq!(patched["record"]["options"]["mode"], "plan");
    assert_eq!(patched["record"]["permission_policy"], "auto_approve");

    // Resume without passing overrides — persisted settings take effect!
    let (status, resumed) = h
        .req_json(
            Method::POST,
            &format!("/v1/sessions/{sid}/resume"),
            Some(MASTER_TOKEN),
            Some(json!({})),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "resume failed: {resumed}");
    h.wait_session_state(&sid, "idle").await;

    let (status, prompt_res) = h
        .req_json(
            Method::POST,
            &format!("/v1/sessions/{sid}/prompts"),
            Some(MASTER_TOKEN),
            Some(json!({ "text": "ASK_PERMISSION ECHO_OPTIONS" })),
        )
        .await;
    assert_eq!(status, StatusCode::ACCEPTED);
    let turn = prompt_res["turn"].as_u64().unwrap();
    let events = h.wait_turn_finished(&sid, turn).await;
    let delta: String = events
        .iter()
        .filter(|e| e["type"] == "message.delta" && e["turn"] == turn)
        .filter_map(|e| e["text"].as_str())
        .collect();
    assert!(delta.contains("permission=allowed"), "got: {delta}");
    assert!(
        delta.contains(r#""model":"mock-fast""#) && delta.contains(r#""mode":"plan""#),
        "got: {delta}"
    );

    h.shutdown().await;
}

#[tokio::test]
async fn session_update_enforces_auth_scope_ownership_not_found_and_cors() {
    let h = TestHarness::new();
    let zip = build_mock_plugin_zip("mock-agent", "0.1.0", json!({}), None);
    let (status, _) = h.import_zip(zip).await;
    assert_eq!(status, StatusCode::OK);

    // Issue scoped keys
    let mut keys = Vec::new();
    for (name, scopes) in [
        ("owner-a", json!(["own_sessions"])),
        ("owner-b", json!(["own_sessions"])),
        ("admin-all", json!(["all_sessions"])),
        ("plugins-only", json!(["manage_plugins"])),
    ] {
        let (status, body) = h
            .req_json(
                Method::POST,
                "/v1/keys",
                Some(MASTER_TOKEN),
                Some(json!({ "name": name, "scopes": scopes })),
            )
            .await;
        assert_eq!(status, StatusCode::CREATED, "create key failed: {body}");
        keys.push(body["key"].as_str().unwrap().to_string());
    }
    let (key_a, key_b, key_all, key_plugins) = (&keys[0], &keys[1], &keys[2], &keys[3]);

    // Owner A creates session
    let (status, created) = h
        .req_json(
            Method::POST,
            "/v1/sessions",
            Some(key_a),
            Some(json!({ "plugin_id": "mock-agent", "cwd": h.cwd })),
        )
        .await;
    assert_eq!(status, StatusCode::CREATED);
    let sid = created["record"]["id"].as_str().unwrap().to_string();
    h.wait_session_state(&sid, "idle").await;

    // Missing token -> 401
    let (status, _) = h
        .req_json(
            Method::PATCH,
            &format!("/v1/sessions/{sid}"),
            None,
            Some(json!({ "permission_policy": "auto_approve" })),
        )
        .await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);

    // Non-owner key B -> 403
    let (status, _) = h
        .req_json(
            Method::PATCH,
            &format!("/v1/sessions/{sid}"),
            Some(key_b),
            Some(json!({ "permission_policy": "auto_approve" })),
        )
        .await;
    assert_eq!(status, StatusCode::FORBIDDEN);

    // manage_plugins-only key -> 403
    let (status, _) = h
        .req_json(
            Method::PATCH,
            &format!("/v1/sessions/{sid}"),
            Some(key_plugins),
            Some(json!({ "permission_policy": "auto_approve" })),
        )
        .await;
    assert_eq!(status, StatusCode::FORBIDDEN);

    // Owner A -> 200
    let (status, body) = h
        .req_json(
            Method::PATCH,
            &format!("/v1/sessions/{sid}"),
            Some(key_a),
            Some(json!({ "options": { "model": "mock-fast" } })),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "owner patch failed: {body}");
    assert_eq!(body["record"]["options"]["model"], "mock-fast");

    // all_sessions key -> 200
    let (status, body) = h
        .req_json(
            Method::PATCH,
            &format!("/v1/sessions/{sid}"),
            Some(key_all),
            Some(json!({ "permission_policy": "auto_approve_reads" })),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "all_sessions patch failed: {body}");
    assert_eq!(body["record"]["permission_policy"], "auto_approve_reads");

    // Missing session -> 404
    let (status, _) = h
        .req_json(
            Method::PATCH,
            "/v1/sessions/does-not-exist",
            Some(MASTER_TOKEN),
            Some(json!({ "permission_policy": "auto_approve" })),
        )
        .await;
    assert_eq!(status, StatusCode::NOT_FOUND);

    // CORS preflight for PATCH from trusted Tauri WebView origin
    let cors_req = Request::builder()
        .method(Method::OPTIONS)
        .uri(format!("/v1/sessions/{sid}"))
        .header("origin", "http://tauri.localhost")
        .header("access-control-request-method", "PATCH")
        .header(
            "access-control-request-headers",
            "authorization, content-type",
        )
        .body(Body::empty())
        .unwrap();
    let cors_resp = h.router.clone().oneshot(cors_req).await.unwrap();
    assert_eq!(cors_resp.status(), StatusCode::NO_CONTENT);
    let methods = cors_resp
        .headers()
        .get("access-control-allow-methods")
        .unwrap()
        .to_str()
        .unwrap();
    assert!(methods.contains("PATCH"), "methods header: {methods}");

    h.shutdown().await;
}

#[tokio::test]
async fn cli_session_update_command_end_to_end() {
    let h = TestHarness::new();
    let zip = build_mock_plugin_zip("mock-agent", "0.1.0", json!({}), None);
    let (status, _) = h.import_zip(zip).await;
    assert_eq!(status, StatusCode::OK);

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let server_url = format!("http://{addr}");
    let app = h.router.clone();
    let srv_task = tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });

    let cfg_path = h._tmp.path().join("cli-config.json");
    let run_cli = |args: &[&str]| {
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_eucli-as"));
        for k in ["EUCLI_AS_CONFIG", "EUCLI_AS_SERVER", "EUCLI_AS_KEY"] {
            cmd.env_remove(k);
        }
        cmd.arg("--config")
            .arg(&cfg_path)
            .arg("--server")
            .arg(&server_url)
            .arg("--key")
            .arg(MASTER_TOKEN)
            .args(args)
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        cmd
    };

    let out = run_cli(&[
        "session",
        "new",
        "--plugin",
        "mock-agent",
        "--cwd",
        h.cwd.to_str().unwrap(),
    ])
    .output()
    .await
    .unwrap();
    assert!(
        out.status.success(),
        "session new failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let created: Value = serde_json::from_slice(&out.stdout).unwrap();
    let sid = created["record"]["id"].as_str().unwrap().to_string();
    h.wait_session_state(&sid, "idle").await;

    // Missing both --option and --permission-policy -> fail-fast exit 1
    let empty_out = run_cli(&["session", "update", &sid])
        .output()
        .await
        .unwrap();
    assert!(!empty_out.status.success());
    let err_json: Value = serde_json::from_slice(&empty_out.stderr).unwrap();
    assert_eq!(err_json["code"], "invalid_argument");

    // Valid update via CLI
    let upd_out = run_cli(&[
        "session",
        "update",
        &sid,
        "--option",
        "model=mock-fast",
        "--option",
        "effort=high",
        "--permission-policy",
        "auto_approve",
    ])
    .output()
    .await
    .unwrap();
    assert!(
        upd_out.status.success(),
        "session update failed: {}",
        String::from_utf8_lossy(&upd_out.stderr)
    );
    let updated: Value = serde_json::from_slice(&upd_out.stdout).unwrap();
    assert_eq!(updated["record"]["options"]["model"], "mock-fast");
    assert_eq!(updated["record"]["options"]["effort"], "high");
    assert_eq!(updated["record"]["permission_policy"], "auto_approve");

    // Rejected option via CLI -> fail-fast exit 1 with server error JSON on stderr
    let bad_out = run_cli(&["session", "update", &sid, "--option", "sandbox=strict"])
        .output()
        .await
        .unwrap();
    assert!(!bad_out.status.success());
    let bad_err: Value = serde_json::from_slice(&bad_out.stderr).unwrap();
    assert_eq!(bad_err["http_status"], 400);

    srv_task.abort();
    h.shutdown().await;
}
