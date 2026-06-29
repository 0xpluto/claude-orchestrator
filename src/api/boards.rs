//! Kanban board endpoints

use super::error::AppError;
use super::state::AppState;
use axum::{
    extract::{Path, Query, State},
    Json,
};
use crate::board::{
    Board, CreateTaskRequest, HandoffRequest, Task, TaskCounts, TaskStatus,
    TransitionRequest, UpdateTaskRequest,
};
use crate::board_store::BoardStore;
use crate::process::ClaudeProcess;
use crate::sanitize::sanitize_content;
use crate::store::KanbanTaskMetrics;
use serde::{Deserialize, Serialize};
use std::sync::Arc;

/// Helper to get board store or return error
pub fn require_boards(state: &AppState) -> Result<&Arc<BoardStore>, AppError> {
    state
        .boards
        .as_ref()
        .ok_or_else(|| AppError::BadRequest("Board integration not enabled. Start orchestrator with --boards-dir".into()))
}

/// List all available boards
pub async fn list_boards(State(state): State<Arc<AppState>>) -> Result<Json<BoardListResponse>, AppError> {
    let boards = require_boards(&state)?;

    let domains = boards
        .list_boards()
        .await
        .map_err(|e| AppError::Internal(e.to_string()))?;

    Ok(Json(BoardListResponse { domains }))
}

#[derive(Serialize)]
pub struct BoardListResponse {
    pub domains: Vec<String>,
}

/// Get a board with all tasks
pub async fn get_board(
    State(state): State<Arc<AppState>>,
    Path(domain): Path<String>,
) -> Result<Json<BoardResponse>, AppError> {
    let boards = require_boards(&state)?;

    let board = boards
        .load_board(&domain)
        .await
        .map_err(|e| {
            if e.to_string().contains("Failed to read board file") {
                AppError::NotFound(format!("Board '{}' not found", domain))
            } else {
                AppError::Internal(e.to_string())
            }
        })?;

    let counts = board.task_counts();

    Ok(Json(BoardResponse { board, counts }))
}

#[derive(Serialize)]
pub struct BoardResponse {
    pub board: Board,
    pub counts: TaskCounts,
}

/// Query parameters for listing tasks
#[derive(Debug, Deserialize)]
pub struct TaskListQuery {
    pub status: Option<TaskStatus>,
    pub priority: Option<crate::board::Priority>,
    /// Filter by blocked state: true = only blocked, false = only unblocked
    pub blocked: Option<bool>,
    pub limit: Option<usize>,
}

/// List tasks for a board
pub async fn list_board_tasks(
    State(state): State<Arc<AppState>>,
    Path(domain): Path<String>,
    Query(query): Query<TaskListQuery>,
) -> Result<Json<Vec<Task>>, AppError> {
    let boards = require_boards(&state)?;

    let board = boards
        .load_board(&domain)
        .await
        .map_err(|e| AppError::Internal(e.to_string()))?;

    let mut tasks: Vec<Task> = board
        .tasks
        .into_iter()
        .filter(|t| {
            let status_ok = query.status.map_or(true, |s| t.status == s);
            let priority_ok = query.priority.map_or(true, |p| t.priority == p);
            let blocked_ok = query.blocked.map_or(true, |want_blocked| {
                t.is_blocked() == want_blocked
            });
            status_ok && priority_ok && blocked_ok
        })
        .collect();

    if let Some(limit) = query.limit {
        tasks.truncate(limit);
    }

    Ok(Json(tasks))
}

/// Get a single task
pub async fn get_task(
    State(state): State<Arc<AppState>>,
    Path((domain, id)): Path<(String, u32)>,
) -> Result<Json<TaskResponse>, AppError> {
    let boards = require_boards(&state)?;

    let task = boards
        .get_task(&domain, id)
        .await
        .map_err(|e| AppError::Internal(e.to_string()))?
        .ok_or_else(|| AppError::NotFound(format!("Task {} not found in domain {}", id, domain)))?;

    // Get ticket ID if allocated
    let index = boards
        .load_index()
        .await
        .map_err(|e| AppError::Internal(e.to_string()))?;
    let ticket_id = index.get(&domain, id).cloned();

    Ok(Json(TaskResponse { task, ticket_id }))
}

#[derive(Serialize)]
pub struct TaskResponse {
    pub task: Task,
    pub ticket_id: Option<String>,
}

/// Create a new task
pub async fn create_task(
    State(state): State<Arc<AppState>>,
    Path(domain): Path<String>,
    Json(mut request): Json<CreateTaskRequest>,
) -> Result<Json<CreateTaskResponse>, AppError> {
    let boards = require_boards(&state)?;

    // Sanitize user-provided text fields to prevent prompt injection
    request.task = sanitize_content(&request.task);
    request.context = request.context.map(|c| sanitize_content(&c));
    request.notes = request.notes.map(|n| sanitize_content(&n));
    request.acceptance_criteria = request
        .acceptance_criteria
        .into_iter()
        .map(|ac| sanitize_content(&ac))
        .collect();

    let task = boards
        .add_task(&domain, request)
        .await
        .map_err(|e| AppError::Internal(e.to_string()))?;

    // Allocate ticket ID
    let ticket_id = boards
        .allocate_ticket_id(&domain, task.id)
        .await
        .map_err(|e| AppError::Internal(e.to_string()))?;

    tracing::info!(
        domain = domain,
        task_id = task.id,
        ticket_id = ticket_id,
        "Task created via API"
    );

    Ok(Json(CreateTaskResponse { task, ticket_id }))
}

#[derive(Serialize)]
pub struct CreateTaskResponse {
    pub task: Task,
    pub ticket_id: String,
}

/// Update a task
pub async fn update_task(
    State(state): State<Arc<AppState>>,
    Path((domain, id)): Path<(String, u32)>,
    Json(mut request): Json<UpdateTaskRequest>,
) -> Result<Json<Task>, AppError> {
    let boards = require_boards(&state)?;

    // Sanitize user-provided text fields to prevent prompt injection
    request.task = request.task.map(|t| sanitize_content(&t));
    request.context = request.context.map(|c| sanitize_content(&c));
    request.notes = request.notes.map(|n| sanitize_content(&n));
    request.acceptance_criteria = request.acceptance_criteria.map(|criteria| {
        criteria.into_iter().map(|ac| sanitize_content(&ac)).collect()
    });
    request.completion_summary = request.completion_summary.map(|s| sanitize_content(&s));

    let task = boards
        .update_task(&domain, id, request)
        .await
        .map_err(|e| {
            let msg = e.to_string();
            if msg.contains("not found") {
                AppError::NotFound(format!("Task {} not found in domain {}", id, domain))
            } else if msg.contains("Epic tasks cannot be started") {
                AppError::BadRequest(msg)
            } else {
                AppError::Internal(msg)
            }
        })?;

    Ok(Json(task))
}

/// Transition task status
pub async fn transition_task(
    State(state): State<Arc<AppState>>,
    Path((domain, id)): Path<(String, u32)>,
    Json(mut request): Json<TransitionRequest>,
) -> Result<Json<Task>, AppError> {
    let boards = require_boards(&state)?;

    // Sanitize completion summary to prevent prompt injection
    request.completion_summary = request.completion_summary.map(|s| sanitize_content(&s));

    let task = boards
        .transition_task(&domain, id, request.status, request.completion_summary)
        .await
        .map_err(|e| {
            let msg = e.to_string();
            if msg.contains("not found") {
                AppError::NotFound(format!("Task {} not found in domain {}", id, domain))
            } else if msg.contains("Epic tasks cannot be started") {
                AppError::BadRequest(msg)
            } else {
                AppError::Internal(msg)
            }
        })?;

    tracing::info!(
        domain = domain,
        task_id = id,
        new_status = %request.status,
        "Task status transitioned"
    );

    Ok(Json(task))
}

/// Get accumulated metrics for a task
pub async fn get_task_metrics(
    State(state): State<Arc<AppState>>,
    Path((domain, id)): Path<(String, u32)>,
) -> Result<Json<TaskMetricsResponse>, AppError> {
    // First verify board integration is enabled
    let _ = require_boards(&state)?;

    let metrics = state
        .manager
        .store()
        .get_task_metrics(&domain, id)
        .await
        .map_err(|e| AppError::Internal(e.to_string()))?;

    Ok(Json(TaskMetricsResponse { metrics }))
}

#[derive(Serialize)]
pub struct TaskMetricsResponse {
    pub metrics: Option<KanbanTaskMetrics>,
}

/// Get all processes linked to a task
pub async fn get_task_processes(
    State(state): State<Arc<AppState>>,
    Path((domain, id)): Path<(String, u32)>,
) -> Result<Json<Vec<ClaudeProcess>>, AppError> {
    // First verify board integration is enabled
    let _ = require_boards(&state)?;

    let processes = state
        .manager
        .store()
        .get_processes_for_task(&domain, id)
        .await
        .map_err(|e| AppError::Internal(e.to_string()))?;

    Ok(Json(processes))
}

/// Create a handoff task in another domain
pub async fn create_handoff(
    State(state): State<Arc<AppState>>,
    Path((source_domain, source_id)): Path<(String, u32)>,
    Json(mut request): Json<HandoffRequest>,
) -> Result<Json<HandoffResponse>, AppError> {
    let boards = require_boards(&state)?;

    // Sanitize user-provided text fields to prevent prompt injection
    request.task = sanitize_content(&request.task);
    request.context = request.context.map(|c| sanitize_content(&c));
    request.notes = request.notes.map(|n| sanitize_content(&n));
    request.acceptance_criteria = request
        .acceptance_criteria
        .into_iter()
        .map(|ac| sanitize_content(&ac))
        .collect();

    // Verify source task exists
    let _source_task = boards
        .get_task(&source_domain, source_id)
        .await
        .map_err(|e| AppError::Internal(e.to_string()))?
        .ok_or_else(|| AppError::NotFound(format!("Source task {} not found in domain {}", source_id, source_domain)))?;

    // Get source ticket ID
    let source_index = boards.load_index().await.map_err(|e| AppError::Internal(e.to_string()))?;
    let source_ticket = source_index.get(&source_domain, source_id).cloned();

    // Create the handoff task
    let create_request = CreateTaskRequest {
        task: request.task,
        soldier_type: request.soldier_type,
        priority: request.priority,
        complexity: None,
        context: request.context,
        notes: request.notes,
        acceptance_criteria: request.acceptance_criteria,
        files_involved: vec![],
        context_files: vec![],
        source: source_ticket.clone(),
        source_domain: Some(source_domain.clone()),
        sprint_id: None,
        blocked_by: vec![],
        do_not_dispatch_before: None,
    };

    let new_task = boards
        .add_task(&request.target_domain, create_request)
        .await
        .map_err(|e| AppError::Internal(e.to_string()))?;

    let new_ticket_id = boards
        .allocate_ticket_id(&request.target_domain, new_task.id)
        .await
        .map_err(|e| AppError::Internal(e.to_string()))?;

    tracing::info!(
        source_domain = source_domain,
        source_id = source_id,
        source_ticket = ?source_ticket,
        target_domain = request.target_domain,
        target_id = new_task.id,
        target_ticket = new_ticket_id,
        "Cross-domain handoff created"
    );

    Ok(Json(HandoffResponse {
        source_domain,
        source_task_id: source_id,
        source_ticket_id: source_ticket,
        target_domain: request.target_domain,
        target_task: new_task,
        target_ticket_id: new_ticket_id,
    }))
}

#[derive(Serialize)]
pub struct HandoffResponse {
    pub source_domain: String,
    pub source_task_id: u32,
    pub source_ticket_id: Option<String>,
    pub target_domain: String,
    pub target_task: Task,
    pub target_ticket_id: String,
}

/// Get ready tasks (backlog, not blocked, stale blockers auto-resolved)
pub async fn get_ready_tasks(
    State(state): State<Arc<AppState>>,
    Path(domain): Path<String>,
) -> Result<Json<Vec<Task>>, AppError> {
    let boards = require_boards(&state)?;

    // Resolve stale blockers first, then get ready tasks
    boards
        .resolve_stale_blockers(&domain)
        .await
        .map_err(|e| AppError::Internal(e.to_string()))?;

    let tasks = boards
        .get_ready_tasks(&domain)
        .await
        .map_err(|e| AppError::Internal(e.to_string()))?;

    Ok(Json(tasks))
}
