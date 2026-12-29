use std::collections::BTreeMap;
use std::sync::Arc;

use axum::body::Bytes;
use axum::extract::rejection::{BytesRejection, JsonRejection, QueryRejection};
use axum::extract::{Path, Query, State};
use axum::http::{HeaderMap, StatusCode, header};
use axum::{Extension, Json};
use base64::Engine;
use base64::engine::general_purpose::STANDARD as BASE64;
use semver::Version;
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::auth::CallerIdentity;
use crate::event::OptionDescriptor;
use crate::plugin::host::{PluginHostError, PluginSummary};
use crate::plugin::lifecycle::{InstallResult, InstallStateSnapshot, LifecycleError};
use crate::plugin::manifest::{
    ManifestError, PluginCurrentRecord, PluginManifest, validate_plugin_id,
};
use crate::plugin::store_index::{
    StoreCatalog, StoreError as StoreIndexError, StorePluginEntry, select_best_version,
};

use super::{
    ApiError, AppState, parse_bytes, parse_json, parse_optional_json, parse_query,
    require_manage_plugins, require_plugin_allowed,
};

impl From<ManifestError> for ApiError {
    fn from(err: ManifestError) -> Self {
        Self::new(StatusCode::BAD_REQUEST, "invalid_manifest", err.to_string())
    }
}

impl From<PluginHostError> for ApiError {
    fn from(err: PluginHostError) -> Self {
        use PluginHostError as E;
        let (status, code) = match &err {
            E::NotFound(_) => (StatusCode::NOT_FOUND, "not_found"),
            E::Disabled(_) | E::Unavailable { .. } => {
                (StatusCode::SERVICE_UNAVAILABLE, "plugin_unavailable")
            }
            E::UnderMaintenance(_) => (StatusCode::CONFLICT, "conflict"),
            E::Manifest { .. } => (StatusCode::BAD_REQUEST, "invalid_input"),
            E::Process(_) => (StatusCode::BAD_GATEWAY, "plugin_process_error"),
            E::Io { .. } | E::Json { .. } => (StatusCode::INTERNAL_SERVER_ERROR, "internal_error"),
        };
        Self::new(status, code, err.to_string())
    }
}

impl From<StoreIndexError> for ApiError {
    fn from(err: StoreIndexError) -> Self {
        use StoreIndexError as E;
        let (status, code) = match &err {
            E::NotConfigured => (StatusCode::SERVICE_UNAVAILABLE, "store_not_configured"),
            E::PluginNotFound(_) | E::VersionNotFound(_, _) => (StatusCode::NOT_FOUND, "not_found"),
            E::InvalidUrl { .. } | E::DisallowedHost { .. } | E::InsecureUrl { .. } => {
                (StatusCode::BAD_REQUEST, "invalid_store_url")
            }
            E::UnsupportedProtocolVersion { .. }
            | E::IncompatibleVersion { .. }
            | E::NoMatchingArtifact(..)
            | E::NoCompatibleVersion(..) => {
                (StatusCode::UNPROCESSABLE_ENTITY, "incompatible_plugin")
            }
            E::SizeExceeded { .. } | E::SizeMismatch { .. } | E::Sha256Mismatch { .. } => (
                StatusCode::UNPROCESSABLE_ENTITY,
                "artifact_verification_failed",
            ),
            E::InvalidCatalog(_)
            | E::HttpTransport { .. }
            | E::HttpStatus { .. }
            | E::IdleTimeout { .. } => (StatusCode::BAD_GATEWAY, "store_unavailable"),
            E::Cancelled => (StatusCode::CONFLICT, "cancelled"),
            E::Io(..) => (StatusCode::INTERNAL_SERVER_ERROR, "internal_error"),
        };
        Self::new(status, code, err.to_string())
    }
}

impl From<LifecycleError> for ApiError {
    fn from(err: LifecycleError) -> Self {
        use LifecycleError as E;
        if let E::Store(store_err) = err {
            return Self::from(store_err);
        }
        let (status, code) = match &err {
            E::Manifest(_) => (StatusCode::BAD_REQUEST, "invalid_manifest"),
            E::Conflict { .. } => (StatusCode::CONFLICT, "conflict"),
            E::NotInstalled(_) => (StatusCode::NOT_FOUND, "not_found"),
            E::AlreadyUpToDate(_, _) => (StatusCode::CONFLICT, "already_up_to_date"),
            E::PluginIdMismatch { .. }
            | E::VersionMismatch { .. }
            | E::ArchiveTooManyEntries(_, _)
            | E::UnsafeArchiveEntry { .. }
            | E::InvalidArchive(_) => (StatusCode::BAD_REQUEST, "invalid_archive"),
            E::ArchiveTooLarge(_, _) => (StatusCode::PAYLOAD_TOO_LARGE, "archive_too_large"),
            E::HookFailed { .. } => (StatusCode::UNPROCESSABLE_ENTITY, "activation_failed"),
            E::RefreshRollbackFailed(..) => (StatusCode::INTERNAL_SERVER_ERROR, "rollback_failed"),
            E::Cancelled(_) => (StatusCode::CONFLICT, "cancelled"),
            E::CorruptState(..) => (StatusCode::INTERNAL_SERVER_ERROR, "corrupt_state"),
            E::Store(_) | E::Io(..) => (StatusCode::INTERNAL_SERVER_ERROR, "internal_error"),
        };
        Self::new(status, code, err.to_string())
    }
}

#[derive(Debug, Serialize)]
pub(super) struct PluginsListResponse {
    plugins: Vec<PluginSummary>,
}

pub(super) async fn list_plugins_handler(
    State(state): State<Arc<AppState>>,
    Extension(caller): Extension<CallerIdentity>,
) -> Json<PluginsListResponse> {
    let mut plugins = state.plugin_host.list_plugins();
    if !caller.can_manage_plugins() {
        plugins.retain(|plugin| caller.can_use_plugin(&plugin.id));
    }
    Json(PluginsListResponse { plugins })
}

#[derive(Debug, Deserialize)]
pub(super) struct GetPluginQuery {
    #[serde(default)]
    probe_options: bool,
    #[serde(default)]
    cwd: Option<String>,
}

#[derive(Debug, Serialize)]
pub(super) struct PluginDetailResponse {
    plugin: PluginSummary,
    options: Vec<OptionDescriptor>,
}

pub(super) async fn get_plugin_handler(
    State(state): State<Arc<AppState>>,
    Extension(caller): Extension<CallerIdentity>,
    Path(id): Path<String>,
    query: Result<Query<GetPluginQuery>, QueryRejection>,
) -> Result<Json<PluginDetailResponse>, ApiError> {
    let query = parse_query(query)?;
    if !caller.can_manage_plugins() {
        require_plugin_allowed(&caller, &id)?;
    }
    let existing = state
        .plugin_host
        .get_plugin(&id)
        .ok_or_else(|| PluginHostError::NotFound(id.clone()))?;

    if query.probe_options {
        let options = state
            .plugin_host
            .probe_plugin_options(&id, query.cwd)
            .await?;
        let plugin = state
            .plugin_host
            .get_plugin(&id)
            .ok_or_else(|| PluginHostError::NotFound(id.clone()))?;
        return Ok(Json(PluginDetailResponse { plugin, options }));
    }

    let options = existing.options.clone();
    Ok(Json(PluginDetailResponse {
        plugin: existing,
        options,
    }))
}

#[derive(Debug, Serialize)]
pub(super) struct PluginResponse {
    plugin: PluginSummary,
}

pub(super) async fn enable_plugin_handler(
    State(state): State<Arc<AppState>>,
    Extension(caller): Extension<CallerIdentity>,
    Path(id): Path<String>,
) -> Result<Json<PluginResponse>, ApiError> {
    require_manage_plugins(&caller)?;
    let plugin = state.plugin_host.set_enabled(&id, true).await?;
    Ok(Json(PluginResponse { plugin }))
}

pub(super) async fn disable_plugin_handler(
    State(state): State<Arc<AppState>>,
    Extension(caller): Extension<CallerIdentity>,
    Path(id): Path<String>,
) -> Result<Json<PluginResponse>, ApiError> {
    require_manage_plugins(&caller)?;
    if state.plugin_host.get_plugin(&id).is_none() {
        return Err(PluginHostError::NotFound(id).into());
    }
    state.manager.drain_sessions_for_plugin(&id).await?;
    let plugin = state.plugin_host.set_enabled(&id, false).await?;
    Ok(Json(PluginResponse { plugin }))
}

#[derive(Debug, Deserialize)]
pub(super) struct UpdatePluginConfigRequest {
    config: BTreeMap<String, Value>,
}

pub(super) async fn update_config_handler(
    State(state): State<Arc<AppState>>,
    Extension(caller): Extension<CallerIdentity>,
    Path(id): Path<String>,
    body: Result<Json<UpdatePluginConfigRequest>, JsonRejection>,
) -> Result<Json<PluginResponse>, ApiError> {
    require_manage_plugins(&caller)?;
    let req = parse_json(body)?;
    let plugin = state
        .plugin_host
        .update_user_config(&id, req.config)
        .await?;
    Ok(Json(PluginResponse { plugin }))
}

#[derive(Debug, Deserialize)]
struct ImportPluginJsonRequest {
    zip_base64: String,
}

#[derive(Debug, Serialize)]
pub(super) struct InstallResultDto {
    plugin_id: String,
    version: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    previous_version: Option<String>,
    current: PluginCurrentRecord,
    manifest: PluginManifest,
    state: InstallStateSnapshot,
}

impl From<InstallResult> for InstallResultDto {
    fn from(value: InstallResult) -> Self {
        Self {
            plugin_id: value.plugin_id,
            version: value.version,
            previous_version: value.previous_version,
            current: value.current,
            manifest: value.manifest,
            state: value.state,
        }
    }
}

#[derive(Debug, Serialize)]
pub(super) struct PluginInstallResponse {
    result: InstallResultDto,
    plugin: PluginSummary,
}

pub(super) async fn import_plugin_handler(
    State(state): State<Arc<AppState>>,
    Extension(caller): Extension<CallerIdentity>,
    headers: HeaderMap,
    body: Result<Bytes, BytesRejection>,
) -> Result<Json<PluginInstallResponse>, ApiError> {
    require_manage_plugins(&caller)?;
    let raw = parse_bytes(body, "archive_too_large")?;
    let zip_bytes = extract_import_zip_bytes(&headers, raw)?;
    let result = state.lifecycle.import_zip_bytes(&zip_bytes).await?;
    let plugin = state
        .plugin_host
        .get_plugin(&result.plugin_id)
        .ok_or_else(|| PluginHostError::NotFound(result.plugin_id.clone()))?;
    Ok(Json(PluginInstallResponse {
        result: InstallResultDto::from(result),
        plugin,
    }))
}

fn extract_import_zip_bytes(headers: &HeaderMap, body: Bytes) -> Result<Vec<u8>, ApiError> {
    let content_type = headers
        .get(header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .map(|s| {
            s.split(';')
                .next()
                .unwrap_or("")
                .trim()
                .to_ascii_lowercase()
        })
        .unwrap_or_default();

    if content_type == "application/json" {
        let req: ImportPluginJsonRequest = serde_json::from_slice(&body)
            .map_err(|err| ApiError::invalid_input(format!("invalid JSON body: {err}")))?;
        let trimmed = req.zip_base64.trim();
        if trimmed.is_empty() {
            return Err(ApiError::invalid_input("zip_base64 must not be empty"));
        }
        return BASE64
            .decode(trimmed)
            .map_err(|err| ApiError::invalid_input(format!("invalid zip_base64: {err}")));
    }

    if content_type.is_empty()
        || content_type == "application/zip"
        || content_type == "application/octet-stream"
    {
        if body.is_empty() {
            return Err(ApiError::invalid_input(
                "plugin archive body must not be empty",
            ));
        }
        return Ok(body.to_vec());
    }

    Err(ApiError::new(
        StatusCode::UNSUPPORTED_MEDIA_TYPE,
        "unsupported_media_type",
        format!(
            "unsupported Content-Type '{content_type}': expected application/zip, application/octet-stream, or application/json"
        ),
    ))
}

#[derive(Debug, Default, Deserialize)]
struct StoreVersionRequest {
    #[serde(default)]
    version: Option<String>,
}

fn normalize_optional_version(version: Option<String>) -> Result<Option<String>, ApiError> {
    match version {
        None => Ok(None),
        Some(raw) => {
            let trimmed = raw.trim();
            if trimmed.is_empty() {
                return Err(ApiError::invalid_input("version must not be empty"));
            }
            Ok(Some(trimmed.to_string()))
        }
    }
}

pub(super) async fn install_plugin_handler(
    State(state): State<Arc<AppState>>,
    Extension(caller): Extension<CallerIdentity>,
    Path(id): Path<String>,
    body: Result<Bytes, BytesRejection>,
) -> Result<Json<PluginInstallResponse>, ApiError> {
    require_manage_plugins(&caller)?;
    let req: StoreVersionRequest = parse_optional_json(body)?;
    let version = normalize_optional_version(req.version)?;
    let result = state
        .lifecycle
        .install_from_store(&id, version.as_deref())
        .await?;
    let plugin = state
        .plugin_host
        .get_plugin(&result.plugin_id)
        .ok_or_else(|| PluginHostError::NotFound(result.plugin_id.clone()))?;
    Ok(Json(PluginInstallResponse {
        result: InstallResultDto::from(result),
        plugin,
    }))
}

pub(super) async fn update_plugin_handler(
    State(state): State<Arc<AppState>>,
    Extension(caller): Extension<CallerIdentity>,
    Path(id): Path<String>,
    body: Result<Bytes, BytesRejection>,
) -> Result<Json<PluginInstallResponse>, ApiError> {
    require_manage_plugins(&caller)?;
    let req: StoreVersionRequest = parse_optional_json(body)?;
    let version = normalize_optional_version(req.version)?;
    let result = state
        .lifecycle
        .update_from_store(&id, version.as_deref())
        .await?;
    let plugin = state
        .plugin_host
        .get_plugin(&result.plugin_id)
        .ok_or_else(|| PluginHostError::NotFound(result.plugin_id.clone()))?;
    Ok(Json(PluginInstallResponse {
        result: InstallResultDto::from(result),
        plugin,
    }))
}

#[derive(Debug, Serialize)]
pub(super) struct InstallStateResponse {
    install_state: InstallStateSnapshot,
}

pub(super) async fn cancel_plugin_handler(
    State(state): State<Arc<AppState>>,
    Extension(caller): Extension<CallerIdentity>,
    Path(id): Path<String>,
) -> Result<Json<InstallStateResponse>, ApiError> {
    require_manage_plugins(&caller)?;
    let install_state = state.lifecycle.cancel_operation(&id)?;
    Ok(Json(InstallStateResponse { install_state }))
}

pub(super) async fn install_state_handler(
    State(state): State<Arc<AppState>>,
    Extension(caller): Extension<CallerIdentity>,
    Path(id): Path<String>,
) -> Result<Json<InstallStateResponse>, ApiError> {
    require_manage_plugins(&caller)?;
    validate_plugin_id(&id)?;
    let install_state = state.lifecycle.install_state(&id);
    Ok(Json(InstallStateResponse { install_state }))
}

#[derive(Debug, Deserialize)]
pub(super) struct DeletePluginQuery {
    #[serde(default)]
    purge_data: bool,
}

#[derive(Debug, Serialize)]
pub(super) struct DeletePluginResponse {
    removed: bool,
    plugin_id: String,
    purged_data: bool,
}

pub(super) async fn delete_plugin_handler(
    State(state): State<Arc<AppState>>,
    Extension(caller): Extension<CallerIdentity>,
    Path(id): Path<String>,
    query: Result<Query<DeletePluginQuery>, QueryRejection>,
) -> Result<Json<DeletePluginResponse>, ApiError> {
    require_manage_plugins(&caller)?;
    let query = parse_query(query)?;
    validate_plugin_id(&id)?;
    state.manager.drain_sessions_for_plugin(&id).await?;
    state
        .lifecycle
        .uninstall_plugin(&id, query.purge_data)
        .await?;
    Ok(Json(DeletePluginResponse {
        removed: true,
        plugin_id: id,
        purged_data: query.purge_data,
    }))
}

#[derive(Debug, Serialize)]
pub(super) struct EnrichedStorePlugin {
    #[serde(flatten)]
    entry: StorePluginEntry,
    #[serde(skip_serializing_if = "Option::is_none")]
    installed_version: Option<String>,
    update_available: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    compatible_latest_version: Option<String>,
}

#[derive(Debug, Serialize)]
pub(super) struct StorePluginsResponse {
    catalog: StoreCatalog,
    plugins: Vec<EnrichedStorePlugin>,
}

pub(super) async fn list_store_plugins_handler(
    State(state): State<Arc<AppState>>,
    Extension(caller): Extension<CallerIdentity>,
) -> Result<Json<StorePluginsResponse>, ApiError> {
    require_manage_plugins(&caller)?;
    let catalog = state.lifecycle.store_client().fetch_catalog().await?;
    let host_version = state.plugin_host.host_version();
    let plugins = catalog
        .plugins
        .iter()
        .map(|entry| {
            let installed_version = state
                .plugin_host
                .get_plugin(&entry.id)
                .map(|summary| summary.version)
                .filter(|v| !v.is_empty());
            let compatible_latest_version = select_best_version(
                entry,
                host_version,
                std::env::consts::OS,
                std::env::consts::ARCH,
                None,
            )
            .ok()
            .map(|resolved| resolved.version.version.clone());

            let update_available = is_newer_version(
                installed_version.as_deref(),
                compatible_latest_version.as_deref(),
            );

            EnrichedStorePlugin {
                entry: entry.clone(),
                installed_version,
                update_available,
                compatible_latest_version,
            }
        })
        .collect();

    Ok(Json(StorePluginsResponse { catalog, plugins }))
}

fn is_newer_version(installed: Option<&str>, latest: Option<&str>) -> bool {
    match (
        installed.and_then(|v| Version::parse(v).ok()),
        latest.and_then(|v| Version::parse(v).ok()),
    ) {
        (Some(cur), Some(cand)) => cand > cur,
        _ => false,
    }
}
