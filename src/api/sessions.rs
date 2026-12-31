use std::str::FromStr;
use std::sync::Arc;
use std::time::Duration;

use axum::body::Bytes;
use axum::extract::rejection::{BytesRejection, JsonRejection, QueryRejection};
use axum::extract::{Path, Query, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::sse::{Event as SseEvent, KeepAlive, Sse};
use axum::{BoxError, Extension, Json};
use futures_util::{Stream, StreamExt};
use serde::{Deserialize, Serialize};

use crate::attachments::AttachmentError;
use crate::auth::CallerIdentity;
use crate::driver::PermissionDecision;
use crate::event::{
    ElicitationStatus, ElicitationSubmission, Event, PromptInputBlock, SessionState,
};
use crate::manager::{CreateSessionParams, ManagerError, ResumeSessionParams, UpdateSessionParams};
use crate::session::{PromptEnqueueResult, SessionDetail, SteerResult};
use crate::store::{SessionRecord, StoreError};

use super::{
    ApiError, AppState, parse_json, parse_optional_json, parse_query, require_plugin_allowed,
    require_resource_access, require_session_scope,
};

const SSE_KEEPALIVE_INTERVAL: Duration = Duration::from_secs(15);

impl From<AttachmentError> for ApiError {
    fn from(err: AttachmentError) -> Self {
        use AttachmentError as E;
        let (status, code) = match &err {
            E::UnsupportedMimeType(_) | E::EmptyData | E::InvalidBase64(_) | E::InvalidId(_) => {
                (StatusCode::BAD_REQUEST, "invalid_input")
            }
            E::TooLarge { .. } => (StatusCode::PAYLOAD_TOO_LARGE, "payload_too_large"),
            E::NotFound(_) => (StatusCode::NOT_FOUND, "not_found"),
            E::Corrupt { .. } | E::Io(_) => (StatusCode::INTERNAL_SERVER_ERROR, "internal_error"),
        };
        Self::new(status, code, err.to_string())
    }
}

impl From<ManagerError> for ApiError {
    fn from(err: ManagerError) -> Self {
        use ManagerError as E;
        if let E::Attachment(att) = err {
            return Self::from(att);
        }
        let (status, code) = match &err {
            E::UnknownPlugin(_) | E::NotFound(_) => (StatusCode::NOT_FOUND, "not_found"),
            E::PluginUnavailable(_) => (StatusCode::SERVICE_UNAVAILABLE, "plugin_unavailable"),
            E::PluginProcess(_) => (StatusCode::BAD_GATEWAY, "plugin_process_error"),
            E::UnsupportedCapability(_) => (StatusCode::BAD_REQUEST, "unsupported_capability"),
            E::InvalidInput(_) => (StatusCode::BAD_REQUEST, "invalid_input"),
            E::Conflict(_) => (StatusCode::CONFLICT, "conflict"),
            E::Attachment(_) | E::Internal(_) => {
                (StatusCode::INTERNAL_SERVER_ERROR, "internal_error")
            }
        };
        Self::new(status, code, err.to_string())
    }
}

impl From<StoreError> for ApiError {
    fn from(err: StoreError) -> Self {
        let (status, code) = match &err {
            StoreError::NotFound(_) => (StatusCode::NOT_FOUND, "not_found"),
            _ => (StatusCode::INTERNAL_SERVER_ERROR, "internal_error"),
        };
        Self::new(status, code, err.to_string())
    }
}

fn authorize_session(
    state: &AppState,
    caller: &CallerIdentity,
    session_id: &str,
) -> Result<SessionRecord, ApiError> {
    require_session_scope(caller)?;
    let record = state.manager.get_session_record(session_id)?;
    require_resource_access(caller, record.owner_key_id.as_deref(), "session")?;
    Ok(record)
}

pub(super) async fn create_session_handler(
    State(state): State<Arc<AppState>>,
    Extension(caller): Extension<CallerIdentity>,
    body: Result<Json<CreateSessionParams>, JsonRejection>,
) -> Result<(StatusCode, Json<SessionDetail>), ApiError> {
    require_session_scope(&caller)?;
    let params = parse_json(body)?;
    require_plugin_allowed(&caller, &params.plugin_id)?;
    let owner = caller.owner_key_id().map(str::to_string);
    let detail = state
        .manager
        .create_session_for_owner(params, owner)
        .await?;
    Ok((StatusCode::CREATED, Json(detail)))
}

#[derive(Debug, Deserialize)]
pub(super) struct ListSessionsQuery {
    #[serde(default)]
    state: Option<String>,
}

#[derive(Debug, Serialize)]
pub(super) struct SessionsResponse {
    sessions: Vec<SessionDetail>,
}

pub(super) async fn list_sessions_handler(
    State(state): State<Arc<AppState>>,
    Extension(caller): Extension<CallerIdentity>,
    query: Result<Query<ListSessionsQuery>, QueryRejection>,
) -> Result<Json<SessionsResponse>, ApiError> {
    require_session_scope(&caller)?;
    let query = parse_query(query)?;
    let state_filter = match query.state {
        Some(raw) => Some(SessionState::from_str(raw.trim()).map_err(ApiError::invalid_input)?),
        None => None,
    };
    let owner_filter = if caller.can_access_all_sessions() {
        None
    } else {
        caller.owner_key_id()
    };
    let sessions = state
        .manager
        .list_sessions_for_owner(state_filter, owner_filter)
        .await?;
    Ok(Json(SessionsResponse { sessions }))
}

pub(super) async fn get_session_handler(
    State(state): State<Arc<AppState>>,
    Extension(caller): Extension<CallerIdentity>,
    Path(id): Path<String>,
) -> Result<Json<SessionDetail>, ApiError> {
    authorize_session(&state, &caller, &id)?;
    let detail = state.manager.get_session(&id).await?;
    Ok(Json(detail))
}

pub(super) async fn update_session_handler(
    State(state): State<Arc<AppState>>,
    Extension(caller): Extension<CallerIdentity>,
    Path(id): Path<String>,
    body: Result<Json<UpdateSessionParams>, JsonRejection>,
) -> Result<Json<SessionDetail>, ApiError> {
    authorize_session(&state, &caller, &id)?;
    let params = parse_json(body)?;
    let detail = state.manager.update_session(&id, params).await?;
    Ok(Json(detail))
}

pub(super) async fn resume_session_handler(
    State(state): State<Arc<AppState>>,
    Extension(caller): Extension<CallerIdentity>,
    Path(id): Path<String>,
    body: Result<Bytes, BytesRejection>,
) -> Result<Json<SessionDetail>, ApiError> {
    let record = authorize_session(&state, &caller, &id)?;
    require_plugin_allowed(&caller, &record.plugin_id)?;
    let params: ResumeSessionParams = parse_optional_json(body)?;
    let detail = state.manager.resume_session(&id, params).await?;
    Ok(Json(detail))
}

fn default_queue_true() -> bool {
    true
}

#[derive(Debug, Deserialize)]
pub(super) struct SendPromptRequest {
    #[serde(default, alias = "prompt")]
    text: Option<String>,
    #[serde(default)]
    blocks: Option<Vec<PromptInputBlock>>,
    #[serde(default = "default_queue_true")]
    queue: bool,
}

pub(super) async fn send_prompt_handler(
    State(state): State<Arc<AppState>>,
    Extension(caller): Extension<CallerIdentity>,
    Path(id): Path<String>,
    body: Result<Json<SendPromptRequest>, JsonRejection>,
) -> Result<(StatusCode, Json<PromptEnqueueResult>), ApiError> {
    let record = authorize_session(&state, &caller, &id)?;
    if matches!(record.state, SessionState::Stopped | SessionState::Error) {
        require_plugin_allowed(&caller, &record.plugin_id)?;
    }
    let req = parse_json(body)?;
    let blocks = extract_input_blocks(req.text, req.blocks)?;
    let res = state.manager.send_prompt(&id, blocks, req.queue).await?;
    Ok((StatusCode::ACCEPTED, Json(res)))
}

#[derive(Debug, Deserialize)]
pub(super) struct SteerSessionRequest {
    #[serde(default, alias = "prompt")]
    text: Option<String>,
    #[serde(default)]
    blocks: Option<Vec<PromptInputBlock>>,
}

pub(super) async fn steer_session_handler(
    State(state): State<Arc<AppState>>,
    Extension(caller): Extension<CallerIdentity>,
    Path(id): Path<String>,
    body: Result<Json<SteerSessionRequest>, JsonRejection>,
) -> Result<Json<SteerResult>, ApiError> {
    authorize_session(&state, &caller, &id)?;
    let req = parse_json(body)?;
    let blocks = extract_input_blocks(req.text, req.blocks)?;
    let res = state.manager.steer_session(&id, blocks).await?;
    Ok(Json(res))
}

fn extract_input_blocks(
    text: Option<String>,
    blocks: Option<Vec<PromptInputBlock>>,
) -> Result<Vec<PromptInputBlock>, ApiError> {
    if let Some(items) = blocks
        && !items.is_empty()
    {
        return Ok(items);
    }
    if let Some(raw_text) = text
        && !raw_text.trim().is_empty()
    {
        return Ok(vec![PromptInputBlock::Text { text: raw_text }]);
    }
    Err(ApiError::invalid_input(
        "request must provide non-empty 'blocks' or 'text'",
    ))
}

#[derive(Debug, Serialize)]
pub(super) struct CancelResponse {
    cancelled: bool,
}

pub(super) async fn cancel_session_handler(
    State(state): State<Arc<AppState>>,
    Extension(caller): Extension<CallerIdentity>,
    Path(id): Path<String>,
) -> Result<Json<CancelResponse>, ApiError> {
    authorize_session(&state, &caller, &id)?;
    state.manager.cancel_session(&id).await?;
    Ok(Json(CancelResponse { cancelled: true }))
}

#[derive(Debug, Deserialize)]
pub(super) struct AnswerPermissionRequest {
    #[serde(default)]
    decision: Option<String>,
    #[serde(default)]
    allow: Option<bool>,
    #[serde(default)]
    option_id: Option<String>,
    #[serde(default)]
    reason: Option<String>,
}

#[derive(Debug, Serialize)]
pub(super) struct AnswerPermissionResponse {
    answered: bool,
    request_id: String,
}

pub(super) async fn answer_permission_handler(
    State(state): State<Arc<AppState>>,
    Extension(caller): Extension<CallerIdentity>,
    Path((id, req_id)): Path<(String, String)>,
    body: Result<Json<AnswerPermissionRequest>, JsonRejection>,
) -> Result<Json<AnswerPermissionResponse>, ApiError> {
    authorize_session(&state, &caller, &id)?;
    let req = parse_json(body)?;
    let allow = resolve_permission_allow(req.decision.as_deref(), req.allow)?;
    let decision = PermissionDecision {
        option_id: req.option_id,
        allow,
        reason: req.reason,
    };
    state
        .manager
        .answer_permission(&id, &req_id, decision)
        .await?;
    Ok(Json(AnswerPermissionResponse {
        answered: true,
        request_id: req_id,
    }))
}

fn resolve_permission_allow(decision: Option<&str>, allow: Option<bool>) -> Result<bool, ApiError> {
    match (decision, allow) {
        (Some("allow"), None) | (Some("allow"), Some(true)) => Ok(true),
        (Some("deny"), None) | (Some("deny"), Some(false)) => Ok(false),
        (Some("allow"), Some(false)) | (Some("deny"), Some(true)) => Err(ApiError::invalid_input(
            "conflicting 'decision' and 'allow' fields",
        )),
        (Some(other), _) => Err(ApiError::invalid_input(format!(
            "invalid permission decision '{other}': expected 'allow' or 'deny'"
        ))),
        (None, Some(flag)) => Ok(flag),
        (None, None) => Err(ApiError::invalid_input(
            "missing permission decision: expected 'allow' or 'decision' ('allow'|'deny')",
        )),
    }
}

#[derive(Debug, Serialize)]
pub(super) struct AnswerElicitationResponse {
    answered: bool,
    request_id: String,
    status: ElicitationStatus,
}

pub(super) async fn answer_elicitation_handler(
    State(state): State<Arc<AppState>>,
    Extension(caller): Extension<CallerIdentity>,
    Path((id, req_id)): Path<(String, String)>,
    body: Result<Json<ElicitationSubmission>, JsonRejection>,
) -> Result<Json<AnswerElicitationResponse>, ApiError> {
    authorize_session(&state, &caller, &id)?;
    let submission = parse_json(body)?;
    let status = submission.status;
    state
        .manager
        .answer_elicitation(&id, &req_id, submission)
        .await?;
    Ok(Json(AnswerElicitationResponse {
        answered: true,
        request_id: req_id,
        status,
    }))
}

#[derive(Debug, Deserialize)]
pub(super) struct ListEventsQuery {
    #[serde(default)]
    after_seq: u64,
    #[serde(default)]
    limit: Option<usize>,
    #[serde(default)]
    include_raw: bool,
}

#[derive(Debug, Serialize)]
pub(super) struct EventsResponse {
    events: Vec<Event>,
}

pub(super) async fn list_events_handler(
    State(state): State<Arc<AppState>>,
    Extension(caller): Extension<CallerIdentity>,
    Path(id): Path<String>,
    query: Result<Query<ListEventsQuery>, QueryRejection>,
) -> Result<Json<EventsResponse>, ApiError> {
    authorize_session(&state, &caller, &id)?;
    let query = parse_query(query)?;
    let limit = query.limit.unwrap_or(200).clamp(1, 1000);
    let events = state
        .manager
        .list_events(&id, query.after_seq, limit, query.include_raw)
        .await?;
    Ok(Json(EventsResponse { events }))
}

#[derive(Debug, Deserialize)]
pub(super) struct StreamEventsQuery {
    #[serde(default)]
    after_seq: Option<String>,
}

fn parse_optional_seq(raw: &str, field: &str) -> Result<Option<u64>, ApiError> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Ok(None);
    }
    trimmed.parse::<u64>().map(Some).map_err(|_| {
        ApiError::invalid_input(format!(
            "invalid {field} '{trimmed}': expected non-negative integer"
        ))
    })
}

pub(super) async fn stream_events_handler(
    State(state): State<Arc<AppState>>,
    Extension(caller): Extension<CallerIdentity>,
    Path(id): Path<String>,
    headers: HeaderMap,
    query: Result<Query<StreamEventsQuery>, QueryRejection>,
) -> Result<Sse<impl Stream<Item = Result<SseEvent, BoxError>>>, ApiError> {
    let query = parse_query(query)?;

    let query_seq = match query.after_seq.as_deref() {
        Some(raw) => parse_optional_seq(raw, "after_seq")?,
        None => None,
    };
    let header_seq = match headers.get("last-event-id") {
        Some(value) => {
            let raw = value
                .to_str()
                .map_err(|_| ApiError::invalid_input("invalid Last-Event-ID header encoding"))?;
            parse_optional_seq(raw, "Last-Event-ID")?
        }
        None => None,
    };

    authorize_session(&state, &caller, &id)?;
    let after_seq = header_seq.or(query_seq).unwrap_or(0);
    let subscription = state.manager.subscribe_events(&id, after_seq).await?;

    let stream = subscription.map(|item| match item {
        Ok(ev) => SseEvent::default()
            .id(ev.seq.to_string())
            .event(ev.body.event_type())
            .json_data(&ev)
            .map_err(BoxError::from),
        Err(err) => Err(Box::new(err) as BoxError),
    });

    Ok(Sse::new(stream).keep_alive(
        KeepAlive::new()
            .interval(SSE_KEEPALIVE_INTERVAL)
            .text("keepalive"),
    ))
}

#[derive(Debug, Deserialize)]
pub(super) struct DeleteSessionQuery {
    #[serde(default)]
    purge: bool,
}

#[derive(Debug, Serialize)]
pub(super) struct DeleteSessionResponse {
    stopped: bool,
    purged: bool,
}

pub(super) async fn delete_session_handler(
    State(state): State<Arc<AppState>>,
    Extension(caller): Extension<CallerIdentity>,
    Path(id): Path<String>,
    query: Result<Query<DeleteSessionQuery>, QueryRejection>,
) -> Result<Json<DeleteSessionResponse>, ApiError> {
    authorize_session(&state, &caller, &id)?;
    let query = parse_query(query)?;
    state.manager.delete_session(&id, query.purge).await?;
    Ok(Json(DeleteSessionResponse {
        stopped: true,
        purged: query.purge,
    }))
}
