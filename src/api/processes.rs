//! Process management endpoints

use super::error::AppError;
use super::state::AppState;
use axum::{
    extract::{Path, Query, State},
    Json,
};
use crate::process::ClaudeProcess;
use serde::{Deserialize, Serialize};
use std::sync::Arc;
use uuid::Uuid;

/// Query parameters for listing processes
#[derive(Debug, Deserialize)]
pub struct ListQuery {
    pub limit: Option<u32>,
}

/// List recent processes
pub async fn list_processes(
    State(state): State<Arc<AppState>>,
    Query(query): Query<ListQuery>,
) -> Result<Json<Vec<ClaudeProcess>>, AppError> {
    let limit = query.limit.unwrap_or(50);
    let processes = state
        .manager
        .list_recent(limit)
        .await
        .map_err(|e| AppError::Internal(e.to_string()))?;

    Ok(Json(processes))
}

/// List currently active processes
pub async fn list_active_processes(State(state): State<Arc<AppState>>) -> Json<Vec<ClaudeProcess>> {
    Json(state.manager.list_active().await)
}

/// Get a specific process by ID
pub async fn get_process(
    State(state): State<Arc<AppState>>,
    Path(id): Path<String>,
) -> Result<Json<ClaudeProcess>, AppError> {
    let id = Uuid::parse_str(&id).map_err(|_| AppError::BadRequest("Invalid UUID".into()))?;

    let process = state
        .manager
        .get(id)
        .await
        .map_err(|e| AppError::Internal(e.to_string()))?
        .ok_or_else(|| AppError::NotFound("Process not found".into()))?;

    Ok(Json(process))
}

/// Kill a running process
pub async fn kill_process(
    State(state): State<Arc<AppState>>,
    Path(id): Path<String>,
) -> Result<Json<KillResponse>, AppError> {
    let id = Uuid::parse_str(&id).map_err(|_| AppError::BadRequest("Invalid UUID".into()))?;

    let killed = state
        .manager
        .kill(id)
        .await
        .map_err(|e| AppError::Internal(e.to_string()))?;

    Ok(Json(KillResponse { killed }))
}

#[derive(Serialize)]
pub struct KillResponse {
    pub killed: bool,
}
