use std::collections::HashMap;
use std::future::Future;
use std::io::{Cursor, Write};
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use axum::Router;
use axum::body::Body;
use axum::extract::Path as AxumPath;
use axum::http::{Request, StatusCode};
use axum::routing::get;
use base64::Engine;
use base64::engine::general_purpose::STANDARD as BASE64;
use eucli_agent_scheduler::attachments::AttachmentStore;
use eucli_agent_scheduler::auth::AuthConfig;
use eucli_agent_scheduler::config::ServerConfig;
use eucli_agent_scheduler::driver::{
    AgentDriver, DriverCommand, DriverError, DriverLaunchConfig, DriverSignal, PermissionDecision,
};
use eucli_agent_scheduler::event::{
    ElicitationStatus, ElicitationSubmission, EventBody, PendingElicitationInfo,
    PendingPermissionInfo, SteerOutcome, StopReason, Usage,
};
use eucli_agent_scheduler::manager::SessionManager;
use eucli_agent_scheduler::plugin::driver::PluginAgentDriver;
use eucli_agent_scheduler::plugin::host::PluginHost;
use eucli_agent_scheduler::plugin::lifecycle::PluginLifecycleManager;
use eucli_agent_scheduler::plugin::manifest::{
    PLUGIN_PROTOCOL_VERSION, PluginCapabilities, PluginCurrentRecord, PluginManifest,
};
use eucli_agent_scheduler::plugin::store_index::{StoreIndexClient, sha256_hex};
use eucli_agent_scheduler::plugin::{DrainSessionsHook, HostLifecycleHooks};
use eucli_agent_scheduler::store::Store;
use eucli_agent_scheduler::{AppState, build_router};
use http_body_util::BodyExt;
use serde_json::{Value, json};
use tempfile::TempDir;
use tokio::net::TcpListener;
use tokio::sync::mpsc;
use tower::ServiceExt;
use zip::ZipWriter;
use zip::write::SimpleFileOptions;

const TEST_TOKEN: &str = "test-secret-token-001";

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

fn build_manifest(
    id: &str,
    version: &str,
    capabilities: PluginCapabilities,
    config_schema: Option<Value>,
) -> PluginManifest {
    serde_json::from_value(json!({
        "protocolVersion": PLUGIN_PROTOCOL_VERSION,
        "id": id,
        "name": format!("Mock Plugin {id}"),
        "description": "Test plugin",
        "version": version,
        "schedulerCompatibility": ">=0.2.0, <1.0.0",
        "hosting": { "resident": true, "start": "lazy", "restart": "on-failure", "stopTimeoutMs": 2000 },
        "binaries": [{ "os": std::env::consts::OS, "arch": std::env::consts::ARCH, "path": current_target_binary_rel() }],
        "capabilities": capabilities,
        "configSchema": config_schema
    }))
    .unwrap()
}

fn build_mock_plugin_zip(
    id: &str,
    version: &str,
    capabilities: PluginCapabilities,
    default_config: Value,
    config_schema: Option<Value>,
) -> Vec<u8> {
    let manifest = build_manifest(id, version, capabilities, config_schema);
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

fn seed_plugin_on_disk(data_dir: &Path, id: &str, capabilities: PluginCapabilities) {
    let root = data_dir.join("plugins").join(id);
    let vdir = root.join("versions").join("0.1.0");
    let bin_dest = vdir.join(current_target_binary_rel());
    std::fs::create_dir_all(bin_dest.parent().unwrap()).unwrap();
    std::fs::write(&bin_dest, b"stub-binary").unwrap();
    let manifest = build_manifest(id, "0.1.0", capabilities, None);
    std::fs::write(
        vdir.join("manifest.json"),
        serde_json::to_vec_pretty(&manifest).unwrap(),
    )
    .unwrap();
    std::fs::write(vdir.join("config.json"), "{}").unwrap();
    let current = PluginCurrentRecord {
        plugin_id: id.into(),
        version: "0.1.0".into(),
        source: "seed".into(),
        sha256: None,
        installed_at: "2026-12-27T08:00:00Z".into(),
        updated_at: "2026-12-27T08:00:00Z".into(),
    };
    std::fs::write(
        root.join("current.json"),
        serde_json::to_vec_pretty(&current).unwrap(),
    )
    .unwrap();
}

#[derive(Debug, Clone)]
enum FakeMode {
    Normal { chunks: usize, delay_ms: u64 },
    RequirePermission { request_id: String },
    RequireElicitation { request_id: String },
}

#[derive(Debug, Default)]
struct FakeDriverState {
    launch_configs: Vec<DriverLaunchConfig>,
    cancelled_sessions: Vec<String>,
    answered_permissions: Vec<(String, String, PermissionDecision)>,
    answered_elicitations: Vec<(String, String, ElicitationSubmission)>,
}

#[derive(Clone)]
struct FakeAgentDriver {
    mode: FakeMode,
    state: Arc<Mutex<FakeDriverState>>,
}

impl FakeAgentDriver {
    fn new(mode: FakeMode) -> Self {
        Self {
            mode,
            state: Arc::new(Mutex::new(FakeDriverState::default())),
        }
    }

    fn state(&self) -> std::sync::MutexGuard<'_, FakeDriverState> {
        self.state.lock().unwrap()
    }
}

fn finish_turn(tx: &mpsc::UnboundedSender<DriverSignal>, turn: u64, stop_reason: StopReason) {
    let _ = tx.send(DriverSignal::Event {
        turn: Some(turn),
        body: EventBody::TurnFinished {
            stop_reason,
            usage: Usage {
                input_tokens: Some(12),
                output_tokens: Some(6),
                ..Usage::default()
            },
        },
        raw: None,
    });
    let _ = tx.send(DriverSignal::TurnCompleted { turn });
}

fn sample_perm_info(request_id: &str) -> PendingPermissionInfo {
    serde_json::from_value(json!({
        "request_id": request_id, "title": "Execute bash command",
        "tool_call_id": "tool-1", "kind": "execute", "raw_input": { "cmd": "ls" },
        "options": [
            { "id": "allow_once", "name": "Allow once", "kind": "allow_once" },
            { "id": "reject_once", "name": "Reject", "kind": "reject_once" }
        ]
    }))
    .unwrap()
}

fn sample_elic_info(request_id: &str) -> PendingElicitationInfo {
    serde_json::from_value(json!({
        "request_id": request_id, "title": "Deploy target", "description": "Specify fields",
        "fields": [
            { "id": "project", "label": "Project", "kind": "text", "required": true },
            { "id": "env", "label": "Environment", "kind": "select", "required": true,
              "default_value": "dev", "options": [{"value": "dev", "label": "Dev"}, {"value": "prod", "label": "Prod"}] }
        ],
        "requested_at": "2026-12-27T08:00:00.000Z", "expires_at": "2026-12-27T08:05:00.000Z"
    }))
    .unwrap()
}

impl AgentDriver for FakeAgentDriver {
    fn spawn(
        &self,
        cfg: DriverLaunchConfig,
        mut commands: mpsc::UnboundedReceiver<DriverCommand>,
        signals: mpsc::UnboundedSender<DriverSignal>,
    ) -> Pin<Box<dyn Future<Output = Result<(), DriverError>> + Send>> {
        let (mode, state) = (self.mode.clone(), Arc::clone(&self.state));
        Box::pin(async move {
            state.lock().unwrap().launch_configs.push(cfg.clone());
            let ext_id = cfg
                .external_session_id
                .clone()
                .unwrap_or_else(|| format!("ext-{}", cfg.session_id));
            let _ = signals.send(DriverSignal::Ready {
                external_session_id: Some(ext_id),
                pid: Some(4242),
                plugin_version: Some("0.1.0".into()),
                options: Vec::new(),
            });

            let mut pending_perm: Option<(String, u64)> = None;
            let mut pending_elic: Option<(String, u64)> = None;

            while let Some(cmd) = commands.recv().await {
                match cmd {
                    DriverCommand::Prompt { turn, .. } => match &mode {
                        FakeMode::Normal { chunks, delay_ms } => {
                            let mut cancelled = false;
                            for i in 0..*chunks {
                                if *delay_ms > 0 {
                                    tokio::time::sleep(Duration::from_millis(*delay_ms)).await;
                                }
                                while let Ok(mid) = commands.try_recv() {
                                    match mid {
                                        DriverCommand::Steer { reply, .. } => {
                                            let _ = reply.send(Ok((SteerOutcome::Injected, None)));
                                        }
                                        DriverCommand::Cancel => {
                                            state
                                                .lock()
                                                .unwrap()
                                                .cancelled_sessions
                                                .push(cfg.session_id.clone());
                                            cancelled = true;
                                        }
                                        DriverCommand::Close => {
                                            let _ = signals.send(DriverSignal::Exited {
                                                reason: "closed during turn".into(),
                                                is_error: false,
                                            });
                                            return Ok(());
                                        }
                                        DriverCommand::AnswerPermission {
                                            request_id,
                                            reply,
                                            ..
                                        } => {
                                            let _ = reply.send(Err(
                                                DriverError::PermissionNotFound(request_id),
                                            ));
                                        }
                                        DriverCommand::AnswerElicitation {
                                            request_id,
                                            reply,
                                            ..
                                        } => {
                                            let _ = reply.send(Err(
                                                DriverError::ElicitationNotFound(request_id),
                                            ));
                                        }
                                        DriverCommand::UpdateSession { options, reply, .. } => {
                                            let _ = reply.send(Ok((options, Vec::new())));
                                        }
                                        DriverCommand::Prompt { .. } => {}
                                    }
                                }
                                if cancelled {
                                    break;
                                }
                                let _ = signals.send(DriverSignal::Event {
                                    turn: Some(turn),
                                    body: EventBody::MessageDelta {
                                        text: format!("chunk-{i} "),
                                    },
                                    raw: Some(json!({"chunk": i})),
                                });
                            }
                            let stop = if cancelled {
                                StopReason::Cancelled
                            } else {
                                StopReason::EndTurn
                            };
                            finish_turn(&signals, turn, stop);
                        }
                        FakeMode::RequirePermission { request_id } => {
                            let info = sample_perm_info(request_id);
                            pending_perm = Some((request_id.clone(), turn));
                            let _ = signals.send(DriverSignal::Event {
                                turn: Some(turn),
                                body: EventBody::PermissionRequested {
                                    request_id: info.request_id.clone(),
                                    title: info.title.clone(),
                                    tool_call_id: info.tool_call_id.clone(),
                                    kind: info.kind.clone(),
                                    raw_input: info.raw_input.clone(),
                                    options: info.options.clone(),
                                },
                                raw: None,
                            });
                            let _ = signals.send(DriverSignal::PermissionPending(info));
                        }
                        FakeMode::RequireElicitation { request_id } => {
                            pending_elic = Some((request_id.clone(), turn));
                            let _ = signals.send(DriverSignal::ElicitationPending(
                                sample_elic_info(request_id),
                            ));
                        }
                    },
                    DriverCommand::Steer { reply, .. } => {
                        let _ = reply.send(Ok((SteerOutcome::Injected, None)));
                    }
                    DriverCommand::AnswerPermission {
                        request_id,
                        decision,
                        reply,
                    } => {
                        if !pending_perm
                            .as_ref()
                            .is_some_and(|(id, _)| id == &request_id)
                        {
                            let _ = reply.send(Err(DriverError::PermissionNotFound(request_id)));
                            continue;
                        }
                        let (_, turn) = pending_perm.take().unwrap();
                        state.lock().unwrap().answered_permissions.push((
                            cfg.session_id.clone(),
                            request_id.clone(),
                            decision.clone(),
                        ));
                        let _ = reply.send(Ok(()));
                        let _ = signals.send(DriverSignal::Event {
                            turn: Some(turn),
                            body: EventBody::PermissionAnswered {
                                request_id: request_id.clone(),
                                option_id: decision.option_id.clone(),
                                allow: decision.allow,
                                by: "caller".into(),
                            },
                            raw: None,
                        });
                        let _ = signals.send(DriverSignal::PermissionResolved { request_id });
                        finish_turn(
                            &signals,
                            turn,
                            if decision.allow {
                                StopReason::EndTurn
                            } else {
                                StopReason::Refusal
                            },
                        );
                    }
                    DriverCommand::AnswerElicitation {
                        request_id,
                        submission,
                        reply,
                    } => {
                        if !pending_elic
                            .as_ref()
                            .is_some_and(|(id, _)| id == &request_id)
                        {
                            let _ = reply.send(Err(DriverError::ElicitationNotFound(request_id)));
                            continue;
                        }
                        let (_, turn) = pending_elic.take().unwrap();
                        let status = submission.status;
                        state.lock().unwrap().answered_elicitations.push((
                            cfg.session_id.clone(),
                            request_id.clone(),
                            submission,
                        ));
                        let _ = reply.send(Ok(()));
                        let _ = signals.send(DriverSignal::Event {
                            turn: Some(turn),
                            body: EventBody::ElicitationResolved {
                                request_id: request_id.clone(),
                                status,
                                reason: None,
                            },
                            raw: None,
                        });
                        let _ = signals.send(DriverSignal::ElicitationResolved { request_id });
                        finish_turn(
                            &signals,
                            turn,
                            if status == ElicitationStatus::Submitted {
                                StopReason::EndTurn
                            } else {
                                StopReason::Cancelled
                            },
                        );
                    }
                    DriverCommand::UpdateSession { options, reply, .. } => {
                        let _ = reply.send(Ok((options, Vec::new())));
                    }
                    DriverCommand::Cancel => {
                        state
                            .lock()
                            .unwrap()
                            .cancelled_sessions
                            .push(cfg.session_id.clone());
                        if let Some((req_id, turn)) = pending_perm.take() {
                            let _ = signals
                                .send(DriverSignal::PermissionResolved { request_id: req_id });
                            finish_turn(&signals, turn, StopReason::Cancelled);
                        }
                    }
                    DriverCommand::Close => {
                        let _ = signals.send(DriverSignal::Exited {
                            reason: "closed".into(),
                            is_error: false,
                        });
                        return Ok(());
                    }
                }
            }
            Ok(())
        })
    }
}

struct TestHarness {
    dir: TempDir,
    app: Router,
    state: Arc<AppState>,
    workspace_dir: TempDir,
}

impl TestHarness {
    fn new(
        driver_override: Option<Arc<dyn AgentDriver>>,
        store_index_url: Option<String>,
        seed_plugins: &[(&str, PluginCapabilities)],
    ) -> Self {
        let (dir, workspace_dir) = (TempDir::new().unwrap(), TempDir::new().unwrap());
        for (id, caps) in seed_plugins {
            seed_plugin_on_disk(dir.path(), id, caps.clone());
        }
        let config = ServerConfig {
            host: "127.0.0.1".into(),
            port: 19401,
            data_dir: dir.path().to_path_buf(),
            instance_suffix: Some("001-http".into()),
            api_key: Some(TEST_TOKEN.into()),
            default_idle_ttl_secs: 300,
            default_permission_timeout_secs: 30,
            plugin_store_index_url: store_index_url,
            plugin_store_allowed_hosts: vec!["127.0.0.1".into()],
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
        let store = Store::open_in_memory().unwrap();
        let driver: Arc<dyn AgentDriver> = driver_override
            .unwrap_or_else(|| Arc::new(PluginAgentDriver::new(plugin_host.clone())));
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
            dir,
            app,
            state,
            workspace_dir,
        }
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
        let mut b = Request::builder().method(method).uri(uri);
        if let Some(tok) = token {
            b = b.header("Authorization", format!("Bearer {tok}"));
        }
        let req = match body {
            Some(val) => b
                .header("Content-Type", "application/json")
                .body(Body::from(serde_json::to_vec(&val).unwrap()))
                .unwrap(),
            None => b.body(Body::empty()).unwrap(),
        };
        self.send(req).await
    }

    async fn get(&self, uri: &str) -> (StatusCode, Value) {
        self.req("GET", uri, Some(TEST_TOKEN), None).await
    }
    async fn post(&self, uri: &str, body: Option<Value>) -> (StatusCode, Value) {
        self.req("POST", uri, Some(TEST_TOKEN), body).await
    }
    async fn put(&self, uri: &str, body: Option<Value>) -> (StatusCode, Value) {
        self.req("PUT", uri, Some(TEST_TOKEN), body).await
    }
    async fn del(&self, uri: &str) -> (StatusCode, Value) {
        self.req("DELETE", uri, Some(TEST_TOKEN), None).await
    }

    async fn wait_state(&self, sid: &str, expected: &str) -> Value {
        for _ in 0..150 {
            let (status, detail) = self.get(&format!("/v1/sessions/{sid}")).await;
            assert_eq!(status, StatusCode::OK);
            if detail["record"]["state"] == expected {
                return detail;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        panic!("timed out waiting for session {sid} -> {expected}");
    }
}

#[tokio::test]
async fn health_is_public_and_v1_requires_valid_auth() {
    let driver = Arc::new(FakeAgentDriver::new(FakeMode::Normal {
        chunks: 2,
        delay_ms: 5,
    }));
    let h = TestHarness::new(Some(driver), None, &[("full-plugin", full_caps())]);

    let (status, body) = h.req("GET", "/health", None, None).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["status"], "ok");
    assert_eq!(body["service"], "eucli-agent-scheduler");
    assert_eq!(body["instance_suffix"], "001-http");
    assert_eq!(body["active_sessions"], 0);
    assert_eq!(body["installed_plugins"], 1);

    for (uri, tok) in [
        ("/v1/plugins", None),
        ("/v1/sessions", Some("wrong-token")),
        ("/v1/does-not-exist", None),
    ] {
        let (status, body) = h.req("GET", uri, tok, None).await;
        assert_eq!(status, StatusCode::UNAUTHORIZED);
        assert_eq!(body["error"]["code"], "unauthorized");
    }

    let (status, body) = h
        .req(
            "GET",
            &format!("/v1/plugins?token={TEST_TOKEN}"),
            None,
            None,
        )
        .await;
    assert_eq!(status, StatusCode::OK);
    assert!(
        body["plugins"]
            .as_array()
            .unwrap()
            .iter()
            .any(|p| p["id"] == "full-plugin")
    );

    let (status, body) = h.get("/v1/does-not-exist").await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    assert_eq!(body["error"]["code"], "not_found");
}

#[tokio::test]
async fn plugin_import_probe_config_enable_disable_store_and_uninstall() {
    let schema = json!({
        "type": "object", "required": ["mode"], "additionalProperties": false,
        "properties": { "mode": { "type": "string", "enum": ["fast", "accurate"] }, "echoConfig": { "type": "boolean" } }
    });
    let zip_v1 = build_mock_plugin_zip(
        "mock-plugin",
        "0.1.0",
        full_caps(),
        json!({ "mode": "fast", "echoConfig": true }),
        Some(schema.clone()),
    );
    let zip_v2 = build_mock_plugin_zip(
        "mock-plugin",
        "0.2.0",
        full_caps(),
        json!({ "mode": "fast", "echoConfig": true }),
        Some(schema),
    );
    let zip_limited = build_mock_plugin_zip(
        "mock-limited",
        "0.1.0",
        PluginCapabilities::default(),
        json!({}),
        None,
    );
    let zip_store = build_mock_plugin_zip("store-only", "0.1.0", full_caps(), json!({}), None);

    let store_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = store_listener.local_addr().unwrap().port();
    let ver_json = |ver: &str, name: &str, bytes: &[u8]| {
        json!({
            "version": ver, "publishedAt": "2026-12-27T08:00:00Z",
            "schedulerCompatibility": ">=0.2.0, <1.0.0", "protocolVersion": 1, "capabilities": full_caps(),
            "artifacts": [{ "os": std::env::consts::OS, "arch": std::env::consts::ARCH,
                "url": format!("http://127.0.0.1:{port}/artifacts/{name}"),
                "sha256": sha256_hex(bytes), "sizeBytes": bytes.len() as u64 }]
        })
    };
    let catalog_json = json!({
        "schemaVersion": 1, "updatedAt": "2026-12-27T08:00:00Z",
        "plugins": [
            { "id": "mock-plugin", "name": "Mock Plugin", "description": "Catalog", "versions": [ver_json("0.2.0", "mock-v2.zip", &zip_v2)] },
            { "id": "store-only", "name": "Store Only", "description": "Store", "versions": [ver_json("0.1.0", "store-v1.zip", &zip_store)] }
        ]
    });
    let artifacts = Arc::new(HashMap::from([
        ("mock-v2.zip".to_string(), zip_v2),
        ("store-v1.zip".to_string(), zip_store),
    ]));
    let store_app = Router::new()
        .route(
            "/plugins.json",
            get({
                let cat = catalog_json.clone();
                move || {
                    let cat = cat.clone();
                    async move { axum::Json(cat) }
                }
            }),
        )
        .route(
            "/artifacts/{name}",
            get({
                let a = Arc::clone(&artifacts);
                move |AxumPath(name): AxumPath<String>| {
                    let a = Arc::clone(&a);
                    async move {
                        a.get(&name)
                            .map_or((StatusCode::NOT_FOUND, Vec::new()), |b| {
                                (StatusCode::OK, b.clone())
                            })
                    }
                }
            }),
        );
    let store_task = tokio::spawn(async move {
        let _ = axum::serve(store_listener, store_app).await;
    });

    let h = TestHarness::new(
        None,
        Some(format!("http://127.0.0.1:{port}/plugins.json")),
        &[],
    );

    // Raw ZIP import & JSON base64 import
    let (status, imp) = h
        .send(
            Request::builder()
                .method("POST")
                .uri("/v1/plugins/import")
                .header("Authorization", format!("Bearer {TEST_TOKEN}"))
                .header("Content-Type", "application/zip")
                .body(Body::from(zip_v1))
                .unwrap(),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "import failed: {imp}");
    assert_eq!(imp["result"]["version"], "0.1.0");
    assert_eq!(imp["plugin"]["health"]["status"], "ready");

    let (status, b64) = h
        .post(
            "/v1/plugins/import",
            Some(json!({ "zip_base64": BASE64.encode(&zip_limited) })),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "b64 import failed: {b64}");
    assert_eq!(b64["plugin"]["id"], "mock-limited");

    // Probe options, schema-validated config, disable/enable
    let (status, detail) = h.get("/v1/plugins/mock-plugin?probe_options=true").await;
    assert_eq!(status, StatusCode::OK);
    assert!(
        detail["options"]
            .as_array()
            .unwrap()
            .iter()
            .any(|o| o["id"] == "model")
    );

    let (status, bad_cfg) = h
        .put(
            "/v1/plugins/mock-plugin/config",
            Some(json!({ "config": { "mode": "turbo" } })),
        )
        .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(bad_cfg["error"]["code"], "invalid_input");

    let (status, ok_cfg) = h
        .put(
            "/v1/plugins/mock-plugin/config",
            Some(json!({ "config": { "mode": "accurate", "echoConfig": true } })),
        )
        .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(ok_cfg["plugin"]["user_config"]["mode"], "accurate");

    let (status, dis) = h.put("/v1/plugins/mock-plugin/disable", None).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(dis["plugin"]["enabled"], false);

    let (status, unavail) = h
        .post(
            "/v1/sessions",
            Some(json!({ "plugin_id": "mock-plugin", "cwd": h.workspace_dir.path() })),
        )
        .await;
    assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!(unavail["error"]["code"], "plugin_unavailable");

    assert_eq!(
        h.put("/v1/plugins/mock-plugin/enable", None).await.0,
        StatusCode::OK
    );
    assert_eq!(
        h.get("/v1/plugins/mock-plugin/install-state").await.1["install_state"]["stage"],
        "completed"
    );
    assert_eq!(
        h.post("/v1/plugins/mock-plugin/cancel", None).await.0,
        StatusCode::CONFLICT
    );

    // Store catalog enrichment -> update -> fresh install -> uninstall
    let (status, store) = h.get("/v1/store/plugins").await;
    assert_eq!(status, StatusCode::OK);
    let mock_e = store["plugins"]
        .as_array()
        .unwrap()
        .iter()
        .find(|p| p["id"] == "mock-plugin")
        .unwrap();
    assert_eq!(mock_e["installed_version"], "0.1.0");
    assert_eq!(mock_e["compatible_latest_version"], "0.2.0");
    assert_eq!(mock_e["update_available"], true);

    let (status, upd) = h.post("/v1/plugins/mock-plugin/update", None).await;
    assert_eq!(status, StatusCode::OK, "update failed: {upd}");
    assert_eq!(upd["result"]["previous_version"], "0.1.0");
    assert_eq!(upd["plugin"]["version"], "0.2.0");

    let (_, store2) = h.get("/v1/store/plugins").await;
    assert_eq!(
        store2["plugins"]
            .as_array()
            .unwrap()
            .iter()
            .find(|p| p["id"] == "mock-plugin")
            .unwrap()["update_available"],
        false
    );

    let (status, inst) = h
        .post(
            "/v1/plugins/store-only/install",
            Some(json!({ "version": "0.1.0" })),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "install failed: {inst}");
    assert_eq!(inst["plugin"]["id"], "store-only");

    let (status, del_p) = h.del("/v1/plugins/store-only?purge_data=true").await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        del_p,
        json!({ "removed": true, "plugin_id": "store-only", "purged_data": true })
    );
    assert!(!h.dir.path().join("plugins-data/store-only").exists());

    let (status, del_k) = h.del("/v1/plugins/mock-plugin?purge_data=false").await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        del_k,
        json!({ "removed": true, "plugin_id": "mock-plugin", "purged_data": false })
    );
    assert!(h.dir.path().join("plugins-data/mock-plugin").exists());

    h.state.manager.shutdown().await;
    h.state.plugin_host.shutdown_all().await;
    store_task.abort();
}

#[tokio::test]
async fn session_lifecycle_multimodal_capability_gating_resume_and_drain() {
    let driver = Arc::new(FakeAgentDriver::new(FakeMode::Normal {
        chunks: 2,
        delay_ms: 5,
    }));
    let h = TestHarness::new(
        Some(driver.clone()),
        None,
        &[
            ("full-plugin", full_caps()),
            ("limited-plugin", PluginCapabilities::default()),
        ],
    );

    assert_eq!(
        h.post(
            "/v1/sessions",
            Some(json!({ "plugin_id": "nonexistent", "cwd": h.workspace_dir.path() }))
        )
        .await
        .0,
        StatusCode::NOT_FOUND
    );
    assert_eq!(
        h.post(
            "/v1/sessions",
            Some(
                json!({ "plugin_id": "full-plugin", "cwd": h.workspace_dir.path().join("missing") })
            )
        )
        .await
        .0,
        StatusCode::BAD_REQUEST
    );

    let (status, created) = h
        .post(
            "/v1/sessions",
            Some(json!({
                "agent": "full-plugin", "cwd": h.workspace_dir.path(),
                "options": { "model": "explicit-model" }, "model": "ignored", "effort": "high", "mode": "code"
            })),
        )
        .await;
    assert_eq!(status, StatusCode::CREATED);
    assert_eq!(created["record"]["plugin_id"], "full-plugin");
    assert_eq!(created["record"]["options"]["model"], "explicit-model");
    assert_eq!(created["record"]["options"]["effort"], "high");
    assert_eq!(created["record"]["options"]["mode"], "code");
    let sid = created["record"]["id"].as_str().unwrap().to_string();
    h.wait_state(&sid, "idle").await;

    // Empty prompt -> 400; multimodal inline PNG -> stored + reusable via image_attachment
    assert_eq!(
        h.post(
            &format!("/v1/sessions/{sid}/prompts"),
            Some(json!({ "text": "   " }))
        )
        .await
        .0,
        StatusCode::BAD_REQUEST
    );
    let png_b64 = BASE64.encode(b"\x89PNG\r\n\x1a\nfake-png");
    let (status, p1) = h
        .post(
            &format!("/v1/sessions/{sid}/prompts"),
            Some(json!({ "blocks": [
                { "type": "text", "text": "inspect image" },
                { "type": "image", "mime_type": "image/png", "data_base64": png_b64, "filename": "ui.png" }
            ]})),
        )
        .await;
    assert_eq!(status, StatusCode::ACCEPTED);
    assert_eq!(p1["turn"], 1);
    h.wait_state(&sid, "idle").await;

    let (_, evs) = h
        .get(&format!(
            "/v1/sessions/{sid}/events?after_seq=0&include_raw=true"
        ))
        .await;
    let att_id = evs["events"]
        .as_array()
        .unwrap()
        .iter()
        .find(|e| e["type"] == "prompt.received")
        .unwrap()["blocks"][1]["attachment_id"]
        .as_str()
        .unwrap()
        .to_string();
    assert_eq!(att_id.len(), 64);

    let (status, p2) = h
        .post(
            &format!("/v1/sessions/{sid}/prompts"),
            Some(json!({ "blocks": [{ "type": "image_attachment", "attachment_id": att_id }] })),
        )
        .await;
    assert_eq!(status, StatusCode::ACCEPTED);
    assert_eq!(p2["turn"], 2);
    h.wait_state(&sid, "idle").await;

    assert_eq!(
        h.post(
            &format!("/v1/sessions/{sid}/steer"),
            Some(json!({ "text": "idle" }))
        )
        .await
        .0,
        StatusCode::CONFLICT
    );
    assert_eq!(
        h.post(&format!("/v1/sessions/{sid}/resume"), None).await.0,
        StatusCode::CONFLICT
    );

    // Stop -> resume with options override -> disable plugin drains active session
    assert_eq!(
        h.del(&format!("/v1/sessions/{sid}?purge=false")).await.1,
        json!({ "stopped": true, "purged": false })
    );
    let (status, resumed) = h
        .post(
            &format!("/v1/sessions/{sid}/resume"),
            Some(json!({ "options": { "effort": "low" } })),
        )
        .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(resumed["record"]["options"]["effort"], "low");
    assert_eq!(
        h.wait_state(&sid, "idle").await["record"]["resume_count"],
        1
    );
    assert!(driver.state().launch_configs.last().unwrap().resume);

    assert_eq!(
        h.put("/v1/plugins/full-plugin/disable", None).await.0,
        StatusCode::OK
    );
    assert_eq!(
        h.req("GET", "/health", None, None).await.1["active_sessions"],
        0
    );
    assert_eq!(
        h.get(&format!("/v1/sessions/{sid}")).await.1["record"]["state"],
        "stopped"
    );

    // Capability gating on limited-plugin
    let (_, lim) = h
        .post(
            "/v1/sessions",
            Some(json!({ "plugin_id": "limited-plugin", "cwd": h.workspace_dir.path() })),
        )
        .await;
    let lim_id = lim["record"]["id"].as_str().unwrap().to_string();
    h.wait_state(&lim_id, "idle").await;

    let (s1, b1) = h
        .post(
            &format!("/v1/sessions/{lim_id}/prompts"),
            Some(json!({ "blocks": [{ "type": "image", "mime_type": "image/png", "data_base64": png_b64 }] })),
        )
        .await;
    assert_eq!(
        (s1, b1["error"]["code"].as_str()),
        (StatusCode::BAD_REQUEST, Some("unsupported_capability"))
    );

    let (s2, b2) = h
        .post(
            &format!("/v1/sessions/{lim_id}/steer"),
            Some(json!({ "text": "nope" })),
        )
        .await;
    assert_eq!(
        (s2, b2["error"]["code"].as_str()),
        (StatusCode::BAD_REQUEST, Some("unsupported_capability"))
    );

    assert_eq!(
        h.del(&format!("/v1/sessions/{lim_id}?purge=false")).await.0,
        StatusCode::OK
    );
    let (s3, b3) = h.post(&format!("/v1/sessions/{lim_id}/resume"), None).await;
    assert_eq!(
        (s3, b3["error"]["code"].as_str()),
        (StatusCode::BAD_REQUEST, Some("unsupported_capability"))
    );

    for id in [&sid, &lim_id] {
        assert_eq!(
            h.del(&format!("/v1/sessions/{id}?purge=true")).await.1,
            json!({ "stopped": true, "purged": true })
        );
    }
}

#[tokio::test]
async fn permissions_elicitations_and_cancel_endpoints() {
    let perm_driver = Arc::new(FakeAgentDriver::new(FakeMode::RequirePermission {
        request_id: "perm-1".into(),
    }));
    let h = TestHarness::new(
        Some(perm_driver.clone()),
        None,
        &[("full-plugin", full_caps())],
    );
    let (_, created) = h
        .post(
            "/v1/sessions",
            Some(json!({ "plugin_id": "full-plugin", "cwd": h.workspace_dir.path() })),
        )
        .await;
    let sid = created["record"]["id"].as_str().unwrap().to_string();
    h.wait_state(&sid, "idle").await;

    assert_eq!(
        h.post(
            &format!("/v1/sessions/{sid}/prompts"),
            Some(json!({ "text": "run ls" }))
        )
        .await
        .0,
        StatusCode::ACCEPTED
    );
    assert_eq!(
        h.wait_state(&sid, "waiting_permission").await["snapshot"]["pending_permissions"][0]["request_id"],
        "perm-1"
    );
    assert_eq!(
        h.post(
            &format!("/v1/sessions/{sid}/permissions/perm-1"),
            Some(json!({ "decision": "maybe" }))
        )
        .await
        .0,
        StatusCode::BAD_REQUEST
    );
    assert_eq!(
        h.post(
            &format!("/v1/sessions/{sid}/permissions/perm-999"),
            Some(json!({ "allow": true }))
        )
        .await
        .0,
        StatusCode::NOT_FOUND
    );

    let (status, answered) = h
        .post(
            &format!("/v1/sessions/{sid}/permissions/perm-1"),
            Some(json!({ "allow": true, "option_id": "allow_once", "reason": "operator ok" })),
        )
        .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        answered,
        json!({ "answered": true, "request_id": "perm-1" })
    );
    h.wait_state(&sid, "idle").await;
    assert_eq!(
        perm_driver.state().answered_permissions[0].2,
        PermissionDecision {
            option_id: Some("allow_once".into()),
            allow: true,
            reason: Some("operator ok".into()),
        }
    );

    h.post(
        &format!("/v1/sessions/{sid}/prompts"),
        Some(json!({ "text": "again" })),
    )
    .await;
    h.wait_state(&sid, "waiting_permission").await;
    assert_eq!(
        h.post(
            &format!("/v1/sessions/{sid}/prompts"),
            Some(json!({ "text": "no-queue", "queue": false }))
        )
        .await
        .0,
        StatusCode::CONFLICT
    );
    assert_eq!(
        h.post(&format!("/v1/sessions/{sid}/cancel"), None).await.1,
        json!({ "cancelled": true })
    );
    h.wait_state(&sid, "idle").await;
    h.state.manager.shutdown().await;

    // Elicitation validation & submission
    let elic_driver = Arc::new(FakeAgentDriver::new(FakeMode::RequireElicitation {
        request_id: "elic-1".into(),
    }));
    let he = TestHarness::new(
        Some(elic_driver.clone()),
        None,
        &[("full-plugin", full_caps())],
    );
    let (_, created) = he
        .post(
            "/v1/sessions",
            Some(json!({ "plugin_id": "full-plugin", "cwd": he.workspace_dir.path() })),
        )
        .await;
    let esid = created["record"]["id"].as_str().unwrap().to_string();
    he.wait_state(&esid, "idle").await;

    he.post(
        &format!("/v1/sessions/{esid}/prompts"),
        Some(json!({ "text": "ask" })),
    )
    .await;
    assert_eq!(
        he.wait_state(&esid, "waiting_input").await["snapshot"]["pending_elicitation"]["request_id"],
        "elic-1"
    );
    assert_eq!(
        he.post(
            &format!("/v1/sessions/{esid}/elicitations/elic-1"),
            Some(json!({ "status": "submitted", "answers": { "env": "dev" } }))
        )
        .await
        .0,
        StatusCode::BAD_REQUEST
    );
    assert_eq!(
        he.post(
            &format!("/v1/sessions/{esid}/elicitations/elic-999"),
            Some(json!({ "status": "cancelled" }))
        )
        .await
        .0,
        StatusCode::NOT_FOUND
    );

    let (status, ok_form) = he
        .post(
            &format!("/v1/sessions/{esid}/elicitations/elic-1"),
            Some(
                json!({ "status": "submitted", "answers": { "project": "eucli", "env": "prod" } }),
            ),
        )
        .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        ok_form,
        json!({ "answered": true, "request_id": "elic-1", "status": "submitted" })
    );
    he.wait_state(&esid, "idle").await;
    assert_eq!(elic_driver.state().answered_elicitations.len(), 1);
    he.state.manager.shutdown().await;
}

async fn collect_sse_frames(
    addr: SocketAddr,
    path: &str,
    headers: &[(&str, &str)],
    expected: usize,
) -> (u16, String, Vec<(Option<String>, Option<String>)>) {
    let client = reqwest::Client::new();
    let mut req = client.get(format!("http://{addr}{path}"));
    for (k, v) in headers {
        req = req.header(*k, *v);
    }
    let resp = req.send().await.unwrap();
    let status = resp.status().as_u16();
    let ct = resp
        .headers()
        .get("content-type")
        .and_then(|v| v.to_str().ok())
        .unwrap_or_default()
        .to_string();
    let mut stream = resp.bytes_stream();
    let mut buf = String::new();
    let mut frames = Vec::new();
    let _ = tokio::time::timeout(Duration::from_secs(5), async {
        use futures_util::StreamExt;
        while frames.len() < expected {
            let Some(Ok(chunk)) = stream.next().await else {
                break;
            };
            buf.push_str(&String::from_utf8_lossy(&chunk).replace("\r\n", "\n"));
            while let Some(pos) = buf.find("\n\n") {
                let raw = buf[..pos].to_string();
                buf.drain(..pos + 2);
                let (mut id, mut ev, mut data) = (None, None, false);
                for line in raw.lines() {
                    if let Some(v) = line.strip_prefix("id:") {
                        id = Some(v.trim().to_string());
                    } else if let Some(v) = line.strip_prefix("event:") {
                        ev = Some(v.trim().to_string());
                    } else if line.starts_with("data:") {
                        data = true;
                    }
                }
                if data {
                    frames.push((id, ev));
                }
            }
        }
    })
    .await;
    (status, ct, frames)
}

#[tokio::test]
async fn sse_stream_delivers_events_and_resumes_from_after_seq_and_last_event_id() {
    let driver = Arc::new(FakeAgentDriver::new(FakeMode::Normal {
        chunks: 2,
        delay_ms: 10,
    }));
    let h = TestHarness::new(Some(driver), None, &[("full-plugin", full_caps())]);

    assert_eq!(
        h.get("/v1/sessions/any/stream?after_seq=-1").await.0,
        StatusCode::BAD_REQUEST
    );
    assert_eq!(
        h.send(
            Request::builder()
                .method("GET")
                .uri("/v1/sessions/any/stream")
                .header("Authorization", format!("Bearer {TEST_TOKEN}"))
                .header("Last-Event-ID", "not-a-number")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .0,
        StatusCode::BAD_REQUEST
    );

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let app = h.app.clone();
    let server_task = tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });

    let (_, created) = h
        .post(
            "/v1/sessions",
            Some(json!({ "plugin_id": "full-plugin", "cwd": h.workspace_dir.path() })),
        )
        .await;
    let sid = created["record"]["id"].as_str().unwrap().to_string();
    h.wait_state(&sid, "idle").await;

    let stream_path = format!("/v1/sessions/{sid}/stream?after_seq=0&token={TEST_TOKEN}");
    let sse_handle =
        tokio::spawn(async move { collect_sse_frames(addr, &stream_path, &[], 6).await });

    tokio::time::sleep(Duration::from_millis(30)).await;
    assert_eq!(
        h.post(
            &format!("/v1/sessions/{sid}/prompts"),
            Some(json!({ "text": "stream me" }))
        )
        .await
        .0,
        StatusCode::ACCEPTED
    );

    let (status, ct, frames) = sse_handle.await.unwrap();
    assert_eq!(status, 200);
    assert!(ct.starts_with("text/event-stream"));
    assert_eq!(frames.len(), 6);
    assert_eq!(frames[0].1.as_deref(), Some("session.started"));
    assert_eq!(frames[1].1.as_deref(), Some("prompt.received"));
    assert_eq!(frames[2].1.as_deref(), Some("turn.started"));
    assert_eq!(frames[5].1.as_deref(), Some("turn.finished"));

    let bearer = format!("Bearer {TEST_TOKEN}");
    let (s1, _, qf) = collect_sse_frames(
        addr,
        &format!("/v1/sessions/{sid}/stream?after_seq=4"),
        &[("Authorization", &bearer)],
        2,
    )
    .await;
    assert_eq!(s1, 200);
    assert_eq!(qf[0].0.as_deref(), Some("5"));
    assert_eq!(qf[1].0.as_deref(), Some("6"));

    let (s2, _, hf) = collect_sse_frames(
        addr,
        &format!("/v1/sessions/{sid}/stream"),
        &[("Authorization", &bearer), ("Last-Event-ID", "4")],
        2,
    )
    .await;
    assert_eq!(s2, 200);
    assert_eq!(hf[0].0.as_deref(), Some("5"));
    assert_eq!(hf[1].0.as_deref(), Some("6"));

    h.state.manager.shutdown().await;
    server_task.abort();
}
