mod cors;
mod keys;
mod plugins;
mod processes;
mod sessions;
mod workflows;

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
use serde_json::Value;

use crate::auth::{AuthConfig, CallerIdentity, extract_bearer_token, hash_api_key};
use crate::config::ServerConfig;
use crate::manager::SessionManager;
use crate::plugin::host::PluginHost;
use crate::plugin::lifecycle::PluginLifecycleManager;
use crate::store::{ApiKeyAuthResult, Store};
use crate::workflow::WorkflowEngine;

const MAX_PLUGIN_IMPORT_BODY_BYTES: usize = 210 * 1024 * 1024;
const MIN_PROMPT_BODY_BYTES: usize = 16 * 1024 * 1024;

#[derive(Clone)]
pub struct AppState {
    pub config: ServerConfig,
    pub auth: AuthConfig,
    pub store: Store,
    pub manager: SessionManager,
    pub plugin_host: PluginHost,
    pub lifecycle: Arc<PluginLifecycleManager>,
    pub workflows: WorkflowEngine,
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
        let store = manager.store().clone();
        let workflows = WorkflowEngine::new(store.clone(), manager.clone(), plugin_host.clone());
        Self {
            config,
            auth,
            store,
            manager,
            plugin_host,
            lifecycle,
            workflows,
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
    pub errors: Vec<Value>,
}

impl ApiError {
    pub fn new(status: StatusCode, code: &'static str, message: impl Into<String>) -> Self {
        Self {
            status,
            code,
            message: message.into(),
            errors: Vec::new(),
        }
    }

    pub fn with_errors(
        status: StatusCode,
        code: &'static str,
        message: impl Into<String>,
        errors: Vec<Value>,
    ) -> Self {
        Self {
            status,
            code,
            message: message.into(),
            errors,
        }
    }

    pub fn unauthorized(message: impl Into<String>) -> Self {
        Self::new(StatusCode::UNAUTHORIZED, "unauthorized", message)
    }

    pub fn forbidden(message: impl Into<String>) -> Self {
        Self::new(StatusCode::FORBIDDEN, "forbidden", message)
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
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    errors: Vec<Value>,
}

impl IntoResponse for ApiError {
    fn into_response(self) -> Response {
        (
            self.status,
            Json(ErrorEnvelope {
                error: ErrorDetail {
                    code: self.code,
                    message: self.message,
                    errors: self.errors,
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
        .route(
            "/workflows",
            post(workflows::create_workflow_handler).get(workflows::list_workflows_handler),
        )
        .route(
            "/workflows/{id}",
            get(workflows::get_workflow_handler)
                .put(workflows::replace_workflow_handler)
                .patch(workflows::patch_workflow_handler)
                .delete(workflows::delete_workflow_handler),
        )
        .layer(DefaultBodyLimit::max(prompt_limit));

    let v1_routes = Router::new()
        .route(
            "/keys",
            post(keys::create_key_handler).get(keys::list_keys_handler),
        )
        .route(
            "/keys/{id}",
            get(keys::get_key_handler).delete(keys::delete_key_handler),
        )
        .route("/plugins", get(plugins::list_plugins_handler))
        .route("/processes", get(processes::list_processes_handler))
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
        .route("/plugins/{id}/stop", post(processes::stop_plugin_handler))
        .route(
            "/plugins/{id}/processes/stop",
            post(processes::stop_managed_process_handler),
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
            get(sessions::get_session_handler)
                .patch(sessions::update_session_handler)
                .delete(sessions::delete_session_handler),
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
        .route(
            "/workflows/{id}/validate",
            post(workflows::validate_workflow_handler),
        )
        .route(
            "/workflows/{id}/runs",
            post(workflows::start_workflow_run_handler).get(workflows::list_workflow_runs_handler),
        )
        .route(
            "/workflow-runs/{run_id}",
            get(workflows::get_workflow_run_handler),
        )
        .route(
            "/workflow-runs/{run_id}/cancel",
            post(workflows::cancel_workflow_run_handler),
        )
        .route(
            "/workflow-runs/{run_id}/stream",
            get(workflows::stream_workflow_run_handler),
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
        .layer(middleware::from_fn(cors::cors_middleware))
}

#[derive(Debug, Deserialize)]
struct TokenQuery {
    #[serde(default)]
    token: Option<String>,
}

async fn require_auth(
    State(state): State<Arc<AppState>>,
    mut req: Request<Body>,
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

    let caller = if state.auth.verify_token(token) {
        CallerIdentity::Master
    } else {
        let key_hash = hash_api_key(token);
        match state.store.authenticate_api_key(&key_hash)? {
            ApiKeyAuthResult::Active(record) => CallerIdentity::Client(record.into()),
            ApiKeyAuthResult::Revoked => {
                return Err(ApiError::unauthorized("API key has been revoked"));
            }
            ApiKeyAuthResult::NotFound => {
                return Err(ApiError::unauthorized("invalid bearer token"));
            }
        }
    };

    req.extensions_mut().insert(caller);
    Ok(next.run(req).await)
}

pub(crate) fn require_manage_keys(caller: &CallerIdentity) -> Result<(), ApiError> {
    if caller.can_manage_keys() {
        return Ok(());
    }
    Err(ApiError::forbidden(
        "API key lacks required 'manage_keys' scope",
    ))
}

pub(crate) fn require_manage_plugins(caller: &CallerIdentity) -> Result<(), ApiError> {
    if caller.can_manage_plugins() {
        return Ok(());
    }
    Err(ApiError::forbidden(
        "API key lacks required 'manage_plugins' scope",
    ))
}

pub(crate) fn require_session_scope(caller: &CallerIdentity) -> Result<(), ApiError> {
    if caller.can_create_sessions() {
        return Ok(());
    }
    Err(ApiError::forbidden(
        "API key lacks required 'own_sessions' or 'all_sessions' scope",
    ))
}

pub(crate) fn require_plugin_allowed(
    caller: &CallerIdentity,
    plugin_id: &str,
) -> Result<(), ApiError> {
    if caller.can_use_plugin(plugin_id) {
        return Ok(());
    }
    Err(ApiError::forbidden(format!(
        "API key is not permitted to use plugin '{plugin_id}'"
    )))
}

pub(crate) fn require_resource_access(
    caller: &CallerIdentity,
    owner_key_id: Option<&str>,
    resource_label: &str,
) -> Result<(), ApiError> {
    if caller.can_access_owned(owner_key_id) {
        return Ok(());
    }
    Err(ApiError::forbidden(format!(
        "API key is not permitted to access this {resource_label}"
    )))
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
