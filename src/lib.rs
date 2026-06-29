//! Claude Orchestrator - Centralized process management with metrics tracking
//!
//! All Claude spawns MUST go through this orchestrator. Direct calls to the
//! claude binary are blocked at the system level.

pub mod agents;
pub mod api;
pub mod board;
pub mod board_store;
pub mod docs;
pub mod learnings;
pub mod loop_controller;
pub mod manager;
pub mod metrics;
pub mod objective_store;
pub mod objectives;
pub mod output;
pub mod process;
pub mod prompts;
pub mod sanitize;
pub mod store;
pub mod underboss;
pub mod worktree;

pub use agents::{AgentClass, AgentConfig, AgentRegistry, AgentTypeSummary};
pub use board::{Board, CreateTaskRequest, Priority, Task, TaskCounts, TaskIndex, TaskStatus, UpdateTaskRequest};
pub use board_store::BoardStore;
pub use learnings::{
    capture_learning_snapshot, load_learning_context, validate_phase3,
    FileSnapshot, LearningContext, LearningSnapshot, Phase3ValidationResult,
};
pub use loop_controller::{
    run_heartbeat_cycle, CircuitBreakerState, LoopController, LoopStatus,
    MAX_CONCURRENT_PROCESSES, MAX_CONSECUTIVE_FAILURES,
};
pub use manager::ProcessManager;
pub use metrics::{ClaudeOutput, TaskMetrics, UsageMetrics};
pub use objective_store::ObjectiveStore;
pub use objectives::{
    ChainLink, CreateObjectiveRequest, Objective, ObjectiveChain, ObjectiveLevel,
    ObjectiveListResponse, ObjectiveStatus, ObjectiveWithDescendants, UpdateObjectiveRequest,
};
pub use output::OutputManager;
pub use process::{ClaudeProcess, ProcessStatus, SpawnRequest};
pub use prompts::{PromptRegistry, PromptSummary, PromptTemplate, RenderRequest};
pub use sanitize::{sanitize, sanitize_content, filter_context_files, validate_context_file_path, validate_extra_args, validate_working_dir, SanitizeResult};
pub use store::{BoardRow, KanbanTaskMetrics, MetricsStore, ProcessTaskLink, StandingTaskRow, TaskRow, WorktreeState, WorktreeStateRow};
pub use worktree::{WorktreeInfo, WorktreeManager, StaleWorktreeInfo, prune_stale_worktrees, STALE_WORKTREE_MAX_AGE_SECS};

/// Secret token that must be set to bypass the claude wrapper
/// The orchestrator sets this when spawning; direct calls won't have it
pub const ORCHESTRATOR_SECRET_ENV: &str = "CLAUDE_ORCHESTRATOR_TOKEN";

/// Default port for the orchestrator HTTP API
pub const DEFAULT_PORT: u16 = 7700;

/// Default path to the Claude binary
/// Can be overridden with CLAUDE_BINARY_PATH env var
/// Note: When the wrapper is set up, this should point to /usr/bin/claude-real
pub const DEFAULT_CLAUDE_PATH: &str = "/usr/bin/claude";

/// Get the path to the claude binary
pub fn claude_binary_path() -> String {
    std::env::var("CLAUDE_BINARY_PATH")
        .unwrap_or_else(|_| DEFAULT_CLAUDE_PATH.to_string())
}

/// Path to the wrapper script
pub const CLAUDE_WRAPPER_PATH: &str = "/usr/bin/claude";
