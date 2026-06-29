//! Board store backed by SQLite database
//!
//! All board operations go through the shared MetricsStore database.

use crate::board::{
    Board, CreateTaskRequest, Priority, StandingTask, Task, TaskStatus, UpdateTaskRequest,
};
use crate::store::{BoardRow, MetricsStore, StandingTaskRow, TaskRow};
use anyhow::Result;
use chrono::{DateTime, Utc};
use std::collections::HashSet;

/// Parse an ISO-8601 datetime string into `DateTime<Utc>`.
/// Returns `None` if the string cannot be parsed.
fn parse_datetime_string(s: &str) -> Option<DateTime<Utc>> {
    // Try RFC 3339 first (most common from our API)
    if let Ok(dt) = DateTime::parse_from_rfc3339(s) {
        return Some(dt.with_timezone(&Utc));
    }
    // Try without timezone (assume UTC)
    if let Ok(naive) = chrono::NaiveDateTime::parse_from_str(s, "%Y-%m-%dT%H:%M:%S") {
        return Some(naive.and_utc());
    }
    // Try date-only (midnight UTC)
    if let Ok(naive_date) = chrono::NaiveDate::parse_from_str(s, "%Y-%m-%d") {
        let naive_dt = naive_date.and_hms_opt(0, 0, 0)?;
        return Some(naive_dt.and_utc());
    }
    tracing::warn!(input = %s, "Failed to parse datetime string");
    None
}

/// Store for kanban boards backed by SQLite
#[derive(Clone)]
pub struct BoardStore {
    db: MetricsStore,
}

impl BoardStore {
    /// Create a new board store wrapping the metrics store
    pub fn new(db: MetricsStore) -> Self {
        Self { db }
    }

    /// List all board domains
    pub async fn list_boards(&self) -> Result<Vec<String>> {
        self.db.list_boards().await
    }

    /// Load a board with all its tasks
    pub async fn load_board(&self, domain: &str) -> Result<Board> {
        // Get board metadata
        let board_row = self
            .db
            .get_board(domain)
            .await?
            .ok_or_else(|| anyhow::anyhow!("Board '{}' not found", domain))?;

        // Get tasks
        let task_rows = self.db.list_tasks(domain, None, None).await?;
        let tasks: Vec<Task> = task_rows.into_iter().map(|r| task_from_row(r)).collect();

        // Get standing tasks
        let standing_rows = self.db.list_standing_tasks(domain).await?;
        let standing_tasks: Vec<StandingTask> = standing_rows
            .into_iter()
            .map(|r| StandingTask {
                id: r.id,
                task: r.task,
                task_type: r.task_type,
                frequency: r.frequency,
                last_run: r.last_run,
            })
            .collect();

        Ok(Board {
            domain: board_row.domain,
            mandate: board_row.mandate,
            status: board_row.status,
            cycle: board_row.cycle,
            note: board_row.note,
            created_at: board_row.created_at,
            standing_tasks,
            tasks,
            extra: std::collections::HashMap::new(),
        })
    }

    /// Save a board (upserts board and all tasks)
    pub async fn save_board(&self, _domain: &str, board: &Board) -> Result<()> {
        // Save board metadata
        let board_row = BoardRow {
            domain: board.domain.clone(),
            mandate: board.mandate.clone(),
            status: board.status.clone(),
            cycle: board.cycle,
            note: board.note.clone(),
            created_at: board.created_at,
            updated_at: Some(Utc::now()),
        };
        self.db.upsert_board(&board_row).await?;

        // Save standing tasks
        for st in &board.standing_tasks {
            let row = StandingTaskRow {
                domain: board.domain.clone(),
                id: st.id.clone(),
                task: st.task.clone(),
                task_type: st.task_type.clone(),
                frequency: st.frequency.clone(),
                last_run: st.last_run,
            };
            self.db.insert_standing_task(&row).await?;
        }

        // Save tasks
        for task in &board.tasks {
            let row = task_to_row(&board.domain, task);
            // Try update first, then insert
            if self.db.get_task(&board.domain, task.id).await?.is_some() {
                self.db.update_task(&row).await?;
            } else {
                self.db.insert_task(&row).await?;
            }
        }

        Ok(())
    }

    /// Get a task by domain and ID
    pub async fn get_task(&self, domain: &str, task_id: u32) -> Result<Option<Task>> {
        let row = self.db.get_task(domain, task_id).await?;
        Ok(row.map(task_from_row))
    }

    /// Add a new task
    pub async fn add_task(&self, domain: &str, request: CreateTaskRequest) -> Result<Task> {
        // Ensure board exists
        if self.db.get_board(domain).await?.is_none() {
            // Create board if it doesn't exist
            let board_row = BoardRow {
                domain: domain.to_string(),
                mandate: None,
                status: "in_progress".to_string(),
                cycle: 1,
                note: None,
                created_at: Some(Utc::now()),
                updated_at: Some(Utc::now()),
            };
            self.db.upsert_board(&board_row).await?;
        }

        let task_id = self.db.next_task_id(domain).await?;

        let task = Task::new(task_id, request.task, request.soldier_type);
        let mut task = task;

        if let Some(p) = request.priority {
            task.priority = p;
        }
        task.complexity = request.complexity;
        task.context = request.context;
        task.notes = request.notes;
        task.acceptance_criteria = request.acceptance_criteria;
        task.files_involved = request.files_involved;
        task.context_files = request.context_files;
        task.source = request.source;
        task.source_domain = request.source_domain;
        task.sprint_id = request.sprint_id;
        task.blocked_by = request.blocked_by;
        task.do_not_dispatch_before = request
            .do_not_dispatch_before
            .as_deref()
            .and_then(parse_datetime_string);

        let row = task_to_row(domain, &task);
        self.db.insert_task(&row).await?;

        tracing::info!(domain = domain, task_id = task_id, "Task created");
        Ok(task)
    }

    /// Update a task
    pub async fn update_task(
        &self,
        domain: &str,
        task_id: u32,
        request: UpdateTaskRequest,
    ) -> Result<Task> {
        let mut task = self
            .get_task(domain, task_id)
            .await?
            .ok_or_else(|| anyhow::anyhow!("Task {} not found in domain {}", task_id, domain))?;

        // Epic blocking: prevent starting epic tasks directly
        if let Some(TaskStatus::InProgress) = request.status {
            if task.complexity.as_deref() == Some("epic") {
                return Err(anyhow::anyhow!(
                    "Epic tasks cannot be started directly. Break down with an architect first. \
                     Task {} in domain {} has complexity=epic.",
                    task_id, domain
                ));
            }
        }

        // Apply updates
        if let Some(v) = request.task {
            task.task = v;
        }
        if let Some(v) = request.soldier_type {
            task.soldier_type = v;
        }
        if let Some(v) = request.status {
            let old_status = task.status;
            task.status = v;

            // Auto-set timestamps
            if old_status != TaskStatus::InProgress && v == TaskStatus::InProgress {
                task.started_at = Some(Utc::now());
            }
            if old_status != TaskStatus::Done && v == TaskStatus::Done {
                task.completed_at = Some(Utc::now());
            }
        }
        if let Some(v) = request.priority {
            task.priority = v;
        }
        if let Some(v) = request.complexity {
            task.complexity = Some(v);
        }
        if let Some(v) = request.context {
            task.context = Some(v);
        }
        if let Some(v) = request.notes {
            task.notes = Some(v);
        }
        if let Some(v) = request.acceptance_criteria {
            task.acceptance_criteria = v;
        }
        if let Some(v) = request.files_involved {
            task.files_involved = v;
        }
        if let Some(v) = request.context_files {
            task.context_files = v;
        }
        if let Some(v) = request.completion_summary {
            task.completion_summary = Some(v);
        }
        if let Some(v) = request.soldier_id {
            task.soldier_id = Some(v);
        }
        if let Some(v) = request.result_file {
            task.result_file = Some(v);
        }
        if let Some(v) = request.blocked_by {
            task.blocked_by = v;
        }
        if let Some(v) = request.review {
            task.review = Some(v);
        }
        if let Some(v) = request.sprint_id {
            task.sprint_id = Some(v);
        }
        if let Some(v) = request.session_id {
            task.session_id = Some(v);
        }
        if let Some(v) = request.resume_count {
            task.resume_count = v;
        }
        if let Some(v) = request.do_not_dispatch_before {
            task.do_not_dispatch_before = if v.is_empty() {
                None // Empty string clears the field
            } else {
                parse_datetime_string(&v)
            };
        }

        let row = task_to_row(domain, &task);
        self.db.update_task(&row).await?;

        tracing::debug!(domain = domain, task_id = task_id, "Task updated");
        Ok(task)
    }

    /// Transition a task's status
    pub async fn transition_task(
        &self,
        domain: &str,
        task_id: u32,
        new_status: TaskStatus,
        completion_summary: Option<String>,
    ) -> Result<Task> {
        let mut request = UpdateTaskRequest::default();
        request.status = Some(new_status);
        if let Some(summary) = completion_summary {
            request.completion_summary = Some(summary);
        }
        self.update_task(domain, task_id, request).await
    }

    /// Allocate a ticket ID for a task
    pub async fn allocate_ticket_id(&self, domain: &str, task_id: u32) -> Result<String> {
        self.db.allocate_ticket_id(domain, task_id).await
    }

    /// Find task status by ticket_id (e.g., "DEV-102")
    /// Returns (domain, task_id, status) if found
    pub async fn find_task_by_ticket_id(&self, ticket_id: &str) -> Result<Option<(String, u32, String)>> {
        self.db.find_task_by_ticket_id(ticket_id).await
    }

    /// Load the task index (for compatibility - returns ticket IDs from database)
    pub async fn load_index(&self) -> Result<crate::board::TaskIndex> {
        // This is now a no-op since ticket IDs are stored directly on tasks
        // Return empty index for backward compatibility
        Ok(crate::board::TaskIndex::default())
    }

    /// Resolve stale blockers: remove references to done tasks from blocked_by fields
    pub async fn resolve_stale_blockers(&self, domain: &str) -> Result<()> {
        let board = self.load_board(domain).await?;

        // Build set of done task IDs (as strings matching blocked_by format)
        let done_ids: HashSet<String> = board
            .tasks
            .iter()
            .filter(|t| t.status == TaskStatus::Done)
            .map(|t| t.id.to_string())
            .collect();

        if done_ids.is_empty() {
            return Ok(());
        }

        // Find tasks with stale blockers and update them
        for task in &board.tasks {
            if task.blocked_by.is_empty() {
                continue;
            }

            let remaining: Vec<String> = task
                .blocked_by
                .iter()
                .filter(|b| !done_ids.contains(b.as_str()))
                .cloned()
                .collect();

            if remaining.len() != task.blocked_by.len() {
                let removed_count = task.blocked_by.len() - remaining.len();
                tracing::info!(
                    domain = %domain,
                    task_id = task.id,
                    removed = removed_count,
                    remaining = remaining.len(),
                    "Resolved stale blockers"
                );
                self.db
                    .update_task_blocked_by(domain, task.id, &remaining)
                    .await?;
            }
        }

        Ok(())
    }

    /// Get ready tasks (backlog, not blocked, not exceeding max retries)
    pub async fn get_ready_tasks(&self, domain: &str) -> Result<Vec<Task>> {
        use crate::loop_controller::MAX_TASK_RETRIES;

        let now = Utc::now();
        let rows = self.db.list_tasks(domain, Some("backlog"), None).await?;
        Ok(rows
            .into_iter()
            .map(task_from_row)
            .filter(|t| {
                if !t.blocked_by.is_empty() {
                    return false;
                }
                if t.retry_count >= MAX_TASK_RETRIES {
                    tracing::warn!(
                        domain = %domain,
                        task_id = t.id,
                        retry_count = t.retry_count,
                        max_retries = MAX_TASK_RETRIES,
                        task = t.task.as_str(),
                        "Skipping task dispatch — retry count at/above max"
                    );
                    return false;
                }
                if let Some(dispatch_after) = t.do_not_dispatch_before {
                    if now < dispatch_after {
                        let remaining = dispatch_after - now;
                        let hours = remaining.num_hours();
                        let mins = remaining.num_minutes() % 60;
                        tracing::info!(
                            domain = %domain,
                            task_id = t.id,
                            dispatch_after = %dispatch_after,
                            remaining = %format!("{}h{}m", hours, mins),
                            task = t.task.as_str(),
                            "Skipping task dispatch — do_not_dispatch_before gate not reached"
                        );
                        return false;
                    }
                }
                true
            })
            .collect())
    }

    /// Get all in-progress tasks across all boards
    pub async fn get_all_in_progress(&self) -> Result<Vec<(String, Task)>> {
        let domains = self.db.list_boards().await?;
        let mut all_tasks = Vec::new();

        for domain in domains {
            let rows = self.db.list_tasks(&domain, Some("in_progress"), None).await?;
            for row in rows {
                all_tasks.push((domain.clone(), task_from_row(row)));
            }
        }

        Ok(all_tasks)
    }

    /// Increment the retry_count for a specific task
    pub async fn increment_retry_count(&self, domain: &str, task_id: u32) -> Result<()> {
        self.db.increment_task_retry_count(domain, task_id).await
    }
}

// =========================================================================
// Conversion Functions
// =========================================================================

fn task_to_row(domain: &str, task: &Task) -> TaskRow {
    TaskRow {
        domain: domain.to_string(),
        id: task.id,
        ticket_id: None, // Allocated separately
        task: task.task.clone(),
        soldier_type: task.soldier_type.clone(),
        status: task.status.to_string(),
        priority: task.priority.to_string(),
        complexity: task.complexity.clone(),
        context: task.context.clone(),
        notes: task.notes.clone(),
        acceptance_criteria: if task.acceptance_criteria.is_empty() {
            None
        } else {
            Some(serde_json::to_string(&task.acceptance_criteria).unwrap_or_default())
        },
        files_involved: if task.files_involved.is_empty() {
            None
        } else {
            Some(serde_json::to_string(&task.files_involved).unwrap_or_default())
        },
        context_files: if task.context_files.is_empty() {
            None
        } else {
            Some(serde_json::to_string(&task.context_files).unwrap_or_default())
        },
        created_at: task.created_at,
        started_at: task.started_at,
        completed_at: task.completed_at,
        completion_summary: task.completion_summary.clone(),
        actionable_for: if task.actionable_for.is_empty() {
            None
        } else {
            Some(serde_json::to_string(&task.actionable_for).unwrap_or_default())
        },
        source: task.source.clone(),
        source_domain: task.source_domain.clone(),
        sprint_id: task.sprint_id.clone(),
        output_action: task.output_action.clone(),
        soldier_id: task.soldier_id.clone(),
        result_file: task.result_file.clone(),
        blocked_by: if task.blocked_by.is_empty() {
            None
        } else {
            Some(serde_json::to_string(&task.blocked_by).unwrap_or_default())
        },
        review: task.review.as_ref().map(|r| serde_json::to_string(r).unwrap_or_default()),
        retry_count: task.retry_count,
        session_id: task.session_id.clone(),
        resume_count: task.resume_count,
        do_not_dispatch_before: task.do_not_dispatch_before,
    }
}

fn task_from_row(row: TaskRow) -> Task {
    Task {
        id: row.id,
        task: row.task,
        soldier_type: row.soldier_type,
        status: parse_status(&row.status),
        priority: parse_priority(&row.priority),
        complexity: row.complexity,
        context: row.context,
        notes: row.notes,
        acceptance_criteria: row
            .acceptance_criteria
            .and_then(|s| serde_json::from_str(&s).ok())
            .unwrap_or_default(),
        files_involved: row
            .files_involved
            .and_then(|s| serde_json::from_str(&s).ok())
            .unwrap_or_default(),
        context_files: row
            .context_files
            .and_then(|s| serde_json::from_str(&s).ok())
            .unwrap_or_default(),
        created_at: row.created_at,
        started_at: row.started_at,
        completed_at: row.completed_at,
        completion_summary: row.completion_summary,
        actionable_for: row
            .actionable_for
            .and_then(|s| serde_json::from_str(&s).ok())
            .unwrap_or_default(),
        source: row.source,
        source_domain: row.source_domain,
        sprint_id: row.sprint_id,
        output_action: row.output_action,
        soldier_id: row.soldier_id,
        result_file: row.result_file,
        blocked_by: row
            .blocked_by
            .and_then(|s| serde_json::from_str(&s).ok())
            .unwrap_or_default(),
        review: row.review.and_then(|s| serde_json::from_str(&s).ok()),
        retry_count: row.retry_count,
        session_id: row.session_id,
        resume_count: row.resume_count,
        do_not_dispatch_before: row.do_not_dispatch_before,
        extra: std::collections::HashMap::new(),
    }
}

fn parse_status(s: &str) -> TaskStatus {
    match s {
        "backlog" => TaskStatus::Backlog,
        "in_progress" => TaskStatus::InProgress,
        "review" => TaskStatus::Review,
        "done" => TaskStatus::Done,
        "blocked" => TaskStatus::Blocked,
        _ => {
            tracing::warn!(status = s, "Unknown task status, defaulting to Backlog");
            TaskStatus::Backlog
        }
    }
}

fn parse_priority(s: &str) -> Priority {
    match s.to_uppercase().as_str() {
        "HIGH" => Priority::High,
        "MEDIUM" => Priority::Medium,
        "LOW" => Priority::Low,
        _ => {
            tracing::warn!(priority = s, "Unknown priority, defaulting to Medium");
            Priority::Medium
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::TempDir;

    async fn setup_test_store() -> (TempDir, BoardStore) {
        let temp_dir = TempDir::new().unwrap();
        let db_path = temp_dir.path().join("test.db");
        let db = MetricsStore::new(&db_path).await.unwrap();
        let store = BoardStore::new(db);
        (temp_dir, store)
    }

    #[tokio::test]
    async fn test_create_and_get_task() {
        let (_temp_dir, store) = setup_test_store().await;

        let request = CreateTaskRequest {
            task: "Test task".into(),
            soldier_type: "coder".into(),
            priority: Some(Priority::High),
            complexity: None,
            context: None,
            notes: None,
            acceptance_criteria: vec!["Criterion 1".into()],
            files_involved: vec![],
            context_files: vec![],
            source: None,
            source_domain: None,
            sprint_id: None,
            blocked_by: vec![],
            do_not_dispatch_before: None,
        };

        let task = store.add_task("test", request).await.unwrap();
        assert_eq!(task.task, "Test task");
        assert_eq!(task.id, 1);

        // Verify retrieval
        let retrieved = store.get_task("test", 1).await.unwrap().unwrap();
        assert_eq!(retrieved.task, "Test task");
        assert_eq!(retrieved.priority, Priority::High);
    }

    #[tokio::test]
    async fn test_update_task() {
        let (_temp_dir, store) = setup_test_store().await;

        // Create task
        let request = CreateTaskRequest {
            task: "Original".into(),
            soldier_type: "coder".into(),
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
        };
        store.add_task("test", request).await.unwrap();

        // Update
        let update = UpdateTaskRequest {
            task: Some("Updated".into()),
            status: Some(TaskStatus::InProgress),
            ..Default::default()
        };
        let updated = store.update_task("test", 1, update).await.unwrap();

        assert_eq!(updated.task, "Updated");
        assert_eq!(updated.status, TaskStatus::InProgress);
        assert!(updated.started_at.is_some());
    }

    #[tokio::test]
    async fn test_list_boards() {
        let (_temp_dir, store) = setup_test_store().await;

        // Create tasks in two domains (implicitly creates boards)
        let request = CreateTaskRequest {
            task: "Task 1".into(),
            soldier_type: "coder".into(),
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
        };
        store.add_task("development", request.clone()).await.unwrap();
        store.add_task("trading", request).await.unwrap();

        let boards = store.list_boards().await.unwrap();
        assert!(boards.contains(&"development".to_string()));
        assert!(boards.contains(&"trading".to_string()));
    }

    #[tokio::test]
    async fn test_ticket_id_allocation() {
        let (_temp_dir, store) = setup_test_store().await;

        let request = CreateTaskRequest {
            task: "Task".into(),
            soldier_type: "coder".into(),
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
        };
        store.add_task("development", request).await.unwrap();

        let ticket = store.allocate_ticket_id("development", 1).await.unwrap();
        assert_eq!(ticket, "DEV-001");

        // Allocating again should return same ID
        let ticket2 = store.allocate_ticket_id("development", 1).await.unwrap();
        assert_eq!(ticket2, "DEV-001");
    }

    #[tokio::test]
    async fn test_do_not_dispatch_before_filters_future_tasks() {
        let (_temp_dir, store) = setup_test_store().await;

        // Create a task with do_not_dispatch_before in the future
        let future_time = (Utc::now() + chrono::Duration::hours(2)).to_rfc3339();
        let request = CreateTaskRequest {
            task: "Future task".into(),
            soldier_type: "coder".into(),
            priority: Some(Priority::High),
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
            do_not_dispatch_before: Some(future_time),
        };
        store.add_task("test", request).await.unwrap();

        // Create a normal task (no gate)
        let request2 = CreateTaskRequest {
            task: "Normal task".into(),
            soldier_type: "coder".into(),
            priority: Some(Priority::High),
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
        };
        store.add_task("test", request2).await.unwrap();

        // get_ready_tasks should only return the normal task
        let ready = store.get_ready_tasks("test").await.unwrap();
        assert_eq!(ready.len(), 1);
        assert_eq!(ready[0].task, "Normal task");
    }

    #[tokio::test]
    async fn test_do_not_dispatch_before_allows_past_tasks() {
        let (_temp_dir, store) = setup_test_store().await;

        // Create a task with do_not_dispatch_before in the past
        let past_time = (Utc::now() - chrono::Duration::hours(1)).to_rfc3339();
        let request = CreateTaskRequest {
            task: "Past gate task".into(),
            soldier_type: "coder".into(),
            priority: Some(Priority::High),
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
            do_not_dispatch_before: Some(past_time),
        };
        store.add_task("test", request).await.unwrap();

        // Should be returned since gate is in the past
        let ready = store.get_ready_tasks("test").await.unwrap();
        assert_eq!(ready.len(), 1);
        assert_eq!(ready[0].task, "Past gate task");
    }

    #[tokio::test]
    async fn test_do_not_dispatch_before_updatable_via_api() {
        let (_temp_dir, store) = setup_test_store().await;

        // Create task without gate
        let request = CreateTaskRequest {
            task: "Ungated task".into(),
            soldier_type: "coder".into(),
            priority: Some(Priority::High),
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
        };
        store.add_task("test", request).await.unwrap();

        // Initially ready
        let ready = store.get_ready_tasks("test").await.unwrap();
        assert_eq!(ready.len(), 1);

        // Update with future gate
        let future_time = (Utc::now() + chrono::Duration::hours(5)).to_rfc3339();
        let update = UpdateTaskRequest {
            do_not_dispatch_before: Some(future_time),
            ..Default::default()
        };
        store.update_task("test", 1, update).await.unwrap();

        // No longer ready
        let ready = store.get_ready_tasks("test").await.unwrap();
        assert_eq!(ready.len(), 0);

        // Clear the gate with empty string
        let update2 = UpdateTaskRequest {
            do_not_dispatch_before: Some(String::new()),
            ..Default::default()
        };
        store.update_task("test", 1, update2).await.unwrap();

        // Ready again
        let ready = store.get_ready_tasks("test").await.unwrap();
        assert_eq!(ready.len(), 1);
    }
}
