//! HTTP API for the orchestrator
//!
//! This module is split into logical sub-modules for maintainability:
//! - `state` - Shared AppState struct
//! - `error` - Error types and responses
//! - `auth` - Authentication middleware (Bearer token)
//! - `status` - Health and status endpoints
//! - `spawn` - Agent spawning (unified spawn, resume, etc.)
//! - `processes` - Process management (list, get, kill)
//! - `metrics` - Usage metrics endpoints
//! - `prompts` - Prompt template management
//! - `sanitize` - Content sanitization
//! - `boards` - Kanban board endpoints
//! - `worktrees` - Git worktree management
//! - `loop_control` - Agent spawning loop controller
//! - `objectives` - Hierarchical objectives
//! - `state_files` - State file reading (screens, inbox, agent results/logs)
//!
//! # Authentication
//!
//! Set `ORCHESTRATOR_AUTH_TOKEN` environment variable to enable auth.
//! All routes except `/health` require `Authorization: Bearer <token>` header.
//! If the env var is not set, auth is disabled (for local development).

mod auth;
mod boards;
mod error;
mod loop_control;
mod metrics;
mod objectives;
mod processes;
mod prompts;
mod sanitize;
mod spawn;
mod state;
mod state_files;
mod status;
mod worktrees;

// Re-export public items
pub use auth::{is_auth_enabled, AUTH_TOKEN_ENV};
pub use error::AppError;
pub use state::AppState;

use axum::{
    middleware,
    routing::{get, patch, post},
    Router,
};
use std::sync::Arc;
use tower_http::cors::{AllowOrigin, Any, CorsLayer};
use tower_http::trace::TraceLayer;

/// Create the API router
///
/// # Authentication
///
/// If `ORCHESTRATOR_AUTH_TOKEN` is set, all routes except `/health` require auth.
/// See the `auth` module for details.
///
/// # CORS
///
/// If auth is enabled, CORS is restricted to localhost origins only.
/// If auth is disabled (local dev), CORS allows any origin.
pub fn create_router(state: Arc<AppState>) -> Router {
    // CORS configuration depends on auth status
    let cors = if is_auth_enabled() {
        // Restricted CORS when auth is enabled (production)
        CorsLayer::new()
            .allow_origin(AllowOrigin::predicate(|origin, _| {
                let origin_str = origin.to_str().unwrap_or("");
                // Allow localhost with any port for dashboard development
                origin_str.starts_with("http://localhost:")
                    || origin_str.starts_with("http://127.0.0.1:")
                    || origin_str.starts_with("https://localhost:")
                    || origin_str.starts_with("https://127.0.0.1:")
            }))
            .allow_methods(Any)
            .allow_headers(Any)
    } else {
        // Permissive CORS for local development (no auth)
        CorsLayer::new()
            .allow_origin(Any)
            .allow_methods(Any)
            .allow_headers(Any)
    };

    // Public routes (no auth required)
    let public_routes = Router::new()
        .route("/health", get(status::health_check));

    // Protected routes (auth required when ORCHESTRATOR_AUTH_TOKEN is set)
    let protected_routes = Router::new()
        .route("/status", get(status::full_status))
        // Unified agent spawn (RECOMMENDED - handles everything)
        .route("/agent/spawn", post(spawn::unified_spawn))
        .route("/agent/resume", post(spawn::resume_session))
        .route("/agent/max-turns-hits", get(spawn::get_max_turns_hits))
        .route("/agent/types", get(spawn::list_agent_types))
        .route("/agents/status", get(spawn::get_agents_status))
        // Legacy spawn (raw, manual configuration)
        .route("/spawn", post(spawn::spawn_process))
        // Process management
        .route("/processes", get(processes::list_processes))
        .route("/processes/active", get(processes::list_active_processes))
        .route("/processes/:id", get(processes::get_process))
        .route("/processes/:id/kill", post(processes::kill_process))
        // Metrics
        .route("/metrics", get(metrics::get_metrics))
        .route("/metrics/costs", get(metrics::get_cost_summary))
        .route("/metrics/by-task/:task_type", get(metrics::get_metrics_by_task))
        // Prompts
        .route("/prompts", get(prompts::list_prompts))
        .route("/prompts/reload", post(prompts::reload_prompts))
        .route("/prompts/:name", get(prompts::get_prompt))
        .route("/prompts/:name/render", post(prompts::render_prompt))
        // Sanitization
        .route("/sanitize", post(sanitize::sanitize_content))
        .route("/sanitize/check", post(sanitize::check_content))
        // Boards (kanban integration)
        .route("/boards", get(boards::list_boards))
        .route("/boards/:domain", get(boards::get_board))
        .route("/boards/:domain/tasks", get(boards::list_board_tasks))
        .route("/boards/:domain/tasks", post(boards::create_task))
        .route("/boards/:domain/tasks/ready", get(boards::get_ready_tasks))
        .route("/boards/:domain/tasks/:id", get(boards::get_task))
        .route("/boards/:domain/tasks/:id", patch(boards::update_task))
        .route("/boards/:domain/tasks/:id/transition", post(boards::transition_task))
        .route("/boards/:domain/tasks/:id/metrics", get(boards::get_task_metrics))
        .route("/boards/:domain/tasks/:id/processes", get(boards::get_task_processes))
        .route("/boards/:domain/tasks/:id/handoff", post(boards::create_handoff))
        // Worktrees (git integration)
        .route("/worktrees", get(worktrees::list_worktrees))
        .route("/worktrees/:ticket_id", get(worktrees::get_worktree))
        .route("/worktrees/:ticket_id/check", post(worktrees::check_worktree_mergeable))
        .route("/worktrees/:ticket_id/rebase", post(worktrees::rebase_worktree))
        .route("/worktrees/:ticket_id/pr", post(worktrees::create_worktree_pr))
        .route("/worktrees/:ticket_id/approve", post(worktrees::approve_worktree_pr))
        .route("/worktrees/:ticket_id/merge", post(worktrees::merge_worktree_pr))
        // Loop controller (agent spawning loop)
        .route("/loop/status", get(loop_control::get_loop_status))
        .route("/loop/enable", post(loop_control::enable_loop))
        .route("/loop/disable", post(loop_control::disable_loop))
        .route("/loop/trigger", post(loop_control::trigger_loop_cycle))
        .route("/loop/circuit-breaker", get(loop_control::get_circuit_breaker_status))
        .route("/loop/circuit-breaker/reset", post(loop_control::reset_circuit_breaker))
        .route("/loop/dedup-cache/clear", post(loop_control::clear_dedup_cache))
        // Objectives (hierarchical goals)
        .route("/objectives", get(objectives::list_objectives))
        .route("/objectives", post(objectives::create_objective))
        .route("/objectives/:id", get(objectives::get_objective))
        .route("/objectives/:id", patch(objectives::update_objective))
        .route("/objectives/:id", axum::routing::delete(objectives::delete_objective))
        .route("/objectives/:id/chain", get(objectives::get_objective_chain))
        .route("/objectives/:id/children", get(objectives::list_objective_children))
        .route("/objectives/:id/tasks", get(objectives::list_objective_tasks))
        .route("/tasks/:domain/:task_id/objective", post(objectives::link_task_objective))
        .route("/tasks/:domain/:task_id/objective", axum::routing::delete(objectives::unlink_task_objective))
        .route("/tasks/:domain/:task_id/context", get(objectives::get_task_context))
        // State files (agent learning)
        .route("/state/learning/outcomes", get(state_files::get_learning_outcomes))
        .route("/state/learning/patterns", get(state_files::get_learning_patterns))
        // Screens
        .route("/screens", get(state_files::list_screens))
        .route("/screens/:name", get(state_files::get_screen))
        .route("/screens/:name/output", get(state_files::get_screen_output))
        // Inbox
        .route("/inbox", get(state_files::list_inbox))
        .route("/inbox/count", get(state_files::get_inbox_count))
        .route("/inbox/:filename", get(state_files::get_inbox_item))
        .route("/inbox/:filename/dismiss", post(state_files::dismiss_inbox_item))
        .route("/inbox/:filename/respond", post(state_files::respond_inbox_item))
        .route("/inbox/:filename/address", post(state_files::address_inbox_item))
        // Agent results and logs
        .route("/agents/:agent_type/results", get(state_files::list_agent_results))
        .route("/agents/:agent_type/results/:filename", get(state_files::get_agent_result))
        .route("/agents/:agent_type/logs", get(state_files::list_agent_logs))
        .route("/agents/:agent_type/logs/:filename", get(state_files::get_agent_log))
        // Apply auth middleware to protected routes
        .layer(middleware::from_fn(auth::auth_middleware))
        .with_state(state.clone());

    // Combine public and protected routes
    Router::new()
        .merge(public_routes)
        .merge(protected_routes)
        .layer(TraceLayer::new_for_http())
        .layer(cors)
}
