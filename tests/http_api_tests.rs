use std::future::Future;
use std::net::SocketAddr;
use std::pin::Pin;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use axum::Router;
use axum::body::Body;
use axum::http::{Request, StatusCode};
use eucli_agent_scheduler::agents::AgentRegistry;
use eucli_agent_scheduler::auth::AuthConfig;
use eucli_agent_scheduler::config::ServerConfig;
use eucli_agent_scheduler::driver::{
    AgentDriver, DriverCommand, DriverError, DriverLaunchConfig, DriverSignal, PermissionDecision,
};
use eucli_agent_scheduler::event::{
    EventBody, PendingPermissionInfo, PermissionOption, StopReason, Usage,
};
use eucli_agent_scheduler::manager::SessionManager;
use eucli_agent_scheduler::store::Store;
use eucli_agent_scheduler::{AppState, build_router};
use http_body_util::BodyExt;
use serde_json::{Value, json};
use tempfile::TempDir;
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::mpsc;
use tower::ServiceExt;

const TEST_TOKEN: &str = "test-secret-token-001";

#[derive(Debug, Clone)]
enum FakeMode {
    Normal {
        chunks_per_turn: usize,
        chunk_delay_ms: u64,
    },
    RequirePermission {
        request_id: String,
    },
}

impl Default for FakeMode {
    fn default() -> Self {
        Self::Normal {
            chunks_per_turn: 2,
            chunk_delay_ms: 5,
        }
    }
}

#[derive(Debug, Default)]
struct FakeDriverState {
    cancelled_sessions: Vec<String>,
    answered_permissions: Vec<(String, String, PermissionDecision)>,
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

    fn cancelled_sessions(&self) -> Vec<String> {
        self.state.lock().unwrap().cancelled_sessions.clone()
    }

    fn answered_permissions(&self) -> Vec<(String, String, PermissionDecision)> {
        self.state.lock().unwrap().answered_permissions.clone()
    }
}

impl AgentDriver for FakeAgentDriver {
    fn spawn(
        &self,
        cfg: DriverLaunchConfig,
        mut commands: mpsc::UnboundedReceiver<DriverCommand>,
        signals: mpsc::UnboundedSender<DriverSignal>,
    ) -> Pin<Box<dyn Future<Output = Result<(), DriverError>> + Send>> {
        let mode = self.mode.clone();
        let state = Arc::clone(&self.state);

        Box::pin(async move {
            let _ = signals.send(DriverSignal::Ready {
                agent_session_id: Some(format!("acp-{}", cfg.session_id)),
                pid: Some(4242),
                adapter: Some("fake-acp 0.1".to_string()),
            });

            let mut pending_perm: Option<(String, u64)> = None;

            while let Some(cmd) = commands.recv().await {
                match cmd {
                    DriverCommand::Prompt { turn, text } => {
                        let _ = signals.send(DriverSignal::Event {
                            turn: Some(turn),
                            body: EventBody::TurnStarted { prompt: text },
                            raw: Some(json!({"turn": turn, "kind": "prompt"})),
                        });

                        match &mode {
                            FakeMode::Normal {
                                chunks_per_turn,
                                chunk_delay_ms,
                            } => {
                                let mut cancelled = false;
                                for i in 0..*chunks_per_turn {
                                    if *chunk_delay_ms > 0 {
                                        tokio::time::sleep(Duration::from_millis(*chunk_delay_ms))
                                            .await;
                                    }
                                    while let Ok(pending_cmd) = commands.try_recv() {
                                        match pending_cmd {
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
                                                    reason: "closed during turn".to_string(),
                                                    is_error: false,
                                                });
                                                return Ok(());
                                            }
                                            DriverCommand::AnswerPermission { reply, .. } => {
                                                let _ = reply.send(Err(
                                                    DriverError::PermissionNotFound(
                                                        "none".to_string(),
                                                    ),
                                                ));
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

                                let stop_reason = if cancelled {
                                    StopReason::Cancelled
                                } else {
                                    StopReason::EndTurn
                                };
                                let _ = signals.send(DriverSignal::Event {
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
                                let _ = signals.send(DriverSignal::TurnCompleted { turn });
                            }
                            FakeMode::RequirePermission { request_id } => {
                                let info = PendingPermissionInfo {
                                    request_id: request_id.clone(),
                                    title: "Execute bash command".to_string(),
                                    tool_call_id: Some("tool-1".to_string()),
                                    kind: Some("execute".to_string()),
                                    raw_input: Some(json!({"cmd": "ls"})),
                                    options: vec![
                                        PermissionOption {
                                            id: "allow_once".to_string(),
                                            name: "Allow once".to_string(),
                                            kind: "allow_once".to_string(),
                                        },
                                        PermissionOption {
                                            id: "reject_once".to_string(),
                                            name: "Reject".to_string(),
                                            kind: "reject_once".to_string(),
                                        },
                                    ],
                                    created_at: None,
                                };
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
                        }
                    }
                    DriverCommand::AnswerPermission {
                        request_id,
                        decision,
                        reply,
                    } => {
                        let matches = pending_perm
                            .as_ref()
                            .is_some_and(|(id, _)| id == &request_id);
                        if !matches {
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
                                by: "caller".to_string(),
                            },
                            raw: None,
                        });
                        let _ = signals.send(DriverSignal::PermissionResolved { request_id });
                        let _ = signals.send(DriverSignal::Event {
                            turn: Some(turn),
                            body: EventBody::TurnFinished {
                                stop_reason: if decision.allow {
                                    StopReason::EndTurn
                                } else {
                                    StopReason::Refusal
                                },
                                usage: Usage::default(),
                            },
                            raw: None,
                        });
                        let _ = signals.send(DriverSignal::TurnCompleted { turn });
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
                            let _ = signals.send(DriverSignal::Event {
                                turn: Some(turn),
                                body: EventBody::TurnFinished {
                                    stop_reason: StopReason::Cancelled,
                                    usage: Usage::default(),
                                },
                                raw: None,
                            });
                            let _ = signals.send(DriverSignal::TurnCompleted { turn });
                        }
                    }
                    DriverCommand::Close => {
                        let _ = signals.send(DriverSignal::Exited {
                            reason: "closed".to_string(),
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
    _dir: TempDir,
    app: Router,
    state: Arc<AppState>,
    workspace_dir: TempDir,
}

fn setup_harness(max_concurrent_sessions: usize, driver: Arc<dyn AgentDriver>) -> TestHarness {
    let dir = TempDir::new().unwrap();
    let workspace_dir = TempDir::new().unwrap();
    let config = ServerConfig {
        host: "127.0.0.1".to_string(),
        port: 19401,
        data_dir: dir.path().to_path_buf(),
        instance_suffix: Some("001-http".to_string()),
        api_key: Some(TEST_TOKEN.to_string()),
        max_concurrent_sessions,
        default_idle_ttl_secs: 300,
        default_permission_timeout_secs: 30,
        agents_file: None,
    };
    let auth = AuthConfig::load_or_init(
        &config.data_dir,
        config.port,
        config.instance_suffix.clone(),
        config.api_key.as_deref(),
    )
    .unwrap();
    let registry = AgentRegistry::builtin().unwrap();
    let store = Store::open_in_memory().unwrap();
    let manager = SessionManager::new(config.clone(), registry, store, driver).unwrap();
    let state = Arc::new(AppState::new(config, auth, manager));
    let app = build_router(Arc::clone(&state));
    TestHarness {
        _dir: dir,
        app,
        state,
        workspace_dir,
    }
}

async fn send_req(app: &Router, req: Request<Body>) -> (StatusCode, Value) {
    let resp = app.clone().oneshot(req).await.unwrap();
    let status = resp.status();
    let bytes = resp.into_body().collect().await.unwrap().to_bytes();
    let json = serde_json::from_slice(&bytes).unwrap_or_else(|e| {
        panic!(
            "invalid JSON body ({e}): {}",
            String::from_utf8_lossy(&bytes)
        )
    });
    (status, json)
}

fn json_request(
    method: &str,
    uri: &str,
    token: Option<&str>,
    body: Option<Value>,
) -> Request<Body> {
    let mut builder = Request::builder().method(method).uri(uri);
    if let Some(tok) = token {
        builder = builder.header("Authorization", format!("Bearer {tok}"));
    }
    if let Some(val) = body {
        builder = builder.header("Content-Type", "application/json");
        builder
            .body(Body::from(serde_json::to_vec(&val).unwrap()))
            .unwrap()
    } else {
        builder.body(Body::empty()).unwrap()
    }
}

async fn wait_for_session_state(app: &Router, session_id: &str, expected: &str) -> Value {
    for _ in 0..100 {
        let (status, detail) = send_req(
            app,
            json_request(
                "GET",
                &format!("/v1/sessions/{session_id}"),
                Some(TEST_TOKEN),
                None,
            ),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        if detail["record"]["state"] == expected {
            return detail;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    panic!("timed out waiting for session {session_id} to reach state {expected}");
}

#[tokio::test]
async fn health_is_public_and_v1_requires_valid_auth() {
    let driver = Arc::new(FakeAgentDriver::new(FakeMode::default()));
    let h = setup_harness(4, driver);

    // GET /health works without Authorization header.
    let (status, body) = send_req(&h.app, json_request("GET", "/health", None, None)).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["status"], "ok");
    assert_eq!(body["service"], "eucli-agent-scheduler");
    assert_eq!(body["instance_suffix"], "001-http");
    assert_eq!(body["active_sessions"], 0);

    // /v1/* without token -> 401
    let (status, body) = send_req(&h.app, json_request("GET", "/v1/agents", None, None)).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
    assert_eq!(body["error"]["code"], "unauthorized");

    // /v1/* with wrong token -> 401
    let (status, body) = send_req(
        &h.app,
        json_request("GET", "/v1/sessions", Some("wrong-token"), None),
    )
    .await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
    assert_eq!(body["error"]["code"], "unauthorized");

    // Unknown /v1/* without token -> 401
    let (status, body) = send_req(
        &h.app,
        json_request("GET", "/v1/does-not-exist", None, None),
    )
    .await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
    assert_eq!(body["error"]["code"], "unauthorized");

    // ?token= query parameter is accepted
    let (status, body) = send_req(
        &h.app,
        json_request("GET", &format!("/v1/agents?token={TEST_TOKEN}"), None, None),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let agents = body["agents"].as_array().unwrap();
    assert!(agents.iter().any(|a| a["id"] == "codex"));
    assert!(agents.iter().any(|a| a["id"] == "claude"));

    // Authorization: Bearer is accepted and unknown route with auth returns 404 JSON
    let (status, body) = send_req(
        &h.app,
        json_request("GET", "/v1/does-not-exist", Some(TEST_TOKEN), None),
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    assert_eq!(body["error"]["code"], "not_found");
}

#[tokio::test]
async fn session_lifecycle_errors_and_state_filtering() {
    let driver = Arc::new(FakeAgentDriver::new(FakeMode::Normal {
        chunks_per_turn: 2,
        chunk_delay_ms: 5,
    }));
    let h = setup_harness(1, driver);
    let cwd = h.workspace_dir.path().to_string_lossy().into_owned();

    // Unknown agent -> 400 unknown_agent
    let (status, body) = send_req(
        &h.app,
        json_request(
            "POST",
            "/v1/sessions",
            Some(TEST_TOKEN),
            Some(json!({ "agent": "nonexistent-agent", "cwd": cwd })),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(body["error"]["code"], "unknown_agent");

    // Nonexistent cwd -> 400 invalid_input
    let (status, body) = send_req(
        &h.app,
        json_request(
            "POST",
            "/v1/sessions",
            Some(TEST_TOKEN),
            Some(json!({ "agent": "codex", "cwd": h.workspace_dir.path().join("missing") })),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(body["error"]["code"], "invalid_input");

    // Invalid JSON -> 400 invalid_input
    let (status, body) = send_req(
        &h.app,
        Request::builder()
            .method("POST")
            .uri("/v1/sessions")
            .header("Authorization", format!("Bearer {TEST_TOKEN}"))
            .header("Content-Type", "application/json")
            .body(Body::from("{bad json"))
            .unwrap(),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(body["error"]["code"], "invalid_input");

    // Create valid session -> 201
    let (status, created) = send_req(
        &h.app,
        json_request(
            "POST",
            "/v1/sessions",
            Some(TEST_TOKEN),
            Some(json!({
                "agent": "codex",
                "cwd": h.workspace_dir.path(),
                "name": "http-smoke",
                "permission_policy": "manual"
            })),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED);
    let session_id = created["record"]["id"].as_str().unwrap().to_string();

    // /health reflects active_sessions = 1
    let (status, health) = send_req(&h.app, json_request("GET", "/health", None, None)).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(health["active_sessions"], 1);

    // Second session exceeds capacity (max=1) -> 429 capacity_reached
    let (status, body) = send_req(
        &h.app,
        json_request(
            "POST",
            "/v1/sessions",
            Some(TEST_TOKEN),
            Some(json!({ "agent": "codex", "cwd": h.workspace_dir.path() })),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::TOO_MANY_REQUESTS);
    assert_eq!(body["error"]["code"], "capacity_reached");

    // Wait until ready (idle)
    wait_for_session_state(&h.app, &session_id, "idle").await;

    // Invalid ?state filter -> 400 invalid_input
    let (status, body) = send_req(
        &h.app,
        json_request("GET", "/v1/sessions?state=bogus", Some(TEST_TOKEN), None),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(body["error"]["code"], "invalid_input");

    // Valid ?state=idle filter returns the session
    let (status, list_body) = send_req(
        &h.app,
        json_request("GET", "/v1/sessions?state=idle", Some(TEST_TOKEN), None),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(list_body["sessions"].as_array().unwrap().len(), 1);
    assert_eq!(list_body["sessions"][0]["record"]["id"], session_id);

    // Valid ?state=stopped filter returns empty
    let (status, list_body) = send_req(
        &h.app,
        json_request("GET", "/v1/sessions?state=stopped", Some(TEST_TOKEN), None),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert!(list_body["sessions"].as_array().unwrap().is_empty());

    // Unknown session -> 404 not_found
    let (status, body) = send_req(
        &h.app,
        json_request(
            "GET",
            "/v1/sessions/no-such-session",
            Some(TEST_TOKEN),
            None,
        ),
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    assert_eq!(body["error"]["code"], "not_found");

    // Send prompt -> 202 Accepted
    let (status, prompt_res) = send_req(
        &h.app,
        json_request(
            "POST",
            &format!("/v1/sessions/{session_id}/prompts"),
            Some(TEST_TOKEN),
            Some(json!({ "prompt": "say hello" })),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::ACCEPTED);
    assert_eq!(prompt_res["turn"], 1);
    assert_eq!(prompt_res["queued"], false);

    // Wait for turn to finish
    wait_for_session_state(&h.app, &session_id, "idle").await;

    // Query events with pagination & include_raw
    let (status, ev_page1) = send_req(
        &h.app,
        json_request(
            "GET",
            &format!("/v1/sessions/{session_id}/events?after_seq=0&limit=2&include_raw=false"),
            Some(TEST_TOKEN),
            None,
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let page1_items = ev_page1["events"].as_array().unwrap();
    assert_eq!(page1_items.len(), 2);
    assert!(page1_items[0].get("raw").is_none());

    let (status, ev_page2) = send_req(
        &h.app,
        json_request(
            "GET",
            &format!("/v1/sessions/{session_id}/events?after_seq=2&limit=50&include_raw=true"),
            Some(TEST_TOKEN),
            None,
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let page2_items = ev_page2["events"].as_array().unwrap();
    assert!(!page2_items.is_empty());
    assert!(page2_items.iter().all(|e| e["seq"].as_u64().unwrap() > 2));
    assert!(page2_items.iter().any(|e| e.get("raw").is_some()));

    // DELETE without purge stops the session but preserves history
    let (status, del_body) = send_req(
        &h.app,
        json_request(
            "DELETE",
            &format!("/v1/sessions/{session_id}?purge=false"),
            Some(TEST_TOKEN),
            None,
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(del_body, json!({ "stopped": true, "purged": false }));

    let (status, health_after) = send_req(&h.app, json_request("GET", "/health", None, None)).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(health_after["active_sessions"], 0);

    // Sending prompt to stopped session -> 409 conflict
    let (status, conflict_body) = send_req(
        &h.app,
        json_request(
            "POST",
            &format!("/v1/sessions/{session_id}/prompts"),
            Some(TEST_TOKEN),
            Some(json!({ "prompt": "too late" })),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::CONFLICT);
    assert_eq!(conflict_body["error"]["code"], "conflict");

    // History events are still queryable when purge=false
    let (status, retained_events) = send_req(
        &h.app,
        json_request(
            "GET",
            &format!("/v1/sessions/{session_id}/events?after_seq=0"),
            Some(TEST_TOKEN),
            None,
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert!(!retained_events["events"].as_array().unwrap().is_empty());

    // DELETE with purge=true removes session and events
    let (status, purge_body) = send_req(
        &h.app,
        json_request(
            "DELETE",
            &format!("/v1/sessions/{session_id}?purge=true"),
            Some(TEST_TOKEN),
            None,
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(purge_body, json!({ "stopped": true, "purged": true }));

    let (status, missing_body) = send_req(
        &h.app,
        json_request(
            "GET",
            &format!("/v1/sessions/{session_id}"),
            Some(TEST_TOKEN),
            None,
        ),
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    assert_eq!(missing_body["error"]["code"], "not_found");
}

#[tokio::test]
async fn permission_approval_and_cancel_endpoints() {
    let driver = Arc::new(FakeAgentDriver::new(FakeMode::RequirePermission {
        request_id: "perm-1".to_string(),
    }));
    let h = setup_harness(4, driver.clone());

    let (status, created) = send_req(
        &h.app,
        json_request(
            "POST",
            "/v1/sessions",
            Some(TEST_TOKEN),
            Some(json!({ "agent": "codex", "cwd": h.workspace_dir.path() })),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED);
    let session_id = created["record"]["id"].as_str().unwrap().to_string();
    wait_for_session_state(&h.app, &session_id, "idle").await;

    // Trigger turn that requests permission
    let (status, _) = send_req(
        &h.app,
        json_request(
            "POST",
            &format!("/v1/sessions/{session_id}/prompts"),
            Some(TEST_TOKEN),
            Some(json!({ "prompt": "run ls" })),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::ACCEPTED);

    let waiting = wait_for_session_state(&h.app, &session_id, "waiting_permission").await;
    assert_eq!(
        waiting["snapshot"]["pending_permissions"][0]["request_id"],
        "perm-1"
    );

    // Invalid decision -> 400 invalid_input
    let (status, bad_perm) = send_req(
        &h.app,
        json_request(
            "POST",
            &format!("/v1/sessions/{session_id}/permissions/perm-1"),
            Some(TEST_TOKEN),
            Some(json!({ "decision": "maybe" })),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(bad_perm["error"]["code"], "invalid_input");

    // Unknown req_id -> 404 not_found
    let (status, missing_perm) = send_req(
        &h.app,
        json_request(
            "POST",
            &format!("/v1/sessions/{session_id}/permissions/perm-999"),
            Some(TEST_TOKEN),
            Some(json!({ "decision": "allow" })),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    assert_eq!(missing_perm["error"]["code"], "not_found");

    // Answer permission using {"decision": "allow", "option_id": "allow_once"}
    let (status, answered) = send_req(
        &h.app,
        json_request(
            "POST",
            &format!("/v1/sessions/{session_id}/permissions/perm-1"),
            Some(TEST_TOKEN),
            Some(json!({ "decision": "allow", "option_id": "allow_once" })),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        answered,
        json!({ "answered": true, "request_id": "perm-1" })
    );

    wait_for_session_state(&h.app, &session_id, "idle").await;

    let recorded = driver.answered_permissions();
    assert_eq!(recorded.len(), 1);
    assert_eq!(recorded[0].1, "perm-1");
    assert_eq!(
        recorded[0].2,
        PermissionDecision {
            option_id: Some("allow_once".to_string()),
            allow: true,
        }
    );

    // Second turn to test `{"allow": false}` compatibility and `/cancel`
    let (status, _) = send_req(
        &h.app,
        json_request(
            "POST",
            &format!("/v1/sessions/{session_id}/prompts"),
            Some(TEST_TOKEN),
            Some(json!({ "prompt": "run ls again" })),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::ACCEPTED);
    wait_for_session_state(&h.app, &session_id, "waiting_permission").await;

    // Also test queue=false while waiting_permission -> 409 conflict
    let (status, busy_body) = send_req(
        &h.app,
        json_request(
            "POST",
            &format!("/v1/sessions/{session_id}/prompts"),
            Some(TEST_TOKEN),
            Some(json!({ "prompt": "concurrent", "queue": false })),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::CONFLICT);
    assert_eq!(busy_body["error"]["code"], "conflict");

    // Cancel pending turn
    let (status, cancel_body) = send_req(
        &h.app,
        json_request(
            "POST",
            &format!("/v1/sessions/{session_id}/cancel"),
            Some(TEST_TOKEN),
            None,
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(cancel_body, json!({ "cancelled": true }));

    wait_for_session_state(&h.app, &session_id, "idle").await;
    assert!(driver.cancelled_sessions().contains(&session_id));

    // Answer permission using `{"allow": false}` on a third turn
    let (status, _) = send_req(
        &h.app,
        json_request(
            "POST",
            &format!("/v1/sessions/{session_id}/prompts"),
            Some(TEST_TOKEN),
            Some(json!({ "prompt": "deny test" })),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::ACCEPTED);
    wait_for_session_state(&h.app, &session_id, "waiting_permission").await;

    let (status, deny_resp) = send_req(
        &h.app,
        json_request(
            "POST",
            &format!("/v1/sessions/{session_id}/permissions/perm-1"),
            Some(TEST_TOKEN),
            Some(json!({ "allow": false })),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(deny_resp["answered"], true);
    wait_for_session_state(&h.app, &session_id, "idle").await;
    assert!(!driver.answered_permissions()[1].2.allow);

    h.state.manager.shutdown().await;
}

#[derive(Debug)]
struct SseFrame {
    id: Option<String>,
    event: Option<String>,
    data: Value,
}

async fn read_http_sse_frames(
    addr: SocketAddr,
    path: &str,
    extra_headers: &[(&str, &str)],
    expected_frames: usize,
) -> (u16, String, Vec<SseFrame>) {
    let mut stream = TcpStream::connect(addr).await.unwrap();
    let mut req = format!("GET {path} HTTP/1.1\r\nHost: {addr}\r\nConnection: close\r\n");
    for (k, v) in extra_headers {
        req.push_str(&format!("{k}: {v}\r\n"));
    }
    req.push_str("\r\n");
    stream.write_all(req.as_bytes()).await.unwrap();

    let mut reader = BufReader::new(stream);
    let mut status_line = String::new();
    reader.read_line(&mut status_line).await.unwrap();
    let status_code: u16 = status_line
        .split_whitespace()
        .nth(1)
        .unwrap()
        .parse()
        .unwrap();

    let mut content_type = String::new();
    let mut is_chunked = false;
    loop {
        let mut line = String::new();
        let n = reader.read_line(&mut line).await.unwrap();
        if n == 0 || line == "\r\n" || line == "\n" {
            break;
        }
        if let Some((name, val)) = line.split_once(':') {
            let name_lower = name.trim().to_ascii_lowercase();
            let val_trimmed = val.trim();
            if name_lower == "content-type" {
                content_type = val_trimmed.to_string();
            } else if name_lower == "transfer-encoding"
                && val_trimmed.to_ascii_lowercase().contains("chunked")
            {
                is_chunked = true;
            }
        }
    }

    let mut body_buf = String::new();
    let mut frames = Vec::new();

    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    while frames.len() < expected_frames && tokio::time::Instant::now() < deadline {
        let chunk_str = if is_chunked {
            let mut size_line = String::new();
            let read_res =
                tokio::time::timeout(Duration::from_secs(2), reader.read_line(&mut size_line))
                    .await;
            let n = match read_res {
                Ok(Ok(n)) => n,
                _ => break,
            };
            if n == 0 {
                break;
            }
            let hex_len = size_line.trim().split(';').next().unwrap_or("");
            let len = match usize::from_str_radix(hex_len, 16) {
                Ok(l) => l,
                Err(_) => break,
            };
            if len == 0 {
                break;
            }
            let mut buf = vec![0u8; len];
            reader.read_exact(&mut buf).await.unwrap();
            let mut crlf = [0u8; 2];
            let _ = reader.read_exact(&mut crlf).await;
            String::from_utf8_lossy(&buf).into_owned()
        } else {
            let mut buf = vec![0u8; 4096];
            let read_res =
                tokio::time::timeout(Duration::from_secs(2), reader.read(&mut buf)).await;
            let n = match read_res {
                Ok(Ok(n)) => n,
                _ => break,
            };
            if n == 0 {
                break;
            }
            String::from_utf8_lossy(&buf[..n]).into_owned()
        };

        body_buf.push_str(&chunk_str.replace("\r\n", "\n"));
        while let Some(pos) = body_buf.find("\n\n") {
            let raw_frame = body_buf[..pos].to_string();
            body_buf.drain(..pos + 2);
            if let Some(frame) = parse_sse_frame(&raw_frame) {
                frames.push(frame);
            }
        }
    }

    (status_code, content_type, frames)
}

fn parse_sse_frame(raw: &str) -> Option<SseFrame> {
    let mut id = None;
    let mut event = None;
    let mut data_lines = Vec::new();
    for line in raw.lines() {
        if line.starts_with(':') || line.is_empty() {
            continue;
        }
        if let Some(v) = line.strip_prefix("id:") {
            id = Some(v.trim().to_string());
        } else if let Some(v) = line.strip_prefix("event:") {
            event = Some(v.trim().to_string());
        } else if let Some(v) = line.strip_prefix("data:") {
            data_lines.push(v.trim_start().to_string());
        }
    }
    if data_lines.is_empty() {
        return None;
    }
    let data: Value = serde_json::from_str(&data_lines.join("\n")).ok()?;
    Some(SseFrame { id, event, data })
}

#[tokio::test]
async fn sse_stream_delivers_events_and_resumes_from_after_seq_and_last_event_id() {
    let driver = Arc::new(FakeAgentDriver::new(FakeMode::Normal {
        chunks_per_turn: 2,
        chunk_delay_ms: 10,
    }));
    let h = setup_harness(4, driver);

    // Invalid after_seq or Last-Event-ID -> 400 invalid_input
    let (status, bad_query) = send_req(
        &h.app,
        json_request(
            "GET",
            "/v1/sessions/any/stream?after_seq=-1",
            Some(TEST_TOKEN),
            None,
        ),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(bad_query["error"]["code"], "invalid_input");

    let (status, bad_header) = send_req(
        &h.app,
        Request::builder()
            .method("GET")
            .uri("/v1/sessions/any/stream")
            .header("Authorization", format!("Bearer {TEST_TOKEN}"))
            .header("Last-Event-ID", "not-a-number")
            .body(Body::empty())
            .unwrap(),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(bad_header["error"]["code"], "invalid_input");

    // Bind real TcpListener on port 0
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let app_for_server = h.app.clone();
    let server_task = tokio::spawn(async move {
        let _ = axum::serve(listener, app_for_server).await;
    });

    // Create a session and run one turn
    let (status, created) = send_req(
        &h.app,
        json_request(
            "POST",
            "/v1/sessions",
            Some(TEST_TOKEN),
            Some(json!({ "agent": "codex", "cwd": h.workspace_dir.path() })),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED);
    let session_id = created["record"]["id"].as_str().unwrap().to_string();
    wait_for_session_state(&h.app, &session_id, "idle").await;

    // Stream live events starting with ?after_seq=0 using ?token= query auth
    let stream_path = format!("/v1/sessions/{session_id}/stream?after_seq=0&token={TEST_TOKEN}");
    let sse_handle =
        tokio::spawn(async move { read_http_sse_frames(addr, &stream_path, &[], 5).await });

    // Send a prompt while SSE stream is open:
    // Expected events: seq 1 (session.started), 2 (turn.started), 3 (message.delta), 4 (message.delta), 5 (turn.finished)
    tokio::time::sleep(Duration::from_millis(30)).await;
    let (status, _) = send_req(
        &h.app,
        json_request(
            "POST",
            &format!("/v1/sessions/{session_id}/prompts"),
            Some(TEST_TOKEN),
            Some(json!({ "prompt": "stream me" })),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::ACCEPTED);

    let (status_code, content_type, frames) = sse_handle.await.unwrap();
    assert_eq!(status_code, 200);
    assert!(
        content_type.starts_with("text/event-stream"),
        "unexpected content-type: {content_type}"
    );
    assert_eq!(frames.len(), 5);
    assert_eq!(frames[0].id.as_deref(), Some("1"));
    assert_eq!(frames[0].event.as_deref(), Some("session.started"));
    assert_eq!(frames[0].data["type"], "session.started");
    assert_eq!(frames[1].id.as_deref(), Some("2"));
    assert_eq!(frames[1].event.as_deref(), Some("turn.started"));
    assert_eq!(frames[4].id.as_deref(), Some("5"));
    assert_eq!(frames[4].event.as_deref(), Some("turn.finished"));

    // Verify resume via ?after_seq=3 (expects seq 4 and 5)
    let resume_query_path = format!("/v1/sessions/{session_id}/stream?after_seq=3");
    let bearer_header = format!("Bearer {TEST_TOKEN}");
    let (status_code, _, resumed_query) = read_http_sse_frames(
        addr,
        &resume_query_path,
        &[("Authorization", &bearer_header)],
        2,
    )
    .await;
    assert_eq!(status_code, 200);
    assert_eq!(resumed_query.len(), 2);
    assert_eq!(resumed_query[0].id.as_deref(), Some("4"));
    assert_eq!(resumed_query[1].id.as_deref(), Some("5"));

    // Verify resume via Last-Event-ID: 3 (expects seq 4 and 5)
    let resume_header_path = format!("/v1/sessions/{session_id}/stream");
    let (status_code, _, resumed_header) = read_http_sse_frames(
        addr,
        &resume_header_path,
        &[("Authorization", &bearer_header), ("Last-Event-ID", "3")],
        2,
    )
    .await;
    assert_eq!(status_code, 200);
    assert_eq!(resumed_header.len(), 2);
    assert_eq!(resumed_header[0].id.as_deref(), Some("4"));
    assert_eq!(resumed_header[1].id.as_deref(), Some("5"));

    h.state.manager.shutdown().await;
    server_task.abort();
}
