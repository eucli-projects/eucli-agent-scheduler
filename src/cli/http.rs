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

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct UpdateSessionRequest {
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub options: BTreeMap<String, Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub permission_policy: Option<PermissionPolicy>,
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

    pub async fn update_session(
        &self,
        id: &str,
        params: &UpdateSessionRequest,
    ) -> Result<SessionDetail, CliError> {
        let url = self.session_url(id, "")?;
        self.req_json(Method::PATCH, url, params, REST_TIMEOUT)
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
#[path = "http_tests.rs"]
mod tests;
