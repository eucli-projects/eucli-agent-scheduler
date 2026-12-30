use std::sync::{Arc, Mutex};

use axum::body::Bytes;
use axum::extract::State;
use axum::http::{HeaderMap, Method as HttpMethod, StatusCode, Uri};
use axum::response::{IntoResponse, Response};
use axum::{Json, Router};
use futures_util::StreamExt;
use serde_json::json;
use tokio::net::TcpListener;
use tokio::task::JoinHandle;

use super::*;
use crate::event::SteerOutcome;
use crate::plugin::lifecycle::InstallStage;

const TOKEN: &str = "cli-http-unit-token";

#[derive(Default)]
struct Recorded {
    last_body: Option<Value>,
    last_zip_len: Option<usize>,
    last_ct: Option<String>,
    last_event_id: Option<String>,
}

struct MockServer {
    base_url: String,
    state: Arc<Mutex<Recorded>>,
    task: JoinHandle<()>,
}
impl Drop for MockServer {
    fn drop(&mut self) {
        self.task.abort();
    }
}

fn plugin_json(id: &str, enabled: bool) -> Value {
    json!({
        "id": id, "name": id, "description": "mock", "version": "0.1.0",
        "enabled": enabled, "running": false, "health": { "status": "ready" },
        "capabilities": {}, "options": [], "user_config": {}
    })
}

fn install_json(id: &str, stage: &str) -> Value {
    json!({
        "pluginId": id, "operationId": "op-1", "action": "install", "stage": stage,
        "cancellable": false, "startedAt": "2026-12-27T00:00:00Z", "updatedAt": "2026-12-27T00:00:01Z"
    })
}

fn session_json(id: &str, plugin_id: &str) -> Value {
    json!({
        "record": {
            "id": id, "plugin_id": plugin_id, "cwd": "/tmp", "state": "idle", "options": {},
            "permission_policy": "manual", "idle_ttl_secs": 300, "last_seq": 2, "resume_count": 0,
            "created_at": "2026-12-27T00:00:00Z", "updated_at": "2026-12-27T00:00:00Z", "last_activity_at": "2026-12-27T00:00:00Z"
        },
        "snapshot": {
            "state": "idle", "last_seq": 2, "assistant_chars": 0, "assistant_text_preview": "",
            "active_tools": [], "plan": [], "pending_permissions": [], "usage": {}
        },
        "queued_prompts": 0
    })
}

async fn mock_dispatch(
    State(st): State<Arc<Mutex<Recorded>>>,
    method: HttpMethod,
    uri: Uri,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    let path = uri.path();
    if path == "/health" {
        return Json(json!({ "status": "ok", "service": "eucli-agent-scheduler", "version": "0.2.0", "active_sessions": 0 })).into_response();
    }
    let authed = headers
        .get(axum::http::header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
        .is_some_and(|v| v == format!("Bearer {TOKEN}"));
    if !authed {
        return (
            StatusCode::UNAUTHORIZED,
            Json(json!({ "error": { "code": "unauthorized", "message": "bad token" } })),
        )
            .into_response();
    }
    let query = uri.query().unwrap_or("");
    let parsed: Option<Value> = serde_json::from_slice(&body).ok();
    if let Some(val) = &parsed {
        st.lock().unwrap().last_body = Some(val.clone());
    }
    match (method.as_str(), path) {
        ("GET", "/v1/plugins") => {
            Json(json!({ "plugins": [plugin_json("p1", true)] })).into_response()
        }
        ("POST", "/v1/plugins/import") => {
            let mut g = st.lock().unwrap();
            g.last_zip_len = Some(body.len());
            g.last_ct = headers
                .get(axum::http::header::CONTENT_TYPE)
                .and_then(|v| v.to_str().ok())
                .map(String::from);
            Json(json!({ "result": { "version": "0.1.0" }, "plugin": plugin_json("p1", true) }))
                .into_response()
        }
        ("GET", "/v1/plugins/p1") => {
            Json(json!({ "plugin": plugin_json("p1", true), "options": [] })).into_response()
        }
        ("PUT", "/v1/plugins/p1/enable") => {
            Json(json!({ "plugin": plugin_json("p1", true) })).into_response()
        }
        ("PUT", "/v1/plugins/p1/disable") => {
            Json(json!({ "plugin": plugin_json("p1", false) })).into_response()
        }
        ("PUT", "/v1/plugins/p1/config") => {
            Json(json!({ "plugin": plugin_json("p1", true) })).into_response()
        }
        ("POST", "/v1/plugins/p1/install") | ("POST", "/v1/plugins/p1/update") => {
            Json(json!({ "result": { "version": "0.2.0" }, "plugin": plugin_json("p1", true) }))
                .into_response()
        }
        ("POST", "/v1/plugins/p1/cancel") => {
            Json(json!({ "install_state": install_json("p1", "cancelled") })).into_response()
        }
        ("GET", "/v1/plugins/p1/install-state") => {
            Json(json!({ "install_state": install_json("p1", "idle") })).into_response()
        }
        ("DELETE", "/v1/plugins/p1") => Json(
            json!({ "removed": true, "plugin_id": "p1", "purged_data": query.contains("purge_data=true") }),
        )
        .into_response(),
        ("GET", "/v1/store/plugins") => Json(
            json!({ "catalog": { "schemaVersion": 1, "updatedAt": "2026-12-27T00:00:00Z", "plugins": [] }, "plugins": [] }),
        )
        .into_response(),
        ("POST", "/v1/sessions") => Json(session_json("s1", "p1")).into_response(),
        ("GET", "/v1/sessions") => {
            Json(json!({ "sessions": [session_json("s1", "p1")] })).into_response()
        }
        ("GET", "/v1/sessions/missing") => (
            StatusCode::NOT_FOUND,
            Json(json!({ "error": { "code": "not_found", "message": "gone" } })),
        )
            .into_response(),
        ("GET", "/v1/sessions/s1")
        | ("PATCH", "/v1/sessions/s1")
        | ("POST", "/v1/sessions/s1/resume") => Json(session_json("s1", "p1")).into_response(),
        ("DELETE", "/v1/sessions/s1") => {
            Json(json!({ "stopped": true, "purged": query.contains("purge=true") })).into_response()
        }
        ("POST", "/v1/sessions/s1/prompts") => {
            Json(json!({ "turn": 1, "queued": false, "position": 0 })).into_response()
        }
        ("POST", "/v1/sessions/s1/steer") => {
            Json(json!({ "turn": 1, "outcome": "injected" })).into_response()
        }
        ("POST", "/v1/sessions/s1/cancel") => Json(json!({ "cancelled": true })).into_response(),
        ("POST", "/v1/sessions/s1/permissions/perm-1") => {
            Json(json!({ "answered": true, "request_id": "perm-1" })).into_response()
        }
        ("POST", "/v1/sessions/s1/elicitations/elic-1") => {
            Json(json!({ "answered": true, "request_id": "elic-1", "status": "submitted" }))
                .into_response()
        }
        ("GET", "/v1/sessions/s1/events") => Json(json!({ "events": [] })).into_response(),
        ("GET", "/v1/sessions/s1/stream") => {
            st.lock().unwrap().last_event_id = headers
                .get("last-event-id")
                .and_then(|v| v.to_str().ok())
                .map(String::from);
            (
                [(axum::http::header::CONTENT_TYPE, "text/event-stream")],
                "id: 5\ndata: {\"v\":1,\"seq\":5,\"ts\":\"2026-12-27T00:00:00Z\",\"session_id\":\"s1\",\"type\":\"message.delta\",\"text\":\"hi\"}\n\n",
            )
                .into_response()
        }
        _ => (
            StatusCode::NOT_FOUND,
            Json(json!({ "error": { "code": "not_found", "message": path } })),
        )
            .into_response(),
    }
}

async fn spawn_mock() -> MockServer {
    let state = Arc::new(Mutex::new(Recorded::default()));
    let app = Router::new()
        .fallback(mock_dispatch)
        .with_state(Arc::clone(&state));
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let task = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    MockServer {
        base_url: format!("http://{addr}"),
        state,
        task,
    }
}

#[tokio::test]
async fn roundtrips_all_plugin_store_session_and_sse_endpoints() {
    let srv = spawn_mock().await;
    let anon = SchedulerClient::new(format!("{}/", srv.base_url), None).unwrap();
    assert_eq!(anon.health().await.unwrap().status, "ok");
    assert!(matches!(
        anon.list_plugins().await,
        Err(CliError::Config(_))
    ));

    let bad = SchedulerClient::new(srv.base_url.clone(), Some("wrong".into())).unwrap();
    assert!(matches!(
        bad.list_plugins().await,
        Err(CliError::Server { status: 401, .. })
    ));

    let c = SchedulerClient::new(srv.base_url.clone(), Some(TOKEN.into())).unwrap();
    assert_eq!(c.list_plugins().await.unwrap().plugins.len(), 1);
    let detail = c.get_plugin("p1", true, Some("/tmp")).await.unwrap();
    assert_eq!(detail.plugin.id, "p1");
    assert!(!c.disable_plugin("p1").await.unwrap().plugin.enabled);
    assert!(c.enable_plugin("p1").await.unwrap().plugin.enabled);
    let cfg = BTreeMap::from([("k".into(), json!(1))]);
    c.update_plugin_config("p1", &cfg).await.unwrap();
    assert_eq!(
        srv.state.lock().unwrap().last_body,
        Some(json!({"config":{"k":1}}))
    );

    c.import_plugin_zip(vec![1, 2, 3]).await.unwrap();
    {
        let g = srv.state.lock().unwrap();
        assert_eq!(
            (g.last_zip_len, g.last_ct.as_deref()),
            (Some(3), Some("application/zip"))
        );
    }
    c.install_plugin("p1", Some("0.2.0")).await.unwrap();
    c.update_plugin("p1", None).await.unwrap();
    let cancelled = c.cancel_plugin_operation("p1").await.unwrap();
    assert_eq!(cancelled.install_state.stage, InstallStage::Cancelled);
    let state = c.get_plugin_install_state("p1").await.unwrap();
    assert_eq!(state.install_state.stage, InstallStage::Idle);
    assert!(c.remove_plugin("p1", true).await.unwrap().purged_data);
    assert_eq!(
        c.list_store_plugins().await.unwrap().catalog.schema_version,
        1
    );

    let req = CreateSessionRequest {
        plugin_id: "p1".into(),
        cwd: PathBuf::from("/tmp"),
        ..CreateSessionRequest::default()
    };
    assert_eq!(c.create_session(&req).await.unwrap().record.plugin_id, "p1");
    assert_eq!(c.list_sessions(None).await.unwrap().sessions.len(), 1);
    assert!(matches!(
        c.get_session("missing").await,
        Err(CliError::Server { status: 404, .. })
    ));
    c.resume_session("s1", &ResumeSessionRequest::default())
        .await
        .unwrap();
    let update = UpdateSessionRequest {
        options: BTreeMap::from([("model".into(), json!("mock-fast"))]),
        permission_policy: Some(PermissionPolicy::AutoApprove),
    };
    assert_eq!(
        c.update_session("s1", &update).await.unwrap().record.id,
        "s1"
    );
    assert_eq!(
        srv.state.lock().unwrap().last_body,
        Some(json!({"options":{"model":"mock-fast"},"permission_policy":"auto_approve"}))
    );
    let prompt = SendPromptRequest {
        text: Some("hi".into()),
        blocks: None,
        queue: true,
    };
    assert_eq!(c.send_prompt("s1", &prompt).await.unwrap().turn, 1);
    let steer = SteerRequest {
        text: Some("pivot".into()),
        blocks: None,
    };
    assert_eq!(
        c.steer_session("s1", &steer).await.unwrap().outcome,
        SteerOutcome::Injected
    );
    assert!(c.cancel_session("s1").await.unwrap().cancelled);
    let perm = PermissionDecision {
        option_id: None,
        allow: true,
        reason: None,
    };
    assert!(
        c.answer_permission("s1", "perm-1", &perm)
            .await
            .unwrap()
            .answered
    );
    let sub = ElicitationSubmission {
        status: ElicitationStatus::Submitted,
        answers: BTreeMap::new(),
    };
    assert_eq!(
        c.answer_elicitation("s1", "elic-1", &sub)
            .await
            .unwrap()
            .status,
        ElicitationStatus::Submitted
    );
    assert!(
        c.list_events("s1", 0, 10, false)
            .await
            .unwrap()
            .events
            .is_empty()
    );

    let resp = c.open_event_stream("s1", 4).await.unwrap();
    let body: Vec<u8> = resp
        .bytes_stream()
        .collect::<Vec<_>>()
        .await
        .into_iter()
        .flat_map(|c| c.unwrap().to_vec())
        .collect();
    assert!(String::from_utf8_lossy(&body).contains("message.delta"));
    assert_eq!(
        srv.state.lock().unwrap().last_event_id.as_deref(),
        Some("4")
    );
    assert!(c.delete_session("s1", true).await.unwrap().purged);
}

#[test]
fn validates_urls_and_path_segments() {
    for bad in ["", "   ", "ftp://example.com", "http://example.com?x=1"] {
        assert!(matches!(
            SchedulerClient::new(bad, None),
            Err(CliError::Config(_))
        ));
    }
    assert_eq!(encode_segment("a/b c%d"), "a%2Fb%20c%25d");
    assert!(validate_identifier("", "plugin id").is_err());
    assert!(validate_identifier("..", "plugin id").is_err());
}
