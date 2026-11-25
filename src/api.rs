use std::sync::Arc;

use axum::{Json, Router, extract::State, routing::get};
use serde::Serialize;

use crate::config::ServerConfig;

#[derive(Debug, Clone)]
pub struct AppState {
    pub config: ServerConfig,
}

#[derive(Debug, Serialize, PartialEq, Eq)]
pub struct HealthResponse {
    pub status: &'static str,
    pub service: &'static str,
    pub version: &'static str,
    pub instance_suffix: Option<String>,
}

pub fn build_router(state: Arc<AppState>) -> Router {
    Router::new()
        .route("/health", get(health_handler))
        .with_state(state)
}

async fn health_handler(State(state): State<Arc<AppState>>) -> Json<HealthResponse> {
    Json(HealthResponse {
        status: "ok",
        service: "eucli-agent-scheduler",
        version: env!("CARGO_PKG_VERSION"),
        instance_suffix: state.config.instance_suffix.clone(),
    })
}
