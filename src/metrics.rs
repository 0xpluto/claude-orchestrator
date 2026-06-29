//! Metrics tracking and Claude output parsing

use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use thiserror::Error;

#[derive(Debug, Error)]
pub enum MetricsError {
    #[error("Failed to parse Claude output: {0}")]
    ParseError(String),

    #[error("Unexpected output format: {0}")]
    UnexpectedFormat(String),
}

/// Parsed output from Claude CLI with --output-format json
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ClaudeOutput {
    #[serde(rename = "type")]
    pub output_type: String,

    pub subtype: Option<String>,

    pub is_error: bool,

    /// Duration of the entire request in milliseconds
    pub duration_ms: u64,

    /// Duration of API calls in milliseconds
    pub duration_api_ms: Option<u64>,

    /// Number of turns used
    pub num_turns: u32,

    /// The actual result text (may be empty on error_max_turns or other non-success subtypes)
    #[serde(default)]
    pub result: String,

    /// Session ID for potential resume
    pub session_id: String,

    /// Total cost in USD
    #[serde(default)]
    pub total_cost_usd: f64,

    /// Usage breakdown
    pub usage: ClaudeUsage,

    /// Per-model usage breakdown
    #[serde(default, rename = "modelUsage")]
    pub model_usage: HashMap<String, ModelUsage>,

    /// UUID of this response
    pub uuid: Option<String>,
}

impl ClaudeOutput {
    /// Parse from JSON string, with fallback recovery for truncated output
    pub fn parse(json: &str) -> Result<Self, MetricsError> {
        // Try normal parse first
        match serde_json::from_str::<Self>(json) {
            Ok(output) => return Ok(output),
            Err(e) => {
                // Check if this is the known 64KB truncation pattern
                let is_truncation = e.column() == 65536
                    || (e.to_string().contains("EOF while parsing a string")
                        && json.len() >= 60000);

                if !is_truncation {
                    tracing::error!(error = %e, json_len = json.len(), "Failed to parse Claude output");
                    return Err(MetricsError::ParseError(e.to_string()));
                }

                tracing::warn!(
                    json_len = json.len(),
                    "Claude output truncated at 64KB — attempting recovery parse"
                );
            }
        }

        // Fallback: truncate the result field and try to re-parse
        // The result field causes the truncation. Replace it with a placeholder.
        if let Some(result_start) = json.find("\"result\":\"") {
            let value_start = result_start + "\"result\":\"".len();
            // Find the next field after result by looking for known field names
            // that appear after "result" in the JSON
            let recovery_fields = [
                "\"session_id\":",
                "\"total_cost_usd\":",
                "\"usage\":",
                "\"modelUsage\":",
                "\"uuid\":",
            ];

            // Try to find the remaining JSON by searching backwards from the end
            // The truncated JSON might be missing the tail, so also try regex extraction
            for field in &recovery_fields {
                if let Some(field_pos) = json.find(field) {
                    if field_pos > value_start {
                        // Reconstruct JSON: everything before result value + truncated marker + everything from the found field
                        let before = &json[..value_start];
                        let after = &json[field_pos..];
                        let reconstructed = format!(
                            "{}[truncated at 64KB]\",{}",
                            before, after
                        );

                        match serde_json::from_str::<Self>(&reconstructed) {
                            Ok(mut output) => {
                                output.result = format!(
                                    "[TRUNCATED: original result exceeded 64KB — check result file]"
                                );
                                tracing::info!(
                                    session_id = %output.session_id,
                                    cost_usd = output.total_cost_usd,
                                    turns = output.num_turns,
                                    "Recovered metrics from truncated output"
                                );
                                return Ok(output);
                            }
                            Err(e2) => {
                                tracing::debug!(
                                    error = %e2,
                                    recovery_field = field,
                                    "Recovery parse attempt failed, trying next field"
                                );
                            }
                        }
                    }
                }
            }

            // Last resort: extract key fields via regex-like string matching
            tracing::warn!("Structured recovery failed — extracting fields manually");
            return Self::extract_from_truncated(json);
        }

        Err(MetricsError::ParseError(
            "Output truncated and no result field found for recovery".to_string(),
        ))
    }

    /// Extract key fields from truncated JSON using string matching
    fn extract_from_truncated(json: &str) -> Result<Self, MetricsError> {
        fn extract_string<'a>(json: &'a str, field: &str) -> Option<&'a str> {
            let pattern = format!("\"{}\":\"", field);
            let start = json.find(&pattern)? + pattern.len();
            let end = json[start..].find('"')? + start;
            Some(&json[start..end])
        }

        fn extract_number(json: &str, field: &str) -> Option<f64> {
            let pattern = format!("\"{}\":", field);
            let start = json.find(&pattern)? + pattern.len();
            let rest = json[start..].trim_start();
            let end = rest.find(|c: char| !c.is_ascii_digit() && c != '.' && c != '-')
                .unwrap_or(rest.len());
            rest[..end].parse().ok()
        }

        fn extract_bool(json: &str, field: &str) -> Option<bool> {
            let pattern = format!("\"{}\":", field);
            let start = json.find(&pattern)? + pattern.len();
            let rest = json[start..].trim_start();
            if rest.starts_with("true") { Some(true) }
            else if rest.starts_with("false") { Some(false) }
            else { None }
        }

        let output_type = extract_string(json, "type")
            .unwrap_or("result")
            .to_string();
        let subtype = extract_string(json, "subtype").map(String::from);
        let is_error = extract_bool(json, "is_error").unwrap_or(false);
        let duration_ms = extract_number(json, "duration_ms").unwrap_or(0.0) as u64;
        let num_turns = extract_number(json, "num_turns").unwrap_or(0.0) as u32;
        let session_id = extract_string(json, "session_id")
            .unwrap_or("")
            .to_string();
        let total_cost_usd = extract_number(json, "total_cost_usd").unwrap_or(0.0);

        let usage = ClaudeUsage {
            input_tokens: extract_number(json, "input_tokens").unwrap_or(0.0) as u64,
            output_tokens: extract_number(json, "output_tokens").unwrap_or(0.0) as u64,
            cache_creation_input_tokens: extract_number(json, "cache_creation_input_tokens")
                .unwrap_or(0.0) as u64,
            cache_read_input_tokens: extract_number(json, "cache_read_input_tokens")
                .unwrap_or(0.0) as u64,
            ..Default::default()
        };

        if session_id.is_empty() {
            return Err(MetricsError::ParseError(
                "Could not extract session_id from truncated output".to_string(),
            ));
        }

        tracing::info!(
            session_id = %session_id,
            cost_usd = total_cost_usd,
            turns = num_turns,
            "Extracted metrics from truncated output via manual parsing"
        );

        Ok(Self {
            output_type,
            subtype,
            is_error,
            duration_ms,
            duration_api_ms: None,
            num_turns,
            result: "[TRUNCATED: original result exceeded 64KB — check result file]".to_string(),
            session_id,
            total_cost_usd,
            usage,
            model_usage: HashMap::new(),
            uuid: extract_string(json, "uuid").map(String::from),
        })
    }

    /// Check if this was a successful result
    pub fn is_success(&self) -> bool {
        !self.is_error && self.output_type == "result" && self.subtype.as_deref() == Some("success")
    }

    /// Get total input tokens (including cache)
    pub fn total_input_tokens(&self) -> u64 {
        self.usage.input_tokens
            + self.usage.cache_creation_input_tokens
            + self.usage.cache_read_input_tokens
    }
}

/// Usage information from Claude
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct ClaudeUsage {
    #[serde(default)]
    pub input_tokens: u64,

    #[serde(default)]
    pub output_tokens: u64,

    #[serde(default)]
    pub cache_creation_input_tokens: u64,

    #[serde(default)]
    pub cache_read_input_tokens: u64,

    #[serde(default)]
    pub server_tool_use: Option<ServerToolUse>,

    #[serde(default)]
    pub service_tier: Option<String>,
}

/// Server-side tool usage
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct ServerToolUse {
    #[serde(default)]
    pub web_search_requests: u32,

    #[serde(default)]
    pub web_fetch_requests: u32,
}

/// Per-model usage breakdown
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct ModelUsage {
    #[serde(default, rename = "inputTokens")]
    pub input_tokens: u64,

    #[serde(default, rename = "outputTokens")]
    pub output_tokens: u64,

    #[serde(default, rename = "cacheReadInputTokens")]
    pub cache_read_input_tokens: u64,

    #[serde(default, rename = "cacheCreationInputTokens")]
    pub cache_creation_input_tokens: u64,

    #[serde(default, rename = "webSearchRequests")]
    pub web_search_requests: u32,

    #[serde(default, rename = "costUSD")]
    pub cost_usd: f64,

    #[serde(default, rename = "contextWindow")]
    pub context_window: u64,

    #[serde(default, rename = "maxOutputTokens")]
    pub max_output_tokens: u64,
}

/// Aggregate metrics for the dashboard
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct UsageMetrics {
    /// Total processes ever spawned
    pub total_processes: u64,

    /// Currently active processes
    pub active_processes: u64,

    /// Completed processes
    pub completed_processes: u64,

    /// Failed processes
    pub failed_processes: u64,

    /// Total tokens used today
    pub tokens_today: u64,

    /// Total tokens this week
    pub tokens_this_week: u64,

    /// Total cost today in USD
    pub cost_today_usd: f64,

    /// Total cost this week in USD
    pub cost_this_week_usd: f64,

    /// Breakdown by task type
    pub by_task_type: HashMap<String, TaskMetrics>,

    /// Breakdown by model
    pub by_model: HashMap<String, ModelMetrics>,
}

/// Metrics for a specific task type
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct TaskMetrics {
    /// Task type name
    pub task_type: String,

    /// Number of times this task type was run
    pub run_count: u64,

    /// Total tokens used by this task type
    pub total_tokens: u64,

    /// Total cost in USD
    pub total_cost_usd: f64,

    /// Average tokens per run
    pub avg_tokens_per_run: f64,

    /// Average cost per run
    pub avg_cost_per_run: f64,

    /// Average duration in milliseconds
    pub avg_duration_ms: f64,

    /// Success rate (0.0 - 1.0)
    pub success_rate: f64,
}

/// Metrics for a specific model
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct ModelMetrics {
    /// Model name
    pub model: String,

    /// Number of requests to this model
    pub request_count: u64,

    /// Total tokens used
    pub total_tokens: u64,

    /// Total cost in USD
    pub total_cost_usd: f64,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_parse_claude_output() {
        let json = r#"{"type":"result","subtype":"success","is_error":false,"duration_ms":2040,"duration_api_ms":2008,"num_turns":1,"result":"Hello, I'm Claude.","session_id":"d21481c4-99a7-4ac6-8b5d-bb71b6c45687","total_cost_usd":0.0354215,"usage":{"input_tokens":2,"cache_creation_input_tokens":4182,"cache_read_input_tokens":18098,"output_tokens":9,"server_tool_use":{"web_search_requests":0,"web_fetch_requests":0},"service_tier":"standard"},"modelUsage":{"claude-opus-4-5-20251101":{"inputTokens":2,"outputTokens":9,"cacheReadInputTokens":18098,"cacheCreationInputTokens":4182,"webSearchRequests":0,"costUSD":0.0354215,"contextWindow":200000,"maxOutputTokens":64000}},"permission_denials":[],"uuid":"5701b93e-7346-4b9c-b66c-d2362db87a96"}"#;

        let output = ClaudeOutput::parse(json).expect("Should parse");
        assert!(output.is_success());
        assert_eq!(output.num_turns, 1);
        assert_eq!(output.usage.output_tokens, 9);
        assert!((output.total_cost_usd - 0.0354215).abs() < 0.0001);
    }

    #[test]
    fn test_parse_truncated_output_with_fields_after_result() {
        // Simulate truncation where result is cut but session_id etc. are still present
        // (e.g., if Claude CLI itself truncates the result field but writes the rest)
        let json = r#"{"type":"result","subtype":"success","is_error":false,"duration_ms":45000,"duration_api_ms":44000,"num_turns":24,"result":"This is a truncated result that was cut short by some external limit and the rest of the text got lost","session_id":"abc12345-test-session","total_cost_usd":3.66,"usage":{"input_tokens":50000,"cache_creation_input_tokens":10000,"cache_read_input_tokens":0,"output_tokens":8000,"server_tool_use":{"web_search_requests":0,"web_fetch_requests":0},"service_tier":"standard"},"modelUsage":{},"uuid":"test-uuid"}"#;

        // Normal parse should work fine since JSON is well-formed
        let output = ClaudeOutput::parse(json).expect("Should parse normally");
        assert_eq!(output.session_id, "abc12345-test-session");
        assert!((output.total_cost_usd - 3.66).abs() < 0.01);
        assert_eq!(output.num_turns, 24);
        assert_eq!(output.usage.input_tokens, 50000);
    }

    #[test]
    fn test_parse_truncated_output_manual_extraction() {
        // Simulate truncation where JSON is cut mid-result but has metadata before it
        // The manual extraction should find fields that appear before the truncation point
        let prefix = r#"{"type":"result","subtype":"success","is_error":false,"duration_ms":30000,"num_turns":22,"result":""#;
        // Create a long enough result to trigger truncation detection (>60000 chars)
        let long_result: String = "design doc content ".repeat(4000);
        let truncated = format!("{}{}", prefix, &long_result[..60000]);

        // This should fail gracefully since session_id is after result and got truncated
        let result = ClaudeOutput::parse(&truncated);
        assert!(result.is_err(), "Should fail when session_id is completely lost");
    }

    #[test]
    fn test_parse_truncated_recovery_with_session_id_before_result() {
        // Test recovery when fields appear before the truncated result
        // (Not the default Claude format, but tests the extraction logic)
        let json = r#"{"type":"result","subtype":"success","is_error":false,"duration_ms":30000,"num_turns":22,"session_id":"recover-me-session","total_cost_usd":2.50,"usage":{"input_tokens":40000,"output_tokens":6000,"cache_creation_input_tokens":5000,"cache_read_input_tokens":0},"result":"short result"}"#;

        let output = ClaudeOutput::parse(json).expect("Should parse normally");
        assert_eq!(output.session_id, "recover-me-session");
        assert_eq!(output.num_turns, 22);
    }
}
