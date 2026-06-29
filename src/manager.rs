//! Process manager - spawns and tracks Claude processes

use crate::metrics::ClaudeOutput;
use crate::process::{ClaudeProcess, ProcessStatus, ProcessUsage, SpawnRequest, SpawnResponse};
use crate::store::MetricsStore;
use crate::{claude_binary_path, ORCHESTRATOR_SECRET_ENV};
use anyhow::{Context, Result};
use chrono::Utc;
use dashmap::DashMap;
use std::process::Stdio;
use std::sync::Arc;
use std::time::Duration;
use tokio::io::AsyncWriteExt;
use tokio::process::Command;
use tokio::sync::RwLock;
use uuid::Uuid;

/// Secret token for authentication between orchestrator and claude wrapper
/// Generate once at startup
fn generate_secret() -> String {
    Uuid::new_v4().to_string()
}

/// The process manager handles all Claude spawning
pub struct ProcessManager {
    /// Active processes (in-memory for quick access)
    active: DashMap<Uuid, Arc<RwLock<ClaudeProcess>>>,

    /// Persistent storage
    store: MetricsStore,

    /// Secret token for the wrapper to verify
    secret: String,

    /// Working directory for spawned processes
    working_dir: String,

    /// Maximum concurrent processes (0 = unlimited)
    max_concurrent: usize,
}

impl ProcessManager {
    /// Create a new process manager
    pub async fn new(store: MetricsStore, working_dir: impl Into<String>) -> Result<Self> {
        let manager = Self {
            active: DashMap::new(),
            store,
            secret: generate_secret(),
            working_dir: working_dir.into(),
            max_concurrent: 0, // unlimited by default
        };

        // Recover any processes that were running when we shut down
        manager.recover_active_processes().await?;

        Ok(manager)
    }

    /// Get the secret token (for the wrapper script)
    pub fn secret(&self) -> &str {
        &self.secret
    }

    /// Set maximum concurrent processes
    pub fn set_max_concurrent(&mut self, max: usize) {
        self.max_concurrent = max;
    }

    /// Recover active processes from the database
    async fn recover_active_processes(&self) -> Result<()> {
        let processes = self.store.get_active_processes().await?;

        for mut process in processes {
            // Mark as failed since we lost track of them
            if process.status == ProcessStatus::Running || process.status == ProcessStatus::Queued {
                tracing::warn!(
                    id = %process.id,
                    task_type = %process.task_type,
                    "Marking orphaned process as failed"
                );
                process.status = ProcessStatus::Failed;
                process.error = Some("Process lost during orchestrator restart".into());
                process.ended_at = Some(Utc::now());
                self.store.update_process(&process).await?;
            }
        }

        Ok(())
    }

    /// Spawn a new Claude process
    pub async fn spawn(&self, request: SpawnRequest) -> Result<SpawnResponse> {
        // Check concurrent limit
        if self.max_concurrent > 0 && self.active.len() >= self.max_concurrent {
            return Ok(SpawnResponse {
                process_id: Uuid::nil(),
                status: ProcessStatus::Failed,
                result: None,
                error: Some(format!(
                    "Max concurrent processes ({}) reached",
                    self.max_concurrent
                )),
                usage: None,
                exit_code: None,
                session_id: None,
            });
        }

        // Create process record
        let mut process = ClaudeProcess::new(
            &request.task_type,
            request.max_turns.unwrap_or(10),
        );
        process.description = request.description.clone();
        process.model = request.model.clone();
        process.spawned_by = request.spawned_by.clone();

        // Store in database
        self.store.insert_process(&process).await?;

        let process_id = process.id;
        let process = Arc::new(RwLock::new(process));
        self.active.insert(process_id, Arc::clone(&process));

        // Spawn the actual Claude process
        let result = self
            .run_claude(Arc::clone(&process), request)
            .await;

        // Remove from active
        self.active.remove(&process_id);

        // Build response
        let process = process.read().await;
        Ok(SpawnResponse {
            process_id,
            status: process.status,
            result: result.ok(),
            error: process.error.clone(),
            usage: if process.status == ProcessStatus::Completed {
                Some(ProcessUsage {
                    tokens_in: process.tokens_in.unwrap_or(0),
                    tokens_out: process.tokens_out.unwrap_or(0),
                    cache_read_tokens: process.cache_read_tokens.unwrap_or(0),
                    cache_creation_tokens: process.cache_creation_tokens.unwrap_or(0),
                    cost_usd: process.cost_usd.unwrap_or(0.0),
                    duration_ms: process.duration_ms.unwrap_or(0),
                    turns_used: process.turns_used.unwrap_or(0),
                    started_at: process.started_at,
                    ended_at: process.ended_at,
                })
            } else {
                None
            },
            exit_code: process.exit_code,
            session_id: process.session_id.clone(),
        })
    }

    /// Actually run the Claude process
    async fn run_claude(
        &self,
        process: Arc<RwLock<ClaudeProcess>>,
        request: SpawnRequest,
    ) -> Result<String> {
        let working_dir = if let Some(ref dir) = request.working_dir {
            // Validate working_dir against project root (defense-in-depth, also checked at API layer)
            match crate::sanitize::validate_working_dir(dir) {
                Ok(canonical) => canonical.display().to_string(),
                Err(reason) => {
                    tracing::error!(
                        dir = %dir,
                        reason = %reason,
                        "SECURITY: working_dir failed validation in manager (should have been caught at API layer)"
                    );
                    return Err(anyhow::anyhow!("Invalid working_dir: {}", reason));
                }
            }
        } else {
            self.working_dir.clone()
        };

        let timeout_secs = request.timeout_secs.unwrap_or(600);
        let max_turns = request.max_turns.unwrap_or(10);
        let claude_path = claude_binary_path();

        // Build command
        let mut cmd = Command::new(&claude_path);
        cmd.current_dir(&working_dir)
            .env(ORCHESTRATOR_SECRET_ENV, &self.secret)
            .arg("--print")
            .arg("--output-format")
            .arg("json")
            .arg("--max-turns")
            .arg(max_turns.to_string())
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());

        // Add model if specified
        if let Some(ref model) = request.model {
            cmd.arg("--model").arg(model);
        }

        // Add extra args (validated against whitelist)
        if let Some(ref args) = request.extra_args {
            if let Err(reason) = crate::sanitize::validate_extra_args(args) {
                tracing::error!(
                    reason = %reason,
                    args = ?args,
                    "SECURITY: extra_args failed whitelist validation in manager (should have been caught at API layer)"
                );
                return Err(anyhow::anyhow!("Invalid extra_args: {}", reason));
            }
            cmd.args(args);
        }

        // Update status to running
        {
            let mut p = process.write().await;
            p.status = ProcessStatus::Running;
            p.started_at = Some(Utc::now());
            self.store.update_process(&p).await?;
        }

        // Spawn the process
        let mut child = cmd.spawn().with_context(|| {
            format!("Failed to spawn claude process: {}", claude_path)
        })?;

        // Record PID
        if let Some(pid) = child.id() {
            let mut p = process.write().await;
            p.pid = Some(pid);
            self.store.update_process(&p).await?;
        }

        // Write prompt to stdin
        if let Some(mut stdin) = child.stdin.take() {
            stdin
                .write_all(request.prompt.as_bytes())
                .await
                .context("Failed to write prompt to stdin")?;
            drop(stdin); // Close stdin to signal EOF
        }

        // Read stdout/stderr CONCURRENTLY with child.wait() to prevent pipe buffer deadlock.
        // Linux pipe buffers are 64KB — if we wait() first and the child writes >64KB,
        // the child blocks on write and can never exit, causing a deadlock until timeout.
        let child_stdout = child.stdout.take();
        let child_stderr = child.stderr.take();

        let stdout_task = tokio::spawn(async move {
            match child_stdout {
                Some(mut stdout) => {
                    let mut buf = Vec::new();
                    tokio::io::AsyncReadExt::read_to_end(&mut stdout, &mut buf).await.unwrap_or(0);
                    buf
                }
                None => Vec::new(),
            }
        });

        let stderr_task = tokio::spawn(async move {
            match child_stderr {
                Some(mut stderr) => {
                    let mut buf = Vec::new();
                    tokio::io::AsyncReadExt::read_to_end(&mut stderr, &mut buf).await.unwrap_or(0);
                    buf
                }
                None => Vec::new(),
            }
        });

        // Wait for process exit with timeout (stdout/stderr are being drained concurrently)
        let wait_result = tokio::time::timeout(
            Duration::from_secs(timeout_secs),
            child.wait(),
        )
        .await;

        let output = match wait_result {
            Ok(Ok(exit_status)) => {
                // Process completed within timeout — collect stdout/stderr
                let stdout_bytes = stdout_task.await.unwrap_or_default();
                let stderr_bytes = stderr_task.await.unwrap_or_default();

                std::process::Output {
                    status: exit_status,
                    stdout: stdout_bytes,
                    stderr: stderr_bytes,
                }
            }
            Ok(Err(e)) => {
                return Err(anyhow::anyhow!("Failed to wait for process: {}", e));
            }
            Err(_) => {
                // Timeout: kill the child process and reap it
                let process_id_str = process
                    .try_read()
                    .map(|p| p.id.to_string())
                    .unwrap_or_default();
                tracing::warn!(
                    process_id = %process_id_str,
                    timeout_secs = timeout_secs,
                    "Process timed out, killing child"
                );

                // Kill the child process
                if let Err(e) = child.kill().await {
                    tracing::error!(
                        process_id = %process_id_str,
                        error = %e,
                        "Failed to kill timed-out child process"
                    );
                }

                // Reap the child to avoid zombie and capture exit code
                let killed_exit_code = match child.wait().await {
                    Ok(exit_status) => {
                        tracing::debug!(
                            process_id = %process_id_str,
                            exit_status = ?exit_status,
                            "Reaped timed-out child process"
                        );
                        exit_status.code()
                    }
                    Err(e) => {
                        tracing::error!(
                            process_id = %process_id_str,
                            error = %e,
                            "Failed to reap timed-out child process"
                        );
                        None
                    }
                };

                // Update process record with TimedOut status
                let mut p = process.write().await;
                p.status = ProcessStatus::TimedOut;
                p.exit_code = killed_exit_code;
                p.ended_at = Some(Utc::now());
                p.error = Some(format!(
                    "Process timed out after {} seconds and was killed",
                    timeout_secs
                ));
                if let Err(e) = self.store.update_process(&p).await {
                    tracing::error!(error = %e, "Failed to update timed-out process in DB");
                }

                return Err(anyhow::anyhow!(
                    "Process timed out after {} seconds",
                    timeout_secs
                ));
            }
        };

        let stdout = String::from_utf8_lossy(&output.stdout);
        let stderr = String::from_utf8_lossy(&output.stderr);

        // Parse the JSON output
        let mut p = process.write().await;
        p.ended_at = Some(Utc::now());

        // Store exit code on the process record
        p.exit_code = output.status.code();

        if !output.status.success() {
            p.status = ProcessStatus::Failed;
            // Capture both stderr and stdout (truncated) for diagnostics
            let stdout_preview = if stdout.len() > 500 {
                format!("{}...({}B total)", &stdout[..500], stdout.len())
            } else {
                stdout.to_string()
            };
            let diagnostic = if stderr.is_empty() && !stdout.is_empty() {
                format!("stderr empty, stdout: {}", stdout_preview)
            } else if stderr.is_empty() {
                "stderr empty, stdout empty".to_string()
            } else {
                stderr.to_string()
            };
            tracing::warn!(
                exit_code = ?output.status.code(),
                stderr_len = stderr.len(),
                stdout_len = stdout.len(),
                "Claude process failed with non-zero exit"
            );
            p.error = Some(format!(
                "Process exited with code {:?}: {}",
                output.status.code(),
                diagnostic
            ));
            self.store.update_process(&p).await?;
            return Err(anyhow::anyhow!("Process failed: {}", diagnostic));
        }

        // Parse Claude's JSON output
        match ClaudeOutput::parse(&stdout) {
            Ok(claude_output) => {
                // Check if we hit max turns
                let hit_max_turns = claude_output.subtype.as_deref() == Some("error_max_turns");

                p.status = if claude_output.is_success() {
                    ProcessStatus::Completed
                } else if hit_max_turns {
                    ProcessStatus::Failed // Mark as failed but we have session_id for resume
                } else {
                    ProcessStatus::Failed
                };
                p.tokens_in = Some(claude_output.usage.input_tokens);
                p.tokens_out = Some(claude_output.usage.output_tokens);
                p.cache_read_tokens = Some(claude_output.usage.cache_read_input_tokens);
                p.cache_creation_tokens = Some(claude_output.usage.cache_creation_input_tokens);
                p.cost_usd = Some(claude_output.total_cost_usd);
                p.duration_ms = Some(claude_output.duration_ms);
                p.turns_used = Some(claude_output.num_turns);
                // Normalize empty session_id to None — empty strings cause resume failures
                p.session_id = if claude_output.session_id.is_empty() {
                    None
                } else {
                    Some(claude_output.session_id.clone())
                };

                // Extract model from modelUsage if available
                if p.model.is_none() {
                    if let Some(model) = claude_output.model_usage.keys().next() {
                        p.model = Some(model.clone());
                    }
                }

                // Log max_turns hits for diagnostics
                if hit_max_turns {
                    p.error = Some(format!("Hit max turns limit ({} turns used)", claude_output.num_turns));
                    tracing::warn!(
                        process_id = %p.id,
                        task_type = %p.task_type,
                        session_id = %claude_output.session_id,
                        turns_used = claude_output.num_turns,
                        cost_usd = claude_output.total_cost_usd,
                        "SOLDIER_MAX_TURNS: Process hit turn limit - session can be resumed"
                    );

                    // Write to max_turns tracking file for diagnostics
                    if let Err(e) = self.log_max_turns_hit(&p, &claude_output).await {
                        tracing::error!(error = %e, "Failed to log max_turns hit");
                    }
                }

                self.store.update_process(&p).await?;

                if hit_max_turns {
                    tracing::info!(
                        process_id = %p.id,
                        task_type = %p.task_type,
                        session_id = %claude_output.session_id,
                        "Process hit max turns - use session_id to resume"
                    );
                } else {
                    tracing::info!(
                        process_id = %p.id,
                        task_type = %p.task_type,
                        cost_usd = claude_output.total_cost_usd,
                        tokens_in = claude_output.usage.input_tokens,
                        tokens_out = claude_output.usage.output_tokens,
                        duration_ms = claude_output.duration_ms,
                        "Process completed"
                    );
                }

                Ok(claude_output.result)
            }
            Err(e) => {
                p.status = ProcessStatus::Failed;
                p.error = Some(format!("Failed to parse output: {}", e));
                self.store.update_process(&p).await?;
                Err(e.into())
            }
        }
    }

    /// Log max_turns hit for diagnostics (to database)
    async fn log_max_turns_hit(
        &self,
        process: &ClaudeProcess,
        claude_output: &ClaudeOutput,
    ) -> Result<()> {
        self.store
            .insert_max_turns_hit(
                &process.id.to_string(),
                &process.task_type,
                process.description.as_deref(),
                &claude_output.session_id,
                claude_output.num_turns,
                process.max_turns,
                claude_output.total_cost_usd,
                claude_output.usage.input_tokens,
                claude_output.usage.output_tokens,
            )
            .await?;

        Ok(())
    }

    /// Kill a running process
    pub async fn kill(&self, id: Uuid) -> Result<bool> {
        if let Some(entry) = self.active.get(&id) {
            let mut process = entry.write().await;
            if let Some(pid) = process.pid {
                // Send SIGTERM
                unsafe {
                    libc::kill(pid as i32, libc::SIGTERM);
                }
                process.status = ProcessStatus::Killed;
                process.ended_at = Some(Utc::now());
                self.store.update_process(&process).await?;
                return Ok(true);
            }
        }
        Ok(false)
    }

    /// Resume a session that hit max turns
    pub async fn resume_session(
        &self,
        session_id: &str,
        additional_prompt: Option<&str>,
        max_turns: Option<u32>,
    ) -> Result<SpawnResponse> {
        let claude_path = claude_binary_path();
        let max_turns = max_turns.unwrap_or(10);

        let mut cmd = Command::new(&claude_path);
        cmd.current_dir(&self.working_dir)
            .env(ORCHESTRATOR_SECRET_ENV, &self.secret)
            .arg("--resume")
            .arg(session_id)
            .arg("--print")
            .arg("--output-format")
            .arg("json")
            .arg("--max-turns")
            .arg(max_turns.to_string())
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());

        // Create a tracking process
        let mut process = ClaudeProcess::new(format!("resume-{}", session_id.get(..8).unwrap_or(session_id)), max_turns);
        process.session_id = Some(session_id.to_string());
        process.status = ProcessStatus::Running;
        process.started_at = Some(Utc::now());

        let process_id = process.id;
        self.store.insert_process(&process).await?;

        let mut child = cmd.spawn().with_context(|| {
            format!("Failed to spawn claude resume for session: {}", session_id)
        })?;

        // Write additional prompt if provided
        if let Some(prompt) = additional_prompt {
            if let Some(mut stdin) = child.stdin.take() {
                stdin.write_all(prompt.as_bytes()).await.ok();
                drop(stdin);
            }
        } else if let Some(stdin) = child.stdin.take() {
            // Just close stdin if no additional prompt
            drop(stdin);
        }

        // Wait for completion
        let output = tokio::time::timeout(Duration::from_secs(300), child.wait_with_output())
            .await
            .map_err(|_| anyhow::anyhow!("Resume timed out"))??;

        let stdout = String::from_utf8_lossy(&output.stdout);

        match ClaudeOutput::parse(&stdout) {
            Ok(claude_output) => {
                process.status = if claude_output.is_success() {
                    ProcessStatus::Completed
                } else {
                    ProcessStatus::Failed
                };
                process.ended_at = Some(Utc::now());
                process.exit_code = output.status.code();
                process.tokens_in = Some(claude_output.usage.input_tokens);
                process.tokens_out = Some(claude_output.usage.output_tokens);
                process.cost_usd = Some(claude_output.total_cost_usd);
                process.turns_used = Some(claude_output.num_turns);

                self.store.update_process(&process).await?;

                tracing::info!(
                    session_id = session_id,
                    process_id = %process_id,
                    status = ?process.status,
                    "Session resumed"
                );

                Ok(SpawnResponse {
                    process_id,
                    status: process.status,
                    result: Some(claude_output.result),
                    error: None,
                    usage: Some(ProcessUsage {
                        tokens_in: claude_output.usage.input_tokens,
                        tokens_out: claude_output.usage.output_tokens,
                        cache_read_tokens: claude_output.usage.cache_read_input_tokens,
                        cache_creation_tokens: claude_output.usage.cache_creation_input_tokens,
                        cost_usd: claude_output.total_cost_usd,
                        duration_ms: claude_output.duration_ms,
                        turns_used: claude_output.num_turns,
                        started_at: process.started_at,
                        ended_at: process.ended_at,
                    }),
                    exit_code: output.status.code(),
                    session_id: process.session_id.clone(),
                })
            }
            Err(e) => {
                process.status = ProcessStatus::Failed;
                process.error = Some(format!("Failed to parse resume output: {}", e));
                process.exit_code = output.status.code();
                process.ended_at = Some(Utc::now());
                self.store.update_process(&process).await?;

                Ok(SpawnResponse {
                    process_id,
                    status: ProcessStatus::Failed,
                    result: None,
                    error: Some(e.to_string()),
                    usage: None,
                    exit_code: output.status.code(),
                    session_id: None,
                })
            }
        }
    }

    /// Get a process by ID
    pub async fn get(&self, id: Uuid) -> Result<Option<ClaudeProcess>> {
        // Check active first
        if let Some(entry) = self.active.get(&id) {
            return Ok(Some(entry.read().await.clone()));
        }
        // Fall back to database
        self.store.get_process(id).await
    }

    /// List all active processes
    pub async fn list_active(&self) -> Vec<ClaudeProcess> {
        let mut processes = Vec::new();
        for entry in self.active.iter() {
            processes.push(entry.read().await.clone());
        }
        processes
    }

    /// Get recent processes from the database
    pub async fn list_recent(&self, limit: u32) -> Result<Vec<ClaudeProcess>> {
        self.store.get_recent_processes(limit).await
    }

    /// Get the store for metrics queries
    pub fn store(&self) -> &MetricsStore {
        &self.store
    }

    /// Reap stale/zombie processes from the active map.
    ///
    /// Called at the start of each heartbeat cycle. Checks each active process:
    /// - If PID is dead (process no longer exists), mark as TimedOut and remove
    /// - If process age exceeds 2 hours, kill it, mark as TimedOut, and remove
    pub async fn reap_stale_processes(&self) {
        let max_age = Duration::from_secs(7200); // 2 hours
        let mut to_remove: Vec<Uuid> = Vec::new();

        for entry in self.active.iter() {
            let process = entry.read().await;
            let process_id = process.id;

            let should_reap = if let Some(pid) = process.pid {
                // Check if PID is still alive
                let pid_alive = unsafe { libc::kill(pid as i32, 0) } == 0;

                if !pid_alive {
                    tracing::warn!(
                        process_id = %process_id,
                        pid = pid,
                        task_type = %process.task_type,
                        "Reaping dead process (PID no longer exists)"
                    );
                    true
                } else if let Some(started_at) = process.started_at {
                    let age = Utc::now().signed_duration_since(started_at);
                    if age.to_std().unwrap_or(Duration::ZERO) > max_age {
                        tracing::warn!(
                            process_id = %process_id,
                            pid = pid,
                            task_type = %process.task_type,
                            age_secs = age.num_seconds(),
                            "Reaping stale process (exceeded 2h max age), sending SIGKILL"
                        );
                        unsafe {
                            libc::kill(pid as i32, libc::SIGKILL);
                        }
                        true
                    } else {
                        false
                    }
                } else {
                    false
                }
            } else {
                // No PID recorded — if it's been running for a while, clean it up
                if let Some(started_at) = process.started_at {
                    let age = Utc::now().signed_duration_since(started_at);
                    if age.to_std().unwrap_or(Duration::ZERO) > max_age {
                        tracing::warn!(
                            process_id = %process_id,
                            task_type = %process.task_type,
                            "Reaping stale process with no PID"
                        );
                        true
                    } else {
                        false
                    }
                } else {
                    false
                }
            };

            if should_reap {
                to_remove.push(process_id);

                // Update in DB
                let mut p = process.clone();
                p.status = ProcessStatus::TimedOut;
                p.ended_at = Some(Utc::now());
                p.error = Some("Reaped by stale process cleanup".into());
                if let Err(e) = self.store.update_process(&p).await {
                    tracing::error!(
                        process_id = %process_id,
                        error = %e,
                        "Failed to update reaped process in DB"
                    );
                }
            }
        }

        // Remove reaped processes from active map
        for id in &to_remove {
            self.active.remove(id);
        }

        if !to_remove.is_empty() {
            tracing::info!(
                reaped_count = to_remove.len(),
                "Stale process reaping complete"
            );
        }
    }
}
