//! Reading pooled accounts at their limit again.
//!
//! The pool learns an account's usage from the answers it gives. An account at
//! its switch-away limit gives none: rotation sends it no request and
//! keep-warm skips it, so its last reading stands until the reset it names.
//! Usage can come down before then, when the account is reset on claude.ai or
//! the provider resets it early, and the window's end stays where it was. So
//! while rotation is on, each pooled account at its limit, account-wide or for
//! one model, is read again once its last reading is `REREAD_INTERVAL_SECS`
//! old, from the usage endpoint its card's usage figures come from: a read,
//! not a model request, so it spends no quota, credits or extra usage. It goes
//! out on the account's own login and route, as keep-warm's request does. The
//! reading is taken as an answer's is (`account_pool::record_windows`): one
//! more than five points below the stored reading is a reset, and an account
//! back below its limit serves the next request.
//!
//! Anthropic's usage answer carries the account-wide windows only, not the
//! per-model one Fable's answers carry (`7d_oi`). Fable's week ends with the
//! account's, and a reset of the account's week read here resets it too
//! (`account_pool::end_model_windows`), so an account held for Fable alone
//! serves Fable again after a Fable reset pressed on claude.ai. OpenAI's
//! answer carries its per-model windows under the names its answers give them.
//!
//! A Claude relay card refused because the balance behind its key is used up
//! is held at its limit with no end of its own (`account_pool::
//! record_out_of_balance`). Its balance is read right after the refusal and
//! again on each sweep, through the relay's own balance call
//! (`relay_balance`). It serves again once the balance is above zero and above
//! what it read after the refusal: a relay that refused a request costing more
//! than was left reads above zero then. A card whose balance cannot be read is
//! tried again `UNREAD_BALANCE_HOLD_SECS` after the refusal; a request it
//! refuses again holds it once more.

use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use once_cell::sync::Lazy;
use serde_json::Value;

use crate::app_config::AppType;
use crate::database::Database;
use crate::provider::Provider;
use crate::proxy::account_pool::{self, QuotaWindow};
use crate::proxy::{claude_pool, codex_pool, keep_warm};
use crate::services::subscription::{CLAUDE_USAGE_URL, CLAUDE_USAGE_USER_AGENT, CODEX_USAGE_URL};

/// How old the last reading of an account at its limit is when it is read
/// again.
const REREAD_INTERVAL_SECS: i64 = 8 * 3600;
/// A read that failed is tried again after this long.
const RETRY_SECS: i64 = 3600;
/// How often the accounts are looked at.
const SWEEP_INTERVAL_SECS: u64 = 5 * 60;
/// The first look waits until the proxy state has been restored.
const STARTUP_DELAY_SECS: u64 = 120;
const REQUEST_TIMEOUT_SECS: u64 = 30;
/// How long a card refused for its balance is held when its balance cannot be
/// read.
const UNREAD_BALANCE_HOLD_SECS: i64 = 3600;

/// When each account was last read here, unix seconds.
static LAST_TRIED: Lazy<Mutex<HashMap<String, i64>>> = Lazy::new(|| Mutex::new(HashMap::new()));

/// Starts the sweep. Returns at once; the loop runs for the life of the app
/// and reads nothing while rotation is off.
pub fn start(db: Arc<Database>) {
    tauri::async_runtime::spawn(async move {
        tokio::time::sleep(Duration::from_secs(STARTUP_DELAY_SECS)).await;
        loop {
            sweep(&db).await;
            tokio::time::sleep(Duration::from_secs(SWEEP_INTERVAL_SECS)).await;
        }
    });
}

/// Whether an account is read now: at its limit, account-wide or for one
/// model (`account_pool::is_spent_for_any_model`), its last reading (`None`
/// when it has none) at least `REREAD_INTERVAL_SECS` old, and not tried here
/// in the last `RETRY_SECS`. A read that succeeds renews the reading, so the
/// next one comes `REREAD_INTERVAL_SECS` later.
fn is_due(spent: bool, observed_at: Option<i64>, last_tried: Option<i64>, now: i64) -> bool {
    spent
        && observed_at.is_none_or(|at| now - at >= REREAD_INTERVAL_SECS)
        && last_tried.is_none_or(|at| now - at >= RETRY_SECS)
}

async fn sweep(db: &Arc<Database>) {
    let config = db.get_account_pool_config().unwrap_or_default();
    // Without rotation no account is passed over at its limit.
    if !config.enabled {
        return;
    }
    recheck_balances(db).await;
    let quotas = account_pool::quota_snapshot();
    for app in [AppType::Claude, AppType::Codex] {
        for provider in keep_warm::pooled_providers(db, &app) {
            let now = chrono::Utc::now().timestamp();
            let threshold = account_pool::threshold_for(&provider, config.threshold_percent);
            let last_tried = LAST_TRIED
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .get(&provider.id)
                .copied();
            if !is_due(
                account_pool::is_spent_for_any_model(&provider.id, threshold, now),
                quotas.get(&provider.id).map(|q| q.observed_at),
                last_tried,
                now,
            ) {
                continue;
            }
            // A login that needs a new sign-in has nothing to read with.
            let lapsed = match app {
                AppType::Claude => claude_pool::login_lapsed(&provider),
                _ => codex_pool::needs_sign_in(&provider),
            };
            if lapsed {
                continue;
            }
            LAST_TRIED
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .insert(provider.id.clone(), now);

            let reading = match app {
                AppType::Claude => read_claude(db, &provider).await,
                _ => read_codex(db, &provider).await,
            };
            match reading.and_then(|windows| take_reading(&provider.id, windows)) {
                Ok(()) => {
                    let now = chrono::Utc::now().timestamp();
                    let outcome =
                        if account_pool::is_spent_for_any_model(&provider.id, threshold, now) {
                            "still at its limit"
                        } else {
                            "back below its limit"
                        };
                    log::info!(
                        "[quota_recheck] read provider={} ({}) again: {outcome}",
                        provider.id,
                        provider.name
                    );
                }
                Err(e) => log::warn!(
                    "[quota_recheck] could not read provider={} ({}) again: {e}",
                    provider.id,
                    provider.name
                ),
            }
        }
    }
}

/// Takes a usage reading of `provider_id` as an answer's reading is taken. A
/// reading with no account-wide window says nothing of what holds the account
/// at its limit and is not taken.
pub(crate) fn take_reading(provider_id: &str, windows: Vec<QuotaWindow>) -> Result<(), String> {
    if !windows.iter().any(|w| w.limit_name.is_none()) {
        return Err("the usage answer carried no account-wide window".to_string());
    }
    account_pool::record_windows(provider_id, None, windows);
    Ok(())
}

/// The dollars left on a Claude relay card, read with its key on its own
/// route; `None` when the relay gives no balance.
async fn read_balance(provider: &Provider) -> Option<f64> {
    crate::services::relay_balance::provider_balance(&AppType::Claude, provider)
        .await
        .ok()
        .flatten()
        .filter(|reading| reading.success)?
        .balance
}

/// Reads the balance of `provider` right after a relay refused it a request
/// for its balance, so a top-up can be told from what was left then.
pub(crate) async fn read_balance_at_refusal(provider: Provider) {
    let Some(balance) = read_balance(&provider).await else {
        return;
    };
    account_pool::note_balance_at_refusal(&provider.id, balance);
    log::info!(
        "[quota_recheck] provider={} ({}) reads ${balance:.2} after it was refused for its balance",
        provider.id,
        provider.name
    );
}

/// Whether a card held for its balance since `since` serves again: its balance
/// is above zero and above `at_refusal`, the balance read after the refusal;
/// or, its balance unread, `UNREAD_BALANCE_HOLD_SECS` have passed.
fn balance_is_back(balance: Option<f64>, at_refusal: Option<f64>, since: i64, now: i64) -> bool {
    match balance {
        Some(balance) => balance > at_refusal.unwrap_or(0.0).max(0.0),
        None => now - since >= UNREAD_BALANCE_HOLD_SECS,
    }
}

/// Reads again the balance of each Claude card held for its balance, and ends
/// the hold of each one whose balance is back.
pub(crate) async fn recheck_balances(db: &Database) {
    for (provider_id, since, at_refusal) in account_pool::held_for_balance() {
        let Ok(Some(provider)) = db.get_provider_by_id(&provider_id, AppType::Claude.as_str())
        else {
            continue;
        };
        let balance = read_balance(&provider).await;
        if !balance_is_back(balance, at_refusal, since, chrono::Utc::now().timestamp()) {
            let read = match balance {
                Some(balance) => format!("${balance:.2}"),
                None => "its balance cannot be read".to_string(),
            };
            log::info!(
                "[quota_recheck] provider={} ({}) is still out of balance ({read})",
                provider.id,
                provider.name
            );
            continue;
        }
        let why = match balance {
            Some(balance) => format!("({}) reads a balance of ${balance:.2}", provider.name),
            None => format!(
                "({}) was refused for its balance an hour ago and its balance cannot be read; trying it again",
                provider.name
            ),
        };
        account_pool::clear_out_of_balance(&provider.id, &why);
    }
}

async fn read_claude(db: &Arc<Database>, provider: &Provider) -> Result<Vec<QuotaWindow>, String> {
    account_pool::ensure_exit_allowed(db, provider, claude_pool::EXIT_TRACE_URL)
        .await
        .map_err(|e| e.to_string())?;
    let token = claude_pool::access_token_for(provider, false)
        .await
        .map_err(|e| e.to_string())?;
    let request = client_for(provider)?
        .get(CLAUDE_USAGE_URL)
        .bearer_auth(token)
        .header("anthropic-beta", "oauth-2025-04-20")
        .header("accept", "application/json")
        .header("user-agent", CLAUDE_USAGE_USER_AGENT);
    Ok(claude_usage_windows(&fetch(request).await?))
}

async fn read_codex(db: &Arc<Database>, provider: &Provider) -> Result<Vec<QuotaWindow>, String> {
    account_pool::ensure_exit_allowed(db, provider, codex_pool::EXIT_TRACE_URL)
        .await
        .map_err(|e| e.to_string())?;
    let credentials = codex_pool::credentials_for(db, provider, false)
        .await
        .map_err(|e| e.to_string())?;
    let mut request = client_for(provider)?
        .get(CODEX_USAGE_URL)
        .bearer_auth(&credentials.access_token)
        .header("accept", "application/json")
        .header("user-agent", "codex-cli");
    if let Some(account_id) = credentials.account_id.as_deref() {
        request = request.header("chatgpt-account-id", account_id);
    }
    Ok(codex_usage_windows(&fetch(request).await?))
}

/// The client for the account's own route.
fn client_for(provider: &Provider) -> Result<reqwest::Client, String> {
    let proxy_config = provider.meta.as_ref().and_then(|m| m.proxy_config.as_ref());
    crate::proxy::http_client::get_for_provider(proxy_config)
}

async fn fetch(request: reqwest::RequestBuilder) -> Result<Value, String> {
    let response = request
        .timeout(Duration::from_secs(REQUEST_TIMEOUT_SECS))
        .send()
        .await
        .map_err(|e| e.to_string())?;
    let status = response.status();
    if !status.is_success() {
        let body: String = response
            .text()
            .await
            .unwrap_or_default()
            .chars()
            .take(200)
            .collect();
        return Err(format!("the usage endpoint answered {status}: {body}"));
    }
    response.json().await.map_err(|e| e.to_string())
}

/// The account-wide windows in Anthropic's usage answer: `five_hour` and
/// `seven_day`, utilization in percent, resets as RFC 3339 times. A window the
/// answer gives as null is not running and is left out.
pub(crate) fn claude_usage_windows(body: &Value) -> Vec<QuotaWindow> {
    [("five_hour", 300), ("seven_day", 10080)]
        .into_iter()
        .filter_map(|(key, minutes)| {
            let window = body.get(key)?;
            Some(QuotaWindow {
                limit_name: None,
                window_minutes: minutes,
                used_percent: window.get("utilization")?.as_f64()?,
                reset_at: window
                    .get("resets_at")
                    .and_then(Value::as_str)
                    .and_then(|at| chrono::DateTime::parse_from_rfc3339(at).ok())
                    .map(|at| at.timestamp()),
            })
        })
        .collect()
}

/// The windows in OpenAI's usage answer: the account's own (`rate_limit`) and
/// each model's (`additional_rate_limits`, by `limit_name`), used percent and
/// unix-second resets.
pub(crate) fn codex_usage_windows(body: &Value) -> Vec<QuotaWindow> {
    let mut windows = rate_limit_windows(body.get("rate_limit"), None);
    for extra in body
        .get("additional_rate_limits")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
    {
        if let Some(name) = extra.get("limit_name").and_then(Value::as_str) {
            windows.extend(rate_limit_windows(extra.get("rate_limit"), Some(name)));
        }
    }
    windows
}

fn rate_limit_windows(rate_limit: Option<&Value>, name: Option<&str>) -> Vec<QuotaWindow> {
    let Some(rate_limit) = rate_limit else {
        return Vec::new();
    };
    ["primary_window", "secondary_window"]
        .into_iter()
        .filter_map(|key| {
            let window = rate_limit.get(key)?;
            let seconds = window
                .get("limit_window_seconds")?
                .as_i64()
                .filter(|s| *s > 0)?;
            Some(QuotaWindow {
                limit_name: name.map(str::to_string),
                window_minutes: seconds / 60,
                used_percent: window.get("used_percent")?.as_f64()?,
                reset_at: window
                    .get("reset_at")
                    .and_then(Value::as_i64)
                    .filter(|r| *r > 0),
            })
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    const NOW: i64 = 1_000_000;
    const HOUR: i64 = 3600;

    #[test]
    fn an_account_at_its_limit_is_read_again_once_its_reading_is_eight_hours_old() {
        assert!(!is_due(true, Some(NOW - 7 * HOUR), None, NOW));
        assert!(is_due(true, Some(NOW - 8 * HOUR), None, NOW));
        // No reading at all (held only by a refusal): read at once.
        assert!(is_due(true, None, None, NOW));
        // Below its limit, an account is read from its answers alone.
        assert!(!is_due(false, Some(NOW - 30 * HOUR), None, NOW));
    }

    #[test]
    fn a_card_out_of_balance_serves_again_once_its_balance_is_above_zero() {
        // A relay's balance can read below zero after the refusal.
        let since = NOW - 600;
        assert!(!balance_is_back(Some(-0.05), Some(-0.05), since, NOW));
        assert!(!balance_is_back(Some(0.0), Some(-0.05), since, NOW));
        assert!(balance_is_back(Some(0.01), Some(-0.05), since, NOW));
        assert!(balance_is_back(Some(5.0), None, since, NOW));
        // new-api refuses a request costing more than is left: above zero,
        // it waits for a top-up.
        assert!(!balance_is_back(Some(0.0096), Some(0.0096), since, NOW));
        assert!(balance_is_back(Some(20.0), Some(0.0096), since, NOW));
        // A balance that cannot be read: tried again an hour after the refusal.
        assert!(!balance_is_back(None, None, NOW - HOUR + 1, NOW));
        assert!(balance_is_back(None, Some(-0.05), NOW - HOUR, NOW));
    }

    #[test]
    fn a_read_that_failed_is_tried_again_an_hour_later() {
        let stale = Some(NOW - 9 * HOUR);
        assert!(!is_due(true, stale, Some(NOW - HOUR + 1), NOW));
        assert!(is_due(true, stale, Some(NOW - HOUR), NOW));
    }

    #[test]
    fn anthropics_usage_answer_gives_the_account_wide_windows() {
        // The shape of a live answer.
        let body = json!({
            "five_hour": { "utilization": 51.0, "resets_at": "2026-12-07T00:10:00.381438+00:00" },
            "seven_day": { "utilization": 62.0, "resets_at": "2026-12-13T11:00:00.381465+00:00" },
            "seven_day_opus": null,
            "seven_day_overage_included": null,
            "extra_usage": { "is_enabled": false, "monthly_limit": null },
        });
        assert_eq!(
            claude_usage_windows(&body),
            vec![
                QuotaWindow {
                    limit_name: None,
                    window_minutes: 300,
                    used_percent: 51.0,
                    reset_at: Some(1_796_602_200),
                },
                QuotaWindow {
                    limit_name: None,
                    window_minutes: 10080,
                    used_percent: 62.0,
                    reset_at: Some(1_797_159_600),
                },
            ]
        );
        // A five-hour window that is not running is left out.
        let body = json!({
            "five_hour": null,
            "seven_day": { "utilization": 100.0, "resets_at": "2026-12-07T04:00:00+00:00" },
        });
        let windows = claude_usage_windows(&body);
        assert_eq!(windows.len(), 1);
        assert_eq!(windows[0].window_minutes, 10080);
    }

    #[test]
    fn openais_usage_answer_gives_the_account_and_model_windows() {
        let body = json!({
            "rate_limit": {
                "primary_window": { "used_percent": 100.0, "limit_window_seconds": 604800, "reset_at": 1_796_907_615 },
                "secondary_window": null,
            },
            "additional_rate_limits": [{
                "limit_name": "GPT-5.3-Codex-Spark",
                "rate_limit": {
                    "primary_window": { "used_percent": 4.0, "limit_window_seconds": 18000, "reset_at": 1_796_600_000 },
                },
            }],
        });
        assert_eq!(
            codex_usage_windows(&body),
            vec![
                QuotaWindow {
                    limit_name: None,
                    window_minutes: 10080,
                    used_percent: 100.0,
                    reset_at: Some(1_796_907_615),
                },
                QuotaWindow {
                    limit_name: Some("GPT-5.3-Codex-Spark".to_string()),
                    window_minutes: 300,
                    used_percent: 4.0,
                    reset_at: Some(1_796_600_000),
                },
            ]
        );
    }

    #[test]
    fn a_reset_read_while_at_the_limit_brings_the_account_back() {
        let id = "quota-recheck-reset";
        let now = chrono::Utc::now().timestamp();
        let week_end = now + 3 * 24 * HOUR;
        let week_iso = chrono::DateTime::from_timestamp(week_end, 0)
            .unwrap()
            .to_rfc3339();
        account_pool::record_windows(
            id,
            None,
            vec![
                QuotaWindow {
                    limit_name: None,
                    window_minutes: 10080,
                    used_percent: 100.0,
                    reset_at: Some(week_end),
                },
                QuotaWindow {
                    limit_name: Some("7d_oi".to_string()),
                    window_minutes: 10080,
                    used_percent: 80.0,
                    reset_at: Some(week_end),
                },
            ],
        );
        assert!(account_pool::is_spent(id, None, 99, now));

        // A few points lower is a late answer: the account stays at its limit,
        // and the per-model window the usage answer does not carry keeps its
        // reading.
        let late = json!({ "seven_day": { "utilization": 97.0, "resets_at": week_iso } });
        take_reading(id, claude_usage_windows(&late)).unwrap();
        assert!(account_pool::is_spent(id, None, 99, now));
        let quota = account_pool::quota_snapshot().remove(id).unwrap();
        assert_eq!(quota.windows[1].limit_name.as_deref(), Some("7d_oi"));
        assert_eq!(quota.windows[1].used_percent, 80.0);

        // Reset on claude.ai, the week ending where it did: taken at once, and
        // Fable's week, ending with it, is reset with it.
        let reset = json!({
            "five_hour": null,
            "seven_day": { "utilization": 40.0, "resets_at": week_iso },
        });
        take_reading(id, claude_usage_windows(&reset)).unwrap();
        assert!(!account_pool::is_spent(id, None, 99, now));
        let quota = account_pool::quota_snapshot().remove(id).unwrap();
        assert_eq!(quota.windows.len(), 1);
        assert_eq!(quota.windows[0].used_percent, 40.0);
    }

    #[test]
    fn a_fable_reset_read_from_the_usage_answer_brings_an_account_held_for_fable_back() {
        // An account at 77 % of its week and 99 % of Fable's, both ending
        // together; after a Fable reset on claude.ai its card's usage read
        // gives 28 % of the week, ending a second earlier.
        let id = "quota-recheck-fable-reset";
        let fable = Some("quota-recheck-fable-model");
        let now = chrono::Utc::now().timestamp();
        let week_end = now + 5 * 24 * HOUR;
        account_pool::record_windows(
            id,
            fable,
            vec![
                QuotaWindow {
                    limit_name: None,
                    window_minutes: 10080,
                    used_percent: 77.0,
                    reset_at: Some(week_end),
                },
                QuotaWindow {
                    limit_name: Some("7d_oi".to_string()),
                    window_minutes: 10080,
                    used_percent: 99.0,
                    reset_at: Some(week_end),
                },
            ],
        );
        assert!(account_pool::is_spent(id, fable, 99, now));
        assert!(!account_pool::is_spent(id, None, 99, now));
        // Held for Fable alone, it is read again every eight hours.
        assert!(account_pool::is_spent_for_any_model(id, 99, now));
        assert!(is_due(
            account_pool::is_spent_for_any_model(id, 99, now),
            Some(now - 8 * HOUR),
            None,
            now
        ));

        let read = json!({
            "five_hour": { "utilization": 3.0, "resets_at": chrono::DateTime::from_timestamp(now + 4 * HOUR, 0).unwrap().to_rfc3339() },
            "seven_day": { "utilization": 28.0, "resets_at": chrono::DateTime::from_timestamp(week_end - 1, 0).unwrap().to_rfc3339() },
        });
        take_reading(id, claude_usage_windows(&read)).unwrap();
        assert!(!account_pool::is_spent(id, fable, 99, now));
        assert!(!account_pool::is_spent_for_any_model(id, 99, now));
        assert!(account_pool::quota_snapshot()[id]
            .windows
            .iter()
            .all(|w| w.limit_name.is_none()));
    }

    #[test]
    fn a_reading_without_an_account_wide_window_is_not_taken() {
        let id = "quota-recheck-empty";
        let now = chrono::Utc::now().timestamp();
        account_pool::record_windows(
            id,
            None,
            vec![QuotaWindow {
                limit_name: None,
                window_minutes: 10080,
                used_percent: 100.0,
                reset_at: Some(now + 24 * HOUR),
            }],
        );
        let empty = json!({ "five_hour": null, "seven_day": null });
        assert!(take_reading(id, claude_usage_windows(&empty)).is_err());
        assert!(account_pool::is_spent(id, None, 99, now));
    }
}
