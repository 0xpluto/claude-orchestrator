//! Programmatic Underboss — deterministic board health checks
//!
//! Runs every loop cycle (before capo spawning). Pure Rust, no LLM cost.
//! Handles: stale task reset, blocker resolution, WIP warnings, auto-archive,
//! blocked escalation, and security escalation.

use crate::board::{CreateTaskRequest, Priority, TaskStatus};
use crate::board_store::BoardStore;
use crate::manager::ProcessManager;
use crate::process::ProcessStatus;
use crate::sanitize::sanitize_content;
use chrono::{Duration, Utc};
use serde::Serialize;
use std::path::PathBuf;
use tracing::{error, info, warn};

/// Configuration for the programmatic underboss cycle
#[derive(Debug, Clone)]
pub struct UnderbossConfig {
    /// Hours before an in_progress task with no active process is considered stale
    pub max_task_age_hours: i64,
    /// Maximum backlog size before warning
    pub max_backlog_size: usize,
    /// Hours a fully-done board must be idle before auto-archiving
    pub archive_idle_hours: i64,
    /// Directory for boss inbox escalations
    pub inbox_dir: PathBuf,
}

impl Default for UnderbossConfig {
    fn default() -> Self {
        Self {
            max_task_age_hours: 8,
            max_backlog_size: 15,
            archive_idle_hours: 1,
            inbox_dir: PathBuf::from("state/inbox"),
        }
    }
}

/// Types of agent performance issues detected
#[derive(Debug, Clone, Serialize)]
pub enum AnomalyKind {
    /// Agent completed in < 5 turns or < 60s — likely prompt/auth/mandate issue
    PrematureExit { turns: u32, duration_secs: u64 },
    /// Agent hit its max_turns limit — needs more turns or better focus
    MaxTurnsHit { turns_used: u32, max_turns: u32 },
    /// Agent completed but produced 0 output tokens — did nothing useful
    ZeroOutput { turns: u32, duration_secs: u64 },
    /// Agent process failed with error
    Failed { error: String },
    /// Agent process timed out
    TimedOut { duration_secs: u64 },
}

/// A single agent performance anomaly
#[derive(Debug, Clone, Serialize)]
pub struct PerformanceAnomaly {
    /// Agent type (e.g., "capo-trading", "soldier-executor")
    pub agent_type: String,
    /// The kind of anomaly detected
    pub anomaly: AnomalyKind,
    /// Process ID for investigation
    pub process_id: String,
    /// Human-readable summary
    pub summary: String,
}

/// Report from a programmatic underboss cycle
#[derive(Debug, Default, Serialize)]
pub struct UnderbossReport {
    /// Number of stale tasks reset to backlog
    pub stale_tasks_reset: u32,
    /// Domains with WIP warnings: (domain, backlog_count)
    pub wip_warnings: Vec<(String, usize)>,
    /// Number of stale blockers resolved
    pub blockers_resolved: u32,
    /// Number of blocked tasks escalated to inbox
    pub blocked_escalated: u32,
    /// Number of boards archived
    pub boards_archived: u32,
    /// Number of security escalations created
    pub security_escalations: u32,
    /// Agent performance anomalies detected this cycle
    pub performance_anomalies: Vec<PerformanceAnomaly>,
    /// Domains with low actionable backlog (< 3 HIGH/MEDIUM tasks)
    pub low_backlog_domains: Vec<(String, usize)>,
    /// Number of cross-domain handoff tasks created
    pub handoffs_created: u32,
    /// Errors encountered during the cycle
    pub errors: Vec<String>,
}

impl UnderbossReport {
    /// Format report as markdown for injection into LLM underboss prompt
    pub fn to_markdown(&self) -> String {
        let mut md = String::from("## Programmatic Underboss Report\n\n");

        if self.is_clean() {
            md.push_str("All boards healthy. No issues detected.\n");
            return md;
        }

        if self.stale_tasks_reset > 0 {
            md.push_str(&format!(
                "- **Stale tasks reset:** {} tasks auto-reset to backlog (no active process after {}h)\n",
                self.stale_tasks_reset, 8 // Could parameterize but keeping simple
            ));
        }

        if !self.wip_warnings.is_empty() {
            md.push_str("- **WIP warnings:**\n");
            for (domain, count) in &self.wip_warnings {
                md.push_str(&format!("  - `{}`: {} backlog tasks (over limit)\n", domain, count));
            }
        }

        if self.blockers_resolved > 0 {
            md.push_str(&format!(
                "- **Blockers resolved:** {} stale blocker references removed\n",
                self.blockers_resolved
            ));
        }

        if self.blocked_escalated > 0 {
            md.push_str(&format!(
                "- **Blocked escalated:** {} tasks escalated to boss inbox\n",
                self.blocked_escalated
            ));
        }

        if self.boards_archived > 0 {
            md.push_str(&format!(
                "- **Boards archived:** {} boards auto-archived (all tasks done)\n",
                self.boards_archived
            ));
        }

        if self.security_escalations > 0 {
            md.push_str(&format!(
                "- **Security escalations:** {} P0/P1 items flagged\n",
                self.security_escalations
            ));
        }

        if self.handoffs_created > 0 {
            md.push_str(&format!(
                "- **Cross-domain handoffs:** {} tasks auto-created from done tasks with actionable_for\n",
                self.handoffs_created
            ));
        }

        if !self.low_backlog_domains.is_empty() {
            md.push_str("- **Low backlog domains (< 3 HIGH/MEDIUM):**\n");
            for (domain, count) in &self.low_backlog_domains {
                md.push_str(&format!(
                    "  - `{}`: {} actionable tasks — needs replenishment\n",
                    domain, count
                ));
            }
        }

        if !self.performance_anomalies.is_empty() {
            md.push_str(&format!(
                "\n### Agent Performance Anomalies ({} detected)\n\n",
                self.performance_anomalies.len()
            ));
            for anomaly in &self.performance_anomalies {
                md.push_str(&format!(
                    "- **{}** [{}]: {}\n",
                    anomaly.agent_type, anomaly.process_id, anomaly.summary
                ));
            }
        }

        if !self.errors.is_empty() {
            md.push_str(&format!("- **Errors:** {}\n", self.errors.join("; ")));
        }

        md
    }

    /// Returns true if no issues were found
    fn is_clean(&self) -> bool {
        self.stale_tasks_reset == 0
            && self.wip_warnings.is_empty()
            && self.blockers_resolved == 0
            && self.blocked_escalated == 0
            && self.boards_archived == 0
            && self.security_escalations == 0
            && self.performance_anomalies.is_empty()
            && self.low_backlog_domains.is_empty()
            && self.handoffs_created == 0
            && self.errors.is_empty()
    }
}

/// Run the full programmatic underboss cycle.
///
/// This should be called every loop iteration, BEFORE capo spawning.
/// It performs deterministic health checks on all boards.
pub async fn run_underboss_cycle(
    config: &UnderbossConfig,
    boards: &BoardStore,
    manager: &ProcessManager,
) -> UnderbossReport {
    let mut report = UnderbossReport::default();

    // 1. Resolve stale blockers (references to done tasks)
    resolve_all_blockers(boards, &mut report).await;

    // 2. Check and reset stale in_progress tasks
    check_stale_tasks(config, boards, manager, &mut report).await;

    // 3. Check WIP limits
    check_wip_limits(config, boards, &mut report).await;

    // 4. Check for auto-archivable boards
    check_auto_archive(config, boards, &mut report).await;

    // 5. Escalate blocked tasks to inbox
    escalate_blocked_tasks(config, boards, &mut report).await;

    // 6. Check security board for P0/P1 items
    check_security_escalations(config, boards, &mut report).await;

    // 7. Check agent performance (premature exits, max turns hits, failures)
    check_agent_performance(manager, &mut report).await;

    // 8. Check backlog health (domains running out of work)
    check_backlog_health(boards, &mut report).await;

    // 9. Process cross-domain handoffs (done tasks with actionable_for)
    process_cross_domain_handoffs(boards, &mut report).await;

    if !report.is_clean() {
        info!(
            stale_reset = report.stale_tasks_reset,
            wip_warnings = report.wip_warnings.len(),
            blockers_resolved = report.blockers_resolved,
            blocked_escalated = report.blocked_escalated,
            boards_archived = report.boards_archived,
            security_escalations = report.security_escalations,
            performance_anomalies = report.performance_anomalies.len(),
            low_backlog = report.low_backlog_domains.len(),
            handoffs = report.handoffs_created,
            errors = report.errors.len(),
            "Underboss cycle complete with actions"
        );
    } else {
        info!("Underboss cycle complete — all boards healthy");
    }

    report
}

/// Check 1: Resolve stale blockers across all domains.
///
/// Removes references to done tasks from `blocked_by` fields, potentially
/// unblocking tasks that were waiting on completed work.
async fn resolve_all_blockers(boards: &BoardStore, report: &mut UnderbossReport) {
    let domains = match boards.list_boards().await {
        Ok(d) => d,
        Err(e) => {
            let msg = format!("Failed to list boards for blocker resolution: {}", e);
            error!("{}", msg);
            report.errors.push(msg);
            return;
        }
    };

    for domain in &domains {
        match boards.resolve_stale_blockers(domain).await {
            Ok(()) => {
                // resolve_stale_blockers logs its own info messages when it removes blockers.
                // We count removals indirectly - the function returns Ok but doesn't return count.
                // For now, we track that the check ran successfully.
            }
            Err(e) => {
                let msg = format!("Failed to resolve blockers for {}: {}", domain, e);
                warn!("{}", msg);
                report.errors.push(msg);
            }
        }
    }
}

/// Check 2: Detect and reset stale in_progress tasks.
///
/// A task is stale if:
/// - status == in_progress
/// - started_at is set and older than `max_task_age_hours`
/// - No active process exists for that domain
async fn check_stale_tasks(
    config: &UnderbossConfig,
    boards: &BoardStore,
    manager: &ProcessManager,
    report: &mut UnderbossReport,
) {
    let all_in_progress = match boards.get_all_in_progress().await {
        Ok(tasks) => tasks,
        Err(e) => {
            let msg = format!("Failed to get in_progress tasks: {}", e);
            error!("{}", msg);
            report.errors.push(msg);
            return;
        }
    };

    if all_in_progress.is_empty() {
        return;
    }

    let active_processes = manager.list_active().await;
    let now = Utc::now();
    let stale_threshold = Duration::hours(config.max_task_age_hours);

    for (domain, task) in &all_in_progress {
        // Skip tasks without started_at — they may have been manually set
        let started_at = match task.started_at {
            Some(t) => t,
            None => continue,
        };

        // Check age
        let age = now - started_at;
        if age < stale_threshold {
            continue;
        }

        // Check if there's an active process for this domain
        let has_active_process = active_processes.iter().any(|p| {
            p.task_type.contains(domain)
        });

        if has_active_process {
            continue;
        }

        // Task is stale — reset to backlog
        let age_hours = age.num_hours();
        let note = format!(
            "[AUTO-RESET] Task was in_progress for {}h with no active process. Reset to backlog by programmatic underboss at {}.",
            age_hours,
            now.format("%Y-%m-%d %H:%M UTC")
        );

        let mut update = crate::board::UpdateTaskRequest::default();
        update.status = Some(TaskStatus::Backlog);
        update.notes = Some(note.clone());

        match boards.update_task(domain, task.id, update).await {
            Ok(_) => {
                info!(
                    domain = %domain,
                    task_id = task.id,
                    task = %task.task,
                    age_hours = age_hours,
                    "Stale task reset to backlog"
                );
                report.stale_tasks_reset += 1;
            }
            Err(e) => {
                let msg = format!(
                    "Failed to reset stale task {} in {}: {}",
                    task.id, domain, e
                );
                error!("{}", msg);
                report.errors.push(msg);
            }
        }
    }
}

/// Check 3: Warn about domains exceeding WIP limits.
async fn check_wip_limits(
    config: &UnderbossConfig,
    boards: &BoardStore,
    report: &mut UnderbossReport,
) {
    let domains = match boards.list_boards().await {
        Ok(d) => d,
        Err(e) => {
            let msg = format!("Failed to list boards for WIP check: {}", e);
            error!("{}", msg);
            report.errors.push(msg);
            return;
        }
    };

    for domain in &domains {
        let board = match boards.load_board(domain).await {
            Ok(b) => b,
            Err(e) => {
                warn!(domain = %domain, error = %e, "Failed to load board for WIP check");
                continue;
            }
        };

        let backlog_count = board
            .tasks
            .iter()
            .filter(|t| t.status == TaskStatus::Backlog)
            .count();

        if backlog_count > config.max_backlog_size {
            warn!(
                domain = %domain,
                backlog = backlog_count,
                limit = config.max_backlog_size,
                "Backlog exceeds WIP limit"
            );
            report.wip_warnings.push((domain.clone(), backlog_count));
        }
    }
}

/// Check 4: Auto-archive boards where all tasks are done and idle.
async fn check_auto_archive(
    config: &UnderbossConfig,
    boards: &BoardStore,
    report: &mut UnderbossReport,
) {
    let domains = match boards.list_boards().await {
        Ok(d) => d,
        Err(e) => {
            let msg = format!("Failed to list boards for archive check: {}", e);
            error!("{}", msg);
            report.errors.push(msg);
            return;
        }
    };

    let now = Utc::now();
    let idle_threshold = Duration::hours(config.archive_idle_hours);

    for domain in &domains {
        let board = match boards.load_board(domain).await {
            Ok(b) => b,
            Err(e) => {
                warn!(domain = %domain, error = %e, "Failed to load board for archive check");
                continue;
            }
        };

        // Skip if already archived
        if board.status == "archived" {
            continue;
        }

        // Skip if board has no tasks
        if board.tasks.is_empty() {
            continue;
        }

        // Check if ALL tasks are done
        let all_done = board.tasks.iter().all(|t| t.status == TaskStatus::Done);
        if !all_done {
            continue;
        }

        // Check if the most recent completion was long enough ago
        let most_recent_completion = board
            .tasks
            .iter()
            .filter_map(|t| t.completed_at)
            .max();

        let is_idle = match most_recent_completion {
            Some(last_done) => (now - last_done) > idle_threshold,
            None => true, // No completion timestamps — consider idle
        };

        if !is_idle {
            continue;
        }

        // Archive the board
        let mut archived_board = board.clone();
        archived_board.status = "archived".to_string();

        match boards.save_board(domain, &archived_board).await {
            Ok(()) => {
                info!(domain = %domain, "Board auto-archived (all tasks done)");
                report.boards_archived += 1;
            }
            Err(e) => {
                let msg = format!("Failed to archive board {}: {}", domain, e);
                error!("{}", msg);
                report.errors.push(msg);
            }
        }
    }
}

/// Check 5: Escalate blocked tasks to the boss inbox.
///
/// For tasks with `status == Blocked`, categorize the blocker from notes
/// and write an escalation file to the inbox directory.
/// Uses marker files to avoid duplicate escalations.
async fn escalate_blocked_tasks(
    config: &UnderbossConfig,
    boards: &BoardStore,
    report: &mut UnderbossReport,
) {
    let domains = match boards.list_boards().await {
        Ok(d) => d,
        Err(e) => {
            let msg = format!("Failed to list boards for blocked escalation: {}", e);
            error!("{}", msg);
            report.errors.push(msg);
            return;
        }
    };

    // Ensure inbox directory exists
    if let Err(e) = tokio::fs::create_dir_all(&config.inbox_dir).await {
        let msg = format!("Failed to create inbox dir: {}", e);
        error!("{}", msg);
        report.errors.push(msg);
        return;
    }

    for domain in &domains {
        let board = match boards.load_board(domain).await {
            Ok(b) => b,
            Err(e) => {
                warn!(domain = %domain, error = %e, "Failed to load board for blocked check");
                continue;
            }
        };

        for task in &board.tasks {
            if task.status != TaskStatus::Blocked {
                continue;
            }

            // Check for escalation marker to avoid duplicates
            let marker_path = config
                .inbox_dir
                .join(format!(".escalated-{}-{}", domain, task.id));
            if marker_path.exists() {
                continue;
            }

            // Categorize the blocker from task notes
            let notes_lower = task
                .notes
                .as_deref()
                .unwrap_or("")
                .to_lowercase();
            let blocker_category = categorize_blocker(&notes_lower);

            // Write escalation file
            let now = Utc::now();
            let escalation_filename = format!(
                "{}-blocked-{}-{}.md",
                now.format("%Y%m%d-%H%M%S"),
                domain,
                task.id
            );
            let escalation_path = config.inbox_dir.join(&escalation_filename);

            // Sanitize task data before writing to markdown (UB-01)
            let sanitized_task = sanitize_content(&task.task);
            let sanitized_notes = task
                .notes
                .as_deref()
                .map(sanitize_content)
                .unwrap_or_else(|| "(no notes)".to_string());

            let content = format!(
                "# Blocked Task Escalation\n\n\
                 **Domain:** {domain}\n\
                 **Task ID:** #{id}\n\
                 **Task:** {task}\n\
                 **Blocker Category:** {category}\n\
                 **Auto-escalated:** {time}\n\n\
                 ## Notes\n\
                 {notes}\n\n\
                 ## Action Needed\n\
                 Please review and unblock this task.\n",
                domain = domain,
                id = task.id,
                task = sanitized_task,
                category = blocker_category,
                time = now.format("%Y-%m-%d %H:%M UTC"),
                notes = sanitized_notes,
            );

            match tokio::fs::write(&escalation_path, &content).await {
                Ok(()) => {
                    // Write marker to prevent duplicate escalations
                    tokio::fs::write(&marker_path, now.to_rfc3339()).await.ok();

                    info!(
                        domain = %domain,
                        task_id = task.id,
                        category = %blocker_category,
                        file = %escalation_filename,
                        "Blocked task escalated to inbox"
                    );
                    report.blocked_escalated += 1;
                }
                Err(e) => {
                    let msg = format!(
                        "Failed to write escalation for {}/{}: {}",
                        domain, task.id, e
                    );
                    error!("{}", msg);
                    report.errors.push(msg);
                }
            }
        }
    }
}

/// Check 6: Escalate security board P0/P1 items.
///
/// - P0 (HIGH + boss_action in notes) → write to inbox immediately
/// - P1 (HIGH without boss_action) → auto-create development ticket if not exists
async fn check_security_escalations(
    config: &UnderbossConfig,
    boards: &BoardStore,
    report: &mut UnderbossReport,
) {
    let board = match boards.load_board("security").await {
        Ok(b) => b,
        Err(_) => return, // No security board — that's fine
    };

    let now = Utc::now();

    for task in &board.tasks {
        // Only look at HIGH priority tasks that aren't done
        if task.priority != Priority::High {
            continue;
        }
        if task.status == TaskStatus::Done {
            continue;
        }

        let notes_lower = task
            .notes
            .as_deref()
            .unwrap_or("")
            .to_lowercase();

        let is_p0 = notes_lower.contains("boss_action")
            || notes_lower.contains("boss action")
            || notes_lower.contains("p0")
            || notes_lower.contains("critical");

        if is_p0 {
            // P0: Write to inbox
            let marker_path = config
                .inbox_dir
                .join(format!(".escalated-security-p0-{}", task.id));
            if marker_path.exists() {
                continue;
            }

            if let Err(e) = tokio::fs::create_dir_all(&config.inbox_dir).await {
                report.errors.push(format!("Failed to create inbox dir: {}", e));
                continue;
            }

            let filename = format!(
                "{}-security-p0-{}.md",
                now.format("%Y%m%d-%H%M%S"),
                task.id
            );
            let path = config.inbox_dir.join(&filename);

            // Sanitize task data before writing to markdown (UB-01)
            let sanitized_task = sanitize_content(&task.task);
            let sanitized_notes = task
                .notes
                .as_deref()
                .map(sanitize_content)
                .unwrap_or_else(|| "(no notes)".to_string());
            let sanitized_context = task
                .context
                .as_deref()
                .map(sanitize_content)
                .unwrap_or_else(|| "(no context)".to_string());

            let content = format!(
                "# SECURITY P0 ESCALATION\n\n\
                 **Priority:** P0 (CRITICAL)\n\
                 **Task ID:** #{id}\n\
                 **Task:** {task}\n\
                 **Auto-escalated:** {time}\n\n\
                 ## Details\n\
                 {notes}\n\n\
                 ## Context\n\
                 {context}\n\n\
                 ## Action Required\n\
                 Boss review required for this security issue.\n",
                id = task.id,
                task = sanitized_task,
                time = now.format("%Y-%m-%d %H:%M UTC"),
                notes = sanitized_notes,
                context = sanitized_context,
            );

            match tokio::fs::write(&path, &content).await {
                Ok(()) => {
                    tokio::fs::write(&marker_path, now.to_rfc3339()).await.ok();
                    info!(task_id = task.id, "Security P0 escalated to inbox");
                    report.security_escalations += 1;
                }
                Err(e) => {
                    report.errors.push(format!("Failed to write security P0 escalation: {}", e));
                }
            }
        } else {
            // P1 (HIGH but not boss_action): auto-create dev ticket with dedup
            let dedup_source = format!("security-p1-{}", task.id);

            // Check if dev ticket already exists with this source
            match boards.load_board("development").await {
                Ok(dev_board) => {
                    let already_exists = dev_board.tasks.iter().any(|t| {
                        t.source.as_deref() == Some(&dedup_source)
                    });

                    if already_exists {
                        continue;
                    }
                }
                Err(_) => {
                    // Development board doesn't exist yet, will be created
                }
            }

            let create_req = CreateTaskRequest {
                task: format!("[Security P1] {}", task.task),
                soldier_type: "coder".to_string(),
                priority: Some(Priority::High),
                complexity: None,
                context: Some(format!(
                    "Auto-created from security board task #{}. {}\n\nOriginal context: {}",
                    task.id,
                    task.notes.as_deref().unwrap_or(""),
                    task.context.as_deref().unwrap_or("(none)")
                )),
                notes: None,
                acceptance_criteria: vec![
                    "Security issue addressed".to_string(),
                    "Verified by security review".to_string(),
                ],
                files_involved: task.files_involved.clone(),
                context_files: vec![],
                source: Some(dedup_source),
                source_domain: Some("security".to_string()),
                sprint_id: None,
                blocked_by: vec![],
                do_not_dispatch_before: None,
            };

            match boards.add_task("development", create_req).await {
                Ok(new_task) => {
                    info!(
                        security_task_id = task.id,
                        dev_task_id = new_task.id,
                        "Security P1 auto-created as development ticket"
                    );
                    report.security_escalations += 1;
                }
                Err(e) => {
                    report.errors.push(format!(
                        "Failed to create dev ticket for security P1 #{}: {}",
                        task.id, e
                    ));
                }
            }
        }
    }
}

/// Check 7: Detect agent performance anomalies.
///
/// Scans recent processes for signs of dysfunction:
/// - Premature exits (< 5 turns or < 60s for capos)
/// - Max turns hits (agent ran out of turns)
/// - Zero output (agent did nothing useful)
/// - Failures and timeouts
async fn check_agent_performance(
    manager: &ProcessManager,
    report: &mut UnderbossReport,
) {
    // Look at processes from the last 30 minutes (covers current + previous cycle)
    let recent = match manager.list_recent(50).await {
        Ok(procs) => procs,
        Err(e) => {
            let msg = format!("Failed to get recent processes for performance check: {}", e);
            warn!("{}", msg);
            report.errors.push(msg);
            return;
        }
    };

    let thirty_min_ago = Utc::now() - Duration::minutes(30);

    for proc in &recent {
        // Only check terminal processes from the last 30 minutes
        if !proc.status.is_terminal() {
            continue;
        }
        if proc.created_at < thirty_min_ago {
            continue;
        }

        let id_str = proc.id.to_string();
        let process_id = id_str.get(..8).unwrap_or(&id_str).to_string();
        let duration_secs = proc.duration_ms.unwrap_or(0) / 1000;
        let turns = proc.turns_used.unwrap_or(0);
        let tokens_out = proc.tokens_out.unwrap_or(0);

        match proc.status {
            ProcessStatus::Failed => {
                let error_msg = proc.error.clone().unwrap_or_else(|| "unknown error".into());
                report.performance_anomalies.push(PerformanceAnomaly {
                    agent_type: proc.task_type.clone(),
                    anomaly: AnomalyKind::Failed { error: error_msg.clone() },
                    process_id: process_id.clone(),
                    summary: format!("Failed after {}s/{}t: {}", duration_secs, turns, error_msg),
                });
            }
            ProcessStatus::TimedOut => {
                report.performance_anomalies.push(PerformanceAnomaly {
                    agent_type: proc.task_type.clone(),
                    anomaly: AnomalyKind::TimedOut { duration_secs },
                    process_id: process_id.clone(),
                    summary: format!("Timed out after {}s/{}t", duration_secs, turns),
                });
            }
            ProcessStatus::Completed => {
                // Check for premature exit (capos should use more than 5 turns)
                let is_capo = proc.task_type.starts_with("capo-");
                if is_capo && turns < 5 && duration_secs < 60 {
                    report.performance_anomalies.push(PerformanceAnomaly {
                        agent_type: proc.task_type.clone(),
                        anomaly: AnomalyKind::PrematureExit { turns, duration_secs },
                        process_id: process_id.clone(),
                        summary: format!(
                            "Exited prematurely: {}t/{}s (likely auth failure, stale mandate, or prompt issue)",
                            turns, duration_secs
                        ),
                    });
                }

                // Check for max turns hit (turns_used == max_turns)
                if turns >= proc.max_turns && proc.max_turns > 0 {
                    report.performance_anomalies.push(PerformanceAnomaly {
                        agent_type: proc.task_type.clone(),
                        anomaly: AnomalyKind::MaxTurnsHit {
                            turns_used: turns,
                            max_turns: proc.max_turns,
                        },
                        process_id: process_id.clone(),
                        summary: format!(
                            "Hit turn limit {}/{} — may need higher max_turns in agents.toml or more focused prompt",
                            turns, proc.max_turns
                        ),
                    });
                }

                // Check for zero output (completed but wrote nothing)
                if tokens_out == 0 && turns > 0 {
                    report.performance_anomalies.push(PerformanceAnomaly {
                        agent_type: proc.task_type.clone(),
                        anomaly: AnomalyKind::ZeroOutput { turns, duration_secs },
                        process_id: process_id.clone(),
                        summary: format!(
                            "Completed with 0 output tokens after {}t/{}s — wasted cycle",
                            turns, duration_secs
                        ),
                    });
                }
            }
            // Queued, Running, Killed — skip
            ProcessStatus::Queued | ProcessStatus::Running | ProcessStatus::Killed => {}
        }
    }

    if !report.performance_anomalies.is_empty() {
        warn!(
            count = report.performance_anomalies.len(),
            "Agent performance anomalies detected"
        );
        for anomaly in &report.performance_anomalies {
            info!(
                agent = %anomaly.agent_type,
                process = %anomaly.process_id,
                summary = %anomaly.summary,
                "Performance anomaly"
            );
        }
    }
}

/// Check 8: Detect domains with low actionable backlog.
///
/// Flags domains where HIGH + MEDIUM backlog tasks drop below 3,
/// signaling that capos need to generate new work from objectives.
async fn check_backlog_health(
    boards: &BoardStore,
    report: &mut UnderbossReport,
) {
    let domains = match boards.list_boards().await {
        Ok(d) => d,
        Err(e) => {
            let msg = format!("Failed to list boards for backlog health check: {}", e);
            warn!("{}", msg);
            report.errors.push(msg);
            return;
        }
    };

    for domain in &domains {
        let board = match boards.load_board(domain).await {
            Ok(b) => b,
            Err(e) => {
                warn!(domain = %domain, error = %e, "Failed to load board for backlog check");
                continue;
            }
        };

        // Skip archived/completed boards — they're intentionally idle
        if board.status == "archived" || board.status == "completed" {
            continue;
        }

        let actionable_backlog = board
            .tasks
            .iter()
            .filter(|t| {
                t.status == TaskStatus::Backlog
                    && (t.priority == Priority::High || t.priority == Priority::Medium)
            })
            .count();

        if actionable_backlog < 3 {
            info!(
                domain = %domain,
                actionable = actionable_backlog,
                "Domain has low actionable backlog — needs replenishment"
            );
            report.low_backlog_domains.push((domain.clone(), actionable_backlog));
        }
    }
}

/// Check 9: Process cross-domain handoffs.
///
/// When a task is marked Done and has `actionable_for` set (e.g., a research
/// finding actionable for trading), auto-create a task on the target domain's
/// board. Uses `source` field for deduplication — won't create the same
/// handoff twice.
async fn process_cross_domain_handoffs(
    boards: &BoardStore,
    report: &mut UnderbossReport,
) {
    let domains = match boards.list_boards().await {
        Ok(d) => d,
        Err(e) => {
            let msg = format!("Failed to list boards for cross-domain handoffs: {}", e);
            error!("{}", msg);
            report.errors.push(msg);
            return;
        }
    };

    for source_domain in &domains {
        let board = match boards.load_board(source_domain).await {
            Ok(b) => b,
            Err(e) => {
                warn!(domain = %source_domain, error = %e, "Failed to load board for handoff check");
                continue;
            }
        };

        for task in &board.tasks {
            // Only process done tasks with actionable_for targets
            if task.status != TaskStatus::Done || task.actionable_for.is_empty() {
                continue;
            }

            for target_domain in &task.actionable_for {
                // Don't hand off to self
                if target_domain == source_domain {
                    continue;
                }

                // Dedup: check if a task with this source already exists on the target board
                let dedup_source = format!("handoff-{}-{}", source_domain, task.id);

                match boards.load_board(target_domain).await {
                    Ok(target_board) => {
                        let already_exists = target_board.tasks.iter().any(|t| {
                            t.source.as_deref() == Some(&dedup_source)
                        });
                        if already_exists {
                            continue;
                        }
                    }
                    Err(_) => {
                        // Target board doesn't exist yet — will be created by add_task
                    }
                }

                // Build the handoff task
                let context = format!(
                    "Auto-created from {} domain task #{} (done).\n\nOriginal task: {}\n\n{}",
                    source_domain,
                    task.id,
                    task.task,
                    task.completion_summary.as_deref().unwrap_or("(no completion summary)")
                );

                let create_req = CreateTaskRequest {
                    task: format!("[Handoff from {}] {}", source_domain, task.task),
                    soldier_type: default_soldier_type_for_domain(target_domain),
                    priority: Some(task.priority.clone()),
                    complexity: None,
                    context: Some(context),
                    notes: Some(format!(
                        "Auto-handoff from {}/#{}", source_domain, task.id
                    )),
                    acceptance_criteria: vec![],
                    files_involved: task.files_involved.clone(),
                    context_files: vec![],
                    source: Some(dedup_source),
                    source_domain: Some(source_domain.clone()),
                    sprint_id: None,
                    blocked_by: vec![],
                    do_not_dispatch_before: None,
                };

                match boards.add_task(target_domain, create_req).await {
                    Ok(new_task) => {
                        info!(
                            source_domain = %source_domain,
                            source_task_id = task.id,
                            target_domain = %target_domain,
                            new_task_id = new_task.id,
                            "Cross-domain handoff created"
                        );
                        report.handoffs_created += 1;
                    }
                    Err(e) => {
                        let msg = format!(
                            "Failed to create handoff task on {} from {}/#{}: {}",
                            target_domain, source_domain, task.id, e
                        );
                        warn!("{}", msg);
                        report.errors.push(msg);
                    }
                }
            }
        }
    }
}

/// Map a domain name to a reasonable default soldier type for handoff tasks.
fn default_soldier_type_for_domain(domain: &str) -> String {
    match domain {
        "development" => "coder",
        "trading" => "analyst",
        "research" => "researcher",
        "security" => "security",
        "social" => "writer",
        "ops" => "executor",
        "optimization" => "coder",
        _ => "executor",
    }.to_string()
}

/// Categorize a blocker from task notes text.
///
/// Ported from the shell underboss's pattern matching.
fn categorize_blocker(notes: &str) -> &'static str {
    if (notes.contains("channel") && notes.contains("id"))
        || notes.contains("telegram")
    {
        "Need Telegram channel ID"
    } else if notes.contains("grpc") || notes.contains("yellowstone") {
        "Need gRPC credentials"
    } else if notes.contains("private") && notes.contains("key") {
        "Need wallet private key"
    } else if notes.contains("api") && notes.contains("key") {
        "Need API key"
    } else if notes.contains("credential") || notes.contains("secret") {
        "Need credentials/secrets"
    } else if notes.contains("waiting") || notes.contains("pending") {
        "Waiting on external dependency"
    } else {
        "Unknown blocker - please review"
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::board::CreateTaskRequest;
    use crate::store::MetricsStore;
    use tempfile::TempDir;

    /// Helper to create a CreateTaskRequest with minimal boilerplate
    fn task_req(task: &str, soldier_type: &str) -> CreateTaskRequest {
        CreateTaskRequest {
            task: task.into(),
            soldier_type: soldier_type.into(),
            priority: None,
            complexity: None,
            context: None,
            notes: None,
            acceptance_criteria: vec![],
            files_involved: vec![],
            context_files: vec![],
            source: None,
            source_domain: None,
            sprint_id: None,
            blocked_by: vec![],
            do_not_dispatch_before: None,
        }
    }

    async fn setup_test_env() -> (TempDir, BoardStore, UnderbossConfig) {
        let temp_dir = TempDir::new().unwrap();
        let db_path = temp_dir.path().join("test.db");
        let db = MetricsStore::new(&db_path).await.unwrap();
        let store = BoardStore::new(db);
        let config = UnderbossConfig {
            inbox_dir: temp_dir.path().join("inbox"),
            ..Default::default()
        };
        (temp_dir, store, config)
    }

    #[test]
    fn test_categorize_blocker() {
        assert_eq!(
            categorize_blocker("need the telegram channel id to proceed"),
            "Need Telegram channel ID"
        );
        assert_eq!(
            categorize_blocker("waiting for grpc endpoint"),
            "Need gRPC credentials"
        );
        assert_eq!(
            categorize_blocker("yellowstone connection required"),
            "Need gRPC credentials"
        );
        assert_eq!(
            categorize_blocker("need the private key for wallet"),
            "Need wallet private key"
        );
        assert_eq!(
            categorize_blocker("missing api key for birdeye"),
            "Need API key"
        );
        assert_eq!(
            categorize_blocker("some random note"),
            "Unknown blocker - please review"
        );
    }

    #[tokio::test]
    async fn test_resolve_blockers() {
        let (_temp, store, _config) = setup_test_env().await;

        // Create two tasks - one done, one blocked by it
        let mut req1 = task_req("First task", "coder");
        req1.priority = Some(Priority::High);
        store.add_task("test", req1).await.unwrap();

        // Mark task 1 as done
        store
            .transition_task("test", 1, TaskStatus::Done, Some("done".into()))
            .await
            .unwrap();

        // Create task 2 blocked by task 1
        let mut req2 = task_req("Second task", "coder");
        req2.blocked_by = vec!["1".into()];
        store.add_task("test", req2).await.unwrap();

        // Run blocker resolution
        let mut report = UnderbossReport::default();
        resolve_all_blockers(&store, &mut report).await;

        // Verify task 2 is no longer blocked
        let task2 = store.get_task("test", 2).await.unwrap().unwrap();
        assert!(task2.blocked_by.is_empty(), "Task 2 should have no blockers");
    }

    #[tokio::test]
    async fn test_wip_limit_warning() {
        let (_temp, store, config) = setup_test_env().await;

        // Create more tasks than the WIP limit
        let limit_config = UnderbossConfig {
            max_backlog_size: 3,
            ..config
        };

        for i in 0..5 {
            let req = task_req(&format!("Task {}", i), "coder");
            store.add_task("test", req).await.unwrap();
        }

        let mut report = UnderbossReport::default();
        check_wip_limits(&limit_config, &store, &mut report).await;

        assert_eq!(report.wip_warnings.len(), 1);
        assert_eq!(report.wip_warnings[0].0, "test");
        assert_eq!(report.wip_warnings[0].1, 5);
    }

    #[tokio::test]
    async fn test_blocked_task_escalation() {
        let (temp, store, config) = setup_test_env().await;

        let config = UnderbossConfig {
            inbox_dir: temp.path().join("inbox"),
            ..config
        };

        // Create a blocked task
        let mut req = task_req("Need API integration", "coder");
        req.notes = Some("Blocked: need api key for birdeye".into());
        store.add_task("test", req).await.unwrap();
        store
            .transition_task("test", 1, TaskStatus::Blocked, None)
            .await
            .unwrap();

        let mut report = UnderbossReport::default();
        escalate_blocked_tasks(&config, &store, &mut report).await;

        assert_eq!(report.blocked_escalated, 1);

        // Verify marker file exists (prevents duplicate escalation)
        let marker = config.inbox_dir.join(".escalated-test-1");
        assert!(marker.exists(), "Marker file should exist");

        // Run again - should NOT escalate again
        let mut report2 = UnderbossReport::default();
        escalate_blocked_tasks(&config, &store, &mut report2).await;
        assert_eq!(report2.blocked_escalated, 0, "Should not double-escalate");
    }

    #[tokio::test]
    async fn test_auto_archive() {
        let (_temp, store, config) = setup_test_env().await;

        let config = UnderbossConfig {
            archive_idle_hours: 0, // Archive immediately for test
            ..config
        };

        // Create a task and mark it done
        let req = task_req("Done task", "coder");
        store.add_task("test", req).await.unwrap();
        store
            .transition_task("test", 1, TaskStatus::Done, Some("complete".into()))
            .await
            .unwrap();

        let mut report = UnderbossReport::default();
        check_auto_archive(&config, &store, &mut report).await;

        assert_eq!(report.boards_archived, 1);

        // Verify board is archived
        let board = store.load_board("test").await.unwrap();
        assert_eq!(board.status, "archived");
    }

    #[tokio::test]
    async fn test_security_p1_creates_dev_ticket() {
        let (temp, store, config) = setup_test_env().await;

        let config = UnderbossConfig {
            inbox_dir: temp.path().join("inbox"),
            ..config
        };

        // Create a HIGH priority security task (P1 - no boss_action keyword)
        let mut req = task_req("Fix XSS in dashboard", "security");
        req.priority = Some(Priority::High);
        req.context = Some("Found XSS vulnerability in user input field".into());
        store.add_task("security", req).await.unwrap();

        let mut report = UnderbossReport::default();
        check_security_escalations(&config, &store, &mut report).await;

        assert_eq!(report.security_escalations, 1);

        // Verify dev ticket was created
        let dev_board = store.load_board("development").await.unwrap();
        assert_eq!(dev_board.tasks.len(), 1);
        assert!(dev_board.tasks[0].task.contains("[Security P1]"));
        assert_eq!(
            dev_board.tasks[0].source.as_deref(),
            Some("security-p1-1")
        );

        // Run again - should NOT create duplicate
        let mut report2 = UnderbossReport::default();
        check_security_escalations(&config, &store, &mut report2).await;
        assert_eq!(report2.security_escalations, 0, "Should not create duplicate dev ticket");
    }

    #[test]
    fn test_report_markdown() {
        let report = UnderbossReport {
            stale_tasks_reset: 2,
            wip_warnings: vec![("development".into(), 18)],
            blockers_resolved: 1,
            blocked_escalated: 1,
            boards_archived: 0,
            security_escalations: 0,
            performance_anomalies: vec![],
            low_backlog_domains: vec![],
            handoffs_created: 0,
            errors: vec![],
        };

        let md = report.to_markdown();
        assert!(md.contains("Stale tasks reset"));
        assert!(md.contains("development"));
        assert!(md.contains("18"));
    }

    #[test]
    fn test_clean_report_markdown() {
        let report = UnderbossReport::default();
        let md = report.to_markdown();
        assert!(md.contains("All boards healthy"));
    }

    #[test]
    fn test_performance_anomaly_in_report() {
        let report = UnderbossReport {
            performance_anomalies: vec![
                PerformanceAnomaly {
                    agent_type: "capo-trading".into(),
                    anomaly: AnomalyKind::PrematureExit { turns: 3, duration_secs: 22 },
                    process_id: "abc12345".into(),
                    summary: "Exited prematurely: 3t/22s".into(),
                },
                PerformanceAnomaly {
                    agent_type: "soldier-executor".into(),
                    anomaly: AnomalyKind::MaxTurnsHit { turns_used: 8, max_turns: 8 },
                    process_id: "def67890".into(),
                    summary: "Hit turn limit 8/8".into(),
                },
            ],
            ..Default::default()
        };

        let md = report.to_markdown();
        assert!(md.contains("Agent Performance Anomalies (2 detected)"));
        assert!(md.contains("capo-trading"));
        assert!(md.contains("Exited prematurely"));
        assert!(md.contains("soldier-executor"));
        assert!(md.contains("Hit turn limit"));
        assert!(!md.contains("All boards healthy"));
    }

    #[test]
    fn test_performance_anomaly_makes_report_not_clean() {
        let mut report = UnderbossReport::default();
        assert!(report.is_clean());

        report.performance_anomalies.push(PerformanceAnomaly {
            agent_type: "capo-social".into(),
            anomaly: AnomalyKind::ZeroOutput { turns: 5, duration_secs: 120 },
            process_id: "aaa11111".into(),
            summary: "Zero output".into(),
        });
        assert!(!report.is_clean());
    }
}
