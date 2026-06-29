//! Loop controller endpoints

use super::error::AppError;
use super::state::AppState;
use axum::{
    extract::State,
    Json,
};
use crate::loop_controller::{CircuitBreakerState, LoopController, LoopStatus};
use serde::{Deserialize, Serialize};
use std::sync::Arc;

/// Helper to get loop controller or return error
pub fn require_loop_controller(state: &AppState) -> Result<&Arc<LoopController>, AppError> {
    state
        .loop_controller
        .as_ref()
        .ok_or_else(|| AppError::BadRequest("Loop controller not enabled. Start orchestrator with --enable-loop".into()))
}

/// Get loop status
pub async fn get_loop_status(State(state): State<Arc<AppState>>) -> Result<Json<LoopStatus>, AppError> {
    let controller = require_loop_controller(&state)?;
    Ok(Json(controller.get_status().await))
}

/// Request to enable/disable loop
#[derive(Debug, Deserialize)]
pub struct LoopControlRequest {
    pub reason: Option<String>,
}

/// Enable the spawning loop
pub async fn enable_loop(
    State(state): State<Arc<AppState>>,
    Json(request): Json<LoopControlRequest>,
) -> Result<Json<LoopStatus>, AppError> {
    let controller = require_loop_controller(&state)?;

    controller.enable(request.reason).await;

    tracing::info!("Loop enabled via API");

    Ok(Json(controller.get_status().await))
}

/// Disable the spawning loop
pub async fn disable_loop(
    State(state): State<Arc<AppState>>,
    Json(request): Json<LoopControlRequest>,
) -> Result<Json<LoopStatus>, AppError> {
    let controller = require_loop_controller(&state)?;

    controller.disable(Some("api".into()), request.reason).await;

    tracing::info!("Loop disabled via API");

    Ok(Json(controller.get_status().await))
}

/// Trigger response for loop cycle
#[derive(Serialize)]
pub struct TriggerLoopResponse {
    pub success: bool,
    pub message: String,
    pub status: LoopStatus,
}

/// Manually trigger a loop cycle (for testing)
///
/// This spawns capo agents in the background and returns immediately.
/// The cycle will be recorded when the spawns complete.
pub async fn trigger_loop_cycle(
    State(state): State<Arc<AppState>>,
) -> Result<Json<TriggerLoopResponse>, AppError> {
    let controller = require_loop_controller(&state)?;

    // Clone what we need for the background task
    let bg_controller = controller.clone();
    let bg_manager = state.manager.clone();
    let bg_prompts = state.prompts.clone();
    let bg_agents = state.agents.clone();
    let bg_boards = state.boards.clone();
    let bg_objectives = state.objectives.clone();
    let bg_worktree = state.worktree.clone();
    let bg_results_dir = state.output.results_dir().to_path_buf();

    // Record cycle start time immediately so dashboard shows it
    controller.record_cycle(None).await;

    // Spawn the cycle in the background
    tokio::spawn(async move {
        let result = crate::loop_controller::run_heartbeat_cycle(
            &bg_controller,
            &bg_manager,
            &bg_prompts,
            &bg_agents,
            bg_boards.as_ref().map(|b| b.as_ref()),
            bg_objectives.as_ref().map(|o| o.as_ref()),
            bg_worktree.as_deref(),
            &bg_results_dir,
        )
        .await;

        match result {
            Ok(spawned) => {
                tracing::info!(spawned = spawned, "Background loop cycle complete");
            }
            Err(e) => {
                tracing::error!(error = %e, "Background loop cycle failed");
            }
        }
    });

    tracing::info!("Manual loop cycle triggered via API (running in background)");

    Ok(Json(TriggerLoopResponse {
        success: true,
        message: "Cycle triggered in background".to_string(),
        status: controller.get_status().await,
    }))
}

/// Get circuit breaker status
pub async fn get_circuit_breaker_status(
    State(state): State<Arc<AppState>>,
) -> Result<Json<CircuitBreakerState>, AppError> {
    let controller = require_loop_controller(&state)?;
    Ok(Json(controller.get_circuit_breaker_status().await))
}

/// Clear mandate dedup cache request
#[derive(Debug, Deserialize)]
pub struct ClearDedupRequest {
    /// Domain to clear (omit to clear all domains)
    pub domain: Option<String>,
}

/// Clear mandate dedup cache response
#[derive(Serialize)]
pub struct ClearDedupResponse {
    pub success: bool,
    pub message: String,
}

/// Clear the mandate dedup cache so mandates are re-assigned next cycle.
/// Use after making board changes that should trigger a fresh capo spawn.
pub async fn clear_dedup_cache(
    State(state): State<Arc<AppState>>,
    Json(request): Json<ClearDedupRequest>,
) -> Result<Json<ClearDedupResponse>, AppError> {
    let controller = require_loop_controller(&state)?;

    controller
        .clear_mandate_cache(request.domain.as_deref())
        .await;

    let message = match request.domain {
        Some(ref d) => format!("Dedup cache cleared for domain: {}", d),
        None => "Dedup cache cleared for all domains".to_string(),
    };

    tracing::info!("{}", message);

    Ok(Json(ClearDedupResponse {
        success: true,
        message,
    }))
}

/// Reset the circuit breaker (requires loop to be disabled first)
pub async fn reset_circuit_breaker(
    State(state): State<Arc<AppState>>,
) -> Result<Json<CircuitBreakerState>, AppError> {
    let controller = require_loop_controller(&state)?;

    // Must disable loop first
    if controller.is_enabled() {
        return Err(AppError::BadRequest(
            "Must disable loop before resetting circuit breaker".into(),
        ));
    }

    // Re-enable will reset the circuit breaker
    controller.enable(Some("circuit_breaker_reset".into())).await;
    controller.disable(Some("api".into()), Some("reset complete, re-enable manually".into())).await;

    tracing::info!("Circuit breaker reset via API");

    Ok(Json(controller.get_circuit_breaker_status().await))
}
