use std::collections::BTreeMap;
use std::path::PathBuf;
use std::str::FromStr;
use std::sync::Arc;
use std::time::Duration;

use axum::body::Body;
use axum::extract::rejection::{JsonRejection, QueryRejection};
use axum::extract::{Path, Query, State};
use axum::http::{HeaderMap, Request, StatusCode};
use axum::middleware::{self, Next};
use axum::response::sse::{Event as SseEvent, KeepAlive, Sse};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{BoxError, Json, Router};
use futures_util::{Stream, StreamExt};
use serde::{Deserialize, Serialize};

use crate::agents::AgentProbe;
use crate::auth::{AuthConfig, extract_bearer_token};
use crate::config::ServerConfig;
use crate::driver::PermissionDecision;
use crate::event::{Event, PermissionPolicy, SessionState};
use crate::manager::{CreateSessionParams, ManagerError, SessionManager};
use crate::session::{PromptEnqueueResult, SessionDetail};

#[derive(Debug, Clone)]
pub struct AppState {
    pub config: ServerConfig,
    pub auth: AuthConfig,
    pub manager: SessionManager,
}

impl AppState {
    pub fn new(config: ServerConfig, auth: AuthConfig, manager: SessionManager) -> Self {
        Self {
            config,
            auth,
            manager,
        }
    }
}

#[derive(Debug, Serialize, PartialEq, Eq)]
pub struct HealthResponse {
    pub status: &'static str,
    pub service: &'static str,
    pub version: &'static str,
    pub instance_suffix: Option<String>,
    pub active_sessions: usize,
}

#[derive(Debug)]
pub struct ApiError {
    pub status: StatusCode,
    pub code: &'static str,
    pub message: String,
}

impl ApiError {
    pub fn new(status: StatusCode, code: &'static str, message: impl Into<String>) -> Self {
        Self {
            status,
            code,
            message: message.into(),
        }
    }

    pub fn unauthorized(message: impl Into<String>) -> Self {
        Self::new(StatusCode::UNAUTHORIZED, "unauthorized", message)
    }

    pub fn invalid_input(message: impl Into<String>) -> Self {
        Self::new(StatusCode::BAD_REQUEST, "invalid_input", message)
    }
}

impl From<ManagerError> for ApiError {
    fn from(err: ManagerError) -> Self {
        let message = err.to_string();
        match err {
            ManagerError::UnknownAgent(_) => {
                Self::new(StatusCode::BAD_REQUEST, "unknown_agent", message)
            }
            ManagerError::InvalidInput(_) => {
                Self::new(StatusCode::BAD_REQUEST, "invalid_input", message)
            }
            ManagerError::NotFound(_) => Self::new(StatusCode::NOT_FOUND, "not_found", message),
            ManagerError::Conflict(_) => Self::new(StatusCode::CONFLICT, "conflict", message),
            ManagerError::CapacityReached { .. } => {
                Self::new(StatusCode::TOO_MANY_REQUESTS, "capacity_reached", message)
            }
            ManagerError::Internal(_) => {
                Self::new(StatusCode::INTERNAL_SERVER_ERROR, "internal_error", message)
            }
        }
    }
}

#[derive(Debug, Serialize)]
struct ErrorEnvelope {
    error: ErrorDetail,
}

#[derive(Debug, Serialize)]
struct ErrorDetail {
    code: &'static str,
    message: String,
}

impl IntoResponse for ApiError {
    fn into_response(self) -> Response {
        (
            self.status,
            Json(ErrorEnvelope {
                error: ErrorDetail {
                    code: self.code,
                    message: self.message,
                },
            }),
        )
            .into_response()
    }
}

pub fn build_router(state: Arc<AppState>) -> Router {
    let v1_routes = Router::new()
        .route("/agents", get(list_agents_handler))
        .route(
            "/sessions",
            post(create_session_handler).get(list_sessions_handler),
        )
        .route(
            "/sessions/{id}",
            get(get_session_handler).delete(delete_session_handler),
        )
        .route("/sessions/{id}/prompts", post(send_prompt_handler))
        .route("/sessions/{id}/cancel", post(cancel_session_handler))
        .route(
            "/sessions/{id}/permissions/{req_id}",
            post(answer_permission_handler),
        )
        .route("/sessions/{id}/events", get(list_events_handler))
        .route("/sessions/{id}/stream", get(stream_events_handler))
        .fallback(|| async {
            ApiError::new(StatusCode::NOT_FOUND, "not_found", "unknown endpoint")
        })
        .layer(middleware::from_fn_with_state(
            Arc::clone(&state),
            require_auth,
        ));

    Router::new()
        .route("/health", get(health_handler))
        .nest("/v1", v1_routes)
        .with_state(state)
}

#[derive(Debug, Deserialize)]
struct TokenQuery {
    #[serde(default)]
    token: Option<String>,
}

async fn require_auth(
    State(state): State<Arc<AppState>>,
    req: Request<Body>,
    next: Next,
) -> Result<Response, ApiError> {
    let auth_header = req
        .headers()
        .get(axum::http::header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok());
    let query_token = Query::<TokenQuery>::try_from_uri(req.uri())
        .ok()
        .and_then(|Query(q)| q.token);

    let Some(token) = extract_bearer_token(auth_header, query_token.as_deref()) else {
        return Err(ApiError::unauthorized("missing or malformed bearer token"));
    };

    if !state.auth.verify_token(token) {
        return Err(ApiError::unauthorized("invalid bearer token"));
    }

    Ok(next.run(req).await)
}

fn parse_json<T>(res: Result<Json<T>, JsonRejection>) -> Result<T, ApiError> {
    res.map(|Json(val)| val)
        .map_err(|err| ApiError::invalid_input(err.body_text()))
}

fn parse_query<T>(res: Result<Query<T>, QueryRejection>) -> Result<T, ApiError> {
    res.map(|Query(val)| val)
        .map_err(|err| ApiError::invalid_input(err.body_text()))
}

async fn health_handler(State(state): State<Arc<AppState>>) -> Json<HealthResponse> {
    Json(HealthResponse {
        status: "ok",
        service: "eucli-agent-scheduler",
        version: env!("CARGO_PKG_VERSION"),
        instance_suffix: state.config.instance_suffix.clone(),
        active_sessions: state.manager.active_count(),
    })
}

#[derive(Debug, Serialize)]
struct AgentsResponse {
    agents: Vec<AgentProbe>,
}

async fn list_agents_handler(State(state): State<Arc<AppState>>) -> Json<AgentsResponse> {
    let agents = state.manager.registry().probe_all();
    Json(AgentsResponse { agents })
}

#[derive(Debug, Deserialize)]
struct CreateSessionRequest {
    agent: String,
    cwd: PathBuf,
    #[serde(default)]
    name: Option<String>,
    #[serde(default)]
    model: Option<String>,
    #[serde(default)]
    effort: Option<String>,
    #[serde(default)]
    mode: Option<String>,
    #[serde(default)]
    permission_policy: Option<PermissionPolicy>,
    #[serde(default)]
    idle_ttl_secs: Option<u64>,
    #[serde(default)]
    env: BTreeMap<String, String>,
}

async fn create_session_handler(
    State(state): State<Arc<AppState>>,
    body: Result<Json<CreateSessionRequest>, JsonRejection>,
) -> Result<(StatusCode, Json<SessionDetail>), ApiError> {
    let req = parse_json(body)?;
    let params = CreateSessionParams {
        agent: req.agent,
        cwd: req.cwd,
        name: req.name,
        model: req.model,
        effort: req.effort,
        mode: req.mode,
        permission_policy: req.permission_policy,
        idle_ttl_secs: req.idle_ttl_secs,
        env: req.env,
    };
    let detail = state.manager.create_session(params).await?;
    Ok((StatusCode::CREATED, Json(detail)))
}

#[derive(Debug, Deserialize)]
struct ListSessionsQuery {
    #[serde(default)]
    state: Option<String>,
}

#[derive(Debug, Serialize)]
struct SessionsResponse {
    sessions: Vec<SessionDetail>,
}

async fn list_sessions_handler(
    State(state): State<Arc<AppState>>,
    query: Result<Query<ListSessionsQuery>, QueryRejection>,
) -> Result<Json<SessionsResponse>, ApiError> {
    let query = parse_query(query)?;
    let state_filter = match query.state {
        Some(raw) => Some(SessionState::from_str(raw.trim()).map_err(ApiError::invalid_input)?),
        None => None,
    };
    let sessions = state.manager.list_sessions(state_filter).await?;
    Ok(Json(SessionsResponse { sessions }))
}

async fn get_session_handler(
    State(state): State<Arc<AppState>>,
    Path(id): Path<String>,
) -> Result<Json<SessionDetail>, ApiError> {
    let detail = state.manager.get_session(&id).await?;
    Ok(Json(detail))
}

fn default_queue_true() -> bool {
    true
}

#[derive(Debug, Deserialize)]
struct SendPromptRequest {
    prompt: String,
    #[serde(default = "default_queue_true")]
    queue: bool,
}

async fn send_prompt_handler(
    State(state): State<Arc<AppState>>,
    Path(id): Path<String>,
    body: Result<Json<SendPromptRequest>, JsonRejection>,
) -> Result<(StatusCode, Json<PromptEnqueueResult>), ApiError> {
    let req = parse_json(body)?;
    let res = state
        .manager
        .send_prompt(&id, req.prompt, req.queue)
        .await?;
    Ok((StatusCode::ACCEPTED, Json(res)))
}

#[derive(Debug, Serialize)]
struct CancelResponse {
    cancelled: bool,
}

async fn cancel_session_handler(
    State(state): State<Arc<AppState>>,
    Path(id): Path<String>,
) -> Result<Json<CancelResponse>, ApiError> {
    state.manager.cancel_session(&id).await?;
    Ok(Json(CancelResponse { cancelled: true }))
}

#[derive(Debug, Deserialize)]
struct AnswerPermissionRequest {
    #[serde(default)]
    decision: Option<String>,
    #[serde(default)]
    allow: Option<bool>,
    #[serde(default)]
    option_id: Option<String>,
}

#[derive(Debug, Serialize)]
struct AnswerPermissionResponse {
    answered: bool,
    request_id: String,
}

async fn answer_permission_handler(
    State(state): State<Arc<AppState>>,
    Path((id, req_id)): Path<(String, String)>,
    body: Result<Json<AnswerPermissionRequest>, JsonRejection>,
) -> Result<Json<AnswerPermissionResponse>, ApiError> {
    let req = parse_json(body)?;
    let allow = match (req.decision.as_deref(), req.allow) {
        (Some("allow"), None) | (Some("allow"), Some(true)) => true,
        (Some("deny"), None) | (Some("deny"), Some(false)) => false,
        (Some("allow"), Some(false)) | (Some("deny"), Some(true)) => {
            return Err(ApiError::invalid_input(
                "conflicting 'decision' and 'allow' fields",
            ));
        }
        (Some(other), _) => {
            return Err(ApiError::invalid_input(format!(
                "invalid permission decision '{other}': expected 'allow' or 'deny'"
            )));
        }
        (None, Some(allow)) => allow,
        (None, None) => {
            return Err(ApiError::invalid_input(
                "missing permission decision: expected 'decision' ('allow'|'deny') or 'allow'",
            ));
        }
    };

    let decision = PermissionDecision {
        option_id: req.option_id,
        allow,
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

#[derive(Debug, Deserialize)]
struct ListEventsQuery {
    #[serde(default)]
    after_seq: u64,
    #[serde(default)]
    limit: Option<usize>,
    #[serde(default)]
    include_raw: bool,
}

#[derive(Debug, Serialize)]
struct EventsResponse {
    events: Vec<Event>,
}

async fn list_events_handler(
    State(state): State<Arc<AppState>>,
    Path(id): Path<String>,
    query: Result<Query<ListEventsQuery>, QueryRejection>,
) -> Result<Json<EventsResponse>, ApiError> {
    let query = parse_query(query)?;
    let limit = query.limit.unwrap_or(200).clamp(1, 1000);
    let events = state
        .manager
        .list_events(&id, query.after_seq, limit, query.include_raw)
        .await?;
    Ok(Json(EventsResponse { events }))
}

#[derive(Debug, Deserialize)]
struct StreamEventsQuery {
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

async fn stream_events_handler(
    State(state): State<Arc<AppState>>,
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
            .interval(Duration::from_secs(15))
            .text("keepalive"),
    ))
}

#[derive(Debug, Deserialize)]
struct DeleteSessionQuery {
    #[serde(default)]
    purge: bool,
}

#[derive(Debug, Serialize)]
struct DeleteSessionResponse {
    stopped: bool,
    purged: bool,
}

async fn delete_session_handler(
    State(state): State<Arc<AppState>>,
    Path(id): Path<String>,
    query: Result<Query<DeleteSessionQuery>, QueryRejection>,
) -> Result<Json<DeleteSessionResponse>, ApiError> {
    let query = parse_query(query)?;
    state
        .manager
        .stop_and_delete_session(&id, query.purge)
        .await?;
    Ok(Json(DeleteSessionResponse {
        stopped: true,
        purged: query.purge,
    }))
}
