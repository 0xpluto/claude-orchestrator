//! Content sanitization endpoints

use axum::Json;
use crate::sanitize::{self, Detection, SanitizeResult};
use serde::{Deserialize, Serialize};

#[derive(Debug, Deserialize)]
pub struct SanitizeRequest {
    pub content: String,
}

/// Sanitize content
pub async fn sanitize_content(Json(request): Json<SanitizeRequest>) -> Json<SanitizeResult> {
    Json(sanitize::sanitize(&request.content))
}

/// Check content for suspicious patterns without sanitizing
pub async fn check_content(Json(request): Json<SanitizeRequest>) -> Json<CheckResponse> {
    let detections = sanitize::check_suspicious(&request.content);
    Json(CheckResponse {
        suspicious: !detections.is_empty(),
        detections,
    })
}

#[derive(Serialize)]
pub struct CheckResponse {
    pub suspicious: bool,
    pub detections: Vec<Detection>,
}
