//! Objectives (hierarchical goals) endpoints

use super::error::AppError;
use super::state::AppState;
use axum::{
    extract::{Path, Query, State},
    Json,
};
use crate::objective_store::ObjectiveStore;
use crate::objectives::{
    CreateObjectiveRequest, Objective, ObjectiveChain, ObjectiveLevel, ObjectiveStatus,
    UpdateObjectiveRequest,
};
use serde::{Deserialize, Serialize};
use std::sync::Arc;

/// Helper to require objectives store
pub fn require_objectives(state: &AppState) -> Result<&Arc<ObjectiveStore>, AppError> {
    state
        .objectives
        .as_ref()
        .ok_or_else(|| AppError::BadRequest("Objectives not enabled".into()))
}

/// Query parameters for listing objectives
#[derive(Debug, Deserialize, Default)]
pub struct ListObjectivesQuery {
    /// Filter by level (goal, milestone, sprint)
    pub level: Option<String>,
    /// Filter by status
    pub status: Option<String>,
    /// Filter by domain
    pub domain: Option<String>,
}

/// List all objectives
pub async fn list_objectives(
    State(state): State<Arc<AppState>>,
    Query(query): Query<ListObjectivesQuery>,
) -> Result<Json<ObjectiveListResponse>, AppError> {
    let store = require_objectives(&state)?;

    let level = query
        .level
        .as_ref()
        .and_then(|l| ObjectiveLevel::from_str(l));

    let objectives = store
        .list(level)
        .await
        .map_err(|e| AppError::Internal(e.to_string()))?;

    // Apply additional filters
    let objectives: Vec<Objective> = objectives
        .into_iter()
        .filter(|obj| {
            if let Some(ref status_str) = query.status {
                if let Some(status) = ObjectiveStatus::from_str(status_str) {
                    if obj.status != status {
                        return false;
                    }
                }
            }
            if let Some(ref domain) = query.domain {
                if obj.domain.as_ref() != Some(domain) {
                    return false;
                }
            }
            true
        })
        .collect();

    let total = objectives.len();

    Ok(Json(ObjectiveListResponse { objectives, total }))
}

/// Response for listing objectives
#[derive(Debug, Serialize)]
pub struct ObjectiveListResponse {
    pub objectives: Vec<Objective>,
    pub total: usize,
}

/// Create a new objective
pub async fn create_objective(
    State(state): State<Arc<AppState>>,
    Json(request): Json<CreateObjectiveRequest>,
) -> Result<Json<Objective>, AppError> {
    let store = require_objectives(&state)?;

    let objective = store
        .create(request)
        .await
        .map_err(|e| AppError::BadRequest(e.to_string()))?;

    tracing::info!(
        id = %objective.id,
        level = %objective.level,
        title = %objective.title,
        "Created objective"
    );

    Ok(Json(objective))
}

/// Get a single objective
pub async fn get_objective(
    State(state): State<Arc<AppState>>,
    Path(id): Path<String>,
) -> Result<Json<ObjectiveWithDescendants>, AppError> {
    let store = require_objectives(&state)?;

    let objective = store
        .get(&id)
        .await
        .map_err(|e| AppError::Internal(e.to_string()))?
        .ok_or_else(|| AppError::NotFound(format!("Objective not found: {}", id)))?;

    let children = store
        .list_children(&id)
        .await
        .map_err(|e| AppError::Internal(e.to_string()))?;

    let chain = store
        .get_chain(&id)
        .await
        .map_err(|e| AppError::Internal(e.to_string()))?;

    Ok(Json(ObjectiveWithDescendants {
        objective,
        children,
        chain,
    }))
}

/// Response for single objective with descendants
#[derive(Debug, Serialize)]
pub struct ObjectiveWithDescendants {
    pub objective: Objective,
    pub children: Vec<Objective>,
    pub chain: ObjectiveChain,
}

/// Update an objective
pub async fn update_objective(
    State(state): State<Arc<AppState>>,
    Path(id): Path<String>,
    Json(request): Json<UpdateObjectiveRequest>,
) -> Result<Json<Objective>, AppError> {
    let store = require_objectives(&state)?;

    let objective = store
        .update(&id, request)
        .await
        .map_err(|e| AppError::BadRequest(e.to_string()))?;

    tracing::info!(
        id = %objective.id,
        status = %objective.status,
        "Updated objective"
    );

    Ok(Json(objective))
}

/// Query parameters for delete
#[derive(Debug, Deserialize, Default)]
pub struct DeleteObjectiveQuery {
    /// Cascade delete children
    #[serde(default)]
    pub cascade: bool,
}

/// Delete an objective
pub async fn delete_objective(
    State(state): State<Arc<AppState>>,
    Path(id): Path<String>,
    Query(query): Query<DeleteObjectiveQuery>,
) -> Result<Json<DeleteResponse>, AppError> {
    let store = require_objectives(&state)?;

    store
        .delete(&id, query.cascade)
        .await
        .map_err(|e| AppError::BadRequest(e.to_string()))?;

    tracing::info!(id = %id, cascade = query.cascade, "Deleted objective");

    Ok(Json(DeleteResponse {
        deleted: true,
        id,
    }))
}

#[derive(Debug, Serialize)]
pub struct DeleteResponse {
    pub deleted: bool,
    pub id: String,
}

/// Get the full ancestor chain for an objective
pub async fn get_objective_chain(
    State(state): State<Arc<AppState>>,
    Path(id): Path<String>,
) -> Result<Json<ObjectiveChainResponse>, AppError> {
    let store = require_objectives(&state)?;

    let chain = store
        .get_chain(&id)
        .await
        .map_err(|e| AppError::Internal(e.to_string()))?;

    Ok(Json(ObjectiveChainResponse {
        objective_id: id,
        chain,
        markdown: None,
    }))
}

#[derive(Debug, Serialize)]
pub struct ObjectiveChainResponse {
    pub objective_id: String,
    pub chain: ObjectiveChain,
    /// Markdown representation for prompt injection
    pub markdown: Option<String>,
}

/// List children of an objective
pub async fn list_objective_children(
    State(state): State<Arc<AppState>>,
    Path(id): Path<String>,
) -> Result<Json<Vec<Objective>>, AppError> {
    let store = require_objectives(&state)?;

    let children = store
        .list_children(&id)
        .await
        .map_err(|e| AppError::Internal(e.to_string()))?;

    Ok(Json(children))
}

/// Query params for listing tasks under an objective
#[derive(Debug, Deserialize, Default)]
pub struct ListObjectiveTasksQuery {
    /// Include tasks from descendant objectives
    #[serde(default)]
    pub include_descendants: bool,
}

/// List all tasks under an objective
pub async fn list_objective_tasks(
    State(state): State<Arc<AppState>>,
    Path(id): Path<String>,
    Query(query): Query<ListObjectiveTasksQuery>,
) -> Result<Json<Vec<TaskReference>>, AppError> {
    let store = require_objectives(&state)?;

    let tasks = store
        .list_objective_tasks(&id, query.include_descendants)
        .await
        .map_err(|e| AppError::Internal(e.to_string()))?;

    let refs: Vec<TaskReference> = tasks
        .into_iter()
        .map(|(domain, task_id)| TaskReference { domain, task_id })
        .collect();

    Ok(Json(refs))
}

#[derive(Debug, Serialize)]
pub struct TaskReference {
    pub domain: String,
    pub task_id: u32,
}

/// Path parameters for task objective operations
#[derive(Debug, Deserialize)]
pub struct TaskObjectivePath {
    pub domain: String,
    pub task_id: u32,
}

/// Request to link a task to an objective
#[derive(Debug, Deserialize)]
pub struct LinkTaskRequest {
    pub objective_id: String,
}

/// Link a task to an objective
pub async fn link_task_objective(
    State(state): State<Arc<AppState>>,
    Path(path): Path<TaskObjectivePath>,
    Json(request): Json<LinkTaskRequest>,
) -> Result<Json<LinkTaskResponse>, AppError> {
    let store = require_objectives(&state)?;

    store
        .link_task(&path.domain, path.task_id, &request.objective_id)
        .await
        .map_err(|e| AppError::BadRequest(e.to_string()))?;

    tracing::info!(
        domain = %path.domain,
        task_id = path.task_id,
        objective_id = %request.objective_id,
        "Linked task to objective"
    );

    Ok(Json(LinkTaskResponse {
        linked: true,
        domain: path.domain,
        task_id: path.task_id,
        objective_id: request.objective_id,
    }))
}

#[derive(Debug, Serialize)]
pub struct LinkTaskResponse {
    pub linked: bool,
    pub domain: String,
    pub task_id: u32,
    pub objective_id: String,
}

/// Unlink a task from its objective
pub async fn unlink_task_objective(
    State(state): State<Arc<AppState>>,
    Path(path): Path<TaskObjectivePath>,
) -> Result<Json<UnlinkTaskResponse>, AppError> {
    let store = require_objectives(&state)?;

    store
        .unlink_task(&path.domain, path.task_id)
        .await
        .map_err(|e| AppError::Internal(e.to_string()))?;

    tracing::info!(
        domain = %path.domain,
        task_id = path.task_id,
        "Unlinked task from objective"
    );

    Ok(Json(UnlinkTaskResponse {
        unlinked: true,
        domain: path.domain,
        task_id: path.task_id,
    }))
}

#[derive(Debug, Serialize)]
pub struct UnlinkTaskResponse {
    pub unlinked: bool,
    pub domain: String,
    pub task_id: u32,
}

/// Get the full context chain for a task (for soldier prompt injection)
pub async fn get_task_context(
    State(state): State<Arc<AppState>>,
    Path(path): Path<TaskObjectivePath>,
) -> Result<Json<TaskContextResponse>, AppError> {
    let store = require_objectives(&state)?;

    // Get the objective ID for this task
    let objective_id = store
        .get_task_objective(&path.domain, path.task_id)
        .await
        .map_err(|e| AppError::Internal(e.to_string()))?;

    // Get the chain if linked to an objective
    let chain = store
        .get_task_chain(objective_id.as_deref())
        .await
        .map_err(|e| AppError::Internal(e.to_string()))?;

    // Generate markdown for prompt injection
    let markdown = if chain.is_empty() {
        None
    } else {
        Some(chain.to_markdown())
    };

    Ok(Json(TaskContextResponse {
        domain: path.domain,
        task_id: path.task_id,
        objective_id,
        chain,
        markdown,
    }))
}

#[derive(Debug, Serialize)]
pub struct TaskContextResponse {
    pub domain: String,
    pub task_id: u32,
    pub objective_id: Option<String>,
    pub chain: ObjectiveChain,
    /// Markdown for prompt injection
    pub markdown: Option<String>,
}
