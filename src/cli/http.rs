//! Typed HTTP/SSE client for the `eucli-agent-scheduler` REST API.
//!
//! [`SchedulerClient`] defines clean CLI wire request/response types so
//! `eucli-as` stays decoupled from server internals, injects
//! `Authorization: Bearer <token>` on `/v1/*` calls, and maps the scheduler's
//! `{"error":{"code","message"}}` envelope onto [`CliError::Server`].

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::time::Duration;

use reqwest::Method;
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use serde_json::Value;

use super::CliError;
use crate::driver::PermissionDecision;
use crate::event::{
    ElicitationStatus, ElicitationSubmission, Event, OptionDescriptor, PermissionPolicy,
    PromptInputBlock, SessionState,
};
use crate::plugin::host::PluginSummary;
use crate::plugin::lifecycle::InstallStateSnapshot;
use crate::plugin::store_index::StoreCatalog;
use crate::session::{PromptEnqueueResult, SessionDetail, SteerResult};

const CONNECT_TIMEOUT: Duration = Duration::from_secs(10);
pub(super) const REST_TIMEOUT: Duration = Duration::from_secs(30);
const PLUGIN_IMPORT_TIMEOUT: Duration = Duration::from_secs(120);
const PLUGIN_INSTALL_TIMEOUT: Duration = Duration::from_secs(180);

// ---------------------------------------------------------------------------
// Wire request & response contracts
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HealthStatus {
    pub status: String,
    pub service: String,
    pub version: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub instance_suffix: Option<String>,
    #[serde(default)]
    pub active_sessions: usize,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub installed_plugins: Option<usize>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PluginsList {
    pub plugins: Vec<PluginSummary>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PluginDetailResponse {
    pub plugin: PluginSummary,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub options: Option<Vec<OptionDescriptor>>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PluginMutationResponse {
    pub plugin: PluginSummary,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PluginInstallResponse {
    pub result: Value,
    pub plugin: PluginSummary,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct InstallStateResponse {
    pub install_state: InstallStateSnapshot,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RemovePluginResponse {
    pub removed: bool,
    pub plugin_id: String,
    pub purged_data: bool,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct StorePluginsResponse {
    pub catalog: StoreCatalog,
    #[serde(default)]
    pub plugins: Vec<Value>,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct CreateSessionRequest {
    pub plugin_id: String,
    pub cwd: PathBuf,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub options: BTreeMap<String, Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub effort: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mode: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub permission_policy: Option<PermissionPolicy>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub idle_ttl_secs: Option<u64>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub env: BTreeMap<String, String>,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct ResumeSessionRequest {
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub options: BTreeMap<String, Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub permission_policy: Option<PermissionPolicy>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub idle_ttl_secs: Option<u64>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub env: BTreeMap<String, String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SendPromptRequest {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub text: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub blocks: Option<Vec<PromptInputBlock>>,
    pub queue: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SteerRequest {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub text: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub blocks: Option<Vec<PromptInputBlock>>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SessionsList {
    pub sessions: Vec<SessionDetail>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CancelResult {
    pub cancelled: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AnswerPermissionResult {
    pub answered: bool,
    pub request_id: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AnswerElicitationResult {
    pub answered: bool,
    pub request_id: String,
    pub status: ElicitationStatus,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct EventsList {
    pub events: Vec<Event>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DeleteSessionResult {
    pub stopped: bool,
    pub purged: bool,
}

// ---------------------------------------------------------------------------
// HTTP/SSE client
// ---------------------------------------------------------------------------

/// Async client covering every REST and SSE endpoint of the scheduler.
#[derive(Debug, Clone)]
pub struct SchedulerClient {
    base_url: String,
    api_key: Option<String>,
    http: reqwest::Client,
}

impl SchedulerClient {
    /// Build a client without a global request timeout so SSE watches never get cut off.
    pub fn new(base_url: impl Into<String>, api_key: Option<String>) -> Result<Self, CliError> {
        let base_url = normalize_base_url(&base_url.into())?;
        let api_key = api_key
            .map(|k| k.trim().to_string())
            .filter(|k| !k.is_empty());
        let http = reqwest::Client::builder()
            .connect_timeout(CONNECT_TIMEOUT)
            .build()
            .map_err(|e| CliError::Transport(format!("failed to build HTTP client: {e}")))?;
        Ok(Self {
            base_url,
            api_key,
            http,
        })
    }

    /// `GET /health` — public endpoint; the API key is deliberately not sent.
    pub async fn health(&self) -> Result<HealthStatus, CliError> {
        let url = format!("{}/health", self.base_url);
        send_json(self.http.get(url).timeout(REST_TIMEOUT)).await
    }

    // -- Plugins & Store ----------------------------------------------------

    pub async fn list_plugins(&self) -> Result<PluginsList, CliError> {
        self.req_empty(Method::GET, self.v1(&["plugins"]), REST_TIMEOUT)
            .await
    }

    pub async fn get_plugin(
        &self,
        id: &str,
        probe_options: bool,
        cwd: Option<&str>,
    ) -> Result<PluginDetailResponse, CliError> {
        let q = GetPluginQuery {
            probe_options: probe_options.then_some(true),
            cwd,
        };
        send_json(
            self.authed(Method::GET, self.plugin_url(id, "")?, REST_TIMEOUT)?
                .query(&q),
        )
        .await
    }

    pub async fn enable_plugin(&self, id: &str) -> Result<PluginMutationResponse, CliError> {
        self.req_empty(Method::PUT, self.plugin_url(id, "/enable")?, REST_TIMEOUT)
            .await
    }

    pub async fn disable_plugin(&self, id: &str) -> Result<PluginMutationResponse, CliError> {
        self.req_empty(Method::PUT, self.plugin_url(id, "/disable")?, REST_TIMEOUT)
            .await
    }

    pub async fn update_plugin_config(
        &self,
        id: &str,
        config: &BTreeMap<String, Value>,
    ) -> Result<PluginMutationResponse, CliError> {
        let url = self.plugin_url(id, "/config")?;
        self.req_json(
            Method::PUT,
            url,
            &serde_json::json!({ "config": config }),
            REST_TIMEOUT,
        )
        .await
    }

    pub async fn import_plugin_zip(
        &self,
        zip_bytes: Vec<u8>,
    ) -> Result<PluginInstallResponse, CliError> {
        let req = self
            .authed(
                Method::POST,
                self.v1(&["plugins", "import"]),
                PLUGIN_IMPORT_TIMEOUT,
            )?
            .header(reqwest::header::CONTENT_TYPE, "application/zip")
            .body(zip_bytes);
        send_json(req).await
    }

    pub async fn install_plugin(
        &self,
        id: &str,
        version: Option<&str>,
    ) -> Result<PluginInstallResponse, CliError> {
        let url = self.plugin_url(id, "/install")?;
        self.req_json(
            Method::POST,
            url,
            &version_body(version),
            PLUGIN_INSTALL_TIMEOUT,
        )
        .await
    }

    pub async fn update_plugin(
        &self,
        id: &str,
        version: Option<&str>,
    ) -> Result<PluginInstallResponse, CliError> {
        let url = self.plugin_url(id, "/update")?;
        self.req_json(
            Method::POST,
            url,
            &version_body(version),
            PLUGIN_INSTALL_TIMEOUT,
        )
        .await
    }

    pub async fn cancel_plugin_operation(
        &self,
        id: &str,
    ) -> Result<InstallStateResponse, CliError> {
        self.req_empty(Method::POST, self.plugin_url(id, "/cancel")?, REST_TIMEOUT)
            .await
    }

    pub async fn get_plugin_install_state(
        &self,
        id: &str,
    ) -> Result<InstallStateResponse, CliError> {
        self.req_empty(
            Method::GET,
            self.plugin_url(id, "/install-state")?,
            REST_TIMEOUT,
        )
        .await
    }

    pub async fn remove_plugin(
        &self,
        id: &str,
        purge_data: bool,
    ) -> Result<RemovePluginResponse, CliError> {
        let req = self
            .authed(Method::DELETE, self.plugin_url(id, "")?, REST_TIMEOUT)?
            .query(&[("purge_data", purge_data)]);
        send_json(req).await
    }

    pub async fn list_store_plugins(&self) -> Result<StorePluginsResponse, CliError> {
        self.req_empty(Method::GET, self.v1(&["store", "plugins"]), REST_TIMEOUT)
            .await
    }

    // -- Sessions -----------------------------------------------------------

    pub async fn create_session(
        &self,
        params: &CreateSessionRequest,
    ) -> Result<SessionDetail, CliError> {
        self.req_json(Method::POST, self.v1(&["sessions"]), params, REST_TIMEOUT)
            .await
    }

    pub async fn list_sessions(
        &self,
        state: Option<SessionState>,
    ) -> Result<SessionsList, CliError> {
        let mut req = self.authed(Method::GET, self.v1(&["sessions"]), REST_TIMEOUT)?;
        if let Some(state) = state {
            req = req.query(&[("state", state.as_str())]);
        }
        send_json(req).await
    }

    pub async fn get_session(&self, id: &str) -> Result<SessionDetail, CliError> {
        self.req_empty(Method::GET, self.session_url(id, "")?, REST_TIMEOUT)
            .await
    }

    pub async fn delete_session(
        &self,
        id: &str,
        purge: bool,
    ) -> Result<DeleteSessionResult, CliError> {
        let req = self
            .authed(Method::DELETE, self.session_url(id, "")?, REST_TIMEOUT)?
            .query(&[("purge", purge)]);
        send_json(req).await
    }

    pub async fn resume_session(
        &self,
        id: &str,
        params: &ResumeSessionRequest,
    ) -> Result<SessionDetail, CliError> {
        let url = self.session_url(id, "/resume")?;
        self.req_json(Method::POST, url, params, REST_TIMEOUT).await
    }

    pub async fn send_prompt(
        &self,
        id: &str,
        body: &SendPromptRequest,
    ) -> Result<PromptEnqueueResult, CliError> {
        let url = self.session_url(id, "/prompts")?;
        self.req_json(Method::POST, url, body, REST_TIMEOUT).await
    }

    pub async fn steer_session(
        &self,
        id: &str,
        body: &SteerRequest,
    ) -> Result<SteerResult, CliError> {
        let url = self.session_url(id, "/steer")?;
        self.req_json(Method::POST, url, body, REST_TIMEOUT).await
    }

    pub async fn cancel_session(&self, id: &str) -> Result<CancelResult, CliError> {
        self.req_empty(Method::POST, self.session_url(id, "/cancel")?, REST_TIMEOUT)
            .await
    }

    pub async fn answer_permission(
        &self,
        id: &str,
        req_id: &str,
        decision: &PermissionDecision,
    ) -> Result<AnswerPermissionResult, CliError> {
        let req_id = validate_identifier(req_id, "permission request id")?;
        let url = self.session_url(id, &format!("/permissions/{}", encode_segment(req_id)))?;
        self.req_json(Method::POST, url, decision, REST_TIMEOUT)
            .await
    }

    pub async fn answer_elicitation(
        &self,
        id: &str,
        req_id: &str,
        submission: &ElicitationSubmission,
    ) -> Result<AnswerElicitationResult, CliError> {
        let req_id = validate_identifier(req_id, "elicitation request id")?;
        let url = self.session_url(id, &format!("/elicitations/{}", encode_segment(req_id)))?;
        self.req_json(Method::POST, url, submission, REST_TIMEOUT)
            .await
    }

    pub async fn list_events(
        &self,
        id: &str,
        after_seq: u64,
        limit: usize,
        include_raw: bool,
    ) -> Result<EventsList, CliError> {
        let q = ListEventsQuery {
            after_seq,
            limit,
            include_raw,
        };
        send_json(
            self.authed(Method::GET, self.session_url(id, "/events")?, REST_TIMEOUT)?
                .query(&q),
        )
        .await
    }

    /// `GET /v1/sessions/{id}/stream?after_seq=` (SSE — intentionally no total timeout).
    pub async fn open_event_stream(
        &self,
        id: &str,
        after_seq: u64,
    ) -> Result<reqwest::Response, CliError> {
        self.open_sse_stream(self.session_url(id, "/stream")?, after_seq)
            .await
    }

    pub(super) async fn open_sse_stream(
        &self,
        url: String,
        after_seq: u64,
    ) -> Result<reqwest::Response, CliError> {
        let mut req = self
            .http
            .get(url)
            .query(&[("after_seq", after_seq)])
            .header(reqwest::header::ACCEPT, "text/event-stream")
            .header(reqwest::header::AUTHORIZATION, self.auth_header()?);
        if after_seq > 0 {
            req = req.header("Last-Event-ID", after_seq.to_string());
        }
        ensure_success(req.send().await.map_err(transport_error)?).await
    }

    pub(super) async fn req_empty<T: DeserializeOwned>(
        &self,
        method: Method,
        url: String,
        timeout: Duration,
    ) -> Result<T, CliError> {
        send_json(self.authed(method, url, timeout)?).await
    }

    pub(super) async fn req_json<B: Serialize, T: DeserializeOwned>(
        &self,
        method: Method,
        url: String,
        body: &B,
        timeout: Duration,
    ) -> Result<T, CliError> {
        send_json(self.authed(method, url, timeout)?.json(body)).await
    }

    fn plugin_url(&self, id: &str, suffix: &str) -> Result<String, CliError> {
        let id = validate_identifier(id, "plugin id")?;
        Ok(format!("{}{suffix}", self.v1(&["plugins", id])))
    }

    fn session_url(&self, id: &str, suffix: &str) -> Result<String, CliError> {
        let id = validate_identifier(id, "session id")?;
        Ok(format!("{}{suffix}", self.v1(&["sessions", id])))
    }

    pub(super) fn v1(&self, segments: &[&str]) -> String {
        let mut url = format!("{}/v1", self.base_url);
        for seg in segments {
            url.push('/');
            url.push_str(&encode_segment(seg));
        }
        url
    }

    fn authed(
        &self,
        method: Method,
        url: String,
        timeout: Duration,
    ) -> Result<reqwest::RequestBuilder, CliError> {
        Ok(self
            .http
            .request(method, url)
            .timeout(timeout)
            .header(reqwest::header::AUTHORIZATION, self.auth_header()?))
    }

    fn auth_header(&self) -> Result<String, CliError> {
        match self.api_key.as_deref() {
            Some(key) if !key.is_empty() => Ok(format!("Bearer {key}")),
            _ => Err(CliError::Config(
                "missing API key for authenticated endpoint".to_string(),
            )),
        }
    }
}

async fn send_json<T: DeserializeOwned>(req: reqwest::RequestBuilder) -> Result<T, CliError> {
    let resp = ensure_success(req.send().await.map_err(transport_error)?).await?;
    let body = resp.text().await.map_err(transport_error)?;
    Ok(serde_json::from_str(&body)?)
}

async fn ensure_success(resp: reqwest::Response) -> Result<reqwest::Response, CliError> {
    if resp.status().is_success() {
        return Ok(resp);
    }
    let status = resp.status();
    let reason = status.canonical_reason().unwrap_or("request failed");
    let body = resp.text().await.map_err(transport_error)?;
    let trimmed = body.trim();
    Err(match serde_json::from_str::<ErrorEnvelope>(trimmed) {
        Ok(env) => CliError::Server {
            status: status.as_u16(),
            code: env.error.code,
            message: env.error.message,
            errors: env.error.errors,
        },
        Err(_) => CliError::Server {
            status: status.as_u16(),
            code: "http_error".to_string(),
            message: if trimmed.is_empty() {
                reason.to_string()
            } else {
                trimmed.to_string()
            },
            errors: Vec::new(),
        },
    })
}

fn transport_error(err: reqwest::Error) -> CliError {
    CliError::Transport(err.to_string())
}

fn normalize_base_url(raw: &str) -> Result<String, CliError> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err(CliError::Config("server URL must not be empty".to_string()));
    }
    let url = reqwest::Url::parse(trimmed)
        .map_err(|e| CliError::Config(format!("invalid server URL '{trimmed}': {e}")))?;
    if !matches!(url.scheme(), "http" | "https") {
        return Err(CliError::Config(format!(
            "invalid server URL '{trimmed}': expected an http or https URL"
        )));
    }
    if url.query().is_some() || url.fragment().is_some() {
        return Err(CliError::Config(format!(
            "invalid server URL '{trimmed}': query and fragment components are not allowed"
        )));
    }
    Ok(url.as_str().trim_end_matches('/').to_string())
}

pub(super) fn validate_identifier<'a>(raw: &'a str, field: &str) -> Result<&'a str, CliError> {
    if raw.trim().is_empty() {
        return Err(CliError::InvalidArgument(format!(
            "{field} must not be empty"
        )));
    }
    if matches!(raw, "." | "..") {
        return Err(CliError::InvalidArgument(format!(
            "invalid {field} '{raw}': path traversal segments are not allowed"
        )));
    }
    Ok(raw)
}

fn encode_segment(raw: &str) -> String {
    const HEX: &[u8; 16] = b"0123456789ABCDEF";
    let mut out = String::with_capacity(raw.len());
    for byte in raw.bytes() {
        if byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'.' | b'_' | b'~') {
            out.push(char::from(byte));
        } else {
            out.push('%');
            out.push(char::from(HEX[usize::from(byte >> 4)]));
            out.push(char::from(HEX[usize::from(byte & 0x0f)]));
        }
    }
    out
}

fn version_body(version: Option<&str>) -> Value {
    match version {
        Some(v) => serde_json::json!({ "version": v }),
        None => serde_json::json!({}),
    }
}

#[derive(Debug, Deserialize)]
struct ErrorEnvelope {
    error: ErrorDetail,
}

#[derive(Debug, Deserialize)]
struct ErrorDetail {
    code: String,
    message: String,
    #[serde(default)]
    errors: Vec<Value>,
}

#[derive(Debug, Serialize)]
struct GetPluginQuery<'a> {
    #[serde(skip_serializing_if = "Option::is_none")]
    probe_options: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    cwd: Option<&'a str>,
}

#[derive(Debug, Serialize)]
struct ListEventsQuery {
    after_seq: u64,
    limit: usize,
    include_raw: bool,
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
            ("GET", "/v1/plugins") => Json(json!({ "plugins": [plugin_json("p1", true)] })).into_response(),
            ("POST", "/v1/plugins/import") => {
                let mut g = st.lock().unwrap();
                g.last_zip_len = Some(body.len());
                g.last_ct = headers.get(axum::http::header::CONTENT_TYPE).and_then(|v| v.to_str().ok()).map(String::from);
                Json(json!({ "result": { "version": "0.1.0" }, "plugin": plugin_json("p1", true) })).into_response()
            }
            ("GET", "/v1/plugins/p1") => Json(json!({ "plugin": plugin_json("p1", true), "options": [] })).into_response(),
            ("PUT", "/v1/plugins/p1/enable") => Json(json!({ "plugin": plugin_json("p1", true) })).into_response(),
            ("PUT", "/v1/plugins/p1/disable") => Json(json!({ "plugin": plugin_json("p1", false) })).into_response(),
            ("PUT", "/v1/plugins/p1/config") => Json(json!({ "plugin": plugin_json("p1", true) })).into_response(),
            ("POST", "/v1/plugins/p1/install") | ("POST", "/v1/plugins/p1/update") => {
                Json(json!({ "result": { "version": "0.2.0" }, "plugin": plugin_json("p1", true) })).into_response()
            }
            ("POST", "/v1/plugins/p1/cancel") => Json(json!({ "install_state": install_json("p1", "cancelled") })).into_response(),
            ("GET", "/v1/plugins/p1/install-state") => Json(json!({ "install_state": install_json("p1", "idle") })).into_response(),
            ("DELETE", "/v1/plugins/p1") => Json(json!({ "removed": true, "plugin_id": "p1", "purged_data": query.contains("purge_data=true") })).into_response(),
            ("GET", "/v1/store/plugins") => Json(json!({ "catalog": { "schemaVersion": 1, "updatedAt": "2026-12-27T00:00:00Z", "plugins": [] }, "plugins": [] })).into_response(),
            ("POST", "/v1/sessions") => Json(session_json("s1", "p1")).into_response(),
            ("GET", "/v1/sessions") => Json(json!({ "sessions": [session_json("s1", "p1")] })).into_response(),
            ("GET", "/v1/sessions/missing") => (StatusCode::NOT_FOUND, Json(json!({ "error": { "code": "not_found", "message": "gone" } }))).into_response(),
            ("GET", "/v1/sessions/s1") | ("POST", "/v1/sessions/s1/resume") => Json(session_json("s1", "p1")).into_response(),
            ("DELETE", "/v1/sessions/s1") => Json(json!({ "stopped": true, "purged": query.contains("purge=true") })).into_response(),
            ("POST", "/v1/sessions/s1/prompts") => Json(json!({ "turn": 1, "queued": false, "position": 0 })).into_response(),
            ("POST", "/v1/sessions/s1/steer") => Json(json!({ "turn": 1, "outcome": "injected" })).into_response(),
            ("POST", "/v1/sessions/s1/cancel") => Json(json!({ "cancelled": true })).into_response(),
            ("POST", "/v1/sessions/s1/permissions/perm-1") => Json(json!({ "answered": true, "request_id": "perm-1" })).into_response(),
            ("POST", "/v1/sessions/s1/elicitations/elic-1") => Json(json!({ "answered": true, "request_id": "elic-1", "status": "submitted" })).into_response(),
            ("GET", "/v1/sessions/s1/events") => Json(json!({ "events": [] })).into_response(),
            ("GET", "/v1/sessions/s1/stream") => {
                st.lock().unwrap().last_event_id = headers.get("last-event-id").and_then(|v| v.to_str().ok()).map(String::from);
                (
                    [(axum::http::header::CONTENT_TYPE, "text/event-stream")],
                    "id: 5\ndata: {\"v\":1,\"seq\":5,\"ts\":\"2026-12-27T00:00:00Z\",\"session_id\":\"s1\",\"type\":\"message.delta\",\"text\":\"hi\"}\n\n",
                ).into_response()
            }
            _ => (StatusCode::NOT_FOUND, Json(json!({ "error": { "code": "not_found", "message": path } }))).into_response(),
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
}
