//! Agent spawning endpoints

use super::error::AppError;
use super::state::AppState;
use axum::{
    extract::{Query, State},
    Json,
};
use crate::agents::{AgentClass, AgentTypeSummary};
use crate::docs::scan_docs_directory;
use crate::learnings::load_learning_context;
use crate::board::TaskStatus;
use crate::process::{ProcessUsage, SpawnRequest, SpawnResponse};
use crate::sanitize;
use crate::store::{WorktreeState, WorktreeStateRow};
use chrono::Utc;
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::sync::Arc;
use uuid::Uuid;

fn default_true() -> bool {
    true
}

/// Enhanced spawn request that supports prompt templates
#[derive(Debug, Deserialize)]
pub struct EnhancedSpawnRequest {
    /// Task type for categorization
    pub task_type: String,

    /// Raw prompt (used if prompt_name not provided)
    pub prompt: Option<String>,

    /// Name of a prompt template to use
    pub prompt_name: Option<String>,

    /// Variables to inject into the prompt template
    #[serde(default)]
    pub variables: HashMap<String, String>,

    /// Content to append to the prompt
    pub append: Option<String>,

    /// Content to prepend to the prompt
    pub prepend: Option<String>,

    /// Whether to sanitize the prompt (default: true)
    #[serde(default = "default_true")]
    pub sanitize: bool,

    /// Optional description for logging
    pub description: Option<String>,

    /// Model to use
    pub model: Option<String>,

    /// Maximum turns
    pub max_turns: Option<u32>,

    /// Working directory
    pub working_dir: Option<String>,

    /// Extra CLI arguments
    pub extra_args: Option<Vec<String>>,

    /// Who/what is spawning this
    pub spawned_by: Option<String>,

    /// Timeout in seconds
    pub timeout_secs: Option<u64>,
}

/// Spawn a new Claude process
pub async fn spawn_process(
    State(state): State<Arc<AppState>>,
    Json(request): Json<EnhancedSpawnRequest>,
) -> Result<Json<SpawnResponse>, AppError> {
    tracing::info!(
        task_type = %request.task_type,
        prompt_name = ?request.prompt_name,
        spawned_by = ?request.spawned_by,
        "Spawn request received"
    );

    // Build the prompt
    let mut prompt = if let Some(ref prompt_name) = request.prompt_name {
        // Use prompt template
        state
            .prompts
            .render(prompt_name, &request.variables)
            .await
            .ok_or_else(|| {
                AppError::NotFound(format!("Prompt template '{}' not found", prompt_name))
            })?
    } else if let Some(ref raw_prompt) = request.prompt {
        raw_prompt.clone()
    } else {
        return Err(AppError::BadRequest(
            "Either 'prompt' or 'prompt_name' is required".into(),
        ));
    };

    // Apply prepend/append
    if let Some(ref prepend) = request.prepend {
        prompt = format!("{}\n\n{}", prepend, prompt);
    }
    if let Some(ref append) = request.append {
        prompt = format!("{}\n\n{}", prompt, append);
    }

    // Sanitize if requested
    let sanitize_result = if request.sanitize {
        let result = sanitize::sanitize(&prompt);
        if result.had_suspicious {
            tracing::warn!(
                task_type = %request.task_type,
                detections = ?result.detections,
                "Suspicious content detected and sanitized"
            );
        }
        prompt = result.content.clone();
        Some(result)
    } else {
        None
    };

    // Validate extra_args against whitelist (MR-01)
    if let Some(ref args) = request.extra_args {
        if let Err(reason) = sanitize::validate_extra_args(args) {
            tracing::warn!(
                task_type = %request.task_type,
                reason = %reason,
                args = ?args,
                "Rejected extra_args: failed whitelist validation"
            );
            return Err(AppError::BadRequest(format!(
                "Invalid extra_args: {}",
                reason
            )));
        }
    }

    // Validate working_dir against project root (MR-02)
    let validated_working_dir = if let Some(ref dir) = request.working_dir {
        match sanitize::validate_working_dir(dir) {
            Ok(canonical) => Some(canonical.display().to_string()),
            Err(reason) => {
                tracing::warn!(
                    task_type = %request.task_type,
                    dir = %dir,
                    reason = %reason,
                    "Rejected working_dir: failed validation"
                );
                return Err(AppError::BadRequest(format!(
                    "Invalid working_dir: {}",
                    reason
                )));
            }
        }
    } else {
        None
    };

    // Build the spawn request
    let spawn_request = SpawnRequest {
        task_type: request.task_type,
        prompt,
        description: request.description,
        model: request.model,
        max_turns: request.max_turns,
        working_dir: validated_working_dir,
        extra_args: request.extra_args,
        spawned_by: request.spawned_by,
        timeout_secs: request.timeout_secs,
    };

    let response = state
        .manager
        .spawn(spawn_request)
        .await
        .map_err(|e| AppError::Internal(e.to_string()))?;

    // Include sanitization info in error if there was suspicious content
    if let Some(result) = sanitize_result {
        if result.had_suspicious && response.error.is_none() {
            tracing::debug!(
                detections = result.detections.len(),
                "Content was sanitized before processing"
            );
        }
    }

    Ok(Json(response))
}

/// Unified spawn request - simple interface, orchestrator handles the rest
#[derive(Debug, Deserialize)]
pub struct UnifiedSpawnRequest {
    /// Agent class: "agent", "capo", or "soldier"
    pub agent_class: AgentClass,

    /// Agent type (research, trading, coder, etc.) or domain for capos
    pub agent_type: String,

    /// The task/mandate to execute
    pub task: String,

    /// For soldiers: which capo they report to (optional)
    pub capo: Option<String>,

    /// Who/what is spawning this
    pub spawned_by: Option<String>,

    /// Override max turns (uses config default if not set)
    pub max_turns: Option<u32>,

    /// Override timeout (uses config default if not set)
    pub timeout_secs: Option<u64>,

    /// Override model
    pub model: Option<String>,

    /// Additional variables to inject into prompt
    #[serde(default)]
    pub variables: HashMap<String, String>,

    /// Write result to file (default: true)
    #[serde(default = "default_true")]
    pub write_result: bool,

    /// Link this spawn to a kanban task ID
    pub task_id: Option<u32>,

    /// Domain of the kanban task (defaults to agent_type for capos)
    pub task_domain: Option<String>,
}

/// Response from unified spawn
#[derive(Debug, Serialize)]
pub struct UnifiedSpawnResponse {
    /// Process ID
    pub process_id: Uuid,

    /// Status
    pub status: crate::process::ProcessStatus,

    /// The result text
    pub result: Option<String>,

    /// Error if failed
    pub error: Option<String>,

    /// Usage metrics
    pub usage: Option<ProcessUsage>,

    /// Path to result file (if written)
    pub result_file: Option<String>,

    /// Path to log file
    pub log_file: Option<String>,

    /// Agent info
    pub agent: AgentInfo,

    /// Linked task info (if task_id was provided)
    pub linked_task: Option<LinkedTaskInfo>,

    /// OS exit code from the child process (None if process didn't start or was killed by signal)
    #[serde(skip_serializing_if = "Option::is_none")]
    pub exit_code: Option<i32>,
}

#[derive(Debug, Serialize)]
pub struct LinkedTaskInfo {
    pub domain: String,
    pub task_id: u32,
    pub ticket_id: Option<String>,
}

#[derive(Debug, Serialize)]
pub struct AgentInfo {
    pub class: AgentClass,
    pub agent_type: String,
    pub max_turns: u32,
    pub timeout_secs: u64,
    pub tools: Vec<String>,
}

/// Request to resume a session that hit max turns
#[derive(Debug, Deserialize)]
pub struct ResumeRequest {
    pub session_id: String,
    #[serde(default)]
    pub additional_prompt: Option<String>,
    #[serde(default)]
    pub max_turns: Option<u32>,
}

/// Resume a session that hit max turns
pub async fn resume_session(
    State(state): State<Arc<AppState>>,
    Json(request): Json<ResumeRequest>,
) -> Result<Json<serde_json::Value>, AppError> {
    tracing::info!(
        session_id = %request.session_id,
        max_turns = ?request.max_turns,
        "Resume session request"
    );

    let response = state
        .manager
        .resume_session(
            &request.session_id,
            request.additional_prompt.as_deref(),
            request.max_turns,
        )
        .await
        .map_err(|e| AppError::Internal(e.to_string()))?;

    // Mark as resumed in the database
    if let Err(e) = state
        .manager
        .store()
        .mark_max_turns_resumed(&request.session_id, &response.process_id.to_string())
        .await
    {
        tracing::warn!(error = %e, "Failed to mark max_turns hit as resumed");
    }

    Ok(Json(serde_json::json!({
        "process_id": response.process_id.to_string(),
        "status": format!("{:?}", response.status).to_lowercase(),
        "result": response.result,
        "error": response.error,
        "usage": response.usage,
    })))
}

/// Get list of max_turns hits for diagnostics
pub async fn get_max_turns_hits(
    State(state): State<Arc<AppState>>,
    Query(params): Query<std::collections::HashMap<String, String>>,
) -> Result<Json<Vec<crate::store::MaxTurnsHit>>, AppError> {
    let limit = params
        .get("limit")
        .and_then(|l| l.parse().ok());

    let task_type = params.get("task_type");
    let unresolved_only = params.get("unresolved").map(|v| v == "true").unwrap_or(false);

    let hits = if unresolved_only {
        state.manager.store().get_unresolved_max_turns_hits().await
    } else if let Some(tt) = task_type {
        state.manager.store().get_max_turns_hits_by_task_type(tt).await
    } else {
        state.manager.store().get_max_turns_hits(limit).await
    }
    .map_err(|e| AppError::Internal(e.to_string()))?;

    Ok(Json(hits))
}

/// Unified spawn endpoint - handles everything automatically
pub async fn unified_spawn(
    State(state): State<Arc<AppState>>,
    Json(request): Json<UnifiedSpawnRequest>,
) -> Result<Json<UnifiedSpawnResponse>, AppError> {
    let timestamp = Utc::now();

    // Re-read agent config from disk on every spawn to pick up changes
    // without requiring an orchestrator restart.
    let fresh_agents = crate::agents::AgentRegistry::from_file(state.agents.config_path())
        .map_err(|e| {
            tracing::error!(error = %e, "Failed to reload agent config from disk, falling back to cached config");
            AppError::Internal(format!("Failed to reload agent config: {}", e))
        });

    // Use fresh config if reload succeeded, otherwise fall back to cached
    let agents_ref: &crate::agents::AgentRegistry = match &fresh_agents {
        Ok(fresh) => fresh,
        Err(_) => {
            tracing::warn!("Using cached agent config due to reload failure");
            &state.agents
        }
    };

    // Get agent config
    let config = agents_ref
        .get(request.agent_class, &request.agent_type)
        .ok_or_else(|| {
            AppError::NotFound(format!(
                "Unknown {} type: {}",
                request.agent_class.as_str(),
                request.agent_type
            ))
        })?;

    let max_turns = request.max_turns.unwrap_or(config.max_turns);
    let timeout_secs = request.timeout_secs.unwrap_or(config.timeout_secs);
    let tools = config.tools.clone();

    tracing::info!(
        class = %request.agent_class.as_str(),
        agent_type = %request.agent_type,
        task = %request.task,
        max_turns = max_turns,
        timeout_secs = timeout_secs,
        "Unified spawn request"
    );

    // Build task type for metrics
    let task_type = match request.agent_class {
        AgentClass::Agent => request.agent_type.clone(),
        AgentClass::Capo => format!("capo-{}", request.agent_type),
        AgentClass::Soldier => {
            if let Some(ref capo) = request.capo {
                format!("soldier-{}-{}", capo, request.agent_type)
            } else {
                format!("soldier-{}", request.agent_type)
            }
        }
    };

    // Build prompt from templates
    let mut prompt = String::new();
    let mut variables = request.variables.clone();

    // Add standard variables
    variables.insert("DOMAIN".into(), request.agent_type.clone());
    variables.insert("TYPE".into(), request.agent_type.clone());
    variables.insert("TASK".into(), request.task.clone());
    variables.insert("MANDATE".into(), request.task.clone());

    // Inject auth token so agents can make authenticated API calls
    if let Ok(token) = std::env::var("ORCHESTRATOR_AUTH_TOKEN") {
        variables.insert("AUTH_TOKEN".into(), token);
    }

    // Inject turn budget so agents know when to wind down
    variables.insert("MAX_TURNS".into(), max_turns.to_string());

    // 1. Global prepend (if configured)
    if !state.agents.global.prepend.is_empty() {
        if let Some(template) = state.prompts.get(&state.agents.global.prepend).await {
            prompt.push_str(&template.render(&variables));
            prompt.push_str("\n\n");
        }
    }

    // 2. Base prompt for this hierarchy type (e.g., capo-base for capos)
    let (base_prompt_name, specific_prompt_name) = state.agents.get_prompts(request.agent_class, &request.agent_type);

    if let Some(base_name) = base_prompt_name {
        if let Some(template) = state.prompts.get(base_name).await {
            prompt.push_str(&template.render(&variables));
            prompt.push_str("\n\n");
        } else {
            tracing::warn!(prompt = %base_name, "Base prompt template not found");
        }
    }

    // 3. Specific prompt for this agent type (e.g., capo-trading for trading capo)
    if let Some(specific_name) = specific_prompt_name {
        if let Some(template) = state.prompts.get(specific_name).await {
            prompt.push_str(&template.render(&variables));
            prompt.push_str("\n\n");
        } else {
            tracing::warn!(prompt = %specific_name, "Specific prompt template not found");
        }
    }

    // 4. Global append (if configured)
    if !state.agents.global.append.is_empty() {
        if let Some(template) = state.prompts.get(&state.agents.global.append).await {
            prompt.push_str(&template.render(&variables));
            prompt.push_str("\n\n");
        }
    }

    // 5. Inject documentation index (dynamically scanned from docs/ directory)
    let doc_index = scan_docs_directory("docs").await;
    if !doc_index.entries.is_empty() {
        prompt.push_str(&doc_index.to_markdown());
        prompt.push_str("\n");
    }

    // 6. Inject learning context (PHASE 1 is automatic - agent doesn't hunt for files)
    let agent_class_str = match request.agent_class {
        AgentClass::Agent => "agent",
        AgentClass::Capo => "capo",
        AgentClass::Soldier => "soldier",
    };
    let learning_context = load_learning_context(&request.agent_type, agent_class_str).await;
    prompt.push_str(&learning_context.to_markdown());

    // 6.5. Inject context files (coding ideals, library catalog, etc.)
    let context_files = state.agents.get_context_files(request.agent_class, &request.agent_type);
    let context_files = sanitize::filter_context_files(&context_files);
    if !context_files.is_empty() {
        prompt.push_str("\n## Injected Context\n\n");
        prompt.push_str("The following reference documents are auto-injected. Do NOT re-read these files.\n\n");
        let mut total_injected_bytes = 0usize;
        for file_path in &context_files {
            match tokio::fs::read_to_string(file_path).await {
                Ok(content) => {
                    let filename = std::path::Path::new(file_path)
                        .file_name()
                        .and_then(|f| f.to_str())
                        .unwrap_or(file_path);
                    prompt.push_str(&format!("### {}\n\n{}\n\n", filename, content));
                    total_injected_bytes += content.len();
                    tracing::debug!(file = %file_path, bytes = content.len(), "Injected context file");
                }
                Err(e) => {
                    tracing::warn!(file = %file_path, error = %e, "Failed to read context file, skipping");
                }
            }
        }
        tracing::info!(
            files = context_files.len(),
            total_bytes = total_injected_bytes,
            class = %agent_class_str,
            agent_type = %request.agent_type,
            "Context injection complete"
        );
    }

    // 7. Inject objective context chain (if task is linked to an objective)
    if let Some(task_id) = request.task_id {
        let domain = request.task_domain.as_ref().unwrap_or(&request.agent_type);
        if let Some(ref objectives) = state.objectives {
            match objectives.get_task_objective(domain, task_id).await {
                Ok(Some(objective_id)) => {
                    match objectives.get_chain(&objective_id).await {
                        Ok(chain) => {
                            if !chain.is_empty() {
                                let context_md = chain.to_markdown();
                                prompt.push_str(&context_md);
                                prompt.push_str("\n\n");
                                tracing::debug!(
                                    task_id = task_id,
                                    objective_id = %objective_id,
                                    "Injected objective context chain"
                                );
                            }
                        }
                        Err(e) => {
                            tracing::warn!(error = %e, "Failed to get objective chain");
                        }
                    }
                }
                Ok(None) => {
                    // Task not linked to objective, that's fine
                }
                Err(e) => {
                    tracing::warn!(error = %e, "Failed to get task objective");
                }
            }
        }
    }

    // 8. Add task section if not already in prompt
    if !prompt.contains(&request.task) && !prompt.contains("{{TASK}}") && !prompt.contains("{{MANDATE}}") {
        prompt.push_str(&format!(
            "## {}\n{}\n\n",
            match request.agent_class {
                AgentClass::Agent => "Specific Task",
                AgentClass::Capo => "Mandate",
                AgentClass::Soldier => "Task",
            },
            request.task
        ));
    }

    // 9. Global suffix (text appended to all prompts)
    if !state.agents.global.suffix.is_empty() {
        prompt.push_str(&state.agents.global.suffix);
    }

    // Sanitize (applies to both modes)
    let sanitize_result = sanitize::sanitize(&prompt);
    if sanitize_result.had_suspicious {
        tracing::warn!(
            task_type = %task_type,
            detections = ?sanitize_result.detections,
            "Suspicious content sanitized"
        );
    }
    let prompt = sanitize_result.content;

    // Generate file paths
    let result_path = state.output.result_path(
        request.agent_class,
        &request.agent_type,
        timestamp,
        request.capo.as_deref(),
    );
    let log_path = state.output.log_path(
        request.agent_class,
        &request.agent_type,
        timestamp,
        request.capo.as_deref(),
    );

    // Write log header
    state
        .output
        .write_log_header(
            &log_path,
            request.agent_class,
            &request.agent_type,
            &request.task,
            max_turns,
            &tools,
            request.capo.as_deref(),
        )
        .await
        .map_err(|e| AppError::Internal(e.to_string()))?;

    // Update activity tracking - start
    state
        .output
        .activity_start(
            request.agent_class,
            &request.agent_type,
            &request.task,
            request.capo.as_deref(),
        )
        .await
        .ok();

    // Update capo status if spawning a capo
    if request.agent_class == AgentClass::Capo {
        state
            .output
            .capo_status(&request.agent_type, "start", Some(&request.task))
            .await
            .ok();
    }

    // Determine task domain early (needed for worktree creation)
    let task_domain = request.task_domain.clone().unwrap_or_else(|| {
        match request.agent_class {
            AgentClass::Capo => request.agent_type.clone(),
            AgentClass::Soldier => request.capo.clone().unwrap_or_else(|| request.agent_type.clone()),
            AgentClass::Agent => request.agent_type.clone(),
        }
    });

    // Handle worktree creation for coder soldiers with task_id
    let (working_dir, worktree_ticket_id) = if request.agent_class == AgentClass::Soldier
        && request.agent_type == "coder"
        && request.task_id.is_some()
        && state.worktree.is_some()
    {
        let task_id = request.task_id.unwrap();

        // Allocate ticket ID first
        let ticket_id = if let Some(ref boards) = state.boards {
            boards
                .allocate_ticket_id(&task_domain, task_id)
                .await
                .map_err(|e| AppError::Internal(format!("Failed to allocate ticket ID: {}", e)))?
        } else {
            // Generate a synthetic ticket ID if boards not enabled
            format!("{}-{:03}", task_domain.to_uppercase(), task_id)
        };

        let worktree_mgr = state.worktree.as_ref().unwrap();

        // Create or reuse worktree
        match worktree_mgr.ensure_worktree(&ticket_id) {
            Ok(info) => {
                tracing::info!(
                    ticket_id = ticket_id,
                    worktree_path = %info.worktree_path.display(),
                    branch = info.branch_name,
                    "Using worktree for coder soldier"
                );

                // Track worktree state in database
                let worktree_state = WorktreeStateRow {
                    domain: task_domain.clone(),
                    task_id,
                    ticket_id: ticket_id.clone(),
                    branch_name: info.branch_name.clone(),
                    worktree_path: info.worktree_path.display().to_string(),
                    state: WorktreeState::Active,
                    pr_number: None,
                    pr_url: None,
                    created_at: Utc::now(),
                    updated_at: Utc::now(),
                };

                state
                    .manager
                    .store()
                    .upsert_worktree_state(&worktree_state)
                    .await
                    .ok();

                (info.worktree_path.display().to_string(), Some(ticket_id))
            }
            Err(e) => {
                tracing::warn!(
                    ticket_id = ticket_id,
                    error = %e,
                    "Failed to create worktree, falling back to repo root"
                );
                (state.output.base_dir().display().to_string(), None)
            }
        }
    } else {
        (state.output.base_dir().display().to_string(), None)
    };

    // Build spawn request
    let spawn_request = SpawnRequest {
        task_type: task_type.clone(),
        prompt,
        description: Some(request.task.clone()),
        model: request.model.clone(),
        max_turns: Some(max_turns),
        working_dir: Some(working_dir),
        extra_args: Some(vec![
            "--allowedTools".into(),
            tools.join(","),
        ]),
        spawned_by: request.spawned_by.clone(),
        timeout_secs: Some(timeout_secs),
    };

    // Spawn the process
    let response = state
        .manager
        .spawn(spawn_request)
        .await
        .map_err(|e| AppError::Internal(e.to_string()))?;

    // Determine completion status
    let status_str = match response.status {
        crate::process::ProcessStatus::Completed => "completed",
        crate::process::ProcessStatus::Failed => "failed",
        crate::process::ProcessStatus::Killed => "killed",
        crate::process::ProcessStatus::TimedOut => "timed_out",
        _ => "unknown",
    };

    // Write result file
    let result_file_str = if request.write_result {
        if let Some(ref result) = response.result {
            state
                .output
                .write_result(&result_path, result)
                .await
                .map_err(|e| AppError::Internal(e.to_string()))?;

            // Create latest symlink
            state
                .output
                .create_latest_symlink(
                    request.agent_class,
                    &request.agent_type,
                    &result_path,
                    request.capo.as_deref(),
                )
                .await
                .ok();

            Some(result_path.display().to_string())
        } else {
            None
        }
    } else {
        None
    };

    // Append result to log
    if let Some(ref result) = response.result {
        state
            .output
            .append_log(&log_path, &format!("\n=== Result ===\n{}\n", result))
            .await
            .ok();
    }

    // Update activity tracking - done
    state
        .output
        .activity_done(
            request.agent_class,
            &request.agent_type,
            status_str,
            request.capo.as_deref(),
        )
        .await
        .ok();

    // Update capo status if capo completed
    if request.agent_class == AgentClass::Capo {
        let capo_status = if response.status == crate::process::ProcessStatus::Completed {
            "complete"
        } else {
            "idle"
        };
        state
            .output
            .capo_status(&request.agent_type, capo_status, None)
            .await
            .ok();
    }

    // Handle task linking if task_id was provided
    let linked_task = if let Some(task_id) = request.task_id {
        // Use the ticket_id from worktree creation if available, otherwise allocate
        let ticket_id = if let Some(ref tid) = worktree_ticket_id {
            Some(tid.clone())
        } else if let Some(ref boards) = state.boards {
            boards
                .allocate_ticket_id(&task_domain, task_id)
                .await
                .ok()
        } else {
            None
        };

        // Link process to task in database
        state
            .manager
            .store()
            .link_process_to_task(response.process_id, &task_domain, task_id, ticket_id.as_deref())
            .await
            .ok();

        // Update task metrics if usage data is available
        if let Some(ref usage) = response.usage {
            let total_tokens = usage.tokens_in
                + usage.tokens_out
                + usage.cache_read_tokens
                + usage.cache_creation_tokens;

            state
                .manager
                .store()
                .update_task_metrics(
                    &task_domain,
                    task_id,
                    ticket_id.as_deref(),
                    total_tokens,
                    usage.cost_usd,
                    usage.duration_ms,
                    usage.started_at,
                    usage.ended_at,
                )
                .await
                .ok();
        }

        // Auto-update task started_at if this is the first spawn
        if let Some(ref boards) = state.boards {
            if let Ok(Some(task)) = boards.get_task(&task_domain, task_id).await {
                if task.started_at.is_none() && task.status == TaskStatus::Backlog {
                    // Transition to in_progress
                    boards
                        .transition_task(&task_domain, task_id, TaskStatus::InProgress, None)
                        .await
                        .ok();

                    tracing::info!(
                        domain = task_domain,
                        task_id = task_id,
                        "Auto-transitioned task to in_progress on first spawn"
                    );
                }
            }
        }

        tracing::info!(
            process_id = %response.process_id,
            task_domain = task_domain,
            task_id = task_id,
            ticket_id = ?ticket_id,
            "Linked spawn to kanban task"
        );

        Some(LinkedTaskInfo {
            domain: task_domain,
            task_id,
            ticket_id,
        })
    } else {
        None
    };

    Ok(Json(UnifiedSpawnResponse {
        process_id: response.process_id,
        status: response.status,
        result: response.result,
        error: response.error,
        usage: response.usage,
        result_file: result_file_str,
        log_file: Some(log_path.display().to_string()),
        agent: AgentInfo {
            class: request.agent_class,
            agent_type: request.agent_type.clone(),
            max_turns,
            timeout_secs,
            tools,
        },
        linked_task,
        exit_code: response.exit_code,
    }))
}

/// List all available agent types
pub async fn list_agent_types(State(state): State<Arc<AppState>>) -> Json<AgentTypesResponse> {
    let mut types = Vec::new();

    // Agents
    for name in state.agents.list_agents() {
        if let Some(config) = state.agents.get_agent(name) {
            types.push(AgentTypeSummary {
                name: name.to_string(),
                class: AgentClass::Agent,
                description: config.description.clone(),
                max_turns: config.max_turns,
                tools: config.tools.clone(),
            });
        }
    }

    // Capos
    for name in state.agents.list_capos() {
        if let Some(config) = state.agents.get_capo(name) {
            types.push(AgentTypeSummary {
                name: name.to_string(),
                class: AgentClass::Capo,
                description: config.description.clone(),
                max_turns: config.max_turns,
                tools: config.tools.clone(),
            });
        }
    }

    // Soldiers
    for name in state.agents.list_soldiers() {
        if let Some(config) = state.agents.get_soldier(name) {
            types.push(AgentTypeSummary {
                name: name.to_string(),
                class: AgentClass::Soldier,
                description: config.description.clone(),
                max_turns: config.max_turns,
                tools: config.tools.clone(),
            });
        }
    }

    Json(AgentTypesResponse { types })
}

#[derive(Serialize)]
pub struct AgentTypesResponse {
    pub types: Vec<AgentTypeSummary>,
}

/// Get status of agents by domain (replaces capo-status.sh)
pub async fn get_agents_status(State(state): State<Arc<AppState>>) -> Json<AgentsStatusResponse> {
    let active = state.manager.list_active().await;
    // Get domains from agents.toml (single source of truth)
    let domains = state.agents.list_capos();

    let mut statuses = Vec::new();
    for domain in domains {
        // Find active capo process for this domain
        let capo_task_type = format!("capo-{}", domain);
        let active_capo = active.iter().find(|p| p.task_type == capo_task_type);

        // Find active soldier processes for this domain
        let soldier_prefix = format!("soldier-{}", domain);
        let active_soldiers: Vec<_> = active.iter()
            .filter(|p| p.task_type.starts_with(&soldier_prefix))
            .collect();

        let status = if let Some(capo) = active_capo {
            DomainStatus {
                domain: domain.to_string(),
                status: "working".to_string(),
                capo_process_id: Some(capo.id.to_string()),
                capo_task: capo.description.clone(),
                capo_started_at: capo.started_at,
                active_soldiers: active_soldiers.len(),
            }
        } else {
            DomainStatus {
                domain: domain.to_string(),
                status: "idle".to_string(),
                capo_process_id: None,
                capo_task: None,
                capo_started_at: None,
                active_soldiers: active_soldiers.len(),
            }
        };
        statuses.push(status);
    }

    // Gather stats from loop controller if available
    let (empty_result_stats, nonzero_exit_stats) = if let Some(ref lc) = state.loop_controller {
        let cb = lc.get_circuit_breaker_status().await;
        (
            Some(EmptyResultStats {
                total: cb.empty_results_total,
                this_cycle: cb.empty_results_this_cycle,
                by_type: cb.empty_results_by_type.clone(),
            }),
            Some(NonzeroExitStats {
                total: cb.nonzero_exit_total,
                this_cycle: cb.nonzero_exit_this_cycle,
                by_type: cb.nonzero_exits_by_type,
            }),
        )
    } else {
        (None, None)
    };

    Json(AgentsStatusResponse {
        domains: statuses,
        empty_result_stats,
        nonzero_exit_stats,
    })
}

#[derive(Serialize)]
pub struct AgentsStatusResponse {
    pub domains: Vec<DomainStatus>,
    /// Empty result tracking stats (available when loop controller is enabled)
    #[serde(skip_serializing_if = "Option::is_none")]
    pub empty_result_stats: Option<EmptyResultStats>,
    /// Non-zero exit code tracking stats (available when loop controller is enabled)
    #[serde(skip_serializing_if = "Option::is_none")]
    pub nonzero_exit_stats: Option<NonzeroExitStats>,
}

/// Stats on agents that produced empty (0-byte) results
#[derive(Serialize)]
pub struct EmptyResultStats {
    /// Total empty results this session
    pub total: u64,
    /// Empty results in the current cycle
    pub this_cycle: u64,
    /// Empty result counts per agent type (e.g. "soldier-development-coder" -> 3)
    pub by_type: std::collections::HashMap<String, u64>,
}

/// Stats on agents that exited with non-zero exit codes (crashes)
#[derive(Serialize)]
pub struct NonzeroExitStats {
    /// Total non-zero exits this session
    pub total: u64,
    /// Non-zero exits in the current cycle
    pub this_cycle: u64,
    /// Non-zero exit counts per agent type (e.g. "soldier-development-coder" -> 2)
    pub by_type: std::collections::HashMap<String, u64>,
}

#[derive(Serialize)]
pub struct DomainStatus {
    pub domain: String,
    pub status: String,
    pub capo_process_id: Option<String>,
    pub capo_task: Option<String>,
    pub capo_started_at: Option<chrono::DateTime<chrono::Utc>>,
    pub active_soldiers: usize,
}
