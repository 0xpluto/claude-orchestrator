//! Claude process representation and spawn requests

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

/// Status of a Claude process
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ProcessStatus {
    /// Process is queued, waiting to start
    Queued,
    /// Process is currently running
    Running,
    /// Process completed successfully
    Completed,
    /// Process failed with an error
    Failed,
    /// Process was manually killed
    Killed,
    /// Process timed out
    TimedOut,
}

impl ProcessStatus {
    pub fn is_terminal(&self) -> bool {
        matches!(
            self,
            ProcessStatus::Completed
                | ProcessStatus::Failed
                | ProcessStatus::Killed
                | ProcessStatus::TimedOut
        )
    }
}

/// A Claude process being tracked by the orchestrator
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ClaudeProcess {
    /// Unique identifier for this process
    pub id: Uuid,

    /// Task type/category (e.g., "capo-trading", "agent-research")
    pub task_type: String,

    /// Optional human-readable description
    pub description: Option<String>,

    /// Model being used (e.g., "opus", "sonnet")
    pub model: Option<String>,

    /// When the process was created/queued
    pub created_at: DateTime<Utc>,

    /// When the process started running
    pub started_at: Option<DateTime<Utc>>,

    /// When the process ended (success or failure)
    pub ended_at: Option<DateTime<Utc>>,

    /// OS process ID (if running)
    pub pid: Option<u32>,

    /// Current status
    pub status: ProcessStatus,

    /// Maximum turns allowed
    pub max_turns: u32,

    /// Actual turns used (from output)
    pub turns_used: Option<u32>,

    /// Input tokens used
    pub tokens_in: Option<u64>,

    /// Output tokens used
    pub tokens_out: Option<u64>,

    /// Cache read tokens
    pub cache_read_tokens: Option<u64>,

    /// Cache creation tokens
    pub cache_creation_tokens: Option<u64>,

    /// Total cost in USD (from Claude output)
    pub cost_usd: Option<f64>,

    /// Duration in milliseconds
    pub duration_ms: Option<u64>,

    /// Path to the prompt file used (if any)
    pub prompt_file: Option<String>,

    /// Session ID from Claude (for potential resume)
    pub session_id: Option<String>,

    /// Error message if failed
    pub error: Option<String>,

    /// The spawning script/source that requested this
    pub spawned_by: Option<String>,

    /// OS exit code from the child process
    pub exit_code: Option<i32>,
}

impl ClaudeProcess {
    pub fn new(task_type: impl Into<String>, max_turns: u32) -> Self {
        Self {
            id: Uuid::new_v4(),
            task_type: task_type.into(),
            description: None,
            model: None,
            created_at: Utc::now(),
            started_at: None,
            ended_at: None,
            pid: None,
            status: ProcessStatus::Queued,
            max_turns,
            turns_used: None,
            tokens_in: None,
            tokens_out: None,
            cache_read_tokens: None,
            cache_creation_tokens: None,
            cost_usd: None,
            duration_ms: None,
            prompt_file: None,
            session_id: None,
            error: None,
            spawned_by: None,
            exit_code: None,
        }
    }

    /// Calculate total tokens (in + out + cache)
    pub fn total_tokens(&self) -> u64 {
        self.tokens_in.unwrap_or(0)
            + self.tokens_out.unwrap_or(0)
            + self.cache_read_tokens.unwrap_or(0)
            + self.cache_creation_tokens.unwrap_or(0)
    }
}

/// Request to spawn a new Claude process
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SpawnRequest {
    /// Task type for categorization
    pub task_type: String,

    /// The prompt to send to Claude
    pub prompt: String,

    /// Optional description for logging
    pub description: Option<String>,

    /// Model to use (defaults to system default)
    pub model: Option<String>,

    /// Maximum turns (defaults to 10)
    pub max_turns: Option<u32>,

    /// Working directory for the process
    pub working_dir: Option<String>,

    /// Additional CLI arguments to pass
    pub extra_args: Option<Vec<String>>,

    /// Who/what is spawning this (for attribution)
    pub spawned_by: Option<String>,

    /// Timeout in seconds (defaults to 600)
    pub timeout_secs: Option<u64>,
}

impl SpawnRequest {
    pub fn new(task_type: impl Into<String>, prompt: impl Into<String>) -> Self {
        Self {
            task_type: task_type.into(),
            prompt: prompt.into(),
            description: None,
            model: None,
            max_turns: None,
            working_dir: None,
            extra_args: None,
            spawned_by: None,
            timeout_secs: None,
        }
    }

    pub fn with_model(mut self, model: impl Into<String>) -> Self {
        self.model = Some(model.into());
        self
    }

    pub fn with_max_turns(mut self, turns: u32) -> Self {
        self.max_turns = Some(turns);
        self
    }

    pub fn with_description(mut self, desc: impl Into<String>) -> Self {
        self.description = Some(desc.into());
        self
    }

    pub fn with_spawned_by(mut self, source: impl Into<String>) -> Self {
        self.spawned_by = Some(source.into());
        self
    }

    pub fn with_timeout(mut self, secs: u64) -> Self {
        self.timeout_secs = Some(secs);
        self
    }
}

/// Response from a spawn request
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SpawnResponse {
    /// The process ID assigned
    pub process_id: Uuid,

    /// Current status
    pub status: ProcessStatus,

    /// Result text (if completed)
    pub result: Option<String>,

    /// Error message (if failed)
    pub error: Option<String>,

    /// Usage metrics (if completed)
    pub usage: Option<ProcessUsage>,

    /// OS exit code from the child process (None if process didn't start or was killed by signal)
    pub exit_code: Option<i32>,

    /// Session ID for resuming (available on max_turns hit)
    pub session_id: Option<String>,
}

/// Usage information from a completed process
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ProcessUsage {
    pub tokens_in: u64,
    pub tokens_out: u64,
    pub cache_read_tokens: u64,
    pub cache_creation_tokens: u64,
    pub cost_usd: f64,
    pub duration_ms: u64,
    pub turns_used: u32,
    /// When the process started (for wall clock tracking)
    pub started_at: Option<chrono::DateTime<chrono::Utc>>,
    /// When the process ended (for wall clock tracking)
    pub ended_at: Option<chrono::DateTime<chrono::Utc>>,
}
