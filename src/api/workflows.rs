use std::sync::Arc;
use std::time::Duration;

use axum::extract::rejection::{JsonRejection, QueryRejection};
use axum::extract::{Path, Query, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::sse::{Event as SseEvent, KeepAlive, Sse};
use axum::{BoxError, Extension, Json};
use futures_util::{Stream, StreamExt};
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::auth::CallerIdentity;
use crate::workflow::{
    PatchWorkflowRequest, WorkflowDefinition, WorkflowError, WorkflowInput, WorkflowRunDetail,
    WorkflowRunRecord, WorkflowValidationReport,
};

use super::{ApiError, AppState, parse_json, parse_query, require_session_scope};

const WORKFLOW_SSE_KEEPALIVE_INTERVAL: Duration = Duration::from_secs(15);

impl From<WorkflowError> for ApiError {
    fn from(err: WorkflowError) -> Self {
        use WorkflowError as E;
        match err {
            E::NotFound(msg) | E::RunNotFound(msg) => {
                Self::new(StatusCode::NOT_FOUND, "not_found", msg)
            }
            E::Forbidden(msg) => Self::forbidden(msg),
            E::InvalidInput(msg) => Self::invalid_input(msg),
            E::Conflict(msg) => Self::new(StatusCode::CONFLICT, "conflict", msg),
            E::ValidationFailed(report) => {
                let status = if report.has_plugin_forbidden() {
                    StatusCode::FORBIDDEN
                } else {
                    StatusCode::BAD_REQUEST
                };
                let code = if report.has_plugin_forbidden() {
                    "forbidden"
                } else {
                    "workflow_validation_failed"
                };
                let summary = format!(
                    "workflow validation failed with {} error(s): {}",
                    report.errors.len(),
                    report
                        .errors
                        .first()
                        .map(|e| e.message.as_str())
                        .unwrap_or("invalid workflow")
                );
                let errors: Vec<Value> = report
                    .errors
                    .into_iter()
                    .filter_map(|item| serde_json::to_value(item).ok())
                    .collect();
                Self::with_errors(status, code, summary, errors)
            }
            E::Store(store_err) => Self::from(store_err),
            E::Internal(msg) => Self::new(StatusCode::INTERNAL_SERVER_ERROR, "internal_error", msg),
        }
    }
}

#[derive(Debug, Serialize)]
pub(super) struct WorkflowResponse {
    workflow: WorkflowDefinition,
}

#[derive(Debug, Serialize)]
pub(super) struct WorkflowsListResponse {
    workflows: Vec<WorkflowDefinition>,
}

#[derive(Debug, Serialize)]
pub(super) struct DeleteWorkflowResponse {
    deleted: bool,
    workflow_id: String,
}

#[derive(Debug, Serialize)]
pub(super) struct WorkflowRunsListResponse {
    runs: Vec<WorkflowRunRecord>,
}

#[derive(Debug, Serialize)]
pub(super) struct CancelWorkflowRunResponse {
    cancelled: bool,
    run: WorkflowRunRecord,
}

pub(super) async fn create_workflow_handler(
    State(state): State<Arc<AppState>>,
    Extension(caller): Extension<CallerIdentity>,
    body: Result<Json<WorkflowInput>, JsonRejection>,
) -> Result<(StatusCode, Json<WorkflowResponse>), ApiError> {
    require_session_scope(&caller)?;
    let input = parse_json(body)?;
    let workflow = state.workflows.create_workflow(&caller, input)?;
    Ok((StatusCode::CREATED, Json(WorkflowResponse { workflow })))
}

pub(super) async fn list_workflows_handler(
    State(state): State<Arc<AppState>>,
    Extension(caller): Extension<CallerIdentity>,
) -> Result<Json<WorkflowsListResponse>, ApiError> {
    require_session_scope(&caller)?;
    let workflows = state.workflows.list_workflows(&caller)?;
    Ok(Json(WorkflowsListResponse { workflows }))
}

pub(super) async fn get_workflow_handler(
    State(state): State<Arc<AppState>>,
    Extension(caller): Extension<CallerIdentity>,
    Path(id): Path<String>,
) -> Result<Json<WorkflowResponse>, ApiError> {
    require_session_scope(&caller)?;
    let workflow = state.workflows.get_workflow(&caller, &id)?;
    Ok(Json(WorkflowResponse { workflow }))
}

pub(super) async fn replace_workflow_handler(
    State(state): State<Arc<AppState>>,
    Extension(caller): Extension<CallerIdentity>,
    Path(id): Path<String>,
    body: Result<Json<WorkflowInput>, JsonRejection>,
) -> Result<Json<WorkflowResponse>, ApiError> {
    require_session_scope(&caller)?;
    let input = parse_json(body)?;
    let workflow = state.workflows.replace_workflow(&caller, &id, input)?;
    Ok(Json(WorkflowResponse { workflow }))
}

pub(super) async fn patch_workflow_handler(
    State(state): State<Arc<AppState>>,
    Extension(caller): Extension<CallerIdentity>,
    Path(id): Path<String>,
    body: Result<Json<PatchWorkflowRequest>, JsonRejection>,
) -> Result<Json<WorkflowResponse>, ApiError> {
    require_session_scope(&caller)?;
    let patch = parse_json(body)?;
    let workflow = state.workflows.patch_workflow(&caller, &id, patch)?;
    Ok(Json(WorkflowResponse { workflow }))
}

pub(super) async fn delete_workflow_handler(
    State(state): State<Arc<AppState>>,
    Extension(caller): Extension<CallerIdentity>,
    Path(id): Path<String>,
) -> Result<Json<DeleteWorkflowResponse>, ApiError> {
    require_session_scope(&caller)?;
    state.workflows.delete_workflow(&caller, &id).await?;
    Ok(Json(DeleteWorkflowResponse {
        deleted: true,
        workflow_id: id,
    }))
}

pub(super) async fn validate_workflow_handler(
    State(state): State<Arc<AppState>>,
    Extension(caller): Extension<CallerIdentity>,
    Path(id): Path<String>,
) -> Result<Json<WorkflowValidationReport>, ApiError> {
    require_session_scope(&caller)?;
    let report = state.workflows.validate_workflow(&caller, &id)?;
    Ok(Json(report))
}

pub(super) async fn start_workflow_run_handler(
    State(state): State<Arc<AppState>>,
    Extension(caller): Extension<CallerIdentity>,
    Path(id): Path<String>,
) -> Result<(StatusCode, Json<WorkflowRunDetail>), ApiError> {
    require_session_scope(&caller)?;
    let detail = state.workflows.start_run(&caller, &id)?;
    Ok((StatusCode::CREATED, Json(detail)))
}

pub(super) async fn list_workflow_runs_handler(
    State(state): State<Arc<AppState>>,
    Extension(caller): Extension<CallerIdentity>,
    Path(id): Path<String>,
) -> Result<Json<WorkflowRunsListResponse>, ApiError> {
    require_session_scope(&caller)?;
    let runs = state.workflows.list_runs(&caller, &id)?;
    Ok(Json(WorkflowRunsListResponse { runs }))
}

pub(super) async fn get_workflow_run_handler(
    State(state): State<Arc<AppState>>,
    Extension(caller): Extension<CallerIdentity>,
    Path(run_id): Path<String>,
) -> Result<Json<WorkflowRunDetail>, ApiError> {
    require_session_scope(&caller)?;
    let detail = state.workflows.get_run(&caller, &run_id)?;
    Ok(Json(detail))
}

pub(super) async fn cancel_workflow_run_handler(
    State(state): State<Arc<AppState>>,
    Extension(caller): Extension<CallerIdentity>,
    Path(run_id): Path<String>,
) -> Result<Json<CancelWorkflowRunResponse>, ApiError> {
    require_session_scope(&caller)?;
    let run = state.workflows.cancel_run(&caller, &run_id).await?;
    Ok(Json(CancelWorkflowRunResponse {
        cancelled: true,
        run,
    }))
}

#[derive(Debug, Deserialize)]
pub(super) struct StreamWorkflowRunQuery {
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

pub(super) async fn stream_workflow_run_handler(
    State(state): State<Arc<AppState>>,
    Extension(caller): Extension<CallerIdentity>,
    Path(run_id): Path<String>,
    headers: HeaderMap,
    query: Result<Query<StreamWorkflowRunQuery>, QueryRejection>,
) -> Result<Sse<impl Stream<Item = Result<SseEvent, BoxError>>>, ApiError> {
    require_session_scope(&caller)?;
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
    let subscription = state
        .workflows
        .subscribe_run_events(&caller, &run_id, after_seq)?;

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
            .interval(WORKFLOW_SSE_KEEPALIVE_INTERVAL)
            .text("keepalive"),
    ))
}
