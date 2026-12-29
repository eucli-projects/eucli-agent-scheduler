//! Multi-key RBAC and declarative JSON workflow HTTP/SSE methods for
//! [`SchedulerClient`].
//!
//! Separated from [`super::http`] to keep each transport domain cohesive and
//! well below the single-file size limit.

use reqwest::Method;
use serde::{Deserialize, Serialize};

use crate::auth::{ApiKeyRecord, ApiScope};
use crate::workflow::{
    PatchWorkflowRequest, WorkflowDefinition, WorkflowInput, WorkflowRunDetail, WorkflowRunRecord,
    WorkflowValidationReport,
};

use super::CliError;
use super::http::{REST_TIMEOUT, SchedulerClient, validate_identifier};

// ---------------------------------------------------------------------------
// Wire request & response contracts
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct CreateApiKeyRequest {
    pub name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub scopes: Option<Vec<ApiScope>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub allowed_plugins: Option<Vec<String>>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CreateApiKeyResponse {
    pub key: String,
    pub record: ApiKeyRecord,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ApiKeyListResponse {
    pub keys: Vec<ApiKeyRecord>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ApiKeyDetailResponse {
    pub record: ApiKeyRecord,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RevokeApiKeyResponse {
    pub revoked: bool,
    pub record: ApiKeyRecord,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct WorkflowResponse {
    pub workflow: WorkflowDefinition,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct WorkflowsListResponse {
    pub workflows: Vec<WorkflowDefinition>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DeleteWorkflowResponse {
    pub deleted: bool,
    pub workflow_id: String,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct WorkflowRunsListResponse {
    pub runs: Vec<WorkflowRunRecord>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct CancelWorkflowRunResponse {
    pub cancelled: bool,
    pub run: WorkflowRunRecord,
}

// ---------------------------------------------------------------------------
// SchedulerClient methods: API keys & workflows
// ---------------------------------------------------------------------------

impl SchedulerClient {
    // -- Multi-key management -----------------------------------------------

    pub async fn create_api_key(
        &self,
        req: &CreateApiKeyRequest,
    ) -> Result<CreateApiKeyResponse, CliError> {
        self.req_json(Method::POST, self.v1(&["keys"]), req, REST_TIMEOUT)
            .await
    }

    pub async fn list_api_keys(&self) -> Result<ApiKeyListResponse, CliError> {
        self.req_empty(Method::GET, self.v1(&["keys"]), REST_TIMEOUT)
            .await
    }

    pub async fn get_api_key(&self, id: &str) -> Result<ApiKeyDetailResponse, CliError> {
        self.req_empty(Method::GET, self.key_url(id)?, REST_TIMEOUT)
            .await
    }

    pub async fn revoke_api_key(&self, id: &str) -> Result<RevokeApiKeyResponse, CliError> {
        self.req_empty(Method::DELETE, self.key_url(id)?, REST_TIMEOUT)
            .await
    }

    // -- Declarative JSON workflows -----------------------------------------

    pub async fn create_workflow(
        &self,
        input: &WorkflowInput,
    ) -> Result<WorkflowResponse, CliError> {
        self.req_json(Method::POST, self.v1(&["workflows"]), input, REST_TIMEOUT)
            .await
    }

    pub async fn list_workflows(&self) -> Result<WorkflowsListResponse, CliError> {
        self.req_empty(Method::GET, self.v1(&["workflows"]), REST_TIMEOUT)
            .await
    }

    pub async fn get_workflow(&self, id: &str) -> Result<WorkflowResponse, CliError> {
        self.req_empty(Method::GET, self.workflow_url(id, "")?, REST_TIMEOUT)
            .await
    }

    pub async fn replace_workflow(
        &self,
        id: &str,
        input: &WorkflowInput,
    ) -> Result<WorkflowResponse, CliError> {
        let url = self.workflow_url(id, "")?;
        self.req_json(Method::PUT, url, input, REST_TIMEOUT).await
    }

    pub async fn patch_workflow(
        &self,
        id: &str,
        patch: &PatchWorkflowRequest,
    ) -> Result<WorkflowResponse, CliError> {
        let url = self.workflow_url(id, "")?;
        self.req_json(Method::PATCH, url, patch, REST_TIMEOUT).await
    }

    pub async fn delete_workflow(&self, id: &str) -> Result<DeleteWorkflowResponse, CliError> {
        self.req_empty(Method::DELETE, self.workflow_url(id, "")?, REST_TIMEOUT)
            .await
    }

    pub async fn validate_workflow(&self, id: &str) -> Result<WorkflowValidationReport, CliError> {
        self.req_empty(
            Method::POST,
            self.workflow_url(id, "/validate")?,
            REST_TIMEOUT,
        )
        .await
    }

    pub async fn start_workflow_run(&self, id: &str) -> Result<WorkflowRunDetail, CliError> {
        self.req_empty(Method::POST, self.workflow_url(id, "/runs")?, REST_TIMEOUT)
            .await
    }

    pub async fn list_workflow_runs(&self, id: &str) -> Result<WorkflowRunsListResponse, CliError> {
        self.req_empty(Method::GET, self.workflow_url(id, "/runs")?, REST_TIMEOUT)
            .await
    }

    pub async fn get_workflow_run(&self, run_id: &str) -> Result<WorkflowRunDetail, CliError> {
        self.req_empty(
            Method::GET,
            self.workflow_run_url(run_id, "")?,
            REST_TIMEOUT,
        )
        .await
    }

    pub async fn cancel_workflow_run(
        &self,
        run_id: &str,
    ) -> Result<CancelWorkflowRunResponse, CliError> {
        self.req_empty(
            Method::POST,
            self.workflow_run_url(run_id, "/cancel")?,
            REST_TIMEOUT,
        )
        .await
    }

    /// `GET /v1/workflow-runs/{run_id}/stream?after_seq=` (SSE — no total timeout).
    pub async fn open_workflow_run_stream(
        &self,
        run_id: &str,
        after_seq: u64,
    ) -> Result<reqwest::Response, CliError> {
        self.open_sse_stream(self.workflow_run_url(run_id, "/stream")?, after_seq)
            .await
    }

    fn key_url(&self, id: &str) -> Result<String, CliError> {
        let id = validate_identifier(id, "API key id")?;
        Ok(self.v1(&["keys", id]))
    }

    fn workflow_url(&self, id: &str, suffix: &str) -> Result<String, CliError> {
        let id = validate_identifier(id, "workflow id")?;
        Ok(format!("{}{suffix}", self.v1(&["workflows", id])))
    }

    fn workflow_run_url(&self, run_id: &str, suffix: &str) -> Result<String, CliError> {
        let run_id = validate_identifier(run_id, "workflow run id")?;
        Ok(format!("{}{suffix}", self.v1(&["workflow-runs", run_id])))
    }
}

#[cfg(test)]
mod tests {
    use std::sync::{Arc, Mutex};

    use axum::body::Bytes;
    use axum::extract::State;
    use axum::http::{HeaderMap, Method as HttpMethod, StatusCode, Uri};
    use axum::response::{IntoResponse, Response};
    use axum::{Json, Router};
    use futures_util::StreamExt;
    use serde_json::{Value, json};
    use tokio::net::TcpListener;
    use tokio::task::JoinHandle;

    use super::*;
    use crate::workflow::WorkflowRunStatus;

    const TOKEN: &str = "cli-wf-http-token";

    #[derive(Default)]
    struct Recorded {
        last_body: Option<Value>,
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

    fn key_record_json(id: &str, revoked: bool) -> Value {
        json!({
            "id": id,
            "key_prefix": "eas_00000000",
            "name": "worker",
            "scopes": ["own_sessions"],
            "allowed_plugins": ["mock-p"],
            "created_at": "2026-12-29T00:00:00Z",
            "revoked_at": revoked.then_some("2026-12-29T01:00:00Z")
        })
    }

    fn workflow_json(id: &str, name: &str) -> Value {
        json!({
            "id": id,
            "name": name,
            "description": "demo",
            "literal_placeholder_allowlist": [],
            "nodes": [],
            "created_at": "2026-12-29T00:00:00Z",
            "updated_at": "2026-12-29T00:00:00Z"
        })
    }

    fn run_record_json(run_id: &str, wf_id: &str, status: &str) -> Value {
        json!({
            "id": run_id,
            "workflow_id": wf_id,
            "status": status,
            "placeholders": {},
            "last_seq": 1,
            "created_at": "2026-12-29T00:00:00Z",
            "updated_at": "2026-12-29T00:00:00Z"
        })
    }

    async fn mock_dispatch(
        State(st): State<Arc<Mutex<Recorded>>>,
        method: HttpMethod,
        uri: Uri,
        headers: HeaderMap,
        body: Bytes,
    ) -> Response {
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
        if let Ok(val) = serde_json::from_slice::<Value>(&body) {
            st.lock().unwrap().last_body = Some(val);
        }
        match (method.as_str(), uri.path()) {
            ("POST", "/v1/keys") => (
                StatusCode::CREATED,
                Json(json!({ "key": "eas_secret", "record": key_record_json("k1", false) })),
            )
                .into_response(),
            ("GET", "/v1/keys") => {
                Json(json!({ "keys": [key_record_json("k1", false)] })).into_response()
            }
            ("GET", "/v1/keys/k1") => {
                Json(json!({ "record": key_record_json("k1", false) })).into_response()
            }
            ("DELETE", "/v1/keys/k1") => {
                Json(json!({ "revoked": true, "record": key_record_json("k1", true) }))
                    .into_response()
            }
            ("POST", "/v1/workflows") => (
                StatusCode::CREATED,
                Json(json!({ "workflow": workflow_json("wf-1", "demo") })),
            )
                .into_response(),
            ("GET", "/v1/workflows") => {
                Json(json!({ "workflows": [workflow_json("wf-1", "demo")] })).into_response()
            }
            ("GET", "/v1/workflows/wf-1") => {
                Json(json!({ "workflow": workflow_json("wf-1", "demo") })).into_response()
            }
            ("PUT", "/v1/workflows/wf-1") => {
                Json(json!({ "workflow": workflow_json("wf-1", "replaced") })).into_response()
            }
            ("PATCH", "/v1/workflows/wf-1") => {
                Json(json!({ "workflow": workflow_json("wf-1", "patched") })).into_response()
            }
            ("DELETE", "/v1/workflows/wf-1") => {
                Json(json!({ "deleted": true, "workflow_id": "wf-1" })).into_response()
            }
            ("POST", "/v1/workflows/wf-1/validate") => {
                Json(json!({ "valid": true, "errors": [] })).into_response()
            }
            ("POST", "/v1/workflows/wf-1/runs") => (
                StatusCode::CREATED,
                Json(json!({ "run": run_record_json("run-1", "wf-1", "running"), "nodes": [] })),
            )
                .into_response(),
            ("POST", "/v1/workflows/wf-bad/runs") => (
                StatusCode::BAD_REQUEST,
                Json(json!({
                    "error": {
                        "code": "workflow_validation_failed",
                        "message": "workflow validation failed with 1 error(s)",
                        "errors": [{ "code": "unregistered_placeholder", "node_id": "n1", "field": "prompt", "message": "bad" }]
                    }
                })),
            )
                .into_response(),
            ("GET", "/v1/workflows/wf-1/runs") => {
                Json(json!({ "runs": [run_record_json("run-1", "wf-1", "completed")] }))
                    .into_response()
            }
            ("GET", "/v1/workflow-runs/run-1") => Json(json!({
                "run": run_record_json("run-1", "wf-1", "completed"),
                "nodes": []
            }))
            .into_response(),
            ("POST", "/v1/workflow-runs/run-1/cancel") => Json(json!({
                "cancelled": true,
                "run": run_record_json("run-1", "wf-1", "cancelled")
            }))
            .into_response(),
            ("GET", "/v1/workflow-runs/run-1/stream") => {
                st.lock().unwrap().last_event_id = headers
                    .get("last-event-id")
                    .and_then(|v| v.to_str().ok())
                    .map(String::from);
                (
                    [(axum::http::header::CONTENT_TYPE, "text/event-stream")],
                    "id: 2\nevent: workflow.run.completed\ndata: {\"v\":1,\"seq\":2,\"ts\":\"2026-12-29T00:00:01Z\",\"run_id\":\"run-1\",\"workflow_id\":\"wf-1\",\"type\":\"workflow.run.completed\"}\n\n",
                )
                    .into_response()
            }
            _ => (
                StatusCode::NOT_FOUND,
                Json(json!({ "error": { "code": "not_found", "message": uri.path() } })),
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
    async fn roundtrips_all_key_and_workflow_endpoints_including_validation_errors() {
        let srv = spawn_mock().await;
        let c = SchedulerClient::new(srv.base_url.clone(), Some(TOKEN.into())).unwrap();

        let created_key = c
            .create_api_key(&CreateApiKeyRequest {
                name: "worker".into(),
                scopes: Some(vec![ApiScope::OwnSessions]),
                allowed_plugins: Some(vec!["mock-p".into()]),
            })
            .await
            .unwrap();
        assert_eq!(created_key.key, "eas_secret");
        assert_eq!(c.list_api_keys().await.unwrap().keys.len(), 1);
        assert_eq!(c.get_api_key("k1").await.unwrap().record.id, "k1");
        assert!(c.revoke_api_key("k1").await.unwrap().revoked);

        let input = WorkflowInput {
            name: "demo".into(),
            description: "desc".into(),
            literal_placeholder_allowlist: Vec::new(),
            nodes: Vec::new(),
        };
        assert_eq!(c.create_workflow(&input).await.unwrap().workflow.id, "wf-1");
        assert_eq!(c.list_workflows().await.unwrap().workflows.len(), 1);
        assert_eq!(c.get_workflow("wf-1").await.unwrap().workflow.name, "demo");
        assert_eq!(
            c.replace_workflow("wf-1", &input)
                .await
                .unwrap()
                .workflow
                .name,
            "replaced"
        );
        let patch = PatchWorkflowRequest {
            name: Some("patched".into()),
            ..PatchWorkflowRequest::default()
        };
        assert_eq!(
            c.patch_workflow("wf-1", &patch)
                .await
                .unwrap()
                .workflow
                .name,
            "patched"
        );
        assert!(c.validate_workflow("wf-1").await.unwrap().valid);

        let run = c.start_workflow_run("wf-1").await.unwrap();
        assert_eq!(run.run.id, "run-1");
        assert_eq!(c.list_workflow_runs("wf-1").await.unwrap().runs.len(), 1);
        assert_eq!(
            c.get_workflow_run("run-1").await.unwrap().run.status,
            WorkflowRunStatus::Completed
        );
        assert!(c.cancel_workflow_run("run-1").await.unwrap().cancelled);

        let err = c.start_workflow_run("wf-bad").await.unwrap_err();
        assert!(matches!(
            err,
            CliError::Server { status: 400, ref code, ref errors, .. }
                if code == "workflow_validation_failed" && errors.len() == 1
        ));

        let resp = c.open_workflow_run_stream("run-1", 1).await.unwrap();
        let bytes: Vec<u8> = resp
            .bytes_stream()
            .collect::<Vec<_>>()
            .await
            .into_iter()
            .flat_map(|chunk| chunk.unwrap().to_vec())
            .collect();
        assert!(String::from_utf8_lossy(&bytes).contains("workflow.run.completed"));
        assert_eq!(
            srv.state.lock().unwrap().last_event_id.as_deref(),
            Some("1")
        );
        assert!(c.delete_workflow("wf-1").await.unwrap().deleted);
    }
}
