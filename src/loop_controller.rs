//! Loop Controller - manages the autonomous agent spawning loop
//!
//! This provides a background task that periodically checks on capos and spawns
//! agents as needed (similar to underboss-heartbeat.sh but in Rust).

use crate::agents::AgentRegistry;
use crate::board_store::BoardStore;
use crate::docs::scan_docs_directory;
use crate::learnings::load_learning_context;
use crate::manager::ProcessManager;
use crate::prompts::PromptRegistry;
use crate::sanitize;
use crate::underboss::{self, UnderbossConfig, UnderbossReport};
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use tokio::sync::RwLock;
use tracing::{error, info, warn};

/// Circuit breaker configuration
pub const MAX_CONSECUTIVE_FAILURES: u32 = 5;
pub const MAX_CONCURRENT_PROCESSES: usize = 10;
pub const BACKOFF_BASE_SECS: u64 = 60;

/// Loop controller state
pub struct LoopController {
    /// Whether the loop is enabled
    enabled: AtomicBool,
    /// Current status info
    status: RwLock<LoopStatus>,
    /// Interval between cycles in seconds
    interval_secs: u64,
    /// Circuit breaker state
    circuit_breaker: RwLock<CircuitBreakerState>,
    /// DEPRECATED: LLM underboss spawn eliminated. Kept for spawn_llm_underboss dead code.
    #[allow(dead_code)]
    underboss_interval: u64,
    /// Mandate dedup: hash + cycle number of last mandate assigned per domain.
    /// If the mandate hash hasn't changed AND it's within the staleness window, skip re-spawning.
    last_mandate_hashes: RwLock<std::collections::HashMap<String, (u64, u64)>>,
    /// Maximum cycles before a mandate is considered stale and re-spawned regardless.
    /// Default: 3 cycles (~1 hour at 20-min intervals).
    mandate_max_age_cycles: u64,
}

/// Circuit breaker state for loop protection
#[derive(Clone, Serialize, Deserialize, Default)]
pub struct CircuitBreakerState {
    /// Consecutive cycle failures
    pub consecutive_failures: u32,
    /// Per-domain consecutive failures
    pub domain_failures: std::collections::HashMap<String, u32>,
    /// Whether circuit breaker has tripped
    pub tripped: bool,
    /// When circuit breaker tripped
    pub tripped_at: Option<DateTime<Utc>>,
    /// Reason for trip
    pub trip_reason: Option<String>,
    /// Current backoff multiplier
    pub backoff_multiplier: u32,
    /// Total spawn failures this session
    pub total_spawn_failures: u64,
    /// Total successful spawns this session
    pub total_spawn_successes: u64,
    /// PHASE 3 validation failures this session
    pub phase3_failures: u64,
    /// PHASE 3 validation successes this session
    pub phase3_successes: u64,
    /// Empty (0-byte) results detected this session
    pub empty_results_total: u64,
    /// Empty results detected in the current cycle
    pub empty_results_this_cycle: u64,
    /// Empty results per soldier/agent type (e.g. "soldier-development-coder" -> 3)
    pub empty_results_by_type: std::collections::HashMap<String, u64>,
    /// Total stale in_progress tasks auto-reset to backlog this session
    pub stale_tasks_reset_total: u64,
    /// Stale in_progress tasks reset in the current cycle
    pub stale_tasks_reset_this_cycle: u64,
    /// Total non-zero exit code processes this session
    pub nonzero_exit_total: u64,
    /// Non-zero exit code processes in the current cycle
    pub nonzero_exit_this_cycle: u64,
    /// Non-zero exit counts per agent type (e.g. "soldier-development-coder" -> 2)
    pub nonzero_exits_by_type: std::collections::HashMap<String, u64>,
}

/// Loop status for API responses
#[derive(Clone, Serialize, Deserialize)]
pub struct LoopStatus {
    pub enabled: bool,
    pub last_cycle_at: Option<DateTime<Utc>>,
    pub cycle_count: u64,
    pub last_error: Option<String>,
    pub enabled_at: Option<DateTime<Utc>>,
    pub disabled_at: Option<DateTime<Utc>>,
    pub disabled_by: Option<String>,
    pub interval_secs: u64,
    /// Circuit breaker status
    pub circuit_breaker: CircuitBreakerState,
}

impl Default for LoopStatus {
    fn default() -> Self {
        Self {
            enabled: false,
            last_cycle_at: None,
            cycle_count: 0,
            last_error: None,
            enabled_at: None,
            disabled_at: Some(Utc::now()),
            disabled_by: Some("startup".to_string()),
            interval_secs: 1200, // 20 minutes default
            circuit_breaker: CircuitBreakerState::default(),
        }
    }
}

impl LoopController {
    /// Create a new loop controller (disabled by default)
    pub fn new(interval_secs: u64) -> Self {
        Self {
            enabled: AtomicBool::new(false),
            status: RwLock::new(LoopStatus {
                interval_secs,
                ..Default::default()
            }),
            interval_secs,
            circuit_breaker: RwLock::new(CircuitBreakerState::default()),
            underboss_interval: 6, // Every 6 cycles (~2 hours at 20 min intervals)
            last_mandate_hashes: RwLock::new(std::collections::HashMap::new()),
            mandate_max_age_cycles: 6,
        }
    }

    /// Get the underboss LLM spawn interval (every Nth cycle)
    #[allow(dead_code)]
    pub fn underboss_interval(&self) -> u64 {
        self.underboss_interval
    }

    /// Check if a mandate is a duplicate of the last one assigned for this domain.
    /// Returns true if the mandate should be skipped (duplicate AND not stale).
    pub async fn is_duplicate_mandate(&self, domain: &str, mandate: &str) -> bool {
        use std::collections::hash_map::DefaultHasher;
        use std::hash::{Hash, Hasher};

        let mut hasher = DefaultHasher::new();
        mandate.hash(&mut hasher);
        let hash = hasher.finish();

        let current_cycle = self.status.read().await.cycle_count;
        let hashes = self.last_mandate_hashes.read().await;
        if let Some((last_hash, recorded_cycle)) = hashes.get(domain) {
            if *last_hash != hash {
                return false; // Mandate changed
            }
            // Same mandate — check if it's stale (too many cycles since last spawn)
            let age = current_cycle.saturating_sub(*recorded_cycle);
            if age >= self.mandate_max_age_cycles {
                info!(
                    domain = domain,
                    age_cycles = age,
                    max_age = self.mandate_max_age_cycles,
                    "Mandate unchanged but stale, forcing re-spawn"
                );
                return false; // Force re-spawn
            }
            true // Duplicate and fresh enough — skip
        } else {
            false // Never seen — not a duplicate
        }
    }

    /// Record a mandate as assigned for dedup tracking.
    pub async fn record_mandate(&self, domain: &str, mandate: &str) {
        use std::collections::hash_map::DefaultHasher;
        use std::hash::{Hash, Hasher};

        let mut hasher = DefaultHasher::new();
        mandate.hash(&mut hasher);
        let hash = hasher.finish();

        let current_cycle = self.status.read().await.cycle_count;
        let mut hashes = self.last_mandate_hashes.write().await;
        hashes.insert(domain.to_string(), (hash, current_cycle));
    }

    /// Clear mandate dedup cache for a domain (forces re-spawn next cycle).
    pub async fn clear_mandate_cache(&self, domain: Option<&str>) {
        let mut hashes = self.last_mandate_hashes.write().await;
        match domain {
            Some(d) => { hashes.remove(d); }
            None => hashes.clear(),
        }
    }

    /// Check if the loop is enabled
    pub fn is_enabled(&self) -> bool {
        self.enabled.load(Ordering::SeqCst)
    }

    /// Enable the loop
    pub async fn enable(&self, reason: Option<String>) {
        self.enabled.store(true, Ordering::SeqCst);
        let mut status = self.status.write().await;
        status.enabled = true;
        status.enabled_at = Some(Utc::now());
        status.disabled_at = None;
        status.disabled_by = None;

        // Reset circuit breaker on enable
        let mut cb = self.circuit_breaker.write().await;
        cb.consecutive_failures = 0;
        cb.tripped = false;
        cb.tripped_at = None;
        cb.trip_reason = None;
        cb.backoff_multiplier = 1;

        info!(reason = ?reason, "Loop enabled, circuit breaker reset");
    }

    /// Disable the loop
    pub async fn disable(&self, by: Option<String>, reason: Option<String>) {
        self.enabled.store(false, Ordering::SeqCst);
        let mut status = self.status.write().await;
        status.enabled = false;
        status.disabled_at = Some(Utc::now());
        status.disabled_by = by;
        status.last_error = reason;
        info!(disabled_by = ?status.disabled_by, "Loop disabled");
    }

    /// Get current status
    pub async fn get_status(&self) -> LoopStatus {
        let status = self.status.read().await;
        let cb = self.circuit_breaker.read().await;
        LoopStatus {
            enabled: self.is_enabled(),
            circuit_breaker: cb.clone(),
            ..status.clone()
        }
    }

    /// Record a cycle completion
    pub async fn record_cycle(&self, error: Option<String>) {
        let mut status = self.status.write().await;
        let mut cb = self.circuit_breaker.write().await;

        status.last_cycle_at = Some(Utc::now());
        status.cycle_count += 1;
        status.last_error = error.clone();

        if error.is_some() {
            cb.consecutive_failures += 1;
            cb.backoff_multiplier = std::cmp::min(cb.backoff_multiplier * 2, 16);

            // Check if we should trip the circuit breaker
            if cb.consecutive_failures >= MAX_CONSECUTIVE_FAILURES {
                cb.tripped = true;
                cb.tripped_at = Some(Utc::now());
                cb.trip_reason = Some(format!(
                    "Circuit breaker tripped: {} consecutive failures",
                    cb.consecutive_failures
                ));

                // Auto-disable the loop
                drop(cb);
                drop(status);
                self.disable(
                    Some("circuit_breaker".to_string()),
                    Some(format!("{} consecutive cycle failures", MAX_CONSECUTIVE_FAILURES)),
                ).await;

                error!(
                    consecutive_failures = MAX_CONSECUTIVE_FAILURES,
                    "Circuit breaker TRIPPED - loop auto-disabled"
                );
            }
        } else {
            // Success - reset consecutive failures
            cb.consecutive_failures = 0;
            cb.backoff_multiplier = 1;
        }
    }

    /// Record a spawn success
    pub async fn record_spawn_success(&self, domain: &str) {
        let mut cb = self.circuit_breaker.write().await;
        cb.total_spawn_successes += 1;
        cb.domain_failures.remove(domain);
    }

    /// Record a spawn failure
    pub async fn record_spawn_failure(&self, domain: &str) {
        let mut cb = self.circuit_breaker.write().await;
        cb.total_spawn_failures += 1;

        let domain_failures = cb.domain_failures.entry(domain.to_string()).or_insert(0);
        *domain_failures += 1;

        let failures = *domain_failures;
        let total = cb.total_spawn_failures;

        warn!(
            domain = domain,
            domain_consecutive_failures = failures,
            total_failures = total,
            "Spawn failure recorded"
        );
    }

    /// Record PHASE 3 validation result
    pub async fn record_phase3_result(&self, success: bool) {
        let mut cb = self.circuit_breaker.write().await;
        if success {
            cb.phase3_successes += 1;
        } else {
            cb.phase3_failures += 1;

            // Log if PHASE 3 failure rate is concerning
            let total = cb.phase3_successes + cb.phase3_failures;
            if total >= 5 {
                let failure_rate = cb.phase3_failures as f64 / total as f64;
                if failure_rate > 0.5 {
                    warn!(
                        phase3_failures = cb.phase3_failures,
                        phase3_successes = cb.phase3_successes,
                        failure_rate = %format!("{:.1}%", failure_rate * 100.0),
                        "High PHASE 3 failure rate - agents may not be learning"
                    );
                }
            }
        }
    }

    /// Record an empty (0-byte) result from a completed agent process.
    pub async fn record_empty_result(&self, task_type: &str, process_id: &str, domain: &str) {
        let mut cb = self.circuit_breaker.write().await;
        cb.empty_results_total += 1;
        cb.empty_results_this_cycle += 1;
        *cb.empty_results_by_type.entry(task_type.to_string()).or_insert(0) += 1;

        let type_count = cb.empty_results_by_type.get(task_type).copied().unwrap_or(0);

        warn!(
            task_type = task_type,
            process_id = process_id,
            domain = domain,
            empty_results_this_cycle = cb.empty_results_this_cycle,
            empty_results_total = cb.empty_results_total,
            empty_results_for_type = type_count,
            "Empty result detected: agent produced 0-byte output"
        );
    }

    /// Record a stale in_progress task being auto-reset to backlog.
    pub async fn record_stale_task_reset(&self, domain: &str, task_id: u32, task_desc: &str) {
        let mut cb = self.circuit_breaker.write().await;
        cb.stale_tasks_reset_total += 1;
        cb.stale_tasks_reset_this_cycle += 1;

        warn!(
            domain = domain,
            task_id = task_id,
            task = task_desc,
            stale_resets_this_cycle = cb.stale_tasks_reset_this_cycle,
            stale_resets_total = cb.stale_tasks_reset_total,
            "Stale in_progress task auto-reset to backlog"
        );
    }

    /// Record a non-zero exit code from a completed agent process.
    pub async fn record_nonzero_exit(&self, task_type: &str, process_id: &str, domain: &str, exit_code: i32) {
        let mut cb = self.circuit_breaker.write().await;
        cb.nonzero_exit_total += 1;
        cb.nonzero_exit_this_cycle += 1;
        *cb.nonzero_exits_by_type.entry(task_type.to_string()).or_insert(0) += 1;

        let type_count = cb.nonzero_exits_by_type.get(task_type).copied().unwrap_or(0);

        warn!(
            task_type = task_type,
            process_id = process_id,
            domain = domain,
            exit_code = exit_code,
            nonzero_exits_this_cycle = cb.nonzero_exit_this_cycle,
            nonzero_exits_total = cb.nonzero_exit_total,
            nonzero_exits_for_type = type_count,
            "Non-zero exit code: soldier process crashed"
        );
    }

    /// Reset per-cycle counters at the start of each cycle.
    pub async fn reset_cycle_counters(&self) {
        let mut cb = self.circuit_breaker.write().await;
        cb.empty_results_this_cycle = 0;
        cb.stale_tasks_reset_this_cycle = 0;
        cb.nonzero_exit_this_cycle = 0;
    }

    /// Check if we should spawn (respects max concurrent limit)
    pub async fn can_spawn(&self, current_active: usize) -> bool {
        if current_active >= MAX_CONCURRENT_PROCESSES {
            warn!(
                current_active = current_active,
                max = MAX_CONCURRENT_PROCESSES,
                "Max concurrent processes reached, skipping spawn"
            );
            return false;
        }

        let cb = self.circuit_breaker.read().await;
        if cb.tripped {
            warn!("Circuit breaker is tripped, skipping spawn");
            return false;
        }

        true
    }

    /// Get current backoff delay in seconds
    pub async fn get_backoff_secs(&self) -> u64 {
        let cb = self.circuit_breaker.read().await;
        BACKOFF_BASE_SECS * cb.backoff_multiplier as u64
    }

    /// Get the interval in seconds
    pub fn interval_secs(&self) -> u64 {
        self.interval_secs
    }

    /// Get circuit breaker status
    pub async fn get_circuit_breaker_status(&self) -> CircuitBreakerState {
        self.circuit_breaker.read().await.clone()
    }
}

/// Run the main loop (call this in a tokio::spawn)
pub async fn run_loop(
    controller: Arc<LoopController>,
    manager: Arc<ProcessManager>,
    prompts: Arc<PromptRegistry>,
    agents: Arc<AgentRegistry>,
    boards: Option<Arc<BoardStore>>,
    objectives: Option<Arc<crate::ObjectiveStore>>,
    worktree: Option<Arc<crate::worktree::WorktreeManager>>,
    results_dir: std::path::PathBuf,
) {
    let interval = std::time::Duration::from_secs(controller.interval_secs());

    info!(
        interval_secs = controller.interval_secs(),
        max_concurrent = MAX_CONCURRENT_PROCESSES,
        max_consecutive_failures = MAX_CONSECUTIVE_FAILURES,
        "Loop controller started with circuit breaker (waiting for enable signal)"
    );

    loop {
        // Wait for the interval (with backoff if there were failures)
        let backoff = controller.get_backoff_secs().await;
        let sleep_duration = if backoff > controller.interval_secs() {
            info!(backoff_secs = backoff, "Applying backoff delay");
            std::time::Duration::from_secs(backoff)
        } else {
            interval
        };
        tokio::time::sleep(sleep_duration).await;

        // Check if enabled
        if !controller.is_enabled() {
            continue;
        }

        // Check circuit breaker
        let cb_status = controller.get_circuit_breaker_status().await;
        if cb_status.tripped {
            warn!(
                tripped_at = ?cb_status.tripped_at,
                reason = ?cb_status.trip_reason,
                "Circuit breaker is tripped, loop paused"
            );
            continue;
        }

        info!(
            consecutive_failures = cb_status.consecutive_failures,
            total_spawn_failures = cb_status.total_spawn_failures,
            total_spawn_successes = cb_status.total_spawn_successes,
            "Running loop cycle..."
        );

        // Run the heartbeat cycle
        let result = run_heartbeat_cycle(
            &controller,
            &manager,
            &prompts,
            &agents,
            boards.as_ref().map(|b| b.as_ref()),
            objectives.as_ref().map(|o| o.as_ref()),
            worktree.as_deref(),
            &results_dir,
        )
        .await;

        match result {
            Ok(spawned) => {
                // Log empty results summary for this cycle
                let cb = controller.get_circuit_breaker_status().await;
                if cb.empty_results_this_cycle > 0 {
                    warn!(
                        empty_this_cycle = cb.empty_results_this_cycle,
                        empty_total = cb.empty_results_total,
                        "Cycle had empty (0-byte) agent results"
                    );
                }

                if cb.stale_tasks_reset_this_cycle > 0 {
                    warn!(
                        stale_resets_this_cycle = cb.stale_tasks_reset_this_cycle,
                        stale_resets_total = cb.stale_tasks_reset_total,
                        "Cycle had stale in_progress tasks auto-reset to backlog"
                    );
                }

                if cb.nonzero_exit_this_cycle > 0 {
                    warn!(
                        nonzero_exits_this_cycle = cb.nonzero_exit_this_cycle,
                        nonzero_exits_total = cb.nonzero_exit_total,
                        "Cycle had non-zero exit code agent crashes"
                    );
                }

                controller.record_cycle(None).await;
                info!(
                    spawned = spawned,
                    empty_results = cb.empty_results_this_cycle,
                    stale_resets = cb.stale_tasks_reset_this_cycle,
                    nonzero_exits = cb.nonzero_exit_this_cycle,
                    "Loop cycle complete"
                );

                // Log daily cost summary
                match manager.store().get_cost_summary().await {
                    Ok(summary) => {
                        info!(
                            cost_today_usd = format!("{:.2}", summary.today.cost_usd),
                            spawns_today = summary.today.spawns,
                            cost_24h_usd = format!("{:.2}", summary.last_24h.cost_usd),
                            spawns_24h = summary.last_24h.spawns,
                            domains_active = summary.by_domain_today.len(),
                            "Daily cost summary"
                        );

                        // Log per-domain breakdown if there's meaningful spend
                        if summary.today.cost_usd > 0.0 {
                            for dc in &summary.by_domain_today {
                                info!(
                                    domain = %dc.domain,
                                    cost_usd = format!("{:.2}", dc.total_cost_usd),
                                    spawns = dc.spawn_count,
                                    turns = dc.total_turns,
                                    "Domain cost breakdown"
                                );
                            }
                        }
                    }
                    Err(e) => {
                        warn!(error = %e, "Failed to fetch cost summary for cycle log");
                    }
                }
            }
            Err(e) => {
                controller.record_cycle(Some(e.to_string())).await;
                error!(error = %e, "Loop cycle failed");
            }
        }
    }
}

/// Run one heartbeat cycle - check capos and spawn idle ones
///
/// This function is public so it can be triggered manually via the API.
pub async fn run_heartbeat_cycle(
    controller: &LoopController,
    manager: &ProcessManager,
    prompts: &PromptRegistry,
    agents: &AgentRegistry,
    boards: Option<&BoardStore>,
    objectives: Option<&crate::ObjectiveStore>,
    worktree: Option<&crate::worktree::WorktreeManager>,
    results_dir: &std::path::Path,
) -> anyhow::Result<usize> {
    let mut spawned = 0;

    // Reset per-cycle counters (e.g., empty_results_this_cycle)
    controller.reset_cycle_counters().await;

    // === PRE-PHASE: Reap stale/zombie processes ===
    manager.reap_stale_processes().await;

    // === PRE-PHASE: Reset stale in_progress tasks ===
    if let Some(board_store) = boards {
        reset_stale_in_progress_tasks(controller, board_store).await;
    }

    // === PRE-PHASE: Prune stale worktrees ===
    if let (Some(wt_mgr), Some(board_store)) = (worktree, boards) {
        let max_age = std::time::Duration::from_secs(crate::worktree::STALE_WORKTREE_MAX_AGE_SECS);
        let pruned = crate::worktree::prune_stale_worktrees(wt_mgr, board_store, max_age).await;
        if pruned > 0 {
            info!(pruned = pruned, "Pruned stale worktrees in pre-phase");
        }
    }

    // === PHASE 0: Programmatic underboss cycle (runs every cycle, $0 cost) ===
    // All underboss work (stale resets, blocker resolution, cross-domain handoffs,
    // performance anomaly detection, backlog health) is handled programmatically.
    // LLM underboss spawn was eliminated — its remaining jobs (inbox interpretation,
    // cross-domain handoffs) are either handled by the boss directly or automated here.
    if let Some(board_store) = boards {
        let underboss_config = UnderbossConfig::default();
        let _report = underboss::run_underboss_cycle(&underboss_config, board_store, manager).await;
    }

    // === PHASE 1: Capo spawning loop ===
    // Get capo domains from agents.toml (single source of truth)
    for domain in agents.list_capos() {
        // Check max concurrent processes limit
        let active = manager.list_active().await;
        if !controller.can_spawn(active.len()).await {
            info!("Max concurrent processes reached, stopping spawn cycle");
            break;
        }

        // Early skip: check if board is archived/completed with no actionable work
        if let Some(board_store) = boards {
            if let Ok(board) = board_store.load_board(domain).await {
                if board.status == "archived" || board.status == "completed" {
                    let has_actionable = board.tasks.iter().any(|t| {
                        use crate::board::{Priority, TaskStatus};
                        matches!(t.status, TaskStatus::InProgress | TaskStatus::Review | TaskStatus::Blocked)
                            || (t.status == TaskStatus::Backlog
                                && matches!(t.priority, Priority::High | Priority::Medium))
                    });

                    if !has_actionable {
                        info!(
                            domain = domain,
                            board_status = %board.status,
                            "Skipping capo spawn — board is {} with no actionable work",
                            board.status
                        );
                        continue;
                    }
                }
            }
        }

        // Check if this capo is idle (no active processes for this domain)
        let capo_active = active.iter().any(|p| {
            p.description
                .as_ref()
                .map(|d| d.contains(&format!("capo-{}", domain)))
                .unwrap_or(false)
        });

        if capo_active {
            info!(domain = domain, "Capo already active, skipping");
            continue;
        }

        // Get the capo config
        let capo_config = match agents.get_capo(domain) {
            Some(c) => c,
            None => {
                warn!(domain = domain, "No capo config found");
                continue;
            }
        };

        // Build management mandate (board summary + strategic objectives)
        let mandate = if let Some(board_store) = boards {
            match build_domain_mandate(board_store, objectives, domain).await {
                Some(summary) => summary,
                None => {
                    // Board is empty — only spawn if there are active objectives to advance
                    let has_active_objectives = if let Some(obj_store) = objectives {
                        obj_store.list_by_domain(domain).await
                            .map(|objs| !objs.is_empty())
                            .unwrap_or(false)
                    } else {
                        false
                    };

                    if has_active_objectives {
                        "All current tasks are complete. Your strategic objectives still have work remaining. \
                         Review your objectives and create the next batch of tasks to advance them. \
                         Only create tasks for genuine work — do not create filler.".to_string()
                    } else {
                        info!(
                            domain = domain,
                            "No actionable work and no active objectives, skipping capo spawn"
                        );
                        continue;
                    }
                }
            }
        } else {
            info!(domain = domain, "No board configured, skipping capo spawn");
            continue;
        };

        // Mandate deduplication: skip if the mandate hasn't changed since last assignment.
        // This prevents the #1 waste of agent cycles — re-assigning completed work.
        if controller.is_duplicate_mandate(domain, &mandate).await {
            info!(
                domain = domain,
                "Mandate unchanged since last assignment, skipping (dedup)"
            );
            continue;
        }

        // Build the prompt
        let base_prompt = prompts.get("capo-base").await.map(|p| p.content.clone());
        let specific_prompt = prompts
            .get(&format!("capo-{}", domain))
            .await
            .map(|p| p.content.clone());

        let mut full_prompt = String::new();

        if let Some(bp) = base_prompt {
            full_prompt.push_str(&bp);
            full_prompt.push_str("\n\n");
        }

        if let Some(sp) = specific_prompt {
            full_prompt.push_str(&sp);
            full_prompt.push_str("\n\n");
        }

        // Inject documentation index (dynamically scanned from docs/ directory)
        let doc_index = scan_docs_directory("docs").await;
        if !doc_index.entries.is_empty() {
            full_prompt.push_str(&doc_index.to_markdown());
            full_prompt.push_str("\n");
        }

        // Inject learning context (PHASE 1 is automatic - capo doesn't hunt for files)
        // This guarantees all capos receive prior learnings from their domain.
        let capo_type = format!("capo-{}", domain);
        let learning_context = load_learning_context(&capo_type, "capo").await;
        full_prompt.push_str(&learning_context.to_markdown());

        // Inject auth token so capos can make authenticated API calls
        if let Ok(token) = std::env::var("ORCHESTRATOR_AUTH_TOKEN") {
            full_prompt = full_prompt.replace("{{AUTH_TOKEN}}", &token);
        }

        // Sanitize mandate text before interpolation (task descriptions from board data)
        let sanitize_result = sanitize::sanitize(&mandate);
        if sanitize_result.had_suspicious {
            warn!(
                domain = domain,
                detections = ?sanitize_result.detections,
                "Suspicious content sanitized from capo mandate"
            );
        }
        let mandate = sanitize::escape_template_markers(&sanitize_result.content);

        full_prompt.push_str("## Current Mandate\n\n");
        full_prompt.push_str(&mandate);
        full_prompt.push_str("\n\n");

        // Inject runtime context: recent results, active soldiers, bulletin messages
        // Escape template markers to prevent AUTH_TOKEN extraction (PI-01)
        let runtime_context = sanitize::escape_template_markers(
            &build_runtime_context(boards, manager, domain).await,
        );
        if !runtime_context.is_empty() {
            full_prompt.push_str(&runtime_context);
        }

        // Spawn the capo
        info!(domain = domain, "Spawning capo");

        // Final sanitize pass on the fully assembled prompt (PI-02)
        // Individual fields (mandate, runtime_context) are already sanitized,
        // but the full prompt may contain injected patterns that span field boundaries
        // or were introduced via template rendering. Matches the API spawn path (spawn.rs:582).
        let final_sanitize = sanitize::sanitize(&full_prompt);
        if final_sanitize.had_suspicious {
            warn!(
                domain = domain,
                detections = ?final_sanitize.detections,
                "Suspicious content sanitized from fully assembled capo prompt"
            );
        }
        let full_prompt = final_sanitize.content;

        // Build extra args for allowed tools
        let extra_args = if !capo_config.tools.is_empty() {
            Some(vec![
                "--allowedTools".to_string(),
                capo_config.tools.join(","),
            ])
        } else {
            None
        };

        let spawn_req = crate::process::SpawnRequest {
            task_type: format!("capo-{}", domain),
            prompt: full_prompt,
            description: Some(format!("capo-{}: {}", domain, mandate.chars().take(100).collect::<String>())),
            model: None, // Use default
            max_turns: Some(capo_config.max_turns),
            working_dir: None,
            extra_args,
            spawned_by: Some("loop-controller".to_string()),
            timeout_secs: Some(capo_config.timeout_secs),
        };

        match manager.spawn(spawn_req).await {
            Ok(response) => {
                let task_type = format!("capo-{}", domain);
                let process_id_str = response.process_id.to_string();

                // Check for non-zero exit code
                if let Some(code) = response.exit_code {
                    if code != 0 {
                        controller.record_nonzero_exit(
                            &task_type,
                            &process_id_str,
                            domain,
                            code,
                        ).await;
                    }
                }

                // Determine success based on status
                if response.status == crate::process::ProcessStatus::Failed {
                    controller.record_spawn_failure(domain).await;
                    warn!(
                        domain = domain,
                        process_id = %process_id_str,
                        exit_code = ?response.exit_code,
                        error = ?response.error,
                        "Capo process exited with failure"
                    );
                } else {
                    controller.record_spawn_success(domain).await;
                    controller.record_mandate(domain, &mandate).await;
                    info!(
                        domain = domain,
                        process_id = %process_id_str,
                        exit_code = ?response.exit_code,
                        "Capo spawned successfully"
                    );
                }

                // Check for empty result
                let result_is_empty = response.result
                    .as_ref()
                    .map(|r| r.trim().is_empty())
                    .unwrap_or(response.status == crate::process::ProcessStatus::Completed);
                if result_is_empty {
                    controller.record_empty_result(
                        &task_type,
                        &process_id_str,
                        domain,
                    ).await;
                }

                spawned += 1;

                // Stagger spawns to avoid overwhelming the system
                tokio::time::sleep(std::time::Duration::from_secs(30)).await;
            }
            Err(e) => {
                controller.record_spawn_failure(domain).await;
                error!(domain = domain, error = %e, "Failed to spawn capo");
            }
        }
    }

    // === PHASE 2: Auto-spawn soldiers for ready board tasks ===
    if let Some(board_store) = boards {
        let soldier_spawned = spawn_ready_soldiers(
            controller, manager, prompts, agents, board_store, objectives, results_dir,
        )
        .await;
        spawned += soldier_spawned;
    }

    Ok(spawned)
}

/// Maximum age (in minutes) before an in_progress task without a soldier_id is considered stale
const STALE_TASK_MINUTES: i64 = 30;

/// Maximum number of auto-reset retries before a task is moved to blocked status.
/// Also used by `board_store::get_ready_tasks()` to filter out exhausted tasks.
pub const MAX_TASK_RETRIES: u32 = 3;

/// Reset stale in_progress tasks back to backlog, or block them after too many retries.
///
/// Tasks that have been in_progress for >30 minutes without a soldier_id or result_file
/// are assumed to have had their soldier fail silently. After MAX_TASK_RETRIES failed
/// attempts, the task is moved to blocked status instead of being re-dispatched.
async fn reset_stale_in_progress_tasks(
    controller: &LoopController,
    boards: &BoardStore,
) {
    use crate::board::{TaskStatus, UpdateTaskRequest};

    let all_in_progress = match boards.get_all_in_progress().await {
        Ok(tasks) => tasks,
        Err(e) => {
            warn!(error = %e, "Failed to fetch in_progress tasks for stale check");
            return;
        }
    };

    if all_in_progress.is_empty() {
        return;
    }

    let now = Utc::now();
    let stale_threshold = chrono::Duration::minutes(STALE_TASK_MINUTES);

    for (domain, task) in &all_in_progress {
        // Skip tasks that have a soldier_id — a soldier was assigned, let it finish
        if task.soldier_id.as_ref().map_or(false, |id| !id.is_empty()) {
            continue;
        }

        // Skip tasks that have a result_file — soldier produced output
        if task.result_file.as_ref().map_or(false, |f| !f.is_empty()) {
            continue;
        }

        // Check if the task has been in_progress long enough to be stale
        let is_stale = match task.started_at {
            Some(started) => now.signed_duration_since(started) > stale_threshold,
            // No started_at but status is in_progress — treat as stale
            // (shouldn't happen with auto-timestamps, but defensive)
            None => true,
        };

        if !is_stale {
            continue;
        }

        // Pre-check: if a result file exists on disk, check its content before deciding
        if let Some(result_check) = check_task_result_exists(task.id, domain).await {
            match result_check {
                TaskResultCheck::Blocked { filename, reason } => {
                    info!(
                        domain = %domain,
                        task_id = task.id,
                        result_file = %filename,
                        blocked_reason = %reason,
                        "Stale task result file indicates BLOCKED — resetting to backlog"
                    );

                    let summary = format!(
                        "Reset to backlog: result file {} contains BLOCKED status ({})",
                        filename, reason
                    );
                    let mut request = UpdateTaskRequest::default();
                    request.status = Some(TaskStatus::Backlog);
                    request.notes = Some(summary);
                    if let Err(e) = boards.update_task(domain, task.id, request).await {
                        warn!(
                            domain = %domain,
                            task_id = task.id,
                            error = %e,
                            "Failed to reset blocked task to backlog"
                        );
                    }
                }
                TaskResultCheck::Completed { filename } => {
                    info!(
                        domain = %domain,
                        task_id = task.id,
                        result_file = %filename,
                        "Stale task has result file on disk — marking done"
                    );

                    let summary = format!(
                        "Auto-completed: result file found at {} (stale task pre-check)",
                        filename
                    );
                    if let Err(e) = boards
                        .transition_task(domain, task.id, TaskStatus::Done, Some(summary))
                        .await
                    {
                        warn!(
                            domain = %domain,
                            task_id = task.id,
                            error = %e,
                            "Failed to mark stale task as done after finding result file"
                        );
                    }
                }
            }
            continue;
        }

        let age_mins = task.started_at
            .map(|s| now.signed_duration_since(s).num_minutes())
            .unwrap_or(-1);

        let new_retry_count = task.retry_count + 1;

        // Check if this task has exceeded the max retry cap
        if new_retry_count > MAX_TASK_RETRIES {
            // Move to blocked instead of re-dispatching
            let block_note = format!(
                "[AUTO-BLOCKED] Task exceeded max retry cap ({} attempts, limit {}). \
                 Last attempt was in_progress for {}min with no soldier_id or result_file. \
                 Blocked by orchestrator at {}. Manual intervention required.",
                new_retry_count,
                MAX_TASK_RETRIES,
                age_mins,
                now.format("%Y-%m-%d %H:%M UTC")
            );

            let new_notes = match &task.notes {
                Some(existing) => format!("{}\n{}", existing, block_note),
                None => block_note,
            };

            let mut request = UpdateTaskRequest::default();
            request.status = Some(TaskStatus::Blocked);
            request.notes = Some(new_notes);

            match boards.update_task(domain, task.id, request).await {
                Ok(_) => {
                    warn!(
                        domain = domain,
                        task_id = task.id,
                        task = task.task.as_str(),
                        retry_count = new_retry_count,
                        max_retries = MAX_TASK_RETRIES,
                        "Task exceeded max retries — moved to BLOCKED"
                    );
                    controller.record_stale_task_reset(domain, task.id, &task.task).await;
                }
                Err(e) => {
                    error!(
                        domain = %domain,
                        task_id = task.id,
                        error = %e,
                        "Failed to auto-block stale task after max retries"
                    );
                }
            }
            continue;
        }

        // Build reset note with retry count
        let reset_note = format!(
            "[AUTO-RESET] Task was in_progress for {}min with no soldier_id or result_file. \
             Reset to backlog by orchestrator at {} (attempt {}/{}).",
            age_mins,
            now.format("%Y-%m-%d %H:%M UTC"),
            new_retry_count,
            MAX_TASK_RETRIES,
        );

        // Append to existing notes (don't overwrite)
        let new_notes = match &task.notes {
            Some(existing) => format!("{}\n{}", existing, reset_note),
            None => reset_note,
        };

        let mut request = UpdateTaskRequest::default();
        request.status = Some(TaskStatus::Backlog);
        request.notes = Some(new_notes);

        match boards.update_task(domain, task.id, request).await {
            Ok(_) => {
                // Increment retry_count via direct DB update
                if let Err(e) = boards.increment_retry_count(domain, task.id).await {
                    error!(
                        domain = %domain,
                        task_id = task.id,
                        error = %e,
                        "Failed to increment retry_count"
                    );
                }
                controller.record_stale_task_reset(domain, task.id, &task.task).await;
            }
            Err(e) => {
                error!(
                    domain = %domain,
                    task_id = task.id,
                    error = %e,
                    "Failed to auto-reset stale in_progress task"
                );
            }
        }
    }
}

/// Return filename prefixes that identify a result file as belonging to a board domain.
///
/// Soldiers use `soldier-{domain}-{type}-...` naming, but "development" is often
/// abbreviated to "dev" in filenames. This returns all acceptable prefixes that
/// should appear immediately after "soldier-" in the filename.
fn domain_filename_prefixes(domain: &str) -> Vec<&str> {
    match domain {
        "development" => vec!["soldier-dev-", "soldier-development-"],
        other => vec![other],
    }
}

/// Check if a filename contains a task ID reference with exact boundary matching,
/// scoped to a specific board domain.
///
/// Matches "task{ID}" or "task-{ID}" where the ID is followed by a non-digit
/// character or end of string. This prevents "task17" from matching "task170".
///
/// Domain scoping checks that the domain marker appears at the DOMAIN POSITION
/// in the filename (right after "soldier-"), not just anywhere. This prevents
/// cross-board false positives where a soldier TYPE matches a different domain.
/// For example, `soldier-dev-security-task182-*.md` will NOT match security
/// board task #182 — "security" here is the soldier type, not the domain.
fn matches_task_id_in_filename(filename: &str, id_str: &str, domain: &str) -> bool {
    // First check: filename must start with the domain's soldier prefix.
    // Pattern: soldier-{DOMAIN_MARKER}-{type}-...
    // The domain marker must be at the domain position, not anywhere in the filename.
    let prefixes = domain_filename_prefixes(domain);
    let has_domain = prefixes.iter().any(|prefix| {
        if prefix.starts_with("soldier-") {
            // Pre-built prefix (development domain) — use starts_with directly
            filename.starts_with(prefix)
        } else {
            // Other domains — build the prefix: "soldier-{domain}-"
            let full_prefix = format!("soldier-{}-", prefix);
            filename.starts_with(&full_prefix)
        }
    });
    if !has_domain {
        return false;
    }

    // Second check: task ID with exact boundary matching
    for prefix in &["task", "task-"] {
        let needle = format!("{}{}", prefix, id_str);
        if let Some(pos) = filename.find(&needle) {
            let after = pos + needle.len();
            // ID must be at a boundary: followed by non-digit or end of string
            if after >= filename.len()
                || !filename.as_bytes()[after].is_ascii_digit()
            {
                return true;
            }
        }
    }
    false
}

/// Result of checking a task's result file on disk.
///
/// A result file exists, but its content determines whether the task actually
/// completed or was blocked (e.g. timing gate, dependency not met).
enum TaskResultCheck {
    /// Result file exists and indicates successful completion.
    Completed {
        filename: String,
    },
    /// Result file exists but contains BLOCKED/timing-gate indicators.
    /// The task should be reset to backlog, not marked done.
    Blocked {
        filename: String,
        reason: String,
    },
}

/// Maximum bytes to read from a result file when checking for BLOCKED status.
const RESULT_FILE_BLOCKED_CHECK_BYTES: usize = 500;

/// Patterns in result file content that indicate the task is blocked, not done.
const BLOCKED_PATTERNS: &[&str] = &[
    "BLOCKED",
    "timing gate",
    "too early",
    "Task BLOCKED",
];

/// Check first N bytes of a result file for BLOCKED indicators.
///
/// Returns `Some(reason)` if a blocked pattern is found, `None` if the file
/// looks like a normal completion.
fn detect_blocked_in_content(content: &str) -> Option<String> {
    let check_region = if content.len() > RESULT_FILE_BLOCKED_CHECK_BYTES {
        &content[..RESULT_FILE_BLOCKED_CHECK_BYTES]
    } else {
        content
    };

    // Case-insensitive check for each pattern
    let check_upper = check_region.to_uppercase();

    for pattern in BLOCKED_PATTERNS {
        let pattern_upper = pattern.to_uppercase();
        if check_upper.contains(&pattern_upper) {
            // Extract a short reason from the content — find the line containing the pattern
            let reason = check_region
                .lines()
                .find(|line| line.to_uppercase().contains(&pattern_upper))
                .map(|line| line.trim().chars().take(120).collect::<String>())
                .unwrap_or_else(|| format!("matched pattern: {}", pattern));
            return Some(reason);
        }
    }

    None
}

/// Check if a result file already exists for a given task ID on a specific board.
///
/// Scans `agents/results/` for files containing both a domain marker and `task{id}`.
/// Soldiers write result files with patterns like `soldier-dev-coder-task168.md`
/// or `soldier-trading-analyst-m5buys-gate-task170-v2.md`.
///
/// The domain parameter prevents cross-board false positives — e.g. a development
/// result file won't match a trading task with the same ID.
///
/// After finding a matching file, reads the first 500 bytes to check for BLOCKED
/// indicators. If found, returns `TaskResultCheck::Blocked` so the caller can
/// reset the task to backlog instead of marking it done.
///
/// Returns `None` if no matching result file exists.
async fn check_task_result_exists(task_id: u32, domain: &str) -> Option<TaskResultCheck> {
    let base = std::env::var("AUTONOMOUS_CLAUDE_DIR")
        .map(std::path::PathBuf::from)
        .unwrap_or_else(|_| {
            std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR"))
                .parent()
                .and_then(|p| p.parent())
                .map(|p| p.to_path_buf())
                .unwrap_or_else(|| std::path::PathBuf::from("."))
        });

    let results_dir = base.join("agents/results");

    let id_str = task_id.to_string();

    let mut entries = match tokio::fs::read_dir(&results_dir).await {
        Ok(entries) => entries,
        Err(e) => {
            warn!(
                error = %e,
                results_dir = %results_dir.display(),
                "Failed to read agents/results for task pre-check"
            );
            return None;
        }
    };

    while let Ok(Some(entry)) = entries.next_entry().await {
        if let Some(name) = entry.file_name().to_str() {
            // Match domain + "task{ID}" or "task-{ID}" where the ID is not followed by
            // another digit. E.g. for trading task 17: matches "soldier-trading-coder-task17.md"
            // but NOT "soldier-dev-coder-task17.md" or "task170.md"
            if matches_task_id_in_filename(name, &id_str, domain) {
                let filename = name.to_string();
                let file_path = results_dir.join(&filename);

                // Read first N bytes to check for BLOCKED indicators
                match tokio::fs::read_to_string(&file_path).await {
                    Ok(content) => {
                        if let Some(reason) = detect_blocked_in_content(&content) {
                            return Some(TaskResultCheck::Blocked { filename, reason });
                        }
                        return Some(TaskResultCheck::Completed { filename });
                    }
                    Err(e) => {
                        // File exists (matched by name) but can't be read.
                        // Treat as completed to avoid re-spawning — reading failure
                        // is not the same as BLOCKED.
                        warn!(
                            error = %e,
                            file = %file_path.display(),
                            task_id = task_id,
                            "Result file exists but could not be read — treating as completed"
                        );
                        return Some(TaskResultCheck::Completed { filename });
                    }
                }
            }
        }
    }

    None
}

/// Maximum soldiers to auto-spawn per domain per cycle
const MAX_SOLDIERS_PER_DOMAIN: usize = 3;

/// Stagger between soldier spawns in seconds
const SOLDIER_SPAWN_STAGGER_SECS: u64 = 15;

/// Maximum number of times a soldier can be resumed for the same task
const MAX_RESUME_COUNT: u32 = 3;

/// Auto-spawn soldiers for ready board tasks.
///
/// Iterates all active boards, finds backlog tasks with valid soldier_type,
/// and spawns soldiers directly — removing the need for capos to do this.
/// HIGH priority first, then MEDIUM. Skips LOW (capo can promote if needed).
async fn spawn_ready_soldiers(
    controller: &LoopController,
    manager: &ProcessManager,
    prompts: &PromptRegistry,
    agents: &AgentRegistry,
    boards: &BoardStore,
    objectives: Option<&crate::ObjectiveStore>,
    results_dir: &std::path::Path,
) -> usize {
    use crate::board::{Priority, TaskStatus, UpdateTaskRequest};

    let mut total_spawned = 0;

    let domains = match boards.list_boards().await {
        Ok(d) => d,
        Err(e) => {
            error!(error = %e, "Failed to list boards for soldier auto-spawn");
            return 0;
        }
    };

    for domain in &domains {
        // Skip archived/completed boards
        let board = match boards.load_board(domain).await {
            Ok(b) => b,
            Err(e) => {
                warn!(domain = %domain, error = %e, "Failed to load board for auto-spawn");
                continue;
            }
        };

        if board.status == "archived" || board.status == "completed" {
            continue;
        }

        // Check concurrent process limit
        let active = manager.list_active().await;
        if !controller.can_spawn(active.len()).await {
            info!("Max concurrent processes reached, stopping soldier auto-spawn");
            break;
        }

        // Get ready tasks (backlog, not blocked) — HIGH first, then MEDIUM
        let ready_tasks = match boards.get_ready_tasks(domain).await {
            Ok(tasks) => tasks,
            Err(e) => {
                warn!(domain = %domain, error = %e, "Failed to get ready tasks");
                continue;
            }
        };

        // Filter to HIGH and MEDIUM priority, sort HIGH first
        let mut actionable: Vec<_> = ready_tasks
            .into_iter()
            .filter(|t| matches!(t.priority, Priority::High | Priority::Medium))
            .collect();
        actionable.sort_by_key(|t| match t.priority {
            Priority::High => 0,
            Priority::Medium => 1,
            Priority::Low => 2,
        });

        let mut domain_spawned = 0;

        for task in actionable {
            if domain_spawned >= MAX_SOLDIERS_PER_DOMAIN {
                info!(
                    domain = %domain,
                    limit = MAX_SOLDIERS_PER_DOMAIN,
                    "Soldier auto-spawn limit reached for domain"
                );
                break;
            }

            // Skip epic tasks — must be broken down by architect first
            if task.complexity.as_deref() == Some("epic") {
                info!(
                    domain = %domain,
                    task_id = task.id,
                    "Skipping epic task — must be broken down by architect first"
                );
                continue;
            }

            // Validate soldier_type — must be a known soldier type in agents.toml
            let soldier_type = &task.soldier_type;
            if soldier_type.is_empty() || soldier_type == "unassigned" {
                continue;
            }

            let soldier_config = match agents.get_soldier(soldier_type) {
                Some(c) => c,
                None => {
                    warn!(
                        domain = %domain,
                        task_id = task.id,
                        soldier_type = %soldier_type,
                        "Unknown soldier_type in task, skipping auto-spawn"
                    );
                    continue;
                }
            };

            // Resolve effective max_turns based on task complexity
            let effective_max_turns = agents.resolve_soldier_max_turns(
                soldier_config,
                task.complexity.as_deref(),
            );

            // Check if a soldier is already running for this task
            let task_tag = format!("task#{}", task.id);
            let domain_tag = format!("domain:{}", domain);
            let already_running = active.iter().any(|p| {
                p.description
                    .as_ref()
                    .map(|d| d.contains(&task_tag) && d.contains(&domain_tag))
                    .unwrap_or(false)
            });

            if already_running {
                continue;
            }

            // Pre-check: skip spawn if a result file already exists for this task
            if let Some(result_check) = check_task_result_exists(task.id, domain).await {
                match result_check {
                    TaskResultCheck::Blocked { filename, reason } => {
                        info!(
                            domain = %domain,
                            task_id = task.id,
                            result_file = %filename,
                            blocked_reason = %reason,
                            "Result file indicates BLOCKED — resetting to backlog instead of auto-completing"
                        );

                        let summary = format!(
                            "Reset to backlog: result file {} contains BLOCKED status ({})",
                            filename, reason
                        );
                        let mut request = UpdateTaskRequest::default();
                        request.status = Some(TaskStatus::Backlog);
                        request.notes = Some(summary);
                        if let Err(e) = boards.update_task(domain, task.id, request).await {
                            warn!(
                                domain = %domain,
                                task_id = task.id,
                                error = %e,
                                "Failed to reset blocked task to backlog"
                            );
                        }
                    }
                    TaskResultCheck::Completed { filename } => {
                        info!(
                            domain = %domain,
                            task_id = task.id,
                            result_file = %filename,
                            "Skipping soldier spawn — result file already exists for task"
                        );

                        let summary = format!(
                            "Auto-completed: result file found at {} (pre-spawn check)",
                            filename
                        );
                        if let Err(e) = boards
                            .transition_task(domain, task.id, TaskStatus::Done, Some(summary))
                            .await
                        {
                            warn!(
                                domain = %domain,
                                task_id = task.id,
                                error = %e,
                                "Failed to mark task as done after finding result file"
                            );
                        }
                    }
                }
                continue;
            }

            // ── Auto-resume: if task has a session_id from a previous max_turns hit, resume it ──
            // Guard: skip empty session_id strings — they always fail resume and waste cycles
            if let Some(sid) = task.session_id.as_deref().filter(|s| !s.is_empty()) {
                if task.resume_count < MAX_RESUME_COUNT {
                    info!(
                        domain = %domain,
                        task_id = task.id,
                        session_id = %sid,
                        resume_count = task.resume_count,
                        "Resuming soldier session instead of spawning fresh"
                    );

                    let resume_prompt = format!(
                        "Continue working on your task. You were previously working on task #{} \
                         in the {} domain: {}. Pick up where you left off.",
                        task.id, domain, task.task.chars().take(200).collect::<String>()
                    );

                    match manager
                        .resume_session(sid, Some(&resume_prompt), Some(effective_max_turns))
                        .await
                    {
                        Ok(response) => {
                            let task_type_tag = format!("soldier-{}-{}", domain, soldier_type);
                            let process_id_str = response.process_id.to_string();

                            // Check for non-zero exit code
                            if let Some(code) = response.exit_code {
                                if code != 0 {
                                    controller.record_nonzero_exit(
                                        &task_type_tag,
                                        &process_id_str,
                                        domain,
                                        code,
                                    ).await;
                                }
                            }

                            // Check if this resume ALSO hit max_turns (with non-empty session_id)
                            let hit_max_turns_again = response.error
                                .as_ref()
                                .map(|e| e.contains("max turns"))
                                .unwrap_or(false);
                            // Filter out empty session_ids — they always fail resume
                            let resumable_session_id = response.session_id
                                .as_deref()
                                .filter(|s| !s.is_empty())
                                .map(String::from);

                            if let Some(new_session_id) = resumable_session_id.filter(|_| hit_max_turns_again) {
                                let new_resume_count = task.resume_count + 1;
                                info!(
                                    domain = %domain,
                                    task_id = task.id,
                                    resume_count = new_resume_count,
                                    "Resumed soldier hit max_turns again — storing new session for next cycle"
                                );
                                let mut update = UpdateTaskRequest::default();
                                update.session_id = Some(new_session_id);
                                update.resume_count = Some(new_resume_count);
                                update.status = Some(TaskStatus::Backlog);
                                if let Err(e) = boards.update_task(domain, task.id, update).await {
                                    warn!(domain = %domain, task_id = task.id, error = %e,
                                        "Failed to update task with new resume session");
                                }
                            } else {
                                // Resume completed (success or failure) — clear session_id
                                let result_is_empty = response.result
                                    .as_ref()
                                    .map(|r| {
                                        let trimmed = r.trim();
                                        trimmed.is_empty()
                                            || trimmed.len() < 100
                                            || is_nothing_to_do_result(trimmed)
                                    })
                                    .unwrap_or(true);

                                // Check for real work content markers before allowing Review transition
                                let has_work_content = response.result
                                    .as_ref()
                                    .map(|r| has_real_work_markers(r))
                                    .unwrap_or(false);

                                let target_status = if response.status == crate::process::ProcessStatus::Completed
                                    && !result_is_empty
                                    && has_work_content
                                {
                                    info!(domain = %domain, task_id = task.id,
                                        "Resumed soldier completed with work markers — transitioning to Review");
                                    TaskStatus::Review
                                } else if response.status == crate::process::ProcessStatus::Completed
                                    && !result_is_empty
                                    && !has_work_content
                                {
                                    // Soldier produced output but no PHASE 2 content markers
                                    // Treat as incomplete — back to backlog for re-dispatch
                                    warn!(domain = %domain, task_id = task.id,
                                        result_len = response.result.as_ref().map(|r| r.len()).unwrap_or(0),
                                        "Resumed soldier produced output but lacks PHASE 2 work markers — back to Backlog");
                                    if let Err(e) = boards.increment_retry_count(domain, task.id).await {
                                        error!(domain = %domain, task_id = task.id, error = %e,
                                            "Failed to increment retry_count after resume without work markers");
                                    }
                                    let new_retry_count = task.retry_count + 1;
                                    if new_retry_count >= MAX_TASK_RETRIES {
                                        warn!(domain = %domain, task_id = task.id,
                                            retry_count = new_retry_count,
                                            "Resume without work markers AND max retries exceeded — BLOCKED");
                                        TaskStatus::Blocked
                                    } else {
                                        TaskStatus::Backlog
                                    }
                                } else {
                                    // Resumed soldier produced no output — increment retry_count
                                    if let Err(e) = boards.increment_retry_count(domain, task.id).await {
                                        error!(domain = %domain, task_id = task.id, error = %e,
                                            "Failed to increment retry_count after resume empty result");
                                    }
                                    let new_retry_count = task.retry_count + 1;
                                    if new_retry_count >= MAX_TASK_RETRIES {
                                        warn!(domain = %domain, task_id = task.id,
                                            retry_count = new_retry_count,
                                            max_retries = MAX_TASK_RETRIES,
                                            "Resumed soldier failed with no output AND exceeded max retries — BLOCKED");
                                        TaskStatus::Blocked
                                    } else {
                                        warn!(domain = %domain, task_id = task.id,
                                            status = ?response.status,
                                            retry_count = new_retry_count,
                                            max_retries = MAX_TASK_RETRIES,
                                            "Resumed soldier finished without output — back to Backlog (attempt {}/{})",
                                            new_retry_count, MAX_TASK_RETRIES);
                                        TaskStatus::Backlog
                                    }
                                };

                                let mut update = UpdateTaskRequest::default();
                                update.session_id = Some(String::new()); // Clear session_id
                                update.status = Some(target_status.clone());
                                // Add blocking note if exceeded retries
                                if target_status == TaskStatus::Blocked {
                                    let block_note = format!(
                                        "[AUTO-BLOCKED] Task failed {} times (limit {}). \
                                         Blocked by orchestrator at {}. Manual intervention required.",
                                        task.retry_count + 1,
                                        MAX_TASK_RETRIES,
                                        Utc::now().format("%Y-%m-%d %H:%M UTC")
                                    );
                                    update.notes = Some(match &task.notes {
                                        Some(existing) => format!("{}\n{}", existing, block_note),
                                        None => block_note,
                                    });
                                }
                                if let Err(e) = boards.update_task(domain, task.id, update).await {
                                    warn!(domain = %domain, task_id = task.id, error = %e,
                                        "Failed to clear session after resume completion");
                                }

                                // ── Save resumed soldier result to file for visibility ──
                                if let Some(result_text) = response.result.as_ref() {
                                    if !result_text.trim().is_empty() {
                                        let ts = chrono::Utc::now().format("%Y%m%d-%H%M%S");
                                        let result_filename = format!(
                                            "soldier-{}-{}-task{}-{}.md",
                                            domain, soldier_type, task.id, ts
                                        );
                                        let result_path = results_dir.join(&result_filename);

                                        match tokio::fs::write(&result_path, result_text).await {
                                            Ok(()) => {
                                                info!(
                                                    domain = %domain,
                                                    task_id = task.id,
                                                    path = %result_path.display(),
                                                    bytes = result_text.len(),
                                                    "Saved resumed soldier result to file"
                                                );
                                                // Store result_file path on the task
                                                let mut rf_update = UpdateTaskRequest::default();
                                                rf_update.result_file = Some(result_path.to_string_lossy().to_string());
                                                if let Err(e) = boards.update_task(domain, task.id, rf_update).await {
                                                    warn!(
                                                        domain = %domain,
                                                        task_id = task.id,
                                                        error = %e,
                                                        "Failed to store result_file on task after resume"
                                                    );
                                                }
                                            }
                                            Err(e) => {
                                                warn!(
                                                    domain = %domain,
                                                    task_id = task.id,
                                                    path = %result_path.display(),
                                                    error = %e,
                                                    "Failed to save resumed soldier result to file"
                                                );
                                            }
                                        }
                                    }
                                }
                            }

                            // Link process to task
                            if let Err(e) = manager.store().link_process_to_task(
                                response.process_id, domain, task.id, None,
                            ).await {
                                warn!(domain = %domain, task_id = task.id, error = %e,
                                    "Failed to link resume process to task");
                            }

                            // Update task metrics with cost data from this spawn
                            if let Some(ref usage) = response.usage {
                                let total_tokens = usage.tokens_in + usage.tokens_out
                                    + usage.cache_read_tokens + usage.cache_creation_tokens;
                                if let Err(e) = manager.store().update_task_metrics(
                                    domain, task.id, None,
                                    total_tokens, usage.cost_usd, usage.duration_ms,
                                    usage.started_at, usage.ended_at,
                                ).await {
                                    warn!(domain = %domain, task_id = task.id, error = %e,
                                        "Failed to update task metrics after resume");
                                }
                            }

                            domain_spawned += 1;
                            total_spawned += 1;
                            tokio::time::sleep(std::time::Duration::from_secs(SOLDIER_SPAWN_STAGGER_SECS)).await;
                            continue; // Skip the normal spawn path
                        }
                        Err(e) => {
                            warn!(
                                domain = %domain,
                                task_id = task.id,
                                session_id = %sid,
                                error = %e,
                                "Failed to resume session — clearing session_id and falling through to fresh spawn"
                            );
                            // Clear the stale session_id so we don't keep failing
                            let mut update = UpdateTaskRequest::default();
                            update.session_id = Some(String::new());
                            if let Err(e2) = boards.update_task(domain, task.id, update).await {
                                warn!(domain = %domain, task_id = task.id, error = %e2,
                                    "Failed to clear stale session_id");
                            }
                            // Fall through to normal spawn
                        }
                    }
                } else {
                    info!(
                        domain = %domain,
                        task_id = task.id,
                        resume_count = task.resume_count,
                        "Max resume count reached — clearing session and spawning fresh"
                    );
                    let mut update = UpdateTaskRequest::default();
                    update.session_id = Some(String::new());
                    if let Err(e) = boards.update_task(domain, task.id, update).await {
                        warn!(domain = %domain, task_id = task.id, error = %e,
                            "Failed to clear session_id after max resumes");
                    }
                    // Fall through to normal spawn
                }
            }

            // Build soldier prompt
            let prompt = match build_soldier_prompt(
                prompts, agents, domain, &task, objectives,
            )
            .await
            {
                Some(p) => p,
                None => {
                    warn!(
                        domain = %domain,
                        task_id = task.id,
                        "Failed to build soldier prompt, skipping"
                    );
                    continue;
                }
            };

            // Final sanitize pass on the fully assembled prompt (PI-02)
            // Individual task fields are sanitized in build_soldier_prompt(),
            // but the full prompt may contain injected patterns that span field
            // boundaries or were introduced via template rendering / context files.
            // Matches the API spawn path (spawn.rs:582).
            let final_sanitize = sanitize::sanitize(&prompt);
            if final_sanitize.had_suspicious {
                warn!(
                    domain = %domain,
                    task_id = task.id,
                    soldier_type = %soldier_type,
                    detections = ?final_sanitize.detections,
                    "Suspicious content sanitized from fully assembled soldier prompt"
                );
            }
            let prompt = final_sanitize.content;

            // Build extra args for allowed tools
            let extra_args = if !soldier_config.tools.is_empty() {
                Some(vec![
                    "--allowedTools".to_string(),
                    soldier_config.tools.join(","),
                ])
            } else {
                None
            };

            let task_desc = format!(
                "soldier-{}-{}: [task#{} domain:{}] {}",
                domain,
                soldier_type,
                task.id,
                domain,
                task.task.chars().take(80).collect::<String>()
            );

            let spawn_req = crate::process::SpawnRequest {
                task_type: format!("soldier-{}-{}", domain, soldier_type),
                prompt,
                description: Some(task_desc),
                model: None,
                max_turns: Some(effective_max_turns),
                working_dir: None,
                extra_args,
                spawned_by: Some("loop-controller-auto".to_string()),
                timeout_secs: Some(soldier_config.timeout_secs),
            };

            info!(
                domain = %domain,
                task_id = task.id,
                soldier_type = %soldier_type,
                priority = %task.priority,
                complexity = ?task.complexity,
                max_turns = effective_max_turns,
                "Auto-spawning soldier for board task"
            );

            match manager.spawn(spawn_req).await {
                Ok(response) => {
                    let task_type_tag = format!("soldier-{}-{}", domain, soldier_type);
                    let process_id_str = response.process_id.to_string();

                    // Check for non-zero exit code
                    if let Some(code) = response.exit_code {
                        if code != 0 {
                            controller.record_nonzero_exit(
                                &task_type_tag,
                                &process_id_str,
                                domain,
                                code,
                            ).await;
                        }
                    }

                    if response.status == crate::process::ProcessStatus::Failed {
                        warn!(
                            domain = %domain,
                            task_id = task.id,
                            process_id = %process_id_str,
                            soldier_type = %soldier_type,
                            exit_code = ?response.exit_code,
                            error = ?response.error,
                            "Soldier process exited with failure"
                        );
                    } else {
                        info!(
                            domain = %domain,
                            task_id = task.id,
                            process_id = %process_id_str,
                            soldier_type = %soldier_type,
                            exit_code = ?response.exit_code,
                            "Soldier auto-spawned successfully"
                        );
                    }

                    // ── Auto-resume: detect max_turns hit and store session for resume ──
                    let hit_max_turns = response.error
                        .as_ref()
                        .map(|e| e.contains("max turns"))
                        .unwrap_or(false);
                    // Filter out empty session_ids — they always fail resume
                    let resumable_session_id = response.session_id
                        .as_deref()
                        .filter(|s| !s.is_empty())
                        .map(String::from);

                    if hit_max_turns && resumable_session_id.is_none() {
                        warn!(
                            domain = %domain,
                            task_id = task.id,
                            "Soldier hit max_turns but session_id is empty — cannot resume, treating as normal failure"
                        );
                    }

                    if let Some(session_id) = resumable_session_id.filter(|_| hit_max_turns) {
                        let new_resume_count = task.resume_count + 1;

                        if new_resume_count <= MAX_RESUME_COUNT {
                            info!(
                                domain = %domain,
                                task_id = task.id,
                                session_id = %session_id,
                                resume_count = new_resume_count,
                                "Soldier hit max_turns — storing session_id for auto-resume next cycle"
                            );
                            let mut update = UpdateTaskRequest::default();
                            update.session_id = Some(session_id);
                            update.resume_count = Some(new_resume_count);
                            update.status = Some(TaskStatus::Backlog);
                            if let Err(e) = boards.update_task(domain, task.id, update).await {
                                warn!(domain = %domain, task_id = task.id, error = %e,
                                    "Failed to store session_id for resume");
                            }
                        } else {
                            // Increment retry_count — max resumes exhausted counts as a failure
                            if let Err(e) = boards.increment_retry_count(domain, task.id).await {
                                error!(domain = %domain, task_id = task.id, error = %e,
                                    "Failed to increment retry_count after max resumes exceeded");
                            }

                            let new_retry_count = task.retry_count + 1;
                            let target_status = if new_retry_count >= MAX_TASK_RETRIES {
                                warn!(
                                    domain = %domain,
                                    task_id = task.id,
                                    resume_count = new_resume_count,
                                    retry_count = new_retry_count,
                                    max_retries = MAX_TASK_RETRIES,
                                    "Soldier exhausted resumes AND retries — moving to BLOCKED"
                                );
                                TaskStatus::Blocked
                            } else {
                                warn!(
                                    domain = %domain,
                                    task_id = task.id,
                                    resume_count = new_resume_count,
                                    retry_count = new_retry_count,
                                    "Soldier hit max_turns, max resume count exceeded — back to Backlog (attempt {}/{})",
                                    new_retry_count, MAX_TASK_RETRIES
                                );
                                TaskStatus::Backlog
                            };

                            let note = format!(
                                "Max resume count ({}) exceeded after {} total attempts. Retry {}/{}.",
                                MAX_RESUME_COUNT, new_resume_count, new_retry_count, MAX_TASK_RETRIES
                            );
                            if let Err(e) = boards
                                .transition_task(domain, task.id, target_status, Some(note))
                                .await
                            {
                                warn!(domain = %domain, task_id = task.id, error = %e,
                                    "Failed to transition task after max resume exceeded");
                            }
                        }
                    } else {
                        // Normal completion path (no max_turns hit)

                        // Check for empty/vacuous result
                        let result_is_empty = response.result
                            .as_ref()
                            .map(|r| {
                                let trimmed = r.trim();
                                trimmed.is_empty()
                                    || trimmed.len() < 100
                                    || is_nothing_to_do_result(trimmed)
                            })
                            .unwrap_or(response.status == crate::process::ProcessStatus::Completed);
                        if result_is_empty {
                            controller.record_empty_result(
                                &task_type_tag,
                                &process_id_str,
                                domain,
                            ).await;
                        }

                        // Check for real work content markers before allowing Review transition
                        let has_work_content = response.result
                            .as_ref()
                            .map(|r| has_real_work_markers(r))
                            .unwrap_or(false);

                        // Transition task based on soldier outcome
                        let target_status = if response.status == crate::process::ProcessStatus::Completed
                            && !result_is_empty
                            && has_work_content
                        {
                            // Soldier completed with real output and work markers → move to Review
                            info!(
                                domain = %domain,
                                task_id = task.id,
                                "Soldier completed with work markers — transitioning task to Review"
                            );
                            TaskStatus::Review
                        } else if response.status == crate::process::ProcessStatus::Completed
                            && !result_is_empty
                            && !has_work_content
                        {
                            // Soldier produced output but no PHASE 2 content markers
                            // Treat as incomplete — back to backlog for re-dispatch
                            let new_retry_count = task.retry_count + 1;
                            warn!(
                                domain = %domain,
                                task_id = task.id,
                                result_len = response.result.as_ref().map(|r| r.len()).unwrap_or(0),
                                retry_count = new_retry_count,
                                "Soldier produced output but lacks PHASE 2 work markers — back to Backlog"
                            );
                            if let Err(e) = boards.increment_retry_count(domain, task.id).await {
                                error!(
                                    domain = %domain,
                                    task_id = task.id,
                                    error = %e,
                                    "Failed to increment retry_count after missing work markers"
                                );
                            }
                            if new_retry_count >= MAX_TASK_RETRIES {
                                warn!(
                                    domain = %domain,
                                    task_id = task.id,
                                    retry_count = new_retry_count,
                                    "Missing work markers AND max retries exceeded — BLOCKED"
                                );
                                TaskStatus::Blocked
                            } else {
                                TaskStatus::Backlog
                            }
                        } else if response.status == crate::process::ProcessStatus::Completed && result_is_empty {
                            // Soldier "completed" but empty output → increment retry_count and check cap
                            let new_retry_count = task.retry_count + 1;
                            if let Err(e) = boards.increment_retry_count(domain, task.id).await {
                                error!(
                                    domain = %domain,
                                    task_id = task.id,
                                    error = %e,
                                    "Failed to increment retry_count after empty result"
                                );
                            }

                            if new_retry_count >= MAX_TASK_RETRIES {
                                warn!(
                                    domain = %domain,
                                    task_id = task.id,
                                    retry_count = new_retry_count,
                                    max_retries = MAX_TASK_RETRIES,
                                    "Task exceeded max retries (empty results) — moving to BLOCKED"
                                );
                                TaskStatus::Blocked
                            } else {
                                warn!(
                                    domain = %domain,
                                    task_id = task.id,
                                    retry_count = new_retry_count,
                                    max_retries = MAX_TASK_RETRIES,
                                    "Soldier completed with empty result — back to Backlog (attempt {}/{})",
                                    new_retry_count, MAX_TASK_RETRIES
                                );
                                TaskStatus::Backlog
                            }
                        } else {
                            // Soldier failed → increment retry_count, then InProgress or Blocked
                            let new_retry_count = task.retry_count + 1;
                            if let Err(e) = boards.increment_retry_count(domain, task.id).await {
                                error!(
                                    domain = %domain,
                                    task_id = task.id,
                                    error = %e,
                                    "Failed to increment retry_count after soldier failure"
                                );
                            }

                            if new_retry_count >= MAX_TASK_RETRIES {
                                warn!(
                                    domain = %domain,
                                    task_id = task.id,
                                    retry_count = new_retry_count,
                                    max_retries = MAX_TASK_RETRIES,
                                    "Task exceeded max retries (soldier failure) — moving to BLOCKED"
                                );
                                TaskStatus::Blocked
                            } else {
                                warn!(
                                    domain = %domain,
                                    task_id = task.id,
                                    retry_count = new_retry_count,
                                    max_retries = MAX_TASK_RETRIES,
                                    "Soldier failed — InProgress for retry (attempt {}/{})",
                                    new_retry_count, MAX_TASK_RETRIES
                                );
                                TaskStatus::InProgress
                            }
                        };

                        // Transition the task — use update_task for blocked (to set notes),
                        // transition_task for non-blocked (simpler path)
                        if target_status == TaskStatus::Blocked {
                            let block_note = format!(
                                "[AUTO-BLOCKED] Task failed {} times (limit {}). \
                                 Blocked by orchestrator at {}. Manual intervention required.",
                                task.retry_count + 1,
                                MAX_TASK_RETRIES,
                                Utc::now().format("%Y-%m-%d %H:%M UTC")
                            );
                            let new_notes = match &task.notes {
                                Some(existing) => format!("{}\n{}", existing, block_note),
                                None => block_note,
                            };
                            let mut request = UpdateTaskRequest::default();
                            request.status = Some(TaskStatus::Blocked);
                            request.notes = Some(new_notes);
                            if let Err(e) = boards.update_task(domain, task.id, request).await {
                                warn!(
                                    domain = %domain,
                                    task_id = task.id,
                                    error = %e,
                                    "Failed to auto-block task after max retries"
                                );
                            }
                        } else if let Err(e) = boards
                            .transition_task(domain, task.id, target_status, None)
                            .await
                        {
                            warn!(
                                domain = %domain,
                                task_id = task.id,
                                status = ?target_status,
                                error = %e,
                                "Failed to transition task after soldier completion"
                            );
                        }
                    }

                    // ── Save soldier result to file for visibility ──
                    if let Some(result_text) = response.result.as_ref() {
                        if !result_text.trim().is_empty() {
                            let ts = chrono::Utc::now().format("%Y%m%d-%H%M%S");
                            let result_filename = format!(
                                "soldier-{}-{}-task{}-{}.md",
                                domain, soldier_type, task.id, ts
                            );
                            let result_path = results_dir.join(&result_filename);

                            match tokio::fs::write(&result_path, result_text).await {
                                Ok(()) => {
                                    info!(
                                        domain = %domain,
                                        task_id = task.id,
                                        path = %result_path.display(),
                                        bytes = result_text.len(),
                                        "Saved soldier result to file"
                                    );
                                    // Store result_file path on the task
                                    let mut update = UpdateTaskRequest::default();
                                    update.result_file = Some(result_path.to_string_lossy().to_string());
                                    if let Err(e) = boards.update_task(domain, task.id, update).await {
                                        warn!(
                                            domain = %domain,
                                            task_id = task.id,
                                            error = %e,
                                            "Failed to store result_file on task"
                                        );
                                    }
                                }
                                Err(e) => {
                                    warn!(
                                        domain = %domain,
                                        task_id = task.id,
                                        path = %result_path.display(),
                                        error = %e,
                                        "Failed to save soldier result to file"
                                    );
                                }
                            }
                        }
                    }

                    // Link process to task in DB
                    if let Err(e) = manager
                        .store()
                        .link_process_to_task(
                            response.process_id,
                            domain,
                            task.id,
                            None, // No ticket_id for auto-spawned soldiers (no worktree)
                        )
                        .await
                    {
                        warn!(
                            domain = %domain,
                            task_id = task.id,
                            error = %e,
                            "Failed to link process to task"
                        );
                    }

                    // Update task metrics with cost data from this spawn
                    if let Some(ref usage) = response.usage {
                        let total_tokens = usage.tokens_in + usage.tokens_out
                            + usage.cache_read_tokens + usage.cache_creation_tokens;
                        if let Err(e) = manager.store().update_task_metrics(
                            domain, task.id, None,
                            total_tokens, usage.cost_usd, usage.duration_ms,
                            usage.started_at, usage.ended_at,
                        ).await {
                            warn!(
                                domain = %domain,
                                task_id = task.id,
                                error = %e,
                                "Failed to update task metrics after soldier spawn"
                            );
                        }
                    }

                    domain_spawned += 1;
                    total_spawned += 1;

                    // Stagger spawns
                    tokio::time::sleep(std::time::Duration::from_secs(
                        SOLDIER_SPAWN_STAGGER_SECS,
                    ))
                    .await;
                }
                Err(e) => {
                    error!(
                        domain = %domain,
                        task_id = task.id,
                        soldier_type = %soldier_type,
                        error = %e,
                        "Failed to auto-spawn soldier"
                    );
                }
            }
        }
    }

    if total_spawned > 0 {
        info!(
            total_spawned = total_spawned,
            "PHASE 2 soldier auto-spawn complete"
        );
    }

    total_spawned
}

/// Build a soldier prompt from board task data + prompt templates.
///
/// Mirrors the prompt construction in `unified_spawn` but without the full
/// AppState context. Uses the same template layering:
/// 1. Base soldier prompt
/// 2. Context files (coding standards, etc.)
/// 3. Learning context
/// 4. Task details
async fn build_soldier_prompt(
    prompts: &PromptRegistry,
    agents: &AgentRegistry,
    domain: &str,
    task: &crate::board::Task,
    objectives: Option<&crate::ObjectiveStore>,
) -> Option<String> {
    use crate::agents::AgentClass;

    let soldier_type = &task.soldier_type;
    let mut prompt = String::new();
    let mut variables = std::collections::HashMap::new();

    // Sanitize task data before interpolation into prompt strings
    let sanitized_task = sanitize::sanitize(&task.task);
    if sanitized_task.had_suspicious {
        warn!(
            domain = domain,
            task_id = task.id,
            detections = ?sanitized_task.detections,
            "Suspicious content sanitized from soldier task description"
        );
    }
    let task_text = sanitized_task.content;

    // Template variables (use sanitized task text)
    variables.insert("DOMAIN".into(), domain.to_string());
    variables.insert("TASK_ID".into(), task.id.to_string());
    variables.insert("TASK".into(), task_text.clone());
    variables.insert("MAX_TURNS".into(), agents
        .get_soldier(soldier_type)
        .map(|c| agents.resolve_soldier_max_turns(c, task.complexity.as_deref()).to_string())
        .unwrap_or_else(|| "15".into()));

    if let Ok(token) = std::env::var("ORCHESTRATOR_AUTH_TOKEN") {
        variables.insert("AUTH_TOKEN".into(), token);
    }

    // 1. Global prepend
    if !agents.global.prepend.is_empty() {
        if let Some(template) = prompts.get(&agents.global.prepend).await {
            prompt.push_str(&template.render(&variables));
            prompt.push_str("\n\n");
        }
    }

    // 2. Base soldier prompt
    let (base_name, specific_name) = agents.get_prompts(AgentClass::Soldier, soldier_type);

    if let Some(base) = base_name {
        if let Some(template) = prompts.get(base).await {
            prompt.push_str(&template.render(&variables));
            prompt.push_str("\n\n");
        }
    }

    // 3. Specific soldier prompt (if exists)
    if let Some(specific) = specific_name {
        if let Some(template) = prompts.get(specific).await {
            prompt.push_str(&template.render(&variables));
            prompt.push_str("\n\n");
        }
    }

    // 4. Global append
    if !agents.global.append.is_empty() {
        if let Some(template) = prompts.get(&agents.global.append).await {
            prompt.push_str(&template.render(&variables));
            prompt.push_str("\n\n");
        }
    }

    // 5. Documentation index
    let doc_index = scan_docs_directory("docs").await;
    if !doc_index.entries.is_empty() {
        prompt.push_str(&doc_index.to_markdown());
        prompt.push_str("\n");
    }

    // 6. Learning context
    let learning_context = load_learning_context(soldier_type, "soldier").await;
    prompt.push_str(&learning_context.to_markdown());

    // 7. Context files (coding standards, etc.)
    let context_files = agents.get_context_files(AgentClass::Soldier, soldier_type);
    let context_files = sanitize::filter_context_files(&context_files);
    if !context_files.is_empty() {
        prompt.push_str("\n## Injected Context\n\n");
        prompt.push_str("The following reference documents are auto-injected. Do NOT re-read these files.\n\n");
        for file_path in &context_files {
            match tokio::fs::read_to_string(file_path).await {
                Ok(content) => {
                    let filename = std::path::Path::new(file_path)
                        .file_name()
                        .and_then(|f| f.to_str())
                        .unwrap_or(file_path);
                    prompt.push_str(&format!("### {}\n\n{}\n\n", filename, content));
                }
                Err(e) => {
                    warn!(file = %file_path, error = %e, "Failed to read context file for soldier");
                }
            }
        }
    }

    // 7b. Per-task context files (context_files field on task)
    // LC-05: Validate paths to prevent data exfiltration via malicious task descriptions
    let task_context_files = sanitize::filter_context_files(&task.context_files);
    if !task_context_files.is_empty() {
        prompt.push_str("\n## Task Context Files\n\n");
        prompt.push_str("The following files were specified as context for this task. Do NOT re-read these.\n\n");
        let max_per_file = 32 * 1024; // 32KB per file
        for file_path in &task_context_files {
            match tokio::fs::read_to_string(file_path).await {
                Ok(content) => {
                    let filename = std::path::Path::new(file_path)
                        .file_name()
                        .and_then(|f| f.to_str())
                        .unwrap_or(file_path);
                    let truncated = if content.len() > max_per_file {
                        format!("{}...\n[truncated at 32KB]", &content[..max_per_file])
                    } else {
                        content
                    };
                    prompt.push_str(&format!("### {}\n\n{}\n\n", filename, truncated));
                }
                Err(e) => {
                    warn!(file = %file_path, error = %e, "Failed to read task context file");
                }
            }
        }
    }

    // 8. Objective context chain
    if let Some(obj_store) = objectives {
        if let Ok(Some(objective_id)) = obj_store.get_task_objective(domain, task.id).await {
            if let Ok(chain) = obj_store.get_chain(&objective_id).await {
                if !chain.is_empty() {
                    prompt.push_str(&chain.to_markdown());
                    prompt.push_str("\n\n");
                }
            }
        }
    }

    // 9. Task details (use sanitized task text; sanitize + escape template markers for PI-01)
    prompt.push_str("## Task\n\n");
    let escaped_task_text = sanitize::escape_template_markers(&task_text);
    prompt.push_str(&format!("**Task #{}:** {}\n\n", task.id, escaped_task_text));
    prompt.push_str(&format!("**Domain:** {}\n", domain));
    prompt.push_str(&format!("**Priority:** {}\n", task.priority));
    prompt.push_str(&format!("**Type:** {}\n\n", soldier_type));

    if let Some(ref ctx) = task.context {
        let sanitized_ctx = sanitize::escape_template_markers(&sanitize::sanitize_content(ctx));
        prompt.push_str(&format!("**Context:** {}\n\n", sanitized_ctx));
    }

    if !task.acceptance_criteria.is_empty() {
        prompt.push_str("**Acceptance Criteria:**\n");
        for criterion in &task.acceptance_criteria {
            let sanitized_criterion = sanitize::escape_template_markers(&sanitize::sanitize_content(criterion));
            prompt.push_str(&format!("- {}\n", sanitized_criterion));
        }
        prompt.push_str("\n");
    }

    if !task.files_involved.is_empty() {
        prompt.push_str("**Files Involved:**\n");
        for file in &task.files_involved {
            prompt.push_str(&format!("- {}\n", file));
        }
        prompt.push_str("\n");
    }

    if let Some(ref notes) = task.notes {
        let sanitized_notes = sanitize::escape_template_markers(&sanitize::sanitize_content(notes));
        prompt.push_str(&format!("**Notes:** {}\n\n", sanitized_notes));
    }

    // 10. Global suffix
    if !agents.global.suffix.is_empty() {
        prompt.push_str(&agents.global.suffix);
    }

    // Replace auth token in rendered prompt
    if let Ok(token) = std::env::var("ORCHESTRATOR_AUTH_TOKEN") {
        prompt = prompt.replace("{{AUTH_TOKEN}}", &token);
    }

    Some(prompt)
}

/// DEPRECATED: LLM underboss spawn eliminated.
///
/// All underboss responsibilities are now handled programmatically:
/// - Stale task resets, blocker resolution, WIP warnings → `underboss::run_underboss_cycle()`
/// - Cross-domain handoffs → `underboss::process_cross_domain_handoffs()`
/// - Boss inbox interpretation → handled by boss directly via CLI
/// - Agent performance monitoring → programmatic anomaly detection
///
/// Kept for reference but no longer called from the loop.
#[allow(dead_code)]
async fn spawn_llm_underboss(
    manager: &ProcessManager,
    prompts: &PromptRegistry,
    agents: &AgentRegistry,
    boards: &BoardStore,
    report: &UnderbossReport,
    controller: &LoopController,
) {
    // Check if underboss already active
    let active = manager.list_active().await;
    let underboss_active = active.iter().any(|p| p.task_type == "underboss");

    if underboss_active {
        info!("LLM underboss already active, skipping spawn");
        return;
    }

    // Get underboss agent config
    let agent_config = match agents.get_agent("underboss") {
        Some(c) => c,
        None => {
            warn!("No underboss agent config found in agents.toml, skipping LLM underboss");
            return;
        }
    };

    // Build the prompt
    let mut prompt = String::new();

    // Load underboss prompt template
    if let Some(template) = prompts.get("underboss").await {
        prompt.push_str(&template.content);
        prompt.push_str("\n\n");
    } else {
        warn!("Underboss prompt template not found");
        return;
    }

    // Inject programmatic report
    prompt.push_str(&report.to_markdown());
    prompt.push_str("\n");

    // Inject board summaries for all domains
    prompt.push_str("## Board Summaries\n\n");
    if let Ok(domains) = boards.list_boards().await {
        for domain in &domains {
            if let Ok(board) = boards.load_board(domain).await {
                let backlog = board.tasks.iter().filter(|t| t.status == crate::board::TaskStatus::Backlog).count();
                let in_progress = board.tasks.iter().filter(|t| t.status == crate::board::TaskStatus::InProgress).count();
                let blocked = board.tasks.iter().filter(|t| t.status == crate::board::TaskStatus::Blocked).count();
                let review = board.tasks.iter().filter(|t| t.status == crate::board::TaskStatus::Review).count();
                let done = board.tasks.iter().filter(|t| t.status == crate::board::TaskStatus::Done).count();

                prompt.push_str(&format!(
                    "**{}** (status: {}): {} backlog, {} in-progress, {} blocked, {} review, {} done\n",
                    domain, board.status, backlog, in_progress, blocked, review, done
                ));
            }
        }
    }
    prompt.push('\n');

    // Inject recent inbox items
    prompt.push_str("## Pending Inbox Items\n\n");
    let inbox_dir = std::path::Path::new("state/inbox");
    if inbox_dir.exists() {
        match tokio::fs::read_dir(inbox_dir).await {
            Ok(mut entries) => {
                let mut count = 0;
                while let Ok(Some(entry)) = entries.next_entry().await {
                    let name = entry.file_name().to_string_lossy().to_string();
                    // Skip marker files
                    if name.starts_with('.') {
                        continue;
                    }
                    if name.ends_with(".md") && count < 5 {
                        prompt.push_str(&format!("- `{}`\n", name));
                        count += 1;
                    }
                }
                if count == 0 {
                    prompt.push_str("No pending inbox items.\n");
                }
            }
            Err(_) => {
                prompt.push_str("Could not read inbox directory.\n");
            }
        }
    } else {
        prompt.push_str("No inbox directory found.\n");
    }
    prompt.push('\n');

    // Inject recent agent performance summary (last 20 processes)
    prompt.push_str("## Recent Agent Performance\n\n");
    match manager.list_recent(20).await {
        Ok(recent) => {
            prompt.push_str("| Agent | Status | Turns | Max | Duration | Output Tokens |\n");
            prompt.push_str("|-------|--------|-------|-----|----------|---------------|\n");
            for proc in recent.iter().take(15) {
                let status = format!("{:?}", proc.status);
                let turns = proc.turns_used.map_or("-".into(), |t| t.to_string());
                let duration = proc.duration_ms.map_or("-".into(), |d| format!("{}s", d / 1000));
                let tokens_out = proc.tokens_out.map_or("-".into(), |t| t.to_string());
                prompt.push_str(&format!(
                    "| {} | {} | {} | {} | {} | {} |\n",
                    proc.task_type, status, turns, proc.max_turns, duration, tokens_out
                ));
            }
        }
        Err(e) => {
            prompt.push_str(&format!("Could not fetch recent processes: {}\n", e));
        }
    }
    prompt.push('\n');

    // Inject capo mandate outcomes (from last cycle)
    prompt.push_str("## Capo Mandate Outcomes\n\n");
    let bulletin_dir = std::path::Path::new("state/capo-bulletin");
    if bulletin_dir.exists() {
        let mut found_outcomes = false;
        if let Ok(mut entries) = tokio::fs::read_dir(bulletin_dir).await {
            while let Ok(Some(entry)) = entries.next_entry().await {
                let name = entry.file_name().to_string_lossy().to_string();
                if name.starts_with("outcome-") && name.ends_with(".md") {
                    if let Ok(content) = tokio::fs::read_to_string(entry.path()).await {
                        let escaped = sanitize::escape_template_markers(&content);
                        prompt.push_str(&format!("### {}\n{}\n\n", name, escaped));
                        found_outcomes = true;
                    }
                }
            }
        }
        if !found_outcomes {
            prompt.push_str("No capo outcomes recorded yet.\n");
        }
    } else {
        prompt.push_str("No capo bulletin directory found.\n");
    }
    prompt.push('\n');

    // Inject auth token
    if let Ok(token) = std::env::var("ORCHESTRATOR_AUTH_TOKEN") {
        prompt = prompt.replace("{{AUTH_TOKEN}}", &token);
    }

    // Build extra args for allowed tools
    let extra_args = if !agent_config.tools.is_empty() {
        Some(vec![
            "--allowedTools".to_string(),
            agent_config.tools.join(","),
        ])
    } else {
        None
    };

    let spawn_req = crate::process::SpawnRequest {
        task_type: "underboss".to_string(),
        prompt,
        description: Some("LLM underboss: board health review and judgment calls".to_string()),
        model: None,
        max_turns: Some(agent_config.max_turns),
        working_dir: None,
        extra_args,
        spawned_by: Some("loop-controller".to_string()),
        timeout_secs: Some(agent_config.timeout_secs),
    };

    match manager.spawn(spawn_req).await {
        Ok(response) => {
            let task_type = "underboss";
            let process_id_str = response.process_id.to_string();

            // Check for non-zero exit code
            if let Some(code) = response.exit_code {
                if code != 0 {
                    controller.record_nonzero_exit(
                        task_type,
                        &process_id_str,
                        "underboss",
                        code,
                    ).await;
                }
            }

            if response.status == crate::process::ProcessStatus::Failed {
                warn!(
                    process_id = %process_id_str,
                    exit_code = ?response.exit_code,
                    error = ?response.error,
                    "LLM underboss process exited with failure"
                );
            } else {
                info!(
                    process_id = %process_id_str,
                    exit_code = ?response.exit_code,
                    "LLM underboss spawned for judgment cycle"
                );
            }

            // Check for empty result
            let result_is_empty = response.result
                .as_ref()
                .map(|r| r.trim().is_empty())
                .unwrap_or(response.status == crate::process::ProcessStatus::Completed);
            if result_is_empty {
                controller.record_empty_result(
                    task_type,
                    &process_id_str,
                    "underboss",
                ).await;
            }
        }
        Err(e) => {
            error!(error = %e, "Failed to spawn LLM underboss");
        }
    }
}

/// Check if a soldier result contains markers indicating real work was performed.
/// The soldier prompt template requires output with "### PHASE 2", "#### Actions Taken",
/// or "#### Files Touched". Results lacking these markers are likely vacuous completions
/// (e.g. stale session resumes that produce orientation text but no actual work).
fn has_real_work_markers(result: &str) -> bool {
    // Check for the structured output markers that soldiers produce when they do actual work
    result.contains("### PHASE 2")
        || result.contains("#### Actions Taken")
        || result.contains("#### Files Touched")
        || result.contains("#### Files Changed")
        || result.contains("## Task Completed")
        || result.contains("## Task BLOCKED")
}

/// Build a management mandate for a capo by summarizing their domain board state.
/// Check if a soldier result is a vacuous "nothing to do" response.
/// Short results containing common "no action" phrases indicate the soldier
/// found nothing to actually work on.
fn is_nothing_to_do_result(result: &str) -> bool {
    let lower = result.to_lowercase();
    let nothing_phrases = [
        "nothing to do",
        "no action needed",
        "no action taken",
        "already done",
        "already completed",
        "no changes needed",
        "everything is done",
        "task appears to be done",
        "no work required",
    ];
    // If the result is short AND contains a "nothing" phrase, it's empty
    result.len() < 500 && nothing_phrases.iter().any(|p| lower.contains(p))
}

/// Capos receive board context and decide what to delegate — they don't get individual tasks.
/// Includes strategic objectives when available to give capos direction for task generation.
async fn build_domain_mandate(
    boards: &BoardStore,
    objectives: Option<&crate::ObjectiveStore>,
    domain: &str,
) -> Option<String> {
    use crate::board::{Priority, TaskStatus};

    let board = match boards.load_board(domain).await {
        Ok(b) => b,
        Err(e) => {
            warn!(domain = domain, error = %e, "Failed to load board for mandate");
            return None;
        }
    };

    let mut backlog = 0u32;
    let mut in_progress = 0u32;
    let mut review = 0u32;
    let mut done = 0u32;
    let mut blocked = 0u32;
    let mut high_backlog: Vec<(u32, &str)> = Vec::new();
    let mut medium_backlog: Vec<(u32, &str)> = Vec::new();
    let mut in_progress_tasks: Vec<(u32, &str)> = Vec::new();
    let mut blocked_tasks: Vec<(u32, &str)> = Vec::new();

    for task in &board.tasks {
        match task.status {
            TaskStatus::Backlog => {
                backlog += 1;
                match task.priority {
                    Priority::High if high_backlog.len() < 5 => {
                        high_backlog.push((task.id, &task.task));
                    }
                    Priority::Medium if medium_backlog.len() < 3 => {
                        medium_backlog.push((task.id, &task.task));
                    }
                    Priority::High | Priority::Medium | Priority::Low => {}
                }
            }
            TaskStatus::InProgress => {
                in_progress += 1;
                if in_progress_tasks.len() < 5 {
                    in_progress_tasks.push((task.id, &task.task));
                }
            }
            TaskStatus::Review => review += 1,
            TaskStatus::Done => done += 1,
            TaskStatus::Blocked => {
                blocked += 1;
                if blocked_tasks.len() < 3 {
                    blocked_tasks.push((task.id, &task.task));
                }
            }
        }
    }

    if backlog == 0 && in_progress == 0 && blocked == 0 && review == 0 {
        return None; // No work to manage
    }

    // Skip completed/archived boards that only have LOW priority backlog remaining
    if (board.status == "completed" || board.status == "archived")
        && in_progress == 0
        && blocked == 0
        && review == 0
        && high_backlog.is_empty()
        && medium_backlog.is_empty()
    {
        info!(
            domain = domain,
            low_backlog = backlog,
            "Skipping domain — board is {} with only LOW priority backlog",
            board.status
        );
        return None;
    }

    let mut mandate = format!(
        "Your {domain} board: {backlog} backlog, {in_progress} in-progress, \
         {review} review, {done} done, {blocked} blocked.\n\n"
    );

    if !high_backlog.is_empty() {
        mandate.push_str("HIGH priority backlog:\n");
        for (id, task) in &high_backlog {
            mandate.push_str(&format!("- [#{}] {}\n", id, task));
        }
        mandate.push('\n');
    }

    if !medium_backlog.is_empty() {
        mandate.push_str("MEDIUM priority backlog:\n");
        for (id, task) in &medium_backlog {
            mandate.push_str(&format!("- [#{}] {}\n", id, task));
        }
        mandate.push('\n');
    }

    if !in_progress_tasks.is_empty() {
        mandate.push_str("In progress (check status):\n");
        for (id, task) in &in_progress_tasks {
            mandate.push_str(&format!("- [#{}] {}\n", id, task));
        }
        mandate.push('\n');
    }

    if !blocked_tasks.is_empty() {
        mandate.push_str("Blocked (investigate):\n");
        for (id, task) in &blocked_tasks {
            mandate.push_str(&format!("- [#{}] {}\n", id, task));
        }
        mandate.push('\n');
    }

    // Inject strategic objectives for this domain
    if let Some(obj_store) = objectives {
        match obj_store.list_by_domain(domain).await {
            Ok(objs) if !objs.is_empty() => {
                mandate.push_str("STRATEGIC OBJECTIVES:\n");
                for obj in &objs {
                    let level = obj.level.as_str().to_uppercase();
                    let status = obj.status.as_str();
                    mandate.push_str(&format!("- [{}] {} ({})", level, obj.title, status));
                    if let Some(ref desc) = obj.description {
                        mandate.push_str(&format!(" — {}", desc));
                    }
                    if let Some(ref blocker) = obj.blocker {
                        mandate.push_str(&format!(" [BLOCKED: {}]", blocker));
                    }
                    mandate.push('\n');
                }
                mandate.push('\n');
            }
            Ok(_) => {} // No objectives for this domain
            Err(e) => {
                warn!(domain = domain, error = %e, "Failed to load objectives for mandate");
            }
        }
    }

    // Add backlog health signal for task replenishment (conditional on backlog size)
    let actionable_backlog = high_backlog.len() + medium_backlog.len();
    let total_backlog = backlog; // includes LOW priority

    if actionable_backlog < 3 {
        // Board is low — soft request with objective-guided task creation
        mandate.push_str(&format!(
            "BACKLOG LOW: {} HIGH/MEDIUM tasks remaining (total backlog: {}).\n\
             If your strategic objectives have uncovered work, create 1-3 new tasks. \
             If the domain's current objectives are satisfied, report status as 'completed' — \
             do NOT create filler tasks.\n\n",
            actionable_backlog, total_backlog
        ));

        // Pull sprint-level objectives to guide task creation
        if let Some(obj_store) = objectives {
            if let Ok(objs) = obj_store.list_by_domain(domain).await {
                let sprints: Vec<_> = objs.iter()
                    .filter(|o| o.level == crate::objectives::ObjectiveLevel::Sprint
                        && o.status == crate::objectives::ObjectiveStatus::Active)
                    .collect();
                let milestones: Vec<_> = objs.iter()
                    .filter(|o| o.level == crate::objectives::ObjectiveLevel::Milestone
                        && o.status == crate::objectives::ObjectiveStatus::Active)
                    .collect();

                if !sprints.is_empty() {
                    mandate.push_str("DERIVE NEW TASKS FROM THESE ACTIVE SPRINTS:\n");
                    for sprint in &sprints {
                        mandate.push_str(&format!("- [{}] {}", sprint.id, sprint.title));
                        if let Some(ref desc) = sprint.description {
                            mandate.push_str(&format!(" — {}", desc));
                        }
                        mandate.push('\n');
                    }
                    mandate.push('\n');
                } else if !milestones.is_empty() {
                    mandate.push_str("NO ACTIVE SPRINTS — derive tasks from these milestones:\n");
                    for ms in milestones.iter().take(3) {
                        mandate.push_str(&format!("- [{}] {}", ms.id, ms.title));
                        if let Some(ref desc) = ms.description {
                            mandate.push_str(&format!(" — {}", desc));
                        }
                        mandate.push('\n');
                    }
                    mandate.push('\n');
                } else {
                    mandate.push_str(
                        "No active sprints or milestones found. If your strategic objectives above \
                         have uncovered work, create tasks. Otherwise, report domain as stable.\n\n"
                    );
                }
            }
        }
    } else if actionable_backlog < 5 {
        // Mild nudge — backlog is adequate but could use topping up
        mandate.push_str(&format!(
            "BACKLOG NOTE: {} HIGH/MEDIUM tasks remaining. Consider creating 1-2 new tasks \
             from your objectives if time permits.\n\n",
            actionable_backlog
        ));
    }
    // >= 5 actionable tasks: board is healthy, no replenishment request

    mandate.push_str(
        "CREATE TASKS with soldier_type set for any new work — the orchestrator auto-spawns soldiers. \
         Review completed tasks (results in context above). Update statuses. \
         Create new HIGH/MEDIUM tasks if backlog is running low. \
         Do NOT implement tasks yourself — delegate via task creation."
    );

    Some(mandate)
}

/// Build runtime context to inject into capo prompts.
///
/// Includes:
/// - Recent soldier results (done/review tasks from last 2h)
/// - Active soldiers for this domain
/// - Pending bulletin/inbox messages
async fn build_runtime_context(
    boards: Option<&BoardStore>,
    manager: &ProcessManager,
    domain: &str,
) -> String {
    use crate::board::TaskStatus;

    let mut ctx = String::new();

    // a) Recent soldier results — tasks completed in last 2 hours
    if let Some(board_store) = boards {
        if let Ok(board) = board_store.load_board(domain).await {
            let two_hours_ago = Utc::now() - chrono::Duration::hours(2);
            let recent_done: Vec<_> = board
                .tasks
                .iter()
                .filter(|t| {
                    matches!(t.status, TaskStatus::Done | TaskStatus::Review)
                        && t.completed_at
                            .map(|dt| dt > two_hours_ago)
                            .unwrap_or(false)
                })
                .collect();

            if !recent_done.is_empty() {
                ctx.push_str("## Recent Soldier Results (last 2h)\n\n");
                for task in &recent_done {
                    let summary = task
                        .completion_summary
                        .as_deref()
                        .unwrap_or("(no summary)");
                    ctx.push_str(&format!(
                        "- [#{}] {} — {}\n",
                        task.id, task.task, summary
                    ));
                }
                ctx.push('\n');
            }
        }
    }

    // b) Active soldiers for this domain
    let active = manager.list_active().await;
    let domain_soldiers: Vec<_> = active
        .iter()
        .filter(|p| {
            p.task_type.starts_with("soldier-")
                && p.description
                    .as_ref()
                    .map(|d| d.contains(domain))
                    .unwrap_or(false)
        })
        .collect();

    if !domain_soldiers.is_empty() {
        ctx.push_str("## Active Soldiers (already running)\n\n");
        for proc in &domain_soldiers {
            let desc = proc
                .description
                .as_deref()
                .unwrap_or(&proc.task_type);
            let age = proc
                .started_at
                .map(|s| {
                    let mins = Utc::now().signed_duration_since(s).num_minutes();
                    format!("{}m", mins)
                })
                .unwrap_or_else(|| "?".into());
            ctx.push_str(&format!("- {} (running {})\n", desc, age));
        }
        ctx.push('\n');
    }

    // c) Pending bulletin/inbox messages for this domain
    let bulletin_dir = std::path::Path::new("state/capo-bulletin/inbox");
    if bulletin_dir.exists() {
        let mut messages = Vec::new();
        if let Ok(mut entries) = tokio::fs::read_dir(bulletin_dir).await {
            while let Ok(Some(entry)) = entries.next_entry().await {
                let name = entry.file_name().to_string_lossy().to_string();
                if name.contains(domain) || name.contains("-all-") {
                    if let Ok(content) = tokio::fs::read_to_string(entry.path()).await {
                        let truncated: String = content.chars().take(500).collect();
                        messages.push((name, truncated));
                    }
                }
            }
        }

        if !messages.is_empty() {
            ctx.push_str("## Pending Bulletin Messages\n\n");
            for (name, content) in &messages {
                // Escape template markers to prevent AUTH_TOKEN extraction (PI-01)
                let escaped = sanitize::escape_template_markers(content);
                ctx.push_str(&format!("### {}\n{}\n\n", name, escaped));
            }
        }
    }

    ctx
}

#[cfg(test)]
mod tests {
    use super::*;

    // --- domain_filename_prefixes ---

    #[test]
    fn domain_prefixes_development_returns_both() {
        let prefixes = domain_filename_prefixes("development");
        assert_eq!(prefixes, vec!["soldier-dev-", "soldier-development-"]);
    }

    #[test]
    fn domain_prefixes_trading_returns_self() {
        let prefixes = domain_filename_prefixes("trading");
        assert_eq!(prefixes, vec!["trading"]);
    }

    #[test]
    fn domain_prefixes_other_domains() {
        for domain in &["social", "security", "research", "optimization", "ops"] {
            let prefixes = domain_filename_prefixes(domain);
            assert_eq!(prefixes, vec![*domain], "domain: {}", domain);
        }
    }

    // --- matches_task_id_in_filename: domain scoping ---

    #[test]
    fn dev_task_matches_dev_result_file() {
        // Development task 182 should match soldier-dev-*-task182-*.md
        assert!(matches_task_id_in_filename(
            "soldier-dev-security-task182-context-files-validation.md",
            "182",
            "development"
        ));
    }

    #[test]
    fn dev_task_matches_development_result_file() {
        // Development task 188 should match soldier-development-*-task188-*.md
        assert!(matches_task_id_in_filename(
            "soldier-development-coder-task188-race-condition-fix.md",
            "188",
            "development"
        ));
    }

    #[test]
    fn trading_task_does_not_match_dev_result_file() {
        // Trading task 182 should NOT match soldier-dev-*-task182-*.md
        assert!(!matches_task_id_in_filename(
            "soldier-dev-security-task182-context-files-validation.md",
            "182",
            "trading"
        ));
    }

    #[test]
    fn trading_task_matches_trading_result_file() {
        // Trading task 176 should match soldier-trading-*-task176-*.md
        assert!(matches_task_id_in_filename(
            "soldier-trading-analyst-caller-edge-task176.md",
            "176",
            "trading"
        ));
    }

    #[test]
    fn research_task_does_not_match_trading_result_file() {
        assert!(!matches_task_id_in_filename(
            "soldier-trading-analyst-caller-edge-task176.md",
            "176",
            "research"
        ));
    }

    #[test]
    fn social_task_matches_social_result_file() {
        assert!(matches_task_id_in_filename(
            "soldier-social-coder-task99-calendar.md",
            "99",
            "social"
        ));
    }

    #[test]
    fn social_task_does_not_match_dev_result_file() {
        assert!(!matches_task_id_in_filename(
            "soldier-dev-coder-task99.md",
            "99",
            "social"
        ));
    }

    // --- matches_task_id_in_filename: boundary matching (preserved) ---

    #[test]
    fn task_id_boundary_no_false_positive_on_longer_id() {
        // task17 should NOT match task170
        assert!(!matches_task_id_in_filename(
            "soldier-dev-coder-task170.md",
            "17",
            "development"
        ));
    }

    #[test]
    fn task_id_boundary_matches_exact_at_end() {
        assert!(matches_task_id_in_filename(
            "soldier-dev-coder-task17.md",
            "17",
            "development"
        ));
    }

    #[test]
    fn task_id_boundary_matches_with_suffix() {
        assert!(matches_task_id_in_filename(
            "soldier-dev-coder-task17-fomo-fix.md",
            "17",
            "development"
        ));
    }

    #[test]
    fn task_id_with_dash_prefix() {
        assert!(matches_task_id_in_filename(
            "soldier-trading-analyst-task-42.md",
            "42",
            "trading"
        ));
    }

    #[test]
    fn no_match_when_task_id_absent() {
        assert!(!matches_task_id_in_filename(
            "soldier-dev-coder-something.md",
            "42",
            "development"
        ));
    }

    // --- matches_task_id_in_filename: the exact bug scenario ---

    #[test]
    fn bug_scenario_trading_182_vs_dev_182() {
        // This is the exact bug: trading task #182 was falsely auto-completed
        // because soldier-dev-security-task182-context-files-validation.md matched.
        let filename = "soldier-dev-security-task182-context-files-validation.md";

        // Development board should match
        assert!(matches_task_id_in_filename(filename, "182", "development"));

        // Trading board should NOT match
        assert!(!matches_task_id_in_filename(filename, "182", "trading"));

        // Security board should NOT match (file is a dev soldier doing security work)
        assert!(!matches_task_id_in_filename(filename, "182", "security"));
    }

    #[test]
    fn research_analyst_result_scoped_correctly() {
        let filename = "soldier-research-analyst-sol-volatile-gate.md";

        assert!(matches_task_id_in_filename(filename, "67", "research") == false);
        // No task ID in filename — should never match regardless of domain
        assert!(!matches_task_id_in_filename(filename, "67", "trading"));
    }

    // --- detect_blocked_in_content ---

    #[test]
    fn blocked_result_file_detected() {
        let content = "## Task BLOCKED: executor\n\n### What Was Attempted\nTried to post.\n\n### Blocker\nTiming gate: Feb 19 01:30 UTC.";
        let result = detect_blocked_in_content(content);
        assert!(result.is_some(), "should detect BLOCKED in result file");
        let reason = result.unwrap();
        assert!(reason.contains("BLOCKED"), "reason should mention BLOCKED: {}", reason);
    }

    #[test]
    fn blocked_with_timing_gate_detected() {
        let content = "## Outcome\nPost cannot be published — timing gate prevents execution until Feb 19.";
        let result = detect_blocked_in_content(content);
        assert!(result.is_some(), "should detect 'timing gate' in result file");
    }

    #[test]
    fn blocked_with_too_early_detected() {
        let content = "## Status\nThis task is too early to execute. Earliest: Feb 20 00:00 UTC.";
        let result = detect_blocked_in_content(content);
        assert!(result.is_some(), "should detect 'too early' in result file");
    }

    #[test]
    fn blocked_case_insensitive() {
        let content = "Result: blocked by dependency #46 not yet executed.";
        let result = detect_blocked_in_content(content);
        assert!(result.is_some(), "should detect 'blocked' case-insensitively");
    }

    #[test]
    fn normal_result_file_not_blocked() {
        let content = "## Task Completed: coder\n\n### PHASE 2: What I Did\nFixed the bug in signal_trader.rs.\n\n### Files Touched\n- signal_trader.rs — added NaN guard\n\n### Verification\nAll 145 tests pass.";
        let result = detect_blocked_in_content(content);
        assert!(result.is_none(), "normal completion should not be detected as blocked");
    }

    #[test]
    fn empty_result_file_not_blocked() {
        let result = detect_blocked_in_content("");
        assert!(result.is_none(), "empty file should not be detected as blocked");
    }

    #[test]
    fn blocked_only_checks_first_500_bytes() {
        // Content with BLOCKED far past 500 bytes should not be detected
        let padding = "x".repeat(600);
        let content = format!("{}\n## Task BLOCKED: timing issue", padding);
        let result = detect_blocked_in_content(&content);
        assert!(result.is_none(), "BLOCKED beyond 500 bytes should not be detected");
    }

    #[test]
    fn blocked_within_first_500_bytes_detected() {
        let padding = "x".repeat(100);
        let content = format!("## Task BLOCKED: executor\n{}", padding);
        let result = detect_blocked_in_content(&content);
        assert!(result.is_some(), "BLOCKED within 500 bytes should be detected");
    }

    #[test]
    fn blocked_reason_extracted_from_matching_line() {
        let content = "## Task BLOCKED: executor\n\nTiming gate prevents execution.";
        let result = detect_blocked_in_content(content);
        assert!(result.is_some());
        let reason = result.unwrap();
        // Should extract the line containing BLOCKED, not just the pattern
        assert!(reason.contains("Task BLOCKED"), "reason should contain the matching line: {}", reason);
    }

    // --- has_real_work_markers ---

    #[test]
    fn work_markers_phase2_detected() {
        let result = "## Task Completed: coder\n\n### PHASE 2: What I Did\n\n#### Actions Taken\nFixed the bug.";
        assert!(has_real_work_markers(result));
    }

    #[test]
    fn work_markers_files_touched_detected() {
        let result = "Some output here.\n\n#### Files Touched\n- main.rs — fixed import";
        assert!(has_real_work_markers(result));
    }

    #[test]
    fn work_markers_files_changed_detected() {
        let result = "Work done.\n\n#### Files Changed\n- lib.rs — added function";
        assert!(has_real_work_markers(result));
    }

    #[test]
    fn work_markers_task_completed_detected() {
        let result = "## Task Completed: researcher\n\nFindings written to file.";
        assert!(has_real_work_markers(result));
    }

    #[test]
    fn work_markers_task_blocked_detected() {
        let result = "## Task BLOCKED: coder\n\n### Blocker\nMissing permissions.";
        assert!(has_real_work_markers(result));
    }

    #[test]
    fn work_markers_absent_in_vacuous_output() {
        let result = "I need more context to continue working on this task. \
                       Let me re-read the relevant files and understand the current state \
                       of the codebase before proceeding with the implementation.";
        assert!(!has_real_work_markers(result));
    }

    #[test]
    fn work_markers_absent_in_orientation_text() {
        let result = "I'll continue working on task #314 in the development domain: \
                       Fix orchestrator auto-complete bug. Let me pick up where I left off \
                       and review the current state of the code.";
        assert!(!has_real_work_markers(result));
    }

    #[test]
    fn work_markers_actions_taken_detected() {
        let result = "## Output\n\n#### Actions Taken\n1. Read the file\n2. Fixed the bug";
        assert!(has_real_work_markers(result));
    }
}
