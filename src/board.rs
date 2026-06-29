//! Board and Task data structures for kanban integration
//!
//! These structures match the existing JSON format in state/boards/*.json

use chrono::{DateTime, NaiveDateTime, Utc};
use serde::{Deserialize, Deserializer, Serialize};

/// Task priority levels
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "UPPERCASE")]
pub enum Priority {
    High,
    Medium,
    Low,
}

impl Default for Priority {
    fn default() -> Self {
        Self::Medium
    }
}

impl std::fmt::Display for Priority {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Priority::High => write!(f, "HIGH"),
            Priority::Medium => write!(f, "MEDIUM"),
            Priority::Low => write!(f, "LOW"),
        }
    }
}

/// Task status in the kanban workflow
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TaskStatus {
    Backlog,
    InProgress,
    Review,
    Done,
    Blocked,
}

impl serde::Serialize for TaskStatus {
    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: serde::Serializer,
    {
        serializer.serialize_str(match self {
            TaskStatus::Backlog => "backlog",
            TaskStatus::InProgress => "in_progress",
            TaskStatus::Review => "review",
            TaskStatus::Done => "done",
            TaskStatus::Blocked => "blocked",
        })
    }
}

impl<'de> serde::Deserialize<'de> for TaskStatus {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        let s = String::deserialize(deserializer)?;
        match s.as_str() {
            "backlog" | "pending" => Ok(TaskStatus::Backlog),
            "in_progress" => Ok(TaskStatus::InProgress),
            "review" => Ok(TaskStatus::Review),
            "done" => Ok(TaskStatus::Done),
            "blocked" => Ok(TaskStatus::Blocked),
            _ => Ok(TaskStatus::Backlog), // Default for unknown status
        }
    }
}

impl Default for TaskStatus {
    fn default() -> Self {
        Self::Backlog
    }
}

impl std::fmt::Display for TaskStatus {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            TaskStatus::Backlog => write!(f, "backlog"),
            TaskStatus::InProgress => write!(f, "in_progress"),
            TaskStatus::Review => write!(f, "review"),
            TaskStatus::Done => write!(f, "done"),
            TaskStatus::Blocked => write!(f, "blocked"),
        }
    }
}

/// Standing task that recurs
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct StandingTask {
    pub id: String,
    pub task: String,
    #[serde(rename = "type")]
    pub task_type: String,
    pub frequency: String,
    #[serde(default, deserialize_with = "deserialize_flexible_datetime")]
    pub last_run: Option<DateTime<Utc>>,
}

/// Review information for completed tasks
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct TaskReview {
    #[serde(default)]
    pub library_check_confirmed: bool,
    #[serde(default)]
    pub documenter_spawned: bool,
    #[serde(default)]
    pub reviewer_spawned: bool,
    #[serde(default)]
    pub security_reviewed: bool,
    pub review_notes: Option<String>,
}

/// A kanban task
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Task {
    pub id: u32,
    pub task: String,
    #[serde(default = "default_soldier_type", deserialize_with = "deserialize_soldier_type")]
    pub soldier_type: String,
    #[serde(default)]
    pub status: TaskStatus,
    #[serde(default)]
    pub priority: Priority,
    pub complexity: Option<String>,
    pub context: Option<String>,
    pub notes: Option<String>,
    #[serde(default)]
    pub acceptance_criteria: Vec<String>,
    #[serde(default)]
    pub files_involved: Vec<String>,
    /// Files to inject into soldier prompt as pre-built context
    #[serde(default)]
    pub context_files: Vec<String>,
    #[serde(default, deserialize_with = "deserialize_flexible_datetime")]
    pub created_at: Option<DateTime<Utc>>,
    #[serde(default, deserialize_with = "deserialize_flexible_datetime")]
    pub started_at: Option<DateTime<Utc>>,
    #[serde(default, deserialize_with = "deserialize_flexible_datetime")]
    pub completed_at: Option<DateTime<Utc>>,
    pub completion_summary: Option<String>,
    #[serde(default)]
    pub actionable_for: Vec<String>,
    /// Source ticket reference (e.g., "RES-005")
    pub source: Option<String>,
    /// Domain that created this task
    pub source_domain: Option<String>,
    /// Sprint this task belongs to
    pub sprint_id: Option<String>,
    /// Output action after completion
    pub output_action: Option<String>,
    /// Soldier ID that worked on this task
    pub soldier_id: Option<String>,
    /// Path to result file
    pub result_file: Option<String>,
    /// Tasks this is blocked by
    #[serde(default)]
    pub blocked_by: Vec<String>,
    /// Review info for completed tasks
    pub review: Option<TaskReview>,
    /// Number of times this task has been auto-reset from in_progress back to backlog
    #[serde(default)]
    pub retry_count: u32,
    /// Session ID for resuming a soldier that hit max_turns
    pub session_id: Option<String>,
    /// Number of times this task has been resumed after max_turns
    #[serde(default)]
    pub resume_count: u32,
    /// Earliest time this task may be dispatched to a soldier
    #[serde(default, deserialize_with = "deserialize_flexible_datetime")]
    pub do_not_dispatch_before: Option<DateTime<Utc>>,
    /// Allow extra fields from legacy JSON
    #[serde(flatten)]
    pub extra: std::collections::HashMap<String, serde_json::Value>,
}

fn default_soldier_type() -> String {
    "unassigned".to_string()
}

fn deserialize_soldier_type<'de, D>(deserializer: D) -> Result<String, D::Error>
where
    D: serde::Deserializer<'de>,
{
    let opt: Option<String> = Option::deserialize(deserializer)?;
    Ok(opt.unwrap_or_else(default_soldier_type))
}

/// Deserialize a date that may or may not have timezone info
fn deserialize_flexible_datetime<'de, D>(deserializer: D) -> Result<Option<DateTime<Utc>>, D::Error>
where
    D: Deserializer<'de>,
{
    let opt: Option<String> = Option::deserialize(deserializer)?;
    match opt {
        None => Ok(None),
        Some(s) if s.is_empty() => Ok(None),
        Some(s) => {
            // Try RFC3339 first (with timezone)
            if let Ok(dt) = DateTime::parse_from_rfc3339(&s) {
                return Ok(Some(dt.with_timezone(&Utc)));
            }
            // Try without timezone (assume UTC)
            if let Ok(naive) = NaiveDateTime::parse_from_str(&s, "%Y-%m-%dT%H:%M:%S%.f") {
                return Ok(Some(naive.and_utc()));
            }
            if let Ok(naive) = NaiveDateTime::parse_from_str(&s, "%Y-%m-%dT%H:%M:%S") {
                return Ok(Some(naive.and_utc()));
            }
            // Give up and return None instead of error
            Ok(None)
        }
    }
}

impl Task {
    /// Create a new task with minimal required fields
    pub fn new(id: u32, task: String, soldier_type: String) -> Self {
        Self {
            id,
            task,
            soldier_type,
            status: TaskStatus::default(),
            priority: Priority::default(),
            complexity: None,
            context: None,
            notes: None,
            acceptance_criteria: Vec::new(),
            files_involved: Vec::new(),
            context_files: Vec::new(),
            created_at: Some(Utc::now()),
            started_at: None,
            completed_at: None,
            completion_summary: None,
            actionable_for: Vec::new(),
            source: None,
            source_domain: None,
            sprint_id: None,
            output_action: None,
            soldier_id: None,
            result_file: None,
            blocked_by: Vec::new(),
            review: None,
            retry_count: 0,
            session_id: None,
            resume_count: 0,
            do_not_dispatch_before: None,
            extra: std::collections::HashMap::new(),
        }
    }

    /// Check if the task is in a terminal state
    pub fn is_terminal(&self) -> bool {
        matches!(self.status, TaskStatus::Done)
    }

    /// Check if the task is blocked
    pub fn is_blocked(&self) -> bool {
        matches!(self.status, TaskStatus::Blocked) || !self.blocked_by.is_empty()
    }
}

/// A kanban board for a domain
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Board {
    pub domain: String,
    pub mandate: Option<String>,
    #[serde(default = "default_status")]
    pub status: String,
    #[serde(default = "default_cycle")]
    pub cycle: u32,
    #[serde(default, deserialize_with = "deserialize_flexible_datetime")]
    pub created_at: Option<DateTime<Utc>>,
    pub note: Option<String>,
    #[serde(default)]
    pub standing_tasks: Vec<StandingTask>,
    #[serde(default)]
    pub tasks: Vec<Task>,
    /// Allow extra fields from legacy JSON
    #[serde(flatten)]
    pub extra: std::collections::HashMap<String, serde_json::Value>,
}

fn default_status() -> String {
    "in_progress".to_string()
}

fn default_cycle() -> u32 {
    1
}

impl Board {
    /// Create a new empty board for a domain
    pub fn new(domain: String) -> Self {
        Self {
            domain,
            mandate: None,
            status: default_status(),
            cycle: default_cycle(),
            created_at: Some(Utc::now()),
            note: None,
            standing_tasks: Vec::new(),
            tasks: Vec::new(),
            extra: std::collections::HashMap::new(),
        }
    }

    /// Get a task by ID
    pub fn get_task(&self, task_id: u32) -> Option<&Task> {
        self.tasks.iter().find(|t| t.id == task_id)
    }

    /// Get a mutable reference to a task by ID
    pub fn get_task_mut(&mut self, task_id: u32) -> Option<&mut Task> {
        self.tasks.iter_mut().find(|t| t.id == task_id)
    }

    /// Get next task ID for this board
    pub fn next_task_id(&self) -> u32 {
        self.tasks.iter().map(|t| t.id).max().unwrap_or(0) + 1
    }

    /// Get tasks by status
    pub fn tasks_by_status(&self, status: TaskStatus) -> Vec<&Task> {
        self.tasks.iter().filter(|t| t.status == status).collect()
    }

    /// Get tasks by priority
    pub fn tasks_by_priority(&self, priority: Priority) -> Vec<&Task> {
        self.tasks.iter().filter(|t| t.priority == priority).collect()
    }

    /// Count tasks by status
    pub fn task_counts(&self) -> TaskCounts {
        let mut counts = TaskCounts::default();
        for task in &self.tasks {
            match task.status {
                TaskStatus::Backlog => counts.backlog += 1,
                TaskStatus::InProgress => counts.in_progress += 1,
                TaskStatus::Review => counts.review += 1,
                TaskStatus::Done => counts.done += 1,
                TaskStatus::Blocked => counts.blocked += 1,
            }
        }
        counts
    }
}

/// Summary counts of tasks by status
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct TaskCounts {
    pub backlog: usize,
    pub in_progress: usize,
    pub review: usize,
    pub done: usize,
    pub blocked: usize,
}

impl TaskCounts {
    pub fn total(&self) -> usize {
        self.backlog + self.in_progress + self.review + self.done + self.blocked
    }
}

/// Task index for ticket ID allocation
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct TaskIndex {
    /// Maps "domain:task_id" to ticket ID (e.g., "development:40" -> "DEV-025")
    #[serde(default)]
    pub tasks: std::collections::HashMap<String, String>,
    /// Next sequence number per prefix (e.g., "DEV" -> 60)
    #[serde(default)]
    pub next_seq: std::collections::HashMap<String, u32>,
}

impl TaskIndex {
    /// Get the prefix for a domain
    pub fn prefix_for_domain(domain: &str) -> &'static str {
        match domain {
            "development" => "DEV",
            "ops" => "OPS",
            "research" => "RES",
            "security" => "SEC",
            "social" => "SOC",
            "token" => "TOK",
            "trading" => "TRD",
            _ => "TSK",
        }
    }

    /// Allocate a new ticket ID for a task
    pub fn allocate(&mut self, domain: &str, task_id: u32) -> String {
        let key = format!("{}:{}", domain, task_id);

        // Return existing if already allocated
        if let Some(ticket_id) = self.tasks.get(&key) {
            return ticket_id.clone();
        }

        // Allocate new
        let prefix = Self::prefix_for_domain(domain);
        let seq = self.next_seq.entry(prefix.to_string()).or_insert(1);
        let ticket_id = format!("{}-{:03}", prefix, *seq);
        *seq += 1;

        self.tasks.insert(key, ticket_id.clone());
        ticket_id
    }

    /// Get existing ticket ID if allocated
    pub fn get(&self, domain: &str, task_id: u32) -> Option<&String> {
        let key = format!("{}:{}", domain, task_id);
        self.tasks.get(&key)
    }
}

/// Request to create a new task
#[derive(Debug, Clone, Deserialize)]
pub struct CreateTaskRequest {
    pub task: String,
    pub soldier_type: String,
    #[serde(default)]
    pub priority: Option<Priority>,
    pub complexity: Option<String>,
    pub context: Option<String>,
    pub notes: Option<String>,
    #[serde(default)]
    pub acceptance_criteria: Vec<String>,
    #[serde(default)]
    pub files_involved: Vec<String>,
    #[serde(default)]
    pub context_files: Vec<String>,
    pub source: Option<String>,
    pub source_domain: Option<String>,
    pub sprint_id: Option<String>,
    #[serde(default)]
    pub blocked_by: Vec<String>,
    /// Earliest time this task may be dispatched (ISO-8601 string)
    pub do_not_dispatch_before: Option<String>,
}

/// Request to update a task
#[derive(Debug, Clone, Default, Deserialize)]
pub struct UpdateTaskRequest {
    pub task: Option<String>,
    pub soldier_type: Option<String>,
    pub status: Option<TaskStatus>,
    pub priority: Option<Priority>,
    pub complexity: Option<String>,
    pub context: Option<String>,
    pub notes: Option<String>,
    pub acceptance_criteria: Option<Vec<String>>,
    pub files_involved: Option<Vec<String>>,
    pub context_files: Option<Vec<String>>,
    pub completion_summary: Option<String>,
    pub soldier_id: Option<String>,
    pub result_file: Option<String>,
    pub blocked_by: Option<Vec<String>>,
    pub review: Option<TaskReview>,
    pub sprint_id: Option<String>,
    pub session_id: Option<String>,
    pub resume_count: Option<u32>,
    /// Earliest time this task may be dispatched (ISO-8601 string)
    pub do_not_dispatch_before: Option<String>,
}

/// Request to transition task status
#[derive(Debug, Clone, Deserialize)]
pub struct TransitionRequest {
    pub status: TaskStatus,
    /// Optional summary when completing
    pub completion_summary: Option<String>,
}

/// Request to create a handoff task in another domain
#[derive(Debug, Clone, Deserialize)]
pub struct HandoffRequest {
    pub target_domain: String,
    pub task: String,
    pub soldier_type: String,
    #[serde(default)]
    pub priority: Option<Priority>,
    pub context: Option<String>,
    pub notes: Option<String>,
    #[serde(default)]
    pub acceptance_criteria: Vec<String>,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_task_status_serde() {
        let status = TaskStatus::InProgress;
        let json = serde_json::to_string(&status).unwrap();
        assert_eq!(json, r#""in_progress""#);

        let parsed: TaskStatus = serde_json::from_str(r#""in_progress""#).unwrap();
        assert_eq!(parsed, TaskStatus::InProgress);
    }

    #[test]
    fn test_priority_serde() {
        let priority = Priority::High;
        let json = serde_json::to_string(&priority).unwrap();
        assert_eq!(json, r#""HIGH""#);

        let parsed: Priority = serde_json::from_str(r#""HIGH""#).unwrap();
        assert_eq!(parsed, Priority::High);
    }

    #[test]
    fn test_task_index_allocation() {
        let mut index = TaskIndex::default();

        let ticket1 = index.allocate("development", 40);
        assert_eq!(ticket1, "DEV-001");

        let ticket2 = index.allocate("development", 41);
        assert_eq!(ticket2, "DEV-002");

        // Re-allocating same task should return existing
        let ticket1_again = index.allocate("development", 40);
        assert_eq!(ticket1_again, "DEV-001");

        // Different domain
        let res_ticket = index.allocate("research", 1);
        assert_eq!(res_ticket, "RES-001");
    }

    #[test]
    fn test_board_task_counts() {
        let mut board = Board::new("test".into());
        board.tasks.push(Task::new(1, "Task 1".into(), "coder".into()));
        board.tasks.push(Task::new(2, "Task 2".into(), "coder".into()));

        board.tasks[0].status = TaskStatus::InProgress;
        board.tasks[1].status = TaskStatus::Done;

        let counts = board.task_counts();
        assert_eq!(counts.in_progress, 1);
        assert_eq!(counts.done, 1);
        assert_eq!(counts.total(), 2);
    }
}
