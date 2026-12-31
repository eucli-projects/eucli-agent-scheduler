use std::collections::{HashMap, HashSet};
use std::io::{BufRead, BufReader, Cursor, Write};
use std::path::PathBuf;
use std::process::{Command as StdCommand, Stdio};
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
use eucli_agent_scheduler::plugin::process_metrics::{
    ProcessTableSnapshot, query_process_memory_bytes,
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

const MASTER_TOKEN: &str = "test-master-token-process-control";

fn target_binary_rel() -> &'static str {
    if cfg!(windows) {
        "bin/mock_agent_plugin.exe"
    } else {
        "bin/mock_agent_plugin"
    }
}

fn build_mock_plugin_zip(id: &str, resume: bool, default_config: Value) -> Vec<u8> {
    let caps: PluginCapabilities = serde_json::from_value(json!({
        "resume": resume,
        "multimodalImage": true,
        "steering": true,
        "elicitation": true,
        "configOptions": true,
        "commands": true,
        "plan": true,
        "usage": true
    }))
    .unwrap();
    let manifest: PluginManifest = serde_json::from_value(json!({
        "protocolVersion": PLUGIN_PROTOCOL_VERSION,
        "id": id,
        "name": format!("Mock Plugin {id}"),
        "description": "Process control test plugin",
        "version": "0.1.0",
        "schedulerCompatibility": ">=0.2.0, <1.0.0",
        "hosting": {
            "resident": true,
            "start": "lazy",
            "restart": "on-failure",
            "stopTimeoutMs": 2000
        },
        "binaries": [{
            "os": std::env::consts::OS,
            "arch": std::env::consts::ARCH,
            "path": target_binary_rel()
        }],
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
        zip.write_all(&serde_json::to_vec_pretty(&default_config).unwrap())
            .unwrap();
        zip.start_file(target_binary_rel(), exec_opts).unwrap();
        zip.write_all(&bin_bytes).unwrap();
        zip.finish().unwrap();
    }
    cursor.into_inner()
}

struct ProcessTestHarness {
    _dir: TempDir,
    workspace: TempDir,
    app: Router,
    state: Arc<AppState>,
}

impl ProcessTestHarness {
    fn new() -> Self {
        let dir = TempDir::new().unwrap();
        let workspace = TempDir::new().unwrap();
        // Deliberately inherit ServerConfig::default().default_idle_ttl_secs (0).
        let config = ServerConfig {
            host: "127.0.0.1".into(),
            port: 19420,
            data_dir: dir.path().to_path_buf(),
            instance_suffix: Some("proc-ctrl".into()),
            api_key: Some(MASTER_TOKEN.into()),
            default_permission_timeout_secs: 30,
            default_elicitation_timeout_secs: 30,
            ..ServerConfig::default()
        };
        assert_eq!(config.default_idle_ttl_secs, 0);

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
        let app = build_router(Arc::clone(&state));
        Self {
            _dir: dir,
            workspace,
            app,
            state,
        }
    }

    async fn import_plugin(&self, id: &str, resume: bool, default_config: Value) {
        let zip = build_mock_plugin_zip(id, resume, default_config);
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

    async fn create_session(&self, plugin_id: &str, idle_ttl_secs: Option<u64>) -> (String, Value) {
        let mut payload = json!({
            "plugin_id": plugin_id,
            "cwd": self.workspace.path()
        });
        if let Some(ttl) = idle_ttl_secs {
            payload["idle_ttl_secs"] = json!(ttl);
        }
        let (status, body) = self
            .req("POST", "/v1/sessions", Some(MASTER_TOKEN), Some(payload))
            .await;
        assert_eq!(status, StatusCode::CREATED, "create session failed: {body}");
        let sid = body["record"]["id"].as_str().unwrap().to_string();
        (sid, body)
    }

    async fn wait_session_until(
        &self,
        sid: &str,
        label: &str,
        predicate: impl Fn(&Value) -> bool,
    ) -> Value {
        for _ in 0..300 {
            let (status, detail) = self
                .req(
                    "GET",
                    &format!("/v1/sessions/{sid}"),
                    Some(MASTER_TOKEN),
                    None,
                )
                .await;
            assert_eq!(status, StatusCode::OK, "get session {sid} failed: {detail}");
            if predicate(&detail) {
                return detail;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        panic!("timed out waiting for session {sid} -> {label}");
    }

    async fn shutdown(&self) {
        self.state.manager.shutdown().await;
        self.state.plugin_host.shutdown_all().await;
    }
}

#[tokio::test]
async fn default_idle_ttl_is_zero_and_explicit_positive_ttl_still_auto_stops() {
    let h = ProcessTestHarness::new();
    h.import_plugin("ttl-plugin", true, json!({})).await;

    let (default_sid, created) = h.create_session("ttl-plugin", None).await;
    assert_eq!(created["record"]["idle_ttl_secs"], 0);
    h.wait_session_until(&default_sid, "idle", |d| d["record"]["state"] == "idle")
        .await;

    let (ttl_sid, created_ttl) = h.create_session("ttl-plugin", Some(1)).await;
    assert_eq!(created_ttl["record"]["idle_ttl_secs"], 1);
    h.wait_session_until(&ttl_sid, "idle", |d| d["record"]["state"] == "idle")
        .await;

    // Explicit idle_ttl_secs = 1 expires cleanly while default idle_ttl_secs = 0 remains idle.
    h.wait_session_until(&ttl_sid, "stopped by ttl", |d| {
        d["record"]["state"] == "stopped"
    })
    .await;
    let (_, default_detail) = h
        .req(
            "GET",
            &format!("/v1/sessions/{default_sid}"),
            Some(MASTER_TOKEN),
            None,
        )
        .await;
    assert_eq!(default_detail["record"]["state"], "idle");

    let (_, events_body) = h
        .req(
            "GET",
            &format!("/v1/sessions/{ttl_sid}/events"),
            Some(MASTER_TOKEN),
            None,
        )
        .await;
    assert!(
        events_body["events"]
            .as_array()
            .unwrap()
            .iter()
            .any(|ev| ev["type"] == "session.stopped" && ev["reason"] == "idle ttl expired")
    );

    h.shutdown().await;
}

#[tokio::test]
async fn send_prompt_auto_resumes_stopped_session_and_rejects_non_resumable_plugin() {
    let h = ProcessTestHarness::new();
    h.import_plugin("resumable-plugin", true, json!({})).await;
    h.import_plugin(
        "no-resume-plugin",
        false,
        json!({ "capabilities": { "resume": false } }),
    )
    .await;

    // 1. Resumable plugin: turn 1 -> stop -> send_prompt (queue: true) -> auto-resumes!
    let (sid, _) = h.create_session("resumable-plugin", None).await;
    h.wait_session_until(&sid, "idle", |d| d["record"]["state"] == "idle")
        .await;

    let (status, p1) = h
        .req(
            "POST",
            &format!("/v1/sessions/{sid}/prompts"),
            Some(MASTER_TOKEN),
            Some(json!({ "text": "before stop" })),
        )
        .await;
    assert_eq!(status, StatusCode::ACCEPTED);
    assert_eq!(p1["turn"], 1);
    h.wait_session_until(&sid, "turn 1 done", |d| {
        d["record"]["state"] == "idle"
            && d["snapshot"]["assistant_text_preview"]
                .as_str()
                .is_some_and(|t| t.contains("echo: before stop"))
    })
    .await;

    let (del_status, _) = h
        .req(
            "DELETE",
            &format!("/v1/sessions/{sid}?purge=false"),
            Some(MASTER_TOKEN),
            None,
        )
        .await;
    assert_eq!(del_status, StatusCode::OK);
    h.wait_session_until(&sid, "stopped", |d| d["record"]["state"] == "stopped")
        .await;

    // Send prompt directly to Stopped session WITHOUT calling /resume first.
    let (status, p2) = h
        .req(
            "POST",
            &format!("/v1/sessions/{sid}/prompts"),
            Some(MASTER_TOKEN),
            Some(json!({ "text": "after transparent auto-resume" })),
        )
        .await;
    assert_eq!(
        status,
        StatusCode::ACCEPTED,
        "auto-resume prompt failed: {p2}"
    );
    assert_eq!(p2["turn"], 2);
    assert_eq!(p2["queued"], false);

    let after_p2 = h
        .wait_session_until(&sid, "turn 2 done", |d| {
            d["record"]["state"] == "idle"
                && d["record"]["resume_count"] == 1
                && d["snapshot"]["assistant_text_preview"]
                    .as_str()
                    .is_some_and(|t| t.contains("echo: after transparent auto-resume"))
        })
        .await;
    assert_eq!(after_p2["record"]["resume_count"], 1);

    // Verify session.resumed was emitted before the auto-resumed prompt.received event.
    let (_, events_after_p2) = h
        .req(
            "GET",
            &format!("/v1/sessions/{sid}/events"),
            Some(MASTER_TOKEN),
            None,
        )
        .await;
    let evs = events_after_p2["events"].as_array().unwrap();
    let resumed_seq = evs
        .iter()
        .find(|ev| ev["type"] == "session.resumed")
        .and_then(|ev| ev["seq"].as_u64())
        .expect("session.resumed event");
    let prompt2_seq = evs
        .iter()
        .find(|ev| ev["type"] == "prompt.received" && ev["turn"] == 2)
        .and_then(|ev| ev["seq"].as_u64())
        .expect("turn 2 prompt.received event");
    assert!(
        resumed_seq < prompt2_seq,
        "expected session.resumed ({resumed_seq}) before turn 2 prompt.received ({prompt2_seq})"
    );

    // 2. Also verify queue=false works cleanly on auto-resume!
    h.req(
        "DELETE",
        &format!("/v1/sessions/{sid}?purge=false"),
        Some(MASTER_TOKEN),
        None,
    )
    .await;
    let (status, p3) = h
        .req(
            "POST",
            &format!("/v1/sessions/{sid}/prompts"),
            Some(MASTER_TOKEN),
            Some(json!({ "text": "auto-resume without queue", "queue": false })),
        )
        .await;
    assert_eq!(
        status,
        StatusCode::ACCEPTED,
        "no-queue auto-resume failed: {p3}"
    );
    assert_eq!(p3["turn"], 3);
    assert_eq!(p3["queued"], false);
    h.wait_session_until(&sid, "turn 3 done", |d| {
        d["record"]["state"] == "idle"
            && d["record"]["resume_count"] == 2
            && d["snapshot"]["assistant_text_preview"]
                .as_str()
                .is_some_and(|t| t.contains("echo: auto-resume without queue"))
    })
    .await;

    // 3. Non-resumable plugin: stop -> send_prompt returns clear unsupported_capability error.
    let (no_res_sid, _) = h.create_session("no-resume-plugin", None).await;
    h.wait_session_until(&no_res_sid, "idle", |d| d["record"]["state"] == "idle")
        .await;
    h.req(
        "DELETE",
        &format!("/v1/sessions/{no_res_sid}?purge=false"),
        Some(MASTER_TOKEN),
        None,
    )
    .await;
    let (err_status, err_body) = h
        .req(
            "POST",
            &format!("/v1/sessions/{no_res_sid}/prompts"),
            Some(MASTER_TOKEN),
            Some(json!({ "text": "should reject" })),
        )
        .await;
    assert_eq!(
        err_status,
        StatusCode::BAD_REQUEST,
        "unexpected: {err_body}"
    );
    assert_eq!(err_body["error"]["code"], "unsupported_capability");
    assert!(
        err_body["error"]["message"]
            .as_str()
            .unwrap()
            .contains("does not support resuming stopped sessions")
    );

    h.shutdown().await;
}

#[tokio::test]
async fn concurrent_prompts_on_stopped_session_auto_resume_exactly_once() {
    let h = ProcessTestHarness::new();
    h.import_plugin("race-plugin", true, json!({})).await;

    let (sid, _) = h.create_session("race-plugin", None).await;
    h.wait_session_until(&sid, "idle", |d| d["record"]["state"] == "idle")
        .await;
    h.req(
        "DELETE",
        &format!("/v1/sessions/{sid}?purge=false"),
        Some(MASTER_TOKEN),
        None,
    )
    .await;

    let uri = format!("/v1/sessions/{sid}/prompts");
    let (r1, r2) = tokio::join!(
        h.req(
            "POST",
            &uri,
            Some(MASTER_TOKEN),
            Some(json!({ "text": "concurrent-one" }))
        ),
        h.req(
            "POST",
            &uri,
            Some(MASTER_TOKEN),
            Some(json!({ "text": "concurrent-two" }))
        ),
    );
    assert_eq!(r1.0, StatusCode::ACCEPTED, "r1 failed: {}", r1.1);
    assert_eq!(r2.0, StatusCode::ACCEPTED, "r2 failed: {}", r2.1);

    let turns: HashSet<u64> = [
        r1.1["turn"].as_u64().unwrap(),
        r2.1["turn"].as_u64().unwrap(),
    ]
    .into_iter()
    .collect();
    assert_eq!(turns, HashSet::from([1, 2]));

    let detail = h
        .wait_session_until(&sid, "both concurrent turns done", |d| {
            d["record"]["state"] == "idle"
                && d["queued_prompts"] == 0
                && d["record"]["current_turn"] == 2
        })
        .await;
    assert_eq!(detail["record"]["resume_count"], 1);

    h.shutdown().await;
}

#[tokio::test]
async fn processes_endpoint_stop_managed_process_stop_plugin_host_and_rbac() {
    let h = ProcessTestHarness::new();
    h.import_plugin(
        "proc-alpha",
        true,
        json!({
            "reportProcesses": true,
            "reportSharedProcess": true,
            "reportSamePidProcess": true
        }),
    )
    .await;
    h.import_plugin("proc-beta", true, json!({ "reportProcesses": true }))
        .await;

    // Unauthenticated request rejected.
    let (unauth_status, _) = h.req("GET", "/v1/processes", None, None).await;
    assert_eq!(unauth_status, StatusCode::UNAUTHORIZED);

    // Before any plugin starts, process inventory is empty.
    let (status, empty) = h
        .req("GET", "/v1/processes", Some(MASTER_TOKEN), None)
        .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(empty["plugins"].as_array().unwrap().len(), 0);
    assert_eq!(empty["total_host_processes"], 0);
    assert_eq!(empty["total_agent_processes"], 0);
    assert_eq!(empty["total_memory_bytes"], 0);

    // Start sessions on proc-alpha (2 sessions) and proc-beta (1 session).
    let (s1, _) = h.create_session("proc-alpha", None).await;
    let (s2, _) = h.create_session("proc-alpha", None).await;
    let (s_beta, _) = h.create_session("proc-beta", None).await;
    h.wait_session_until(&s1, "s1 idle", |d| d["record"]["state"] == "idle")
        .await;
    h.wait_session_until(&s2, "s2 idle", |d| d["record"]["state"] == "idle")
        .await;
    h.wait_session_until(&s_beta, "s_beta idle", |d| d["record"]["state"] == "idle")
        .await;

    // Run a turn on s1 so it has history to verify preservation across plugin stop.
    let (p_status, _) = h
        .req(
            "POST",
            &format!("/v1/sessions/{s1}/prompts"),
            Some(MASTER_TOKEN),
            Some(json!({ "text": "keep my history" })),
        )
        .await;
    assert_eq!(p_status, StatusCode::ACCEPTED);
    h.wait_session_until(&s1, "s1 turn 1 done", |d| {
        d["record"]["state"] == "idle"
            && d["snapshot"]["assistant_text_preview"]
                .as_str()
                .is_some_and(|t| t.contains("echo: keep my history"))
    })
    .await;

    // Query GET /v1/processes and verify two-tier structure, live memory, and PID deduplication.
    let (status, procs) = h
        .req("GET", "/v1/processes", Some(MASTER_TOKEN), None)
        .await;
    assert_eq!(status, StatusCode::OK, "list processes failed: {procs}");
    let groups = procs["plugins"].as_array().unwrap();
    assert_eq!(groups.len(), 2);
    assert_eq!(procs["total_host_processes"], 2);
    // alpha: proc-shared + proc-inprocess + proc-s1 + proc-s2 = 4; beta: proc-s_beta = 1 => 5
    assert_eq!(procs["total_agent_processes"], 5);

    let alpha = &groups[0];
    assert_eq!(alpha["plugin_id"], "proc-alpha");
    assert_eq!(alpha["running"], true);
    let alpha_host_pid = alpha["host_pid"].as_u64().unwrap();
    let alpha_host_mem = alpha["host_memory_bytes"].as_u64().unwrap();
    assert!(alpha_host_pid > 0);
    assert!(alpha_host_mem > 0);
    assert!(!alpha["host_started_at"].as_str().unwrap().is_empty());

    let alpha_procs = alpha["processes"].as_array().unwrap();
    assert_eq!(alpha_procs.len(), 4);
    let inproc = alpha_procs
        .iter()
        .find(|p| p["process_id"] == "proc-inprocess")
        .unwrap();
    assert_eq!(inproc["pid"].as_u64().unwrap(), alpha_host_pid);
    assert_eq!(inproc["memory_bytes"].as_u64().unwrap(), alpha_host_mem);

    let shared = alpha_procs
        .iter()
        .find(|p| p["process_id"] == "proc-shared")
        .unwrap();
    assert_eq!(shared["kind"], "shared");
    assert!(shared["pid"].as_u64().unwrap() > 0);
    assert!(shared["memory_bytes"].as_u64().unwrap() > 0);

    // Verify PID deduplication: total_memory_bytes must NOT double-count alpha_host_pid.
    let naive_sum: u64 = groups
        .iter()
        .map(|g| {
            g["host_memory_bytes"].as_u64().unwrap_or(0)
                + g["processes"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .map(|p| p["memory_bytes"].as_u64().unwrap_or(0))
                    .sum::<u64>()
        })
        .sum();
    let total_mem = procs["total_memory_bytes"].as_u64().unwrap();
    assert!(total_mem > 0);
    assert_eq!(total_mem, naive_sum - alpha_host_mem);

    // Scoped API key RBAC check: key allowed only on proc-beta without manage_plugins.
    let (key_status, key_resp) = h
        .req(
            "POST",
            "/v1/keys",
            Some(MASTER_TOKEN),
            Some(json!({
                "name": "beta-only",
                "scopes": ["own_sessions"],
                "allowed_plugins": ["proc-beta"]
            })),
        )
        .await;
    assert_eq!(key_status, StatusCode::CREATED);
    let beta_token = key_resp["key"].as_str().unwrap().to_string();

    let (sc_status, sc_procs) = h.req("GET", "/v1/processes", Some(&beta_token), None).await;
    assert_eq!(sc_status, StatusCode::OK);
    assert_eq!(sc_procs["plugins"].as_array().unwrap().len(), 1);
    assert_eq!(sc_procs["plugins"][0]["plugin_id"], "proc-beta");
    assert_eq!(sc_procs["total_host_processes"], 1);
    assert_eq!(sc_procs["total_agent_processes"], 1);

    assert_eq!(
        h.req(
            "POST",
            "/v1/plugins/proc-alpha/stop",
            Some(&beta_token),
            None
        )
        .await
        .0,
        StatusCode::FORBIDDEN
    );
    assert_eq!(
        h.req(
            "POST",
            "/v1/plugins/proc-alpha/processes/stop",
            Some(&beta_token),
            Some(json!({ "process_id": "proc-shared" })),
        )
        .await
        .0,
        StatusCode::FORBIDDEN
    );

    // Stop a specific unattached managed process (proc-inprocess) via POST /v1/plugins/{id}/processes/stop.
    let (stop_proc_status, stop_proc_body) = h
        .req(
            "POST",
            "/v1/plugins/proc-alpha/processes/stop",
            Some(MASTER_TOKEN),
            Some(json!({ "process_id": "proc-inprocess" })),
        )
        .await;
    assert_eq!(
        stop_proc_status,
        StatusCode::OK,
        "stop proc failed: {stop_proc_body}"
    );
    assert_eq!(
        stop_proc_body,
        json!({ "stopped": true, "plugin_id": "proc-alpha", "process_id": "proc-inprocess" })
    );

    // Verify proc-inprocess is cleared from GET /v1/processes while host & sessions remain alive.
    let (_, after_proc_stop) = h
        .req("GET", "/v1/processes", Some(MASTER_TOKEN), None)
        .await;
    let alpha_after = after_proc_stop["plugins"]
        .as_array()
        .unwrap()
        .iter()
        .find(|g| g["plugin_id"] == "proc-alpha")
        .unwrap();
    assert_eq!(alpha_after["running"], true);
    assert!(
        !alpha_after["processes"]
            .as_array()
            .unwrap()
            .iter()
            .any(|p| p["process_id"] == "proc-inprocess")
    );
    assert_eq!(after_proc_stop["total_agent_processes"], 4);

    // Empty process_id rejected with 400.
    assert_eq!(
        h.req(
            "POST",
            "/v1/plugins/proc-alpha/processes/stop",
            Some(MASTER_TOKEN),
            Some(json!({ "process_id": "   " })),
        )
        .await
        .0,
        StatusCode::BAD_REQUEST
    );

    // Stop entire plugin host via POST /v1/plugins/{id}/stop.
    let (stop_host_status, stop_host_body) = h
        .req(
            "POST",
            "/v1/plugins/proc-alpha/stop",
            Some(MASTER_TOKEN),
            None,
        )
        .await;
    assert_eq!(
        stop_host_status,
        StatusCode::OK,
        "stop plugin failed: {stop_host_body}"
    );
    assert_eq!(stop_host_body["stopped"], true);
    assert_eq!(stop_host_body["plugin_id"], "proc-alpha");
    let closed_ids: HashSet<String> = stop_host_body["closed_session_ids"]
        .as_array()
        .unwrap()
        .iter()
        .map(|v| v.as_str().unwrap().to_string())
        .collect();
    assert_eq!(closed_ids, HashSet::from([s1.clone(), s2.clone()]));

    // Plugin stays enabled=true, running=false; sessions are stopped with history preserved.
    let (_, alpha_plugin) = h
        .req("GET", "/v1/plugins/proc-alpha", Some(MASTER_TOKEN), None)
        .await;
    assert_eq!(alpha_plugin["plugin"]["enabled"], true);
    assert_eq!(alpha_plugin["plugin"]["running"], false);
    assert!(alpha_plugin["plugin"]["pid"].is_null());

    let (_, s1_stopped) = h
        .req(
            "GET",
            &format!("/v1/sessions/{s1}"),
            Some(MASTER_TOKEN),
            None,
        )
        .await;
    assert_eq!(s1_stopped["record"]["state"], "stopped");
    assert!(
        s1_stopped["snapshot"]["assistant_text_preview"]
            .as_str()
            .unwrap()
            .contains("echo: keep my history")
    );

    let (_, procs_after_host_stop) = h
        .req("GET", "/v1/processes", Some(MASTER_TOKEN), None)
        .await;
    assert_eq!(
        procs_after_host_stop["plugins"].as_array().unwrap().len(),
        1
    );
    assert_eq!(
        procs_after_host_stop["plugins"][0]["plugin_id"],
        "proc-beta"
    );

    // Sending a prompt to stopped s1 lazily spins proc-alpha back up AND auto-resumes s1!
    let (revive_status, revive_body) = h
        .req(
            "POST",
            &format!("/v1/sessions/{s1}/prompts"),
            Some(MASTER_TOKEN),
            Some(json!({ "text": "revived after plugin stop" })),
        )
        .await;
    assert_eq!(
        revive_status,
        StatusCode::ACCEPTED,
        "revive prompt failed: {revive_body}"
    );
    h.wait_session_until(&s1, "revived turn done", |d| {
        d["record"]["state"] == "idle"
            && d["record"]["resume_count"] == 1
            && d["snapshot"]["assistant_text_preview"]
                .as_str()
                .is_some_and(|t| t.contains("echo: revived after plugin stop"))
    })
    .await;

    let (_, procs_revived) = h
        .req("GET", "/v1/processes", Some(MASTER_TOKEN), None)
        .await;
    assert_eq!(procs_revived["total_host_processes"], 2);
    let alpha_revived = procs_revived["plugins"]
        .as_array()
        .unwrap()
        .iter()
        .find(|g| g["plugin_id"] == "proc-alpha")
        .unwrap();
    assert_eq!(alpha_revived["running"], true);
    assert!(alpha_revived["host_pid"].as_u64().unwrap() > 0);

    h.shutdown().await;
}

#[tokio::test]
async fn shared_process_stop_and_crash_close_sessions_and_allow_auto_resume() {
    let h = ProcessTestHarness::new();
    h.import_plugin(
        "shared-plugin",
        true,
        json!({
            "reportProcesses": true,
            "sharedOnly": true
        }),
    )
    .await;

    // a) Two sessions mounted on shared managed process "shared:default".
    let (s1, _) = h.create_session("shared-plugin", None).await;
    let (s2, _) = h.create_session("shared-plugin", None).await;
    h.wait_session_until(&s1, "s1 idle", |d| d["record"]["state"] == "idle")
        .await;
    h.wait_session_until(&s2, "s2 idle", |d| d["record"]["state"] == "idle")
        .await;

    let (status, procs_before) = h
        .req("GET", "/v1/processes", Some(MASTER_TOKEN), None)
        .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(procs_before["total_host_processes"], 1);
    assert_eq!(procs_before["total_agent_processes"], 1);
    let shared_proc = &procs_before["plugins"][0]["processes"][0];
    assert_eq!(shared_proc["process_id"], "shared:default");
    assert_eq!(shared_proc["kind"], "shared");
    let mounted: HashSet<String> = shared_proc["session_ids"]
        .as_array()
        .unwrap()
        .iter()
        .map(|v| v.as_str().unwrap().to_string())
        .collect();
    assert_eq!(mounted, HashSet::from([s1.clone(), s2.clone()]));

    // b) Stop "shared:default" via POST /v1/plugins/{id}/processes/stop.
    let (stop_status, stop_body) = h
        .req(
            "POST",
            "/v1/plugins/shared-plugin/processes/stop",
            Some(MASTER_TOKEN),
            Some(json!({ "process_id": "shared:default" })),
        )
        .await;
    assert_eq!(
        stop_status,
        StatusCode::OK,
        "stop shared failed: {stop_body}"
    );
    assert_eq!(
        stop_body,
        json!({
            "stopped": true,
            "plugin_id": "shared-plugin",
            "process_id": "shared:default"
        })
    );

    // c) Immediately assert BOTH s1 and s2 are deterministically stopped (never stuck in idle)
    //    and GET /v1/processes reports processes == [].
    let (_, s1_after_stop) = h
        .req(
            "GET",
            &format!("/v1/sessions/{s1}"),
            Some(MASTER_TOKEN),
            None,
        )
        .await;
    let (_, s2_after_stop) = h
        .req(
            "GET",
            &format!("/v1/sessions/{s2}"),
            Some(MASTER_TOKEN),
            None,
        )
        .await;
    assert_eq!(s1_after_stop["record"]["state"], "stopped");
    assert_eq!(s2_after_stop["record"]["state"], "stopped");

    let (_, procs_after_stop) = h
        .req("GET", "/v1/processes", Some(MASTER_TOKEN), None)
        .await;
    assert_eq!(procs_after_stop["total_host_processes"], 1);
    assert_eq!(procs_after_stop["total_agent_processes"], 0);
    assert_eq!(
        procs_after_stop["plugins"][0]["processes"]
            .as_array()
            .unwrap()
            .len(),
        0
    );

    // d) Immediately send POST /v1/sessions/{s1}/prompts WITHOUT calling /resume -> 202 & resume_count == 1.
    let (p1_status, p1_body) = h
        .req(
            "POST",
            &format!("/v1/sessions/{s1}/prompts"),
            Some(MASTER_TOKEN),
            Some(json!({ "text": "after shared stop" })),
        )
        .await;
    assert_eq!(
        p1_status,
        StatusCode::ACCEPTED,
        "auto-resume failed: {p1_body}"
    );
    let after_p1 = h
        .wait_session_until(&s1, "s1 resumed turn done", |d| {
            d["record"]["state"] == "idle"
                && d["record"]["resume_count"] == 1
                && d["snapshot"]["assistant_text_preview"]
                    .as_str()
                    .is_some_and(|t| t.contains("echo: after shared stop"))
        })
        .await;
    assert_eq!(after_p1["record"]["resume_count"], 1);

    // e) Simulated unexpected CLI crash (process-exit:shared:default with error: Some("simulated crash"))
    //    transitions s1 cleanly out of active into "error" with TurnFailed emitted.
    let (crash_status, crash_body) = h
        .req(
            "POST",
            &format!("/v1/sessions/{s1}/prompts"),
            Some(MASTER_TOKEN),
            Some(json!({ "text": "SIMULATE_PROC_EXIT" })),
        )
        .await;
    assert_eq!(
        crash_status,
        StatusCode::ACCEPTED,
        "crash trigger failed: {crash_body}"
    );
    let crashed = h
        .wait_session_until(&s1, "s1 errored after process-exit", |d| {
            d["record"]["state"] == "error"
        })
        .await;
    assert!(
        crashed["record"]["last_error"]
            .as_str()
            .unwrap_or_default()
            .contains("simulated crash")
    );
    let (_, crash_events) = h
        .req(
            "GET",
            &format!("/v1/sessions/{s1}/events"),
            Some(MASTER_TOKEN),
            None,
        )
        .await;
    assert!(
        crash_events["events"]
            .as_array()
            .unwrap()
            .iter()
            .any(|ev| ev["type"] == "turn.failed")
    );

    // f) Subsequent POST /v1/sessions/{s1}/prompts transparently auto-resumes from "error" state!
    let (rec_status, rec_body) = h
        .req(
            "POST",
            &format!("/v1/sessions/{s1}/prompts"),
            Some(MASTER_TOKEN),
            Some(json!({ "text": "recovered from crash" })),
        )
        .await;
    assert_eq!(
        rec_status,
        StatusCode::ACCEPTED,
        "auto-resume from error failed: {rec_body}"
    );
    let recovered = h
        .wait_session_until(&s1, "s1 recovered turn done", |d| {
            d["record"]["state"] == "idle"
                && d["record"]["resume_count"] == 2
                && d["snapshot"]["assistant_text_preview"]
                    .as_str()
                    .is_some_and(|t| t.contains("echo: recovered from crash"))
        })
        .await;
    assert_eq!(recovered["record"]["resume_count"], 2);
    assert!(recovered["record"]["last_error"].is_null());

    h.shutdown().await;
}

#[test]
fn live_os_process_table_snapshot_measures_real_multi_level_subprocess_tree() {
    let mut launcher = StdCommand::new(env!("CARGO_BIN_EXE_mock_agent_plugin"))
        .args(["--sleep-tree", "2"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .expect("spawn 3-level sleep tree");

    let mut ready_line = String::new();
    {
        let stdout = launcher.stdout.take().expect("launcher stdout");
        BufReader::new(stdout)
            .read_line(&mut ready_line)
            .expect("read ready line");
    }
    let pids: Vec<u32> = ready_line
        .trim()
        .strip_prefix("ready:")
        .expect("ready:<pids> prefix")
        .split(',')
        .map(|s| s.parse::<u32>().expect("numeric pid"))
        .collect();
    assert_eq!(
        pids.len(),
        3,
        "expected root + child + grandchild: {pids:?}"
    );
    let (root_pid, mid_pid, leaf_pid) = (pids[0], pids[1], pids[2]);
    assert_eq!(root_pid, launcher.id());

    let single_root = query_process_memory_bytes(root_pid).expect("single root memory");
    assert!(single_root > 0);

    let snap = ProcessTableSnapshot::capture();
    let mut cache = HashMap::new();
    let full = snap.measure_subtree(root_pid, &HashSet::new(), &mut cache);
    assert_eq!(full.child_process_count, 2);
    assert!(full.counted_pids.contains(&root_pid));
    assert!(full.counted_pids.contains(&mid_pid));
    assert!(full.counted_pids.contains(&leaf_pid));

    // Excluding mid_pid must prune both mid_pid and its descendant leaf_pid.
    let pruned = snap.measure_subtree(root_pid, &HashSet::from([mid_pid]), &mut cache);
    assert_eq!(pruned.child_process_count, 0);
    assert_eq!(pruned.counted_pids, vec![root_pid]);
    let pruned_mem = pruned.memory_bytes.expect("pruned root memory");
    assert!(pruned_mem > 0);
    assert_eq!(Some(pruned_mem), cache[&root_pid]);
    assert!(
        full.memory_bytes.expect("full subtree memory") > pruned_mem,
        "expected subtree memory {:?} > single root {pruned_mem}",
        full.memory_bytes
    );
    assert!(single_root > 0);

    drop(launcher.stdin.take());
    let _ = launcher.wait();
}

#[tokio::test]
async fn processes_endpoint_aggregates_managed_subtree_memory_without_double_counting_host() {
    let h = ProcessTestHarness::new();
    h.import_plugin(
        "tree-plugin",
        true,
        json!({
            "reportProcesses": true,
            "sharedOnly": true,
            "spawnTreeDepth": 2
        }),
    )
    .await;

    let (sid, _) = h.create_session("tree-plugin", None).await;
    h.wait_session_until(&sid, "idle", |d| d["record"]["state"] == "idle")
        .await;

    let (status, procs) = h
        .req("GET", "/v1/processes", Some(MASTER_TOKEN), None)
        .await;
    assert_eq!(status, StatusCode::OK, "list processes failed: {procs}");
    assert_eq!(procs["total_host_processes"], 1);
    assert_eq!(procs["total_agent_processes"], 1);

    let group = &procs["plugins"][0];
    assert_eq!(group["plugin_id"], "tree-plugin");
    let host_mem = group["host_memory_bytes"].as_u64().expect("host memory");
    assert!(host_mem > 0);

    let shared = &group["processes"][0];
    assert_eq!(shared["process_id"], "shared:default");
    assert_eq!(shared["child_process_count"], 2);
    let shared_pid = shared["pid"].as_u64().expect("shared pid") as u32;
    let shared_mem = shared["memory_bytes"].as_u64().expect("shared memory");
    let single_wrapper_mem =
        query_process_memory_bytes(shared_pid).expect("wrapper single-pid memory");
    assert!(
        shared_mem > single_wrapper_mem,
        "expected managed subtree memory {shared_mem} > single wrapper {single_wrapper_mem}"
    );

    // Host memory excludes the managed agent subtree, so total == host + managed (no double count).
    let total_mem = procs["total_memory_bytes"].as_u64().unwrap();
    assert_eq!(total_mem, host_mem + shared_mem);

    // Stopping managed process cleans up the tree cleanly.
    let (stop_status, _) = h
        .req(
            "POST",
            "/v1/plugins/tree-plugin/processes/stop",
            Some(MASTER_TOKEN),
            Some(json!({ "process_id": "shared:default" })),
        )
        .await;
    assert_eq!(stop_status, StatusCode::OK);

    let (_, after_stop) = h
        .req("GET", "/v1/processes", Some(MASTER_TOKEN), None)
        .await;
    assert_eq!(after_stop["total_agent_processes"], 0);

    h.shutdown().await;
}
