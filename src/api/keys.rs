use std::sync::Arc;

use axum::extract::rejection::JsonRejection;
use axum::extract::{Path, State};
use axum::http::StatusCode;
use axum::{Extension, Json};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::auth::{
    ApiKeyRecord, ApiScope, CallerIdentity, NewApiKeyRecord, generate_client_api_key,
    normalize_allowed_plugins, normalize_scopes,
};

use super::{ApiError, AppState, parse_json, require_manage_keys};

const MAX_KEY_NAME_CHARS: usize = 128;

#[derive(Debug, Deserialize)]
pub(super) struct CreateApiKeyRequest {
    name: String,
    #[serde(default)]
    scopes: Option<Vec<ApiScope>>,
    #[serde(default)]
    allowed_plugins: Option<Vec<String>>,
}

#[derive(Debug, Serialize)]
pub(super) struct CreateApiKeyResponse {
    /// One-time plaintext secret key. Never stored or returned again.
    key: String,
    record: ApiKeyRecord,
}

#[derive(Debug, Serialize)]
pub(super) struct ApiKeyListResponse {
    keys: Vec<ApiKeyRecord>,
}

#[derive(Debug, Serialize)]
pub(super) struct ApiKeyDetailResponse {
    record: ApiKeyRecord,
}

#[derive(Debug, Serialize)]
pub(super) struct RevokeApiKeyResponse {
    revoked: bool,
    record: ApiKeyRecord,
}

pub(super) async fn create_key_handler(
    State(state): State<Arc<AppState>>,
    Extension(caller): Extension<CallerIdentity>,
    body: Result<Json<CreateApiKeyRequest>, JsonRejection>,
) -> Result<(StatusCode, Json<CreateApiKeyResponse>), ApiError> {
    require_manage_keys(&caller)?;
    let req = parse_json(body)?;
    let name = validate_key_name(&req.name)?;
    let scopes = normalize_scopes(req.scopes).map_err(ApiError::invalid_input)?;
    let allowed_plugins =
        normalize_allowed_plugins(req.allowed_plugins).map_err(ApiError::invalid_input)?;

    let generated = generate_client_api_key().map_err(|err| {
        ApiError::new(
            StatusCode::INTERNAL_SERVER_ERROR,
            "internal_error",
            err.to_string(),
        )
    })?;
    let record = state.store.insert_api_key(&NewApiKeyRecord {
        id: Uuid::new_v4().to_string(),
        key_prefix: generated.key_prefix,
        key_hash: generated.key_hash,
        name,
        scopes,
        allowed_plugins,
    })?;

    Ok((
        StatusCode::CREATED,
        Json(CreateApiKeyResponse {
            key: generated.plaintext,
            record,
        }),
    ))
}

pub(super) async fn list_keys_handler(
    State(state): State<Arc<AppState>>,
    Extension(caller): Extension<CallerIdentity>,
) -> Result<Json<ApiKeyListResponse>, ApiError> {
    require_manage_keys(&caller)?;
    let keys = state.store.list_api_keys()?;
    Ok(Json(ApiKeyListResponse { keys }))
}

pub(super) async fn get_key_handler(
    State(state): State<Arc<AppState>>,
    Extension(caller): Extension<CallerIdentity>,
    Path(id): Path<String>,
) -> Result<Json<ApiKeyDetailResponse>, ApiError> {
    require_manage_keys(&caller)?;
    let record = state.store.get_api_key(&id)?.ok_or_else(|| {
        ApiError::new(
            StatusCode::NOT_FOUND,
            "not_found",
            format!("API key not found: {id}"),
        )
    })?;
    Ok(Json(ApiKeyDetailResponse { record }))
}

pub(super) async fn delete_key_handler(
    State(state): State<Arc<AppState>>,
    Extension(caller): Extension<CallerIdentity>,
    Path(id): Path<String>,
) -> Result<Json<RevokeApiKeyResponse>, ApiError> {
    require_manage_keys(&caller)?;
    let record = state.store.revoke_api_key(&id)?.ok_or_else(|| {
        ApiError::new(
            StatusCode::NOT_FOUND,
            "not_found",
            format!("API key not found: {id}"),
        )
    })?;
    Ok(Json(RevokeApiKeyResponse {
        revoked: true,
        record,
    }))
}

fn validate_key_name(raw: &str) -> Result<String, ApiError> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err(ApiError::invalid_input("key name must not be empty"));
    }
    if trimmed.chars().count() > MAX_KEY_NAME_CHARS {
        return Err(ApiError::invalid_input(format!(
            "key name must not exceed {MAX_KEY_NAME_CHARS} characters"
        )));
    }
    Ok(trimmed.to_string())
}
