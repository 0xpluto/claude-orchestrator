//! SQLite persistence for process metrics and task linking

use crate::metrics::{ModelMetrics, TaskMetrics, UsageMetrics};
use crate::process::{ClaudeProcess, ProcessStatus};
use anyhow::{Context, Result};
use chrono::{DateTime, Duration, Utc};
use serde::{Deserialize, Serialize};
use sqlx::sqlite::{SqliteConnectOptions, SqlitePoolOptions};
use sqlx::{Row, SqlitePool};
use std::path::Path;
use std::str::FromStr;
use uuid::Uuid;

/// Link between a process and a kanban task
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ProcessTaskLink {
    pub process_id: Uuid,
    pub domain: String,
    pub task_id: u32,
    pub ticket_id: Option<String>,
    pub linked_at: DateTime<Utc>,
}

/// Record of a process that hit its max_turns limit
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MaxTurnsHit {
    pub id: i64,
    pub process_id: String,
    pub task_type: String,
    pub description: Option<String>,
    pub session_id: String,
    pub turns_used: u32,
    pub max_turns: u32,
    pub cost_usd: f64,
    pub tokens_in: u64,
    pub tokens_out: u64,
    pub hit_at: DateTime<Utc>,
    pub resumed: bool,
    pub resumed_at: Option<DateTime<Utc>>,
    pub resume_process_id: Option<String>,
}

/// Accumulated metrics for a kanban task
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct KanbanTaskMetrics {
    pub domain: String,
    pub task_id: u32,
    pub ticket_id: Option<String>,
    pub total_spawns: u64,
    pub total_tokens: u64,
    pub total_cost_usd: f64,
    /// Total active processing time (sum of all spawn durations)
    pub total_duration_ms: u64,
    /// When the first spawn started (for wall clock tracking)
    pub first_started_at: Option<DateTime<Utc>>,
    /// When the last spawn ended (for wall clock tracking)
    pub last_completed_at: Option<DateTime<Utc>>,
    pub last_updated: DateTime<Utc>,
}

/// Cost summary with per-domain and per-soldier-type rollups
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CostSummary {
    pub generated_at: DateTime<Utc>,
    pub today: CostWindow,
    pub last_24h: CostWindow,
    pub last_7d: CostWindow,
    pub all_time: CostWindow,
    pub by_domain_today: Vec<DomainCost>,
    pub by_soldier_type_today: Vec<SoldierTypeCost>,
    pub top_expensive_today: Vec<ExpensiveSpawn>,
}

/// Aggregate cost for a time window
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CostWindow {
    pub spawns: u64,
    pub cost_usd: f64,
}

/// Per-domain cost rollup
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DomainCost {
    pub domain: String,
    pub spawn_count: u64,
    pub total_turns: u64,
    pub total_cost_usd: f64,
    pub total_tokens: u64,
    pub avg_duration_ms: f64,
}

/// Per-soldier-type cost rollup
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SoldierTypeCost {
    pub task_type: String,
    pub spawn_count: u64,
    pub total_turns: u64,
    pub total_cost_usd: f64,
    pub total_tokens: u64,
    pub avg_cost_per_spawn: f64,
    pub success_rate: f64,
}

/// Most expensive individual spawn
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ExpensiveSpawn {
    pub process_id: String,
    pub task_type: String,
    pub description: Option<String>,
    pub cost_usd: f64,
    pub turns_used: Option<u32>,
    pub duration_ms: Option<u64>,
    pub status: String,
}

/// SQLite-backed metrics store
#[derive(Clone)]
pub struct MetricsStore {
    pool: SqlitePool,
}

impl MetricsStore {
    /// Create a new store, initializing the database if needed
    pub async fn new(db_path: impl AsRef<Path>) -> Result<Self> {
        let db_path = db_path.as_ref();

        // Create parent directory if needed
        if let Some(parent) = db_path.parent() {
            tokio::fs::create_dir_all(parent)
                .await
                .with_context(|| format!("Failed to create directory: {}", parent.display()))?;
        }

        let options = SqliteConnectOptions::from_str(&format!("sqlite:{}", db_path.display()))?
            .create_if_missing(true)
            .journal_mode(sqlx::sqlite::SqliteJournalMode::Wal);

        let pool = SqlitePoolOptions::new()
            .max_connections(5)
            .connect_with(options)
            .await
            .with_context(|| format!("Failed to connect to database: {}", db_path.display()))?;

        let store = Self { pool };
        store.init_schema().await?;

        Ok(store)
    }

    /// Get a reference to the underlying connection pool
    pub fn pool(&self) -> &SqlitePool {
        &self.pool
    }

    /// Initialize the database schema
    async fn init_schema(&self) -> Result<()> {
        sqlx::query(
            r#"
            CREATE TABLE IF NOT EXISTS processes (
                id TEXT PRIMARY KEY,
                task_type TEXT NOT NULL,
                description TEXT,
                model TEXT,
                created_at TEXT NOT NULL,
                started_at TEXT,
                ended_at TEXT,
                pid INTEGER,
                status TEXT NOT NULL,
                max_turns INTEGER NOT NULL,
                turns_used INTEGER,
                tokens_in INTEGER,
                tokens_out INTEGER,
                cache_read_tokens INTEGER,
                cache_creation_tokens INTEGER,
                cost_usd REAL,
                duration_ms INTEGER,
                prompt_file TEXT,
                session_id TEXT,
                error TEXT,
                spawned_by TEXT
            )
            "#,
        )
        .execute(&self.pool)
        .await
        .context("Failed to create processes table")?;

        // Index for common queries
        sqlx::query(
            r#"
            CREATE INDEX IF NOT EXISTS idx_processes_task_type ON processes(task_type);
            "#,
        )
        .execute(&self.pool)
        .await
        .context("Failed to create task_type index")?;

        sqlx::query(
            r#"
            CREATE INDEX IF NOT EXISTS idx_processes_status ON processes(status);
            "#,
        )
        .execute(&self.pool)
        .await
        .context("Failed to create status index")?;

        sqlx::query(
            r#"
            CREATE INDEX IF NOT EXISTS idx_processes_created_at ON processes(created_at);
            "#,
        )
        .execute(&self.pool)
        .await
        .context("Failed to create created_at index")?;

        // Migration: Add exit_code column to processes table if missing
        sqlx::query("ALTER TABLE processes ADD COLUMN exit_code INTEGER")
            .execute(&self.pool)
            .await
            .ok(); // Ignore error if column exists

        // Create process_tasks table for linking processes to kanban tasks
        sqlx::query(
            r#"
            CREATE TABLE IF NOT EXISTS process_tasks (
                process_id TEXT NOT NULL,
                domain TEXT NOT NULL,
                task_id INTEGER NOT NULL,
                ticket_id TEXT,
                linked_at TEXT NOT NULL,
                PRIMARY KEY (process_id, domain, task_id)
            )
            "#,
        )
        .execute(&self.pool)
        .await
        .context("Failed to create process_tasks table")?;

        // Index for finding processes by task
        sqlx::query(
            r#"
            CREATE INDEX IF NOT EXISTS idx_process_tasks_task ON process_tasks(domain, task_id);
            "#,
        )
        .execute(&self.pool)
        .await
        .context("Failed to create process_tasks index")?;

        // Create task_metrics table for accumulated metrics per task
        sqlx::query(
            r#"
            CREATE TABLE IF NOT EXISTS task_metrics (
                domain TEXT NOT NULL,
                task_id INTEGER NOT NULL,
                ticket_id TEXT,
                total_spawns INTEGER DEFAULT 0,
                total_tokens INTEGER DEFAULT 0,
                total_cost_usd REAL DEFAULT 0.0,
                total_duration_ms INTEGER DEFAULT 0,
                first_started_at TEXT,
                last_completed_at TEXT,
                last_updated TEXT NOT NULL,
                PRIMARY KEY (domain, task_id)
            )
            "#,
        )
        .execute(&self.pool)
        .await
        .context("Failed to create task_metrics table")?;

        // Migration: Add wall clock columns if missing
        sqlx::query("ALTER TABLE task_metrics ADD COLUMN first_started_at TEXT")
            .execute(&self.pool)
            .await
            .ok(); // Ignore error if column exists
        sqlx::query("ALTER TABLE task_metrics ADD COLUMN last_completed_at TEXT")
            .execute(&self.pool)
            .await
            .ok(); // Ignore error if column exists

        // =========================================================================
        // Kanban Board Tables
        // =========================================================================

        // Boards table
        sqlx::query(
            r#"
            CREATE TABLE IF NOT EXISTS boards (
                domain TEXT PRIMARY KEY,
                mandate TEXT,
                status TEXT NOT NULL DEFAULT 'in_progress',
                cycle INTEGER NOT NULL DEFAULT 1,
                note TEXT,
                created_at TEXT NOT NULL,
                updated_at TEXT NOT NULL
            )
            "#,
        )
        .execute(&self.pool)
        .await
        .context("Failed to create boards table")?;

        // Tasks table
        sqlx::query(
            r#"
            CREATE TABLE IF NOT EXISTS tasks (
                domain TEXT NOT NULL,
                id INTEGER NOT NULL,
                ticket_id TEXT,
                task TEXT NOT NULL,
                soldier_type TEXT NOT NULL,
                status TEXT NOT NULL DEFAULT 'backlog',
                priority TEXT NOT NULL DEFAULT 'MEDIUM',
                complexity TEXT,
                context TEXT,
                notes TEXT,
                acceptance_criteria TEXT,
                files_involved TEXT,
                created_at TEXT,
                started_at TEXT,
                completed_at TEXT,
                completion_summary TEXT,
                actionable_for TEXT,
                source TEXT,
                source_domain TEXT,
                sprint_id TEXT,
                output_action TEXT,
                soldier_id TEXT,
                result_file TEXT,
                blocked_by TEXT,
                review TEXT,
                session_id TEXT,
                resume_count INTEGER DEFAULT 0,
                PRIMARY KEY (domain, id),
                FOREIGN KEY (domain) REFERENCES boards(domain)
            )
            "#,
        )
        .execute(&self.pool)
        .await
        .context("Failed to create tasks table")?;

        // Migration: add session_id and resume_count columns to existing tasks tables
        // SQLite ALTER TABLE ADD COLUMN is safe to call — errors if column exists (ignored)
        sqlx::query("ALTER TABLE tasks ADD COLUMN session_id TEXT")
            .execute(&self.pool)
            .await
            .ok(); // Ignore error if column already exists
        sqlx::query("ALTER TABLE tasks ADD COLUMN resume_count INTEGER DEFAULT 0")
            .execute(&self.pool)
            .await
            .ok(); // Ignore error if column already exists

        // Indexes for tasks
        sqlx::query(
            r#"CREATE INDEX IF NOT EXISTS idx_tasks_status ON tasks(domain, status)"#,
        )
        .execute(&self.pool)
        .await
        .context("Failed to create tasks status index")?;

        sqlx::query(
            r#"CREATE INDEX IF NOT EXISTS idx_tasks_priority ON tasks(domain, priority)"#,
        )
        .execute(&self.pool)
        .await
        .context("Failed to create tasks priority index")?;

        sqlx::query(
            r#"CREATE INDEX IF NOT EXISTS idx_tasks_ticket ON tasks(ticket_id)"#,
        )
        .execute(&self.pool)
        .await
        .context("Failed to create tasks ticket index")?;

        // Standing tasks table
        sqlx::query(
            r#"
            CREATE TABLE IF NOT EXISTS standing_tasks (
                domain TEXT NOT NULL,
                id TEXT NOT NULL,
                task TEXT NOT NULL,
                task_type TEXT NOT NULL,
                frequency TEXT NOT NULL,
                last_run TEXT,
                PRIMARY KEY (domain, id),
                FOREIGN KEY (domain) REFERENCES boards(domain)
            )
            "#,
        )
        .execute(&self.pool)
        .await
        .context("Failed to create standing_tasks table")?;

        // Ticket ID sequence table
        sqlx::query(
            r#"
            CREATE TABLE IF NOT EXISTS ticket_sequences (
                prefix TEXT PRIMARY KEY,
                next_seq INTEGER NOT NULL DEFAULT 1
            )
            "#,
        )
        .execute(&self.pool)
        .await
        .context("Failed to create ticket_sequences table")?;

        // =========================================================================
        // Git Worktree State
        // =========================================================================

        sqlx::query(
            r#"
            CREATE TABLE IF NOT EXISTS worktree_state (
                domain TEXT NOT NULL,
                task_id INTEGER NOT NULL,
                ticket_id TEXT NOT NULL,
                branch_name TEXT NOT NULL,
                worktree_path TEXT NOT NULL,
                state TEXT NOT NULL DEFAULT 'active',
                pr_number INTEGER,
                pr_url TEXT,
                created_at TEXT NOT NULL,
                updated_at TEXT NOT NULL,
                PRIMARY KEY (domain, task_id)
            )
            "#,
        )
        .execute(&self.pool)
        .await
        .context("Failed to create worktree_state table")?;

        sqlx::query(
            r#"CREATE INDEX IF NOT EXISTS idx_worktree_ticket ON worktree_state(ticket_id)"#,
        )
        .execute(&self.pool)
        .await
        .context("Failed to create worktree ticket index")?;

        // =========================================================================
        // Objectives Hierarchy (Goals → Milestones → Sprints → Tasks)
        // =========================================================================

        sqlx::query(
            r#"
            CREATE TABLE IF NOT EXISTS objectives (
                id TEXT PRIMARY KEY,
                parent_id TEXT REFERENCES objectives(id),
                level TEXT NOT NULL CHECK (level IN ('goal', 'milestone', 'sprint')),
                title TEXT NOT NULL,
                description TEXT,
                status TEXT NOT NULL DEFAULT 'pending',
                blocker TEXT,
                priority INTEGER NOT NULL DEFAULT 0,
                domain TEXT,
                metadata TEXT,
                created_at TEXT NOT NULL,
                updated_at TEXT NOT NULL
            )
            "#,
        )
        .execute(&self.pool)
        .await
        .context("Failed to create objectives table")?;

        sqlx::query(
            r#"CREATE INDEX IF NOT EXISTS idx_objectives_parent ON objectives(parent_id)"#,
        )
        .execute(&self.pool)
        .await
        .context("Failed to create objectives parent index")?;

        sqlx::query(
            r#"CREATE INDEX IF NOT EXISTS idx_objectives_level ON objectives(level)"#,
        )
        .execute(&self.pool)
        .await
        .context("Failed to create objectives level index")?;

        sqlx::query(
            r#"CREATE INDEX IF NOT EXISTS idx_objectives_status ON objectives(status)"#,
        )
        .execute(&self.pool)
        .await
        .context("Failed to create objectives status index")?;

        sqlx::query(
            r#"CREATE INDEX IF NOT EXISTS idx_objectives_domain ON objectives(domain)"#,
        )
        .execute(&self.pool)
        .await
        .context("Failed to create objectives domain index")?;

        // Add objective_id column to tasks table (migration - ignores if exists)
        sqlx::query("ALTER TABLE tasks ADD COLUMN objective_id TEXT REFERENCES objectives(id)")
            .execute(&self.pool)
            .await
            .ok(); // Ignore error if column exists

        // Add context_files column to tasks table (migration - ignores if exists)
        sqlx::query("ALTER TABLE tasks ADD COLUMN context_files TEXT")
            .execute(&self.pool)
            .await
            .ok(); // Ignore error if column exists

        // Add retry_count column to tasks table (migration - ignores if exists)
        sqlx::query("ALTER TABLE tasks ADD COLUMN retry_count INTEGER NOT NULL DEFAULT 0")
            .execute(&self.pool)
            .await
            .ok(); // Ignore error if column exists

        // Add do_not_dispatch_before column to tasks table (migration - ignores if exists)
        sqlx::query("ALTER TABLE tasks ADD COLUMN do_not_dispatch_before TEXT")
            .execute(&self.pool)
            .await
            .ok(); // Ignore error if column exists

        // Max turns hits table - tracks soldiers/agents that hit turn limits for diagnostics
        sqlx::query(
            r#"
            CREATE TABLE IF NOT EXISTS max_turns_hits (
                id INTEGER PRIMARY KEY AUTOINCREMENT,
                process_id TEXT NOT NULL,
                task_type TEXT NOT NULL,
                description TEXT,
                session_id TEXT NOT NULL,
                turns_used INTEGER NOT NULL,
                max_turns INTEGER NOT NULL,
                cost_usd REAL,
                tokens_in INTEGER,
                tokens_out INTEGER,
                hit_at TEXT NOT NULL,
                resumed BOOLEAN DEFAULT false,
                resumed_at TEXT,
                resume_process_id TEXT,
                FOREIGN KEY (process_id) REFERENCES processes(id)
            )
            "#,
        )
        .execute(&self.pool)
        .await
        .context("Failed to create max_turns_hits table")?;

        sqlx::query(r#"CREATE INDEX IF NOT EXISTS idx_max_turns_task_type ON max_turns_hits(task_type)"#)
            .execute(&self.pool)
            .await
            .context("Failed to create max_turns_hits task_type index")?;

        sqlx::query(r#"CREATE INDEX IF NOT EXISTS idx_max_turns_hit_at ON max_turns_hits(hit_at)"#)
            .execute(&self.pool)
            .await
            .context("Failed to create max_turns_hits hit_at index")?;

        Ok(())
    }

    /// Insert a new process
    pub async fn insert_process(&self, process: &ClaudeProcess) -> Result<()> {
        sqlx::query(
            r#"
            INSERT INTO processes (
                id, task_type, description, model, created_at, started_at, ended_at,
                pid, status, max_turns, turns_used, tokens_in, tokens_out,
                cache_read_tokens, cache_creation_tokens, cost_usd, duration_ms,
                prompt_file, session_id, error, spawned_by, exit_code
            ) VALUES (
                ?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15,
                ?16, ?17, ?18, ?19, ?20, ?21, ?22
            )
            "#,
        )
        .bind(process.id.to_string())
        .bind(&process.task_type)
        .bind(&process.description)
        .bind(&process.model)
        .bind(process.created_at.to_rfc3339())
        .bind(process.started_at.map(|t| t.to_rfc3339()))
        .bind(process.ended_at.map(|t| t.to_rfc3339()))
        .bind(process.pid.map(|p| p as i64))
        .bind(status_to_string(process.status))
        .bind(process.max_turns as i64)
        .bind(process.turns_used.map(|t| t as i64))
        .bind(process.tokens_in.map(|t| t as i64))
        .bind(process.tokens_out.map(|t| t as i64))
        .bind(process.cache_read_tokens.map(|t| t as i64))
        .bind(process.cache_creation_tokens.map(|t| t as i64))
        .bind(process.cost_usd)
        .bind(process.duration_ms.map(|d| d as i64))
        .bind(&process.prompt_file)
        .bind(&process.session_id)
        .bind(&process.error)
        .bind(&process.spawned_by)
        .bind(process.exit_code)
        .execute(&self.pool)
        .await
        .with_context(|| format!("Failed to insert process: {}", process.id))?;

        Ok(())
    }

    /// Update an existing process
    pub async fn update_process(&self, process: &ClaudeProcess) -> Result<()> {
        sqlx::query(
            r#"
            UPDATE processes SET
                started_at = ?1,
                ended_at = ?2,
                pid = ?3,
                status = ?4,
                turns_used = ?5,
                tokens_in = ?6,
                tokens_out = ?7,
                cache_read_tokens = ?8,
                cache_creation_tokens = ?9,
                cost_usd = ?10,
                duration_ms = ?11,
                session_id = ?12,
                error = ?13,
                exit_code = ?14
            WHERE id = ?15
            "#,
        )
        .bind(process.started_at.map(|t| t.to_rfc3339()))
        .bind(process.ended_at.map(|t| t.to_rfc3339()))
        .bind(process.pid.map(|p| p as i64))
        .bind(status_to_string(process.status))
        .bind(process.turns_used.map(|t| t as i64))
        .bind(process.tokens_in.map(|t| t as i64))
        .bind(process.tokens_out.map(|t| t as i64))
        .bind(process.cache_read_tokens.map(|t| t as i64))
        .bind(process.cache_creation_tokens.map(|t| t as i64))
        .bind(process.cost_usd)
        .bind(process.duration_ms.map(|d| d as i64))
        .bind(&process.session_id)
        .bind(&process.error)
        .bind(process.exit_code)
        .bind(process.id.to_string())
        .execute(&self.pool)
        .await
        .with_context(|| format!("Failed to update process: {}", process.id))?;

        Ok(())
    }

    /// Get a process by ID
    pub async fn get_process(&self, id: Uuid) -> Result<Option<ClaudeProcess>> {
        let row = sqlx::query(
            r#"
            SELECT * FROM processes WHERE id = ?1
            "#,
        )
        .bind(id.to_string())
        .fetch_optional(&self.pool)
        .await
        .with_context(|| format!("Failed to get process: {}", id))?;

        match row {
            Some(row) => Ok(Some(row_to_process(&row)?)),
            None => Ok(None),
        }
    }

    /// Get all active (non-terminal) processes
    pub async fn get_active_processes(&self) -> Result<Vec<ClaudeProcess>> {
        let rows = sqlx::query(
            r#"
            SELECT * FROM processes
            WHERE status IN ('queued', 'running')
            ORDER BY created_at DESC
            "#,
        )
        .fetch_all(&self.pool)
        .await
        .context("Failed to get active processes")?;

        rows.iter().map(row_to_process).collect()
    }

    /// Get recent processes (last N)
    pub async fn get_recent_processes(&self, limit: u32) -> Result<Vec<ClaudeProcess>> {
        let rows = sqlx::query(
            r#"
            SELECT * FROM processes
            ORDER BY created_at DESC
            LIMIT ?1
            "#,
        )
        .bind(limit as i64)
        .fetch_all(&self.pool)
        .await
        .context("Failed to get recent processes")?;

        rows.iter().map(row_to_process).collect()
    }

    /// Record a max_turns hit for diagnostics
    pub async fn insert_max_turns_hit(
        &self,
        process_id: &str,
        task_type: &str,
        description: Option<&str>,
        session_id: &str,
        turns_used: u32,
        max_turns: u32,
        cost_usd: f64,
        tokens_in: u64,
        tokens_out: u64,
    ) -> Result<i64> {
        let result = sqlx::query(
            r#"
            INSERT INTO max_turns_hits (
                process_id, task_type, description, session_id,
                turns_used, max_turns, cost_usd, tokens_in, tokens_out, hit_at
            ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10)
            "#,
        )
        .bind(process_id)
        .bind(task_type)
        .bind(description)
        .bind(session_id)
        .bind(turns_used as i64)
        .bind(max_turns as i64)
        .bind(cost_usd)
        .bind(tokens_in as i64)
        .bind(tokens_out as i64)
        .bind(Utc::now().to_rfc3339())
        .execute(&self.pool)
        .await
        .context("Failed to insert max_turns hit")?;

        Ok(result.last_insert_rowid())
    }

    /// Mark a max_turns hit as resumed
    pub async fn mark_max_turns_resumed(
        &self,
        session_id: &str,
        resume_process_id: &str,
    ) -> Result<()> {
        sqlx::query(
            r#"
            UPDATE max_turns_hits
            SET resumed = true, resumed_at = ?1, resume_process_id = ?2
            WHERE session_id = ?3
            "#,
        )
        .bind(Utc::now().to_rfc3339())
        .bind(resume_process_id)
        .bind(session_id)
        .execute(&self.pool)
        .await
        .context("Failed to mark max_turns as resumed")?;

        Ok(())
    }

    /// Get all max_turns hits (for diagnostics)
    pub async fn get_max_turns_hits(&self, limit: Option<u32>) -> Result<Vec<MaxTurnsHit>> {
        let limit = limit.unwrap_or(100);
        let rows = sqlx::query(
            r#"
            SELECT * FROM max_turns_hits
            ORDER BY hit_at DESC
            LIMIT ?1
            "#,
        )
        .bind(limit as i64)
        .fetch_all(&self.pool)
        .await
        .context("Failed to get max_turns hits")?;

        rows.iter().map(row_to_max_turns_hit).collect()
    }

    /// Get max_turns hits by task_type (to identify problematic soldiers)
    pub async fn get_max_turns_hits_by_task_type(&self, task_type: &str) -> Result<Vec<MaxTurnsHit>> {
        let rows = sqlx::query(
            r#"
            SELECT * FROM max_turns_hits
            WHERE task_type = ?1
            ORDER BY hit_at DESC
            "#,
        )
        .bind(task_type)
        .fetch_all(&self.pool)
        .await
        .context("Failed to get max_turns hits by task_type")?;

        rows.iter().map(row_to_max_turns_hit).collect()
    }

    /// Get unresolved max_turns hits (not yet resumed)
    pub async fn get_unresolved_max_turns_hits(&self) -> Result<Vec<MaxTurnsHit>> {
        let rows = sqlx::query(
            r#"
            SELECT * FROM max_turns_hits
            WHERE resumed = false
            ORDER BY hit_at DESC
            "#,
        )
        .fetch_all(&self.pool)
        .await
        .context("Failed to get unresolved max_turns hits")?;

        rows.iter().map(row_to_max_turns_hit).collect()
    }

    /// Get aggregate usage metrics
    pub async fn get_usage_metrics(&self) -> Result<UsageMetrics> {
        let now = Utc::now();
        let today_start = now.date_naive().and_hms_opt(0, 0, 0).unwrap();
        let week_start = (now - Duration::days(7)).date_naive().and_hms_opt(0, 0, 0).unwrap();

        // Total counts
        let total: (i64,) = sqlx::query_as("SELECT COUNT(*) FROM processes")
            .fetch_one(&self.pool)
            .await?;

        let active: (i64,) =
            sqlx::query_as("SELECT COUNT(*) FROM processes WHERE status IN ('queued', 'running')")
                .fetch_one(&self.pool)
                .await?;

        let completed: (i64,) =
            sqlx::query_as("SELECT COUNT(*) FROM processes WHERE status = 'completed'")
                .fetch_one(&self.pool)
                .await?;

        let failed: (i64,) =
            sqlx::query_as("SELECT COUNT(*) FROM processes WHERE status IN ('failed', 'killed', 'timed_out')")
                .fetch_one(&self.pool)
                .await?;

        // Today's usage
        let today_stats: (i64, f64) = sqlx::query_as(
            r#"
            SELECT
                CAST(COALESCE(SUM(COALESCE(tokens_in, 0) + COALESCE(tokens_out, 0) + COALESCE(cache_read_tokens, 0) + COALESCE(cache_creation_tokens, 0)), 0) AS INTEGER),
                CAST(COALESCE(SUM(cost_usd), 0.0) AS REAL)
            FROM processes
            WHERE created_at >= ?1
            "#,
        )
        .bind(today_start.to_string())
        .fetch_one(&self.pool)
        .await?;

        // Week's usage
        let week_stats: (i64, f64) = sqlx::query_as(
            r#"
            SELECT
                CAST(COALESCE(SUM(COALESCE(tokens_in, 0) + COALESCE(tokens_out, 0) + COALESCE(cache_read_tokens, 0) + COALESCE(cache_creation_tokens, 0)), 0) AS INTEGER),
                CAST(COALESCE(SUM(cost_usd), 0.0) AS REAL)
            FROM processes
            WHERE created_at >= ?1
            "#,
        )
        .bind(week_start.to_string())
        .fetch_one(&self.pool)
        .await?;

        // By task type
        let task_rows = sqlx::query(
            r#"
            SELECT
                task_type,
                COUNT(*) as run_count,
                COALESCE(SUM(COALESCE(tokens_in, 0) + COALESCE(tokens_out, 0) + COALESCE(cache_read_tokens, 0) + COALESCE(cache_creation_tokens, 0)), 0) as total_tokens,
                CAST(COALESCE(SUM(cost_usd), 0.0) AS REAL) as total_cost,
                AVG(duration_ms) as avg_duration,
                SUM(CASE WHEN status = 'completed' THEN 1 ELSE 0 END) * 1.0 / COUNT(*) as success_rate
            FROM processes
            GROUP BY task_type
            "#,
        )
        .fetch_all(&self.pool)
        .await?;

        let mut by_task_type = std::collections::HashMap::new();
        for row in &task_rows {
            let task_type: String = row.get("task_type");
            let run_count: i64 = row.get("run_count");
            let total_tokens: i64 = row.get("total_tokens");
            let total_cost: f64 = row.get("total_cost");
            let avg_duration: Option<f64> = row.get("avg_duration");
            let success_rate: f64 = row.get("success_rate");

            by_task_type.insert(
                task_type.clone(),
                TaskMetrics {
                    task_type: task_type.clone(),
                    run_count: run_count as u64,
                    total_tokens: total_tokens as u64,
                    total_cost_usd: total_cost,
                    avg_tokens_per_run: if run_count > 0 {
                        total_tokens as f64 / run_count as f64
                    } else {
                        0.0
                    },
                    avg_cost_per_run: if run_count > 0 {
                        total_cost / run_count as f64
                    } else {
                        0.0
                    },
                    avg_duration_ms: avg_duration.unwrap_or(0.0),
                    success_rate,
                },
            );
        }

        // By model
        let model_rows = sqlx::query(
            r#"
            SELECT
                COALESCE(model, 'unknown') as model,
                COUNT(*) as request_count,
                COALESCE(SUM(COALESCE(tokens_in, 0) + COALESCE(tokens_out, 0) + COALESCE(cache_read_tokens, 0) + COALESCE(cache_creation_tokens, 0)), 0) as total_tokens,
                COALESCE(SUM(cost_usd), 0) as total_cost
            FROM processes
            GROUP BY model
            "#,
        )
        .fetch_all(&self.pool)
        .await?;

        let mut by_model = std::collections::HashMap::new();
        for row in &model_rows {
            let model: String = row.get("model");
            let request_count: i64 = row.get("request_count");
            let total_tokens: i64 = row.get("total_tokens");
            let total_cost: f64 = row.get("total_cost");

            by_model.insert(
                model.clone(),
                ModelMetrics {
                    model,
                    request_count: request_count as u64,
                    total_tokens: total_tokens as u64,
                    total_cost_usd: total_cost,
                },
            );
        }

        Ok(UsageMetrics {
            total_processes: total.0 as u64,
            active_processes: active.0 as u64,
            completed_processes: completed.0 as u64,
            failed_processes: failed.0 as u64,
            tokens_today: today_stats.0 as u64,
            tokens_this_week: week_stats.0 as u64,
            cost_today_usd: today_stats.1,
            cost_this_week_usd: week_stats.1,
            by_task_type,
            by_model,
        })
    }

    /// Get cost summary with per-domain and per-soldier-type rollups
    ///
    /// Extracts domain from task_type patterns like "soldier-development-coder" or "capo-trading".
    /// Returns costs for today, last 24h, last 7 days, and all time.
    pub async fn get_cost_summary(&self) -> Result<CostSummary> {
        let now = Utc::now();
        let today_start = now.date_naive().and_hms_opt(0, 0, 0).unwrap();
        let last_24h = now - Duration::hours(24);
        let last_7d = now - Duration::days(7);

        // Per-domain costs (today)
        let domain_rows_today = sqlx::query(
            r#"
            SELECT
                CASE
                    WHEN task_type LIKE 'soldier-%' THEN
                        SUBSTR(task_type, 9, INSTR(SUBSTR(task_type, 9), '-') - 1)
                    WHEN task_type LIKE 'capo-%' THEN
                        SUBSTR(task_type, 6)
                    ELSE task_type
                END as domain,
                COUNT(*) as spawn_count,
                COALESCE(SUM(COALESCE(turns_used, 0)), 0) as total_turns,
                CAST(COALESCE(SUM(cost_usd), 0.0) AS REAL) as total_cost,
                COALESCE(SUM(COALESCE(tokens_in, 0) + COALESCE(tokens_out, 0)), 0) as total_tokens,
                AVG(duration_ms) as avg_duration_ms
            FROM processes
            WHERE created_at >= ?1
            GROUP BY domain
            ORDER BY total_cost DESC
            "#,
        )
        .bind(today_start.to_string())
        .fetch_all(&self.pool)
        .await
        .context("Failed to query per-domain costs for today")?;

        let mut by_domain_today = Vec::new();
        for row in &domain_rows_today {
            by_domain_today.push(DomainCost {
                domain: row.get("domain"),
                spawn_count: row.get::<i64, _>("spawn_count") as u64,
                total_turns: row.get::<i64, _>("total_turns") as u64,
                total_cost_usd: row.get("total_cost"),
                total_tokens: row.get::<i64, _>("total_tokens") as u64,
                avg_duration_ms: row.get::<Option<f64>, _>("avg_duration_ms").unwrap_or(0.0),
            });
        }

        // Per-soldier-type costs (today)
        let soldier_rows_today = sqlx::query(
            r#"
            SELECT
                task_type,
                COUNT(*) as spawn_count,
                COALESCE(SUM(COALESCE(turns_used, 0)), 0) as total_turns,
                CAST(COALESCE(SUM(cost_usd), 0.0) AS REAL) as total_cost,
                COALESCE(SUM(COALESCE(tokens_in, 0) + COALESCE(tokens_out, 0)), 0) as total_tokens,
                AVG(COALESCE(cost_usd, 0.0)) as avg_cost_per_spawn,
                SUM(CASE WHEN status = 'completed' THEN 1 ELSE 0 END) * 1.0 / COUNT(*) as success_rate
            FROM processes
            WHERE task_type LIKE 'soldier-%' AND created_at >= ?1
            GROUP BY task_type
            ORDER BY total_cost DESC
            "#,
        )
        .bind(today_start.to_string())
        .fetch_all(&self.pool)
        .await
        .context("Failed to query per-soldier-type costs")?;

        let mut by_soldier_type_today = Vec::new();
        for row in &soldier_rows_today {
            by_soldier_type_today.push(SoldierTypeCost {
                task_type: row.get("task_type"),
                spawn_count: row.get::<i64, _>("spawn_count") as u64,
                total_turns: row.get::<i64, _>("total_turns") as u64,
                total_cost_usd: row.get("total_cost"),
                total_tokens: row.get::<i64, _>("total_tokens") as u64,
                avg_cost_per_spawn: row.get("avg_cost_per_spawn"),
                success_rate: row.get("success_rate"),
            });
        }

        // Aggregate totals across time windows
        let totals_today: (i64, f64) = sqlx::query_as(
            r#"
            SELECT
                CAST(COUNT(*) AS INTEGER),
                CAST(COALESCE(SUM(cost_usd), 0.0) AS REAL)
            FROM processes WHERE created_at >= ?1
            "#,
        )
        .bind(today_start.to_string())
        .fetch_one(&self.pool)
        .await?;

        let totals_24h: (i64, f64) = sqlx::query_as(
            r#"
            SELECT
                CAST(COUNT(*) AS INTEGER),
                CAST(COALESCE(SUM(cost_usd), 0.0) AS REAL)
            FROM processes WHERE created_at >= ?1
            "#,
        )
        .bind(last_24h.to_rfc3339())
        .fetch_one(&self.pool)
        .await?;

        let totals_7d: (i64, f64) = sqlx::query_as(
            r#"
            SELECT
                CAST(COUNT(*) AS INTEGER),
                CAST(COALESCE(SUM(cost_usd), 0.0) AS REAL)
            FROM processes WHERE created_at >= ?1
            "#,
        )
        .bind(last_7d.to_rfc3339())
        .fetch_one(&self.pool)
        .await?;

        let totals_all: (i64, f64) = sqlx::query_as(
            r#"
            SELECT
                CAST(COUNT(*) AS INTEGER),
                CAST(COALESCE(SUM(cost_usd), 0.0) AS REAL)
            FROM processes
            "#,
        )
        .fetch_one(&self.pool)
        .await?;

        // Top 10 most expensive individual spawns today
        let expensive_rows = sqlx::query(
            r#"
            SELECT id, task_type, description, cost_usd, turns_used, duration_ms, status,
                   started_at, ended_at
            FROM processes
            WHERE created_at >= ?1 AND cost_usd IS NOT NULL AND cost_usd > 0
            ORDER BY cost_usd DESC
            LIMIT 10
            "#,
        )
        .bind(today_start.to_string())
        .fetch_all(&self.pool)
        .await
        .context("Failed to query top expensive spawns")?;

        let mut top_expensive_today = Vec::new();
        for row in &expensive_rows {
            top_expensive_today.push(ExpensiveSpawn {
                process_id: row.get("id"),
                task_type: row.get("task_type"),
                description: row.get("description"),
                cost_usd: row.get::<Option<f64>, _>("cost_usd").unwrap_or(0.0),
                turns_used: row.get::<Option<i64>, _>("turns_used").map(|v| v as u32),
                duration_ms: row.get::<Option<i64>, _>("duration_ms").map(|v| v as u64),
                status: row.get("status"),
            });
        }

        Ok(CostSummary {
            generated_at: now,
            today: CostWindow {
                spawns: totals_today.0 as u64,
                cost_usd: totals_today.1,
            },
            last_24h: CostWindow {
                spawns: totals_24h.0 as u64,
                cost_usd: totals_24h.1,
            },
            last_7d: CostWindow {
                spawns: totals_7d.0 as u64,
                cost_usd: totals_7d.1,
            },
            all_time: CostWindow {
                spawns: totals_all.0 as u64,
                cost_usd: totals_all.1,
            },
            by_domain_today,
            by_soldier_type_today,
            top_expensive_today,
        })
    }

    /// Get processes by task type within a time range
    pub async fn get_processes_by_task_type(
        &self,
        task_type: &str,
        since: Option<DateTime<Utc>>,
        limit: Option<u32>,
    ) -> Result<Vec<ClaudeProcess>> {
        let since_str = since
            .unwrap_or(Utc::now() - Duration::days(30))
            .to_rfc3339();
        let limit = limit.unwrap_or(100) as i64;

        let rows = sqlx::query(
            r#"
            SELECT * FROM processes
            WHERE task_type = ?1 AND created_at >= ?2
            ORDER BY created_at DESC
            LIMIT ?3
            "#,
        )
        .bind(task_type)
        .bind(since_str)
        .bind(limit)
        .fetch_all(&self.pool)
        .await?;

        rows.iter().map(row_to_process).collect()
    }

    // =========================================================================
    // Task Linking Methods
    // =========================================================================

    /// Link a process to a kanban task
    pub async fn link_process_to_task(
        &self,
        process_id: Uuid,
        domain: &str,
        task_id: u32,
        ticket_id: Option<&str>,
    ) -> Result<()> {
        let now = Utc::now().to_rfc3339();

        sqlx::query(
            r#"
            INSERT OR REPLACE INTO process_tasks (process_id, domain, task_id, ticket_id, linked_at)
            VALUES (?1, ?2, ?3, ?4, ?5)
            "#,
        )
        .bind(process_id.to_string())
        .bind(domain)
        .bind(task_id as i64)
        .bind(ticket_id)
        .bind(&now)
        .execute(&self.pool)
        .await
        .with_context(|| {
            format!(
                "Failed to link process {} to task {}:{}",
                process_id, domain, task_id
            )
        })?;

        tracing::debug!(
            process_id = %process_id,
            domain = domain,
            task_id = task_id,
            "Linked process to task"
        );

        Ok(())
    }

    /// Get all processes linked to a task
    pub async fn get_processes_for_task(
        &self,
        domain: &str,
        task_id: u32,
    ) -> Result<Vec<ClaudeProcess>> {
        let rows = sqlx::query(
            r#"
            SELECT p.* FROM processes p
            INNER JOIN process_tasks pt ON p.id = pt.process_id
            WHERE pt.domain = ?1 AND pt.task_id = ?2
            ORDER BY p.created_at DESC
            "#,
        )
        .bind(domain)
        .bind(task_id as i64)
        .fetch_all(&self.pool)
        .await
        .with_context(|| format!("Failed to get processes for task {}:{}", domain, task_id))?;

        rows.iter().map(row_to_process).collect()
    }

    /// Get task links for a process
    pub async fn get_task_links_for_process(&self, process_id: Uuid) -> Result<Vec<ProcessTaskLink>> {
        let rows = sqlx::query(
            r#"
            SELECT * FROM process_tasks WHERE process_id = ?1
            "#,
        )
        .bind(process_id.to_string())
        .fetch_all(&self.pool)
        .await
        .with_context(|| format!("Failed to get task links for process {}", process_id))?;

        let mut links = Vec::new();
        for row in rows {
            links.push(ProcessTaskLink {
                process_id: Uuid::parse_str(row.get::<&str, _>("process_id"))?,
                domain: row.get("domain"),
                task_id: row.get::<i64, _>("task_id") as u32,
                ticket_id: row.get("ticket_id"),
                linked_at: DateTime::parse_from_rfc3339(row.get::<&str, _>("linked_at"))?
                    .with_timezone(&Utc),
            });
        }

        Ok(links)
    }

    // =========================================================================
    // Task Metrics Methods
    // =========================================================================

    /// Get accumulated metrics for a task
    pub async fn get_task_metrics(&self, domain: &str, task_id: u32) -> Result<Option<KanbanTaskMetrics>> {
        let row = sqlx::query(
            r#"
            SELECT * FROM task_metrics WHERE domain = ?1 AND task_id = ?2
            "#,
        )
        .bind(domain)
        .bind(task_id as i64)
        .fetch_optional(&self.pool)
        .await
        .with_context(|| format!("Failed to get metrics for task {}:{}", domain, task_id))?;

        match row {
            Some(row) => Ok(Some(Self::parse_task_metrics_row(&row)?)),
            None => Ok(None),
        }
    }

    /// Parse a task_metrics row into KanbanTaskMetrics
    fn parse_task_metrics_row(row: &sqlx::sqlite::SqliteRow) -> Result<KanbanTaskMetrics> {
        let first_started_at: Option<String> = row.get("first_started_at");
        let last_completed_at: Option<String> = row.get("last_completed_at");

        Ok(KanbanTaskMetrics {
            domain: row.get("domain"),
            task_id: row.get::<i64, _>("task_id") as u32,
            ticket_id: row.get("ticket_id"),
            total_spawns: row.get::<i64, _>("total_spawns") as u64,
            total_tokens: row.get::<i64, _>("total_tokens") as u64,
            total_cost_usd: row.get("total_cost_usd"),
            total_duration_ms: row.get::<i64, _>("total_duration_ms") as u64,
            first_started_at: first_started_at
                .and_then(|s| DateTime::parse_from_rfc3339(&s).ok())
                .map(|dt| dt.with_timezone(&Utc)),
            last_completed_at: last_completed_at
                .and_then(|s| DateTime::parse_from_rfc3339(&s).ok())
                .map(|dt| dt.with_timezone(&Utc)),
            last_updated: DateTime::parse_from_rfc3339(row.get::<&str, _>("last_updated"))?
                .with_timezone(&Utc),
        })
    }

    /// Update task metrics after a process completes
    pub async fn update_task_metrics(
        &self,
        domain: &str,
        task_id: u32,
        ticket_id: Option<&str>,
        tokens: u64,
        cost_usd: f64,
        duration_ms: u64,
        started_at: Option<DateTime<Utc>>,
        ended_at: Option<DateTime<Utc>>,
    ) -> Result<()> {
        let now = Utc::now().to_rfc3339();
        let started_str = started_at.map(|t| t.to_rfc3339());
        let ended_str = ended_at.map(|t| t.to_rfc3339());

        // Upsert: insert or update
        // For first_started_at: only set if NULL (first spawn)
        // For last_completed_at: always update to latest
        sqlx::query(
            r#"
            INSERT INTO task_metrics (domain, task_id, ticket_id, total_spawns, total_tokens, total_cost_usd, total_duration_ms, first_started_at, last_completed_at, last_updated)
            VALUES (?1, ?2, ?3, 1, ?4, ?5, ?6, ?8, ?9, ?7)
            ON CONFLICT(domain, task_id) DO UPDATE SET
                ticket_id = COALESCE(?3, ticket_id),
                total_spawns = total_spawns + 1,
                total_tokens = total_tokens + ?4,
                total_cost_usd = total_cost_usd + ?5,
                total_duration_ms = total_duration_ms + ?6,
                first_started_at = COALESCE(first_started_at, ?8),
                last_completed_at = ?9,
                last_updated = ?7
            "#,
        )
        .bind(domain)
        .bind(task_id as i64)
        .bind(ticket_id)
        .bind(tokens as i64)
        .bind(cost_usd)
        .bind(duration_ms as i64)
        .bind(&now)
        .bind(&started_str)
        .bind(&ended_str)
        .execute(&self.pool)
        .await
        .with_context(|| format!("Failed to update metrics for task {}:{}", domain, task_id))?;

        tracing::debug!(
            domain = domain,
            task_id = task_id,
            tokens = tokens,
            cost_usd = cost_usd,
            "Updated task metrics"
        );

        Ok(())
    }

    /// Get metrics for all tasks in a domain
    pub async fn get_all_task_metrics(&self, domain: &str) -> Result<Vec<KanbanTaskMetrics>> {
        let rows = sqlx::query(
            r#"
            SELECT * FROM task_metrics WHERE domain = ?1
            ORDER BY task_id ASC
            "#,
        )
        .bind(domain)
        .fetch_all(&self.pool)
        .await
        .with_context(|| format!("Failed to get all metrics for domain {}", domain))?;

        let mut metrics = Vec::new();
        for row in rows {
            if let Ok(m) = Self::parse_task_metrics_row(&row) {
                metrics.push(m);
            }
        }

        Ok(metrics)
    }

    // =========================================================================
    // Board Methods
    // =========================================================================

    /// List all board domains
    pub async fn list_boards(&self) -> Result<Vec<String>> {
        let rows = sqlx::query("SELECT domain FROM boards ORDER BY domain")
            .fetch_all(&self.pool)
            .await
            .context("Failed to list boards")?;

        Ok(rows.iter().map(|r| r.get("domain")).collect())
    }

    /// Get a board by domain
    pub async fn get_board(&self, domain: &str) -> Result<Option<BoardRow>> {
        let row = sqlx::query(
            "SELECT * FROM boards WHERE domain = ?1"
        )
        .bind(domain)
        .fetch_optional(&self.pool)
        .await
        .with_context(|| format!("Failed to get board: {}", domain))?;

        match row {
            Some(row) => Ok(Some(row_to_board(&row)?)),
            None => Ok(None),
        }
    }

    /// Create or update a board
    pub async fn upsert_board(&self, board: &BoardRow) -> Result<()> {
        let now = Utc::now().to_rfc3339();

        sqlx::query(
            r#"
            INSERT INTO boards (domain, mandate, status, cycle, note, created_at, updated_at)
            VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)
            ON CONFLICT(domain) DO UPDATE SET
                mandate = ?2,
                status = ?3,
                cycle = ?4,
                note = ?5,
                updated_at = ?7
            "#,
        )
        .bind(&board.domain)
        .bind(&board.mandate)
        .bind(&board.status)
        .bind(board.cycle as i64)
        .bind(&board.note)
        .bind(board.created_at.as_ref().map(|d| d.to_rfc3339()).unwrap_or_else(|| now.clone()))
        .bind(&now)
        .execute(&self.pool)
        .await
        .with_context(|| format!("Failed to upsert board: {}", board.domain))?;

        Ok(())
    }

    /// Get next task ID for a domain
    pub async fn next_task_id(&self, domain: &str) -> Result<u32> {
        let row: (i64,) = sqlx::query_as(
            "SELECT COALESCE(MAX(id), 0) + 1 FROM tasks WHERE domain = ?1"
        )
        .bind(domain)
        .fetch_one(&self.pool)
        .await
        .with_context(|| format!("Failed to get next task ID for: {}", domain))?;

        Ok(row.0 as u32)
    }

    /// Get a task by domain and ID
    pub async fn get_task(&self, domain: &str, task_id: u32) -> Result<Option<TaskRow>> {
        let row = sqlx::query(
            "SELECT * FROM tasks WHERE domain = ?1 AND id = ?2"
        )
        .bind(domain)
        .bind(task_id as i64)
        .fetch_optional(&self.pool)
        .await
        .with_context(|| format!("Failed to get task {}:{}", domain, task_id))?;

        match row {
            Some(row) => Ok(Some(row_to_task(&row)?)),
            None => Ok(None),
        }
    }

    /// List tasks for a domain
    pub async fn list_tasks(&self, domain: &str, status: Option<&str>, priority: Option<&str>) -> Result<Vec<TaskRow>> {
        let mut sql = "SELECT * FROM tasks WHERE domain = ?1".to_string();
        let mut binds: Vec<String> = vec![domain.to_string()];

        if let Some(s) = status {
            sql.push_str(&format!(" AND status = ?{}", binds.len() + 1));
            binds.push(s.to_string());
        }
        if let Some(p) = priority {
            sql.push_str(&format!(" AND priority = ?{}", binds.len() + 1));
            binds.push(p.to_string());
        }
        sql.push_str(" ORDER BY id ASC");

        // Build query dynamically
        let rows = match (status, priority) {
            (None, None) => {
                sqlx::query(&sql)
                    .bind(domain)
                    .fetch_all(&self.pool)
                    .await?
            }
            (Some(s), None) => {
                sqlx::query(&sql)
                    .bind(domain)
                    .bind(s)
                    .fetch_all(&self.pool)
                    .await?
            }
            (None, Some(p)) => {
                sqlx::query(&sql)
                    .bind(domain)
                    .bind(p)
                    .fetch_all(&self.pool)
                    .await?
            }
            (Some(s), Some(p)) => {
                sqlx::query(&sql)
                    .bind(domain)
                    .bind(s)
                    .bind(p)
                    .fetch_all(&self.pool)
                    .await?
            }
        };

        rows.iter().map(row_to_task).collect()
    }

    /// Insert a new task
    pub async fn insert_task(&self, task: &TaskRow) -> Result<()> {
        sqlx::query(
            r#"
            INSERT INTO tasks (
                domain, id, ticket_id, task, soldier_type, status, priority,
                complexity, context, notes, acceptance_criteria, files_involved,
                context_files, created_at, started_at, completed_at, completion_summary,
                actionable_for, source, source_domain, sprint_id, output_action,
                soldier_id, result_file, blocked_by, review, retry_count,
                session_id, resume_count, do_not_dispatch_before
            ) VALUES (
                ?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15,
                ?16, ?17, ?18, ?19, ?20, ?21, ?22, ?23, ?24, ?25, ?26, ?27, ?28, ?29, ?30
            )
            "#,
        )
        .bind(&task.domain)
        .bind(task.id as i64)
        .bind(&task.ticket_id)
        .bind(&task.task)
        .bind(&task.soldier_type)
        .bind(&task.status)
        .bind(&task.priority)
        .bind(&task.complexity)
        .bind(&task.context)
        .bind(&task.notes)
        .bind(&task.acceptance_criteria)
        .bind(&task.files_involved)
        .bind(&task.context_files)
        .bind(task.created_at.as_ref().map(|d| d.to_rfc3339()))
        .bind(task.started_at.as_ref().map(|d| d.to_rfc3339()))
        .bind(task.completed_at.as_ref().map(|d| d.to_rfc3339()))
        .bind(&task.completion_summary)
        .bind(&task.actionable_for)
        .bind(&task.source)
        .bind(&task.source_domain)
        .bind(&task.sprint_id)
        .bind(&task.output_action)
        .bind(&task.soldier_id)
        .bind(&task.result_file)
        .bind(&task.blocked_by)
        .bind(&task.review)
        .bind(task.retry_count as i64)
        .bind(&task.session_id)
        .bind(task.resume_count as i64)
        .bind(task.do_not_dispatch_before.as_ref().map(|d| d.to_rfc3339()))
        .execute(&self.pool)
        .await
        .with_context(|| format!("Failed to insert task {}:{}", task.domain, task.id))?;

        Ok(())
    }

    /// Update the blocked_by field for a specific task
    pub async fn update_task_blocked_by(
        &self,
        domain: &str,
        task_id: u32,
        blocked_by: &[String],
    ) -> Result<()> {
        let blocked_json = if blocked_by.is_empty() {
            None
        } else {
            Some(serde_json::to_string(blocked_by)?)
        };

        sqlx::query("UPDATE tasks SET blocked_by = ?1 WHERE domain = ?2 AND id = ?3")
            .bind(&blocked_json)
            .bind(domain)
            .bind(task_id as i64)
            .execute(&self.pool)
            .await
            .with_context(|| {
                format!(
                    "Failed to update blocked_by for task {}:{}",
                    domain, task_id
                )
            })?;

        Ok(())
    }

    /// Increment the retry_count for a specific task
    pub async fn increment_task_retry_count(&self, domain: &str, task_id: u32) -> Result<()> {
        sqlx::query(
            "UPDATE tasks SET retry_count = COALESCE(retry_count, 0) + 1 WHERE domain = ?1 AND id = ?2",
        )
        .bind(domain)
        .bind(task_id as i64)
        .execute(&self.pool)
        .await
        .with_context(|| {
            format!(
                "Failed to increment retry_count for task {}:{}",
                domain, task_id
            )
        })?;

        Ok(())
    }

    /// Update an existing task
    pub async fn update_task(&self, task: &TaskRow) -> Result<()> {
        sqlx::query(
            r#"
            UPDATE tasks SET
                ticket_id = ?3,
                task = ?4,
                soldier_type = ?5,
                status = ?6,
                priority = ?7,
                complexity = ?8,
                context = ?9,
                notes = ?10,
                acceptance_criteria = ?11,
                files_involved = ?12,
                context_files = ?13,
                started_at = ?14,
                completed_at = ?15,
                completion_summary = ?16,
                actionable_for = ?17,
                source = ?18,
                source_domain = ?19,
                sprint_id = ?20,
                output_action = ?21,
                soldier_id = ?22,
                result_file = ?23,
                blocked_by = ?24,
                review = ?25,
                retry_count = ?26,
                session_id = ?27,
                resume_count = ?28,
                do_not_dispatch_before = ?29
            WHERE domain = ?1 AND id = ?2
            "#,
        )
        .bind(&task.domain)
        .bind(task.id as i64)
        .bind(&task.ticket_id)
        .bind(&task.task)
        .bind(&task.soldier_type)
        .bind(&task.status)
        .bind(&task.priority)
        .bind(&task.complexity)
        .bind(&task.context)
        .bind(&task.notes)
        .bind(&task.acceptance_criteria)
        .bind(&task.files_involved)
        .bind(&task.context_files)
        .bind(task.started_at.as_ref().map(|d| d.to_rfc3339()))
        .bind(task.completed_at.as_ref().map(|d| d.to_rfc3339()))
        .bind(&task.completion_summary)
        .bind(&task.actionable_for)
        .bind(&task.source)
        .bind(&task.source_domain)
        .bind(&task.sprint_id)
        .bind(&task.output_action)
        .bind(&task.soldier_id)
        .bind(&task.result_file)
        .bind(&task.blocked_by)
        .bind(&task.review)
        .bind(task.retry_count as i64)
        .bind(&task.session_id)
        .bind(task.resume_count as i64)
        .bind(task.do_not_dispatch_before.as_ref().map(|d| d.to_rfc3339()))
        .execute(&self.pool)
        .await
        .with_context(|| format!("Failed to update task {}:{}", task.domain, task.id))?;

        Ok(())
    }

    // =========================================================================
    // Standing Tasks
    // =========================================================================

    /// List standing tasks for a domain
    pub async fn list_standing_tasks(&self, domain: &str) -> Result<Vec<StandingTaskRow>> {
        let rows = sqlx::query(
            "SELECT * FROM standing_tasks WHERE domain = ?1 ORDER BY id"
        )
        .bind(domain)
        .fetch_all(&self.pool)
        .await
        .with_context(|| format!("Failed to list standing tasks for: {}", domain))?;

        rows.iter().map(row_to_standing_task).collect()
    }

    /// Insert a standing task
    pub async fn insert_standing_task(&self, task: &StandingTaskRow) -> Result<()> {
        sqlx::query(
            r#"
            INSERT INTO standing_tasks (domain, id, task, task_type, frequency, last_run)
            VALUES (?1, ?2, ?3, ?4, ?5, ?6)
            ON CONFLICT(domain, id) DO UPDATE SET
                task = ?3,
                task_type = ?4,
                frequency = ?5,
                last_run = ?6
            "#,
        )
        .bind(&task.domain)
        .bind(&task.id)
        .bind(&task.task)
        .bind(&task.task_type)
        .bind(&task.frequency)
        .bind(task.last_run.as_ref().map(|d| d.to_rfc3339()))
        .execute(&self.pool)
        .await
        .with_context(|| format!("Failed to insert standing task {}:{}", task.domain, task.id))?;

        Ok(())
    }

    // =========================================================================
    // Ticket ID Allocation
    // =========================================================================

    /// Allocate a ticket ID for a task
    pub async fn allocate_ticket_id(&self, domain: &str, task_id: u32) -> Result<String> {
        // Check if already allocated
        let existing: Option<(Option<String>,)> = sqlx::query_as(
            "SELECT ticket_id FROM tasks WHERE domain = ?1 AND id = ?2"
        )
        .bind(domain)
        .bind(task_id as i64)
        .fetch_optional(&self.pool)
        .await?;

        if let Some((Some(ticket_id),)) = existing {
            return Ok(ticket_id);
        }

        // Get prefix for domain
        let prefix = match domain {
            "development" => "DEV",
            "ops" => "OPS",
            "research" => "RES",
            "security" => "SEC",
            "social" => "SOC",
            "token" => "TOK",
            "trading" => "TRD",
            _ => "TSK",
        };

        // Allocate next sequence number
        let seq: i64 = sqlx::query_scalar(
            r#"
            INSERT INTO ticket_sequences (prefix, next_seq)
            VALUES (?1, 2)
            ON CONFLICT(prefix) DO UPDATE SET next_seq = next_seq + 1
            RETURNING next_seq - 1
            "#,
        )
        .bind(prefix)
        .fetch_one(&self.pool)
        .await
        .with_context(|| format!("Failed to allocate ticket ID for {}:{}", domain, task_id))?;

        let ticket_id = format!("{}-{:03}", prefix, seq);

        // Update task with ticket ID
        sqlx::query("UPDATE tasks SET ticket_id = ?1 WHERE domain = ?2 AND id = ?3")
            .bind(&ticket_id)
            .bind(domain)
            .bind(task_id as i64)
            .execute(&self.pool)
            .await?;

        Ok(ticket_id)
    }

    /// Get ticket ID for a task (if allocated)
    pub async fn get_ticket_id(&self, domain: &str, task_id: u32) -> Result<Option<String>> {
        let row: Option<(Option<String>,)> = sqlx::query_as(
            "SELECT ticket_id FROM tasks WHERE domain = ?1 AND id = ?2"
        )
        .bind(domain)
        .bind(task_id as i64)
        .fetch_optional(&self.pool)
        .await?;

        Ok(row.and_then(|(t,)| t))
    }

    /// Find task status by ticket_id (e.g., "DEV-102")
    /// Returns (domain, task_id, status) if found
    pub async fn find_task_by_ticket_id(&self, ticket_id: &str) -> Result<Option<(String, u32, String)>> {
        let row: Option<(String, i64, String)> = sqlx::query_as(
            "SELECT domain, id, status FROM tasks WHERE ticket_id = ?1 LIMIT 1"
        )
        .bind(ticket_id)
        .fetch_optional(&self.pool)
        .await
        .with_context(|| format!("Failed to find task by ticket_id: {}", ticket_id))?;

        Ok(row.map(|(domain, id, status)| (domain, id as u32, status)))
    }

    // =========================================================================
    // Worktree State Methods
    // =========================================================================

    /// Get worktree state by domain and task_id
    pub async fn get_worktree_state(&self, domain: &str, task_id: u32) -> Result<Option<WorktreeStateRow>> {
        let row = sqlx::query(
            "SELECT * FROM worktree_state WHERE domain = ?1 AND task_id = ?2"
        )
        .bind(domain)
        .bind(task_id as i64)
        .fetch_optional(&self.pool)
        .await
        .with_context(|| format!("Failed to get worktree state for {}:{}", domain, task_id))?;

        match row {
            Some(row) => Ok(Some(row_to_worktree_state(&row)?)),
            None => Ok(None),
        }
    }

    /// Get worktree state by ticket_id
    pub async fn get_worktree_state_by_ticket(&self, ticket_id: &str) -> Result<Option<WorktreeStateRow>> {
        let row = sqlx::query(
            "SELECT * FROM worktree_state WHERE ticket_id = ?1"
        )
        .bind(ticket_id)
        .fetch_optional(&self.pool)
        .await
        .with_context(|| format!("Failed to get worktree state for ticket: {}", ticket_id))?;

        match row {
            Some(row) => Ok(Some(row_to_worktree_state(&row)?)),
            None => Ok(None),
        }
    }

    /// Get all worktree states (optionally filtered by state)
    pub async fn list_worktree_states(&self, state_filter: Option<&WorktreeState>) -> Result<Vec<WorktreeStateRow>> {
        let rows = if let Some(state) = state_filter {
            sqlx::query(
                "SELECT * FROM worktree_state WHERE state = ?1 ORDER BY created_at DESC"
            )
            .bind(state.as_str())
            .fetch_all(&self.pool)
            .await
            .context("Failed to list worktree states")?
        } else {
            sqlx::query(
                "SELECT * FROM worktree_state ORDER BY created_at DESC"
            )
            .fetch_all(&self.pool)
            .await
            .context("Failed to list worktree states")?
        };

        rows.iter().map(row_to_worktree_state).collect()
    }

    /// Insert or update worktree state
    pub async fn upsert_worktree_state(&self, state: &WorktreeStateRow) -> Result<()> {
        sqlx::query(
            r#"
            INSERT INTO worktree_state (
                domain, task_id, ticket_id, branch_name, worktree_path,
                state, pr_number, pr_url, created_at, updated_at
            ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10)
            ON CONFLICT(domain, task_id) DO UPDATE SET
                ticket_id = ?3,
                branch_name = ?4,
                worktree_path = ?5,
                state = ?6,
                pr_number = ?7,
                pr_url = ?8,
                updated_at = ?10
            "#,
        )
        .bind(&state.domain)
        .bind(state.task_id as i64)
        .bind(&state.ticket_id)
        .bind(&state.branch_name)
        .bind(&state.worktree_path)
        .bind(state.state.as_str())
        .bind(state.pr_number.map(|n| n as i64))
        .bind(&state.pr_url)
        .bind(state.created_at.to_rfc3339())
        .bind(state.updated_at.to_rfc3339())
        .execute(&self.pool)
        .await
        .with_context(|| format!("Failed to upsert worktree state for {}:{}", state.domain, state.task_id))?;

        tracing::debug!(
            domain = state.domain,
            task_id = state.task_id,
            ticket_id = state.ticket_id,
            state = state.state.as_str(),
            "Upserted worktree state"
        );

        Ok(())
    }

    /// Update worktree state to pr_created with PR info
    pub async fn set_worktree_pr(
        &self,
        domain: &str,
        task_id: u32,
        pr_number: u64,
        pr_url: &str,
    ) -> Result<()> {
        let now = Utc::now().to_rfc3339();

        sqlx::query(
            r#"
            UPDATE worktree_state
            SET state = 'pr_created', pr_number = ?1, pr_url = ?2, updated_at = ?3
            WHERE domain = ?4 AND task_id = ?5
            "#,
        )
        .bind(pr_number as i64)
        .bind(pr_url)
        .bind(&now)
        .bind(domain)
        .bind(task_id as i64)
        .execute(&self.pool)
        .await
        .with_context(|| format!("Failed to set worktree PR for {}:{}", domain, task_id))?;

        tracing::info!(
            domain = domain,
            task_id = task_id,
            pr_number = pr_number,
            "Worktree state updated to pr_created"
        );

        Ok(())
    }

    /// Update worktree state to merged
    pub async fn set_worktree_merged(&self, domain: &str, task_id: u32) -> Result<()> {
        let now = Utc::now().to_rfc3339();

        sqlx::query(
            r#"
            UPDATE worktree_state
            SET state = 'merged', updated_at = ?1
            WHERE domain = ?2 AND task_id = ?3
            "#,
        )
        .bind(&now)
        .bind(domain)
        .bind(task_id as i64)
        .execute(&self.pool)
        .await
        .with_context(|| format!("Failed to set worktree merged for {}:{}", domain, task_id))?;

        tracing::info!(
            domain = domain,
            task_id = task_id,
            "Worktree state updated to merged"
        );

        Ok(())
    }

    /// Update worktree state to cleaned_up
    pub async fn set_worktree_cleaned(&self, domain: &str, task_id: u32) -> Result<()> {
        let now = Utc::now().to_rfc3339();

        sqlx::query(
            r#"
            UPDATE worktree_state
            SET state = 'cleaned_up', updated_at = ?1
            WHERE domain = ?2 AND task_id = ?3
            "#,
        )
        .bind(&now)
        .bind(domain)
        .bind(task_id as i64)
        .execute(&self.pool)
        .await
        .with_context(|| format!("Failed to set worktree cleaned for {}:{}", domain, task_id))?;

        tracing::info!(
            domain = domain,
            task_id = task_id,
            "Worktree state updated to cleaned_up"
        );

        Ok(())
    }
}

// =========================================================================
// Row Types for Board Data
// =========================================================================

/// Database row for a board
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BoardRow {
    pub domain: String,
    pub mandate: Option<String>,
    pub status: String,
    pub cycle: u32,
    pub note: Option<String>,
    pub created_at: Option<DateTime<Utc>>,
    pub updated_at: Option<DateTime<Utc>>,
}

/// Database row for a task
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TaskRow {
    pub domain: String,
    pub id: u32,
    pub ticket_id: Option<String>,
    pub task: String,
    pub soldier_type: String,
    pub status: String,
    pub priority: String,
    pub complexity: Option<String>,
    pub context: Option<String>,
    pub notes: Option<String>,
    pub acceptance_criteria: Option<String>,  // JSON array stored as string
    pub files_involved: Option<String>,       // JSON array stored as string
    pub context_files: Option<String>,        // JSON array stored as string
    pub created_at: Option<DateTime<Utc>>,
    pub started_at: Option<DateTime<Utc>>,
    pub completed_at: Option<DateTime<Utc>>,
    pub completion_summary: Option<String>,
    pub actionable_for: Option<String>,       // JSON array stored as string
    pub source: Option<String>,
    pub source_domain: Option<String>,
    pub sprint_id: Option<String>,
    pub output_action: Option<String>,
    pub soldier_id: Option<String>,
    pub result_file: Option<String>,
    pub blocked_by: Option<String>,           // JSON array stored as string
    pub review: Option<String>,               // JSON object stored as string
    pub retry_count: u32,
    pub session_id: Option<String>,
    pub resume_count: u32,
    pub do_not_dispatch_before: Option<DateTime<Utc>>,
}

/// Database row for a standing task
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct StandingTaskRow {
    pub domain: String,
    pub id: String,
    pub task: String,
    pub task_type: String,
    pub frequency: String,
    pub last_run: Option<DateTime<Utc>>,
}

/// State of a git worktree for a task
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum WorktreeState {
    /// Worktree is active, agent is working on it
    Active,
    /// PR has been created
    PrCreated,
    /// PR has been merged
    Merged,
    /// Worktree has been cleaned up
    CleanedUp,
}

impl WorktreeState {
    pub fn as_str(&self) -> &'static str {
        match self {
            WorktreeState::Active => "active",
            WorktreeState::PrCreated => "pr_created",
            WorktreeState::Merged => "merged",
            WorktreeState::CleanedUp => "cleaned_up",
        }
    }

    pub fn from_str(s: &str) -> Self {
        match s {
            "active" => WorktreeState::Active,
            "pr_created" => WorktreeState::PrCreated,
            "merged" => WorktreeState::Merged,
            "cleaned_up" => WorktreeState::CleanedUp,
            _ => {
                tracing::warn!(state = s, "Unknown worktree state, defaulting to Active");
                WorktreeState::Active
            }
        }
    }
}

/// Database row for worktree state
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WorktreeStateRow {
    pub domain: String,
    pub task_id: u32,
    pub ticket_id: String,
    pub branch_name: String,
    pub worktree_path: String,
    pub state: WorktreeState,
    pub pr_number: Option<u64>,
    pub pr_url: Option<String>,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
}

fn row_to_board(row: &sqlx::sqlite::SqliteRow) -> Result<BoardRow> {
    Ok(BoardRow {
        domain: row.get("domain"),
        mandate: row.get("mandate"),
        status: row.get("status"),
        cycle: row.get::<i64, _>("cycle") as u32,
        note: row.get("note"),
        created_at: row
            .get::<Option<&str>, _>("created_at")
            .map(|s| DateTime::parse_from_rfc3339(s).map(|d| d.with_timezone(&Utc)))
            .transpose()?,
        updated_at: row
            .get::<Option<&str>, _>("updated_at")
            .map(|s| DateTime::parse_from_rfc3339(s).map(|d| d.with_timezone(&Utc)))
            .transpose()?,
    })
}

fn row_to_task(row: &sqlx::sqlite::SqliteRow) -> Result<TaskRow> {
    Ok(TaskRow {
        domain: row.get("domain"),
        id: row.get::<i64, _>("id") as u32,
        ticket_id: row.get("ticket_id"),
        task: row.get("task"),
        soldier_type: row.get("soldier_type"),
        status: row.get("status"),
        priority: row.get("priority"),
        complexity: row.get("complexity"),
        context: row.get("context"),
        notes: row.get("notes"),
        acceptance_criteria: row.get("acceptance_criteria"),
        files_involved: row.get("files_involved"),
        context_files: row.get("context_files"),
        created_at: row
            .get::<Option<&str>, _>("created_at")
            .map(|s| DateTime::parse_from_rfc3339(s).map(|d| d.with_timezone(&Utc)))
            .transpose()?,
        started_at: row
            .get::<Option<&str>, _>("started_at")
            .map(|s| DateTime::parse_from_rfc3339(s).map(|d| d.with_timezone(&Utc)))
            .transpose()?,
        completed_at: row
            .get::<Option<&str>, _>("completed_at")
            .map(|s| DateTime::parse_from_rfc3339(s).map(|d| d.with_timezone(&Utc)))
            .transpose()?,
        completion_summary: row.get("completion_summary"),
        actionable_for: row.get("actionable_for"),
        source: row.get("source"),
        source_domain: row.get("source_domain"),
        sprint_id: row.get("sprint_id"),
        output_action: row.get("output_action"),
        soldier_id: row.get("soldier_id"),
        result_file: row.get("result_file"),
        blocked_by: row.get("blocked_by"),
        review: row.get("review"),
        retry_count: row.get::<Option<i64>, _>("retry_count").unwrap_or(0) as u32,
        session_id: row.get("session_id"),
        resume_count: row.get::<Option<i64>, _>("resume_count").unwrap_or(0) as u32,
        do_not_dispatch_before: row
            .get::<Option<&str>, _>("do_not_dispatch_before")
            .map(|s| DateTime::parse_from_rfc3339(s).map(|d| d.with_timezone(&Utc)))
            .transpose()
            .ok()
            .flatten(),
    })
}

fn row_to_standing_task(row: &sqlx::sqlite::SqliteRow) -> Result<StandingTaskRow> {
    Ok(StandingTaskRow {
        domain: row.get("domain"),
        id: row.get("id"),
        task: row.get("task"),
        task_type: row.get("task_type"),
        frequency: row.get("frequency"),
        last_run: row
            .get::<Option<&str>, _>("last_run")
            .map(|s| DateTime::parse_from_rfc3339(s).map(|d| d.with_timezone(&Utc)))
            .transpose()?,
    })
}

fn row_to_worktree_state(row: &sqlx::sqlite::SqliteRow) -> Result<WorktreeStateRow> {
    Ok(WorktreeStateRow {
        domain: row.get("domain"),
        task_id: row.get::<i64, _>("task_id") as u32,
        ticket_id: row.get("ticket_id"),
        branch_name: row.get("branch_name"),
        worktree_path: row.get("worktree_path"),
        state: WorktreeState::from_str(row.get("state")),
        pr_number: row.get::<Option<i64>, _>("pr_number").map(|n| n as u64),
        pr_url: row.get("pr_url"),
        created_at: DateTime::parse_from_rfc3339(row.get::<&str, _>("created_at"))?
            .with_timezone(&Utc),
        updated_at: DateTime::parse_from_rfc3339(row.get::<&str, _>("updated_at"))?
            .with_timezone(&Utc),
    })
}

fn status_to_string(status: ProcessStatus) -> &'static str {
    match status {
        ProcessStatus::Queued => "queued",
        ProcessStatus::Running => "running",
        ProcessStatus::Completed => "completed",
        ProcessStatus::Failed => "failed",
        ProcessStatus::Killed => "killed",
        ProcessStatus::TimedOut => "timed_out",
    }
}

fn string_to_status(s: &str) -> ProcessStatus {
    match s {
        "queued" => ProcessStatus::Queued,
        "running" => ProcessStatus::Running,
        "completed" => ProcessStatus::Completed,
        "failed" => ProcessStatus::Failed,
        "killed" => ProcessStatus::Killed,
        "timed_out" => ProcessStatus::TimedOut,
        _ => {
            tracing::warn!(status = s, "Unknown process status, defaulting to Failed");
            ProcessStatus::Failed
        }
    }
}

fn row_to_process(row: &sqlx::sqlite::SqliteRow) -> Result<ClaudeProcess> {
    Ok(ClaudeProcess {
        id: Uuid::parse_str(row.get::<&str, _>("id"))?,
        task_type: row.get("task_type"),
        description: row.get("description"),
        model: row.get("model"),
        created_at: DateTime::parse_from_rfc3339(row.get::<&str, _>("created_at"))?
            .with_timezone(&Utc),
        started_at: row
            .get::<Option<&str>, _>("started_at")
            .map(|s| DateTime::parse_from_rfc3339(s).map(|d| d.with_timezone(&Utc)))
            .transpose()?,
        ended_at: row
            .get::<Option<&str>, _>("ended_at")
            .map(|s| DateTime::parse_from_rfc3339(s).map(|d| d.with_timezone(&Utc)))
            .transpose()?,
        pid: row.get::<Option<i64>, _>("pid").map(|p| p as u32),
        status: string_to_status(row.get("status")),
        max_turns: row.get::<i64, _>("max_turns") as u32,
        turns_used: row.get::<Option<i64>, _>("turns_used").map(|t| t as u32),
        tokens_in: row.get::<Option<i64>, _>("tokens_in").map(|t| t as u64),
        tokens_out: row.get::<Option<i64>, _>("tokens_out").map(|t| t as u64),
        cache_read_tokens: row
            .get::<Option<i64>, _>("cache_read_tokens")
            .map(|t| t as u64),
        cache_creation_tokens: row
            .get::<Option<i64>, _>("cache_creation_tokens")
            .map(|t| t as u64),
        cost_usd: row.get("cost_usd"),
        duration_ms: row.get::<Option<i64>, _>("duration_ms").map(|d| d as u64),
        prompt_file: row.get("prompt_file"),
        session_id: row.get("session_id"),
        error: row.get("error"),
        spawned_by: row.get("spawned_by"),
        exit_code: row.get::<Option<i32>, _>("exit_code"),
    })
}

fn row_to_max_turns_hit(row: &sqlx::sqlite::SqliteRow) -> Result<MaxTurnsHit> {
    Ok(MaxTurnsHit {
        id: row.get::<i64, _>("id"),
        process_id: row.get("process_id"),
        task_type: row.get("task_type"),
        description: row.get("description"),
        session_id: row.get("session_id"),
        turns_used: row.get::<i64, _>("turns_used") as u32,
        max_turns: row.get::<i64, _>("max_turns") as u32,
        cost_usd: row.get::<f64, _>("cost_usd"),
        tokens_in: row.get::<i64, _>("tokens_in") as u64,
        tokens_out: row.get::<i64, _>("tokens_out") as u64,
        hit_at: DateTime::parse_from_rfc3339(row.get::<&str, _>("hit_at"))?
            .with_timezone(&Utc),
        resumed: row.get::<bool, _>("resumed"),
        resumed_at: row
            .get::<Option<&str>, _>("resumed_at")
            .map(|s| DateTime::parse_from_rfc3339(s).map(|d| d.with_timezone(&Utc)))
            .transpose()?,
        resume_process_id: row.get("resume_process_id"),
    })
}
