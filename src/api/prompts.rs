//! Prompt management endpoints

use super::error::AppError;
use super::state::AppState;
use axum::{
    extract::{Path, State},
    Json,
};
use crate::prompts::{PromptSummary, PromptTemplate};
use crate::sanitize::{self, SanitizeResult};
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::sync::Arc;

/// List all available prompts
pub async fn list_prompts(State(state): State<Arc<AppState>>) -> Json<Vec<PromptSummary>> {
    Json(state.prompts.list().await)
}

/// Reload prompts from disk
pub async fn reload_prompts(State(state): State<Arc<AppState>>) -> Result<Json<ReloadResponse>, AppError> {
    state
        .prompts
        .reload()
        .await
        .map_err(|e| AppError::Internal(e.to_string()))?;

    let count = state.prompts.count().await;
    Ok(Json(ReloadResponse {
        success: true,
        loaded: count,
    }))
}

#[derive(Serialize)]
pub struct ReloadResponse {
    pub success: bool,
    pub loaded: usize,
}

/// Get a specific prompt template
pub async fn get_prompt(
    State(state): State<Arc<AppState>>,
    Path(name): Path<String>,
) -> Result<Json<PromptTemplate>, AppError> {
    state
        .prompts
        .get(&name)
        .await
        .ok_or_else(|| AppError::NotFound(format!("Prompt '{}' not found", name)))
        .map(Json)
}

/// Render a prompt with variables
pub async fn render_prompt(
    State(state): State<Arc<AppState>>,
    Path(name): Path<String>,
    Json(request): Json<RenderPromptRequest>,
) -> Result<Json<RenderResponse>, AppError> {
    let template = state
        .prompts
        .get(&name)
        .await
        .ok_or_else(|| AppError::NotFound(format!("Prompt '{}' not found", name)))?;

    let mut rendered = template.render(&request.variables);

    // Apply prepend/append
    if let Some(ref prepend) = request.prepend {
        rendered = format!("{}\n\n{}", prepend, rendered);
    }
    if let Some(ref append) = request.append {
        rendered = format!("{}\n\n{}", rendered, append);
    }

    // Optionally sanitize
    let sanitize_result = if request.sanitize.unwrap_or(false) {
        Some(sanitize::sanitize(&rendered))
    } else {
        None
    };

    if let Some(ref result) = sanitize_result {
        rendered = result.content.clone();
    }

    Ok(Json(RenderResponse {
        content: rendered,
        sanitized: sanitize_result,
    }))
}

#[derive(Debug, Deserialize)]
pub struct RenderPromptRequest {
    #[serde(default)]
    pub variables: HashMap<String, String>,
    pub prepend: Option<String>,
    pub append: Option<String>,
    pub sanitize: Option<bool>,
}

#[derive(Serialize)]
pub struct RenderResponse {
    pub content: String,
    pub sanitized: Option<SanitizeResult>,
}
