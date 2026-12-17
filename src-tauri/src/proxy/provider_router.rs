//! Provider router
//!
//! Selects and manages proxy target providers, with failover

use crate::app_config::AppType;
use crate::database::Database;
use crate::error::AppError;
use crate::provider::Provider;
use crate::proxy::circuit_breaker::{AllowResult, CircuitBreaker, CircuitBreakerConfig};
use std::collections::HashMap;
use std::str::FromStr;
use std::sync::Arc;
use tokio::sync::RwLock;

/// Provider router
pub struct ProviderRouter {
    /// Database connection
    db: Arc<Database>,
    /// Circuit breakers, keyed "app_type:provider_id"
    circuit_breakers: Arc<RwLock<HashMap<String, Arc<CircuitBreaker>>>>,
}

impl ProviderRouter {
    /// Create a provider router
    pub fn new(db: Arc<Database>) -> Self {
        Self {
            db,
            circuit_breakers: Arc::new(RwLock::new(HashMap::new())),
        }
    }

    /// The database this router reads providers from.
    pub fn db(&self) -> &Arc<Database> {
        &self.db
    }

    /// Select available providers (with failover)
    ///
    /// Returns available providers in priority order:
    /// - failover off: only the current provider
    /// - failover on: only the failover queue, current provider first, then the rest in queue order (P1 → P2 → ...)
    ///
    /// `model` is the model the request asks for; rotation counts only the
    /// quota windows that apply to it. Accounts at their switch-away limit
    /// are listed last: this is the switching order as shown.
    pub async fn select_providers(
        &self,
        app_type: &str,
        model: Option<&str>,
    ) -> Result<Vec<Provider>, AppError> {
        self.select(app_type, model, false).await
    }

    /// The accounts that serve one request for `model`, in the order to try
    /// them. While the pool rotates the app's accounts (failover and rotation
    /// on, nothing picked by hand), an account at its switch-away limit for
    /// `model` serves nothing: it is left out, and when no account below its
    /// limit is left the request is refused with `AppError::PoolAtLimit`, so
    /// nothing goes upstream. A card held for a balance used up is at its
    /// limit (`account_pool::record_out_of_balance`). A Claude card whose
    /// login has lapsed counts as one at its limit there; when only lapsed
    /// cards are left and none of the accounts is at its limit, they are
    /// still tried, so their own answer reaches Claude.
    pub async fn select_for_request(
        &self,
        app_type: &str,
        model: Option<&str>,
    ) -> Result<Vec<Provider>, AppError> {
        self.select(app_type, model, true).await
    }

    /// The pool's switch-away limit while it rotates `app_type`'s accounts:
    /// failover and rotation on, and no account picked by hand. `None`
    /// otherwise.
    pub async fn rotating_threshold(&self, app_type: &str) -> Option<u8> {
        if !matches!(app_type, "codex" | "claude") || super::manual_hold::held(app_type).is_some() {
            return None;
        }
        let failover = self
            .db
            .get_proxy_config_for_app(app_type)
            .await
            .ok()?
            .auto_failover_enabled;
        let pool = self.db.get_account_pool_config().unwrap_or_default();
        (failover && pool.enabled).then_some(pool.threshold_percent)
    }

    async fn select(
        &self,
        app_type: &str,
        model: Option<&str>,
        for_request: bool,
    ) -> Result<Vec<Provider>, AppError> {
        let mut result = Vec::new();
        let mut total_providers = 0usize;
        let mut circuit_open_count = 0usize;

        if app_type == "codex" {
            super::codex_pool::file_live_login(&self.db);
        }

        // A provider picked by hand is served alone while its hold lasts: no
        // failover, no rotation, so its errors reach the client.
        if let Some(held_id) = super::manual_hold::held(app_type) {
            if let Some(provider) = self.db.get_provider_by_id(&held_id, app_type)? {
                return Ok(vec![provider]);
            }
        }

        // Check whether auto failover is on for this app (read from the proxy_config table)
        let auto_failover_enabled = match self.db.get_proxy_config_for_app(app_type).await {
            Ok(config) => config.auto_failover_enabled,
            Err(e) => {
                log::error!(
                    "[{app_type}] Failed to read proxy_config: {e}; failover disabled by default"
                );
                false
            }
        };

        if auto_failover_enabled {
            // Failover on: try providers in queue order (P1 → P2 → ...)
            let all_providers = self.db.get_all_providers(app_type)?;

            // Use the DAO's ordering so it matches what the frontend shows
            let ordered_ids: Vec<String> = self
                .db
                .get_failover_queue(app_type)?
                .into_iter()
                .map(|item| item.provider_id)
                .collect();

            total_providers = ordered_ids.len();

            for provider_id in ordered_ids {
                let Some(provider) = all_providers.get(&provider_id).cloned() else {
                    continue;
                };

                // Claude keeps the selected account through request failures;
                // only a quota or balance refusal or a lapsed login in the
                // forwarder may try another one.
                if app_type == "claude" {
                    result.push(provider);
                    continue;
                }

                let circuit_key = format!("{app_type}:{}", provider.id);
                let breaker = self.get_or_create_circuit_breaker(&circuit_key).await;

                if breaker.is_available().await {
                    result.push(provider);
                } else {
                    circuit_open_count += 1;
                }
            }
        } else {
            // Failover off: use only the current provider, skip the circuit breaker check
            let current_id = AppType::from_str(app_type)
                .ok()
                .and_then(|app_enum| {
                    crate::settings::get_effective_current_provider(&self.db, &app_enum)
                        .ok()
                        .flatten()
                })
                .or_else(|| self.db.get_current_provider(app_type).ok().flatten());

            if let Some(current_id) = current_id {
                if let Some(current) = self.db.get_provider_by_id(&current_id, app_type)? {
                    total_providers = 1;
                    result.push(current);
                }
            }
        }

        // Quota-driven rotation uses the user's configured threshold. Accounts
        // at their limit go behind the others in the switching order, and a
        // request is sent to none of them.
        let mut at_limit = Vec::new();
        let mut pool_threshold = 0;
        if matches!(app_type, "codex" | "claude") && auto_failover_enabled && !result.is_empty() {
            let pool = self.db.get_account_pool_config().unwrap_or_default();
            if pool.enabled {
                pool_threshold = pool.threshold_percent;
                (result, at_limit) =
                    super::account_pool::split_by_quota(result, model, pool.threshold_percent);
            }
        }
        if !for_request {
            result.append(&mut at_limit);
        }

        // A Claude card whose login was refused or has expired goes behind
        // every other account until it is signed in again, as one at its
        // limit does; it stays in the list, so with nothing else left and no
        // account at its limit its own answer reaches the client.
        let is_lapsed = |p: &Provider| app_type == "claude" && super::claude_pool::login_lapsed(p);
        if app_type == "claude" && result.len() > 1 {
            let (usable, lapsed): (Vec<_>, Vec<_>) =
                result.into_iter().partition(|p| !is_lapsed(p));
            result = usable.into_iter().chain(lapsed).collect();
        }

        // Every account the request could go to is at its limit, or has a
        // lapsed login: Switchy answers the request itself.
        if !at_limit.is_empty() && result.iter().all(is_lapsed) {
            if circuit_open_count > 0 {
                log::warn!(
                    "[{app_type}] [FO-004] The accounts below their limit are circuit-broken; the others are at their limit"
                );
                return Err(AppError::AllProvidersCircuitOpen);
            }
            let retry_at = super::account_pool::first_back_below_limit(
                &at_limit,
                model,
                pool_threshold,
                chrono::Utc::now().timestamp(),
            );
            log::warn!(
                "[{app_type}] [FO-006] Every pooled account is at its switch-away limit{}; answering 429 without sending upstream (the first comes back below it at {})",
                model.map(|m| format!(" for {m}")).unwrap_or_default(),
                retry_at.map_or("an unknown time".to_string(), |at| at.to_string())
            );
            return Err(AppError::PoolAtLimit { retry_at });
        }

        if result.is_empty() {
            if total_providers > 0 && circuit_open_count == total_providers {
                log::warn!("[{app_type}] [FO-004] All providers are circuit-broken");
                return Err(AppError::AllProvidersCircuitOpen);
            } else {
                log::warn!("[{app_type}] [FO-005] No provider configured");
                return Err(AppError::NoProvidersConfigured);
            }
        }

        Ok(result)
    }

    /// Acquire a circuit breaker permit before running a request
    ///
    /// - Closed: allow
    /// - Open: once the timeout passes, switch to HalfOpen and allow one probe
    /// - HalfOpen: allow probes per the rate limit
    ///
    /// The caller must release the HalfOpen slot with `record_result()` after the request,
    /// or the provider can stay unable to enter the probe state for a long time.
    pub async fn allow_provider_request(&self, provider_id: &str, app_type: &str) -> AllowResult {
        if app_type == "claude" {
            return AllowResult {
                allowed: true,
                used_half_open_permit: false,
            };
        }
        let circuit_key = format!("{app_type}:{provider_id}");
        let breaker = self.get_or_create_circuit_breaker(&circuit_key).await;
        breaker.allow_request().await
    }

    /// Record a provider request result
    pub async fn record_result(
        &self,
        provider_id: &str,
        app_type: &str,
        used_half_open_permit: bool,
        success: bool,
        error_msg: Option<String>,
    ) -> Result<(), AppError> {
        if app_type == "claude" {
            // A failed Claude request does not restrict later requests or
            // reduce concurrency. Successful requests clear old health flags.
            if success {
                self.db
                    .update_provider_health_with_threshold(provider_id, app_type, true, None, 1)
                    .await?;
            }
            return Ok(());
        }
        // 1. Get this app's circuit breaker config
        let failure_threshold = match self.db.get_proxy_config_for_app(app_type).await {
            Ok(app_config) => app_config.circuit_failure_threshold,
            Err(_) => 5, // default
        };

        // 2. Update circuit breaker state
        let circuit_key = format!("{app_type}:{provider_id}");
        let breaker = self.get_or_create_circuit_breaker(&circuit_key).await;

        if success {
            breaker.record_success(used_half_open_permit).await;
        } else {
            breaker.record_failure(used_half_open_permit).await;
        }

        // 3. Update health status in the database (using the configured threshold)
        self.db
            .update_provider_health_with_threshold(
                provider_id,
                app_type,
                success,
                error_msg.clone(),
                failure_threshold,
            )
            .await?;

        Ok(())
    }

    /// Reset circuit breakers (manual recovery)
    pub async fn reset_circuit_breaker(&self, circuit_key: &str) {
        let breakers = self.circuit_breakers.read().await;
        if let Some(breaker) = breakers.get(circuit_key) {
            breaker.reset().await;
        }
    }

    /// Reset the circuit breaker for one provider
    pub async fn reset_provider_breaker(&self, provider_id: &str, app_type: &str) {
        let circuit_key = format!("{app_type}:{provider_id}");
        self.reset_circuit_breaker(&circuit_key).await;
    }

    /// Release the HalfOpen permit only, without touching health stats (neutral)
    ///
    /// For cases such as rectifiers: the result should not count toward provider health,
    /// but the probe slot must still be released so HalfOpen does not get stuck
    pub async fn release_permit_neutral(
        &self,
        provider_id: &str,
        app_type: &str,
        used_half_open_permit: bool,
    ) {
        if !used_half_open_permit {
            return;
        }
        let circuit_key = format!("{app_type}:{provider_id}");
        let breaker = self.get_or_create_circuit_breaker(&circuit_key).await;
        breaker.release_half_open_permit();
    }

    /// Update the config of all circuit breakers (hot reload)
    pub async fn update_all_configs(&self, config: CircuitBreakerConfig) {
        let breakers = self.circuit_breakers.read().await;
        for breaker in breakers.values() {
            breaker.update_config(config.clone()).await;
        }
    }

    /// Get circuit breaker state
    #[allow(dead_code)]
    pub async fn get_circuit_breaker_stats(
        &self,
        provider_id: &str,
        app_type: &str,
    ) -> Option<crate::proxy::circuit_breaker::CircuitBreakerStats> {
        let circuit_key = format!("{app_type}:{provider_id}");
        let breakers = self.circuit_breakers.read().await;

        if let Some(breaker) = breakers.get(&circuit_key) {
            Some(breaker.get_stats().await)
        } else {
            None
        }
    }

    /// Get or create a circuit breaker
    async fn get_or_create_circuit_breaker(&self, key: &str) -> Arc<CircuitBreaker> {
        // Try the read lock first
        {
            let breakers = self.circuit_breakers.read().await;
            if let Some(breaker) = breakers.get(key) {
                return breaker.clone();
            }
        }

        // Not found: take the write lock to create it
        let mut breakers = self.circuit_breakers.write().await;

        // Double-check to avoid a race
        if let Some(breaker) = breakers.get(key) {
            return breaker.clone();
        }

        // Extract app_type from the key (format: "app_type:provider_id")
        let app_type = key.split(':').next().unwrap_or("claude");

        // Read this app's circuit breaker config
        let config = match self.db.get_proxy_config_for_app(app_type).await {
            Ok(app_config) => crate::proxy::circuit_breaker::CircuitBreakerConfig {
                failure_threshold: app_config.circuit_failure_threshold,
                success_threshold: app_config.circuit_success_threshold,
                timeout_seconds: app_config.circuit_timeout_seconds as u64,
                error_rate_threshold: app_config.circuit_error_rate_threshold,
                min_requests: app_config.circuit_min_requests,
            },
            Err(_) => crate::proxy::circuit_breaker::CircuitBreakerConfig::default(),
        };

        let breaker = Arc::new(CircuitBreaker::new(config));
        breakers.insert(key.to_string(), breaker.clone());

        breaker
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::database::Database;
    use serde_json::json;
    use serial_test::serial;
    use std::env;
    use tempfile::TempDir;

    struct TempHome {
        #[allow(dead_code)]
        dir: TempDir,
        original_home: Option<String>,
        original_userprofile: Option<String>,
        original_test_home: Option<String>,
    }

    impl TempHome {
        fn new() -> Self {
            let dir = TempDir::new().expect("failed to create temp home");
            let original_home = env::var("HOME").ok();
            let original_userprofile = env::var("USERPROFILE").ok();
            let original_test_home = env::var("SWITCHY_TEST_HOME").ok();

            env::set_var("HOME", dir.path());
            env::set_var("USERPROFILE", dir.path());
            env::set_var("SWITCHY_TEST_HOME", dir.path());
            crate::settings::reload_settings().expect("reload settings");

            Self {
                dir,
                original_home,
                original_userprofile,
                original_test_home,
            }
        }
    }

    impl Drop for TempHome {
        fn drop(&mut self) {
            match &self.original_home {
                Some(value) => env::set_var("HOME", value),
                None => env::remove_var("HOME"),
            }

            match &self.original_userprofile {
                Some(value) => env::set_var("USERPROFILE", value),
                None => env::remove_var("USERPROFILE"),
            }

            match &self.original_test_home {
                Some(value) => env::set_var("SWITCHY_TEST_HOME", value),
                None => env::remove_var("SWITCHY_TEST_HOME"),
            }
        }
    }

    #[tokio::test]
    #[serial]
    async fn test_provider_router_creation() {
        let _home = TempHome::new();
        let db = Arc::new(Database::memory().unwrap());
        let router = ProviderRouter::new(db);

        let breaker = router.get_or_create_circuit_breaker("claude:test").await;
        assert!(breaker.allow_request().await.allowed);
    }

    #[tokio::test]
    #[serial]
    async fn test_failover_disabled_uses_current_provider() {
        let _home = TempHome::new();
        let db = Arc::new(Database::memory().unwrap());

        let provider_a =
            Provider::with_id("a".to_string(), "Provider A".to_string(), json!({}), None);
        let provider_b =
            Provider::with_id("b".to_string(), "Provider B".to_string(), json!({}), None);

        db.save_provider("claude", &provider_a).unwrap();
        db.save_provider("claude", &provider_b).unwrap();
        db.set_current_provider("claude", "a").unwrap();
        db.add_to_failover_queue("claude", "b").unwrap();

        let router = ProviderRouter::new(db.clone());
        let providers = router.select_providers("claude", None).await.unwrap();

        assert_eq!(providers.len(), 1);
        assert_eq!(providers[0].id, "a");
    }

    #[tokio::test]
    #[serial]
    async fn test_failover_enabled_serves_the_current_provider_first_then_the_queue_order() {
        let _home = TempHome::new();
        let db = Arc::new(Database::memory().unwrap());

        // Set sort_index to control order: b=1, a=2
        let mut provider_a =
            Provider::with_id("a".to_string(), "Provider A".to_string(), json!({}), None);
        provider_a.sort_index = Some(2);
        let mut provider_b =
            Provider::with_id("b".to_string(), "Provider B".to_string(), json!({}), None);
        provider_b.sort_index = Some(1);

        db.save_provider("claude", &provider_a).unwrap();
        db.save_provider("claude", &provider_b).unwrap();
        db.set_current_provider("claude", "a").unwrap();

        db.add_to_failover_queue("claude", "b").unwrap();
        db.add_to_failover_queue("claude", "a").unwrap();

        // Enable auto failover (via the new proxy_config API)
        let mut config = db.get_proxy_config_for_app("claude").await.unwrap();
        config.auto_failover_enabled = true;
        db.update_proxy_config_for_app(config).await.unwrap();

        let router = ProviderRouter::new(db.clone());
        let providers = router.select_providers("claude", None).await.unwrap();

        assert_eq!(providers.len(), 2);
        // The provider enabled by hand is served first; the rest follow in
        // queue order.
        assert_eq!(providers[0].id, "a");
        assert_eq!(providers[1].id, "b");
    }

    #[tokio::test]
    #[serial]
    async fn a_provider_picked_by_hand_is_served_alone_while_held() {
        let _home = TempHome::new();
        let db = Arc::new(Database::memory().unwrap());
        for id in ["a", "b"] {
            db.save_provider(
                "claude",
                &Provider::with_id(id.to_string(), id.to_uppercase(), json!({}), None),
            )
            .unwrap();
            db.add_to_failover_queue("claude", id).unwrap();
        }
        db.set_current_provider("claude", "b").unwrap();
        let mut config = db.get_proxy_config_for_app("claude").await.unwrap();
        config.auto_failover_enabled = true;
        db.update_proxy_config_for_app(config).await.unwrap();
        let router = ProviderRouter::new(db.clone());

        super::super::manual_hold::hold("claude", "b");
        let providers = router.select_providers("claude", None).await.unwrap();
        assert_eq!(
            providers.iter().map(|p| p.id.as_str()).collect::<Vec<_>>(),
            vec!["b"],
            "no failover while the pick holds"
        );

        super::super::manual_hold::release("claude");
        let providers = router.select_providers("claude", None).await.unwrap();
        assert_eq!(
            providers.len(),
            2,
            "automatic switching resumes after the hold"
        );
    }

    #[tokio::test]
    #[serial]
    async fn test_failover_enabled_uses_queue_only_even_if_current_not_in_queue() {
        let _home = TempHome::new();
        let db = Arc::new(Database::memory().unwrap());

        let provider_a =
            Provider::with_id("a".to_string(), "Provider A".to_string(), json!({}), None);
        let mut provider_b =
            Provider::with_id("b".to_string(), "Provider B".to_string(), json!({}), None);
        provider_b.sort_index = Some(1);

        db.save_provider("claude", &provider_a).unwrap();
        db.save_provider("claude", &provider_b).unwrap();
        db.set_current_provider("claude", "a").unwrap();

        // Only b is in the failover queue (the common setup where the current provider is not queued)
        db.add_to_failover_queue("claude", "b").unwrap();

        let mut config = db.get_proxy_config_for_app("claude").await.unwrap();
        config.auto_failover_enabled = true;
        db.update_proxy_config_for_app(config).await.unwrap();

        let router = ProviderRouter::new(db.clone());
        let providers = router.select_providers("claude", None).await.unwrap();

        assert_eq!(providers.len(), 1);
        assert_eq!(providers[0].id, "b");
    }

    #[tokio::test]
    #[serial]
    async fn claude_errors_do_not_restrict_requests_and_rotation_uses_configured_threshold() {
        let _home = TempHome::new();
        let db = Arc::new(Database::memory().unwrap());
        for id in ["claude-selected", "claude-fallback"] {
            db.save_provider(
                "claude",
                &Provider::with_id(id.into(), id.into(), json!({}), None),
            )
            .unwrap();
            db.add_to_failover_queue("claude", id).unwrap();
        }
        db.set_current_provider("claude", "claude-selected")
            .unwrap();
        let mut config = db.get_proxy_config_for_app("claude").await.unwrap();
        config.auto_failover_enabled = true;
        config.circuit_failure_threshold = 1;
        db.update_proxy_config_for_app(config).await.unwrap();
        db.set_account_pool_config(&super::super::account_pool::AccountPoolConfig {
            enabled: true,
            threshold_percent: 80,
            ..Default::default()
        })
        .unwrap();
        super::super::account_pool::record_windows(
            "claude-selected",
            None,
            vec![super::super::account_pool::QuotaWindow {
                limit_name: None,
                window_minutes: 300,
                used_percent: 88.0,
                reset_at: Some(chrono::Utc::now().timestamp() + 3600),
            }],
        );
        let router = ProviderRouter::new(db.clone());
        // Even a breaker left open by an older version cannot exclude it.
        router
            .get_or_create_circuit_breaker("claude:claude-selected")
            .await
            .record_failure(false)
            .await;
        router
            .record_result(
                "claude-selected",
                "claude",
                false,
                false,
                Some("connection failed".into()),
            )
            .await
            .unwrap();
        let providers = router.select_providers("claude", None).await.unwrap();
        assert_eq!(
            providers.iter().map(|p| p.id.as_str()).collect::<Vec<_>>(),
            vec!["claude-fallback", "claude-selected"]
        );
        db.set_account_pool_config(&super::super::account_pool::AccountPoolConfig {
            enabled: true,
            threshold_percent: 95,
            ..Default::default()
        })
        .unwrap();
        let providers = router.select_providers("claude", None).await.unwrap();
        assert_eq!(providers[0].id, "claude-selected");
        for _ in 0..4 {
            let permit = router
                .allow_provider_request("claude-selected", "claude")
                .await;
            assert!(permit.allowed);
            assert!(!permit.used_half_open_permit);
        }
    }

    #[tokio::test]
    #[serial]
    async fn a_claude_card_whose_login_has_lapsed_goes_behind_the_others() {
        let _home = TempHome::new();
        let db = Arc::new(Database::memory().unwrap());
        let now_ms = chrono::Utc::now().timestamp_millis();
        for (id, deadline) in [
            ("lapsed-card", now_ms - 1_000),
            ("fine-card", now_ms + 86_400_000),
        ] {
            let mut card = Provider::with_id(id.into(), id.into(), json!({}), None);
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
            let path = crate::services::claude_account::paths::snapshot_credentials_path(id);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(
                &path,
                json!({ "claudeAiOauth": {
                    "accessToken": "a",
                    "refreshToken": format!("r-{id}"),
                    "expiresAt": now_ms + 3_600_000,
                    "refreshTokenExpiresAt": deadline,
                } })
                .to_string(),
            )
            .unwrap();
        }
        db.set_current_provider("claude", "lapsed-card").unwrap();
        let mut config = db.get_proxy_config_for_app("claude").await.unwrap();
        config.auto_failover_enabled = true;
        db.update_proxy_config_for_app(config).await.unwrap();
        db.set_account_pool_config(&super::super::account_pool::AccountPoolConfig {
            enabled: true,
            ..Default::default()
        })
        .unwrap();
        let router = ProviderRouter::new(db.clone());

        let providers = router.select_providers("claude", None).await.unwrap();
        assert_eq!(
            providers.iter().map(|p| p.id.as_str()).collect::<Vec<_>>(),
            vec!["fine-card", "lapsed-card"],
            "the lapsed card stays in the list, last"
        );

        // A pick by hand still serves the lapsed card alone.
        super::super::manual_hold::hold("claude", "lapsed-card");
        let held = router.select_providers("claude", None).await.unwrap();
        super::super::manual_hold::release("claude");
        assert_eq!(held.len(), 1);
        assert_eq!(held[0].id, "lapsed-card");
    }

    use super::super::account_pool::{record_windows, AccountPoolConfig, QuotaWindow};

    /// Puts `ids` in `app`'s failover queue, the first current, with failover
    /// and rotation on at `threshold`.
    async fn pool_of(db: &Arc<Database>, app: &str, ids: &[&str], threshold: u8) {
        for id in ids {
            db.save_provider(
                app,
                &Provider::with_id(id.to_string(), id.to_string(), json!({}), None),
            )
            .unwrap();
            db.add_to_failover_queue(app, id).unwrap();
        }
        db.set_current_provider(app, ids[0]).unwrap();
        let mut config = db.get_proxy_config_for_app(app).await.unwrap();
        config.auto_failover_enabled = true;
        db.update_proxy_config_for_app(config).await.unwrap();
        db.set_account_pool_config(&AccountPoolConfig {
            enabled: true,
            threshold_percent: threshold,
            ..Default::default()
        })
        .unwrap();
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

    fn ids(providers: Vec<Provider>) -> Vec<String> {
        providers.into_iter().map(|p| p.id).collect()
    }

    fn refused_until(result: Result<Vec<Provider>, AppError>) -> Option<i64> {
        match result {
            Err(AppError::PoolAtLimit { retry_at }) => retry_at,
            other => panic!(
                "expected every account at its limit, got {:?}",
                other.map(ids)
            ),
        }
    }

    // With every account at its 99% limit the request used to go out, and
    // the accounts were run to 100%.
    #[tokio::test]
    #[serial]
    async fn no_request_goes_out_while_every_pooled_account_is_at_its_limit() {
        let _home = TempHome::new();
        let db = Arc::new(Database::memory().unwrap());
        pool_of(
            &db,
            "claude",
            &["at-limit-a", "at-limit-b", "at-limit-c"],
            98,
        )
        .await;
        let now = chrono::Utc::now().timestamp();
        let day = 86_400;
        week("at-limit-a", 99.0, now + 2 * day);
        week("at-limit-b", 98.0, now + day);
        week("at-limit-c", 50.0, now + 3 * day);
        let router = ProviderRouter::new(db.clone());

        // One below its limit serves alone; the others are not tried after it.
        assert_eq!(
            ids(router.select_for_request("claude", None).await.unwrap()),
            ["at-limit-c"]
        );
        // The switching order shown still lists every account.
        assert_eq!(
            router.select_providers("claude", None).await.unwrap().len(),
            3
        );

        week("at-limit-c", 99.0, now + 3 * day);
        assert_eq!(
            refused_until(router.select_for_request("claude", None).await),
            Some(now + day),
            "answered until the first account comes back below its limit"
        );
        assert_eq!(
            router.select_providers("claude", None).await.unwrap().len(),
            3
        );

        // Its next week begins: it serves again.
        week("at-limit-b", 1.0, now + 8 * day);
        assert_eq!(
            ids(router.select_for_request("claude", None).await.unwrap()),
            ["at-limit-b"]
        );
    }

    // With the Official cards at Fable's limit and held after each Fable
    // request, a relay used to serve Opus, Sonnet and Haiku too while the
    // cards had room for them.
    #[tokio::test]
    #[serial]
    async fn a_relay_serves_only_what_no_subscription_account_has_room_for() {
        let _home = TempHome::new();
        let db = Arc::new(Database::memory().unwrap());
        let cards = ["fable-spent-a", "fable-spent-b"];
        pool_of(&db, "claude", &["kuai-relay", cards[0], cards[1]], 98).await;
        let now = chrono::Utc::now().timestamp();
        let day = 86_400;
        for (id, used, reset) in [(cards[0], 84.0, now + day), (cards[1], 71.0, now + 2 * day)] {
            let mut card = db.get_provider_by_id(id, "claude").unwrap().unwrap();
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
            record_windows(
                id,
                Some("relay-router-fable"),
                vec![
                    QuotaWindow {
                        limit_name: None,
                        window_minutes: 10080,
                        used_percent: used,
                        reset_at: Some(reset),
                    },
                    QuotaWindow {
                        limit_name: Some("7d_oi".into()),
                        window_minutes: 10080,
                        used_percent: 99.0,
                        reset_at: Some(reset),
                    },
                ],
            );
        }
        let router = ProviderRouter::new(db.clone());

        // Claude is on the relay, which served the last Fable request.
        assert_eq!(
            ids(router
                .select_for_request("claude", Some("relay-router-fable"))
                .await
                .unwrap()),
            ["kuai-relay"]
        );
        // Any other model goes to the cards first; the relay only follows
        // them.
        assert_eq!(
            ids(router
                .select_for_request("claude", Some("relay-router-opus"))
                .await
                .unwrap()),
            ["fable-spent-a", "fable-spent-b", "kuai-relay"]
        );
    }

    #[tokio::test]
    #[serial]
    async fn a_model_with_its_own_limit_is_refused_only_for_that_model() {
        let _home = TempHome::new();
        let db = Arc::new(Database::memory().unwrap());
        pool_of(&db, "claude", &["scoped-limit-a", "scoped-limit-b"], 98).await;
        let now = chrono::Utc::now().timestamp();
        let day = 86_400;
        for (id, fable_reset) in [
            ("scoped-limit-a", now + 2 * day),
            ("scoped-limit-b", now + day),
        ] {
            record_windows(
                id,
                Some("scoped-limit-fable"),
                vec![
                    QuotaWindow {
                        limit_name: None,
                        window_minutes: 10080,
                        used_percent: 50.0,
                        reset_at: Some(now + 5 * day),
                    },
                    QuotaWindow {
                        limit_name: Some("7d_oi".into()),
                        window_minutes: 10080,
                        used_percent: 99.0,
                        reset_at: Some(fable_reset),
                    },
                ],
            );
        }
        let router = ProviderRouter::new(db.clone());
        assert_eq!(
            refused_until(
                router
                    .select_for_request("claude", Some("scoped-limit-fable"))
                    .await
            ),
            Some(now + day)
        );
        assert_eq!(
            router
                .select_for_request("claude", Some("scoped-limit-opus"))
                .await
                .unwrap()
                .len(),
            2
        );
    }

    #[tokio::test]
    #[serial]
    async fn an_account_at_its_own_lower_limit_counts_as_at_its_limit() {
        let _home = TempHome::new();
        let db = Arc::new(Database::memory().unwrap());
        pool_of(&db, "claude", &["own-limit-a", "own-limit-b"], 99).await;
        let mut low = db
            .get_provider_by_id("own-limit-b", "claude")
            .unwrap()
            .unwrap();
        low.meta = Some(crate::provider::ProviderMeta {
            rotation_threshold_percent: Some(90),
            ..Default::default()
        });
        db.save_provider("claude", &low).unwrap();
        let now = chrono::Utc::now().timestamp();
        week("own-limit-a", 99.0, now + 86_400);
        week("own-limit-b", 92.0, now + 3_600);
        let router = ProviderRouter::new(db.clone());
        assert_eq!(
            refused_until(router.select_for_request("claude", None).await),
            Some(now + 3_600)
        );
    }

    #[tokio::test]
    #[serial]
    async fn an_account_picked_by_hand_or_with_switching_off_is_still_served_at_its_limit() {
        let _home = TempHome::new();
        let db = Arc::new(Database::memory().unwrap());
        pool_of(&db, "claude", &["by-hand-a", "by-hand-b"], 98).await;
        let now = chrono::Utc::now().timestamp();
        week("by-hand-a", 99.0, now + 3_600);
        week("by-hand-b", 99.0, now + 7_200);
        let router = ProviderRouter::new(db.clone());
        assert_eq!(router.rotating_threshold("claude").await, Some(98));

        super::super::manual_hold::lock("claude", "by-hand-b");
        let held = router.select_for_request("claude", None).await;
        let rotating = router.rotating_threshold("claude").await;
        super::super::manual_hold::unlock("claude");
        assert_eq!(ids(held.unwrap()), ["by-hand-b"]);
        assert_eq!(rotating, None);

        let mut config = db.get_proxy_config_for_app("claude").await.unwrap();
        config.auto_failover_enabled = false;
        db.update_proxy_config_for_app(config).await.unwrap();
        assert_eq!(
            ids(router.select_for_request("claude", None).await.unwrap()),
            ["by-hand-a"]
        );
        assert_eq!(router.rotating_threshold("claude").await, None);
    }

    #[tokio::test]
    #[serial]
    async fn a_lapsed_claude_card_counts_as_at_its_limit_but_alone_still_answers() {
        let _home = TempHome::new();
        let db = Arc::new(Database::memory().unwrap());
        let now_ms = chrono::Utc::now().timestamp_millis();
        for (id, deadline) in [
            ("limit-lapsed-card", now_ms - 1_000),
            ("limit-spent-card", now_ms + 86_400_000),
        ] {
            let mut card = Provider::with_id(id.into(), id.into(), json!({}), None);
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
            let path = crate::services::claude_account::paths::snapshot_credentials_path(id);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(
                &path,
                json!({ "claudeAiOauth": {
                    "accessToken": "a",
                    "refreshToken": format!("r-{id}"),
                    "expiresAt": now_ms + 3_600_000,
                    "refreshTokenExpiresAt": deadline,
                } })
                .to_string(),
            )
            .unwrap();
        }
        db.set_current_provider("claude", "limit-spent-card")
            .unwrap();
        let mut config = db.get_proxy_config_for_app("claude").await.unwrap();
        config.auto_failover_enabled = true;
        db.update_proxy_config_for_app(config).await.unwrap();
        db.set_account_pool_config(&AccountPoolConfig {
            enabled: true,
            ..Default::default()
        })
        .unwrap();
        let now = chrono::Utc::now().timestamp();
        week("limit-spent-card", 99.0, now + 3_600);
        let router = ProviderRouter::new(db.clone());

        assert_eq!(
            refused_until(router.select_for_request("claude", None).await),
            Some(now + 3_600),
            "the lapsed card cannot serve, the other is at its limit"
        );

        // With no account at its limit, the lapsed card is still tried and
        // its own answer reaches Claude.
        db.remove_from_failover_queue("claude", "limit-spent-card")
            .unwrap();
        assert_eq!(
            ids(router.select_for_request("claude", None).await.unwrap()),
            ["limit-lapsed-card"]
        );
    }

    #[tokio::test]
    #[serial]
    async fn codex_is_served_by_an_account_below_its_limit_and_refused_with_none() {
        let _home = TempHome::new();
        let db = Arc::new(Database::memory().unwrap());
        db.update_circuit_breaker_config(&CircuitBreakerConfig {
            failure_threshold: 1,
            timeout_seconds: 3_600,
            ..Default::default()
        })
        .await
        .unwrap();
        pool_of(
            &db,
            "codex",
            &["codex-limit-a", "codex-limit-b", "codex-limit-relay"],
            98,
        )
        .await;
        let now = chrono::Utc::now().timestamp();
        week("codex-limit-a", 99.0, now + 3_600);
        week("codex-limit-b", 100.0, now + 7_200);
        let router = ProviderRouter::new(db.clone());

        // A relay reports no usage, so it is never at its limit.
        assert_eq!(
            ids(router.select_for_request("codex", None).await.unwrap()),
            ["codex-limit-relay"]
        );
        db.remove_from_failover_queue("codex", "codex-limit-relay")
            .unwrap();
        assert_eq!(
            refused_until(router.select_for_request("codex", None).await),
            Some(now + 3_600)
        );

        // An account below its limit whose circuit is open is not counted as
        // at its limit: that answer is the open circuit's.
        week("codex-limit-a", 1.0, now + 7 * 86_400);
        router
            .record_result("codex-limit-a", "codex", false, false, Some("fail".into()))
            .await
            .unwrap();
        assert!(matches!(
            router.select_for_request("codex", None).await,
            Err(AppError::AllProvidersCircuitOpen)
        ));
    }

    #[tokio::test]
    #[serial]
    async fn test_select_providers_does_not_consume_half_open_permit() {
        let _home = TempHome::new();
        let db = Arc::new(Database::memory().unwrap());

        db.update_circuit_breaker_config(&CircuitBreakerConfig {
            failure_threshold: 1,
            timeout_seconds: 0,
            ..Default::default()
        })
        .await
        .unwrap();

        let provider_a =
            Provider::with_id("a".to_string(), "Provider A".to_string(), json!({}), None);
        let provider_b =
            Provider::with_id("b".to_string(), "Provider B".to_string(), json!({}), None);

        db.save_provider("codex", &provider_a).unwrap();
        db.save_provider("codex", &provider_b).unwrap();

        db.add_to_failover_queue("codex", "a").unwrap();
        db.add_to_failover_queue("codex", "b").unwrap();

        // Enable auto failover (via the new proxy_config API)
        let mut config = db.get_proxy_config_for_app("codex").await.unwrap();
        config.auto_failover_enabled = true;
        db.update_proxy_config_for_app(config).await.unwrap();

        let router = ProviderRouter::new(db.clone());

        router
            .record_result("b", "codex", false, false, Some("fail".to_string()))
            .await
            .unwrap();

        let providers = router.select_providers("codex", None).await.unwrap();
        assert_eq!(providers.len(), 2);

        assert!(router.allow_provider_request("b", "codex").await.allowed);
    }

    #[tokio::test]
    #[serial]
    async fn test_release_permit_neutral_frees_half_open_slot() {
        let _home = TempHome::new();
        let db = Arc::new(Database::memory().unwrap());

        // Circuit breaker config: trip after 1 failure, 0s timeout goes straight to HalfOpen
        db.update_circuit_breaker_config(&CircuitBreakerConfig {
            failure_threshold: 1,
            timeout_seconds: 0,
            ..Default::default()
        })
        .await
        .unwrap();

        let provider_a =
            Provider::with_id("a".to_string(), "Provider A".to_string(), json!({}), None);
        db.save_provider("codex", &provider_a).unwrap();
        db.add_to_failover_queue("codex", "a").unwrap();

        // Enable auto failover
        let mut config = db.get_proxy_config_for_app("codex").await.unwrap();
        config.auto_failover_enabled = true;
        db.update_proxy_config_for_app(config).await.unwrap();

        let router = ProviderRouter::new(db.clone());

        // Trip the breaker: 1 failure
        router
            .record_result("a", "codex", false, false, Some("fail".to_string()))
            .await
            .unwrap();

        // First request: takes the HalfOpen probe slot
        let first = router.allow_provider_request("a", "codex").await;
        assert!(first.allowed);
        assert!(first.used_half_open_permit);

        // Second request should be rejected (slot taken)
        let second = router.allow_provider_request("a", "codex").await;
        assert!(!second.allowed);

        // Release the slot with release_permit_neutral (does not affect health stats)
        router
            .release_permit_neutral("a", "codex", first.used_half_open_permit)
            .await;

        // Third request should be allowed (slot released)
        let third = router.allow_provider_request("a", "codex").await;
        assert!(third.allowed);
        assert!(third.used_half_open_permit);
    }
}
