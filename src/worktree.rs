//! Git worktree management for parallel coder agents
//!
//! This module provides isolated git worktrees for coder soldiers,
//! enabling parallel development on different tasks without file conflicts.

use anyhow::{bail, Context, Result};
use std::path::{Path, PathBuf};
use std::process::Command;
use tracing::{debug, error, info, warn};

/// Information about a worktree
#[derive(Debug, Clone)]
pub struct WorktreeInfo {
    /// The ticket ID (e.g., "DEV-051")
    pub ticket_id: String,
    /// The branch name (e.g., "agent/DEV-051")
    pub branch_name: String,
    /// Path to the worktree directory
    pub worktree_path: PathBuf,
}

/// Information about a stale worktree candidate for pruning
#[derive(Debug, Clone)]
pub struct StaleWorktreeInfo {
    /// The worktree info
    pub info: WorktreeInfo,
    /// Age of the worktree (time since last modification)
    pub age: std::time::Duration,
}

/// Manages git worktrees for parallel agent development
pub struct WorktreeManager {
    /// Root of the main repository
    repo_root: PathBuf,
    /// Directory containing all worktrees (.worktrees/)
    worktrees_dir: PathBuf,
    /// Base branch to create worktrees from
    base_branch: String,
    /// Whether a remote origin exists
    has_remote: bool,
}

impl WorktreeManager {
    /// Create a new WorktreeManager
    pub fn new(repo_root: impl Into<PathBuf>) -> Result<Self> {
        let repo_root = repo_root.into();

        // Verify this is a git repository
        let git_dir = repo_root.join(".git");
        if !git_dir.exists() {
            bail!("Not a git repository: {}", repo_root.display());
        }

        let worktrees_dir = repo_root.join(".worktrees");

        // Check if remote origin exists
        let has_remote = Self::check_has_remote(&repo_root);

        // Determine base branch (main or master)
        let base_branch = Self::detect_base_branch(&repo_root, has_remote)?;

        info!(
            repo_root = %repo_root.display(),
            worktrees_dir = %worktrees_dir.display(),
            base_branch = base_branch,
            has_remote = has_remote,
            "WorktreeManager initialized"
        );

        Ok(Self {
            repo_root,
            worktrees_dir,
            base_branch,
            has_remote,
        })
    }

    /// Check if remote origin exists
    fn check_has_remote(repo_root: &Path) -> bool {
        let output = Command::new("git")
            .args(["remote", "get-url", "origin"])
            .current_dir(repo_root)
            .output();

        match output {
            Ok(o) => o.status.success(),
            Err(_) => false,
        }
    }

    /// Detect the main branch name (main or master)
    fn detect_base_branch(repo_root: &Path, has_remote: bool) -> Result<String> {
        if has_remote {
            // Try "origin/main" first
            let output = Command::new("git")
                .args(["rev-parse", "--verify", "origin/main"])
                .current_dir(repo_root)
                .output()
                .context("Failed to run git rev-parse")?;

            if output.status.success() {
                return Ok("main".to_string());
            }

            // Try "origin/master"
            let output = Command::new("git")
                .args(["rev-parse", "--verify", "origin/master"])
                .current_dir(repo_root)
                .output()
                .context("Failed to run git rev-parse")?;

            if output.status.success() {
                return Ok("master".to_string());
            }
        }

        // Try local "main"
        let output = Command::new("git")
            .args(["rev-parse", "--verify", "main"])
            .current_dir(repo_root)
            .output()
            .context("Failed to run git rev-parse")?;

        if output.status.success() {
            return Ok("main".to_string());
        }

        // Try local "master"
        let output = Command::new("git")
            .args(["rev-parse", "--verify", "master"])
            .current_dir(repo_root)
            .output()
            .context("Failed to run git rev-parse")?;

        if output.status.success() {
            return Ok("master".to_string());
        }

        // Default to main
        warn!("Could not detect base branch, defaulting to 'main'");
        Ok("main".to_string())
    }

    /// Get the repo root path
    pub fn repo_root(&self) -> &Path {
        &self.repo_root
    }

    /// Get the worktrees directory path
    pub fn worktrees_dir(&self) -> &Path {
        &self.worktrees_dir
    }

    /// Get the base branch name
    pub fn base_branch(&self) -> &str {
        &self.base_branch
    }

    /// Create worktree if not exists, reuse if exists
    pub fn ensure_worktree(&self, ticket_id: &str) -> Result<WorktreeInfo> {
        let branch_name = format!("agent/{}", ticket_id);
        let worktree_path = self.worktrees_dir.join(ticket_id);

        // Check if worktree already exists
        if worktree_path.exists() {
            info!(
                ticket_id = ticket_id,
                worktree_path = %worktree_path.display(),
                "Reusing existing worktree"
            );
            return Ok(WorktreeInfo {
                ticket_id: ticket_id.to_string(),
                branch_name,
                worktree_path,
            });
        }

        // Create worktrees directory if needed
        std::fs::create_dir_all(&self.worktrees_dir)
            .with_context(|| format!("Failed to create worktrees dir: {}", self.worktrees_dir.display()))?;

        // Check if branch already exists (locally or remotely)
        let branch_exists = self.branch_exists(&branch_name)?;

        if branch_exists {
            // Branch exists but no worktree - create worktree from existing branch
            info!(
                ticket_id = ticket_id,
                branch = branch_name,
                "Creating worktree from existing branch"
            );

            let output = Command::new("git")
                .args(["worktree", "add", &worktree_path.display().to_string(), &branch_name])
                .current_dir(&self.repo_root)
                .output()
                .context("Failed to run git worktree add")?;

            if !output.status.success() {
                let stderr = String::from_utf8_lossy(&output.stderr);
                error!(
                    ticket_id = ticket_id,
                    stderr = %stderr,
                    "Failed to create worktree from existing branch"
                );
                bail!("git worktree add failed: {}", stderr);
            }
        } else {
            // Create new branch and worktree
            info!(
                ticket_id = ticket_id,
                branch = branch_name,
                base = self.base_branch,
                has_remote = self.has_remote,
                "Creating new worktree and branch"
            );

            // Determine the base ref to use
            let base_ref = if self.has_remote {
                // Fetch latest from remote first
                let _ = Command::new("git")
                    .args(["fetch", "origin", &self.base_branch])
                    .current_dir(&self.repo_root)
                    .output();
                format!("origin/{}", self.base_branch)
            } else {
                // Use local branch
                self.base_branch.clone()
            };

            let output = Command::new("git")
                .args([
                    "worktree", "add",
                    "-b", &branch_name,
                    &worktree_path.display().to_string(),
                    &base_ref,
                ])
                .current_dir(&self.repo_root)
                .output()
                .context("Failed to run git worktree add")?;

            if !output.status.success() {
                let stderr = String::from_utf8_lossy(&output.stderr);
                error!(
                    ticket_id = ticket_id,
                    stderr = %stderr,
                    "Failed to create worktree"
                );
                bail!("git worktree add failed: {}", stderr);
            }

            // Push the new branch to remote with tracking
            let output = Command::new("git")
                .args(["push", "-u", "origin", &branch_name])
                .current_dir(&worktree_path)
                .output()
                .context("Failed to push new branch")?;

            if !output.status.success() {
                let stderr = String::from_utf8_lossy(&output.stderr);
                warn!(
                    ticket_id = ticket_id,
                    stderr = %stderr,
                    "Failed to push branch to remote (will retry on PR creation)"
                );
            }
        }

        info!(
            ticket_id = ticket_id,
            worktree_path = %worktree_path.display(),
            branch = branch_name,
            "Worktree ready"
        );

        Ok(WorktreeInfo {
            ticket_id: ticket_id.to_string(),
            branch_name,
            worktree_path,
        })
    }

    /// Check if a branch exists (locally or remotely)
    fn branch_exists(&self, branch_name: &str) -> Result<bool> {
        // Check local
        let output = Command::new("git")
            .args(["rev-parse", "--verify", branch_name])
            .current_dir(&self.repo_root)
            .output()
            .context("Failed to check local branch")?;

        if output.status.success() {
            return Ok(true);
        }

        // Check remote
        let output = Command::new("git")
            .args(["rev-parse", "--verify", &format!("origin/{}", branch_name)])
            .current_dir(&self.repo_root)
            .output()
            .context("Failed to check remote branch")?;

        Ok(output.status.success())
    }

    /// Get worktree path if exists
    pub fn get_worktree_path(&self, ticket_id: &str) -> Option<PathBuf> {
        let path = self.worktrees_dir.join(ticket_id);
        if path.exists() {
            Some(path)
        } else {
            None
        }
    }

    /// Check if there are uncommitted changes in a worktree
    pub fn has_uncommitted_changes(&self, ticket_id: &str) -> Result<bool> {
        let worktree_path = self.get_worktree_path(ticket_id)
            .ok_or_else(|| anyhow::anyhow!("Worktree not found: {}", ticket_id))?;

        let output = Command::new("git")
            .args(["status", "--porcelain"])
            .current_dir(&worktree_path)
            .output()
            .context("Failed to check git status")?;

        let status = String::from_utf8_lossy(&output.stdout);
        Ok(!status.trim().is_empty())
    }

    /// Check if the branch can be merged into main without conflicts
    /// Returns Ok(()) if mergeable, Err with details if conflicts exist
    pub fn check_can_merge(&self, ticket_id: &str) -> Result<()> {
        let worktree_path = self.get_worktree_path(ticket_id)
            .ok_or_else(|| anyhow::anyhow!("Worktree not found: {}", ticket_id))?;

        info!(ticket_id = ticket_id, "Checking if branch can merge cleanly");

        // Fetch latest main from origin
        let _ = Command::new("git")
            .args(["fetch", "origin", &self.base_branch])
            .current_dir(&worktree_path)
            .output();

        // Try a dry-run merge to detect conflicts
        // git merge --no-commit --no-ff origin/main
        let output = Command::new("git")
            .args(["merge", "--no-commit", "--no-ff", &format!("origin/{}", self.base_branch)])
            .current_dir(&worktree_path)
            .output()
            .context("Failed to run merge check")?;

        // Always abort the merge attempt (whether it succeeded or failed)
        let _ = Command::new("git")
            .args(["merge", "--abort"])
            .current_dir(&worktree_path)
            .output();

        if output.status.success() {
            info!(ticket_id = ticket_id, "Branch can merge cleanly");
            return Ok(());
        }

        // Check if there were conflicts
        let stderr = String::from_utf8_lossy(&output.stderr);
        let stdout = String::from_utf8_lossy(&output.stdout);

        // Extract conflicting files
        let mut conflicts: Vec<String> = Vec::new();
        for line in stdout.lines().chain(stderr.lines()) {
            if line.contains("CONFLICT") {
                conflicts.push(line.to_string());
            }
        }

        if conflicts.is_empty() {
            // Some other merge error
            warn!(
                ticket_id = ticket_id,
                stderr = %stderr,
                "Merge check failed for unknown reason"
            );
            bail!("Merge check failed: {}", stderr);
        }

        error!(
            ticket_id = ticket_id,
            conflict_count = conflicts.len(),
            "Branch has merge conflicts with {}", self.base_branch
        );

        bail!(
            "Cannot merge: {} conflict(s) with {}:\n{}",
            conflicts.len(),
            self.base_branch,
            conflicts.join("\n")
        );
    }

    /// Try to rebase the branch onto main to resolve simple conflicts
    /// Returns Ok(true) if rebase succeeded, Ok(false) if conflicts, Err on failure
    pub fn try_rebase_onto_main(&self, ticket_id: &str) -> Result<bool> {
        let worktree_path = self.get_worktree_path(ticket_id)
            .ok_or_else(|| anyhow::anyhow!("Worktree not found: {}", ticket_id))?;

        info!(ticket_id = ticket_id, "Attempting to rebase onto {}", self.base_branch);

        // Fetch latest main
        let _ = Command::new("git")
            .args(["fetch", "origin", &self.base_branch])
            .current_dir(&worktree_path)
            .output();

        // Try rebase
        let output = Command::new("git")
            .args(["rebase", &format!("origin/{}", self.base_branch)])
            .current_dir(&worktree_path)
            .output()
            .context("Failed to run git rebase")?;

        if output.status.success() {
            info!(ticket_id = ticket_id, "Rebase successful");
            return Ok(true);
        }

        // Rebase failed - abort it
        let stderr = String::from_utf8_lossy(&output.stderr);
        warn!(
            ticket_id = ticket_id,
            stderr = %stderr,
            "Rebase failed, aborting"
        );

        let _ = Command::new("git")
            .args(["rebase", "--abort"])
            .current_dir(&worktree_path)
            .output();

        Ok(false)
    }

    /// Create a PR for the worktree branch
    /// Returns (pr_number, pr_url)
    pub fn create_pr(&self, ticket_id: &str, title: &str, body: &str) -> Result<(u64, String)> {
        let worktree_path = self.get_worktree_path(ticket_id)
            .ok_or_else(|| anyhow::anyhow!("Worktree not found: {}", ticket_id))?;

        let branch_name = format!("agent/{}", ticket_id);

        // Check for uncommitted changes
        if self.has_uncommitted_changes(ticket_id)? {
            bail!("Cannot create PR: uncommitted changes in worktree. Agent must commit all changes first.");
        }

        // Check if branch can merge cleanly
        if let Err(e) = self.check_can_merge(ticket_id) {
            // Try to auto-rebase
            info!(ticket_id = ticket_id, "Merge conflicts detected, attempting auto-rebase");

            if self.try_rebase_onto_main(ticket_id)? {
                info!(ticket_id = ticket_id, "Auto-rebase successful, proceeding with PR");
            } else {
                // Rebase failed - return the original conflict error
                return Err(e);
            }
        }

        // Push latest changes to remote
        info!(ticket_id = ticket_id, "Pushing changes before PR creation");
        let output = Command::new("git")
            .args(["push", "-u", "origin", &branch_name])
            .current_dir(&worktree_path)
            .output()
            .context("Failed to push branch")?;

        if !output.status.success() {
            let stderr = String::from_utf8_lossy(&output.stderr);
            error!(ticket_id = ticket_id, stderr = %stderr, "Failed to push");
            bail!("git push failed: {}", stderr);
        }

        // Create PR using gh CLI
        info!(ticket_id = ticket_id, title = title, "Creating PR");
        let output = Command::new("gh")
            .args([
                "pr", "create",
                "--title", title,
                "--body", body,
                "--base", &self.base_branch,
                "--head", &branch_name,
            ])
            .current_dir(&self.repo_root)
            .output()
            .context("Failed to run gh pr create. Is gh CLI installed and authenticated?")?;

        if !output.status.success() {
            let stderr = String::from_utf8_lossy(&output.stderr);
            error!(ticket_id = ticket_id, stderr = %stderr, "Failed to create PR");
            bail!("gh pr create failed: {}", stderr);
        }

        let pr_url = String::from_utf8_lossy(&output.stdout).trim().to_string();

        // Extract PR number from URL (e.g., https://github.com/owner/repo/pull/123)
        let pr_number = pr_url
            .split('/')
            .last()
            .and_then(|s| s.parse::<u64>().ok())
            .ok_or_else(|| anyhow::anyhow!("Failed to parse PR number from URL: {}", pr_url))?;

        info!(
            ticket_id = ticket_id,
            pr_number = pr_number,
            pr_url = pr_url,
            "PR created successfully"
        );

        Ok((pr_number, pr_url))
    }

    /// Approve a PR
    pub fn approve_pr(&self, pr_number: u64) -> Result<()> {
        info!(pr_number = pr_number, "Approving PR");

        let output = Command::new("gh")
            .args([
                "pr", "review",
                &pr_number.to_string(),
                "--approve",
            ])
            .current_dir(&self.repo_root)
            .output()
            .context("Failed to run gh pr review")?;

        if !output.status.success() {
            let stderr = String::from_utf8_lossy(&output.stderr);
            error!(pr_number = pr_number, stderr = %stderr, "Failed to approve PR");
            bail!("gh pr review --approve failed: {}", stderr);
        }

        info!(pr_number = pr_number, "PR approved");
        Ok(())
    }

    /// Merge a PR (rebase preferred, fallback to squash)
    pub fn merge_pr(&self, pr_number: u64) -> Result<()> {
        info!(pr_number = pr_number, "Merging PR with rebase");

        // Try rebase merge first
        let output = Command::new("gh")
            .args([
                "pr", "merge",
                &pr_number.to_string(),
                "--rebase",
                "--delete-branch",
            ])
            .current_dir(&self.repo_root)
            .output()
            .context("Failed to run gh pr merge")?;

        if output.status.success() {
            info!(pr_number = pr_number, "PR merged with rebase");
            return Ok(());
        }

        // Fallback to squash merge
        warn!(pr_number = pr_number, "Rebase failed, trying squash merge");
        let output = Command::new("gh")
            .args([
                "pr", "merge",
                &pr_number.to_string(),
                "--squash",
                "--delete-branch",
            ])
            .current_dir(&self.repo_root)
            .output()
            .context("Failed to run gh pr merge --squash")?;

        if !output.status.success() {
            let stderr = String::from_utf8_lossy(&output.stderr);
            error!(pr_number = pr_number, stderr = %stderr, "Failed to merge PR");
            bail!("gh pr merge failed: {}", stderr);
        }

        info!(pr_number = pr_number, "PR merged with squash");
        Ok(())
    }

    /// Remove worktree and delete branch (local and remote)
    pub fn cleanup_worktree(&self, ticket_id: &str) -> Result<()> {
        let worktree_path = self.worktrees_dir.join(ticket_id);
        let branch_name = format!("agent/{}", ticket_id);

        info!(
            ticket_id = ticket_id,
            worktree_path = %worktree_path.display(),
            branch = branch_name,
            "Cleaning up worktree"
        );

        // Remove worktree
        if worktree_path.exists() {
            let output = Command::new("git")
                .args(["worktree", "remove", "--force", &worktree_path.display().to_string()])
                .current_dir(&self.repo_root)
                .output()
                .context("Failed to remove worktree")?;

            if !output.status.success() {
                let stderr = String::from_utf8_lossy(&output.stderr);
                warn!(
                    ticket_id = ticket_id,
                    stderr = %stderr,
                    "git worktree remove failed, trying manual cleanup"
                );

                // Force remove the directory
                if let Err(e) = std::fs::remove_dir_all(&worktree_path) {
                    warn!(
                        ticket_id = ticket_id,
                        error = %e,
                        "Failed to remove worktree directory"
                    );
                }

                // Prune worktree references
                let _ = Command::new("git")
                    .args(["worktree", "prune"])
                    .current_dir(&self.repo_root)
                    .output();
            }
        }

        // Delete local branch
        let output = Command::new("git")
            .args(["branch", "-D", &branch_name])
            .current_dir(&self.repo_root)
            .output();

        if let Ok(output) = output {
            if !output.status.success() {
                debug!(
                    ticket_id = ticket_id,
                    "Local branch already deleted or doesn't exist"
                );
            }
        }

        // Delete remote branch
        let output = Command::new("git")
            .args(["push", "origin", "--delete", &branch_name])
            .current_dir(&self.repo_root)
            .output();

        if let Ok(output) = output {
            if !output.status.success() {
                debug!(
                    ticket_id = ticket_id,
                    "Remote branch already deleted or doesn't exist"
                );
            }
        }

        info!(ticket_id = ticket_id, "Worktree cleanup complete");
        Ok(())
    }

    /// List worktrees older than `max_age` based on directory modification time
    pub fn list_stale_worktrees(&self, max_age: std::time::Duration) -> Result<Vec<StaleWorktreeInfo>> {
        let mut stale = Vec::new();

        if !self.worktrees_dir.exists() {
            return Ok(stale);
        }

        let now = std::time::SystemTime::now();

        for entry in std::fs::read_dir(&self.worktrees_dir)
            .with_context(|| format!("Failed to read worktrees dir: {}", self.worktrees_dir.display()))?
        {
            let entry = entry?;
            let path = entry.path();

            if !path.is_dir() {
                continue;
            }

            let ticket_id = match path.file_name().and_then(|n| n.to_str()) {
                Some(id) => id.to_string(),
                None => continue,
            };

            // Use the most recent modification time from the worktree directory
            let modified = match entry.metadata().and_then(|m| m.modified()) {
                Ok(t) => t,
                Err(e) => {
                    warn!(
                        ticket_id = %ticket_id,
                        error = %e,
                        "Failed to get modification time for worktree, skipping"
                    );
                    continue;
                }
            };

            let age = match now.duration_since(modified) {
                Ok(d) => d,
                Err(_) => continue, // Clock skew — skip
            };

            if age > max_age {
                stale.push(StaleWorktreeInfo {
                    info: WorktreeInfo {
                        ticket_id,
                        branch_name: format!("agent/{}", entry.file_name().to_string_lossy()),
                        worktree_path: path,
                    },
                    age,
                });
            }
        }

        Ok(stale)
    }

    /// List all active worktrees
    pub fn list_worktrees(&self) -> Result<Vec<WorktreeInfo>> {
        let mut worktrees = Vec::new();

        if !self.worktrees_dir.exists() {
            return Ok(worktrees);
        }

        for entry in std::fs::read_dir(&self.worktrees_dir)
            .with_context(|| format!("Failed to read worktrees dir: {}", self.worktrees_dir.display()))?
        {
            let entry = entry?;
            let path = entry.path();

            if path.is_dir() {
                if let Some(ticket_id) = path.file_name().and_then(|n| n.to_str()) {
                    worktrees.push(WorktreeInfo {
                        ticket_id: ticket_id.to_string(),
                        branch_name: format!("agent/{}", ticket_id),
                        worktree_path: path,
                    });
                }
            }
        }

        Ok(worktrees)
    }
}

/// Default max age for stale worktree pruning (24 hours)
pub const STALE_WORKTREE_MAX_AGE_SECS: u64 = 24 * 60 * 60;

/// Task statuses that indicate the worktree's task is finished and the worktree can be pruned
const PRUNABLE_STATUSES: &[&str] = &["done", "review"];

/// Prune stale worktrees whose tasks are completed/done on the board.
///
/// Returns the number of worktrees pruned.
pub async fn prune_stale_worktrees(
    worktree_mgr: &WorktreeManager,
    board_store: &crate::board_store::BoardStore,
    max_age: std::time::Duration,
) -> usize {
    let stale = match worktree_mgr.list_stale_worktrees(max_age) {
        Ok(s) => s,
        Err(e) => {
            warn!(error = %e, "Failed to list stale worktrees for pruning");
            return 0;
        }
    };

    if stale.is_empty() {
        return 0;
    }

    info!(
        stale_count = stale.len(),
        max_age_hours = max_age.as_secs() / 3600,
        "Found stale worktrees, checking task statuses"
    );

    let mut pruned = 0;

    for stale_wt in &stale {
        let ticket_id = &stale_wt.info.ticket_id;
        let age_hours = stale_wt.age.as_secs() / 3600;

        // Look up the task status in the database
        let task_info = match board_store.find_task_by_ticket_id(ticket_id).await {
            Ok(Some(info)) => info,
            Ok(None) => {
                // No task found in DB — this worktree is orphaned (task may have been
                // from before the DB migration). Safe to prune if old enough.
                info!(
                    ticket_id = %ticket_id,
                    age_hours = age_hours,
                    "Worktree has no matching task in DB (orphaned), pruning"
                );
                match worktree_mgr.cleanup_worktree(ticket_id) {
                    Ok(()) => {
                        pruned += 1;
                        info!(ticket_id = %ticket_id, "Pruned orphaned worktree");
                    }
                    Err(e) => {
                        warn!(
                            ticket_id = %ticket_id,
                            error = %e,
                            "Failed to prune orphaned worktree"
                        );
                    }
                }
                continue;
            }
            Err(e) => {
                warn!(
                    ticket_id = %ticket_id,
                    error = %e,
                    "Failed to look up task for worktree, skipping"
                );
                continue;
            }
        };

        let (domain, task_id, status) = task_info;

        // Only prune if the task is in a finished state
        if PRUNABLE_STATUSES.contains(&status.as_str()) {
            info!(
                ticket_id = %ticket_id,
                domain = %domain,
                task_id = task_id,
                status = %status,
                age_hours = age_hours,
                "Pruning stale worktree (task {})",
                status
            );

            match worktree_mgr.cleanup_worktree(ticket_id) {
                Ok(()) => {
                    pruned += 1;
                    info!(ticket_id = %ticket_id, "Pruned stale worktree");
                }
                Err(e) => {
                    warn!(
                        ticket_id = %ticket_id,
                        error = %e,
                        "Failed to prune stale worktree"
                    );
                }
            }
        } else {
            debug!(
                ticket_id = %ticket_id,
                domain = %domain,
                task_id = task_id,
                status = %status,
                age_hours = age_hours,
                "Skipping stale worktree (task still {})",
                status
            );
        }
    }

    if pruned > 0 {
        info!(pruned = pruned, "Stale worktree pruning complete");
    }

    pruned
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::TempDir;
    use std::process::Command;

    fn setup_test_repo() -> (TempDir, PathBuf) {
        let temp_dir = TempDir::new().unwrap();
        let repo_path = temp_dir.path().to_path_buf();

        // Initialize git repo
        Command::new("git")
            .args(["init"])
            .current_dir(&repo_path)
            .output()
            .unwrap();

        // Configure git
        Command::new("git")
            .args(["config", "user.email", "test@test.com"])
            .current_dir(&repo_path)
            .output()
            .unwrap();

        Command::new("git")
            .args(["config", "user.name", "Test"])
            .current_dir(&repo_path)
            .output()
            .unwrap();

        // Create initial commit
        std::fs::write(repo_path.join("README.md"), "# Test").unwrap();
        Command::new("git")
            .args(["add", "."])
            .current_dir(&repo_path)
            .output()
            .unwrap();

        Command::new("git")
            .args(["commit", "-m", "Initial commit"])
            .current_dir(&repo_path)
            .output()
            .unwrap();

        // Create main branch
        Command::new("git")
            .args(["branch", "-M", "main"])
            .current_dir(&repo_path)
            .output()
            .unwrap();

        (temp_dir, repo_path)
    }

    #[test]
    fn test_worktree_creation() {
        let (_temp_dir, repo_path) = setup_test_repo();

        // WorktreeManager needs origin/main which we don't have in test
        // This test verifies the struct can be created
        let manager = WorktreeManager {
            repo_root: repo_path.clone(),
            worktrees_dir: repo_path.join(".worktrees"),
            base_branch: "main".to_string(),
            has_remote: false,
        };

        assert_eq!(manager.base_branch(), "main");
        assert_eq!(manager.repo_root(), &repo_path);
    }

    #[test]
    fn test_list_empty_worktrees() {
        let (_temp_dir, repo_path) = setup_test_repo();

        let manager = WorktreeManager {
            repo_root: repo_path.clone(),
            worktrees_dir: repo_path.join(".worktrees"),
            base_branch: "main".to_string(),
            has_remote: false,
        };

        let worktrees = manager.list_worktrees().unwrap();
        assert!(worktrees.is_empty());
    }
}
