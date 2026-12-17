use axum::{
    http::StatusCode,
    response::{IntoResponse, Response},
    Json,
};
use serde_json::{json, Value};
use thiserror::Error;

#[derive(Debug, Error)]
pub enum ProxyError {
    #[error("The proxy server is already running")]
    AlreadyRunning,

    #[error("The proxy server is not running")]
    NotRunning,

    #[error("Could not bind the address: {0}")]
    BindFailed(String),

    #[error("Timed out stopping the proxy server")]
    StopTimeout,

    #[error("Could not stop the proxy server: {0}")]
    StopFailed(String),

    #[error("Could not forward the request: {0}")]
    ForwardFailed(String),

    #[error("No provider is available")]
    NoAvailableProvider,

    #[error("Every provider's circuit is open; no channel is available")]
    AllProvidersCircuitOpen,

    #[error("No provider is configured")]
    NoProvidersConfigured,

    /// Every pooled account of `app` is at its switch-away limit for `model`,
    /// so the request is answered here and nothing goes upstream. `retry_at`
    /// is when the first comes back below it (unix seconds), when known.
    #[error("Every pooled account is at its switch-away limit")]
    PoolAtLimit {
        app: &'static str,
        model: Option<String>,
        retry_at: Option<i64>,
    },

    #[allow(dead_code)]
    #[error("The provider is unhealthy: {0}")]
    ProviderUnhealthy(String),

    #[error("Upstream error (status {status}): {body:?}")]
    UpstreamError { status: u16, body: Option<String> },

    #[error("Out of retries")]
    MaxRetriesExceeded,

    #[error("Database error: {0}")]
    DatabaseError(String),

    #[error("Configuration error: {0}")]
    ConfigError(String),

    #[allow(dead_code)]
    #[error("Format conversion error: {0}")]
    TransformError(String),

    #[allow(dead_code)]
    #[error("Invalid request: {0}")]
    InvalidRequest(String),

    #[error("Timed out: {0}")]
    Timeout(String),

    /// Streamed response idle timeout
    #[allow(dead_code)]
    #[error("The streamed response went idle: no data for {0}s")]
    StreamIdleTimeout(u64),

    /// Authentication error
    #[error("Authentication failed: {0}")]
    AuthError(String),

    #[allow(dead_code)]
    #[error("Internal error: {0}")]
    Internal(String),
}

/// How long `seconds` is, to the minute, rounded up.
fn wait_text(seconds: i64) -> String {
    let minutes = ((seconds + 59) / 60).max(1);
    let (days, hours, minutes) = (minutes / 1440, minutes / 60 % 24, minutes % 60);
    if days > 0 {
        format!("{days} d {hours} h")
    } else if hours > 0 {
        format!("{hours} h {minutes} min")
    } else {
        format!("{minutes} min")
    }
}

fn pool_at_limit_message(
    app: &str,
    model: Option<&str>,
    retry_at: Option<i64>,
    now: i64,
) -> String {
    let app_name = if app == "codex" { "Codex" } else { "Claude" };
    let scope = model.map(|m| format!(" for {m}")).unwrap_or_default();
    let when = match retry_at {
        Some(at) => {
            let local = chrono::DateTime::from_timestamp(at, 0)
                .map(|t| {
                    t.with_timezone(&chrono::Local)
                        .format("%Y-%m-%d %H:%M %:z")
                        .to_string()
                })
                .unwrap_or_else(|| at.to_string());
            format!(
                "The first comes back below it at {local} (in {}).",
                wait_text(at - now)
            )
        }
        None => "None of them has reported when its limit resets.".to_string(),
    };
    format!(
        "Switchy sent nothing upstream: every pooled {app_name} account is at its switch-away limit{scope}. {when}"
    )
}

/// The error object Codex reads as a usage limit (`usage_limit_reached`, with
/// the reset), answering a request every pooled account is at its limit for.
/// The HTTP answer wraps it as `{"error": ...}`; a WebSocket turn gets it as
/// an error event.
pub fn pool_at_limit_codex_error(model: Option<&str>, retry_at: Option<i64>, now: i64) -> Value {
    let mut error = json!({
        "type": "usage_limit_reached",
        "message": pool_at_limit_message("codex", model, retry_at, now),
    });
    if let Some(at) = retry_at {
        error["resets_at"] = json!(at);
        error["resets_in_seconds"] = json!((at - now).max(1));
    }
    error
}

/// Switchy's own answer when every pooled account is at its limit: 429, with
/// the body each client reads as a rate or usage limit, and `Retry-After` set
/// to when the first account comes back below its limit.
fn pool_at_limit_response(
    app: &str,
    model: Option<&str>,
    retry_at: Option<i64>,
    now: i64,
) -> Response {
    let body = if app == "codex" {
        json!({ "error": pool_at_limit_codex_error(model, retry_at, now) })
    } else {
        json!({
            "type": "error",
            "error": {
                "type": "rate_limit_error",
                "message": pool_at_limit_message(app, model, retry_at, now),
            },
        })
    };
    let mut response = (StatusCode::TOO_MANY_REQUESTS, Json(body)).into_response();
    if let Some(at) = retry_at {
        response.headers_mut().insert(
            axum::http::header::RETRY_AFTER,
            axum::http::HeaderValue::from((at - now).max(1)),
        );
    }
    response
}

impl IntoResponse for ProxyError {
    fn into_response(self) -> Response {
        if let ProxyError::PoolAtLimit {
            app,
            model,
            retry_at,
        } = &self
        {
            return pool_at_limit_response(
                app,
                model.as_deref(),
                *retry_at,
                chrono::Utc::now().timestamp(),
            );
        }
        let (status, body) = match &self {
            ProxyError::UpstreamError {
                status: upstream_status,
                body: upstream_body,
            } => {
                let http_status =
                    StatusCode::from_u16(*upstream_status).unwrap_or(StatusCode::BAD_GATEWAY);

                // Parse the upstream body as JSON; if that fails, wrap it as a string
                let error_body = if let Some(body_str) = upstream_body {
                    if let Ok(json_body) = serde_json::from_str::<serde_json::Value>(body_str) {
                        // Upstream returned JSON: pass it through
                        json_body
                    } else {
                        // Upstream did not return JSON: wrap it as an error message
                        json!({
                            "error": {
                                "message": body_str,
                                "type": "upstream_error",
                            }
                        })
                    }
                } else {
                    json!({
                        "error": {
                            "message": format!("Upstream error (status {})", upstream_status),
                            "type": "upstream_error",
                        }
                    })
                };

                (http_status, error_body)
            }
            _ => {
                let (http_status, message) = match &self {
                    ProxyError::AlreadyRunning => (StatusCode::CONFLICT, self.to_string()),
                    ProxyError::NotRunning => (StatusCode::SERVICE_UNAVAILABLE, self.to_string()),
                    ProxyError::BindFailed(_) => {
                        (StatusCode::INTERNAL_SERVER_ERROR, self.to_string())
                    }
                    ProxyError::StopTimeout => {
                        (StatusCode::INTERNAL_SERVER_ERROR, self.to_string())
                    }
                    ProxyError::StopFailed(_) => {
                        (StatusCode::INTERNAL_SERVER_ERROR, self.to_string())
                    }
                    ProxyError::ForwardFailed(_) => (StatusCode::BAD_GATEWAY, self.to_string()),
                    ProxyError::NoAvailableProvider => {
                        (StatusCode::SERVICE_UNAVAILABLE, self.to_string())
                    }
                    ProxyError::AllProvidersCircuitOpen => {
                        (StatusCode::SERVICE_UNAVAILABLE, self.to_string())
                    }
                    ProxyError::NoProvidersConfigured => {
                        (StatusCode::SERVICE_UNAVAILABLE, self.to_string())
                    }
                    ProxyError::ProviderUnhealthy(_) => {
                        (StatusCode::SERVICE_UNAVAILABLE, self.to_string())
                    }
                    ProxyError::MaxRetriesExceeded => {
                        (StatusCode::SERVICE_UNAVAILABLE, self.to_string())
                    }
                    ProxyError::DatabaseError(_) => {
                        (StatusCode::INTERNAL_SERVER_ERROR, self.to_string())
                    }
                    ProxyError::ConfigError(_) => (StatusCode::BAD_REQUEST, self.to_string()),
                    ProxyError::TransformError(_) => {
                        (StatusCode::UNPROCESSABLE_ENTITY, self.to_string())
                    }
                    ProxyError::InvalidRequest(_) => (StatusCode::BAD_REQUEST, self.to_string()),
                    ProxyError::Timeout(_) => (StatusCode::GATEWAY_TIMEOUT, self.to_string()),
                    ProxyError::StreamIdleTimeout(_) => {
                        (StatusCode::GATEWAY_TIMEOUT, self.to_string())
                    }
                    ProxyError::AuthError(_) => (StatusCode::UNAUTHORIZED, self.to_string()),
                    ProxyError::Internal(_) => {
                        (StatusCode::INTERNAL_SERVER_ERROR, self.to_string())
                    }
                    ProxyError::UpstreamError { .. } | ProxyError::PoolAtLimit { .. } => {
                        unreachable!()
                    }
                };

                let error_body = json!({
                    "error": {
                        "message": message,
                        "type": "proxy_error",
                    }
                });

                (http_status, error_body)
            }
        };

        (status, Json(body)).into_response()
    }
}

/// Error category
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ErrorCategory {
    /// Retryable (network problems, 5xx)
    Retryable, // network timeout, 5xx
    /// Not retryable (4xx, authentication failure)
    NonRetryable, // auth failure, bad parameters, 4xx
    #[allow(dead_code)]
    ClientAbort, // client aborted
}

/// Whether an error is retryable
#[allow(dead_code)]
pub fn categorize_error(error: &reqwest::Error) -> ErrorCategory {
    if error.is_timeout() || error.is_connect() {
        return ErrorCategory::Retryable;
    }

    if let Some(status) = error.status() {
        if status.is_server_error() {
            ErrorCategory::Retryable
        } else if status.is_client_error() {
            ErrorCategory::NonRetryable
        } else {
            ErrorCategory::Retryable
        }
    } else {
        ErrorCategory::Retryable
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    async fn read(response: Response) -> (StatusCode, Option<String>, Value) {
        let status = response.status();
        let retry_after = response
            .headers()
            .get(axum::http::header::RETRY_AFTER)
            .map(|v| v.to_str().unwrap().to_string());
        let body = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap();
        (status, retry_after, serde_json::from_slice(&body).unwrap())
    }

    #[tokio::test]
    async fn every_account_at_its_limit_is_answered_as_each_client_reads_a_usage_limit() {
        let now = 1_900_000_000;

        let (status, retry_after, body) = read(pool_at_limit_response(
            "claude",
            Some("claude-fable-5-1"),
            Some(now + 3_900),
            now,
        ))
        .await;
        assert_eq!(status, StatusCode::TOO_MANY_REQUESTS);
        assert_eq!(retry_after.as_deref(), Some("3900"));
        assert_eq!(body["type"], "error");
        assert_eq!(body["error"]["type"], "rate_limit_error");
        let message = body["error"]["message"].as_str().unwrap();
        assert!(
            message.contains(
                "every pooled Claude account is at its switch-away limit for claude-fable-5-1"
            ),
            "{message}"
        );
        assert!(message.contains("(in 1 h 5 min)"), "{message}");

        let reset = now + 2 * 86_400 + 60;
        let (status, retry_after, body) =
            read(pool_at_limit_response("codex", None, Some(reset), now)).await;
        assert_eq!(status, StatusCode::TOO_MANY_REQUESTS);
        assert_eq!(retry_after.as_deref(), Some("172860"));
        assert_eq!(body["error"]["type"], "usage_limit_reached");
        assert_eq!(body["error"]["resets_at"], reset);
        assert_eq!(body["error"]["resets_in_seconds"], 172_860);
        assert!(body["error"]["message"]
            .as_str()
            .unwrap()
            .contains("every pooled Codex account is at its switch-away limit. The first comes back below it at"));
        assert!(super::super::codex_pool::is_usage_limit_refusal(
            429,
            Some(&body.to_string())
        ));

        // With no reset known there is no Retry-After and no reset to name.
        let (_, retry_after, body) = read(pool_at_limit_response("codex", None, None, now)).await;
        assert_eq!(retry_after, None);
        assert!(body["error"].get("resets_at").is_none());
        assert!(super::super::codex_pool::is_usage_limit_refusal(
            429,
            Some(&body.to_string())
        ));

        let error = ProxyError::PoolAtLimit {
            app: "claude",
            model: None,
            retry_at: None,
        };
        assert_eq!(
            super::super::error_mapper::map_proxy_error_to_status(&error),
            429
        );
        assert_eq!(
            error.into_response().status(),
            StatusCode::TOO_MANY_REQUESTS
        );
    }
}
