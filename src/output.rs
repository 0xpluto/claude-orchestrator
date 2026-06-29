//! Output management - result files, logs, symlinks, activity tracking

use anyhow::{Context, Result};
use chrono::{DateTime, Utc};
use std::path::{Path, PathBuf};
use tokio::fs;
use tokio::process::Command;
use tracing::{info, warn};

use crate::agents::AgentClass;

/// Truncate a string to at most `max_bytes` total (including "..." suffix) at a valid
/// UTF-8 char boundary. Returns the original string if it's already within limit.
fn truncate_with_ellipsis(s: &str, max_bytes: usize) -> String {
    if s.len() <= max_bytes {
        return s.to_string();
    }
    // Reserve 3 bytes for "..." suffix
    let content_budget = max_bytes.saturating_sub(3);
    // Find the last char boundary that fits entirely within content_budget
    let mut boundary = 0;
    for (i, c) in s.char_indices() {
        let end = i + c.len_utf8();
        if end > content_budget {
            break;
        }
        boundary = end;
    }
    match s.get(..boundary) {
        Some(prefix) => format!("{}...", prefix),
        None => "...".to_string(),
    }
}

/// Manages output files and activity tracking
pub struct OutputManager {
    /// Base directory for all output
    base_dir: PathBuf,

    /// Directory for result files
    results_dir: PathBuf,

    /// Directory for log files
    logs_dir: PathBuf,

    /// Path to activity-update.sh script
    activity_script: PathBuf,

    /// Path to capo-status.sh script
    capo_status_script: PathBuf,
}

impl OutputManager {
    /// Create a new output manager
    pub async fn new(base_dir: impl AsRef<Path>) -> Result<Self> {
        let base_dir = base_dir.as_ref().to_path_buf();
        let results_dir = base_dir.join("agents/results");
        let logs_dir = base_dir.join("agents/logs");

        // Create directories
        fs::create_dir_all(&results_dir)
            .await
            .with_context(|| format!("Failed to create results dir: {}", results_dir.display()))?;

        fs::create_dir_all(&logs_dir)
            .await
            .with_context(|| format!("Failed to create logs dir: {}", logs_dir.display()))?;

        // Set restrictive permissions on logs directory
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let perms = std::fs::Permissions::from_mode(0o700);
            std::fs::set_permissions(&logs_dir, perms).ok();
        }

        Ok(Self {
            activity_script: base_dir.join("scripts/activity-update.sh"),
            capo_status_script: base_dir.join("scripts/capo-status.sh"),
            base_dir,
            results_dir,
            logs_dir,
        })
    }

    /// Generate a result file path for an agent run
    pub fn result_path(
        &self,
        class: AgentClass,
        agent_type: &str,
        timestamp: DateTime<Utc>,
        capo: Option<&str>,
    ) -> PathBuf {
        let ts = timestamp.format("%Y%m%d-%H%M%S");

        let filename = match class {
            AgentClass::Agent => format!("{}-{}.md", agent_type, ts),
            AgentClass::Capo => format!("capo-{}-{}.md", agent_type, ts),
            AgentClass::Soldier => {
                if let Some(capo) = capo {
                    format!("soldier-{}-{}-{}.md", capo, agent_type, ts)
                } else {
                    format!("soldier-{}-{}.md", agent_type, ts)
                }
            }
        };

        self.results_dir.join(filename)
    }

    /// Generate a log file path for an agent run
    pub fn log_path(
        &self,
        class: AgentClass,
        agent_type: &str,
        timestamp: DateTime<Utc>,
        capo: Option<&str>,
    ) -> PathBuf {
        let ts = timestamp.format("%Y%m%d-%H%M%S");

        let filename = match class {
            AgentClass::Agent => format!("{}-{}.log", agent_type, ts),
            AgentClass::Capo => format!("capo-{}-{}.log", agent_type, ts),
            AgentClass::Soldier => {
                if let Some(capo) = capo {
                    format!("soldier-{}-{}-{}.log", capo, agent_type, ts)
                } else {
                    format!("soldier-{}-{}.log", agent_type, ts)
                }
            }
        };

        self.logs_dir.join(filename)
    }

    /// Write result to file
    pub async fn write_result(&self, path: &Path, content: &str) -> Result<()> {
        fs::write(path, content)
            .await
            .with_context(|| format!("Failed to write result: {}", path.display()))?;

        info!(path = %path.display(), "Wrote result file");
        Ok(())
    }

    /// Write log header
    pub async fn write_log_header(
        &self,
        path: &Path,
        class: AgentClass,
        agent_type: &str,
        task: &str,
        max_turns: u32,
        tools: &[String],
        capo: Option<&str>,
    ) -> Result<()> {
        let header = match class {
            AgentClass::Agent => {
                format!(
                    "=== Agent Spawn ===\n\
                     Type: {}\n\
                     Task: {}\n\
                     Timestamp: {}\n\
                     Max turns: {}\n\
                     ===================\n\n",
                    agent_type,
                    task,
                    Utc::now().format("%Y-%m-%d %H:%M:%S UTC"),
                    max_turns
                )
            }
            AgentClass::Capo => {
                format!(
                    "=== Spawning Capo ===\n\
                     Domain: {}\n\
                     Mandate: {}\n\
                     Timestamp: {}\n\
                     Max turns: {}\n\
                     =====================\n\n",
                    agent_type,
                    task,
                    Utc::now().format("%Y-%m-%d %H:%M:%S UTC"),
                    max_turns
                )
            }
            AgentClass::Soldier => {
                format!(
                    "=== Soldier Deployed ===\n\
                     Type: {}\n\
                     Capo: {}\n\
                     Task: {}\n\
                     Timestamp: {}\n\
                     Max turns: {}\n\
                     Tools: {}\n\
                     ========================\n\n",
                    agent_type,
                    capo.unwrap_or("none"),
                    task,
                    Utc::now().format("%Y-%m-%d %H:%M:%S UTC"),
                    max_turns,
                    tools.join(", ")
                )
            }
        };

        fs::write(path, &header)
            .await
            .with_context(|| format!("Failed to write log header: {}", path.display()))?;

        Ok(())
    }

    /// Append to log file
    pub async fn append_log(&self, path: &Path, content: &str) -> Result<()> {
        use tokio::io::AsyncWriteExt;

        let mut file = fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(path)
            .await
            .with_context(|| format!("Failed to open log: {}", path.display()))?;

        file.write_all(content.as_bytes()).await?;
        Ok(())
    }

    /// Create a -latest.md symlink
    pub async fn create_latest_symlink(
        &self,
        class: AgentClass,
        agent_type: &str,
        result_path: &Path,
        capo: Option<&str>,
    ) -> Result<()> {
        let link_name = match class {
            AgentClass::Agent => format!("{}-latest.md", agent_type),
            AgentClass::Capo => format!("capo-{}-latest.md", agent_type),
            AgentClass::Soldier => {
                if let Some(capo) = capo {
                    format!("soldier-{}-{}-latest.md", capo, agent_type)
                } else {
                    format!("soldier-{}-latest.md", agent_type)
                }
            }
        };

        let link_path = self.results_dir.join(&link_name);

        // Remove existing symlink
        fs::remove_file(&link_path).await.ok();

        // Create new symlink (relative path)
        let target = result_path
            .file_name()
            .ok_or_else(|| anyhow::anyhow!("Invalid result path"))?;

        #[cfg(unix)]
        {
            tokio::fs::symlink(target, &link_path)
                .await
                .with_context(|| format!("Failed to create symlink: {}", link_path.display()))?;
        }

        #[cfg(not(unix))]
        {
            // On non-unix, just copy the file
            fs::copy(result_path, &link_path).await?;
        }

        info!(link = %link_path.display(), "Created latest symlink");
        Ok(())
    }

    /// Update activity tracking - start
    pub async fn activity_start(
        &self,
        class: AgentClass,
        agent_type: &str,
        task: &str,
        capo: Option<&str>,
    ) -> Result<()> {
        if !self.activity_script.exists() {
            warn!("Activity script not found, skipping tracking");
            return Ok(());
        }

        let agent_id = match class {
            AgentClass::Agent => agent_type.to_string(),
            AgentClass::Capo => format!("capo-{}", agent_type),
            AgentClass::Soldier => {
                if let Some(capo) = capo {
                    format!("soldier-{}-{}", capo, agent_type)
                } else {
                    format!("soldier-{}", agent_type)
                }
            }
        };

        let truncated_task = truncate_with_ellipsis(task, 50);

        let output = Command::new(&self.activity_script)
            .arg("subagent-start")
            .arg(&agent_id)
            .arg(&truncated_task)
            .current_dir(&self.base_dir)
            .output()
            .await;

        match output {
            Ok(o) if o.status.success() => {
                info!(agent_id = %agent_id, "Activity tracking: started");
            }
            Ok(o) => {
                warn!(
                    agent_id = %agent_id,
                    stderr = %String::from_utf8_lossy(&o.stderr),
                    "Activity tracking start failed"
                );
            }
            Err(e) => {
                warn!(agent_id = %agent_id, error = %e, "Activity tracking start error");
            }
        }

        Ok(())
    }

    /// Update activity tracking - done
    pub async fn activity_done(
        &self,
        class: AgentClass,
        agent_type: &str,
        status: &str,
        capo: Option<&str>,
    ) -> Result<()> {
        if !self.activity_script.exists() {
            return Ok(());
        }

        let agent_id = match class {
            AgentClass::Agent => agent_type.to_string(),
            AgentClass::Capo => format!("capo-{}", agent_type),
            AgentClass::Soldier => {
                if let Some(capo) = capo {
                    format!("soldier-{}-{}", capo, agent_type)
                } else {
                    format!("soldier-{}", agent_type)
                }
            }
        };

        let output = Command::new(&self.activity_script)
            .arg("subagent-done")
            .arg(&agent_id)
            .arg(status)
            .current_dir(&self.base_dir)
            .output()
            .await;

        match output {
            Ok(o) if o.status.success() => {
                info!(agent_id = %agent_id, status = %status, "Activity tracking: done");
            }
            Ok(o) => {
                warn!(
                    agent_id = %agent_id,
                    stderr = %String::from_utf8_lossy(&o.stderr),
                    "Activity tracking done failed"
                );
            }
            Err(e) => {
                warn!(agent_id = %agent_id, error = %e, "Activity tracking done error");
            }
        }

        Ok(())
    }

    /// Update capo status
    pub async fn capo_status(&self, domain: &str, status: &str, mandate: Option<&str>) -> Result<()> {
        if !self.capo_status_script.exists() {
            warn!("Capo status script not found, skipping");
            return Ok(());
        }

        let mut cmd = Command::new(&self.capo_status_script);
        cmd.arg(domain).arg(status).current_dir(&self.base_dir);

        if let Some(m) = mandate {
            cmd.arg(m);
        }

        let output = cmd.output().await;

        match output {
            Ok(o) if o.status.success() => {
                info!(domain = %domain, status = %status, "Capo status updated");
            }
            Ok(o) => {
                warn!(
                    domain = %domain,
                    stderr = %String::from_utf8_lossy(&o.stderr),
                    "Capo status update failed"
                );
            }
            Err(e) => {
                warn!(domain = %domain, error = %e, "Capo status update error");
            }
        }

        Ok(())
    }

    /// Get base directory
    pub fn base_dir(&self) -> &Path {
        &self.base_dir
    }

    /// Get results directory
    pub fn results_dir(&self) -> &Path {
        &self.results_dir
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn truncate_ascii_within_limit() {
        let result = truncate_with_ellipsis("short", 50);
        assert_eq!(result, "short");
    }

    #[test]
    fn truncate_ascii_exact_limit() {
        let s = "a".repeat(50);
        let result = truncate_with_ellipsis(&s, 50);
        assert_eq!(result, s);
    }

    #[test]
    fn truncate_ascii_over_limit() {
        let s = "a".repeat(60);
        let result = truncate_with_ellipsis(&s, 50);
        assert!(result.len() <= 50);
        assert!(result.ends_with("..."));
    }

    #[test]
    fn truncate_multibyte_arrow_no_panic() {
        // Arrow → is 3 bytes in UTF-8
        let s = "Deploy task → execute migration → verify results → done";
        let result = truncate_with_ellipsis(s, 50);
        assert!(result.len() <= 50);
        assert!(result.ends_with("..."));
        // Verify it's valid UTF-8 (would panic if not)
        let _ = result.chars().count();
    }

    #[test]
    fn truncate_emoji_no_panic() {
        // Emoji like 🚀 are 4 bytes in UTF-8
        let s = "🚀 Launch token 🎯 Target price 💰 Execute trade 🔥 Done";
        let result = truncate_with_ellipsis(s, 50);
        assert!(result.len() <= 50);
        assert!(result.ends_with("..."));
        let _ = result.chars().count();
    }

    #[test]
    fn truncate_mixed_multibyte_no_panic() {
        // Mix of 1, 2, 3, and 4 byte chars
        let s = "café → naïve → résumé → 🎉 celebrate → über → señor";
        let result = truncate_with_ellipsis(s, 50);
        assert!(result.len() <= 50);
        assert!(result.ends_with("..."));
        let _ = result.chars().count();
    }

    #[test]
    fn truncate_all_multibyte_no_panic() {
        // String made entirely of 4-byte emoji
        let s = "🚀🎯💰🔥🌟🎉💎🏆🔑🌈🎪🎭🎨🎵";
        let result = truncate_with_ellipsis(s, 20);
        assert!(result.len() <= 20);
        assert!(result.ends_with("..."));
        let _ = result.chars().count();
    }

    #[test]
    fn truncate_boundary_at_multibyte_char() {
        // "café" = c(1) a(1) f(1) é(2) = 5 bytes
        // Truncating at 4 should not split the é
        let s = "café is great and wonderful and amazing and spectacular";
        let result = truncate_with_ellipsis(s, 7);
        // Should get "caf..." (3 chars + "...") not split the é
        assert!(result.ends_with("..."));
        // Verify it doesn't panic and is valid UTF-8
        let _ = result.chars().count();
    }

    #[test]
    fn truncate_empty_string() {
        let result = truncate_with_ellipsis("", 50);
        assert_eq!(result, "");
    }

    #[test]
    fn truncate_very_small_limit() {
        let result = truncate_with_ellipsis("hello world", 3);
        // With max_bytes=3, target=0, so boundary=0, result="..."
        assert_eq!(result, "...");
    }

    #[test]
    fn truncate_chinese_characters_no_panic() {
        // Chinese chars are 3 bytes each in UTF-8
        let s = "部署任务并执行迁移然后验证所有结果确认完成最终步骤";
        let result = truncate_with_ellipsis(s, 30);
        assert!(result.len() <= 30);
        assert!(result.ends_with("..."));
        let _ = result.chars().count();
    }
}
