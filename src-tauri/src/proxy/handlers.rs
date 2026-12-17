//! Request handlers
//!
//! Handles HTTP requests for each API endpoint
//!
//! Structure:
//! - Shared logic lives in the `handler_context` and `response_processor` modules
//! - Each handler keeps only its own specific logic
//! - Claude's format-conversion logic stays in this file (fallback for the legacy OpenRouter endpoint)

use super::{
    error_mapper::{get_error_message, map_proxy_error_to_status},
    handler_config::{
        CLAUDE_PARSER_CONFIG, CODEX_PARSER_CONFIG, GEMINI_PARSER_CONFIG, OPENAI_PARSER_CONFIG,
    },
    handler_context::RequestContext,
    providers::{
        get_adapter, get_claude_api_format, streaming::create_anthropic_sse_stream,
        streaming_responses::create_anthropic_sse_stream_from_responses, transform,
        transform_responses,
    },
    response_processor::{
        create_logged_passthrough_stream, process_response, read_decoded_body,
        strip_entity_headers_for_rebuilt_body, SseUsageCollector,
    },
    server::ProxyState,
    types::*,
    usage::parser::TokenUsage,
    ProxyError,
};
use crate::app_config::AppType;
use axum::{extract::State, http::StatusCode, response::IntoResponse, Json};
use bytes::Bytes;
use http_body_util::BodyExt;
use serde_json::{json, Value};

// ============================================================================
// Health check and status (simple endpoints)
// ============================================================================

/// Health check
pub async fn health_check() -> (StatusCode, Json<Value>) {
    (
        StatusCode::OK,
        Json(json!({
            "status": "healthy",
            "timestamp": chrono::Utc::now().to_rfc3339(),
        })),
    )
}

/// Service status
pub async fn get_status(State(state): State<ProxyState>) -> Result<Json<ProxyStatus>, ProxyError> {
    let status = state.status.read().await.clone();
    Ok(Json(status))
}

// ============================================================================
// Claude API handler (includes format conversion)
// ============================================================================

/// Handles /v1/messages requests (Claude API)
///
/// The Claude handler has its own format-conversion logic:
/// - previously used for OpenRouter's OpenAI Chat Completions-compatible endpoint (Anthropic <-> OpenAI conversion)
/// - OpenRouter now offers a Claude Code-compatible endpoint, so the conversion is off by default (the logic is kept as a fallback)
pub async fn handle_messages(
    State(state): State<ProxyState>,
    request: axum::extract::Request,
) -> Result<axum::response::Response, ProxyError> {
    let (parts, body) = request.into_parts();
    let uri = parts.uri;
    let headers = parts.headers;
    let extensions = parts.extensions;
    let body_bytes = body
        .collect()
        .await
        .map_err(|e| ProxyError::Internal(format!("Failed to read request body: {e}")))?
        .to_bytes();
    let body: Value = serde_json::from_slice(&body_bytes)
        .map_err(|e| ProxyError::Internal(format!("Failed to parse request body: {e}")))?;

    let mut ctx = RequestContext::new(
        &state,
        &body,
        &headers,
        &extensions,
        AppType::Claude,
        "Claude",
        "claude",
    )
    .await?;

    let endpoint = uri
        .path_and_query()
        .map(|path_and_query| path_and_query.as_str())
        .unwrap_or(uri.path());

    let is_stream = body
        .get("stream")
        .and_then(|s| s.as_bool())
        .unwrap_or(false);

    // Forward the request
    let forwarder = ctx.create_forwarder(&state);
    let result = match forwarder
        .forward_with_retry(
            &AppType::Claude,
            endpoint,
            body.clone(),
            headers,
            extensions,
            ctx.get_providers(),
        )
        .await
    {
        Ok(result) => result,
        Err(mut err) => {
            if let Some(provider) = err.provider.take() {
                ctx.provider = provider;
            }
            log_forward_error(&state, &ctx, is_stream, &err.error);
            return Err(err.error);
        }
    };

    ctx.provider = result.provider;
    let api_format = result
        .claude_api_format
        .as_deref()
        .unwrap_or_else(|| get_claude_api_format(&ctx.provider))
        .to_string();
    let response = result.response;

    // Check whether format conversion is needed (OpenRouter and other relays)
    let adapter = get_adapter(&AppType::Claude);
    let needs_transform = adapter.needs_transform(&ctx.provider);

    // Claude only: format conversion
    if needs_transform {
        return handle_claude_transform(response, &ctx, &state, &body, is_stream, &api_format)
            .await;
    }

    // Shared response handling (passthrough)
    process_response(response, &ctx, &state, &CLAUDE_PARSER_CONFIG).await
}

/// Claude format conversion (Claude only)
///
/// Converts from both OpenAI Chat Completions and Responses API formats
async fn handle_claude_transform(
    response: super::hyper_client::ProxyResponse,
    ctx: &RequestContext,
    state: &ProxyState,
    _original_body: &Value,
    is_stream: bool,
    api_format: &str,
) -> Result<axum::response::Response, ProxyError> {
    let status = response.status();

    if is_stream {
        // Pick the streaming converter by api_format
        let stream = response.bytes_stream();
        let sse_stream: Box<
            dyn futures::Stream<Item = Result<Bytes, std::io::Error>> + Send + Unpin,
        > = if api_format == "openai_responses" {
            Box::new(Box::pin(create_anthropic_sse_stream_from_responses(stream)))
        } else {
            Box::new(Box::pin(create_anthropic_sse_stream(stream)))
        };

        // Create the usage collector
        let usage_collector = {
            let state = state.clone();
            let provider_id = ctx.provider.id.clone();
            let model = ctx.request_model.clone();
            let status_code = status.as_u16();
            let start_time = ctx.start_time;

            SseUsageCollector::new(start_time, move |events, first_token_ms| {
                if let Some(usage) = TokenUsage::from_claude_stream_events(&events) {
                    let latency_ms = start_time.elapsed().as_millis() as u64;
                    let state = state.clone();
                    let provider_id = provider_id.clone();
                    let model = model.clone();

                    tokio::spawn(async move {
                        log_usage(
                            &state,
                            &provider_id,
                            "claude",
                            &model,
                            &model,
                            usage,
                            latency_ms,
                            first_token_ms,
                            true,
                            status_code,
                        )
                        .await;
                    });
                } else {
                    log::debug!("[Claude] OpenRouter streamed response has no usage stats; skipping usage record");
                }
            })
        };

        // Streaming timeout configuration
        let timeout_config = ctx.streaming_timeout_config();

        let logged_stream = create_logged_passthrough_stream(
            sse_stream,
            "Claude/OpenRouter",
            Some(usage_collector),
            timeout_config,
        );

        let mut headers = axum::http::HeaderMap::new();
        headers.insert(
            "Content-Type",
            axum::http::HeaderValue::from_static("text/event-stream"),
        );
        headers.insert(
            "Cache-Control",
            axum::http::HeaderValue::from_static("no-cache"),
        );
        headers.insert(
            "Connection",
            axum::http::HeaderValue::from_static("keep-alive"),
        );

        let body = axum::body::Body::from_stream(logged_stream);
        return Ok((headers, body).into_response());
    }

    // Non-streaming response conversion (OpenAI/Responses -> Anthropic)
    let body_timeout =
        if ctx.app_config.auto_failover_enabled && ctx.app_config.non_streaming_timeout > 0 {
            std::time::Duration::from_secs(ctx.app_config.non_streaming_timeout as u64)
        } else {
            std::time::Duration::ZERO
        };
    let (mut response_headers, _status, body_bytes) =
        read_decoded_body(response, ctx.tag, body_timeout).await?;

    let body_str = String::from_utf8_lossy(&body_bytes);

    let upstream_response: Value = serde_json::from_slice(&body_bytes).map_err(|e| {
        log::error!("[Claude] Failed to parse upstream response: {e}, body: {body_str}");
        ProxyError::TransformError(format!("Failed to parse upstream response: {e}"))
    })?;

    // Pick the non-streaming converter by api_format
    let anthropic_response = if api_format == "openai_responses" {
        transform_responses::responses_to_anthropic(upstream_response)
    } else {
        transform::openai_to_anthropic(upstream_response)
    }
    .map_err(|e| {
        log::error!("[Claude] Failed to convert response: {e}");
        e
    })?;

    // Record usage
    if let Some(usage) = TokenUsage::from_claude_response(&anthropic_response) {
        let model = anthropic_response
            .get("model")
            .and_then(|m| m.as_str())
            .unwrap_or("unknown");
        let latency_ms = ctx.latency_ms();

        let request_model = ctx.request_model.clone();
        tokio::spawn({
            let state = state.clone();
            let provider_id = ctx.provider.id.clone();
            let model = model.to_string();
            async move {
                log_usage(
                    &state,
                    &provider_id,
                    "claude",
                    &model,
                    &request_model,
                    usage,
                    latency_ms,
                    None,
                    false,
                    status.as_u16(),
                )
                .await;
            }
        });
    }

    // Build the response
    let mut builder = axum::response::Response::builder().status(status);
    strip_entity_headers_for_rebuilt_body(&mut response_headers);

    for (key, value) in response_headers.iter() {
        builder = builder.header(key, value);
    }

    builder = builder.header("content-type", "application/json");

    let response_body = serde_json::to_vec(&anthropic_response).map_err(|e| {
        log::error!("[Claude] Failed to serialize response: {e}");
        ProxyError::TransformError(format!("Failed to serialize response: {e}"))
    })?;

    let body = axum::body::Body::from(response_body);
    builder.body(body).map_err(|e| {
        log::error!("[Claude] Failed to build response: {e}");
        ProxyError::Internal(format!("Failed to build response: {e}"))
    })
}

fn endpoint_with_query(uri: &axum::http::Uri, endpoint: &str) -> String {
    match uri.query() {
        Some(query) => format!("{endpoint}?{query}"),
        None => endpoint.to_string(),
    }
}

// ============================================================================
// Codex API handlers
// ============================================================================

/// Handles /v1/chat/completions requests (OpenAI Chat Completions API - Codex CLI)
pub async fn handle_chat_completions(
    State(state): State<ProxyState>,
    request: axum::extract::Request,
) -> Result<axum::response::Response, ProxyError> {
    let (parts, req_body) = request.into_parts();
    let uri = parts.uri;
    let headers = parts.headers;
    let extensions = parts.extensions;
    let body_bytes = req_body
        .collect()
        .await
        .map_err(|e| ProxyError::Internal(format!("Failed to read request body: {e}")))?
        .to_bytes();
    let body: Value = serde_json::from_slice(&body_bytes)
        .map_err(|e| ProxyError::Internal(format!("Failed to parse request body: {e}")))?;

    let mut ctx = RequestContext::new(
        &state,
        &body,
        &headers,
        &extensions,
        AppType::Codex,
        "Codex",
        "codex",
    )
    .await?;
    let endpoint = endpoint_with_query(&uri, "/chat/completions");

    let is_stream = body
        .get("stream")
        .and_then(|v| v.as_bool())
        .unwrap_or(false);

    let forwarder = ctx.create_forwarder(&state);
    let result = match forwarder
        .forward_with_retry(
            &AppType::Codex,
            &endpoint,
            body,
            headers,
            extensions,
            ctx.get_providers(),
        )
        .await
    {
        Ok(result) => result,
        Err(mut err) => {
            if let Some(provider) = err.provider.take() {
                ctx.provider = provider;
            }
            log_forward_error(&state, &ctx, is_stream, &err.error);
            return Err(err.error);
        }
    };

    ctx.provider = result.provider;
    let response = result.response;

    process_response(response, &ctx, &state, &OPENAI_PARSER_CONFIG).await
}

/// Handles /v1/responses requests (OpenAI Responses API - Codex CLI passthrough)
pub async fn handle_responses(
    State(state): State<ProxyState>,
    request: axum::extract::Request,
) -> Result<axum::response::Response, ProxyError> {
    let (parts, req_body) = request.into_parts();
    let uri = parts.uri;
    let headers = parts.headers;
    let extensions = parts.extensions;
    let body_bytes = req_body
        .collect()
        .await
        .map_err(|e| ProxyError::Internal(format!("Failed to read request body: {e}")))?
        .to_bytes();
    let body_bytes = decode_request_body(&headers, body_bytes)?;
    let body: Value = serde_json::from_slice(&body_bytes)
        .map_err(|e| ProxyError::Internal(format!("Failed to parse request body: {e}")))?;

    let mut ctx = RequestContext::new(
        &state,
        &body,
        &headers,
        &extensions,
        AppType::Codex,
        "Codex",
        "codex",
    )
    .await?;
    let endpoint = endpoint_with_query(&uri, "/responses");

    let is_stream = body
        .get("stream")
        .and_then(|v| v.as_bool())
        .unwrap_or(false);

    let forwarder = ctx.create_forwarder(&state);
    let result = match forwarder
        .forward_with_retry(
            &AppType::Codex,
            &endpoint,
            body,
            headers,
            extensions,
            ctx.get_providers(),
        )
        .await
    {
        Ok(result) => result,
        Err(mut err) => {
            if let Some(provider) = err.provider.take() {
                ctx.provider = provider;
            }
            log_forward_error(&state, &ctx, is_stream, &err.error);
            return Err(err.error);
        }
    };

    ctx.provider = result.provider;
    let response = result.response;

    process_response(response, &ctx, &state, &CODEX_PARSER_CONFIG).await
}

/// Handles /v1/responses/compact requests (OpenAI Responses Compact API - Codex CLI passthrough)
pub async fn handle_responses_compact(
    State(state): State<ProxyState>,
    request: axum::extract::Request,
) -> Result<axum::response::Response, ProxyError> {
    let (parts, req_body) = request.into_parts();
    let uri = parts.uri;
    let headers = parts.headers;
    let extensions = parts.extensions;
    let body_bytes = req_body
        .collect()
        .await
        .map_err(|e| ProxyError::Internal(format!("Failed to read request body: {e}")))?
        .to_bytes();
    let body_bytes = decode_request_body(&headers, body_bytes)?;
    let body: Value = serde_json::from_slice(&body_bytes)
        .map_err(|e| ProxyError::Internal(format!("Failed to parse request body: {e}")))?;

    let mut ctx = RequestContext::new(
        &state,
        &body,
        &headers,
        &extensions,
        AppType::Codex,
        "Codex",
        "codex",
    )
    .await?;
    let endpoint = endpoint_with_query(&uri, "/responses/compact");

    let is_stream = body
        .get("stream")
        .and_then(|v| v.as_bool())
        .unwrap_or(false);

    let forwarder = ctx.create_forwarder(&state);
    let result = match forwarder
        .forward_with_retry(
            &AppType::Codex,
            &endpoint,
            body,
            headers,
            extensions,
            ctx.get_providers(),
        )
        .await
    {
        Ok(result) => result,
        Err(mut err) => {
            if let Some(provider) = err.provider.take() {
                ctx.provider = provider;
            }
            log_forward_error(&state, &ctx, is_stream, &err.error);
            return Err(err.error);
        }
    };

    ctx.provider = result.provider;
    let response = result.response;

    process_response(response, &ctx, &state, &CODEX_PARSER_CONFIG).await
}

/// Codex compresses request bodies with zstd when it talks to the ChatGPT
/// backend through its built-in provider. The proxy works on the JSON.
fn decode_request_body(headers: &axum::http::HeaderMap, body: Bytes) -> Result<Bytes, ProxyError> {
    let encoding = headers
        .get(axum::http::header::CONTENT_ENCODING)
        .and_then(|v| v.to_str().ok())
        .map(|v| v.trim().to_ascii_lowercase())
        .unwrap_or_default();
    match encoding.as_str() {
        "" | "identity" => Ok(body),
        "zstd" => zstd::stream::decode_all(body.as_ref())
            .map(Bytes::from)
            .map_err(|e| ProxyError::Internal(format!("Failed to decompress request body: {e}"))),
        other => Err(ProxyError::Internal(format!(
            "Unsupported request Content-Encoding: {other}"
        ))),
    }
}

/// Requests Codex makes against the ChatGPT backend besides the model call
/// itself: the model list (GET) and the built-in image tool (POST
/// `images/generations`, `images/edits`). Served with the selected account's login.
pub async fn handle_codex_backend(
    State(state): State<ProxyState>,
    axum::extract::Path(path): axum::extract::Path<String>,
    request: axum::extract::Request,
) -> Result<axum::response::Response, ProxyError> {
    let providers = state
        .provider_router
        .select_providers("codex", None)
        .await
        .map_err(|e| ProxyError::Internal(e.to_string()))?;
    let provider = providers
        .into_iter()
        .next()
        .ok_or(ProxyError::NoAvailableProvider)?;

    let adapter = get_adapter(&AppType::Codex);
    let base_url = adapter.extract_base_url(&provider)?;
    let mut url = format!("{}/{}", base_url.trim_end_matches('/'), path);
    if let Some(query) = request.uri().query() {
        url.push('?');
        url.push_str(query);
    }

    let (parts, body) = request.into_parts();
    let body = body
        .collect()
        .await
        .map_err(|e| ProxyError::Internal(format!("Failed to read request body: {e}")))?
        .to_bytes();
    // Image generation runs for minutes; a model-list GET does not.
    let timeout_secs = if parts.method == axum::http::Method::GET {
        60
    } else {
        600
    };

    let proxy_config = provider.meta.as_ref().and_then(|m| m.proxy_config.as_ref());
    let mut upstream = super::http_client::get_for_provider(proxy_config)
        .map_err(ProxyError::ForwardFailed)?
        .request(parts.method.clone(), &url)
        .body(body);
    for (name, value) in parts.headers.iter() {
        if matches!(
            name.as_str(),
            "host"
                | "authorization"
                | "chatgpt-account-id"
                | "accept-encoding"
                | "connection"
                | "content-length"
        ) {
            continue;
        }
        upstream = upstream.header(name, value);
    }
    if super::codex_pool::is_chatgpt_provider(&provider) {
        super::account_pool::ensure_exit_allowed(
            &state.db,
            &provider,
            super::codex_pool::EXIT_TRACE_URL,
        )
        .await?;
        let credentials = super::codex_pool::credentials_for(&state.db, &provider, false).await?;
        upstream = upstream.bearer_auth(credentials.access_token);
        if let Some(account_id) = credentials.account_id {
            upstream = upstream.header("chatgpt-account-id", account_id);
        }
    } else if let Some(auth) = adapter.extract_auth(&provider) {
        upstream = upstream.bearer_auth(auth.api_key);
    }

    let response = upstream
        .timeout(std::time::Duration::from_secs(timeout_secs))
        .send()
        .await
        .map_err(|e| ProxyError::ForwardFailed(e.to_string()))?;
    let status = response.status();
    let content_type = response
        .headers()
        .get(axum::http::header::CONTENT_TYPE)
        .cloned();
    let body = response
        .bytes()
        .await
        .map_err(|e| ProxyError::ForwardFailed(e.to_string()))?;

    let mut builder = axum::response::Response::builder().status(status);
    if let Some(content_type) = content_type {
        builder = builder.header(axum::http::header::CONTENT_TYPE, content_type);
    }
    builder
        .body(axum::body::Body::from(body))
        .map_err(|e| ProxyError::Internal(e.to_string()))
}

/// Everything else Claude Code sends to `ANTHROPIC_BASE_URL` while an Official
/// account is served through the proxy. Token counting is inference and gets
/// the selected account's login; the rest — `/api/oauth/*` (profile, file
/// transfer) and `/v1/code/*` — is the client's own identity plane and keeps
/// the login Claude Code sent, so it never learns another account's identity.
/// Outside that mode this stays the 404 it always was.
pub async fn handle_claude_passthrough(
    State(state): State<ProxyState>,
    request: axum::extract::Request,
) -> Result<axum::response::Response, ProxyError> {
    let path = request.uri().path().to_string();
    // Claude Code's telemetry names the device and session it was sent from;
    // it is answered here and goes no further.
    if path == "/api/event_logging/batch" {
        return Ok((StatusCode::OK, "{}").into_response());
    }
    let claude_path = path.starts_with("/api/")
        || path.starts_with("/v1/code/")
        || path.starts_with("/v1/messages/");
    if !claude_path {
        return Ok((StatusCode::NOT_FOUND, "Not Found").into_response());
    }

    // A card's address, or a card's key, is served by that card alone.
    let pinned = request
        .extensions()
        .get::<super::credential_route::PinnedCard>()
        .filter(|pin| pin.app == "claude")
        .map(|pin| pin.id.clone());
    let provider = match pinned {
        Some(id) => state
            .db
            .get_provider_by_id(&id, "claude")
            .map_err(|e| ProxyError::DatabaseError(e.to_string()))?,
        None => state
            .provider_router
            .select_providers("claude", None)
            .await
            .map_err(|e| ProxyError::Internal(e.to_string()))?
            .into_iter()
            .next(),
    };
    let Some(provider) = provider else {
        return Ok((StatusCode::NOT_FOUND, "Not Found").into_response());
    };
    if !super::providers::ClaudeAdapter::serves_captured_login(&provider) {
        return Ok((StatusCode::NOT_FOUND, "Not Found").into_response());
    }

    super::account_pool::ensure_exit_allowed(
        &state.db,
        &provider,
        super::claude_pool::EXIT_TRACE_URL,
    )
    .await?;

    let presents_pool_login = path.starts_with("/v1/messages/");
    let mut url = format!("{}{path}", super::claude_pool::ANTHROPIC_BASE_URL);
    if let Some(query) = request.uri().query() {
        url.push('?');
        url.push_str(query);
    }

    let (parts, body) = request.into_parts();
    let body_bytes = body
        .collect()
        .await
        .map_err(|e| ProxyError::Internal(format!("Failed to read request body: {e}")))?
        .to_bytes();

    let proxy_config = provider.meta.as_ref().and_then(|m| m.proxy_config.as_ref());
    let mut upstream = super::http_client::get_for_provider(proxy_config)
        .map_err(ProxyError::ForwardFailed)?
        .request(parts.method.clone(), &url)
        .body(body_bytes);
    for (name, value) in &parts.headers {
        if matches!(
            name.as_str(),
            "host" | "content-length" | "accept-encoding" | "connection" | "transfer-encoding"
        ) || (presents_pool_login && name.as_str() == "authorization")
        {
            continue;
        }
        upstream = upstream.header(name, value);
    }
    if presents_pool_login {
        let token = super::claude_pool::access_token_for(&provider, false).await?;
        upstream = upstream.bearer_auth(token);
    }

    let response = upstream
        .timeout(std::time::Duration::from_secs(120))
        .send()
        .await
        .map_err(|e| ProxyError::ForwardFailed(e.to_string()))?;
    if presents_pool_login {
        super::claude_pool::record_quota(&provider.id, None, response.headers());
    }

    let mut builder = axum::response::Response::builder().status(response.status());
    for (name, value) in response.headers() {
        if matches!(
            name.as_str(),
            "content-length" | "transfer-encoding" | "connection" | "content-encoding"
        ) {
            continue;
        }
        builder = builder.header(name, value);
    }
    let body = axum::body::Body::from_stream(response.bytes_stream());
    builder
        .body(body)
        .map_err(|e| ProxyError::Internal(e.to_string()))
}

// ============================================================================
// Gemini API handler
// ============================================================================

/// Handles Gemini API requests (passthrough, including query parameters)
pub async fn handle_gemini(
    State(state): State<ProxyState>,
    uri: axum::http::Uri,
    request: axum::extract::Request,
) -> Result<axum::response::Response, ProxyError> {
    let (parts, req_body) = request.into_parts();
    let headers = parts.headers;
    let extensions = parts.extensions;
    let body_bytes = req_body
        .collect()
        .await
        .map_err(|e| ProxyError::Internal(format!("Failed to read request body: {e}")))?
        .to_bytes();
    let body: Value = serde_json::from_slice(&body_bytes)
        .map_err(|e| ProxyError::Internal(format!("Failed to parse request body: {e}")))?;

    // Gemini carries the model name in the URI
    let mut ctx = RequestContext::new(
        &state,
        &body,
        &headers,
        &extensions,
        AppType::Gemini,
        "Gemini",
        "gemini",
    )
    .await?
    .with_model_from_uri(&uri);

    // Extract the full path and query parameters
    let endpoint = uri
        .path_and_query()
        .map(|pq| pq.as_str())
        .unwrap_or(uri.path());

    let is_stream = body
        .get("stream")
        .and_then(|v| v.as_bool())
        .unwrap_or(false);

    let forwarder = ctx.create_forwarder(&state);
    let result = match forwarder
        .forward_with_retry(
            &AppType::Gemini,
            endpoint,
            body,
            headers,
            extensions,
            ctx.get_providers(),
        )
        .await
    {
        Ok(result) => result,
        Err(mut err) => {
            if let Some(provider) = err.provider.take() {
                ctx.provider = provider;
            }
            log_forward_error(&state, &ctx, is_stream, &err.error);
            return Err(err.error);
        }
    };

    ctx.provider = result.provider;
    let response = result.response;

    process_response(response, &ctx, &state, &GEMINI_PARSER_CONFIG).await
}

// ============================================================================
// Usage logging (kept for the Claude conversion logic)
// ============================================================================

fn log_forward_error(
    state: &ProxyState,
    ctx: &RequestContext,
    is_streaming: bool,
    error: &ProxyError,
) {
    use super::usage::logger::UsageLogger;

    let logger = UsageLogger::new(&state.db);
    let status_code = map_proxy_error_to_status(error);
    let error_message = get_error_message(error);
    let request_id = uuid::Uuid::new_v4().to_string();

    if let Err(e) = logger.log_error_with_context(
        request_id,
        ctx.provider.id.clone(),
        ctx.app_type_str.to_string(),
        ctx.request_model.clone(),
        status_code,
        error_message,
        ctx.latency_ms(),
        is_streaming,
        Some(ctx.session_id.clone()),
        None,
    ) {
        log::warn!("Failed to log failed request: {e}");
    }
}

/// Records request usage
#[allow(clippy::too_many_arguments)]
async fn log_usage(
    state: &ProxyState,
    provider_id: &str,
    app_type: &str,
    model: &str,
    request_model: &str,
    usage: TokenUsage,
    latency_ms: u64,
    first_token_ms: Option<u64>,
    is_streaming: bool,
    status_code: u16,
) {
    use super::usage::logger::UsageLogger;

    let logger = UsageLogger::new(&state.db);

    let (multiplier, pricing_model_source) =
        logger.resolve_pricing_config(provider_id, app_type).await;
    let pricing_model = if pricing_model_source == "request" {
        request_model
    } else {
        model
    };

    let request_id = uuid::Uuid::new_v4().to_string();

    if let Err(e) = logger.log_with_calculation(
        request_id,
        provider_id.to_string(),
        app_type.to_string(),
        model.to_string(),
        request_model.to_string(),
        pricing_model.to_string(),
        usage,
        multiplier,
        latency_ms,
        first_token_ms,
        status_code,
        None,
        None, // provider_type
        is_streaming,
    ) {
        log::warn!("[USG-001] Failed to record usage: {e}");
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::database::Database;
    use crate::provider::Provider;
    use crate::proxy::account_pool::{record_windows, AccountPoolConfig, QuotaWindow};
    use crate::proxy::failover_switch::FailoverSwitchManager;
    use crate::proxy::provider_router::ProviderRouter;
    use std::collections::HashMap;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::Arc;
    use tokio::sync::RwLock;

    /// A home folder of its own for the test, put back when it ends.
    struct TestHome {
        #[allow(dead_code)]
        dir: tempfile::TempDir,
        saved: Vec<(&'static str, Option<String>)>,
    }

    impl TestHome {
        fn new() -> Self {
            let dir = tempfile::TempDir::new().expect("temp home");
            let saved = ["HOME", "USERPROFILE", "SWITCHY_TEST_HOME"]
                .into_iter()
                .map(|key| {
                    let old = std::env::var(key).ok();
                    std::env::set_var(key, dir.path());
                    (key, old)
                })
                .collect();
            crate::settings::reload_settings().expect("reload settings");
            Self { dir, saved }
        }
    }

    impl Drop for TestHome {
        fn drop(&mut self) {
            for (key, old) in &self.saved {
                match old {
                    Some(value) => std::env::set_var(key, value),
                    None => std::env::remove_var(key),
                }
            }
            let _ = crate::settings::reload_settings();
        }
    }

    fn week(id: &str, used: f64, reset: i64) {
        record_windows(
            id,
            None,
            vec![QuotaWindow {
                limit_name: None,
                window_minutes: 10080,
                used_percent: used,
                reset_at: Some(reset),
            }],
        );
    }

    // With every pooled account at its 99% limit the request used to go out.
    // Switchy now answers it and sends nothing.
    #[tokio::test]
    #[serial_test::serial]
    async fn a_claude_request_with_every_pooled_account_at_its_limit_never_reaches_upstream() {
        let _home = TestHome::new();
        let hits = Arc::new(AtomicUsize::new(0));
        let counter = hits.clone();
        let upstream = axum::Router::new().fallback(axum::routing::post(move || {
            let counter = counter.clone();
            async move {
                counter.fetch_add(1, Ordering::SeqCst);
                Json(json!({
                    "id": "msg",
                    "type": "message",
                    "role": "assistant",
                    "model": "e2e-model",
                    "content": [],
                    "usage": { "input_tokens": 1, "output_tokens": 1 }
                }))
            }
        }));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let server = tokio::spawn(async move {
            axum::serve(listener, upstream).await.unwrap();
        });

        let db = Arc::new(Database::memory().unwrap());
        for id in ["e2e-limit-a", "e2e-limit-b"] {
            db.save_provider(
                "claude",
                &Provider::with_id(
                    id.into(),
                    id.into(),
                    json!({ "env": { "ANTHROPIC_BASE_URL": url, "ANTHROPIC_AUTH_TOKEN": "test" } }),
                    None,
                ),
            )
            .unwrap();
            db.add_to_failover_queue("claude", id).unwrap();
        }
        let mut config = db.get_proxy_config_for_app("claude").await.unwrap();
        config.auto_failover_enabled = true;
        db.update_proxy_config_for_app(config).await.unwrap();
        db.set_account_pool_config(&AccountPoolConfig {
            enabled: true,
            threshold_percent: 98,
            blocked_exit_countries: Vec::new(),
            ..Default::default()
        })
        .unwrap();
        let now = chrono::Utc::now().timestamp();
        week("e2e-limit-a", 99.0, now + 7_200);
        week("e2e-limit-b", 99.0, now + 3_600);

        let state = ProxyState {
            db: db.clone(),
            config: Arc::new(RwLock::new(ProxyConfig::default())),
            status: Arc::new(RwLock::new(ProxyStatus::default())),
            start_time: Arc::new(RwLock::new(None)),
            current_providers: Arc::new(RwLock::new(HashMap::new())),
            provider_router: Arc::new(ProviderRouter::new(db.clone())),
            app_handle: None,
            failover_manager: Arc::new(FailoverSwitchManager::new(db.clone())),
        };
        let request = || {
            axum::http::Request::builder()
                .method("POST")
                .uri("/v1/messages")
                .header("content-type", "application/json")
                .body(axum::body::Body::from(
                    json!({
                        "model": "e2e-model",
                        "max_tokens": 1,
                        "messages": [{ "role": "user", "content": "hi" }]
                    })
                    .to_string(),
                ))
                .unwrap()
        };

        let refused = handle_messages(State(state.clone()), request())
            .await
            .err()
            .expect("answered by Switchy")
            .into_response();
        assert_eq!(refused.status(), StatusCode::TOO_MANY_REQUESTS);
        let retry_after: i64 = refused
            .headers()
            .get(axum::http::header::RETRY_AFTER)
            .expect("Retry-After")
            .to_str()
            .unwrap()
            .parse()
            .unwrap();
        assert!(
            (3_590..=3_600).contains(&retry_after),
            "Retry-After {retry_after}"
        );
        assert_eq!(hits.load(Ordering::SeqCst), 0, "nothing went upstream");

        // The next week of one account begins: it serves, alone.
        week("e2e-limit-b", 1.0, now + 8 * 86_400);
        let served = handle_messages(State(state.clone()), request())
            .await
            .ok()
            .expect("served");
        server.abort();
        assert_eq!(served.status(), StatusCode::OK);
        assert_eq!(hits.load(Ordering::SeqCst), 1);
        assert_eq!(
            state
                .current_providers
                .read()
                .await
                .get("claude")
                .map(|(id, _)| id.clone()),
            Some("e2e-limit-b".to_string())
        );
    }

    /// A local relay answering every POST with `answer` (counted in `hits`),
    /// and `/v1/usage` with what `balance` gives, as sub2api does.
    async fn relay(
        answer: impl Fn() -> (StatusCode, Value) + Clone + Send + Sync + 'static,
        balance: impl Fn() -> f64 + Clone + Send + Sync + 'static,
        hits: Arc<AtomicUsize>,
    ) -> (String, tokio::task::JoinHandle<()>) {
        let usage = move || {
            let balance = balance.clone();
            async move { Json(json!({ "balance": balance(), "isValid": true })) }
        };
        let app = axum::Router::new()
            .route("/v1/usage", axum::routing::get(usage))
            .fallback(axum::routing::post(move || {
                let answer = answer.clone();
                let hits = hits.clone();
                async move {
                    hits.fetch_add(1, Ordering::SeqCst);
                    let (status, body) = answer();
                    (status, Json(body))
                }
            }));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let server = tokio::spawn(async move {
            axum::serve(listener, app).await.unwrap();
        });
        (url, server)
    }

    // A relay card out of balance answers every Claude request 403
    // "insufficient balance", and Claude used to stay on it. Out of balance,
    // a card is at its limit until its balance is back.
    #[tokio::test]
    #[serial_test::serial]
    async fn a_relay_out_of_balance_is_passed_over_until_its_balance_is_back() {
        use crate::proxy::account_pool::{held_for_balance, is_spent};
        use std::sync::atomic::AtomicBool;
        let _home = TestHome::new();
        let message = || {
            json!({
                "id": "msg",
                "type": "message",
                "role": "assistant",
                "model": "e2e-model",
                "content": [],
                "usage": { "input_tokens": 1, "output_tokens": 1 }
            })
        };
        let topped_up = Arc::new(AtomicBool::new(false));
        let (broke_hits, funded_hits) =
            (Arc::new(AtomicUsize::new(0)), Arc::new(AtomicUsize::new(0)));
        let (flag, also_flag) = (topped_up.clone(), topped_up.clone());
        let (broke_url, broke_server) = relay(
            move || {
                if flag.load(Ordering::SeqCst) {
                    (StatusCode::OK, message())
                } else {
                    (
                        StatusCode::FORBIDDEN,
                        json!({"error":{"message":"insufficient balance","type":"billing_error"},"type":"error"}),
                    )
                }
            },
            move || if also_flag.load(Ordering::SeqCst) { 30.0 } else { -0.32 },
            broke_hits.clone(),
        )
        .await;
        let (funded_url, funded_server) = relay(
            move || (StatusCode::OK, message()),
            || 50.0,
            funded_hits.clone(),
        )
        .await;

        let db = Arc::new(Database::memory().unwrap());
        for (id, url) in [
            ("e2e-broke-relay", &broke_url),
            ("e2e-funded-relay", &funded_url),
        ] {
            db.save_provider(
                "claude",
                &Provider::with_id(
                    id.into(),
                    id.into(),
                    json!({ "env": { "ANTHROPIC_BASE_URL": url, "ANTHROPIC_AUTH_TOKEN": "test" } }),
                    None,
                ),
            )
            .unwrap();
            db.add_to_failover_queue("claude", id).unwrap();
        }
        crate::settings::set_current_provider(&AppType::Claude, Some("e2e-broke-relay")).unwrap();
        let mut config = db.get_proxy_config_for_app("claude").await.unwrap();
        config.auto_failover_enabled = true;
        db.update_proxy_config_for_app(config).await.unwrap();
        db.set_account_pool_config(&AccountPoolConfig {
            enabled: true,
            threshold_percent: 98,
            blocked_exit_countries: Vec::new(),
            ..Default::default()
        })
        .unwrap();

        let state = ProxyState {
            db: db.clone(),
            config: Arc::new(RwLock::new(ProxyConfig::default())),
            status: Arc::new(RwLock::new(ProxyStatus::default())),
            start_time: Arc::new(RwLock::new(None)),
            current_providers: Arc::new(RwLock::new(HashMap::new())),
            provider_router: Arc::new(ProviderRouter::new(db.clone())),
            app_handle: None,
            failover_manager: Arc::new(FailoverSwitchManager::new(db.clone())),
        };
        let request = || {
            axum::http::Request::builder()
                .method("POST")
                .uri("/v1/messages")
                .header("content-type", "application/json")
                .body(axum::body::Body::from(
                    json!({
                        "model": "e2e-model",
                        "max_tokens": 1,
                        "messages": [{ "role": "user", "content": "hi" }]
                    })
                    .to_string(),
                ))
                .unwrap()
        };

        // The card Claude is on refuses for its balance: the next one serves,
        // and Claude moves there.
        let served = handle_messages(State(state.clone()), request())
            .await
            .ok()
            .expect("served by the next account");
        assert_eq!(served.status(), StatusCode::OK);
        assert_eq!(broke_hits.load(Ordering::SeqCst), 1);
        assert_eq!(funded_hits.load(Ordering::SeqCst), 1);
        assert_eq!(
            state
                .current_providers
                .read()
                .await
                .get("claude")
                .map(|(id, _)| id.as_str()),
            Some("e2e-funded-relay")
        );
        let now = chrono::Utc::now().timestamp();
        assert!(is_spent("e2e-broke-relay", None, 98, now));
        // Its balance is read right after the refusal.
        let mut at_refusal = None;
        for _ in 0..50 {
            at_refusal = held_for_balance()
                .into_iter()
                .find(|h| h.0 == "e2e-broke-relay")
                .and_then(|h| h.2);
            if at_refusal.is_some() {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(100)).await;
        }
        assert_eq!(at_refusal, Some(-0.32));

        // Out of balance, it is sent no request.
        let served = handle_messages(State(state.clone()), request())
            .await
            .ok()
            .expect("served");
        assert_eq!(served.status(), StatusCode::OK);
        assert_eq!(broke_hits.load(Ordering::SeqCst), 1);
        assert_eq!(funded_hits.load(Ordering::SeqCst), 2);

        // With the other card at its limit too, Switchy answers 429 itself,
        // naming when that card comes back.
        let now = chrono::Utc::now().timestamp();
        week("e2e-funded-relay", 99.0, now + 3_600);
        let refused = handle_messages(State(state.clone()), request())
            .await
            .err()
            .expect("answered by Switchy")
            .into_response();
        assert_eq!(refused.status(), StatusCode::TOO_MANY_REQUESTS);
        let retry_after: i64 = refused
            .headers()
            .get(axum::http::header::RETRY_AFTER)
            .expect("Retry-After")
            .to_str()
            .unwrap()
            .parse()
            .unwrap();
        assert!(
            (3_590..=3_600).contains(&retry_after),
            "Retry-After {retry_after}"
        );
        assert_eq!(broke_hits.load(Ordering::SeqCst), 1);
        assert_eq!(funded_hits.load(Ordering::SeqCst), 2);

        // Read again still below zero, it stays held; topped up, it serves.
        crate::proxy::quota_recheck::recheck_balances(&db).await;
        assert!(is_spent("e2e-broke-relay", None, 98, now));
        topped_up.store(true, Ordering::SeqCst);
        crate::proxy::quota_recheck::recheck_balances(&db).await;
        assert!(!is_spent("e2e-broke-relay", None, 98, now));
        let served = handle_messages(State(state.clone()), request())
            .await
            .ok()
            .expect("served by the topped-up card");
        broke_server.abort();
        funded_server.abort();
        assert_eq!(served.status(), StatusCode::OK);
        assert_eq!(broke_hits.load(Ordering::SeqCst), 2);
        assert_eq!(funded_hits.load(Ordering::SeqCst), 2);
        assert_eq!(
            state
                .current_providers
                .read()
                .await
                .get("claude")
                .map(|(id, _)| id.as_str()),
            Some("e2e-broke-relay")
        );
    }

    // With every Official card at its limit for Fable alone, Claude used to
    // move to the relay on each Fable request and back on the next request
    // for another model. The request moves; Claude stays.
    #[tokio::test]
    #[serial_test::serial]
    async fn a_relay_serving_a_model_every_account_is_spent_for_leaves_claude_on_its_card() {
        let _home = TestHome::new();
        let hits = Arc::new(AtomicUsize::new(0));
        let (url, server) = relay(
            || {
                (
                    StatusCode::OK,
                    json!({
                        "id": "msg",
                        "type": "message",
                        "role": "assistant",
                        "model": "e2e-fable",
                        "content": [],
                        "usage": { "input_tokens": 1, "output_tokens": 1 }
                    }),
                )
            },
            || 50.0,
            hits.clone(),
        )
        .await;

        let db = Arc::new(Database::memory().unwrap());
        let cards = ["e2e-fable-card-a", "e2e-fable-card-b"];
        for id in cards {
            let mut card = Provider::with_id(id.into(), id.into(), json!({ "env": {} }), None);
            card.category = Some("official".into());
            card.meta = Some(crate::provider::ProviderMeta {
                captured_claude_account: Some(crate::provider::CapturedClaudeAccountMeta {
                    account_uuid: format!("{id}-account"),
                    email_address: format!("{id}@example.com"),
                    captured_at: 1,
                }),
                ..Default::default()
            });
            db.save_provider("claude", &card).unwrap();
            db.add_to_failover_queue("claude", id).unwrap();
        }
        db.save_provider(
            "claude",
            &Provider::with_id(
                "e2e-fable-relay".into(),
                "e2e-fable-relay".into(),
                json!({ "env": { "ANTHROPIC_BASE_URL": url, "ANTHROPIC_AUTH_TOKEN": "test" } }),
                None,
            ),
        )
        .unwrap();
        db.add_to_failover_queue("claude", "e2e-fable-relay")
            .unwrap();
        db.set_current_provider("claude", cards[0]).unwrap();
        crate::settings::set_current_provider(&AppType::Claude, Some(cards[0])).unwrap();
        let mut config = db.get_proxy_config_for_app("claude").await.unwrap();
        config.auto_failover_enabled = true;
        db.update_proxy_config_for_app(config).await.unwrap();
        db.set_account_pool_config(&AccountPoolConfig {
            enabled: true,
            threshold_percent: 98,
            blocked_exit_countries: Vec::new(),
            ..Default::default()
        })
        .unwrap();
        let now = chrono::Utc::now().timestamp();
        let read = |id: &str, week: f64| {
            record_windows(
                id,
                Some("e2e-fable"),
                vec![
                    QuotaWindow {
                        limit_name: None,
                        window_minutes: 10080,
                        used_percent: week,
                        reset_at: Some(now + 86_400),
                    },
                    QuotaWindow {
                        limit_name: Some("7d_oi".into()),
                        window_minutes: 10080,
                        used_percent: 99.0,
                        reset_at: Some(now + 86_400),
                    },
                ],
            )
        };
        for id in cards {
            read(id, 70.0);
        }

        let state = ProxyState {
            db: db.clone(),
            config: Arc::new(RwLock::new(ProxyConfig::default())),
            status: Arc::new(RwLock::new(ProxyStatus::default())),
            start_time: Arc::new(RwLock::new(None)),
            current_providers: Arc::new(RwLock::new(HashMap::new())),
            provider_router: Arc::new(ProviderRouter::new(db.clone())),
            app_handle: None,
            failover_manager: Arc::new(FailoverSwitchManager::new(db.clone())),
        };
        let request = || {
            axum::http::Request::builder()
                .method("POST")
                .uri("/v1/messages")
                .header("content-type", "application/json")
                .body(axum::body::Body::from(
                    json!({
                        "model": "e2e-fable",
                        "max_tokens": 1,
                        "messages": [{ "role": "user", "content": "hi" }]
                    })
                    .to_string(),
                ))
                .unwrap()
        };

        // The cards have room for other models: the relay serves the Fable
        // request and Claude stays on its card.
        let served = handle_messages(State(state.clone()), request())
            .await
            .ok()
            .expect("served by the relay");
        assert_eq!(served.status(), StatusCode::OK);
        assert_eq!(hits.load(Ordering::SeqCst), 1);
        assert_eq!(state.status.read().await.failover_count, 0, "no switch");

        // With no room left on either card, the relay serves for good and
        // Claude moves to it.
        for id in cards {
            read(id, 99.0);
        }
        let served = handle_messages(State(state.clone()), request())
            .await
            .ok()
            .expect("served by the relay");
        server.abort();
        assert_eq!(served.status(), StatusCode::OK);
        assert_eq!(hits.load(Ordering::SeqCst), 2);
        assert_eq!(state.status.read().await.failover_count, 1, "a switch");
    }

    // Claude's card, whose week ends first, is at its limit for Fable alone.
    // One Fable request used to move Claude to the only card with Fable left,
    // and the hold that followed kept Opus, Sonnet and Haiku there too. The
    // Fable request moves; Claude stays on its card, which keeps its place
    // for every other model.
    #[tokio::test]
    #[serial_test::serial]
    async fn a_request_for_a_model_claudes_card_is_out_of_moves_and_claude_stays() {
        let _home = TestHome::new();
        let now = chrono::Utc::now().timestamp();
        let day = 86_400;
        let (out, room) = ("e2e-out-of-fable", "e2e-room-for-fable");
        let token = |id: &str| format!("{id}-token");

        // Anthropic, for both cards: Fable on `out` is refused for Fable's
        // week alone, with a 429 carrying the unified headers.
        let served_by = Arc::new(std::sync::Mutex::new(Vec::<String>::new()));
        let seen = served_by.clone();
        let refused_token = token(out);
        let upstream = axum::Router::new().fallback(axum::routing::post(
            move |headers: axum::http::HeaderMap, body: Bytes| {
                let seen = seen.clone();
                let refused_token = refused_token.clone();
                async move {
                    let bearer = headers
                        .get(axum::http::header::AUTHORIZATION)
                        .and_then(|v| v.to_str().ok())
                        .unwrap_or_default()
                        .trim_start_matches("Bearer ")
                        .to_string();
                    let model = serde_json::from_slice::<Value>(&body)
                        .ok()
                        .and_then(|b| b.get("model").and_then(Value::as_str).map(str::to_string))
                        .unwrap_or_default();
                    seen.lock().unwrap().push(bearer.clone());
                    let response = axum::response::Response::builder();
                    if bearer == refused_token && model == "e2e-fable" {
                        let reset = (now + day).to_string();
                        response
                            .status(StatusCode::TOO_MANY_REQUESTS)
                            .header("anthropic-ratelimit-unified-status", "rejected")
                            .header("anthropic-ratelimit-unified-7d-status", "allowed")
                            .header("anthropic-ratelimit-unified-7d-utilization", "0.86")
                            .header("anthropic-ratelimit-unified-7d-reset", reset.as_str())
                            .header("anthropic-ratelimit-unified-7d_oi-status", "rejected")
                            .header("anthropic-ratelimit-unified-7d_oi-utilization", "1.0")
                            .header("anthropic-ratelimit-unified-7d_oi-reset", reset.as_str())
                            .header("content-type", "application/json")
                            .body(axum::body::Body::from(
                                json!({
                                    "type": "error",
                                    "error": {
                                        "type": "rate_limit_error",
                                        "message": "This request would exceed your account's rate limit. Please try again later."
                                    }
                                })
                                .to_string(),
                            ))
                            .unwrap()
                    } else {
                        response
                            .status(StatusCode::OK)
                            .header("content-type", "application/json")
                            .body(axum::body::Body::from(
                                json!({
                                    "id": "msg",
                                    "type": "message",
                                    "role": "assistant",
                                    "model": model,
                                    "content": [],
                                    "usage": { "input_tokens": 1, "output_tokens": 1 }
                                })
                                .to_string(),
                            ))
                            .unwrap()
                    }
                }
            },
        ));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let server = tokio::spawn(async move {
            axum::serve(listener, upstream).await.unwrap();
        });
        *crate::proxy::claude_pool::TEST_API_BASE_URL.lock().unwrap() = Some(url);

        let db = Arc::new(Database::memory().unwrap());
        for id in [out, room] {
            let mut card = Provider::with_id(id.into(), id.into(), json!({ "env": {} }), None);
            card.category = Some("official".into());
            card.meta = Some(crate::provider::ProviderMeta {
                captured_claude_account: Some(crate::provider::CapturedClaudeAccountMeta {
                    account_uuid: format!("{id}-account"),
                    email_address: format!("{id}@example.com"),
                    captured_at: 1,
                }),
                ..Default::default()
            });
            let path = crate::services::claude_account::paths::snapshot_credentials_path(id);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(
                &path,
                json!({ "claudeAiOauth": {
                    "accessToken": token(id),
                    "refreshToken": format!("{id}-refresh"),
                    "expiresAt": chrono::Utc::now().timestamp_millis() + day * 1000,
                } })
                .to_string(),
            )
            .unwrap();
            db.save_provider("claude", &card).unwrap();
            db.add_to_failover_queue("claude", id).unwrap();
        }
        let put_claude_on = |id: &str| {
            db.set_current_provider("claude", id).unwrap();
            crate::settings::set_current_provider(&AppType::Claude, Some(id)).unwrap();
        };
        put_claude_on(out);
        let mut config = db.get_proxy_config_for_app("claude").await.unwrap();
        config.auto_failover_enabled = true;
        db.update_proxy_config_for_app(config).await.unwrap();
        db.set_account_pool_config(&AccountPoolConfig {
            enabled: true,
            threshold_percent: 98,
            blocked_exit_countries: Vec::new(),
            ..Default::default()
        })
        .unwrap();
        // `out`'s week ends four days before `room`'s; both have room in it.
        week(out, 86.0, now + day);
        week(room, 97.0, now + 5 * day);

        let state = ProxyState {
            db: db.clone(),
            config: Arc::new(RwLock::new(ProxyConfig::default())),
            status: Arc::new(RwLock::new(ProxyStatus::default())),
            start_time: Arc::new(RwLock::new(None)),
            current_providers: Arc::new(RwLock::new(HashMap::new())),
            provider_router: Arc::new(ProviderRouter::new(db.clone())),
            app_handle: None,
            failover_manager: Arc::new(FailoverSwitchManager::new(db.clone())),
        };
        let request = |model: &str| {
            axum::http::Request::builder()
                .method("POST")
                .uri("/v1/messages")
                .header("content-type", "application/json")
                .body(axum::body::Body::from(
                    json!({
                        "model": model,
                        "max_tokens": 1,
                        "messages": [{ "role": "user", "content": "hi" }]
                    })
                    .to_string(),
                ))
                .unwrap()
        };
        let last_served_by = || served_by.lock().unwrap().last().cloned();
        let mut switches = Vec::new();
        for (model, claude_on) in [
            // Anthropic refuses `out` Fable alone: `room` serves the request,
            // and Claude stays on `out`.
            ("e2e-fable", out),
            // Known to be out of Fable, `out` is passed over for it at once.
            ("e2e-fable", out),
            // Opus stays on `out`.
            ("e2e-opus", out),
            // With Claude on `room`, Opus goes back to `out`, whose week ends
            // first: no Fable request holds it off.
            ("e2e-opus", room),
        ] {
            put_claude_on(claude_on);
            let served = handle_messages(State(state.clone()), request(model))
                .await
                .ok()
                .expect("served");
            assert_eq!(served.status(), StatusCode::OK);
            switches.push((last_served_by(), state.status.read().await.failover_count));
        }
        assert_eq!(
            switches,
            [
                (Some(token(room)), 0),
                (Some(token(room)), 0),
                (Some(token(out)), 0),
                (Some(token(out)), 1),
            ]
        );
        assert_eq!(served_by.lock().unwrap()[0], token(out), "refused first");

        // At its limit account-wide, `out` is out of more than Fable, and
        // Claude moves.
        put_claude_on(out);
        week(out, 99.0, now + day);
        let served = handle_messages(State(state.clone()), request("e2e-fable"))
            .await
            .ok()
            .expect("served");
        *crate::proxy::claude_pool::TEST_API_BASE_URL.lock().unwrap() = None;
        server.abort();
        assert_eq!(served.status(), StatusCode::OK);
        assert_eq!(last_served_by(), Some(token(room)));
        assert_eq!(state.status.read().await.failover_count, 2, "a switch");
    }

    // SW417: a card's own address, and a card's key on the open route, are
    // served by that card alone, with its credential, while Claude stays on
    // its own account; a key that matches no card goes nowhere.
    #[tokio::test]
    #[serial_test::serial]
    async fn a_card_is_served_at_its_address_and_by_its_key_and_claude_stays() {
        let _home = TestHome::new();
        let pool = "e2e-pool-account";
        let relay = "a1b2c3d4-e2e0-4000-8000-relaycard0001";
        let relay_key = "sk-relay-e2e-key-0123456789";

        let seen = Arc::new(std::sync::Mutex::new(Vec::<(String, String)>::new()));
        let record = seen.clone();
        let upstream = axum::Router::new().fallback(axum::routing::post(
            move |uri: axum::http::Uri, headers: axum::http::HeaderMap| {
                let record = record.clone();
                async move {
                    let auth = headers
                        .get(axum::http::header::AUTHORIZATION)
                        .or_else(|| headers.get("x-api-key"))
                        .and_then(|v| v.to_str().ok())
                        .unwrap_or_default()
                        .trim_start_matches("Bearer ")
                        .to_string();
                    record.lock().unwrap().push((uri.path().to_string(), auth));
                    axum::Json(json!({
                        "id": "msg",
                        "type": "message",
                        "role": "assistant",
                        "model": "e2e-opus",
                        "content": [],
                        "usage": { "input_tokens": 1, "output_tokens": 1 }
                    }))
                }
            },
        ));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let server = tokio::spawn(async move {
            axum::serve(listener, upstream).await.unwrap();
        });
        *crate::proxy::claude_pool::TEST_API_BASE_URL.lock().unwrap() = Some(url.clone());

        let db = Arc::new(Database::memory().unwrap());
        let mut account = Provider::with_id(pool.into(), pool.into(), json!({ "env": {} }), None);
        account.category = Some("official".into());
        account.meta = Some(crate::provider::ProviderMeta {
            captured_claude_account: Some(crate::provider::CapturedClaudeAccountMeta {
                account_uuid: "e2e-pool-uuid".into(),
                email_address: "pool@example.com".into(),
                captured_at: 1,
            }),
            ..Default::default()
        });
        let path = crate::services::claude_account::paths::snapshot_credentials_path(pool);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(
            &path,
            json!({ "claudeAiOauth": {
                "accessToken": "pool-token",
                "refreshToken": "pool-refresh",
                "expiresAt": chrono::Utc::now().timestamp_millis() + 86_400_000,
            } })
            .to_string(),
        )
        .unwrap();
        db.save_provider("claude", &account).unwrap();
        db.add_to_failover_queue("claude", pool).unwrap();
        let mut card = Provider::with_id(
            relay.into(),
            "RouteMux".into(),
            json!({ "env": { "ANTHROPIC_BASE_URL": url, "ANTHROPIC_AUTH_TOKEN": relay_key } }),
            None,
        );
        card.category = Some("third_party".into());
        db.save_provider("claude", &card).unwrap();
        db.set_current_provider("claude", pool).unwrap();
        crate::settings::set_current_provider(&AppType::Claude, Some(pool)).unwrap();
        let mut config = db.get_proxy_config_for_app("claude").await.unwrap();
        config.auto_failover_enabled = true;
        db.update_proxy_config_for_app(config).await.unwrap();

        let state = ProxyState {
            db: db.clone(),
            config: Arc::new(RwLock::new(ProxyConfig::default())),
            status: Arc::new(RwLock::new(ProxyStatus::default())),
            start_time: Arc::new(RwLock::new(None)),
            current_providers: Arc::new(RwLock::new(HashMap::new())),
            provider_router: Arc::new(ProviderRouter::new(db.clone())),
            app_handle: None,
            failover_manager: Arc::new(FailoverSwitchManager::new(db.clone())),
        };
        // As the server takes a request: admitted first, then routed.
        let send = |uri: &str, key: Option<&str>| {
            let mut builder = axum::http::Request::builder()
                .method("POST")
                .uri(uri)
                .header("content-type", "application/json");
            if let Some(key) = key {
                builder = builder.header("x-api-key", key);
            }
            let (mut parts, body) = builder
                .body(axum::body::Body::from(
                    json!({
                        "model": "e2e-opus",
                        "max_tokens": 1,
                        "messages": [{ "role": "user", "content": "hi" }]
                    })
                    .to_string(),
                ))
                .unwrap()
                .into_parts();
            let admitted = crate::proxy::credential_route::admit(&db, &mut parts);
            (admitted, axum::http::Request::from_parts(parts, body))
        };

        for (uri, key) in [
            // At its address, whatever key the request carries.
            (
                format!("/card/{relay}/v1/messages"),
                Some("sk-not-this-cards-0000"),
            ),
            ("/card/a1b2c3d4/v1/messages".to_string(), None),
            // By its key, on the open route.
            ("/v1/messages".to_string(), Some(relay_key)),
        ] {
            let (admitted, request) = send(&uri, key);
            admitted.expect("admitted");
            let served = handle_messages(State(state.clone()), request)
                .await
                .ok()
                .expect("served");
            assert_eq!(served.status(), StatusCode::OK, "{uri}");
            assert_eq!(
                seen.lock().unwrap().last().cloned(),
                Some(("/v1/messages".to_string(), relay_key.to_string())),
                "{uri}"
            );
        }
        // Claude stayed on its account: no switch, nothing shown as its target.
        assert_eq!(state.status.read().await.failover_count, 0);
        assert!(state.current_providers.read().await.get("claude").is_none());
        assert_eq!(
            crate::settings::get_current_provider(&AppType::Claude).as_deref(),
            Some(pool)
        );

        // No credential: the pool serves it with its own login.
        let (admitted, request) = send("/v1/messages", None);
        admitted.expect("admitted");
        let served = handle_messages(State(state.clone()), request)
            .await
            .ok()
            .expect("served");
        assert_eq!(served.status(), StatusCode::OK);
        assert_eq!(
            seen.lock().unwrap().last().map(|(_, auth)| auth.clone()),
            Some("pool-token".to_string())
        );

        // A key that matches no card is answered by Switchy and sent nowhere.
        let before = seen.lock().unwrap().len();
        let (admitted, _) = send("/v1/messages", Some("sk-ant-api03-no-such-card-0000"));
        let refused = admitted.expect_err("refused");
        assert_eq!(refused.status(), StatusCode::FORBIDDEN);
        assert_eq!(seen.lock().unwrap().len(), before);

        *crate::proxy::claude_pool::TEST_API_BASE_URL.lock().unwrap() = None;
        server.abort();
    }
}
