//! Git worktree management endpoints

use super::error::AppError;
use super::state::AppState;
use axum::{
    extract::{Path, State},
    Json,
};
use crate::store::WorktreeState;
use crate::worktree::WorktreeManager;
use chrono::Utc;
use serde::{Deserialize, Serialize};
use std::sync::Arc;

/// Helper to get worktree manager or return error
pub fn require_worktrees(state: &AppState) -> Result<&WorktreeManager, AppError> {
    state
        .worktree
        .as_deref()
        .ok_or_else(|| AppError::BadRequest("Worktree management not enabled. Start orchestrator with --enable-worktrees".into()))
}

/// List all active worktrees
pub async fn list_worktrees(State(state): State<Arc<AppState>>) -> Result<Json<WorktreeListResponse>, AppError> {
    let worktree_mgr = require_worktrees(&state)?;

    // Get from filesystem
    let fs_worktrees = worktree_mgr
        .list_worktrees()
        .map_err(|e| AppError::Internal(e.to_string()))?;

    // Get from database
    let db_states = state
        .manager
        .store()
        .list_worktree_states(None)
        .await
        .map_err(|e| AppError::Internal(e.to_string()))?;

    // Merge info
    let worktrees: Vec<WorktreeResponse> = db_states
        .into_iter()
        .map(|db| {
            let fs_exists = fs_worktrees.iter().any(|w| w.ticket_id == db.ticket_id);
            WorktreeResponse {
                ticket_id: db.ticket_id,
                domain: db.domain,
                task_id: db.task_id,
                branch_name: db.branch_name,
                worktree_path: db.worktree_path,
                state: db.state,
                pr_number: db.pr_number,
                pr_url: db.pr_url,
                fs_exists,
                created_at: db.created_at,
                updated_at: db.updated_at,
            }
        })
        .collect();

    Ok(Json(WorktreeListResponse { worktrees }))
}

#[derive(Serialize)]
pub struct WorktreeListResponse {
    pub worktrees: Vec<WorktreeResponse>,
}

#[derive(Serialize)]
pub struct WorktreeResponse {
    pub ticket_id: String,
    pub domain: String,
    pub task_id: u32,
    pub branch_name: String,
    pub worktree_path: String,
    pub state: WorktreeState,
    pub pr_number: Option<u64>,
    pub pr_url: Option<String>,
    pub fs_exists: bool,
    pub created_at: chrono::DateTime<Utc>,
    pub updated_at: chrono::DateTime<Utc>,
}

/// Get a specific worktree by ticket_id
pub async fn get_worktree(
    State(state): State<Arc<AppState>>,
    Path(ticket_id): Path<String>,
) -> Result<Json<WorktreeResponse>, AppError> {
    let worktree_mgr = require_worktrees(&state)?;

    let db_state = state
        .manager
        .store()
        .get_worktree_state_by_ticket(&ticket_id)
        .await
        .map_err(|e| AppError::Internal(e.to_string()))?
        .ok_or_else(|| AppError::NotFound(format!("Worktree not found: {}", ticket_id)))?;

    let fs_exists = worktree_mgr.get_worktree_path(&ticket_id).is_some();

    Ok(Json(WorktreeResponse {
        ticket_id: db_state.ticket_id,
        domain: db_state.domain,
        task_id: db_state.task_id,
        branch_name: db_state.branch_name,
        worktree_path: db_state.worktree_path,
        state: db_state.state,
        pr_number: db_state.pr_number,
        pr_url: db_state.pr_url,
        fs_exists,
        created_at: db_state.created_at,
        updated_at: db_state.updated_at,
    }))
}

/// Check if a worktree can merge cleanly into main
pub async fn check_worktree_mergeable(
    State(state): State<Arc<AppState>>,
    Path(ticket_id): Path<String>,
) -> Result<Json<MergeCheckResponse>, AppError> {
    let worktree_mgr = require_worktrees(&state)?;

    // Verify worktree exists in filesystem
    if worktree_mgr.get_worktree_path(&ticket_id).is_none() {
        return Err(AppError::NotFound(format!("Worktree not found on disk: {}", ticket_id)));
    }

    // Check for uncommitted changes first
    let has_uncommitted = worktree_mgr
        .has_uncommitted_changes(&ticket_id)
        .map_err(|e| AppError::Internal(e.to_string()))?;

    if has_uncommitted {
        return Ok(Json(MergeCheckResponse {
            can_merge: false,
            has_uncommitted_changes: true,
            conflicts: vec![],
            message: "Uncommitted changes detected. Commit all changes first.".into(),
        }));
    }

    // Check merge compatibility
    match worktree_mgr.check_can_merge(&ticket_id) {
        Ok(()) => Ok(Json(MergeCheckResponse {
            can_merge: true,
            has_uncommitted_changes: false,
            conflicts: vec![],
            message: "Branch can merge cleanly.".into(),
        })),
        Err(e) => {
            let error_msg = e.to_string();
            // Extract conflicts from error message
            let conflicts: Vec<String> = error_msg
                .lines()
                .filter(|l| l.contains("CONFLICT"))
                .map(|s| s.to_string())
                .collect();

            Ok(Json(MergeCheckResponse {
                can_merge: false,
                has_uncommitted_changes: false,
                conflicts,
                message: error_msg,
            }))
        }
    }
}

#[derive(Serialize)]
pub struct MergeCheckResponse {
    pub can_merge: bool,
    pub has_uncommitted_changes: bool,
    pub conflicts: Vec<String>,
    pub message: String,
}

/// Try to rebase a worktree onto main
pub async fn rebase_worktree(
    State(state): State<Arc<AppState>>,
    Path(ticket_id): Path<String>,
) -> Result<Json<RebaseResponse>, AppError> {
    let worktree_mgr = require_worktrees(&state)?;

    // Verify worktree exists
    if worktree_mgr.get_worktree_path(&ticket_id).is_none() {
        return Err(AppError::NotFound(format!("Worktree not found on disk: {}", ticket_id)));
    }

    // Check for uncommitted changes
    let has_uncommitted = worktree_mgr
        .has_uncommitted_changes(&ticket_id)
        .map_err(|e| AppError::Internal(e.to_string()))?;

    if has_uncommitted {
        return Err(AppError::BadRequest(
            "Cannot rebase: uncommitted changes. Commit all changes first.".into()
        ));
    }

    // Try rebase
    let success = worktree_mgr
        .try_rebase_onto_main(&ticket_id)
        .map_err(|e| AppError::Internal(e.to_string()))?;

    if success {
        tracing::info!(ticket_id = ticket_id, "Worktree rebased successfully");
        Ok(Json(RebaseResponse {
            success: true,
            message: format!("Successfully rebased onto {}", worktree_mgr.base_branch()),
        }))
    } else {
        Ok(Json(RebaseResponse {
            success: false,
            message: "Rebase failed due to conflicts. Manual resolution required.".into(),
        }))
    }
}

#[derive(Serialize)]
pub struct RebaseResponse {
    pub success: bool,
    pub message: String,
}

/// Request to create a PR
#[derive(Debug, Deserialize)]
pub struct CreatePrRequest {
    pub title: String,
    pub body: String,
}

/// Create a PR for a worktree
pub async fn create_worktree_pr(
    State(state): State<Arc<AppState>>,
    Path(ticket_id): Path<String>,
    Json(request): Json<CreatePrRequest>,
) -> Result<Json<CreatePrResponse>, AppError> {
    let worktree_mgr = require_worktrees(&state)?;

    // Get worktree state from database
    let db_state = state
        .manager
        .store()
        .get_worktree_state_by_ticket(&ticket_id)
        .await
        .map_err(|e| AppError::Internal(e.to_string()))?
        .ok_or_else(|| AppError::NotFound(format!("Worktree not found: {}", ticket_id)))?;

    if db_state.state != WorktreeState::Active {
        return Err(AppError::BadRequest(format!(
            "Cannot create PR: worktree is in state '{}', expected 'active'",
            db_state.state.as_str()
        )));
    }

    // Create PR
    let (pr_number, pr_url) = worktree_mgr
        .create_pr(&ticket_id, &request.title, &request.body)
        .map_err(|e| AppError::Internal(e.to_string()))?;

    // Update database state
    state
        .manager
        .store()
        .set_worktree_pr(&db_state.domain, db_state.task_id, pr_number, &pr_url)
        .await
        .map_err(|e| AppError::Internal(e.to_string()))?;

    tracing::info!(
        ticket_id = ticket_id,
        pr_number = pr_number,
        pr_url = pr_url,
        "PR created for worktree"
    );

    Ok(Json(CreatePrResponse { pr_number, pr_url }))
}

#[derive(Serialize)]
pub struct CreatePrResponse {
    pub pr_number: u64,
    pub pr_url: String,
}

/// Approve a worktree's PR
pub async fn approve_worktree_pr(
    State(state): State<Arc<AppState>>,
    Path(ticket_id): Path<String>,
) -> Result<Json<ApproveResponse>, AppError> {
    let worktree_mgr = require_worktrees(&state)?;

    // Get worktree state from database
    let db_state = state
        .manager
        .store()
        .get_worktree_state_by_ticket(&ticket_id)
        .await
        .map_err(|e| AppError::Internal(e.to_string()))?
        .ok_or_else(|| AppError::NotFound(format!("Worktree not found: {}", ticket_id)))?;

    let pr_number = db_state.pr_number.ok_or_else(|| {
        AppError::BadRequest(format!("No PR exists for worktree: {}", ticket_id))
    })?;

    // Approve PR
    worktree_mgr
        .approve_pr(pr_number)
        .map_err(|e| AppError::Internal(e.to_string()))?;

    tracing::info!(
        ticket_id = ticket_id,
        pr_number = pr_number,
        "PR approved for worktree"
    );

    Ok(Json(ApproveResponse { success: true, pr_number }))
}

#[derive(Serialize)]
pub struct ApproveResponse {
    pub success: bool,
    pub pr_number: u64,
}

/// Merge a worktree's PR and cleanup
pub async fn merge_worktree_pr(
    State(state): State<Arc<AppState>>,
    Path(ticket_id): Path<String>,
) -> Result<Json<MergeResponse>, AppError> {
    let worktree_mgr = require_worktrees(&state)?;

    // Get worktree state from database
    let db_state = state
        .manager
        .store()
        .get_worktree_state_by_ticket(&ticket_id)
        .await
        .map_err(|e| AppError::Internal(e.to_string()))?
        .ok_or_else(|| AppError::NotFound(format!("Worktree not found: {}", ticket_id)))?;

    let pr_number = db_state.pr_number.ok_or_else(|| {
        AppError::BadRequest(format!("No PR exists for worktree: {}", ticket_id))
    })?;

    // Merge PR
    worktree_mgr
        .merge_pr(pr_number)
        .map_err(|e| AppError::Internal(e.to_string()))?;

    // Update database state to merged
    state
        .manager
        .store()
        .set_worktree_merged(&db_state.domain, db_state.task_id)
        .await
        .map_err(|e| AppError::Internal(e.to_string()))?;

    // Cleanup worktree
    worktree_mgr
        .cleanup_worktree(&ticket_id)
        .map_err(|e| AppError::Internal(e.to_string()))?;

    // Update database state to cleaned_up
    state
        .manager
        .store()
        .set_worktree_cleaned(&db_state.domain, db_state.task_id)
        .await
        .map_err(|e| AppError::Internal(e.to_string()))?;

    tracing::info!(
        ticket_id = ticket_id,
        pr_number = pr_number,
        "PR merged and worktree cleaned up"
    );

    Ok(Json(MergeResponse {
        success: true,
        pr_number,
        cleaned_up: true,
    }))
}

#[derive(Serialize)]
pub struct MergeResponse {
    pub success: bool,
    pub pr_number: u64,
    pub cleaned_up: bool,
}
