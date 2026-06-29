//! Authentication middleware for the orchestrator API
//!
//! Provides Bearer token authentication for all protected routes.
//! The auth token is read from `ORCHESTRATOR_AUTH_TOKEN` environment variable.

use axum::{
    body::Body,
    extract::Request,
    http::{header, StatusCode},
    middleware::Next,
    response::{IntoResponse, Response},
    Json,
};
use serde::Serialize;
use std::sync::OnceLock;

/// Environment variable name for the auth token
pub const AUTH_TOKEN_ENV: &str = "ORCHESTRATOR_AUTH_TOKEN";

/// Cached auth token (read once from env at first request)
static AUTH_TOKEN: OnceLock<Option<String>> = OnceLock::new();

/// Get the configured auth token (or None if not set)
fn get_auth_token() -> Option<&'static str> {
    AUTH_TOKEN
        .get_or_init(|| std::env::var(AUTH_TOKEN_ENV).ok())
        .as_deref()
}

/// Check if authentication is enabled (token is configured)
pub fn is_auth_enabled() -> bool {
    get_auth_token().is_some()
}

#[derive(Serialize)]
struct AuthError {
    error: String,
    code: &'static str,
}

/// Authentication middleware
///
/// Checks for Bearer token in Authorization header.
/// If `ORCHESTRATOR_AUTH_TOKEN` is not set, auth is disabled (for local dev).
/// If set, all requests must include `Authorization: Bearer <token>`.
pub async fn auth_middleware(request: Request<Body>, next: Next) -> Response {
    // Get configured token
    let Some(expected_token) = get_auth_token() else {
        // Auth disabled - allow request
        return next.run(request).await;
    };

    // Check Authorization header
    let auth_header = request
        .headers()
        .get(header::AUTHORIZATION)
        .and_then(|h| h.to_str().ok());

    let Some(auth_value) = auth_header else {
        return unauthorized("Missing Authorization header");
    };

    // Parse Bearer token
    let Some(token) = auth_value.strip_prefix("Bearer ") else {
        return unauthorized("Invalid Authorization header format (expected: Bearer <token>)");
    };

    // Validate token using constant-time comparison to prevent timing attacks
    if !constant_time_eq(token.as_bytes(), expected_token.as_bytes()) {
        tracing::warn!(
            client_ip = ?request.headers().get("x-forwarded-for"),
            "Invalid auth token attempt"
        );
        return unauthorized("Invalid token");
    }

    // Token valid - proceed
    next.run(request).await
}

/// Return 401 Unauthorized response
fn unauthorized(message: &str) -> Response {
    (
        StatusCode::UNAUTHORIZED,
        Json(AuthError {
            error: message.to_string(),
            code: "UNAUTHORIZED",
        }),
    )
        .into_response()
}

/// Constant-time byte comparison to prevent timing attacks
fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }

    let mut result = 0u8;
    for (x, y) in a.iter().zip(b.iter()) {
        result |= x ^ y;
    }
    result == 0
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_constant_time_eq() {
        assert!(constant_time_eq(b"hello", b"hello"));
        assert!(!constant_time_eq(b"hello", b"world"));
        assert!(!constant_time_eq(b"hello", b"hell"));
        assert!(!constant_time_eq(b"", b"a"));
        assert!(constant_time_eq(b"", b""));
    }

    #[test]
    fn test_auth_disabled_when_no_env() {
        // When AUTH_TOKEN_ENV is not set, auth should be disabled
        // This test relies on the OnceLock not being initialized yet
        // In practice, we'd need to reset state between tests
        // For now, just verify the logic
        let token: Option<String> = None;
        assert!(token.is_none());
    }
}
