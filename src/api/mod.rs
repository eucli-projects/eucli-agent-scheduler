mod plugins;
mod sessions;

use std::sync::Arc;

use axum::body::{Body, Bytes};
use axum::extract::DefaultBodyLimit;
use axum::extract::rejection::{BytesRejection, JsonRejection, QueryRejection};
use axum::extract::{Query, State};
use axum::http::{Request, StatusCode};
use axum::middleware::{self, Next};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post, put};
use axum::{Json, Router};
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};

use crate::auth::{AuthConfig, extract_bearer_token};
use crate::config::ServerConfig;
use crate::manager::SessionManager;
use crate::plugin::host::PluginHost;
use crate::plugin::lifecycle::PluginLifecycleManager;

const MAX_PLUGIN_IMPORT_BODY_BYTES: usize = 210 * 1024 * 1024;
const MIN_PROMPT_BODY_BYTES: usize = 16 * 1024 * 1024;

#[derive(Clone)]
pub struct AppState {
    pub config: ServerConfig,
    pub auth: AuthConfig,
    pub manager: SessionManager,
    pub plugin_host: PluginHost,
    pub lifecycle: Arc<PluginLifecycleManager>,
}

impl std::fmt::Debug for AppState {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("AppState")
            .field("config", &self.config)
            .field("manager", &self.manager)
            .finish_non_exhaustive()
    }
}

impl AppState {
    pub fn new(
        config: ServerConfig,
        auth: AuthConfig,
        manager: SessionManager,
        plugin_host: PluginHost,
        lifecycle: Arc<PluginLifecycleManager>,
    ) -> Self {
        Self {
            config,
            auth,
            manager,
            plugin_host,
            lifecycle,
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
    pub installed_plugins: usize,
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
    let prompt_limit = state
        .config
        .max_attachment_bytes
        .saturating_mul(2)
        .max(MIN_PROMPT_BODY_BYTES);

    let import_route = Router::new()
        .route("/plugins/import", post(plugins::import_plugin_handler))
        .layer(DefaultBodyLimit::max(MAX_PLUGIN_IMPORT_BODY_BYTES));

    let prompt_routes = Router::new()
        .route(
            "/sessions/{id}/prompts",
            post(sessions::send_prompt_handler),
        )
        .route(
            "/sessions/{id}/steer",
            post(sessions::steer_session_handler),
        )
        .layer(DefaultBodyLimit::max(prompt_limit));

    let v1_routes = Router::new()
        .route("/plugins", get(plugins::list_plugins_handler))
        .merge(import_route)
        .route(
            "/plugins/{id}",
            get(plugins::get_plugin_handler).delete(plugins::delete_plugin_handler),
        )
        .route("/plugins/{id}/enable", put(plugins::enable_plugin_handler))
        .route(
            "/plugins/{id}/disable",
            put(plugins::disable_plugin_handler),
        )
        .route("/plugins/{id}/config", put(plugins::update_config_handler))
        .route(
            "/plugins/{id}/install",
            post(plugins::install_plugin_handler),
        )
        .route("/plugins/{id}/update", post(plugins::update_plugin_handler))
        .route("/plugins/{id}/cancel", post(plugins::cancel_plugin_handler))
        .route(
            "/plugins/{id}/install-state",
            get(plugins::install_state_handler),
        )
        .route("/store/plugins", get(plugins::list_store_plugins_handler))
        .route(
            "/sessions",
            post(sessions::create_session_handler).get(sessions::list_sessions_handler),
        )
        .route(
            "/sessions/{id}",
            get(sessions::get_session_handler).delete(sessions::delete_session_handler),
        )
        .route(
            "/sessions/{id}/resume",
            post(sessions::resume_session_handler),
        )
        .merge(prompt_routes)
        .route(
            "/sessions/{id}/cancel",
            post(sessions::cancel_session_handler),
        )
        .route(
            "/sessions/{id}/permissions/{req_id}",
            post(sessions::answer_permission_handler),
        )
        .route(
            "/sessions/{id}/elicitations/{req_id}",
            post(sessions::answer_elicitation_handler),
        )
        .route("/sessions/{id}/events", get(sessions::list_events_handler))
        .route(
            "/sessions/{id}/stream",
            get(sessions::stream_events_handler),
        )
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

pub(crate) fn parse_json<T>(res: Result<Json<T>, JsonRejection>) -> Result<T, ApiError> {
    res.map(|Json(val)| val)
        .map_err(|err| ApiError::invalid_input(err.body_text()))
}

pub(crate) fn parse_query<T>(res: Result<Query<T>, QueryRejection>) -> Result<T, ApiError> {
    res.map(|Query(val)| val)
        .map_err(|err| ApiError::invalid_input(err.body_text()))
}

pub(crate) fn parse_bytes(
    res: Result<Bytes, BytesRejection>,
    too_large_code: &'static str,
) -> Result<Bytes, ApiError> {
    res.map_err(|err| {
        if err.status() == StatusCode::PAYLOAD_TOO_LARGE {
            ApiError::new(
                StatusCode::PAYLOAD_TOO_LARGE,
                too_large_code,
                err.body_text(),
            )
        } else {
            ApiError::invalid_input(err.body_text())
        }
    })
}

pub(crate) fn parse_optional_json<T: DeserializeOwned + Default>(
    res: Result<Bytes, BytesRejection>,
) -> Result<T, ApiError> {
    let bytes = parse_bytes(res, "payload_too_large")?;
    if bytes.iter().all(u8::is_ascii_whitespace) {
        return Ok(T::default());
    }
    serde_json::from_slice(&bytes)
        .map_err(|err| ApiError::invalid_input(format!("invalid JSON body: {err}")))
}

async fn health_handler(State(state): State<Arc<AppState>>) -> Json<HealthResponse> {
    Json(HealthResponse {
        status: "ok",
        service: "eucli-agent-scheduler",
        version: env!("CARGO_PKG_VERSION"),
        instance_suffix: state.config.instance_suffix.clone(),
        active_sessions: state.manager.active_count(),
        installed_plugins: state.plugin_host.list_plugins().len(),
    })
}
