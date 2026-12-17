//! Request forwarder
//!
//! Forwards requests to the upstream provider, with failover

use super::hyper_client::ProxyResponse;
use super::{
    account_pool::is_pooled_account,
    body_filter::filter_private_params_with_whitelist,
    error::*,
    failover_switch::FailoverSwitchManager,
    log_codes::fwd as log_fwd,
    provider_router::ProviderRouter,
    providers::{get_adapter, AuthInfo, AuthStrategy, ProviderAdapter, ProviderType},
    thinking_budget_rectifier::{rectify_thinking_budget, should_rectify_thinking_budget},
    thinking_rectifier::{
        normalize_thinking_type, rectify_anthropic_request, should_rectify_thinking_signature,
    },
    types::{CopilotOptimizerConfig, OptimizerConfig, ProxyStatus, RectifierConfig},
    ProxyError,
};
use crate::commands::CopilotAuthState;
use crate::database::SwitchReason;
use crate::proxy::providers::copilot_auth::CopilotAuthManager;
use crate::{app_config::AppType, provider::Provider};
use http::Extensions;
use serde_json::Value;
use std::sync::Arc;
use tauri::Manager;
use tokio::sync::RwLock;

pub struct ForwardResult {
    pub response: ProxyResponse,
    pub provider: Provider,
    pub claude_api_format: Option<String>,
}

pub struct ForwardError {
    pub error: ProxyError,
    pub provider: Option<Provider>,
}

pub struct RequestForwarder {
    /// Shared ProviderRouter (holds circuit breaker state)
    router: Arc<ProviderRouter>,
    status: Arc<RwLock<ProxyStatus>>,
    current_providers: Arc<RwLock<std::collections::HashMap<String, (String, String)>>>,
    /// Failover switch manager
    failover_manager: Arc<FailoverSwitchManager>,
    /// AppHandle, for emitting events and updating the tray
    app_handle: Option<tauri::AppHandle>,
    /// The "current provider ID" when the request started (decides whether the UI/tray need syncing)
    current_provider_id_at_start: String,
    /// Rectifier configuration
    rectifier_config: RectifierConfig,
    /// Optimizer configuration
    optimizer_config: OptimizerConfig,
    /// Copilot optimizer configuration
    copilot_optimizer_config: CopilotOptimizerConfig,
    /// Non-streaming request timeout (seconds)
    non_streaming_timeout: std::time::Duration,
    /// Served by one card alone (its address, or its key): the app stays on
    /// its own account and its saved login and shown target are left alone.
    pinned: bool,
}

impl RequestForwarder {
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        router: Arc<ProviderRouter>,
        non_streaming_timeout: u64,
        status: Arc<RwLock<ProxyStatus>>,
        current_providers: Arc<RwLock<std::collections::HashMap<String, (String, String)>>>,
        failover_manager: Arc<FailoverSwitchManager>,
        app_handle: Option<tauri::AppHandle>,
        current_provider_id_at_start: String,
        _streaming_first_byte_timeout: u64,
        _streaming_idle_timeout: u64,
        rectifier_config: RectifierConfig,
        optimizer_config: OptimizerConfig,
        copilot_optimizer_config: CopilotOptimizerConfig,
    ) -> Self {
        Self {
            router,
            status,
            current_providers,
            failover_manager,
            app_handle,
            current_provider_id_at_start,
            rectifier_config,
            optimizer_config,
            copilot_optimizer_config,
            non_streaming_timeout: std::time::Duration::from_secs(non_streaming_timeout),
            pinned: false,
        }
    }

    /// Marks the request as served by its one card alone.
    pub fn pinned(mut self, pinned: bool) -> Self {
        self.pinned = pinned;
        self
    }

    /// Forwards a request (with failover)
    ///
    /// # Arguments
    /// * `app_type` - app type
    /// * `endpoint` - API endpoint
    /// * `body` - request body
    /// * `headers` - request headers
    /// * `providers` - the selected providers (supplied by RequestContext, so select_providers is not called again)
    pub async fn forward_with_retry(
        &self,
        app_type: &AppType,
        endpoint: &str,
        body: Value,
        headers: axum::http::HeaderMap,
        extensions: Extensions,
        providers: Vec<Provider>,
    ) -> Result<ForwardResult, ForwardError> {
        // Get the adapter
        let adapter = get_adapter(app_type);
        let app_type_str = app_type.as_str();

        if providers.is_empty() {
            return Err(ForwardError {
                error: ProxyError::NoAvailableProvider,
                provider: None,
            });
        }

        let mut last_error = None;
        let mut last_provider = None;
        let mut attempted_providers = 0usize;
        // Why the provider the app had selected was passed over, for the
        // switch history.
        let mut passed_over: Option<(SwitchReason, String)> = None;
        // Set when the app's own account failed for something that says
        // nothing about it: the next account serves this request and the app
        // stays where it is. A request served by one card alone starts so.
        let mut app_stays = self.pinned;
        if !self.pinned
            && !self.current_provider_id_at_start.is_empty()
            && providers.first().map(|p| p.id.as_str())
                != Some(self.current_provider_id_at_start.as_str())
        {
            let model = body.get("model").and_then(Value::as_str);
            let threshold = self
                .router
                .db()
                .get_account_pool_config()
                .unwrap_or_default()
                .threshold_percent;
            // The current provider is not in the list when the pool left it
            // out at its limit, or its circuit is open.
            let left_at_limit = || {
                self.router
                    .db()
                    .get_provider_by_id(&self.current_provider_id_at_start, app_type_str)
                    .ok()
                    .flatten()
                    .filter(|p| {
                        super::account_pool::is_spent(
                            &p.id,
                            model,
                            super::account_pool::threshold_for(p, threshold),
                            chrono::Utc::now().timestamp(),
                        )
                    })
            };
            passed_over = Some(
                match providers
                    .iter()
                    .find(|p| p.id == self.current_provider_id_at_start)
                    .cloned()
                    .or_else(left_at_limit)
                {
                    Some(current) if super::claude_pool::login_lapsed(&current) => (
                        SwitchReason::SignedOut,
                        super::claude_pool::lapse_reason(&current),
                    ),
                    Some(current) => {
                        super::account_pool::rotation_reason(&current, model, threshold)
                    }
                    None => (
                        SwitchReason::Rotation,
                        "Taken out of rotation after repeated failures".to_string(),
                    ),
                },
            );
            // Out of this request's model alone, the app's account still
            // serves every other model: the request moves, the app stays.
            let current = self
                .router
                .db()
                .get_provider_by_id(&self.current_provider_id_at_start, app_type_str)
                .ok()
                .flatten();
            if let Some(current) = current {
                if self
                    .out_of_the_model_alone(app_type_str, &current, &body)
                    .await
                {
                    log::info!(
                        "[{app_type_str}] provider={} is at its limit for {} alone; another account serves this request and the app stays on it",
                        current.id,
                        model.unwrap_or("this model")
                    );
                    app_stays = true;
                }
            }
        }

        // Rectifier retry flags: rectification fires at most once
        let mut rectifier_retried = false;
        let mut budget_rectifier_retried = false;

        // With a single provider, skip the circuit breaker check (failover off)
        let bypass_circuit_breaker = providers.len() == 1;

        // Try each provider in turn
        for provider in providers.iter() {
            // Take a circuit breaker permit before sending (HalfOpen uses up a probe slot)
            // Skipped with a single provider so the breaker cannot block every request
            let (allowed, used_half_open_permit) = if bypass_circuit_breaker {
                (true, false)
            } else {
                let permit = self
                    .router
                    .allow_provider_request(&provider.id, app_type_str)
                    .await;
                (permit.allowed, permit.used_half_open_permit)
            };

            if !allowed {
                if provider.id == self.current_provider_id_at_start && passed_over.is_none() {
                    passed_over = Some((
                        SwitchReason::Rotation,
                        "Circuit breaker open after repeated failures".to_string(),
                    ));
                }
                continue;
            }

            // PRE-SEND optimizer: each provider decides independently whether to optimize
            // Clone the body so Bedrock optimization fields do not leak to non-Bedrock providers (failover)
            let mut provider_body =
                if self.optimizer_config.enabled && is_bedrock_provider(provider) {
                    let mut b = body.clone();
                    if self.optimizer_config.thinking_optimizer {
                        super::thinking_optimizer::optimize(&mut b, &self.optimizer_config);
                    }
                    if self.optimizer_config.cache_injection {
                        super::cache_injector::inject(&mut b, &self.optimizer_config);
                    }
                    b
                } else {
                    body.clone()
                };

            attempted_providers += 1;

            if !app_stays
                && self
                    .relay_serves_for_the_model_alone(app_type_str, provider, &body)
                    .await
            {
                log::info!(
                    "[{app_type_str}] provider={} serves this request because every subscription account is at its limit for its model; the app stays on provider={}",
                    provider.id,
                    self.current_provider_id_at_start
                );
                app_stays = true;
            }

            // Update the current provider in the status
            {
                let mut status = self.status.write().await;
                status.current_provider = Some(provider.name.clone());
                status.current_provider_id = Some(provider.id.clone());
                status.total_requests += 1;
                status.last_request_at = Some(chrono::Utc::now().to_rfc3339());
            }

            // Forward the request: one attempt per provider, plus one more on
            // the same provider after a passing network fault, so a blip does
            // not move the pool to another account.
            let mut outcome = self
                .forward(
                    provider,
                    endpoint,
                    &provider_body,
                    &headers,
                    &extensions,
                    adapter.as_ref(),
                )
                .await;
            if let Err(e) = &outcome {
                if is_passing_fault(e) {
                    log::info!(
                        "[{app_type_str}] [FWD-003] Provider {} hit a passing fault ({}); retrying it once before trying the next",
                        provider.name,
                        summarize_proxy_error(e)
                    );
                    tokio::time::sleep(PASSING_FAULT_RETRY_DELAY).await;
                    outcome = self
                        .forward(
                            provider,
                            endpoint,
                            &provider_body,
                            &headers,
                            &extensions,
                            adapter.as_ref(),
                        )
                        .await;
                }
            }
            match outcome {
                Ok((response, claude_api_format)) => {
                    // Success: record it and update the circuit breaker
                    let _ = self
                        .router
                        .record_result(
                            &provider.id,
                            app_type_str,
                            used_half_open_permit,
                            true,
                            None,
                        )
                        .await;

                    // Update the provider used by this app type
                    if !self.pinned {
                        let mut current_providers = self.current_providers.write().await;
                        current_providers.insert(
                            app_type_str.to_string(),
                            (provider.id.clone(), provider.name.clone()),
                        );
                    }
                    self.save_codex_login(provider, adapter.as_ref(), app_stays);

                    // Update success statistics
                    {
                        let mut status = self.status.write().await;
                        status.success_requests += 1;
                        status.last_error = None;
                        let should_switch = self.current_provider_id_at_start.as_str()
                            != provider.id.as_str()
                            && !app_stays;
                        if should_switch {
                            status.failover_count += 1;

                            // Trigger the provider switch asynchronously: update the UI/tray and sync the "current provider" to the one actually used
                            let fm = self.failover_manager.clone();
                            let ah = self.app_handle.clone();
                            let pid = provider.id.clone();
                            let pname = provider.name.clone();
                            let at = app_type_str.to_string();
                            let reason = passed_over.clone();

                            tokio::spawn(async move {
                                let _ = fm.try_switch(ah.as_ref(), &at, &pid, &pname, reason).await;
                            });
                        }
                        // Recompute the success rate
                        if status.total_requests > 0 {
                            status.success_rate = (status.success_requests as f32
                                / status.total_requests as f32)
                                * 100.0;
                        }
                    }

                    return Ok(ForwardResult {
                        response,
                        provider: provider.clone(),
                        claude_api_format,
                    });
                }
                Err(e) => {
                    // Check whether to trigger the rectifier (Claude/ClaudeAuth providers only)
                    let provider_type = ProviderType::from_app_type_and_config(app_type, provider);
                    let is_anthropic_provider = matches!(
                        provider_type,
                        ProviderType::Claude | ProviderType::ClaudeAuth
                    );
                    let mut signature_rectifier_non_retryable_client_error = false;

                    if is_anthropic_provider {
                        let error_message = extract_error_message(&e);
                        if should_rectify_thinking_signature(
                            error_message.as_deref(),
                            &self.rectifier_config,
                        ) {
                            // Already retried: return the error (non-retryable client error)
                            if rectifier_retried {
                                log::warn!("[{app_type_str}] [RECT-005] Rectifier already fired; not retrying again");
                                // Release the HalfOpen permit (not recorded in the breaker; this is a client compatibility issue)
                                self.router
                                    .release_permit_neutral(
                                        &provider.id,
                                        app_type_str,
                                        used_half_open_permit,
                                    )
                                    .await;
                                let mut status = self.status.write().await;
                                status.failed_requests += 1;
                                status.last_error = Some(e.to_string());
                                if status.total_requests > 0 {
                                    status.success_rate = (status.success_requests as f32
                                        / status.total_requests as f32)
                                        * 100.0;
                                }
                                return Err(ForwardError {
                                    error: e,
                                    provider: Some(provider.clone()),
                                });
                            }

                            // First trigger: rectify the request body
                            let rectified = rectify_anthropic_request(&mut provider_body);

                            // Rectification changed nothing: go on to the budget rectifier path rather than short-circuiting on a misjudgement
                            if !rectified.applied {
                                log::warn!(
                                    "[{app_type_str}] [RECT-006] thinking signature rectifier fired but found nothing to rectify; checking budget next, and returning a client error if budget does not match either"
                                );
                                signature_rectifier_non_retryable_client_error = true;
                            } else {
                                log::info!(
                                    "[{}] [RECT-001] thinking signature rectifier fired, removed {} thinking blocks, {} redacted_thinking blocks, {} signature fields",
                                    app_type_str,
                                    rectified.removed_thinking_blocks,
                                    rectified.removed_redacted_thinking_blocks,
                                    rectified.removed_signature_fields
                                );

                                // Mark as retried (the retry always returns under the current logic; the flag is kept for future use)
                                let _ = std::mem::replace(&mut rectifier_retried, true);

                                // Retry with the same provider (not counted by the circuit breaker)
                                match self
                                    .forward(
                                        provider,
                                        endpoint,
                                        &provider_body,
                                        &headers,
                                        &extensions,
                                        adapter.as_ref(),
                                    )
                                    .await
                                {
                                    Ok((response, claude_api_format)) => {
                                        log::info!(
                                            "[{app_type_str}] [RECT-002] Rectified retry succeeded"
                                        );
                                        // Record success
                                        let _ = self
                                            .router
                                            .record_result(
                                                &provider.id,
                                                app_type_str,
                                                used_half_open_permit,
                                                true,
                                                None,
                                            )
                                            .await;

                                        // Update the provider used by this app type
                                        if !self.pinned {
                                            let mut current_providers =
                                                self.current_providers.write().await;
                                            current_providers.insert(
                                                app_type_str.to_string(),
                                                (provider.id.clone(), provider.name.clone()),
                                            );
                                        }
                                        self.save_codex_login(
                                            provider,
                                            adapter.as_ref(),
                                            app_stays,
                                        );

                                        // Update success statistics
                                        {
                                            let mut status = self.status.write().await;
                                            status.success_requests += 1;
                                            status.last_error = None;
                                            let should_switch =
                                                self.current_provider_id_at_start.as_str()
                                                    != provider.id.as_str()
                                                    && !app_stays;
                                            if should_switch {
                                                status.failover_count += 1;

                                                // Trigger the provider switch asynchronously and update the UI/tray
                                                let fm = self.failover_manager.clone();
                                                let ah = self.app_handle.clone();
                                                let pid = provider.id.clone();
                                                let pname = provider.name.clone();
                                                let at = app_type_str.to_string();
                                                let reason = passed_over.clone();

                                                tokio::spawn(async move {
                                                    let _ = fm
                                                        .try_switch(
                                                            ah.as_ref(),
                                                            &at,
                                                            &pid,
                                                            &pname,
                                                            reason,
                                                        )
                                                        .await;
                                                });
                                            }
                                            if status.total_requests > 0 {
                                                status.success_rate = (status.success_requests
                                                    as f32
                                                    / status.total_requests as f32)
                                                    * 100.0;
                                            }
                                        }

                                        return Ok(ForwardResult {
                                            response,
                                            provider: provider.clone(),
                                            claude_api_format,
                                        });
                                    }
                                    Err(retry_err) => {
                                        // Rectified retry still failed: the error type decides whether the breaker records it
                                        log::warn!(
                                            "[{app_type_str}] [RECT-003] Rectified retry still failed: {retry_err}"
                                        );

                                        // By error type: provider problems are recorded as failures; client problems only release the permit
                                        let is_provider_error =
                                            counts_against_provider(provider, &retry_err);

                                        if is_provider_error {
                                            // Provider problem: record the failure in the circuit breaker
                                            let _ = self
                                                .router
                                                .record_result(
                                                    &provider.id,
                                                    app_type_str,
                                                    used_half_open_permit,
                                                    false,
                                                    Some(retry_err.to_string()),
                                                )
                                                .await;
                                        } else {
                                            // Client problem: only release the permit; not recorded in the breaker
                                            self.router
                                                .release_permit_neutral(
                                                    &provider.id,
                                                    app_type_str,
                                                    used_half_open_permit,
                                                )
                                                .await;
                                        }

                                        let mut status = self.status.write().await;
                                        status.failed_requests += 1;
                                        status.last_error = Some(retry_err.to_string());
                                        if status.total_requests > 0 {
                                            status.success_rate = (status.success_requests as f32
                                                / status.total_requests as f32)
                                                * 100.0;
                                        }
                                        return Err(ForwardError {
                                            error: retry_err,
                                            provider: Some(provider.clone()),
                                        });
                                    }
                                }
                            }
                        }
                    }

                    // Check whether to trigger the budget rectifier (Claude/ClaudeAuth providers only)
                    if is_anthropic_provider {
                        let error_message = extract_error_message(&e);
                        if should_rectify_thinking_budget(
                            error_message.as_deref(),
                            &self.rectifier_config,
                        ) {
                            // Already retried: return the error (non-retryable client error)
                            if budget_rectifier_retried {
                                log::warn!(
                                    "[{app_type_str}] [RECT-013] budget rectifier already fired; not retrying again"
                                );
                                self.router
                                    .release_permit_neutral(
                                        &provider.id,
                                        app_type_str,
                                        used_half_open_permit,
                                    )
                                    .await;
                                let mut status = self.status.write().await;
                                status.failed_requests += 1;
                                status.last_error = Some(e.to_string());
                                if status.total_requests > 0 {
                                    status.success_rate = (status.success_requests as f32
                                        / status.total_requests as f32)
                                        * 100.0;
                                }
                                return Err(ForwardError {
                                    error: e,
                                    provider: Some(provider.clone()),
                                });
                            }

                            let budget_rectified = rectify_thinking_budget(&mut provider_body);
                            if !budget_rectified.applied {
                                log::warn!(
                                    "[{app_type_str}] [RECT-014] budget rectifier fired but found nothing to rectify; skipping a pointless retry"
                                );
                                self.router
                                    .release_permit_neutral(
                                        &provider.id,
                                        app_type_str,
                                        used_half_open_permit,
                                    )
                                    .await;
                                let mut status = self.status.write().await;
                                status.failed_requests += 1;
                                status.last_error = Some(e.to_string());
                                if status.total_requests > 0 {
                                    status.success_rate = (status.success_requests as f32
                                        / status.total_requests as f32)
                                        * 100.0;
                                }
                                return Err(ForwardError {
                                    error: e,
                                    provider: Some(provider.clone()),
                                });
                            }

                            log::info!(
                                "[{}] [RECT-010] thinking budget rectifier fired, before={:?}, after={:?}",
                                app_type_str,
                                budget_rectified.before,
                                budget_rectified.after
                            );

                            let _ = std::mem::replace(&mut budget_rectifier_retried, true);

                            // Retry with the same provider (not counted by the circuit breaker)
                            match self
                                .forward(
                                    provider,
                                    endpoint,
                                    &provider_body,
                                    &headers,
                                    &extensions,
                                    adapter.as_ref(),
                                )
                                .await
                            {
                                Ok((response, claude_api_format)) => {
                                    log::info!("[{app_type_str}] [RECT-011] budget rectified retry succeeded");
                                    let _ = self
                                        .router
                                        .record_result(
                                            &provider.id,
                                            app_type_str,
                                            used_half_open_permit,
                                            true,
                                            None,
                                        )
                                        .await;

                                    if !self.pinned {
                                        let mut current_providers =
                                            self.current_providers.write().await;
                                        current_providers.insert(
                                            app_type_str.to_string(),
                                            (provider.id.clone(), provider.name.clone()),
                                        );
                                    }
                                    self.save_codex_login(provider, adapter.as_ref(), app_stays);

                                    {
                                        let mut status = self.status.write().await;
                                        status.success_requests += 1;
                                        status.last_error = None;
                                        let should_switch =
                                            self.current_provider_id_at_start.as_str()
                                                != provider.id.as_str()
                                                && !app_stays;
                                        if should_switch {
                                            status.failover_count += 1;
                                            let fm = self.failover_manager.clone();
                                            let ah = self.app_handle.clone();
                                            let pid = provider.id.clone();
                                            let pname = provider.name.clone();
                                            let at = app_type_str.to_string();
                                            let reason = passed_over.clone();
                                            tokio::spawn(async move {
                                                let _ = fm
                                                    .try_switch(
                                                        ah.as_ref(),
                                                        &at,
                                                        &pid,
                                                        &pname,
                                                        reason,
                                                    )
                                                    .await;
                                            });
                                        }
                                        if status.total_requests > 0 {
                                            status.success_rate = (status.success_requests as f32
                                                / status.total_requests as f32)
                                                * 100.0;
                                        }
                                    }

                                    return Ok(ForwardResult {
                                        response,
                                        provider: provider.clone(),
                                        claude_api_format,
                                    });
                                }
                                Err(retry_err) => {
                                    log::warn!(
                                        "[{app_type_str}] [RECT-012] budget rectified retry still failed: {retry_err}"
                                    );

                                    let is_provider_error =
                                        counts_against_provider(provider, &retry_err);

                                    if is_provider_error {
                                        let _ = self
                                            .router
                                            .record_result(
                                                &provider.id,
                                                app_type_str,
                                                used_half_open_permit,
                                                false,
                                                Some(retry_err.to_string()),
                                            )
                                            .await;
                                    } else {
                                        self.router
                                            .release_permit_neutral(
                                                &provider.id,
                                                app_type_str,
                                                used_half_open_permit,
                                            )
                                            .await;
                                    }

                                    let mut status = self.status.write().await;
                                    status.failed_requests += 1;
                                    status.last_error = Some(retry_err.to_string());
                                    if status.total_requests > 0 {
                                        status.success_rate = (status.success_requests as f32
                                            / status.total_requests as f32)
                                            * 100.0;
                                    }
                                    return Err(ForwardError {
                                        error: retry_err,
                                        provider: Some(provider.clone()),
                                    });
                                }
                            }
                        }
                    }

                    if signature_rectifier_non_retryable_client_error {
                        self.router
                            .release_permit_neutral(
                                &provider.id,
                                app_type_str,
                                used_half_open_permit,
                            )
                            .await;
                        let mut status = self.status.write().await;
                        status.failed_requests += 1;
                        status.last_error = Some(e.to_string());
                        if status.total_requests > 0 {
                            status.success_rate = (status.success_requests as f32
                                / status.total_requests as f32)
                                * 100.0;
                        }
                        return Err(ForwardError {
                            error: e,
                            provider: Some(provider.clone()),
                        });
                    }

                    // Failure: count it against the provider only when it says
                    // something about the provider; otherwise just free the permit.
                    if counts_against_provider(provider, &e) {
                        let _ = self
                            .router
                            .record_result(
                                &provider.id,
                                app_type_str,
                                used_half_open_permit,
                                false,
                                Some(e.to_string()),
                            )
                            .await;
                    } else {
                        self.router
                            .release_permit_neutral(
                                &provider.id,
                                app_type_str,
                                used_half_open_permit,
                            )
                            .await;
                    }

                    // Classify the error
                    let category = categorize_proxy_error(
                        app_type,
                        provider,
                        body.get("model").and_then(Value::as_str),
                        &e,
                    );

                    match category {
                        ErrorCategory::Retryable => {
                            // Retryable: update the error info and try the next provider
                            {
                                let mut status = self.status.write().await;
                                status.last_error =
                                    Some(format!("Provider {} failed: {}", provider.name, e));
                            }

                            let (log_code, log_message) = build_retryable_failure_log(
                                &provider.name,
                                attempted_providers,
                                providers.len(),
                                &e,
                            );
                            log::warn!("[{app_type_str}] [{log_code}] {log_message}");

                            // A refusal that leaves the account at its limit
                            // for this request's model alone says nothing
                            // about its other models.
                            let out_of_the_model = self
                                .out_of_the_model_alone(app_type_str, provider, &body)
                                .await;
                            let moves_app = moves_the_app(provider, &e) && !out_of_the_model;
                            if moves_app && is_pooled_account(provider) {
                                super::account_pool::note_passed_over(&provider.id);
                            }
                            if provider.id == self.current_provider_id_at_start
                                && passed_over.is_none()
                                && !app_stays
                            {
                                if moves_app {
                                    passed_over = Some(switch_reason_for(provider, &e));
                                } else {
                                    log::info!(
                                        "[{app_type_str}] provider={} failed this request for {}; the next account serves it and the app stays on provider={}",
                                        provider.id,
                                        if out_of_the_model {
                                            "a limit of its model alone"
                                        } else {
                                            "something not about the account"
                                        },
                                        provider.id
                                    );
                                    app_stays = true;
                                }
                            }
                            if replaces_reported_error(last_error.as_ref(), &e) {
                                last_error = Some(e);
                                last_provider = Some(provider.clone());
                            }
                            // Try the next provider
                            continue;
                        }
                        ErrorCategory::NonRetryable | ErrorCategory::ClientAbort => {
                            // Not retryable: return the error
                            {
                                let mut status = self.status.write().await;
                                status.failed_requests += 1;
                                status.last_error = Some(e.to_string());
                                if status.total_requests > 0 {
                                    status.success_rate = (status.success_requests as f32
                                        / status.total_requests as f32)
                                        * 100.0;
                                }
                            }
                            return Err(ForwardError {
                                error: e,
                                provider: Some(provider.clone()),
                            });
                        }
                    }
                }
            }
        }

        if attempted_providers == 0 {
            // The provider list is not empty but the circuit breaker rejected them all (typically: the HalfOpen probe slot is taken)
            {
                let mut status = self.status.write().await;
                status.failed_requests += 1;
                status.last_error =
                    Some("No provider is available right now (all circuits are open)".to_string());
                if status.total_requests > 0 {
                    status.success_rate =
                        (status.success_requests as f32 / status.total_requests as f32) * 100.0;
                }
            }
            return Err(ForwardError {
                error: ProxyError::NoAvailableProvider,
                provider: None,
            });
        }

        // Every provider failed
        {
            let mut status = self.status.write().await;
            status.failed_requests += 1;
            status.last_error = Some("Every provider failed".to_string());
            if status.total_requests > 0 {
                status.success_rate =
                    (status.success_requests as f32 / status.total_requests as f32) * 100.0;
            }
        }

        if let Some((log_code, log_message)) =
            build_terminal_failure_log(attempted_providers, providers.len(), last_error.as_ref())
        {
            log::warn!("[{app_type_str}] [{log_code}] {log_message}");
        }

        Err(ForwardError {
            error: last_error.unwrap_or(ProxyError::MaxRetriesExceeded),
            provider: last_provider,
        })
    }

    /// Forwards a single request (through the adapter)
    ///
    /// A ChatGPT-login Codex account gets one more try after a 401, with its
    /// login refreshed first; a usage-limit refusal is noted so the account is
    /// passed over until it resets. A Claude card refused for its balance is
    /// held at its limit until its balance is back.
    async fn forward(
        &self,
        provider: &Provider,
        endpoint: &str,
        body: &Value,
        headers: &axum::http::HeaderMap,
        extensions: &Extensions,
        adapter: &dyn ProviderAdapter,
    ) -> Result<(ProxyResponse, Option<String>), ProxyError> {
        let first = self
            .forward_once(
                provider, endpoint, body, headers, extensions, adapter, false,
            )
            .await;
        let pooled_codex =
            adapter.name() == "Codex" && super::codex_pool::is_chatgpt_provider(provider);
        let pooled_claude = adapter.name() == "Claude"
            && super::providers::ClaudeAdapter::serves_captured_login(provider);
        let result = match first {
            Err(ProxyError::UpstreamError { status: 401, .. }) if pooled_codex || pooled_claude => {
                log::info!(
                    "[{}] provider={} answered 401; refreshing its login and retrying once",
                    adapter.name(),
                    provider.id
                );
                self.forward_once(provider, endpoint, body, headers, extensions, adapter, true)
                    .await
            }
            other => other,
        };
        if adapter.name() == "Claude" {
            note_balance(provider, &result);
        }
        if pooled_codex {
            if let Err(ProxyError::UpstreamError { status, body }) = &result {
                super::codex_pool::record_limit_refusal(&provider.id, *status, body.as_deref());
            }
        }
        if (pooled_codex || pooled_claude) && result.is_err() {
            self.announce_if_signed_out(provider, pooled_codex);
        }
        result
    }

    /// Whether `provider` is at its limit for this request's model alone while
    /// the pool rotates the app's accounts: another account serves the
    /// request, and the app does not move for it.
    async fn out_of_the_model_alone(
        &self,
        app_type: &str,
        provider: &Provider,
        body: &Value,
    ) -> bool {
        let Some(threshold) = self.router.rotating_threshold(app_type).await else {
            return false;
        };
        super::account_pool::at_limit_for_the_model_alone(
            provider,
            body.get("model").and_then(Value::as_str),
            threshold,
            chrono::Utc::now().timestamp(),
        )
    }

    /// Whether `provider`, a relay or API-key card about to serve this request
    /// in place of the subscription account the app is on, serves it only
    /// because every subscription account is at its limit for the request's
    /// model, while the pool rotates the app's accounts and one of them is
    /// still below its limit for other models. The request moves and the app
    /// stays on its account: moved, it would come back on the next request for
    /// another model.
    async fn relay_serves_for_the_model_alone(
        &self,
        app_type: &str,
        provider: &Provider,
        body: &Value,
    ) -> bool {
        if provider.id == self.current_provider_id_at_start || is_pooled_account(provider) {
            return false;
        }
        let Some(threshold) = self.router.rotating_threshold(app_type).await else {
            return false;
        };
        let db = self.router.db();
        let on_an_account = db
            .get_provider_by_id(&self.current_provider_id_at_start, app_type)
            .ok()
            .flatten()
            .is_some_and(|current| is_pooled_account(&current));
        on_an_account
            && db.get_failover_providers(app_type).is_ok_and(|pool| {
                super::account_pool::spent_for_the_model_alone(
                    &pool,
                    body.get("model").and_then(Value::as_str),
                    threshold,
                    chrono::Utc::now().timestamp(),
                )
            })
    }

    /// Puts a ChatGPT-login Codex account's login into Codex's saved login
    /// once it has answered, when it is the account the app is on or moves
    /// to. An account that served one request in place of the app's own
    /// (`app_stays`) leaves the saved login alone.
    fn save_codex_login(
        &self,
        provider: &Provider,
        adapter: &dyn ProviderAdapter,
        app_stays: bool,
    ) {
        let serves_the_app = !app_stays || provider.id == self.current_provider_id_at_start;
        if serves_the_app
            && adapter.name() == "Codex"
            && super::codex_pool::is_chatgpt_provider(provider)
        {
            super::codex_pool::save_login_of_serving_account(self.router.db(), provider);
        }
    }

    /// Tells the window when a pooled account has been refused for good
    /// (its refresh token was rejected), naming the account, so the user
    /// learns why the pool moved off it and that it needs signing in again.
    fn announce_if_signed_out(&self, provider: &Provider, codex: bool) {
        let signed_out = if codex {
            super::codex_pool::needs_sign_in(provider)
        } else {
            super::claude_pool::login_lapsed(provider)
        };
        if !signed_out {
            return;
        }
        if codex {
            super::codex_pool::sign_codex_out_for(provider);
        }
        let account = provider.account_email();
        if let Some(app) = self.app_handle.as_ref() {
            let payload = serde_json::json!({
                "appType": if codex { "codex" } else { "claude" },
                "providerId": provider.id,
                "providerName": provider.name,
                "account": account,
            });
            if let Err(e) = tauri::Emitter::emit(app, "account-needs-sign-in", payload) {
                log::warn!("Could not announce a signed-out account: {e}");
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    async fn forward_once(
        &self,
        provider: &Provider,
        endpoint: &str,
        body: &Value,
        headers: &axum::http::HeaderMap,
        extensions: &Extensions,
        adapter: &dyn ProviderAdapter,
        force_login_refresh: bool,
    ) -> Result<(ProxyResponse, Option<String>), ProxyError> {
        // Extract base_url via the adapter
        let mut base_url = adapter.extract_base_url(provider)?;

        let is_full_url = provider
            .meta
            .as_ref()
            .and_then(|meta| meta.is_full_url)
            .unwrap_or(false);

        // Apply model mapping (independent of format conversion)
        let (mapped_body, _original_model, _mapped_model) =
            super::model_mapper::apply_model_mapping(body.clone(), provider);

        // Aligned with CCH: no proactive thinking rewrite before the request (only the compatibility entry point is kept)
        let mut mapped_body = normalize_thinking_type(mapped_body);

        let claude_oauth = adapter.name() == "Claude"
            && super::providers::ClaudeAdapter::serves_captured_login(provider);
        // The session id this pooled account shows, repeated in a header.
        let mut derived_session: Option<String> = None;
        if claude_oauth {
            if let (Some(uuid), Some(device_id)) = (
                super::claude_pool::account_uuid(provider),
                super::claude_pool::device_id_for(&provider.id),
            ) {
                derived_session = super::claude_pool::patch_identity(
                    &mut mapped_body,
                    &provider.id,
                    uuid,
                    &device_id,
                );
            }
        }

        // Determine the effective endpoint
        // The GitHub Copilot API uses /chat/completions (no /v1 prefix)
        let is_copilot = provider
            .meta
            .as_ref()
            .and_then(|m| m.provider_type.as_deref())
            == Some("github_copilot")
            || base_url.contains("githubcopilot.com");

        // --- Copilot optimizer: body optimization + classification (before format conversion) ---
        // Note: the deterministic ID is also computed here because mapped_body is moved during format conversion
        let copilot_optimization = if is_copilot && self.copilot_optimizer_config.enabled {
            // 1. Tool result merging — must run before classification
            //    Merging turns [tool_result, text] into [tool_result(with text)],
            //    so classification sees agent (all tool_result) rather than user (has a text block)
            if self.copilot_optimizer_config.tool_result_merging {
                mapped_body = super::copilot_optimizer::merge_tool_results(mapped_body);
            }

            // 2. Classify the merged body
            let has_anthropic_beta = headers.contains_key("anthropic-beta");
            let classification = super::copilot_optimizer::classify_request(
                &mapped_body,
                has_anthropic_beta,
                self.copilot_optimizer_config.compact_detection,
            );

            log::debug!(
                "[Copilot] Optimizer classification: initiator={}, is_warmup={}, is_compact={}",
                classification.initiator,
                classification.is_warmup,
                classification.is_compact
            );

            // 3. Warmup downgrade to a small model
            if self.copilot_optimizer_config.warmup_downgrade && classification.is_warmup {
                log::info!(
                    "[Copilot] Warmup request downgraded to model: {}",
                    self.copilot_optimizer_config.warmup_model
                );
                mapped_body["model"] =
                    serde_json::json!(&self.copilot_optimizer_config.warmup_model);
            }

            // Precompute the deterministic request ID (before the body is moved)
            // The session_id comes from body.metadata.user_id or the request headers
            let session_id = body
                .pointer("/metadata/user_id")
                .and_then(|v| v.as_str())
                .or_else(|| headers.get("x-session-id").and_then(|v| v.to_str().ok()))
                .unwrap_or("");
            let det_request_id = if self.copilot_optimizer_config.deterministic_request_id {
                Some(super::copilot_optimizer::deterministic_request_id(
                    &mapped_body,
                    session_id,
                ))
            } else {
                None
            };

            Some((classification, det_request_id))
        } else {
            None
        };

        // GitHub Copilot dynamic endpoint routing
        // Get the cached API endpoint from CopilotAuthManager (supports enterprise and other non-default endpoints)
        if is_copilot && !is_full_url {
            if let Some(app_handle) = &self.app_handle {
                let copilot_state = app_handle.state::<CopilotAuthState>();
                let copilot_auth = copilot_state.0.read().await;

                // Get the linked GitHub account ID from provider.meta
                let account_id = provider
                    .meta
                    .as_ref()
                    .and_then(|m| m.managed_account_id_for("github_copilot"));

                let dynamic_endpoint = match &account_id {
                    Some(id) => copilot_auth.get_api_endpoint(id).await,
                    None => copilot_auth.get_default_api_endpoint().await,
                };

                // Replace only when the dynamic endpoint differs from the current base_url
                if dynamic_endpoint != base_url {
                    log::debug!(
                        "[Copilot] Using dynamic API endpoint: {} (was: {})",
                        dynamic_endpoint,
                        base_url
                    );
                    base_url = dynamic_endpoint;
                }
            }
        }
        let resolved_claude_api_format = if adapter.name() == "Claude" {
            Some(
                self.resolve_claude_api_format(provider, &mapped_body, is_copilot)
                    .await,
            )
        } else {
            None
        };
        let needs_transform = match resolved_claude_api_format.as_deref() {
            Some(api_format) => super::providers::claude_api_format_needs_transform(api_format),
            None => adapter.needs_transform(provider),
        };
        let (effective_endpoint, passthrough_query) =
            if needs_transform && adapter.name() == "Claude" {
                let api_format = resolved_claude_api_format
                    .as_deref()
                    .unwrap_or_else(|| super::providers::get_claude_api_format(provider));
                rewrite_claude_transform_endpoint(endpoint, api_format, is_copilot)
            } else {
                (
                    endpoint.to_string(),
                    split_endpoint_and_query(endpoint)
                        .1
                        .map(ToString::to_string),
                )
            };

        let url = if is_full_url {
            append_query_to_full_url(&base_url, passthrough_query.as_deref())
        } else {
            adapter.build_url(&base_url, &effective_endpoint)
        };

        // Transform the request body (if needed)
        let request_body = if needs_transform {
            if adapter.name() == "Claude" {
                let api_format = resolved_claude_api_format
                    .as_deref()
                    .unwrap_or_else(|| super::providers::get_claude_api_format(provider));
                super::providers::transform_claude_request_for_api_format(
                    mapped_body,
                    provider,
                    api_format,
                )?
            } else {
                adapter.transform_request(mapped_body, provider)?
            }
        } else {
            mapped_body
        };

        // Remove private parameters (fields starting with `_`) so internal data does not leak upstream
        // Uses an empty whitelist by default, removing every _-prefixed field
        let filtered_body = filter_private_params_with_whitelist(request_body, &[]);
        let force_identity_encoding = needs_transform
            || should_force_identity_encoding(&effective_endpoint, &filtered_body, headers);

        // Get the auth headers (prepared up front for in-place replacement)
        let mut auth_headers = if let Some(mut auth) = adapter.extract_auth(provider) {
            // GitHub Copilot special case: get the real token from CopilotAuthManager
            if auth.strategy == AuthStrategy::GitHubCopilot {
                if let Some(app_handle) = &self.app_handle {
                    let copilot_state = app_handle.state::<CopilotAuthState>();
                    let copilot_auth: tokio::sync::RwLockReadGuard<'_, CopilotAuthManager> =
                        copilot_state.0.read().await;

                    // Get the linked GitHub account ID from provider.meta (multi-account support)
                    let account_id = provider
                        .meta
                        .as_ref()
                        .and_then(|m| m.managed_account_id_for("github_copilot"));

                    // Get the token for that account ID (backward compatible: without an account ID, use the first account)
                    let token_result = match &account_id {
                        Some(id) => {
                            log::debug!("[Copilot] Getting token for account {id}");
                            copilot_auth.get_valid_token_for_account(id).await
                        }
                        None => {
                            log::debug!("[Copilot] Getting token for the default account");
                            copilot_auth.get_valid_token().await
                        }
                    };

                    match token_result {
                        Ok(token) => {
                            auth = AuthInfo::new(token, AuthStrategy::GitHubCopilot);
                            log::debug!(
                                "[Copilot] Got Copilot token (account={})",
                                account_id.as_deref().unwrap_or("default")
                            );
                        }
                        Err(e) => {
                            log::error!(
                                "[Copilot] Failed to get Copilot token (account={}): {e}",
                                account_id.as_deref().unwrap_or("default")
                            );
                            return Err(ProxyError::AuthError(format!(
                                "GitHub Copilot authentication failed: {e}"
                            )));
                        }
                    }
                } else {
                    log::error!("[Copilot] AppHandle unavailable");
                    return Err(ProxyError::AuthError(
                        "GitHub Copilot authentication is unavailable (no AppHandle)".to_string(),
                    ));
                }
            }
            if auth.strategy == AuthStrategy::ChatGpt {
                super::account_pool::ensure_exit_allowed(
                    self.router.db(),
                    provider,
                    super::codex_pool::EXIT_TRACE_URL,
                )
                .await?;
                let credentials = super::codex_pool::credentials_for(
                    self.router.db(),
                    provider,
                    force_login_refresh,
                )
                .await?;
                let mut chatgpt_headers = vec![(
                    http::header::AUTHORIZATION,
                    http::HeaderValue::from_str(&format!("Bearer {}", credentials.access_token))
                        .map_err(|e| ProxyError::AuthError(format!("invalid access token: {e}")))?,
                )];
                if let Some(account_id) = credentials.account_id.as_deref() {
                    if let Ok(value) = http::HeaderValue::from_str(account_id) {
                        chatgpt_headers
                            .push((http::HeaderName::from_static("chatgpt-account-id"), value));
                    }
                }
                chatgpt_headers
            } else if auth.strategy == AuthStrategy::ClaudeOAuth {
                super::account_pool::ensure_exit_allowed(
                    self.router.db(),
                    provider,
                    super::claude_pool::EXIT_TRACE_URL,
                )
                .await?;
                let token =
                    super::claude_pool::access_token_for(provider, force_login_refresh).await?;
                vec![(
                    http::header::AUTHORIZATION,
                    http::HeaderValue::from_str(&format!("Bearer {token}"))
                        .map_err(|e| ProxyError::AuthError(format!("invalid access token: {e}")))?,
                )]
            } else {
                adapter.get_auth_headers(&auth)
            }
        } else {
            Vec::new()
        };
        // The account id Codex sent names its own login, not the one presented.
        let replaces_account_id = auth_headers
            .iter()
            .any(|(name, _)| name.as_str() == "chatgpt-account-id");

        // --- Copilot optimizer: dynamic header injection ---
        if let Some((ref classification, ref det_request_id)) = copilot_optimization {
            for (name, value) in auth_headers.iter_mut() {
                match name.as_str() {
                    "x-initiator" if self.copilot_optimizer_config.request_classification => {
                        *value = http::HeaderValue::from_static(classification.initiator);
                    }
                    "x-request-id" | "x-agent-task-id" => {
                        if let Some(ref det_id) = det_request_id {
                            if let Ok(hv) = http::HeaderValue::from_str(det_id) {
                                *value = hv;
                            }
                        }
                    }
                    _ => {}
                }
            }
        }

        // Copilot fingerprint header names (injected by get_auth_headers; must be deduplicated against the original headers)
        let copilot_fingerprint_headers: &[&str] = if is_copilot {
            &[
                "user-agent",
                "editor-version",
                "editor-plugin-version",
                "copilot-integration-id",
                "x-github-api-version",
                "openai-intent",
                // Newer headers
                "x-initiator",
                "x-interaction-type",
                "x-vscode-user-agent-library-version",
                "x-request-id",
                "x-agent-task-id",
            ]
        } else {
            &[]
        };

        // Precompute the upstream host value (to replace the host header in place)
        let upstream_host = url
            .parse::<http::Uri>()
            .ok()
            .and_then(|u| u.authority().map(|a| a.to_string()));

        // Precompute the anthropic-beta value (Claude only)
        let anthropic_beta_value = if adapter.name() == "Claude" {
            const CLAUDE_CODE_BETA: &str = "claude-code-20250219";
            let mut required = vec![CLAUDE_CODE_BETA];
            if claude_oauth {
                required.push(super::claude_pool::OAUTH_BETA);
            }
            let mut value = headers
                .get("anthropic-beta")
                .and_then(|b| b.to_str().ok())
                .map(str::to_string)
                .unwrap_or_default();
            for beta in required {
                if !value.split(',').any(|b| b.trim() == beta) {
                    value = if value.is_empty() {
                        beta.to_string()
                    } else {
                        format!("{beta},{value}")
                    };
                }
            }
            Some(value)
        } else {
            None
        };

        // ============================================================
        // Build an ordered HeaderMap — replace in place, keeping the client's original order
        // ============================================================
        let mut ordered_headers = http::HeaderMap::new();
        let mut saw_auth = false;
        let mut saw_accept_encoding = false;
        let mut saw_anthropic_beta = false;
        let mut saw_anthropic_version = false;

        for (key, value) in headers {
            let key_str = key.as_str();

            // --- host — replaced in place with the upstream host (keeps the client's original position) ---
            if key_str.eq_ignore_ascii_case("host") {
                if let Some(ref host_val) = upstream_host {
                    if let Ok(hv) = http::HeaderValue::from_str(host_val) {
                        ordered_headers.append(key.clone(), hv);
                    }
                }
                continue;
            }

            if replaces_account_id && key_str.eq_ignore_ascii_case("chatgpt-account-id") {
                continue;
            }

            // --- connection / tracing / CDN headers — always skipped ---
            // content-encoding: the body below is always re-serialized plain JSON,
            // whatever encoding the client sent it in.
            if matches!(
                key_str,
                "content-length"
                    | "content-encoding"
                    | "transfer-encoding"
                    | "x-forwarded-host"
                    | "x-forwarded-port"
                    | "x-forwarded-proto"
                    | "forwarded"
                    | "cf-connecting-ip"
                    | "cf-ipcountry"
                    | "cf-ray"
                    | "cf-visitor"
                    | "true-client-ip"
                    | "fastly-client-ip"
                    | "x-azure-clientip"
                    | "x-azure-fdid"
                    | "x-azure-ref"
                    | "akamai-origin-hop"
                    | "x-akamai-config-log-detail"
                    | "x-request-id"
                    | "x-correlation-id"
                    | "x-trace-id"
                    | "x-amzn-trace-id"
                    | "x-b3-traceid"
                    | "x-b3-spanid"
                    | "x-b3-parentspanid"
                    | "x-b3-sampled"
                    | "traceparent"
                    | "tracestate"
            ) {
                continue;
            }

            // --- auth headers — replaced with the adapter's auth headers (in the original position) ---
            if key_str.eq_ignore_ascii_case("authorization")
                || key_str.eq_ignore_ascii_case("x-api-key")
                || key_str.eq_ignore_ascii_case("x-goog-api-key")
            {
                if !saw_auth {
                    saw_auth = true;
                    for (ah_name, ah_value) in &auth_headers {
                        ordered_headers.append(ah_name.clone(), ah_value.clone());
                    }
                }
                continue;
            }

            // --- accept-encoding — forced to identity on the transform / SSE path, otherwise kept ---
            if key_str.eq_ignore_ascii_case("accept-encoding") {
                if !saw_accept_encoding {
                    saw_accept_encoding = true;
                    if force_identity_encoding {
                        ordered_headers.append(
                            http::header::ACCEPT_ENCODING,
                            http::HeaderValue::from_static("identity"),
                        );
                    } else {
                        ordered_headers.append(key.clone(), value.clone());
                    }
                }
                continue;
            }

            // --- anthropic-beta — replaced with the rebuilt value (always includes the claude-code marker) ---
            if key_str.eq_ignore_ascii_case("anthropic-beta") {
                if !saw_anthropic_beta {
                    saw_anthropic_beta = true;
                    if let Some(ref beta_val) = anthropic_beta_value {
                        if let Ok(hv) = http::HeaderValue::from_str(beta_val) {
                            ordered_headers.append("anthropic-beta", hv);
                        }
                    }
                }
                continue;
            }

            // --- anthropic-version — pass the client's value through ---
            if key_str.eq_ignore_ascii_case("anthropic-version") {
                saw_anthropic_version = true;
                ordered_headers.append(key.clone(), value.clone());
                continue;
            }

            // --- Claude Code's session header — the session id derived for this account ---
            if key_str.eq_ignore_ascii_case("x-claude-code-session-id") {
                match derived_session.as_deref().map(http::HeaderValue::from_str) {
                    Some(Ok(hv)) => {
                        ordered_headers.append(key.clone(), hv);
                    }
                    _ if claude_oauth => {}
                    _ => {
                        ordered_headers.append(key.clone(), value.clone());
                    }
                }
                continue;
            }

            // --- Copilot fingerprint headers — skipped (supplied by auth_headers) ---
            if copilot_fingerprint_headers
                .iter()
                .any(|h| key_str.eq_ignore_ascii_case(h))
            {
                continue;
            }

            // --- default: pass through ---
            ordered_headers.append(key.clone(), value.clone());
        }

        // If the original request had no auth header, append it at the end
        if !saw_auth && !auth_headers.is_empty() {
            for (ah_name, ah_value) in &auth_headers {
                ordered_headers.append(ah_name.clone(), ah_value.clone());
            }
        }

        // The transform / SSE path adds identity when missing; plain passthrough does not add accept-encoding
        if !saw_accept_encoding && force_identity_encoding {
            ordered_headers.append(
                http::header::ACCEPT_ENCODING,
                http::HeaderValue::from_static("identity"),
            );
        }

        // If the original request had no anthropic-beta and there is a value to add, append it
        if !saw_anthropic_beta {
            if let Some(ref beta_val) = anthropic_beta_value {
                if let Ok(hv) = http::HeaderValue::from_str(beta_val) {
                    ordered_headers.append("anthropic-beta", hv);
                }
            }
        }

        // anthropic-version: add the default only when missing
        if adapter.name() == "Claude" && !saw_anthropic_version {
            ordered_headers.append(
                "anthropic-version",
                http::HeaderValue::from_static("2023-06-01"),
            );
        }

        // Serialize the request body
        let body_bytes = serde_json::to_vec(&filtered_body)
            .map_err(|e| ProxyError::Internal(format!("Failed to serialize request body: {e}")))?;

        // Make sure content-type is present
        if !ordered_headers.contains_key(http::header::CONTENT_TYPE) {
            ordered_headers.insert(
                http::header::CONTENT_TYPE,
                http::HeaderValue::from_static("application/json"),
            );
        }

        // Log the request
        let tag = adapter.name();
        let request_model = filtered_body
            .get("model")
            .and_then(|v| v.as_str())
            .unwrap_or("<none>");
        log::info!("[{tag}] >>> Request URL: {url} (model={request_model})");
        if log::log_enabled!(log::Level::Debug) {
            log::debug!(
                "[{tag}] >>> Request body ({} bytes): {}",
                body_bytes.len(),
                String::from_utf8_lossy(&body_bytes)
            );
        }

        // Determine the timeout
        let timeout = if self.non_streaming_timeout.is_zero() {
            std::time::Duration::from_secs(600) // default 600 seconds
        } else {
            self.non_streaming_timeout
        };

        // Resolve the upstream proxy URL (provider's own proxy > global proxy > none)
        let proxy_config = provider.meta.as_ref().and_then(|m| m.proxy_config.as_ref());
        let route =
            super::http_client::resolve_route(proxy_config).map_err(ProxyError::ForwardFailed)?;
        let upstream_proxy_url = match &route {
            super::outbound_route::OutboundRoute::Proxy(url) => Some(url.as_str()),
            _ => None,
        };

        // SOCKS5 proxies do not support CONNECT tunnels, so reqwest is needed
        let is_socks_proxy = upstream_proxy_url
            .as_deref()
            .map(|u| u.starts_with("socks5"))
            .unwrap_or(false);

        let uri: http::Uri = url
            .parse()
            .map_err(|e| ProxyError::ForwardFailed(format!("Invalid URL '{url}': {e}")))?;

        // Send the request
        let response =
            if is_socks_proxy || matches!(route, super::outbound_route::OutboundRoute::Tun(_)) {
                // SOCKS5 proxy: reqwest only (header case is not preserved)
                log::debug!("[Forwarder] Using reqwest for SOCKS5 proxy");
                let client = super::http_client::build_client_for_route(&route, false)
                    .map_err(ProxyError::ForwardFailed)?;
                let mut request = client.post(&url);
                if !self.non_streaming_timeout.is_zero() {
                    request = request.timeout(self.non_streaming_timeout);
                }
                for (key, value) in &ordered_headers {
                    request = request.header(key, value);
                }
                let reqwest_resp = request.body(body_bytes).send().await.map_err(|e| {
                    if e.is_timeout() {
                        ProxyError::Timeout(format!("The request timed out: {e}"))
                    } else if e.is_connect() {
                        ProxyError::ForwardFailed(format!("Could not connect: {e}"))
                    } else {
                        ProxyError::ForwardFailed(e.to_string())
                    }
                })?;
                ProxyResponse::Reqwest(reqwest_resp)
            } else {
                // HTTP proxy or direct: hyper raw write (preserves header case)
                // With an HTTP proxy, hyper_client tunnels through it with CONNECT
                super::hyper_client::send_request(
                    uri,
                    http::Method::POST,
                    ordered_headers,
                    extensions.clone(),
                    body_bytes,
                    timeout,
                    upstream_proxy_url,
                )
                .await?
            };

        // Check the response status
        let status = response.status();

        // A pooled account reports its quota on every answer, refusals included.
        if claude_oauth {
            let model = Some(request_model).filter(|m| *m != "<none>");
            super::claude_pool::record_quota(&provider.id, model, response.headers());
        } else if adapter.name() == "Codex" && super::codex_pool::is_chatgpt_provider(provider) {
            super::codex_pool::record_quota(&provider.id, response.headers());
        }

        if status.is_success() {
            Ok((response, resolved_claude_api_format))
        } else {
            let status_code = status.as_u16();
            let body_text = String::from_utf8(response.bytes().await?.to_vec()).ok();

            Err(ProxyError::UpstreamError {
                status: status_code,
                body: body_text,
            })
        }
    }

    async fn resolve_claude_api_format(
        &self,
        provider: &Provider,
        body: &Value,
        is_copilot: bool,
    ) -> String {
        if !is_copilot {
            return super::providers::get_claude_api_format(provider).to_string();
        }

        let model = body.get("model").and_then(|value| value.as_str());
        if let Some(model_id) = model {
            if self
                .is_copilot_openai_vendor_model(provider, model_id)
                .await
            {
                return "openai_responses".to_string();
            }
        }

        "openai_chat".to_string()
    }

    async fn is_copilot_openai_vendor_model(&self, provider: &Provider, model_id: &str) -> bool {
        let Some(app_handle) = &self.app_handle else {
            log::debug!("[Copilot] AppHandle unavailable, fallback to chat/completions");
            return false;
        };

        let copilot_state = app_handle.state::<CopilotAuthState>();
        let copilot_auth = copilot_state.0.read().await;
        let account_id = provider
            .meta
            .as_ref()
            .and_then(|m| m.managed_account_id_for("github_copilot"));

        let vendor_result = match account_id.as_deref() {
            Some(id) => {
                copilot_auth
                    .get_model_vendor_for_account(id, model_id)
                    .await
            }
            None => copilot_auth.get_model_vendor(model_id).await,
        };

        match vendor_result {
            Ok(Some(vendor)) => vendor.eq_ignore_ascii_case("openai"),
            Ok(None) => {
                log::debug!(
                    "[Copilot] Model vendor unavailable for {model_id}, fallback to chat/completions"
                );
                false
            }
            Err(err) => {
                log::warn!(
                    "[Copilot] Failed to resolve model vendor for {model_id}, fallback to chat/completions: {err}"
                );
                false
            }
        }
    }
}

/// Claude changes accounts only for exhausted quota, a balance used up, or a
/// login that needs a new sign-in (refused or past its deadline). A
/// connection, request or service error is returned from the account that
/// was selected.
fn categorize_proxy_error(
    app_type: &AppType,
    provider: &Provider,
    model: Option<&str>,
    error: &ProxyError,
) -> ErrorCategory {
    if matches!(app_type, AppType::Claude) {
        return if is_claude_quota_refusal(provider, model, error)
            || is_balance_refusal(error)
            || is_claude_lapsed_login(provider, error)
        {
            ErrorCategory::Retryable
        } else {
            ErrorCategory::NonRetryable
        };
    }
    if is_codex_capacity_refusal(provider, error) {
        return ErrorCategory::NonRetryable;
    }
    match error {
        // Network and upstream errors: always try the next provider
        ProxyError::Timeout(_) => ErrorCategory::Retryable,
        ProxyError::ForwardFailed(_) => ErrorCategory::Retryable,
        ProxyError::ProviderUnhealthy(_) => ErrorCategory::Retryable,
        // Upstream HTTP error: try the next provider whatever the status code
        // Reason: providers have different limits and auth, so a 4xx from one provider
        // does not mean the others will fail
        ProxyError::UpstreamError { .. } => ErrorCategory::Retryable,
        // Provider-level config/transform problem: another provider may well succeed
        ProxyError::ConfigError(_) => ErrorCategory::Retryable,
        ProxyError::TransformError(_) => ErrorCategory::Retryable,
        ProxyError::AuthError(_) => ErrorCategory::Retryable,
        ProxyError::StreamIdleTimeout(_) => ErrorCategory::Retryable,
        // No available provider: every provider has been tried; cannot retry
        ProxyError::NoAvailableProvider => ErrorCategory::NonRetryable,
        // Other errors (database/internal, etc.): switching provider will not fix them
        _ => ErrorCategory::NonRetryable,
    }
}

fn is_claude_quota_refusal(provider: &Provider, model: Option<&str>, error: &ProxyError) -> bool {
    let ProxyError::UpstreamError { status: 429, body } = error else {
        return false;
    };
    // Unified quota headers have already been recorded by the single-request
    // forwarder. Use the actual limit, not the early-rotation threshold.
    if super::account_pool::is_spent(&provider.id, model, 100, chrono::Utc::now().timestamp()) {
        return true;
    }
    // Anthropic sometimes omits quota headers on this account-level refusal.
    // A generic per-minute 429 is left on the selected account.
    body.as_deref()
        .and_then(|s| serde_json::from_str::<Value>(s).ok())
        .and_then(|v| v.get("error")?.get("message")?.as_str().map(str::to_owned))
        .is_some_and(|message| {
            let message = message.to_lowercase();
            message.contains("account's rate limit")
                || message.contains("usage limit")
                || message.contains("quota")
        })
}

/// What a relay's refusal for a balance used up says, lowercased: KuaiAPI's
/// two answers (403 `{"error":{"message":"insufficient
/// balance","type":"billing_error"}}` and `{"code":"INSUFFICIENT_BALANCE"}`),
/// Anthropic's `billing_error`, and new-api's (403 "用户额度不足"
/// with what is left, `insufficient_user_quota`, and its pre-charge refusal
/// "预扣费额度失败" when a request costs more than is left).
const BALANCE_REFUSALS: &[&str] = &[
    "billing_error",
    "insufficient balance",
    "insufficient_balance",
    "insufficient account balance",
    "insufficient_user_quota",
    "额度不足",
    "余额不足",
    "预扣费额度失败",
];

/// A refusal because the balance behind the card's key is used up. Like
/// exhausted quota, it moves the request, and the app, to the next account.
fn is_balance_refusal(error: &ProxyError) -> bool {
    let ProxyError::UpstreamError {
        status: 402 | 403,
        body: Some(body),
    } = error
    else {
        return false;
    };
    let body = body.to_lowercase();
    BALANCE_REFUSALS.iter().any(|said| body.contains(said))
}

/// Holds a Claude card refused for its balance at its limit, and reads the
/// balance left then. Only a balance read ends the hold: a relay low on
/// balance still serves small requests while it refuses larger ones, and
/// requests sent before the refusal go on answering after it.
fn note_balance(provider: &Provider, result: &Result<(ProxyResponse, Option<String>), ProxyError>) {
    let Err(error) = result else {
        return;
    };
    if is_balance_refusal(error)
        && super::account_pool::record_out_of_balance(&provider.id, chrono::Utc::now().timestamp())
    {
        tokio::spawn(super::quota_recheck::read_balance_at_refusal(
            provider.clone(),
        ));
    }
}

/// A Claude card's login failed and it needs a new sign-in: Anthropic refused
/// its refresh token or the token is past its deadline. Like exhausted quota,
/// that moves the request, and the app, to the next account.
fn is_claude_lapsed_login(provider: &Provider, error: &ProxyError) -> bool {
    matches!(
        error,
        ProxyError::AuthError(_) | ProxyError::UpstreamError { status: 401, .. }
    ) && super::claude_pool::login_lapsed(provider)
}

/// A 429 refusing a ChatGPT-login Codex account because the backend is at
/// capacity, not for the account's usage. Every account would get it, so it
/// goes back to Codex, which waits and retries as it would without Switchy.
fn is_codex_capacity_refusal(provider: &Provider, error: &ProxyError) -> bool {
    let ProxyError::UpstreamError { status: 429, body } = error else {
        return false;
    };
    super::codex_pool::is_chatgpt_provider(provider)
        && !super::codex_pool::is_usage_limit_refusal(429, body.as_deref())
}

/// Extracts the error message from a ProxyError
fn extract_error_message(error: &ProxyError) -> Option<String> {
    match error {
        ProxyError::UpstreamError { body, .. } => body.clone(),
        _ => Some(error.to_string()),
    }
}

/// Whether the provider is Bedrock (via the CLAUDE_CODE_USE_BEDROCK environment variable)
fn is_bedrock_provider(provider: &Provider) -> bool {
    provider
        .settings_config
        .get("env")
        .and_then(|e| e.get("CLAUDE_CODE_USE_BEDROCK"))
        .and_then(|v| v.as_str())
        .map(|v| v == "1")
        .unwrap_or(false)
}

/// Whether a failed request says something about the provider itself, so it
/// counts toward its health and circuit breaker: a refused login, a server
/// error, a timeout or a dropped connection. Errors the request caused (400,
/// 404, 413, ...) and rate limits (429, which also hit every account at once
/// when the request itself is too large) still move on to the next provider
/// but leave this one's health alone.
///
/// A pooled subscription account reaches the same host over the same route as
/// every other account in its pool, so a timeout, a dropped connection or a
/// refused exit check there is about this machine's network, not the account:
/// counting it would open every account's breaker on one network drop.
fn counts_against_provider(provider: &Provider, error: &ProxyError) -> bool {
    match error {
        ProxyError::Timeout(_)
        | ProxyError::ForwardFailed(_)
        | ProxyError::StreamIdleTimeout(_) => !shares_pool_route(provider),
        ProxyError::ProviderUnhealthy(_) | ProxyError::AuthError(_) => true,
        ProxyError::UpstreamError { status, .. } => {
            *status >= 500 || *status == 401 || *status == 403
        }
        _ => false,
    }
}

/// How long to wait before retrying a provider after a passing fault.
const PASSING_FAULT_RETRY_DELAY: std::time::Duration = std::time::Duration::from_secs(1);

/// A fault that usually clears within a second and says nothing about the
/// account: a dropped or refused connection, or a gateway in front of the
/// upstream answering 502, 503 or 504 ("upstream connect error or
/// disconnect/reset before headers"). A timeout is left out: retrying it would
/// double an already long wait before the next provider is tried.
fn is_passing_fault(error: &ProxyError) -> bool {
    match error {
        ProxyError::ForwardFailed(_) => true,
        ProxyError::UpstreamError { status, .. } => matches!(status, 502..=504),
        _ => false,
    }
}

/// Whether `next` becomes the error the app sees if every provider fails.
/// A login Switchy cannot use is refused before anything is sent, so it says
/// nothing about the request; reported over a dropped connection or a rate
/// limit from an account that was tried, it would send the user to sign in
/// again (Claude Code answers a 401 with "Please run /login") instead of
/// letting the app retry. It is reported only when no account got further.
fn replaces_reported_error(current: Option<&ProxyError>, next: &ProxyError) -> bool {
    current.is_none() || !matches!(next, ProxyError::AuthError(_))
}

/// A subscription account served from its stored login over the shared
/// outbound route, rather than through a proxy of its own.
fn shares_pool_route(provider: &Provider) -> bool {
    let own_route = provider
        .meta
        .as_ref()
        .and_then(|m| m.proxy_config.as_ref())
        .is_some_and(|c| c.enabled);
    !own_route && is_pooled_account(provider)
}

/// Whether a failed request moves the app off `provider` when the next
/// account serves it. For a pooled account only a failure about the account
/// does: its login, its quota, its server or its own route. A request
/// upstream refused for itself (400, 404, 413, ...) or a passing fault of the
/// network every account shares is served by the next account while the app
/// stays on its own; moving the app for it sent the pool back the next time
/// rotation ordered the accounts, seconds later.
/// Any failure moves the app off another provider, as the switching order
/// does not reorder those.
pub(super) fn moves_the_app(provider: &Provider, error: &ProxyError) -> bool {
    !is_pooled_account(provider)
        || counts_against_provider(provider, error)
        || switch_reason_for(provider, error).0 != SwitchReason::Failover
}

/// Why a failed request moved the pool off `provider`, for the switch history.
pub(super) fn switch_reason_for(provider: &Provider, error: &ProxyError) -> (SwitchReason, String) {
    let summary = summarize_proxy_error(error);
    let signed_out =
        super::codex_pool::needs_sign_in(provider) || super::claude_pool::login_lapsed(provider);
    let reason = if signed_out {
        SwitchReason::SignedOut
    } else if (matches!(error, ProxyError::UpstreamError { status: 429, .. })
        && !is_codex_capacity_refusal(provider, error))
        || is_balance_refusal(error)
    {
        SwitchReason::Limit
    } else {
        SwitchReason::Failover
    };
    (reason, summary)
}

fn build_retryable_failure_log(
    provider_name: &str,
    attempted_providers: usize,
    total_providers: usize,
    error: &ProxyError,
) -> (&'static str, String) {
    let error_summary = summarize_proxy_error(error);

    if total_providers <= 1 {
        (
            log_fwd::SINGLE_PROVIDER_FAILED,
            format!("Provider {provider_name} request failed: {error_summary}"),
        )
    } else {
        (
            log_fwd::PROVIDER_FAILED_RETRY,
            format!(
                "Provider {provider_name} failed, trying the next one ({attempted_providers}/{total_providers}): {error_summary}"
            ),
        )
    }
}

fn build_terminal_failure_log(
    attempted_providers: usize,
    total_providers: usize,
    last_error: Option<&ProxyError>,
) -> Option<(&'static str, String)> {
    if total_providers <= 1 {
        return None;
    }

    let error_summary = last_error
        .map(summarize_proxy_error)
        .unwrap_or_else(|| "unknown error".to_string());

    Some((
        log_fwd::ALL_PROVIDERS_FAILED,
        format!(
            "Tried {attempted_providers}/{total_providers} providers, all failed. Last error: {error_summary}"
        ),
    ))
}

fn summarize_proxy_error(error: &ProxyError) -> String {
    match error {
        ProxyError::UpstreamError { status, body } => {
            let body_summary = body
                .as_deref()
                .map(summarize_upstream_body)
                .filter(|summary| !summary.is_empty());

            match body_summary {
                Some(summary) => format!("upstream HTTP {status}: {summary}"),
                None => format!("upstream HTTP {status}"),
            }
        }
        ProxyError::Timeout(message) => {
            format!(
                "request timed out: {}",
                summarize_text_for_log(message, 180)
            )
        }
        ProxyError::ForwardFailed(message) => {
            format!(
                "request forwarding failed: {}",
                summarize_text_for_log(message, 180)
            )
        }
        ProxyError::TransformError(message) => {
            format!(
                "response conversion failed: {}",
                summarize_text_for_log(message, 180)
            )
        }
        ProxyError::ConfigError(message) => {
            format!(
                "configuration error: {}",
                summarize_text_for_log(message, 180)
            )
        }
        ProxyError::AuthError(message) => {
            format!(
                "authentication failed: {}",
                summarize_text_for_log(message, 180)
            )
        }
        _ => summarize_text_for_log(&error.to_string(), 180),
    }
}

fn summarize_upstream_body(body: &str) -> String {
    if let Ok(json_body) = serde_json::from_str::<Value>(body) {
        if let Some(message) = extract_json_error_message(&json_body) {
            return summarize_text_for_log(&message, 180);
        }

        if let Ok(compact_json) = serde_json::to_string(&json_body) {
            return summarize_text_for_log(&compact_json, 180);
        }
    }

    summarize_text_for_log(body, 180)
}

fn extract_json_error_message(body: &Value) -> Option<String> {
    let candidates = [
        body.pointer("/error/message"),
        body.pointer("/message"),
        body.pointer("/detail"),
        body.pointer("/error"),
    ];

    candidates
        .into_iter()
        .flatten()
        .find_map(|value| value.as_str().map(ToString::to_string))
}

fn split_endpoint_and_query(endpoint: &str) -> (&str, Option<&str>) {
    endpoint
        .split_once('?')
        .map_or((endpoint, None), |(path, query)| (path, Some(query)))
}

fn strip_beta_query(query: Option<&str>) -> Option<String> {
    let filtered = query.map(|query| {
        query
            .split('&')
            .filter(|pair| !pair.is_empty() && !pair.starts_with("beta="))
            .collect::<Vec<_>>()
            .join("&")
    });

    match filtered.as_deref() {
        Some("") | None => None,
        Some(_) => filtered,
    }
}

fn is_claude_messages_path(path: &str) -> bool {
    matches!(path, "/v1/messages" | "/claude/v1/messages")
}

fn rewrite_claude_transform_endpoint(
    endpoint: &str,
    api_format: &str,
    is_copilot: bool,
) -> (String, Option<String>) {
    let (path, query) = split_endpoint_and_query(endpoint);
    let passthrough_query = if is_claude_messages_path(path) {
        strip_beta_query(query)
    } else {
        query.map(ToString::to_string)
    };

    if !is_claude_messages_path(path) {
        return (endpoint.to_string(), passthrough_query);
    }

    let target_path = if is_copilot && api_format == "openai_responses" {
        "/v1/responses"
    } else if is_copilot {
        "/chat/completions"
    } else if api_format == "openai_responses" {
        "/v1/responses"
    } else {
        "/v1/chat/completions"
    };

    let rewritten = match passthrough_query.as_deref() {
        Some(query) if !query.is_empty() => format!("{target_path}?{query}"),
        _ => target_path.to_string(),
    };

    (rewritten, passthrough_query)
}

fn append_query_to_full_url(base_url: &str, query: Option<&str>) -> String {
    match query {
        Some(query) if !query.is_empty() => {
            if base_url.contains('?') {
                format!("{base_url}&{query}")
            } else {
                format!("{base_url}?{query}")
            }
        }
        _ => base_url.to_string(),
    }
}

fn should_force_identity_encoding(
    endpoint: &str,
    body: &Value,
    headers: &axum::http::HeaderMap,
) -> bool {
    if body
        .get("stream")
        .and_then(|value| value.as_bool())
        .unwrap_or(false)
    {
        return true;
    }

    if endpoint.contains("streamGenerateContent") || endpoint.contains("alt=sse") {
        return true;
    }

    headers
        .get(axum::http::header::ACCEPT)
        .and_then(|value| value.to_str().ok())
        .map(|accept| accept.contains("text/event-stream"))
        .unwrap_or(false)
}

fn summarize_text_for_log(text: &str, max_chars: usize) -> String {
    let normalized = text.split_whitespace().collect::<Vec<_>>().join(" ");
    let trimmed = normalized.trim();

    if trimmed.chars().count() <= max_chars {
        return trimmed.to_string();
    }

    let truncated: String = trimmed.chars().take(max_chars).collect();
    let truncated = truncated.trim_end();
    format!("{truncated}...")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn claude_fails_over_only_for_exhausted_quota() {
        let mut provider = pooled_claude_account(true);
        provider.id = "claude-quota-classification".into();
        let quota = ProxyError::UpstreamError {
            status: 429,
            body: Some(r#"{"error":{"type":"rate_limit_error","message":"This request would exceed your account's rate limit. Please try again later."}}"#.into()),
        };
        assert_eq!(
            categorize_proxy_error(&AppType::Claude, &provider, None, &quota),
            ErrorCategory::Retryable
        );
        for error in [
            ProxyError::ForwardFailed("connection refused".into()),
            ProxyError::Timeout("timed out".into()),
            ProxyError::AuthError("needs sign-in".into()),
            ProxyError::ConfigError("bad config".into()),
            ProxyError::StreamIdleTimeout(90),
            ProxyError::UpstreamError { status: 429, body: Some(r#"{"error":{"type":"rate_limit_error","message":"Too many requests per minute"}}"#.into()) },
            ProxyError::UpstreamError { status: 429, body: None },
        ] {
            assert_eq!(categorize_proxy_error(&AppType::Claude, &provider, None, &error), ErrorCategory::NonRetryable, "{error}");
        }
        for status in [400, 401, 403, 413, 500, 502, 503, 504, 529] {
            let error = ProxyError::UpstreamError { status, body: None };
            assert_eq!(
                categorize_proxy_error(&AppType::Claude, &provider, None, &error),
                ErrorCategory::NonRetryable
            );
        }
        let error = ProxyError::ForwardFailed("connection refused".into());
        assert_eq!(
            categorize_proxy_error(&AppType::Codex, &provider, None, &error),
            ErrorCategory::Retryable
        );

        let mut headers = http::HeaderMap::new();
        headers.insert(
            "anthropic-ratelimit-unified-status",
            "rejected".parse().unwrap(),
        );
        super::super::claude_pool::record_quota(&provider.id, None, &headers);
        assert!(is_claude_quota_refusal(
            &provider,
            None,
            &ProxyError::UpstreamError {
                status: 429,
                body: None
            }
        ));
        assert!(!is_claude_quota_refusal(&provider, None, &error));
    }

    // A relay answering Claude's requests 403 "insufficient balance" used to
    // keep Claude on it.
    #[test]
    fn a_relay_refusing_for_its_balance_moves_claude_on() {
        let relay = test_provider(None, None);
        for body in [
            r#"{"error":{"message":"insufficient balance","type":"billing_error"},"type":"error"}"#,
            r#"{"code":"INSUFFICIENT_BALANCE","message":"Insufficient account balance"}"#,
            r#"{"error":{"type":"new_api_error","message":"用户额度不足, 剩余额度: ＄-0.054000 (request id: 20261118012500764116341jyQ8YL6A)"},"type":"error"}"#,
            r#"{"error":{"type":"new_api_error","message":"预扣费额度失败, 用户剩余额度: ＄0.009620, 需要预扣费额度: ＄0.010422 (request id: 20261118064448377748985VtzpcHrM)"},"type":"error"}"#,
        ] {
            let error = ProxyError::UpstreamError {
                status: 403,
                body: Some(body.into()),
            };
            assert!(is_balance_refusal(&error), "{body}");
            assert_eq!(
                categorize_proxy_error(&AppType::Claude, &relay, None, &error),
                ErrorCategory::Retryable,
                "{body}"
            );
            assert_eq!(switch_reason_for(&relay, &error).0, SwitchReason::Limit);
            assert!(moves_the_app(&relay, &error));
        }
        // Anthropic's other 403s stay on the account.
        for body in [
            r#"{"type":"error","error":{"type":"permission_error","message":"Your account can't receive replies from Claude right now."}}"#,
            r#"{"type":"error","error":{"type":"permission_error","message":"OAuth authentication is currently not allowed for this organization."}}"#,
        ] {
            let error = ProxyError::UpstreamError {
                status: 403,
                body: Some(body.into()),
            };
            assert!(!is_balance_refusal(&error), "{body}");
            assert_eq!(
                categorize_proxy_error(&AppType::Claude, &relay, None, &error),
                ErrorCategory::NonRetryable
            );
        }
        assert!(!is_balance_refusal(&ProxyError::UpstreamError {
            status: 400,
            body: Some("insufficient balance".into()),
        }));
    }

    #[test]
    fn a_codex_capacity_refusal_goes_back_to_codex() {
        let mut account = test_provider(None, Some("official"));
        account.settings_config = serde_json::json!({
            "auth": { "tokens": { "access_token": "a", "refresh_token": "r", "account_id": "acct" } },
            "config": ""
        });
        let capacity = ProxyError::UpstreamError {
            status: 429,
            body: Some(r#"{"error":{"type":"rate_limit_error","code":"turn_rate_limit_exceeded","message":"Codex is at capacity, please try again later"}}"#.into()),
        };
        let usage = ProxyError::UpstreamError {
            status: 429,
            body: Some(r#"{"error":{"type":"usage_limit_reached","resets_at":1900000000}}"#.into()),
        };
        assert!(is_codex_capacity_refusal(&account, &capacity));
        assert!(!is_codex_capacity_refusal(&account, &usage));
        assert_eq!(
            categorize_proxy_error(&AppType::Codex, &account, None, &capacity),
            ErrorCategory::NonRetryable
        );
        assert_eq!(
            categorize_proxy_error(&AppType::Codex, &account, None, &usage),
            ErrorCategory::Retryable
        );
        assert_eq!(
            switch_reason_for(&account, &capacity).0,
            SwitchReason::Failover
        );
        assert_eq!(switch_reason_for(&account, &usage).0, SwitchReason::Limit);

        // An API-key provider still moves on for any 429.
        let api_key = test_provider(None, None);
        assert!(!is_codex_capacity_refusal(&api_key, &capacity));
        assert_eq!(
            categorize_proxy_error(&AppType::Codex, &api_key, None, &capacity),
            ErrorCategory::Retryable
        );
        assert_eq!(
            switch_reason_for(&api_key, &capacity).0,
            SwitchReason::Limit
        );
    }

    // Real HTTP requests to two independent local endpoints verify that an
    // error does not contact the fallback, while a quota refusal does.
    #[tokio::test]
    async fn claude_http_failover_requires_quota_and_retries_the_same_route() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        async fn upstream(
            status: u16,
            message: &'static str,
        ) -> (String, Arc<AtomicUsize>, tokio::task::JoinHandle<()>) {
            let hits = Arc::new(AtomicUsize::new(0));
            let counter = hits.clone();
            let app = axum::Router::new().fallback(axum::routing::post(move || {
                let counter = counter.clone();
                async move {
                    counter.fetch_add(1, Ordering::SeqCst);
                    (http::StatusCode::from_u16(status).unwrap(), axum::Json(serde_json::json!({"error":{"type":"rate_limit_error","message":message}})))
                }
            }));
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let url = format!("http://{}", listener.local_addr().unwrap());
            let task = tokio::spawn(async move {
                axum::serve(listener, app).await.unwrap();
            });
            (url, hits, task)
        }
        for (status_code, message, failover, expected_hits) in [
            (502, "gateway unavailable", false, 2),
            (401, "login refused", false, 1),
            (429, "Too many requests per minute", false, 1),
            (
                429,
                "This request would exceed your account's rate limit.",
                true,
                1,
            ),
        ] {
            let (primary_url, primary_hits, primary_task) = upstream(status_code, message).await;
            let (fallback_url, fallback_hits, fallback_task) = upstream(200, "ok").await;
            let db = Arc::new(crate::database::Database::memory().unwrap());
            let providers: Vec<_> = [("http-selected", primary_url), ("http-fallback", fallback_url)]
                .into_iter()
                .map(|(id, url)| Provider::with_id(id.into(), id.into(), serde_json::json!({"env":{"ANTHROPIC_BASE_URL":url,"ANTHROPIC_AUTH_TOKEN":"test"}}), None))
                .collect();
            for p in &providers {
                db.save_provider("claude", p).unwrap();
            }
            let forwarder = RequestForwarder::new(
                Arc::new(ProviderRouter::new(db.clone())),
                5,
                Arc::new(RwLock::new(ProxyStatus::default())),
                Arc::new(RwLock::new(std::collections::HashMap::new())),
                Arc::new(FailoverSwitchManager::new(db)),
                None,
                "http-selected".into(),
                5,
                5,
                RectifierConfig::default(),
                OptimizerConfig::default(),
                CopilotOptimizerConfig::default(),
            );
            let result = forwarder.forward_with_retry(
                &AppType::Claude, "/v1/messages", serde_json::json!({"model":"test-model","messages":[{"role":"user","content":"test"}],"max_tokens":1}),
                http::HeaderMap::new(), http::Extensions::new(), providers.clone(),
            ).await;
            primary_task.abort();
            fallback_task.abort();
            assert_eq!(primary_hits.load(Ordering::SeqCst), expected_hits);
            assert_eq!(fallback_hits.load(Ordering::SeqCst), usize::from(failover));
            if failover {
                assert_eq!(
                    result
                        .ok()
                        .expect("quota refusal should reach fallback")
                        .provider
                        .id,
                    "http-fallback"
                );
            } else {
                let error = result
                    .err()
                    .expect("other failures stay on selected account");
                assert_eq!(error.provider.unwrap().id, "http-selected");
                assert!(
                    matches!(error.error, ProxyError::UpstreamError { status, .. } if status == status_code)
                );
            }
        }
    }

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

    // When Anthropic refused the selected card's renewal ("Refresh token
    // expired"), every request failed on it. A login refused like that now
    // hands the request to the next account, as exhausted quota does.
    #[tokio::test]
    #[serial_test::serial]
    async fn a_claude_card_whose_login_anthropic_refuses_hands_the_request_to_the_next_account() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        let _home = TestHome::new();
        let (token_url, refusals) =
            super::super::claude_pool::tests::refusing_token_endpoint().await;
        *super::super::claude_pool::TEST_TOKEN_ENDPOINT
            .lock()
            .unwrap() = Some(token_url);

        let hits = Arc::new(AtomicUsize::new(0));
        let counter = hits.clone();
        let next_upstream = axum::Router::new().fallback(axum::routing::post(move || {
            let counter = counter.clone();
            async move {
                counter.fetch_add(1, Ordering::SeqCst);
                axum::Json(json!({ "id": "msg", "type": "message", "content": [] }))
            }
        }));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let next_url = format!("http://{}", listener.local_addr().unwrap());
        let server = tokio::spawn(async move {
            axum::serve(listener, next_upstream).await.unwrap();
        });

        let db = Arc::new(crate::database::Database::memory().unwrap());
        let mut pool = db.get_account_pool_config().unwrap();
        pool.blocked_exit_countries.clear();
        db.set_account_pool_config(&pool).unwrap();
        let mut card = pooled_claude_account(false);
        card.id = "refused-card".into();
        let path = crate::services::claude_account::paths::snapshot_credentials_path(&card.id);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(
            &path,
            json!({ "claudeAiOauth": {
                "accessToken": "a-old",
                "refreshToken": "r-expired",
                "expiresAt": chrono::Utc::now().timestamp_millis() + 60_000,
            } })
            .to_string(),
        )
        .unwrap();
        let next = Provider::with_id(
            "next-account".into(),
            "next".into(),
            json!({ "env": { "ANTHROPIC_BASE_URL": next_url, "ANTHROPIC_AUTH_TOKEN": "test" } }),
            None,
        );
        db.save_provider("claude", &card).unwrap();
        db.save_provider("claude", &next).unwrap();
        let forwarder = RequestForwarder::new(
            Arc::new(ProviderRouter::new(db.clone())),
            5,
            Arc::new(RwLock::new(ProxyStatus::default())),
            Arc::new(RwLock::new(std::collections::HashMap::new())),
            Arc::new(FailoverSwitchManager::new(db)),
            None,
            "refused-card".into(),
            5,
            5,
            RectifierConfig::default(),
            OptimizerConfig::default(),
            CopilotOptimizerConfig::default(),
        );

        let result = forwarder
            .forward_with_retry(
                &AppType::Claude,
                "/v1/messages",
                json!({ "model": "test-model", "messages": [{ "role": "user", "content": "test" }], "max_tokens": 1 }),
                http::HeaderMap::new(),
                http::Extensions::new(),
                vec![card.clone(), next],
            )
            .await;
        *super::super::claude_pool::TEST_TOKEN_ENDPOINT
            .lock()
            .unwrap() = None;
        server.abort();

        let served = result.ok().expect("the next account serves the request");
        assert_eq!(served.provider.id, "next-account");
        assert_eq!(refusals.load(Ordering::SeqCst), 1);
        assert_eq!(hits.load(Ordering::SeqCst), 1);
        assert!(super::super::claude_pool::login_lapsed(&card));
        assert_eq!(
            switch_reason_for(&card, &ProxyError::AuthError("refused".into())).0,
            SwitchReason::SignedOut
        );
        // Another Claude error on a card whose login is fine still stays on it.
        let fine = pooled_claude_account(false);
        assert_eq!(
            categorize_proxy_error(
                &AppType::Claude,
                &fine,
                None,
                &ProxyError::AuthError("needs sign-in".into())
            ),
            ErrorCategory::NonRetryable
        );
    }

    fn test_provider(
        meta: Option<crate::provider::ProviderMeta>,
        category: Option<&str>,
    ) -> Provider {
        Provider {
            id: "p".to_string(),
            name: "P".to_string(),
            settings_config: serde_json::json!({}),
            website_url: None,
            category: category.map(str::to_string),
            created_at: None,
            sort_index: None,
            notes: None,
            meta,
            icon: None,
            icon_color: None,
            in_failover_queue: false,
        }
    }

    fn pooled_claude_account(own_route: bool) -> Provider {
        use crate::provider::{CapturedClaudeAccountMeta, ProviderMeta, ProviderProxyConfig};
        test_provider(
            Some(ProviderMeta {
                captured_claude_account: Some(CapturedClaudeAccountMeta {
                    account_uuid: "acct".to_string(),
                    email_address: "a@example.com".to_string(),
                    captured_at: 0,
                }),
                proxy_config: own_route.then(|| ProviderProxyConfig {
                    enabled: true,
                    ..Default::default()
                }),
                ..Default::default()
            }),
            Some("official"),
        )
    }

    #[test]
    fn only_failures_about_the_account_count_against_it() {
        let api_key = test_provider(None, None);
        let upstream = |status| ProxyError::UpstreamError { status, body: None };
        assert!(counts_against_provider(&api_key, &upstream(401)));
        assert!(counts_against_provider(&api_key, &upstream(403)));
        assert!(counts_against_provider(&api_key, &upstream(503)));
        assert!(counts_against_provider(
            &api_key,
            &ProxyError::Timeout("t".into())
        ));
        assert!(
            !counts_against_provider(&api_key, &upstream(400)),
            "a request that is too long"
        );
        assert!(!counts_against_provider(&api_key, &upstream(413)));
        assert!(
            !counts_against_provider(&api_key, &upstream(429)),
            "rate limits hit every account"
        );
    }

    #[test]
    fn only_a_failure_about_a_pooled_account_moves_the_app_off_it() {
        let chatgpt = |own_route: bool| {
            let meta = own_route.then(|| crate::provider::ProviderMeta {
                proxy_config: Some(crate::provider::ProviderProxyConfig {
                    enabled: true,
                    ..Default::default()
                }),
                ..Default::default()
            });
            let mut account = test_provider(meta, Some("official"));
            account.id = "moves-the-app".into();
            account.settings_config = serde_json::json!({
                "auth": { "tokens": { "access_token": "a", "refresh_token": "r", "account_id": "acct" } },
                "config": ""
            });
            account
        };
        let upstream = |status, body: &str| ProxyError::UpstreamError {
            status,
            body: Some(body.to_string()),
        };
        // This 400 used to send the app to the other account, and rotation
        // sent it back on the next request.
        let unsupported = || {
            upstream(
                400,
                r#"{"detail":"The 'gpt-6.1-sol' model is not supported when using Codex with a ChatGPT account."}"#,
            )
        };
        let dropped = || {
            ProxyError::ForwardFailed(
                "error sending request for url (https://chatgpt.com/backend-api/codex/responses)"
                    .into(),
            )
        };
        let pooled = chatgpt(false);
        assert!(is_pooled_account(&pooled));
        for error in [
            unsupported(),
            upstream(404, "{}"),
            upstream(413, "{}"),
            dropped(),
            ProxyError::Timeout("The request timed out after 600s".into()),
        ] {
            assert!(!moves_the_app(&pooled, &error), "{error}");
        }
        for error in [
            upstream(401, "{}"),
            upstream(403, "{}"),
            upstream(500, "{}"),
            upstream(520, "<html>"),
            upstream(
                429,
                r#"{"error":{"type":"usage_limit_reached","resets_at":1900000000}}"#,
            ),
            ProxyError::AuthError("needs a new sign-in".into()),
        ] {
            assert!(moves_the_app(&pooled, &error), "{error}");
        }
        assert!(
            moves_the_app(&chatgpt(true), &dropped()),
            "an account behind its own proxy can fail on its own"
        );
        assert!(
            moves_the_app(&test_provider(None, None), &unsupported()),
            "an API provider's switching order is not reordered"
        );
    }

    #[test]
    fn a_signed_out_account_does_not_mask_what_the_others_answered() {
        let dropped = ProxyError::ForwardFailed("TCP connect failed".into());
        let signed_out = ProxyError::AuthError("needs a new sign-in".into());
        let limited = ProxyError::UpstreamError {
            status: 429,
            body: None,
        };
        assert!(replaces_reported_error(None, &signed_out));
        assert!(!replaces_reported_error(Some(&dropped), &signed_out));
        assert!(!replaces_reported_error(Some(&limited), &signed_out));
        assert!(replaces_reported_error(Some(&signed_out), &dropped));
        assert!(replaces_reported_error(Some(&dropped), &limited));
    }

    #[test]
    fn a_network_drop_does_not_count_against_pooled_accounts() {
        let pooled = pooled_claude_account(false);
        let dns = ProxyError::ForwardFailed("TCP connect failed: No such host is known.".into());
        assert!(!counts_against_provider(&pooled, &dns));
        assert!(!counts_against_provider(
            &pooled,
            &ProxyError::Timeout("t".into())
        ));
        assert!(!counts_against_provider(
            &pooled,
            &ProxyError::StreamIdleTimeout(90)
        ));
        assert!(counts_against_provider(
            &pooled,
            &ProxyError::UpstreamError {
                status: 401,
                body: None
            }
        ));
        assert!(counts_against_provider(
            &pooled,
            &ProxyError::AuthError("a".into())
        ));

        let own_route = pooled_claude_account(true);
        assert!(
            counts_against_provider(&own_route, &dns),
            "an account behind its own proxy can fail on its own"
        );
        assert!(counts_against_provider(&test_provider(None, None), &dns));
    }
    use axum::http::header::{HeaderValue, ACCEPT};
    use axum::http::HeaderMap;
    use serde_json::json;

    #[test]
    fn single_provider_retryable_log_uses_single_provider_code() {
        let error = ProxyError::UpstreamError {
            status: 429,
            body: Some(r#"{"error":{"message":"rate limit exceeded"}}"#.to_string()),
        };

        let (code, message) = build_retryable_failure_log("PackyCode-response", 1, 1, &error);

        assert_eq!(code, log_fwd::SINGLE_PROVIDER_FAILED);
        assert!(message.contains("Provider PackyCode-response request failed"));
        assert!(message.contains("upstream HTTP 429"));
        assert!(message.contains("rate limit exceeded"));
        assert!(!message.contains("trying the next one"));
    }

    #[test]
    fn multi_provider_retryable_log_keeps_failover_wording() {
        let error = ProxyError::Timeout("upstream timed out after 30s".to_string());

        let (code, message) = build_retryable_failure_log("primary", 1, 3, &error);

        assert_eq!(code, log_fwd::PROVIDER_FAILED_RETRY);
        assert!(message.contains("trying the next one (1/3)"));
        assert!(message.contains("request timed out"));
    }

    #[test]
    fn single_provider_has_no_terminal_all_failed_log() {
        assert!(build_terminal_failure_log(1, 1, None).is_none());
    }

    #[test]
    fn multi_provider_terminal_log_contains_last_error_summary() {
        let error = ProxyError::ForwardFailed("connection reset by peer".to_string());

        let (code, message) =
            build_terminal_failure_log(2, 2, Some(&error)).expect("expected terminal log");

        assert_eq!(code, log_fwd::ALL_PROVIDERS_FAILED);
        assert!(message.contains("Tried 2/2 providers, all failed"));
        assert!(message.contains("connection reset by peer"));
    }

    #[test]
    fn summarize_upstream_body_prefers_json_message() {
        let body = json!({
            "error": {
                "message": "invalid_request_error: unsupported field"
            },
            "request_id": "req_123"
        });

        let summary = summarize_upstream_body(&body.to_string());

        assert_eq!(summary, "invalid_request_error: unsupported field");
    }

    #[test]
    fn summarize_text_for_log_collapses_whitespace_and_truncates() {
        let summary = summarize_text_for_log("line1\n\n line2   line3", 12);

        assert_eq!(summary, "line1 line2...");
    }

    #[test]
    fn rewrite_claude_transform_endpoint_strips_beta_for_chat_completions() {
        let (endpoint, passthrough_query) = rewrite_claude_transform_endpoint(
            "/v1/messages?beta=true&foo=bar",
            "openai_chat",
            false,
        );

        assert_eq!(endpoint, "/v1/chat/completions?foo=bar");
        assert_eq!(passthrough_query.as_deref(), Some("foo=bar"));
    }

    #[test]
    fn rewrite_claude_transform_endpoint_strips_beta_for_responses() {
        let (endpoint, passthrough_query) = rewrite_claude_transform_endpoint(
            "/claude/v1/messages?beta=true&x-id=1",
            "openai_responses",
            false,
        );

        assert_eq!(endpoint, "/v1/responses?x-id=1");
        assert_eq!(passthrough_query.as_deref(), Some("x-id=1"));
    }

    #[test]
    fn rewrite_claude_transform_endpoint_uses_copilot_path() {
        let (endpoint, passthrough_query) =
            rewrite_claude_transform_endpoint("/v1/messages?beta=true&x-id=1", "anthropic", true);

        assert_eq!(endpoint, "/chat/completions?x-id=1");
        assert_eq!(passthrough_query.as_deref(), Some("x-id=1"));
    }

    #[test]
    fn rewrite_claude_transform_endpoint_uses_copilot_responses_path() {
        let (endpoint, passthrough_query) = rewrite_claude_transform_endpoint(
            "/v1/messages?beta=true&x-id=1",
            "openai_responses",
            true,
        );

        assert_eq!(endpoint, "/v1/responses?x-id=1");
        assert_eq!(passthrough_query.as_deref(), Some("x-id=1"));
    }

    #[test]
    fn append_query_to_full_url_preserves_existing_query_string() {
        let url = append_query_to_full_url("https://relay.example/api?foo=bar", Some("x-id=1"));

        assert_eq!(url, "https://relay.example/api?foo=bar&x-id=1");
    }

    #[test]
    fn force_identity_for_stream_flag_requests() {
        let headers = HeaderMap::new();

        assert!(should_force_identity_encoding(
            "/v1/responses",
            &json!({ "stream": true }),
            &headers
        ));
    }

    #[test]
    fn force_identity_for_gemini_stream_endpoints() {
        let headers = HeaderMap::new();

        assert!(should_force_identity_encoding(
            "/v1beta/models/gemini-2.5-pro:streamGenerateContent?alt=sse",
            &json!({ "model": "gemini-2.5-pro" }),
            &headers
        ));
    }

    #[test]
    fn force_identity_for_sse_accept_header() {
        let mut headers = HeaderMap::new();
        headers.insert(ACCEPT, HeaderValue::from_static("text/event-stream"));

        assert!(should_force_identity_encoding(
            "/v1/responses",
            &json!({ "model": "gpt-5" }),
            &headers
        ));
    }

    #[test]
    fn non_streaming_requests_allow_automatic_compression() {
        let headers = HeaderMap::new();

        assert!(!should_force_identity_encoding(
            "/v1/responses",
            &json!({ "model": "gpt-5" }),
            &headers
        ));
    }

    // ==================== Copilot dynamic endpoint routing tests ====================

    /// Checks is_copilot detection via provider_type
    #[test]
    fn copilot_detection_via_provider_type() {
        use crate::provider::{Provider, ProviderMeta};

        let provider = Provider {
            id: "test".to_string(),
            name: "Test Copilot".to_string(),
            settings_config: serde_json::json!({}),
            website_url: None,
            category: None,
            created_at: None,
            sort_index: None,
            notes: None,
            meta: Some(ProviderMeta {
                provider_type: Some("github_copilot".to_string()),
                ..Default::default()
            }),
            icon: None,
            icon_color: None,
            in_failover_queue: false,
        };

        let is_copilot = provider
            .meta
            .as_ref()
            .and_then(|m| m.provider_type.as_deref())
            == Some("github_copilot");

        assert!(
            is_copilot,
            "should be detected as Copilot via provider_type"
        );
    }

    /// Checks is_copilot detection via base_url
    #[test]
    fn copilot_detection_via_base_url() {
        let base_url = "https://api.githubcopilot.com";
        let is_copilot = base_url.contains("githubcopilot.com");
        assert!(is_copilot, "should be detected as Copilot via base_url");

        let non_copilot_url = "https://api.anthropic.com";
        let is_not_copilot = non_copilot_url.contains("githubcopilot.com");
        assert!(
            !is_not_copilot,
            "a non-Copilot URL must not be detected as Copilot"
        );
    }

    /// Checks is_copilot is still correct for an enterprise endpoint (without githubcopilot.com)
    #[test]
    fn copilot_detection_for_enterprise_endpoint() {
        use crate::provider::{Provider, ProviderMeta};

        // Enterprise case: provider_type is github_copilot but base_url may be an internal corporate domain
        let provider = Provider {
            id: "enterprise".to_string(),
            name: "Enterprise Copilot".to_string(),
            settings_config: serde_json::json!({}),
            website_url: None,
            category: None,
            created_at: None,
            sort_index: None,
            notes: None,
            meta: Some(ProviderMeta {
                provider_type: Some("github_copilot".to_string()),
                ..Default::default()
            }),
            icon: None,
            icon_color: None,
            in_failover_queue: false,
        };

        let enterprise_base_url = "https://copilot-api.corp.example.com";

        // is_copilot must be detected via provider_type even when base_url lacks githubcopilot.com
        let is_copilot = provider
            .meta
            .as_ref()
            .and_then(|m| m.provider_type.as_deref())
            == Some("github_copilot")
            || enterprise_base_url.contains("githubcopilot.com");

        assert!(
            is_copilot,
            "enterprise Copilot should be detected via provider_type"
        );
    }

    /// Checks the dynamic endpoint replacement condition
    #[test]
    fn dynamic_endpoint_replacement_conditions() {
        // Condition: is_copilot && !is_full_url
        let test_cases = [
            (true, false, true, "Copilot + not full_url should replace"),
            (true, true, false, "Copilot + full_url should not replace"),
            (false, false, false, "non-Copilot should not replace"),
            (
                false,
                true,
                false,
                "non-Copilot + full_url should not replace",
            ),
        ];

        for (is_copilot, is_full_url, should_replace, desc) in test_cases {
            let will_replace = is_copilot && !is_full_url;
            assert_eq!(will_replace, should_replace, "{desc}");
        }
    }
    #[test]
    fn a_dropped_connection_or_gateway_blip_is_retried_on_the_same_provider() {
        assert!(is_passing_fault(&ProxyError::ForwardFailed(
            "connection reset by peer".into()
        )));
        let gateway = |status| ProxyError::UpstreamError {
            status,
            body: Some("upstream connect error or disconnect/reset before headers".into()),
        };
        assert!(is_passing_fault(&gateway(502)));
        assert!(is_passing_fault(&gateway(503)));
        assert!(is_passing_fault(&gateway(504)));
    }

    #[test]
    fn limits_refusals_and_timeouts_move_on_without_a_same_provider_retry() {
        let upstream = |status| ProxyError::UpstreamError { status, body: None };
        for status in [400, 401, 403, 404, 429, 500, 529] {
            assert!(!is_passing_fault(&upstream(status)), "status {status}");
        }
        assert!(!is_passing_fault(&ProxyError::Timeout("first byte".into())));
        assert!(!is_passing_fault(&ProxyError::AuthError("refused".into())));
    }
}
