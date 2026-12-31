use std::sync::Arc;

use axum::extract::rejection::JsonRejection;
use axum::extract::{Path, State};
use axum::{Extension, Json};
use serde::{Deserialize, Serialize};

use crate::auth::CallerIdentity;
use crate::plugin::process_registry::RunningProcessesReport;

use super::{ApiError, AppState, parse_json, require_manage_plugins};

pub(super) async fn list_processes_handler(
    State(state): State<Arc<AppState>>,
    Extension(caller): Extension<CallerIdentity>,
) -> Json<RunningProcessesReport> {
    let report = state.manager.list_running_processes();
    if caller.can_manage_plugins() {
        return Json(report);
    }
    let filtered = report
        .plugins
        .into_iter()
        .filter(|group| caller.can_use_plugin(&group.plugin_id))
        .collect();
    Json(RunningProcessesReport::from_groups(filtered))
}

#[derive(Debug, Serialize)]
pub(super) struct StopPluginResponse {
    stopped: bool,
    plugin_id: String,
    closed_session_ids: Vec<String>,
}

pub(super) async fn stop_plugin_handler(
    State(state): State<Arc<AppState>>,
    Extension(caller): Extension<CallerIdentity>,
    Path(id): Path<String>,
) -> Result<Json<StopPluginResponse>, ApiError> {
    require_manage_plugins(&caller)?;
    let closed_session_ids = state.manager.stop_plugin_host(&id).await?;
    Ok(Json(StopPluginResponse {
        stopped: true,
        plugin_id: id,
        closed_session_ids,
    }))
}

#[derive(Debug, Deserialize)]
pub(super) struct StopManagedProcessRequest {
    process_id: String,
}

#[derive(Debug, Serialize)]
pub(super) struct StopManagedProcessResponse {
    stopped: bool,
    plugin_id: String,
    process_id: String,
}

pub(super) async fn stop_managed_process_handler(
    State(state): State<Arc<AppState>>,
    Extension(caller): Extension<CallerIdentity>,
    Path(id): Path<String>,
    body: Result<Json<StopManagedProcessRequest>, JsonRejection>,
) -> Result<Json<StopManagedProcessResponse>, ApiError> {
    require_manage_plugins(&caller)?;
    let req = parse_json(body)?;
    let process_id = req.process_id.trim();
    if process_id.is_empty() {
        return Err(ApiError::invalid_input("process_id must not be empty"));
    }
    let stopped = state.manager.stop_managed_process(&id, process_id).await?;
    Ok(Json(StopManagedProcessResponse {
        stopped,
        plugin_id: id,
        process_id: process_id.to_string(),
    }))
}
