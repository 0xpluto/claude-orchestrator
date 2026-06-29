//! Health and status endpoints

use super::error::AppError;
use super::state::AppState;
use axum::{
    extract::State,
    Json,
};
use serde::Serialize;
use std::sync::Arc;

/// Simple health check
pub async fn health_check() -> Json<HealthResponse> {
    Json(HealthResponse {
        status: "ok".into(),
        version: env!("CARGO_PKG_VERSION").into(),
    })
}

#[derive(Serialize)]
pub struct HealthResponse {
    pub status: String,
    pub version: String,
}

/// Full system status (enhanced health)
pub async fn full_status(State(state): State<Arc<AppState>>) -> Result<Json<SystemStatus>, AppError> {
    let metrics = state
        .manager
        .store()
        .get_usage_metrics()
        .await
        .map_err(|e| AppError::Internal(e.to_string()))?;

    let active_processes = state.manager.list_active().await;
    let prompt_count = state.prompts.count().await;

    Ok(Json(SystemStatus {
        status: "ok".into(),
        version: env!("CARGO_PKG_VERSION").into(),
        uptime_info: UptimeInfo {
            started_at: None,
        },
        processes: ProcessStats {
            active: active_processes.len(),
            total: metrics.total_processes as usize,
            completed: metrics.completed_processes as usize,
            failed: metrics.failed_processes as usize,
        },
        usage: UsageStats {
            tokens_today: metrics.tokens_today,
            tokens_this_week: metrics.tokens_this_week,
            cost_today_usd: metrics.cost_today_usd,
            cost_this_week_usd: metrics.cost_this_week_usd,
        },
        prompts: PromptStats {
            loaded: prompt_count,
            directory: state.prompts.prompts_dir().display().to_string(),
        },
        active_processes: active_processes
            .into_iter()
            .map(|p| ActiveProcessInfo {
                id: p.id,
                task_type: p.task_type,
                started_at: p.started_at,
                pid: p.pid,
            })
            .collect(),
    }))
}

#[derive(Serialize)]
pub struct SystemStatus {
    pub status: String,
    pub version: String,
    pub uptime_info: UptimeInfo,
    pub processes: ProcessStats,
    pub usage: UsageStats,
    pub prompts: PromptStats,
    pub active_processes: Vec<ActiveProcessInfo>,
}

#[derive(Serialize)]
pub struct UptimeInfo {
    pub started_at: Option<chrono::DateTime<chrono::Utc>>,
}

#[derive(Serialize)]
pub struct ProcessStats {
    pub active: usize,
    pub total: usize,
    pub completed: usize,
    pub failed: usize,
}

#[derive(Serialize)]
pub struct UsageStats {
    pub tokens_today: u64,
    pub tokens_this_week: u64,
    pub cost_today_usd: f64,
    pub cost_this_week_usd: f64,
}

#[derive(Serialize)]
pub struct PromptStats {
    pub loaded: usize,
    pub directory: String,
}

#[derive(Serialize)]
pub struct ActiveProcessInfo {
    pub id: uuid::Uuid,
    pub task_type: String,
    pub started_at: Option<chrono::DateTime<chrono::Utc>>,
    pub pid: Option<u32>,
}

// NOTE: The /secret endpoint has been removed for security reasons.
// The orchestrator secret is now internal-only and not exposed via API.
// Authentication is handled via ORCHESTRATOR_AUTH_TOKEN env var instead.
