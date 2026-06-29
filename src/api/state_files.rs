//! State file reading endpoints
//!
//! Reads JSON state files from the state/ directory and returns them.
//! Also handles screens and inbox management.

use axum::{
    extract::{Path, Query, State},
    Json,
};
use serde::{Deserialize, Serialize};
use std::path::PathBuf;
use std::process::Command;
use std::sync::Arc;
use tokio::fs;
use tracing::warn;

use super::error::AppError;
use super::state::AppState;

// ============================================================================
// State File Reading
// ============================================================================

fn get_state_dir() -> PathBuf {
    // Get the state directory relative to the orchestrator
    let base = std::env::var("AUTONOMOUS_CLAUDE_DIR")
        .map(PathBuf::from)
        .unwrap_or_else(|_| {
            PathBuf::from(env!("CARGO_MANIFEST_DIR"))
                .parent()
                .and_then(|p| p.parent())
                .map(|p| p.to_path_buf())
                .unwrap_or_else(|| PathBuf::from("."))
        });
    base.join("state")
}

fn get_agents_dir() -> PathBuf {
    let base = std::env::var("AUTONOMOUS_CLAUDE_DIR")
        .map(PathBuf::from)
        .unwrap_or_else(|_| {
            PathBuf::from(env!("CARGO_MANIFEST_DIR"))
                .parent()
                .and_then(|p| p.parent())
                .map(|p| p.to_path_buf())
                .unwrap_or_else(|| PathBuf::from("."))
        });
    base.join("agents")
}

/// Read a JSON file and return its contents
async fn read_json_file<T: for<'de> Deserialize<'de>>(path: PathBuf) -> Result<T, AppError> {
    let content = fs::read_to_string(&path)
        .await
        .map_err(|e| {
            warn!("Failed to read {}: {}", path.display(), e);
            AppError::NotFound(format!("File not found: {}", path.display()))
        })?;

    serde_json::from_str(&content)
        .map_err(|e| AppError::Internal(format!("Failed to parse JSON: {}", e)))
}

// ============================================================================
// Learning State
// ============================================================================

#[derive(Debug, Serialize, Deserialize, Default)]
pub struct LearningOutcomes {
    #[serde(default)]
    pub outcomes: Vec<Outcome>,
}

#[derive(Debug, Serialize, Deserialize)]
pub struct Outcome {
    pub id: String,
    #[serde(rename = "type")]
    pub outcome_type: String,
    pub description: String,
    pub timestamp: String,
}

pub async fn get_learning_outcomes(
    State(_state): State<Arc<AppState>>,
) -> Result<Json<LearningOutcomes>, AppError> {
    let path = get_state_dir().join("learning").join("outcomes.json");
    match read_json_file(path).await {
        Ok(outcomes) => Ok(Json(outcomes)),
        Err(_) => Ok(Json(LearningOutcomes::default())),
    }
}

#[derive(Debug, Serialize, Deserialize, Default)]
pub struct LearningPatterns {
    #[serde(default)]
    pub patterns: Vec<Pattern>,
}

#[derive(Debug, Serialize, Deserialize)]
pub struct Pattern {
    pub id: String,
    pub pattern: String,
    pub confidence: f64,
    pub occurrences: u32,
}

pub async fn get_learning_patterns(
    State(_state): State<Arc<AppState>>,
) -> Result<Json<LearningPatterns>, AppError> {
    let path = get_state_dir().join("learning").join("patterns.json");
    match read_json_file(path).await {
        Ok(patterns) => Ok(Json(patterns)),
        Err(_) => Ok(Json(LearningPatterns::default())),
    }
}

// ============================================================================
// Screen Sessions
// ============================================================================

#[derive(Debug, Serialize)]
pub struct ScreenSession {
    pub name: String,
    pub pid: String,
    pub attached: bool,
}

#[derive(Debug, Serialize)]
pub struct ScreensResponse {
    pub sessions: Vec<ScreenSession>,
}

pub async fn list_screens(
    State(_state): State<Arc<AppState>>,
) -> Result<Json<ScreensResponse>, AppError> {
    // Run screen -ls to get sessions
    let output = Command::new("screen")
        .arg("-ls")
        .output()
        .map_err(|e| AppError::Internal(format!("Failed to run screen -ls: {}", e)))?;

    let stdout = String::from_utf8_lossy(&output.stdout);
    let mut sessions = Vec::new();

    // Parse screen -ls output
    // Format: "12345.session_name\t(Detached)" or "(Attached)"
    for line in stdout.lines() {
        let line = line.trim();
        if line.contains('.') && (line.contains("Detached") || line.contains("Attached")) {
            let parts: Vec<&str> = line.split('.').collect();
            if parts.len() >= 2 {
                let pid = parts[0].trim().to_string();
                // Get session name (everything after pid. until the tab)
                let rest = parts[1..].join(".");
                let name_end = rest.find('\t').unwrap_or(rest.len());
                let name = rest[..name_end].trim().to_string();
                let attached = line.contains("Attached");

                sessions.push(ScreenSession { name, pid, attached });
            }
        }
    }

    Ok(Json(ScreensResponse { sessions }))
}

pub async fn get_screen(
    State(_state): State<Arc<AppState>>,
    Path(name): Path<String>,
) -> Result<Json<ScreenSession>, AppError> {
    let screens = list_screens(State(_state)).await?;

    screens.0.sessions
        .into_iter()
        .find(|s| s.name == name)
        .map(Json)
        .ok_or_else(|| AppError::NotFound(format!("Screen session not found: {}", name)))
}

#[derive(Debug, Deserialize)]
pub struct ScreenOutputQuery {
    pub lines: Option<usize>,
}

#[derive(Debug, Serialize)]
pub struct ScreenOutput {
    pub session: String,
    pub output: String,
}

pub async fn get_screen_output(
    State(_state): State<Arc<AppState>>,
    Path(name): Path<String>,
    Query(query): Query<ScreenOutputQuery>,
) -> Result<Json<ScreenOutput>, AppError> {
    let lines = query.lines.unwrap_or(100);

    // Create a temp file for hardcopy
    let temp_file = format!("/tmp/screen-{}-{}.txt", name, std::process::id());

    // Run screen -X hardcopy to capture output
    let _ = Command::new("screen")
        .args(["-S", &name, "-X", "hardcopy", &temp_file])
        .output();

    // Read the temp file
    let content = fs::read_to_string(&temp_file).await.unwrap_or_default();

    // Clean up temp file
    let _ = fs::remove_file(&temp_file).await;

    // Get last N lines
    let output_lines: Vec<&str> = content.lines().collect();
    let start = output_lines.len().saturating_sub(lines);
    let output = output_lines[start..].join("\n");

    Ok(Json(ScreenOutput {
        session: name,
        output,
    }))
}

// ============================================================================
// Inbox Management
// ============================================================================

#[derive(Debug, Serialize)]
pub struct InboxItem {
    pub filename: String,
    pub source: String,
    pub subject: String,
    pub content: String,
    pub timestamp: String,
    pub status: String,
    pub responses: Vec<InboxResponse>,
}

#[derive(Debug, Serialize)]
pub struct InboxResponse {
    pub responder: String,
    pub response: String,
    pub timestamp: String,
}

#[derive(Debug, Serialize)]
pub struct InboxListResponse {
    pub items: Vec<InboxItem>,
    pub count: usize,
}

pub async fn list_inbox(
    State(_state): State<Arc<AppState>>,
) -> Result<Json<InboxListResponse>, AppError> {
    let inbox_dir = get_state_dir().join("inbox");

    let mut items = Vec::new();

    if let Ok(mut entries) = fs::read_dir(&inbox_dir).await {
        while let Ok(Some(entry)) = entries.next_entry().await {
            let path = entry.path();
            if path.is_file() && path.extension().map_or(false, |e| e == "md") {
                if let Ok(content) = fs::read_to_string(&path).await {
                    let filename = path.file_name()
                        .and_then(|n| n.to_str())
                        .unwrap_or("")
                        .to_string();

                    // Skip hidden files
                    if filename.starts_with('.') {
                        continue;
                    }

                    // Parse the markdown file to extract metadata
                    let (source, subject) = parse_inbox_header(&content);

                    items.push(InboxItem {
                        filename: filename.clone(),
                        source,
                        subject,
                        content: content.clone(),
                        timestamp: extract_timestamp(&filename),
                        status: "new".to_string(),
                        responses: Vec::new(),
                    });
                }
            }
        }
    }

    let count = items.len();
    Ok(Json(InboxListResponse { items, count }))
}

fn parse_inbox_header(content: &str) -> (String, String) {
    let mut source = String::new();
    let mut subject = String::new();

    for line in content.lines().take(15) {
        let line_trimmed = line.trim();

        // Extract subject from markdown header
        if line_trimmed.starts_with("# ") {
            subject = line_trimmed[2..].trim().to_string();
        }

        // Extract source from various formats
        // "**From:** Capo Security" or "From: Capo Security"
        if let Some(rest) = line_trimmed.strip_prefix("**From:**") {
            source = rest.trim().trim_matches('*').trim().to_string();
        } else if let Some(rest) = line_trimmed.strip_prefix("From:") {
            source = rest.trim().to_string();
        } else if let Some(rest) = line_trimmed.strip_prefix("**Source:**") {
            source = rest.trim().trim_matches('*').trim().to_string();
        } else if let Some(rest) = line_trimmed.strip_prefix("Source:") {
            source = rest.trim().to_string();
        }
    }

    // If no explicit source found, try to extract from subject or filename pattern
    if source.is_empty() {
        // "Escalation from Capo Development" -> "Capo Development"
        if let Some(idx) = subject.to_lowercase().find(" from ") {
            source = subject[idx + 6..].trim().to_string();
        }
    }

    // Default to unknown if still empty
    if source.is_empty() {
        source = "unknown".to_string();
    }

    (source, subject)
}

fn extract_timestamp(filename: &str) -> String {
    // Expected format: 20260208-170000-*.md
    if filename.len() >= 15 {
        let date = &filename[0..8];
        let time = &filename[9..15];
        format!("{}-{}-{}T{}:{}:{}",
            &date[0..4], &date[4..6], &date[6..8],
            &time[0..2], &time[2..4], &time[4..6])
    } else {
        chrono::Utc::now().to_rfc3339()
    }
}

/// Validate filename to prevent path traversal attacks.
/// Rejects filenames containing ".." or "/" which could escape the intended directory.
fn validate_filename(filename: &str) -> Result<(), AppError> {
    if filename.contains("..") || filename.contains('/') {
        return Err(AppError::BadRequest("Invalid filename: path traversal not allowed".into()));
    }
    Ok(())
}

#[derive(Debug, Serialize)]
pub struct InboxCountResponse {
    pub count: usize,
}

pub async fn get_inbox_count(
    State(state): State<Arc<AppState>>,
) -> Result<Json<InboxCountResponse>, AppError> {
    let response = list_inbox(State(state)).await?;
    Ok(Json(InboxCountResponse { count: response.0.count }))
}

pub async fn get_inbox_item(
    State(_state): State<Arc<AppState>>,
    Path(filename): Path<String>,
) -> Result<Json<InboxItem>, AppError> {
    validate_filename(&filename)?;
    let path = get_state_dir().join("inbox").join(&filename);

    let content = fs::read_to_string(&path).await
        .map_err(|_| AppError::NotFound(format!("Inbox item not found: {}", filename)))?;

    let (source, subject) = parse_inbox_header(&content);

    Ok(Json(InboxItem {
        filename: filename.clone(),
        source,
        subject,
        content,
        timestamp: extract_timestamp(&filename),
        status: "new".to_string(),
        responses: Vec::new(),
    }))
}

#[derive(Debug, Serialize)]
pub struct SuccessResponse {
    pub success: bool,
}

pub async fn dismiss_inbox_item(
    State(_state): State<Arc<AppState>>,
    Path(filename): Path<String>,
) -> Result<Json<SuccessResponse>, AppError> {
    validate_filename(&filename)?;
    let inbox_dir = get_state_dir().join("inbox");
    let src = inbox_dir.join(&filename);
    let dst = inbox_dir.join("dismissed").join(&filename);

    // Ensure dismissed directory exists
    let _ = fs::create_dir_all(inbox_dir.join("dismissed")).await;

    fs::rename(&src, &dst).await
        .map_err(|e| AppError::Internal(format!("Failed to dismiss: {}", e)))?;

    Ok(Json(SuccessResponse { success: true }))
}

#[derive(Debug, Deserialize)]
pub struct RespondRequest {
    pub response: String,
}

pub async fn respond_inbox_item(
    State(_state): State<Arc<AppState>>,
    Path(filename): Path<String>,
    Json(request): Json<RespondRequest>,
) -> Result<Json<SuccessResponse>, AppError> {
    validate_filename(&filename)?;
    let path = get_state_dir().join("inbox").join(&filename);

    let mut content = fs::read_to_string(&path).await
        .map_err(|_| AppError::NotFound(format!("Inbox item not found: {}", filename)))?;

    // Append response
    let timestamp = chrono::Utc::now().to_rfc3339();
    content.push_str(&format!("\n\n---\n**Response** ({})\n\n{}\n", timestamp, request.response));

    fs::write(&path, content).await
        .map_err(|e| AppError::Internal(format!("Failed to write response: {}", e)))?;

    Ok(Json(SuccessResponse { success: true }))
}

pub async fn address_inbox_item(
    State(_state): State<Arc<AppState>>,
    Path(filename): Path<String>,
    Json(request): Json<Option<RespondRequest>>,
) -> Result<Json<SuccessResponse>, AppError> {
    validate_filename(&filename)?;
    let inbox_dir = get_state_dir().join("inbox");
    let src = inbox_dir.join(&filename);

    // Add response if provided
    if let Some(req) = request {
        let mut content = fs::read_to_string(&src).await
            .map_err(|_| AppError::NotFound(format!("Inbox item not found: {}", filename)))?;

        let timestamp = chrono::Utc::now().to_rfc3339();
        content.push_str(&format!("\n\n---\n**Addressed** ({})\n\n{}\n", timestamp, req.response));

        fs::write(&src, content).await
            .map_err(|e| AppError::Internal(format!("Failed to write: {}", e)))?;
    }

    // Move to addressed folder
    let dst = inbox_dir.join("addressed").join(&filename);
    let _ = fs::create_dir_all(inbox_dir.join("addressed")).await;

    fs::rename(&src, &dst).await
        .map_err(|e| AppError::Internal(format!("Failed to address: {}", e)))?;

    Ok(Json(SuccessResponse { success: true }))
}

// ============================================================================
// Agent Results/Logs
// ============================================================================

#[derive(Debug, Serialize)]
pub struct FileInfo {
    pub filename: String,
    pub modified: String,
    pub size: u64,
}

#[derive(Debug, Serialize)]
pub struct ResultsResponse {
    pub results: Vec<FileInfo>,
}

#[derive(Debug, Deserialize)]
pub struct LimitQuery {
    pub limit: Option<usize>,
}

pub async fn list_agent_results(
    State(_state): State<Arc<AppState>>,
    Path(agent_type): Path<String>,
    Query(query): Query<LimitQuery>,
) -> Result<Json<ResultsResponse>, AppError> {
    let results_dir = get_agents_dir().join("results");
    let limit = query.limit.unwrap_or(10);

    let mut results = Vec::new();

    if let Ok(mut entries) = fs::read_dir(&results_dir).await {
        while let Ok(Some(entry)) = entries.next_entry().await {
            let path = entry.path();
            if let Some(name) = path.file_name().and_then(|n| n.to_str()) {
                // Match files like "agent_type-YYYYMMDD-HHMMSS.md"
                if name.starts_with(&format!("{}-", agent_type)) && name.ends_with(".md") {
                    if let Ok(meta) = entry.metadata().await {
                        let modified = meta.modified()
                            .map(|t| chrono::DateTime::<chrono::Utc>::from(t).to_rfc3339())
                            .unwrap_or_default();

                        results.push(FileInfo {
                            filename: name.to_string(),
                            modified,
                            size: meta.len(),
                        });
                    }
                }
            }
        }
    }

    // Sort by modification time (newest first)
    results.sort_by(|a, b| b.modified.cmp(&a.modified));
    results.truncate(limit);

    Ok(Json(ResultsResponse { results }))
}

#[derive(Debug, Serialize)]
pub struct FileContentResponse {
    pub filename: String,
    pub content: String,
}

pub async fn get_agent_result(
    State(_state): State<Arc<AppState>>,
    Path((agent_type, filename)): Path<(String, String)>,
) -> Result<Json<FileContentResponse>, AppError> {
    validate_filename(&filename)?;

    // Ensure it starts with the agent type
    if !filename.starts_with(&format!("{}-", agent_type)) {
        return Err(AppError::BadRequest("Filename doesn't match agent type".into()));
    }

    let path = get_agents_dir().join("results").join(&filename);

    let content = fs::read_to_string(&path).await
        .map_err(|_| AppError::NotFound(format!("Result file not found: {}", filename)))?;

    Ok(Json(FileContentResponse { filename, content }))
}

#[derive(Debug, Serialize)]
pub struct LogsResponse {
    pub logs: Vec<FileInfo>,
}

pub async fn list_agent_logs(
    State(_state): State<Arc<AppState>>,
    Path(agent_type): Path<String>,
    Query(query): Query<LimitQuery>,
) -> Result<Json<LogsResponse>, AppError> {
    let logs_dir = get_agents_dir().join("logs");
    let limit = query.limit.unwrap_or(10);

    let mut logs = Vec::new();

    if let Ok(mut entries) = fs::read_dir(&logs_dir).await {
        while let Ok(Some(entry)) = entries.next_entry().await {
            let path = entry.path();
            if let Some(name) = path.file_name().and_then(|n| n.to_str()) {
                if name.starts_with(&format!("{}-", agent_type)) && name.ends_with(".log") {
                    if let Ok(meta) = entry.metadata().await {
                        let modified = meta.modified()
                            .map(|t| chrono::DateTime::<chrono::Utc>::from(t).to_rfc3339())
                            .unwrap_or_default();

                        logs.push(FileInfo {
                            filename: name.to_string(),
                            modified,
                            size: meta.len(),
                        });
                    }
                }
            }
        }
    }

    logs.sort_by(|a, b| b.modified.cmp(&a.modified));
    logs.truncate(limit);

    Ok(Json(LogsResponse { logs }))
}

#[derive(Debug, Deserialize)]
pub struct LogContentQuery {
    pub lines: Option<usize>,
}

pub async fn get_agent_log(
    State(_state): State<Arc<AppState>>,
    Path((agent_type, filename)): Path<(String, String)>,
    Query(query): Query<LogContentQuery>,
) -> Result<Json<FileContentResponse>, AppError> {
    validate_filename(&filename)?;

    if !filename.starts_with(&format!("{}-", agent_type)) {
        return Err(AppError::BadRequest("Filename doesn't match agent type".into()));
    }

    let path = get_agents_dir().join("logs").join(&filename);
    let lines = query.lines.unwrap_or(100);

    let content = fs::read_to_string(&path).await
        .map_err(|_| AppError::NotFound(format!("Log file not found: {}", filename)))?;

    // Get last N lines
    let all_lines: Vec<&str> = content.lines().collect();
    let start = all_lines.len().saturating_sub(lines);
    let output = all_lines[start..].join("\n");

    Ok(Json(FileContentResponse { filename, content: output }))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_validate_filename_rejects_parent_directory_traversal() {
        // Direct parent traversal
        assert!(validate_filename("../secret.txt").is_err());
        assert!(validate_filename("..").is_err());
        assert!(validate_filename("foo/../bar.txt").is_err());

        // Multiple levels
        assert!(validate_filename("../../etc/passwd").is_err());
        assert!(validate_filename("a/b/../../../etc/passwd").is_err());
    }

    #[test]
    fn test_validate_filename_rejects_absolute_and_relative_paths() {
        // Forward slashes (directory traversal)
        assert!(validate_filename("/etc/passwd").is_err());
        assert!(validate_filename("foo/bar.txt").is_err());
        assert!(validate_filename("a/b/c.md").is_err());
    }

    #[test]
    fn test_validate_filename_accepts_valid_filenames() {
        // Normal filenames should pass
        assert!(validate_filename("inbox-item.md").is_ok());
        assert!(validate_filename("20260208-170000-something.md").is_ok());
        assert!(validate_filename("coder-20260210-123456.md").is_ok());
        assert!(validate_filename("file_with_underscores.txt").is_ok());
        assert!(validate_filename("file-with-dashes.txt").is_ok());
        assert!(validate_filename("file.multiple.dots.md").is_ok());
    }

    #[test]
    fn test_validate_filename_edge_cases() {
        // Edge cases
        assert!(validate_filename("").is_ok()); // Empty is technically valid (will fail elsewhere)
        assert!(validate_filename(".hidden").is_ok()); // Single dot is fine
        assert!(validate_filename("...").is_err()); // Three dots contains ".."
        assert!(validate_filename("file..name").is_err()); // Contains ".."
        assert!(validate_filename("a.b.c.d").is_ok()); // Multiple single dots are fine
    }
}
