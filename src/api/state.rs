//! Shared application state

use crate::board_store::BoardStore;
use crate::loop_controller::LoopController;
use crate::manager::ProcessManager;
use crate::objective_store::ObjectiveStore;
use crate::output::OutputManager;
use crate::prompts::PromptRegistry;
use crate::worktree::WorktreeManager;
use crate::agents::AgentRegistry;
use std::sync::Arc;

/// Shared application state
pub struct AppState {
    pub manager: Arc<ProcessManager>,
    pub prompts: Arc<PromptRegistry>,
    pub agents: Arc<AgentRegistry>,
    pub output: OutputManager,
    pub boards: Option<Arc<BoardStore>>,
    pub objectives: Option<Arc<ObjectiveStore>>,
    pub worktree: Option<Arc<WorktreeManager>>,
    pub loop_controller: Option<Arc<LoopController>>,
}
