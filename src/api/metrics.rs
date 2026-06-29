//! Metrics endpoints

use super::error::AppError;
use super::state::AppState;
use axum::{
    extract::{Path, Query, State},
    Json,
};
use crate::metrics::UsageMetrics;
use crate::process::ClaudeProcess;
use crate::store::CostSummary;
use serde::Deserialize;
use std::sync::Arc;

/// Get aggregate metrics
pub async fn get_metrics(State(state): State<Arc<AppState>>) -> Result<Json<UsageMetrics>, AppError> {
    let metrics = state
        .manager
        .store()
        .get_usage_metrics()
        .await
        .map_err(|e| AppError::Internal(e.to_string()))?;

    Ok(Json(metrics))
}

/// Get cost summary with per-domain and per-soldier-type rollups
pub async fn get_cost_summary(
    State(state): State<Arc<AppState>>,
) -> Result<Json<CostSummary>, AppError> {
    let summary = state
        .manager
        .store()
        .get_cost_summary()
        .await
        .map_err(|e| AppError::Internal(e.to_string()))?;

    Ok(Json(summary))
}

/// Query params for task-specific metrics
#[derive(Debug, Deserialize)]
pub struct TaskMetricsQuery {
    pub since_days: Option<u32>,
    pub limit: Option<u32>,
}

/// Get metrics for a specific task type
pub async fn get_metrics_by_task(
    State(state): State<Arc<AppState>>,
    Path(task_type): Path<String>,
    Query(query): Query<TaskMetricsQuery>,
) -> Result<Json<Vec<ClaudeProcess>>, AppError> {
    let since = query
        .since_days
        .map(|days| chrono::Utc::now() - chrono::Duration::days(days as i64));

    let processes = state
        .manager
        .store()
        .get_processes_by_task_type(&task_type, since, query.limit)
        .await
        .map_err(|e| AppError::Internal(e.to_string()))?;

    Ok(Json(processes))
}
