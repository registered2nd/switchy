//! What the proxy needs to serve several subscription logins of one CLI as a
//! pool, whichever CLI it is: the settings, the quota each account last
//! reported, and advisory observations of their exit regions. `codex_pool`
//! and `claude_pool` hold what is specific to each login.

use std::collections::HashMap;
use std::sync::{Mutex, RwLock};

use once_cell::sync::Lazy;
use serde::{Deserialize, Serialize};

use crate::database::{Database, SwitchReason};
use crate::provider::Provider;
use crate::proxy::error::ProxyError;

/// Quota-driven rotation settings. Stored in the settings table.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct AccountPoolConfig {
    /// Move to the next account in the failover queue before the current one
    /// is spent. Off by default.
    #[serde(default)]
    pub enabled: bool,
    /// Used-percent at which an account is passed over.
    #[serde(default = "default_threshold")]
    pub threshold_percent: u8,
    /// ISO country codes to warn about in background exit observations.
    /// Empty turns the observations off. This field retains its saved name.
    #[serde(default = "default_blocked_exit_countries")]
    pub blocked_exit_countries: Vec<String>,
    /// Require an enforceable proxy or local TUN route for accounts without
    /// their own proxy. Router-proxied networks leave this off.
    #[serde(default)]
    pub require_proxy: bool,
    /// Open each pooled account's session window before it is needed by
    /// sending it one single-token request. Off by default: it spends quota
    /// with nobody present. See `keep_warm`.
    #[serde(default)]
    pub keep_warm_enabled: bool,
    /// How often each account is considered for a keep-warm request. A
    /// request goes out only when that account's session window is not
    /// already running.
    #[serde(default = "default_keep_warm_interval")]
    pub keep_warm_interval_minutes: u32,
    /// Sign Codex's shared background server in to the account the proxy
    /// serves, so `/status` in an open Codex window follows a switch. On by
    /// default; experimental. See `codex_engine`.
    #[serde(default = "default_codex_shared_session")]
    pub codex_shared_session: bool,
}

fn default_threshold() -> u8 {
    98
}

fn default_blocked_exit_countries() -> Vec<String> {
    vec!["CN".to_string()]
}

fn default_keep_warm_interval() -> u32 {
    60
}

fn default_codex_shared_session() -> bool {
    true
}

impl Default for AccountPoolConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            threshold_percent: default_threshold(),
            blocked_exit_countries: default_blocked_exit_countries(),
            require_proxy: false,
            keep_warm_enabled: false,
            keep_warm_interval_minutes: default_keep_warm_interval(),
            codex_shared_session: default_codex_shared_session(),
        }
    }
}

// ── Exit check ──────────────────────────────────────────────────────────────
//
// Region observations never hold or refuse requests. Route enforcement belongs
// to the outbound client.
const EXIT_OBSERVATION_TTL_SECS: u64 = 300;

#[derive(Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ProxyRouteStatus {
    pub route: String,
    pub target: String,
    pub country: Option<String>,
    pub ip: Option<String>,
    pub warning: Option<String>,
    pub checked_at: i64,
}

struct ExitObservation {
    status: ProxyRouteStatus,
    started_at: std::time::Instant,
    running: bool,
}

static EXIT_OBSERVATIONS: Lazy<Mutex<HashMap<String, ExitObservation>>> =
    Lazy::new(|| Mutex::new(HashMap::new()));

fn parse_exit_trace(body: &str) -> (Option<String>, Option<String>) {
    let field = |name: &str| {
        body.lines()
            .find_map(|line| line.strip_prefix(name)?.strip_prefix('='))
            .map(|v| v.trim().to_string())
            .filter(|v| !v.is_empty())
    };
    (field("ip"), field("loc"))
}

fn exit_status(
    route: String,
    target: String,
    trace: Result<String, String>,
    watched_countries: &[String],
    previous: Option<&ProxyRouteStatus>,
) -> ProxyRouteStatus {
    let parsed = trace.and_then(|body| {
        let (ip, country) = parse_exit_trace(&body);
        country
            .map(|country| (ip, country))
            .ok_or_else(|| "the exit check returned no country".to_string())
    });
    let (ip, country, warning) = match parsed {
        Ok((ip, country)) => {
            let warning = if watched_countries
                .iter()
                .any(|c| c.eq_ignore_ascii_case(&country))
            {
                Some(format!(
                    "Exit region {country} needs attention. Country checks do not stop requests."
                ))
            } else if let Some(old) = previous
                .and_then(|s| s.country.as_deref())
                .filter(|old| !old.eq_ignore_ascii_case(&country))
            {
                Some(format!("Exit country changed from {old} to {country}. Country checks do not stop requests."))
            } else {
                None
            };
            (ip, Some(country), warning)
        }
        Err(error) => (
            previous.and_then(|s| s.ip.clone()),
            previous.and_then(|s| s.country.clone()),
            Some(format!(
                "Could not verify the exit region: {error}. Country checks do not stop requests."
            )),
        ),
    };
    ProxyRouteStatus {
        route,
        target,
        country,
        ip,
        warning,
        checked_at: chrono::Utc::now().timestamp(),
    }
}

async fn fetch_exit_trace(
    trace_url: &str,
    proxy_config: Option<&crate::provider::ProviderProxyConfig>,
) -> Result<String, String> {
    let response = super::http_client::get_for_provider(proxy_config)?
        .get(trace_url)
        .timeout(std::time::Duration::from_secs(10))
        .send()
        .await
        .map_err(|e| e.to_string())?;
    if !response.status().is_success() {
        return Err(format!("exit check answered {}", response.status()));
    }
    response.text().await.map_err(|e| e.to_string())
}

/// Schedule a background region observation. The legacy name is kept for
/// callers; country lookups cannot prevent them from sending a request.
pub async fn ensure_exit_allowed(
    db: &Database,
    provider: &Provider,
    trace_url: &str,
) -> Result<(), ProxyError> {
    let watched = db
        .get_account_pool_config()
        .unwrap_or_default()
        .blocked_exit_countries;
    if watched.is_empty() {
        return Ok(());
    }
    let proxy_config = provider
        .meta
        .as_ref()
        .and_then(|m| m.proxy_config.as_ref())
        .cloned();
    let trace_url = trace_url.to_string();
    // Route discovery and network I/O happen after the request is released.
    tauri::async_runtime::spawn(async move {
        let route = super::http_client::effective_proxy_url(proxy_config.as_ref());
        let route_label = route
            .as_ref()
            .ok()
            .and_then(|r| r.as_deref())
            .map(super::http_client::mask_url)
            .unwrap_or_else(|| "Network route".to_string());
        let route_key = format!(
            "{}|{trace_url}",
            super::http_client::route_cache_key(proxy_config.as_ref())
                .unwrap_or_else(|_| route_label.clone())
        );
        let target = url::Url::parse(&trace_url)
            .ok()
            .and_then(|u| u.host_str().map(str::to_string))
            .unwrap_or_default();
        let previous = {
            let mut observations = EXIT_OBSERVATIONS.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(old) = observations.get(&route_key) {
                if old.running || old.started_at.elapsed().as_secs() < EXIT_OBSERVATION_TTL_SECS {
                    return;
                }
            }
            let previous = observations.get(&route_key).map(|old| old.status.clone());
            let status = previous.clone().unwrap_or(ProxyRouteStatus {
                route: route_label.clone(),
                target: target.clone(),
                country: None,
                ip: None,
                warning: None,
                checked_at: 0,
            });
            observations.insert(
                route_key.clone(),
                ExitObservation {
                    status,
                    started_at: std::time::Instant::now(),
                    running: true,
                },
            );
            previous
        };
        let result = match route {
            Ok(_) => fetch_exit_trace(&trace_url, proxy_config.as_ref()).await,
            Err(error) => Err(error),
        };
        let status = exit_status(route_label, target, result, &watched, previous.as_ref());
        if let Some(warning) = &status.warning {
            log::warn!(
                "[exit_region] {} via {}: {warning}",
                status.target,
                status.route
            );
        } else {
            log::info!(
                "[exit_region] {} via {}: {} ({})",
                status.target,
                status.route,
                status.country.as_deref().unwrap_or("unknown"),
                status.ip.as_deref().unwrap_or("unknown")
            );
        }
        let mut observations = EXIT_OBSERVATIONS.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(old) = observations.get_mut(&route_key) {
            old.status = status;
            old.running = false;
        }
        observations.retain(|_, old| old.running || old.started_at.elapsed().as_secs() < 3600);
    });
    Ok(())
}

pub fn proxy_route_status() -> Vec<ProxyRouteStatus> {
    let mut statuses: Vec<_> = EXIT_OBSERVATIONS
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .values()
        .filter(|o| o.status.checked_at > 0 && o.started_at.elapsed().as_secs() < 3600)
        .map(|o| o.status.clone())
        .collect();
    statuses.sort_by(|a, b| b.checked_at.cmp(&a.checked_at));
    let mut seen = std::collections::HashSet::new();
    statuses.retain(|s| seen.insert((s.route.clone(), s.target.clone())));
    statuses
}

// ── Quota ───────────────────────────────────────────────────────────────────

/// One rate-limit window as OpenAI reported it.
#[derive(Debug, Clone, Serialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct QuotaWindow {
    /// Model family the window is scoped to; `None` for the account-wide one.
    pub limit_name: Option<String>,
    pub window_minutes: i64,
    pub used_percent: f64,
    /// Unix seconds.
    pub reset_at: Option<i64>,
}

#[derive(Debug, Clone, Default, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct AccountQuota {
    /// The account-wide windows from the latest response, and every
    /// model-scoped window last reported, by name.
    pub windows: Vec<QuotaWindow>,
    /// Unix seconds of the response these came from.
    pub observed_at: i64,
    /// Set when upstream refused the account outright; unix seconds.
    pub limited_until: Option<i64>,
    /// Model-scoped windows upstream refused, by window name; unix seconds.
    pub scoped_limited_until: HashMap<String, i64>,
    /// Set when a relay refused the account a request because the balance
    /// behind its key is used up; unix seconds. It holds the account at its
    /// limit, with no end of its own, until its balance reads above zero
    /// (`quota_recheck`).
    pub out_of_balance_since: Option<i64>,
    /// The balance read right after that refusal, in dollars, when it could be
    /// read. A relay that refuses a request costing more than is left (new-api's
    /// pre-charge) is still above zero; the account serves again once its
    /// balance is above this too.
    #[serde(skip)]
    balance_at_refusal: Option<f64>,
    /// When a usage reset was last taken, by window name and length; unix
    /// seconds.
    #[serde(skip)]
    usage_reset_at: HashMap<(Option<String>, i64), i64>,
}

static QUOTAS: Lazy<RwLock<HashMap<String, AccountQuota>>> =
    Lazy::new(|| RwLock::new(HashMap::new()));

/// For each model, the model-scoped windows its responses carry. Anthropic
/// reports only the windows that apply to the model that answered (a Fable
/// response carries `7d_oi`, an Opus one does not), so this is learned from
/// responses rather than known in advance, and kept in the settings table
/// under `MODEL_SCOPES_KEY` for the next run.
static MODEL_SCOPES: Lazy<RwLock<HashMap<String, Vec<String>>>> =
    Lazy::new(|| RwLock::new(HashMap::new()));

const MODEL_SCOPES_KEY: &str = "account_pool_model_scopes";

/// Stores the windows a response reported for the account that served it.
/// Account-wide windows replace the previous ones; a model-scoped window
/// replaces only its own earlier reading, since a response for another model
/// does not carry it, until a reset of the account-wide window it runs with
/// (`end_model_windows`). `model` is the model the response answered, when
/// known.
pub fn record_windows(provider_id: &str, model: Option<&str>, mut windows: Vec<QuotaWindow>) {
    if let Some(model) = model {
        let scoped: Vec<String> = windows
            .iter()
            .filter_map(|w| w.limit_name.clone())
            .collect();
        let changed = {
            let mut scopes = MODEL_SCOPES.write().unwrap_or_else(|e| e.into_inner());
            scopes.insert(model.to_string(), scoped.clone()).as_ref() != Some(&scoped)
        };
        if changed {
            save_model_scopes();
        }
    }
    let now = chrono::Utc::now().timestamp();
    let mut quotas = QUOTAS.write().unwrap_or_else(|e| e.into_inner());
    let entry = quotas.entry(provider_id.to_string()).or_default();
    let reset = ignore_late_answers(provider_id, entry, &mut windows, now);
    let changed = if QUOTA_HISTORY.get().is_some() {
        let mut changed = changed_readings(&entry.windows, &windows);
        // A model's window read with the reset is kept with it, so that after
        // a restart it is not taken for a reading from before the reset.
        for w in windows.iter().filter(|w| runs_with(w, &reset)) {
            if !changed.contains(w) {
                changed.push(w.clone());
            }
        }
        changed
    } else {
        Vec::new()
    };
    end_model_windows(provider_id, entry, &reset, &windows);
    merge_windows(entry, windows);
    entry.observed_at = now;
    entry.limited_until = None;
    let observed_at = entry.observed_at;
    drop(quotas);
    save_readings(provider_id, &changed, observed_at);
}

/// Reset times this close count as the same: one window's reset moves by
/// seconds from one answer to the next, and two accounts' weeks can end
/// within seconds of each other.
const SAME_RESET_SECS: i64 = 3600;

/// Whether two readings are of the same window: same name and length, and
/// resets within `SAME_RESET_SECS` of each other.
fn same_window(a: &QuotaWindow, b: &QuotaWindow) -> bool {
    a.limit_name == b.limit_name
        && a.window_minutes == b.window_minutes
        && match (a.reset_at, b.reset_at) {
            (Some(x), Some(y)) => (x - y).abs() <= SAME_RESET_SECS,
            (x, y) => x == y,
        }
}

/// A reading at most this many points below the stored one of the same window
/// is an earlier answer arriving late; one further below is a usage reset,
/// which leaves the window's end where it was. Late answers have read one or
/// two points low; resets have read 11 to 99 points lower.
const LATE_ANSWER_MAX_DROP: f64 = 5.0;

/// For this long after a reset is taken, a reading more than
/// `LATE_ANSWER_MAX_DROP` above the stored one is an answer from before the
/// reset arriving late. Late answers have come up to two minutes behind a
/// newer one, and usage that is being read climbs a point or two at a time.
const LATE_ANSWER_SECS: i64 = 600;

/// Answers to requests running side by side arrive out of order, so a reading
/// a few points below the stored one of the same window is an older answer
/// and the stored one stands. Without this an account at its switch-away
/// limit reads 99, 98, 99 within seconds and is passed over and taken back in
/// turn. A reading further below is a reset the provider granted and is taken
/// at once; for `LATE_ANSWER_SECS` after it, a reading as far above the
/// stored one is an answer from before the reset, and the stored one stands.
/// A reset can also start a new window before the stored one ends (`moved_window`).
/// Returns the stored windows a reset in this reading ended.
fn ignore_late_answers(
    provider_id: &str,
    stored: &mut AccountQuota,
    windows: &mut [QuotaWindow],
    now: i64,
) -> Vec<QuotaWindow> {
    let mut reset = Vec::new();
    for new in windows.iter_mut().filter(|w| w.reset_at.is_some()) {
        let Some(stored_window) = stored
            .windows
            .iter()
            .find(|old| same_window(old, new))
            .cloned()
        else {
            reset.extend(moved_window(provider_id, stored, new, now));
            continue;
        };
        let old = stored_window.used_percent;
        let key = (new.limit_name.clone(), new.window_minutes);
        if new.used_percent < old - LATE_ANSWER_MAX_DROP {
            log::info!(
                "[account_pool] provider={provider_id}: {} {}-minute window fell from {old:.0}% to {:.0}% before its reset; taking it as a usage reset",
                new.limit_name.as_deref().unwrap_or("account-wide"),
                new.window_minutes,
                new.used_percent
            );
            stored.usage_reset_at.insert(key, now);
            reset.push(stored_window);
        } else if new.used_percent < old
            || (new.used_percent > old + LATE_ANSWER_MAX_DROP
                && stored
                    .usage_reset_at
                    .get(&key)
                    .is_some_and(|at| now - at < LATE_ANSWER_SECS))
        {
            new.used_percent = old;
        }
    }
    reset
}

/// A reading of a window whose stored reading, of the same name and length,
/// names a reset more than `SAME_RESET_SECS` away that has not yet come. One
/// that ends later and reads lower is a reset that started a new window:
/// OpenAI's banked reset starts a fresh week at once (from near 100 % of a
/// week ending in two days to 0 % of one ending a week later). It is taken,
/// as any reading of another window is, and for
/// `LATE_ANSWER_SECS` after it a reading of the window that ended sooner is an
/// answer from before the reset, and the stored one stands. Returns the stored
/// window such a reset ended.
fn moved_window(
    provider_id: &str,
    stored: &mut AccountQuota,
    new: &mut QuotaWindow,
    now: i64,
) -> Option<QuotaWindow> {
    let old = stored
        .windows
        .iter()
        .find(|old| {
            old.limit_name == new.limit_name
                && old.window_minutes == new.window_minutes
                && old.reset_at.is_some_and(|reset| reset > now)
        })
        .cloned()?;
    let (Some(old_reset), Some(new_reset)) = (old.reset_at, new.reset_at) else {
        return None;
    };
    let key = (new.limit_name.clone(), new.window_minutes);
    if new_reset > old_reset {
        if new.used_percent < old.used_percent {
            log::info!(
                "[account_pool] provider={provider_id}: {} {}-minute window fell from {:.0}% to {:.0}% and its reset moved from {old_reset} to {new_reset} before it came; taking it as a usage reset",
                new.limit_name.as_deref().unwrap_or("account-wide"),
                new.window_minutes,
                old.used_percent,
                new.used_percent
            );
            stored.usage_reset_at.insert(key, now);
            return Some(old);
        }
    } else if stored
        .usage_reset_at
        .get(&key)
        .is_some_and(|at| now - at < LATE_ANSWER_SECS)
    {
        *new = old;
    }
    None
}

/// Whether `window` is a model's window that runs with one of the account-wide
/// windows `reset` holds: the same length, ending within `SAME_RESET_SECS` of
/// it. Fable's week (`7d_oi`) ends with the account's week.
fn runs_with(window: &QuotaWindow, reset: &[QuotaWindow]) -> bool {
    window.limit_name.is_some()
        && reset.iter().any(|account_wide| {
            account_wide.limit_name.is_none()
                && account_wide.window_minutes == window.window_minutes
                && ends_together(account_wide.reset_at, window.reset_at)
        })
}

fn ends_together(a: Option<i64>, b: Option<i64>) -> bool {
    matches!((a, b), (Some(a), Some(b)) if (a - b).abs() <= SAME_RESET_SECS)
}

/// A reset of an account-wide window resets each model's window that runs with
/// it. Every reset of a running Claude week read so far took Fable's week to
/// 0 % with it, ending where it did: a Fable reset on claude.ai lowers the
/// week by Fable's share, and a full one takes it to 0 %.
/// Anthropic's usage answer carries no model's window, and no request for a
/// model goes to an account at its limit for that model, so without this an
/// account held for Fable stays held until Fable's recorded reset. Each stored
/// window and refusal of a model that runs with a window `reset` holds, and
/// that `reading` does not carry, is dropped: the account is no longer at its
/// limit for that model, and the model's next answer reads its window again.
fn end_model_windows(
    provider_id: &str,
    stored: &mut AccountQuota,
    reset: &[QuotaWindow],
    reading: &[QuotaWindow],
) {
    if reset.is_empty() {
        return;
    }
    let carried = |name: &str| {
        reading
            .iter()
            .any(|w| w.limit_name.as_deref() == Some(name))
    };
    let mut ended = Vec::new();
    stored.windows.retain(|w| {
        let ends = runs_with(w, reset) && !w.limit_name.as_deref().is_some_and(carried);
        if ends {
            ended.push(w.clone());
        }
        !ends
    });
    for w in ended {
        let name = w.limit_name.unwrap_or_default();
        stored.scoped_limited_until.remove(&name);
        log::info!(
            "[account_pool] provider={provider_id}: its {name} {}-minute window ends with the account-wide one just reset; dropping its {:.0}% reading until an answer carries it again",
            w.window_minutes,
            w.used_percent
        );
    }
}

/// Where readings are kept; set once the database is open.
static QUOTA_HISTORY: std::sync::OnceLock<std::sync::Arc<crate::database::Database>> =
    std::sync::OnceLock::new();

/// Starts keeping each account's quota readings in the database, after taking
/// back the ones kept by the last run (`restore_readings`). Called at launch,
/// before the proxy serves a request.
pub fn keep_quota_history(db: std::sync::Arc<crate::database::Database>) {
    restore_readings(&db, chrono::Utc::now().timestamp());
    let _ = QUOTA_HISTORY.set(db);
}

/// Takes back the last reading of each account's windows that have not reset
/// by `now`, and which model-scoped windows each model's answers carry.
/// Without them a run starts knowing nothing, and an account at its limit
/// looks fresh until a request sent to it says otherwise. A model's window
/// whose account-wide window was reset after it was read is not taken back,
/// as the reset dropped it (`end_model_windows`). An account that already
/// holds a reading keeps it, as does a model already learned.
fn restore_readings(db: &Database, now: i64) {
    match db.last_quota_readings(now) {
        Ok(readings) => {
            let drops = db
                .account_wide_drops(now - SAME_RESET_SECS)
                .unwrap_or_else(|e| {
                    log::warn!("[account_pool] could not read the quota readings' resets: {e}");
                    Vec::new()
                });
            let mut restored: HashMap<String, AccountQuota> = HashMap::new();
            let mut ended = 0;
            for (provider_id, window, observed_at) in readings {
                if reset_after(&provider_id, &window, observed_at, &drops) {
                    ended += 1;
                    continue;
                }
                let quota = restored.entry(provider_id).or_default();
                quota.observed_at = quota.observed_at.max(observed_at);
                quota.windows.push(window);
            }
            let accounts = restored.len();
            let mut quotas = QUOTAS.write().unwrap_or_else(|e| e.into_inner());
            for (provider_id, mut quota) in restored {
                sort_windows(&mut quota.windows);
                quotas.entry(provider_id).or_insert(quota);
            }
            log::info!(
                "[account_pool] took back the last quota readings of {accounts} accounts, leaving out {ended} model windows a later reset ended"
            );
        }
        Err(e) => log::warn!("[account_pool] could not read the last quota readings: {e}"),
    }
    let saved: HashMap<String, Vec<String>> = db
        .get_setting(MODEL_SCOPES_KEY)
        .ok()
        .flatten()
        .and_then(|json| serde_json::from_str(&json).ok())
        .unwrap_or_default();
    let mut scopes = MODEL_SCOPES.write().unwrap_or_else(|e| e.into_inner());
    for (model, names) in saved {
        scopes.entry(model).or_insert(names);
    }
}

/// Whether `window`, a reading of `provider_id`'s kept at `observed_at`, is a
/// model's window that a reset of the account-wide window it runs with, read
/// after it, ended. `drops` are the account's kept account-wide readings lower
/// than the one kept before them (`Database::account_wide_drops`).
fn reset_after(
    provider_id: &str,
    window: &QuotaWindow,
    observed_at: i64,
    drops: &[(String, QuotaWindow, QuotaWindow, i64)],
) -> bool {
    drops.iter().any(|(id, before, after, read_at)| {
        id == provider_id
            && *read_at > observed_at
            && runs_with(window, std::slice::from_ref(before))
            && was_reset(before, after, *read_at)
    })
}

/// Whether `after`, read at `read_at` and kept right after `before`, is a reset
/// as `ignore_late_answers` takes one: more than `LATE_ANSWER_MAX_DROP` lower
/// in the same window, or lower in a window ending later while `before`'s was
/// still running.
fn was_reset(before: &QuotaWindow, after: &QuotaWindow, read_at: i64) -> bool {
    if same_window(before, after) {
        return after.used_percent < before.used_percent - LATE_ANSWER_MAX_DROP;
    }
    matches!(
        (before.reset_at, after.reset_at),
        (Some(ended), Some(new)) if new > ended && ended > read_at
    ) && after.used_percent < before.used_percent
}

/// One save of `MODEL_SCOPES` at a time, each of the map as it is when the
/// save starts, so the last one saved is the latest.
static MODEL_SCOPES_SAVE: Mutex<()> = Mutex::new(());

fn save_model_scopes() {
    let Some(db) = QUOTA_HISTORY.get() else {
        return;
    };
    let _saving = MODEL_SCOPES_SAVE.lock().unwrap_or_else(|e| e.into_inner());
    let scopes = MODEL_SCOPES
        .read()
        .unwrap_or_else(|e| e.into_inner())
        .clone();
    let saved = serde_json::to_string(&scopes)
        .map_err(|e| e.to_string())
        .and_then(|json| {
            db.set_setting(MODEL_SCOPES_KEY, &json)
                .map_err(|e| e.to_string())
        });
    if let Err(e) = saved {
        log::warn!("[account_pool] could not save which windows each model's answers carry: {e}");
    }
}

/// The windows worth a history row: a whole-point change in the share used,
/// or a new window (its reset moved by more than an hour).
fn changed_readings(previous: &[QuotaWindow], windows: &[QuotaWindow]) -> Vec<QuotaWindow> {
    windows
        .iter()
        .filter(|new| {
            !previous.iter().any(|old| {
                same_window(old, new) && old.used_percent.floor() == new.used_percent.floor()
            })
        })
        .cloned()
        .collect()
}

fn save_readings(provider_id: &str, windows: &[QuotaWindow], observed_at: i64) {
    let Some(db) = QUOTA_HISTORY.get() else {
        return;
    };
    for w in windows {
        if let Err(e) = db.record_quota_reading(
            provider_id,
            w.limit_name.as_deref(),
            w.window_minutes,
            w.used_percent,
            w.reset_at,
            observed_at,
        ) {
            log::warn!(
                "[account_pool] could not save the quota reading of provider={provider_id}: {e}"
            );
        }
    }
}

fn merge_windows(entry: &mut AccountQuota, windows: Vec<QuotaWindow>) {
    entry.windows.retain(|old| {
        old.limit_name.is_some()
            && !windows.iter().any(|new| {
                new.limit_name == old.limit_name && new.window_minutes == old.window_minutes
            })
    });
    for name in windows.iter().filter_map(|w| w.limit_name.as_ref()) {
        entry.scoped_limited_until.remove(name);
    }
    entry.windows.extend(windows);
    sort_windows(&mut entry.windows);
}

/// Account-wide windows first, then model-scoped ones by name, each by length.
fn sort_windows(windows: &mut [QuotaWindow]) {
    windows.sort_by(|a, b| {
        (a.limit_name.is_some(), &a.limit_name, a.window_minutes).cmp(&(
            b.limit_name.is_some(),
            &b.limit_name,
            b.window_minutes,
        ))
    });
}

/// Records an outright usage-limit refusal, so the account is passed over
/// until `until` (unix seconds).
pub fn record_limited_until(provider_id: &str, until: i64) {
    let mut quotas = QUOTAS.write().unwrap_or_else(|e| e.into_inner());
    quotas
        .entry(provider_id.to_string())
        .or_default()
        .limited_until = Some(until);
    log::info!(
        "[account_pool] provider={provider_id} hit its usage limit; passing it over until {until}"
    );
}

/// Whether upstream refused the account outright for usage and its limit has
/// not yet reset.
pub fn is_limited(provider_id: &str, now: i64) -> bool {
    QUOTAS
        .read()
        .unwrap_or_else(|e| e.into_inner())
        .get(provider_id)
        .and_then(|q| q.limited_until)
        .is_some_and(|until| until > now)
}

/// Records a refusal on one model-scoped window, so the account is passed
/// over for the models that window applies to, and only those, until
/// `until` (unix seconds).
pub fn record_scoped_limited_until(provider_id: &str, window: &str, until: i64) {
    let mut quotas = QUOTAS.write().unwrap_or_else(|e| e.into_inner());
    quotas
        .entry(provider_id.to_string())
        .or_default()
        .scoped_limited_until
        .insert(window.to_string(), until);
    log::info!(
        "[account_pool] provider={provider_id} hit its {window} limit; passing it over for that model until {until}"
    );
}

/// Records that a relay refused `provider_id` a request because the balance
/// behind its key is used up, so the account is held at its limit until its
/// balance is back above zero. Returns whether it was not held already.
pub fn record_out_of_balance(provider_id: &str, now: i64) -> bool {
    let mut quotas = QUOTAS.write().unwrap_or_else(|e| e.into_inner());
    let entry = quotas.entry(provider_id.to_string()).or_default();
    if entry.out_of_balance_since.is_some() {
        return false;
    }
    entry.out_of_balance_since = Some(now);
    entry.balance_at_refusal = None;
    log::info!(
        "[account_pool] provider={provider_id} was refused for its balance; holding it at its limit until its balance is above zero"
    );
    true
}

/// Notes the balance `provider_id` held right after it was refused for it,
/// in dollars.
pub fn note_balance_at_refusal(provider_id: &str, balance: f64) {
    let mut quotas = QUOTAS.write().unwrap_or_else(|e| e.into_inner());
    if let Some(entry) = quotas
        .get_mut(provider_id)
        .filter(|q| q.out_of_balance_since.is_some())
    {
        entry.balance_at_refusal = Some(balance);
    }
}

/// The accounts held for their balance: each with when it was refused and the
/// balance read right after, if it could be read.
pub fn held_for_balance() -> Vec<(String, i64, Option<f64>)> {
    QUOTAS
        .read()
        .unwrap_or_else(|e| e.into_inner())
        .iter()
        .filter_map(|(id, q)| Some((id.clone(), q.out_of_balance_since?, q.balance_at_refusal)))
        .collect()
}

fn is_out_of_balance(provider_id: &str) -> bool {
    QUOTAS
        .read()
        .unwrap_or_else(|e| e.into_inner())
        .get(provider_id)
        .is_some_and(|q| q.out_of_balance_since.is_some())
}

/// Ends `provider_id`'s hold for its balance, `why` saying what ended it in
/// the log. Returns whether it was held.
pub fn clear_out_of_balance(provider_id: &str, why: &str) -> bool {
    if !is_out_of_balance(provider_id) {
        return false;
    }
    let mut quotas = QUOTAS.write().unwrap_or_else(|e| e.into_inner());
    let Some(entry) = quotas.get_mut(provider_id) else {
        return false;
    };
    if entry.out_of_balance_since.take().is_none() {
        return false;
    }
    entry.balance_at_refusal = None;
    log::info!("[account_pool] provider={provider_id} {why}; it serves again");
    true
}

/// Whether the account should be passed over for a request for `model`:
/// refused outright and not yet reset, held for a balance used up, an
/// account-wide window at or past the threshold, or a window scoped to that
/// model at or past it. Windows scoped to other models do not count. With no
/// model, only account-wide ones do.
pub fn is_spent(provider_id: &str, model: Option<&str>, threshold_percent: u8, now: i64) -> bool {
    let quotas = QUOTAS.read().unwrap_or_else(|e| e.into_inner());
    let Some(quota) = quotas.get(provider_id) else {
        return false;
    };
    let scopes = MODEL_SCOPES.read().unwrap_or_else(|e| e.into_inner());
    quota_is_spent(
        quota,
        &applicable_scopes(&scopes, model),
        threshold_percent,
        now,
    )
}

/// Whether the account is passed over for some request: at its limit
/// account-wide, or for one model, by that model's window or a refusal of it.
pub fn is_spent_for_any_model(provider_id: &str, threshold_percent: u8, now: i64) -> bool {
    let quotas = QUOTAS.read().unwrap_or_else(|e| e.into_inner());
    let Some(quota) = quotas.get(provider_id) else {
        return false;
    };
    let scopes: Vec<String> = quota
        .windows
        .iter()
        .filter_map(|w| w.limit_name.clone())
        .chain(quota.scoped_limited_until.keys().cloned())
        .collect();
    quota_is_spent(quota, &scopes, threshold_percent, now)
}

/// The model-scoped windows that apply to `model`: the ones its responses
/// carry, and one named for the model itself, which is how Codex names them.
fn applicable_scopes(scopes: &HashMap<String, Vec<String>>, model: Option<&str>) -> Vec<String> {
    let Some(model) = model else {
        return Vec::new();
    };
    let mut names = scopes.get(model).cloned().unwrap_or_default();
    names.push(model.to_ascii_lowercase());
    names
}

fn window_applies(name: &str, scopes: &[String]) -> bool {
    let normalized = name.to_ascii_lowercase().replace(' ', "-");
    scopes
        .iter()
        .any(|s| s == name || s.to_ascii_lowercase() == normalized)
}

/// When the account's session window resets: the shortest account-wide
/// window, the one a single request opens. `None` when no response has
/// reported one, which is also what an account nobody has used looks like.
pub fn session_window_reset(provider_id: &str) -> Option<i64> {
    let quotas = QUOTAS.read().unwrap_or_else(|e| e.into_inner());
    session_reset_of(quotas.get(provider_id)?)
}

fn session_reset_of(quota: &AccountQuota) -> Option<i64> {
    quota
        .windows
        .iter()
        .filter(|w| w.limit_name.is_none())
        .min_by_key(|w| w.window_minutes)?
        .reset_at
}

fn quota_is_spent(
    quota: &AccountQuota,
    scopes: &[String],
    threshold_percent: u8,
    now: i64,
) -> bool {
    limits_reached(quota, scopes, threshold_percent, now)
        .next()
        .is_some()
}

/// What holds the account at its limit for these scopes, as the time each
/// ends: an outright refusal not yet reset, a refusal of a window that
/// applies, a balance used up, or a window that applies at or past the
/// threshold. `None` for a balance used up, which ends when the account is
/// topped up, and for a window reading that names no reset.
fn limits_reached<'a>(
    quota: &'a AccountQuota,
    scopes: &'a [String],
    threshold_percent: u8,
    now: i64,
) -> impl Iterator<Item = Option<i64>> + 'a {
    let refusals = quota
        .limited_until
        .into_iter()
        .chain(
            quota
                .scoped_limited_until
                .iter()
                .filter(move |(name, _)| window_applies(name, scopes))
                .map(|(_, until)| *until),
        )
        .filter(move |until| *until > now)
        .map(Some);
    let balance = quota.out_of_balance_since.map(|_| None);
    let windows = quota
        .windows
        .iter()
        .filter(move |w| {
            w.limit_name
                .as_deref()
                .is_none_or(|name| window_applies(name, scopes))
                && w.used_percent >= f64::from(threshold_percent)
                // A window whose reset has passed is a stale reading of a fresh one.
                && w.reset_at.is_none_or(|reset| reset > now)
        })
        .map(|w| w.reset_at);
    refusals.chain(balance).chain(windows)
}

/// When an account at its limit for these scopes comes back below it: the
/// latest end of what holds it there. `None` when it is not at its limit, or
/// when something holding it names no end.
fn back_below_limit_at(
    quota: &AccountQuota,
    scopes: &[String],
    threshold_percent: u8,
    now: i64,
) -> Option<i64> {
    limits_reached(quota, scopes, threshold_percent, now)
        .try_fold(None, |latest: Option<i64>, end| {
            end.map(|end| Some(latest.map_or(end, |l| l.max(end))))
        })?
}

/// The soonest one of `providers` at its limit for `model` comes back below
/// it (its own switch-away limit, or `pool_threshold`), unix seconds. `None`
/// when none of them names when.
pub fn first_back_below_limit(
    providers: &[Provider],
    model: Option<&str>,
    pool_threshold: u8,
    now: i64,
) -> Option<i64> {
    let quotas = QUOTAS.read().unwrap_or_else(|e| e.into_inner());
    let scopes = applicable_scopes(
        &MODEL_SCOPES.read().unwrap_or_else(|e| e.into_inner()),
        model,
    );
    providers
        .iter()
        .filter_map(|p| {
            back_below_limit_at(
                quotas.get(&p.id)?,
                &scopes,
                threshold_for(p, pool_threshold),
                now,
            )
        })
        .min()
}

/// When the account's weekly window resets: the longest account-wide window,
/// while it is running. `None` when no response has reported one or the last
/// reading's reset has passed.
fn weekly_reset_of(quota: &AccountQuota, now: i64) -> Option<i64> {
    quota
        .windows
        .iter()
        .filter(|w| w.limit_name.is_none())
        .max_by_key(|w| w.window_minutes)?
        .reset_at
        .filter(|reset| *reset > now)
}

/// The usage percentage at which rotation passes `provider` over: its own
/// switch-away limit when it has a valid one, otherwise the pool's.
pub fn threshold_for(provider: &Provider, pool_threshold: u8) -> u8 {
    provider
        .meta
        .as_ref()
        .and_then(|m| m.rotation_threshold_percent)
        .filter(|t| (THRESHOLD_MIN..=100).contains(t))
        .unwrap_or(pool_threshold)
}

/// The lowest switch-away limit, for the pool and for one account.
pub const THRESHOLD_MIN: u8 = 50;

/// How long an account the pool passed over is kept from taking an app back
/// by recovery: until this long has gone by without it being passed over
/// again. Recovery serves quota that would expire at a weekly reset, so an
/// hour's wait costs little of it.
const RECOVERY_HOLD_SECS: i64 = 3600;

/// When the pool last passed each account over after a failure that says
/// something about the account. Unix seconds. An account at its limit for one
/// model alone is not noted: the request for that model moves and the app
/// stays where it is (`at_limit_for_the_model_alone`), so its place for other
/// models does not change.
static PASSED_OVER: Lazy<Mutex<HashMap<String, i64>>> = Lazy::new(|| Mutex::new(HashMap::new()));

/// Notes that a request moved off `provider_id` after a failure that says
/// something about the account, so recovery does not move the app straight
/// back onto it.
pub fn note_passed_over(provider_id: &str) {
    note_passed_over_at(provider_id, chrono::Utc::now().timestamp());
}

fn note_passed_over_at(provider_id: &str, now: i64) {
    PASSED_OVER
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .insert(provider_id.to_string(), now);
}

fn passed_over_recently(provider_id: &str, now: i64) -> bool {
    PASSED_OVER
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .get(provider_id)
        .is_some_and(|at| now - at < RECOVERY_HOLD_SECS)
}

/// Whether an account whose week ends at `challenger` takes the lead from the
/// current account, whose week ends at `current`: only when it ends more than
/// `SAME_RESET_SECS` sooner, or the current account has no running week.
fn takes_the_lead(challenger: Option<i64>, current: Option<i64>) -> bool {
    match (challenger, current) {
        (Some(challenger), Some(current)) => challenger + SAME_RESET_SECS < current,
        (Some(_), None) => true,
        (None, _) => false,
    }
}

/// A subscription account served from its stored login (a ChatGPT login for
/// Codex, a captured Claude login), as against a relay or API-key card, which
/// is paid for by the request.
pub fn is_pooled_account(provider: &Provider) -> bool {
    super::codex_pool::is_chatgpt_provider(provider)
        || super::claude_pool::is_oauth_provider(provider)
}

/// Whether every subscription account in `pool` that can serve is at its
/// limit for `model` while one of them is still below it for other models: a
/// relay that serves such a request serves it for the model alone. An account
/// whose login needs a new sign-in serves nothing and is not counted.
pub fn spent_for_the_model_alone(
    pool: &[Provider],
    model: Option<&str>,
    pool_threshold: u8,
    now: i64,
) -> bool {
    let accounts: Vec<&Provider> = pool
        .iter()
        .filter(|p| {
            is_pooled_account(p)
                && !super::claude_pool::login_lapsed(p)
                && !super::codex_pool::needs_sign_in(p)
        })
        .collect();
    let below = |p: &Provider, model: Option<&str>| {
        !is_spent(&p.id, model, threshold_for(p, pool_threshold), now)
    };
    model.is_some()
        && accounts.iter().all(|&p| !below(p, model))
        && accounts.iter().any(|&p| below(p, None))
}

/// Whether `provider` is at its limit for `model` alone: passed over for that
/// model's own window or refusal while below its limit account-wide, with a
/// login that can serve. A request for `model` then moves to another account
/// and the app stays on this one, which still serves every other model.
pub fn at_limit_for_the_model_alone(
    provider: &Provider,
    model: Option<&str>,
    pool_threshold: u8,
    now: i64,
) -> bool {
    let threshold = threshold_for(provider, pool_threshold);
    model.is_some()
        && !super::claude_pool::login_lapsed(provider)
        && !super::codex_pool::needs_sign_in(provider)
        && is_spent(&provider.id, model, threshold, now)
        && !is_spent(&provider.id, None, threshold, now)
}

/// Orders accounts for `model`. Every subscription account not at its limit
/// for `model` comes before every relay or API-key card, whichever is the
/// app's current one. The switching order lists the app's current account
/// first, and it keeps the lead over the others of its kind while it is not
/// at its limit, unless another account's weekly window resets more than an
/// hour sooner: that one leads, so its quota is used before it expires, and
/// an account that went to the back for its session window comes back to the
/// front once that window resets. An account passed over in the last hour
/// after a failure of its own does not take the lead that way; it follows the
/// other accounts of its kind. One at its limit for another model alone does
/// take it. Other accounts
/// not at their limit follow by weekly reset, those with no running weekly
/// window in queue order. Accounts at their limit go last, in queue order:
/// that is the switching order shown, and a request is sent to none of them
/// (`ProviderRouter::select_for_request`).
pub fn order_by_quota(
    providers: Vec<Provider>,
    model: Option<&str>,
    threshold_percent: u8,
) -> Vec<Provider> {
    let (fresh, spent) = split_by_quota(providers, model, threshold_percent);
    fresh.into_iter().chain(spent).collect()
}

/// `order_by_quota`'s two parts: the accounts below their limit for `model`,
/// in the order they serve, and those at it, in queue order.
pub fn split_by_quota(
    providers: Vec<Provider>,
    model: Option<&str>,
    threshold_percent: u8,
) -> (Vec<Provider>, Vec<Provider>) {
    let now = chrono::Utc::now().timestamp();
    let current = providers.first().map(|p| p.id.clone());
    let (mut fresh, spent): (Vec<_>, Vec<_>) = providers
        .into_iter()
        .partition(|p| !is_spent(&p.id, model, threshold_for(p, threshold_percent), now));
    let quotas = QUOTAS.read().unwrap_or_else(|e| e.into_inner());
    let reset = |p: &Provider| quotas.get(&p.id).and_then(|q| weekly_reset_of(q, now));
    // The hold keeps a passed-over account from taking the lead by recovery;
    // it never puts a paid relay ahead of a subscription account with room.
    fresh.sort_by_cached_key(|p| {
        let held = current.as_deref() != Some(p.id.as_str()) && passed_over_recently(&p.id, now);
        (
            !is_pooled_account(p),
            held,
            reset(p).map_or((1, 0), |r| (0, r)),
        )
    });
    if let Some(at) = fresh
        .iter()
        .position(|p| current.as_deref() == Some(p.id.as_str()))
    {
        if at > 0
            && is_pooled_account(&fresh[at]) == is_pooled_account(&fresh[0])
            && !takes_the_lead(reset(&fresh[0]), reset(&fresh[at]))
        {
            let kept = fresh.remove(at);
            fresh.insert(0, kept);
        }
    }
    drop(quotas);
    (fresh, spent)
}

/// Why rotation served another account ahead of `current`, for the switch
/// history: `current`'s balance is used up, it was at its own switch-away
/// limit or the pool's, it is a relay and a subscription account has room, or
/// another account's weekly window resets sooner.
pub fn rotation_reason(
    current: &Provider,
    model: Option<&str>,
    pool_threshold: u8,
) -> (SwitchReason, String) {
    if is_out_of_balance(&current.id) {
        return (SwitchReason::Limit, "Its balance is used up".to_string());
    }
    let now = chrono::Utc::now().timestamp();
    let threshold = threshold_for(current, pool_threshold);
    if is_spent(&current.id, model, threshold, now) {
        let reason = if threshold == pool_threshold {
            "Near its usage limit".to_string()
        } else {
            format!("Reached its own {threshold}% switch-away limit")
        };
        (SwitchReason::Rotation, reason)
    } else if !is_pooled_account(current) {
        (
            SwitchReason::Recovered,
            "A subscription account has room, and serves before a relay".to_string(),
        )
    } else {
        (
            SwitchReason::Recovered,
            "Another account's weekly limit resets sooner".to_string(),
        )
    }
}

/// Quota last seen for each account, for the UI.
pub fn quota_snapshot() -> HashMap<String, AccountQuota> {
    QUOTAS.read().unwrap_or_else(|e| e.into_inner()).clone()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_reading_is_kept_once_per_whole_point_and_per_new_window() {
        let db = std::sync::Arc::new(crate::database::Database::memory().unwrap());
        keep_quota_history(db.clone());
        let db = QUOTA_HISTORY.get().unwrap();
        let id = "quota-history-test";
        let week = |used: f64, reset: i64| {
            record_windows(
                id,
                None,
                vec![QuotaWindow {
                    limit_name: None,
                    window_minutes: 10080,
                    used_percent: used,
                    reset_at: Some(reset),
                }],
            )
        };
        week(10.2, 1_000_000);
        week(10.8, 1_000_010);
        week(11.0, 1_000_020);
        week(0.0, 1_600_000);
        let conn = db.conn.lock().unwrap();
        let used: Vec<f64> = conn
            .prepare("SELECT used_percent FROM quota_readings WHERE provider_id = ?1 ORDER BY id")
            .unwrap()
            .query_map([id], |r| r.get(0))
            .unwrap()
            .map(Result::unwrap)
            .collect();
        assert_eq!(used, vec![10.2, 11.0, 0.0]);
    }

    fn window(name: Option<&str>, minutes: i64, used: f64, reset_at: i64) -> QuotaWindow {
        QuotaWindow {
            limit_name: name.map(str::to_string),
            window_minutes: minutes,
            used_percent: used,
            reset_at: Some(reset_at),
        }
    }

    #[test]
    fn the_last_readings_kept_are_taken_back_at_launch() {
        let db = Database::memory().unwrap();
        let now = chrono::Utc::now().timestamp();
        let week = now + 86_400;
        let id = "restore-at-launch";
        let keep = |w: QuotaWindow, observed_at: i64| {
            db.record_quota_reading(
                id,
                w.limit_name.as_deref(),
                w.window_minutes,
                w.used_percent,
                w.reset_at,
                observed_at,
            )
            .unwrap()
        };
        keep(window(None, 10080, 97.0, week), now - 900);
        keep(window(None, 10080, 99.0, week), now - 600);
        // A five-hour window that has reset since its last reading.
        keep(window(None, 300, 100.0, now - 60), now - 3600);
        // A window of one model's, at its limit.
        keep(window(Some("7d_restore"), 10080, 100.0, week), now - 300);
        db.set_setting(
            MODEL_SCOPES_KEY,
            r#"{"restore-at-launch-model":["7d_restore"]}"#,
        )
        .unwrap();
        // An account that answered before the readings were taken back keeps
        // what it answered.
        let answered = "restore-at-launch-answered";
        record_windows(answered, None, vec![window(None, 10080, 20.0, week)]);
        db.record_quota_reading(answered, None, 10080, 99.0, Some(week), now - 600)
            .unwrap();

        restore_readings(&db, now);

        let quota = quota_snapshot().remove(id).unwrap();
        assert_eq!(
            quota.windows,
            vec![
                window(None, 10080, 99.0, week),
                window(Some("7d_restore"), 10080, 100.0, week),
            ]
        );
        assert_eq!(quota.observed_at, now - 300);
        assert!(is_spent(id, None, 98, now));
        assert!(!is_spent(id, None, 100, now));
        assert!(is_spent(id, Some("restore-at-launch-model"), 100, now));
        assert!(!is_spent(id, Some("restore-at-launch-other"), 100, now));
        assert!(!is_spent(answered, None, 98, now));
    }

    #[test]
    fn which_windows_a_model_carries_is_saved_for_the_next_run() {
        keep_quota_history(std::sync::Arc::new(Database::memory().unwrap()));
        let db = QUOTA_HISTORY.get().unwrap();
        let now = chrono::Utc::now().timestamp();
        record_windows(
            "scopes-saved",
            Some("scopes-saved-model"),
            vec![window(Some("7d_saved"), 10080, 10.0, now + 3600)],
        );
        let saved: HashMap<String, Vec<String>> =
            serde_json::from_str(&db.get_setting(MODEL_SCOPES_KEY).unwrap().unwrap()).unwrap();
        assert_eq!(
            saved.get("scopes-saved-model"),
            Some(&vec!["7d_saved".to_string()])
        );
    }

    #[test]
    fn unsupported_country_is_advisory() {
        let status = observe(Ok("ip=1.2.3.4\nloc=CN\n".into()), None);
        assert_eq!(status.country.as_deref(), Some("CN"));
        assert!(status.warning.unwrap().contains("do not stop requests"));
    }

    #[test]
    fn a_country_change_is_reported() {
        let old = observe(Ok("ip=1.2.3.4\nloc=GB\n".into()), None);
        let status = observe(Ok("ip=2.3.4.5\nloc=US\n".into()), Some(&old));
        assert_eq!(status.country.as_deref(), Some("US"));
        assert!(status.warning.unwrap().contains("changed from GB to US"));
    }

    #[test]
    fn failed_lookup_keeps_last_country_and_reports_a_warning() {
        let old = observe(Ok("ip=203.0.113.10\nloc=GB\n".into()), None);
        for trace in [
            Err("connection reset".into()),
            Ok("ip=1.2.3.4\n".into()),
            Ok(String::new()),
        ] {
            let status = observe(trace, Some(&old));
            assert_eq!(status.country.as_deref(), Some("GB"));
            assert!(status.warning.unwrap().contains("do not stop requests"));
        }
    }

    fn observe(
        trace: Result<String, String>,
        previous: Option<&ProxyRouteStatus>,
    ) -> ProxyRouteStatus {
        exit_status(
            "test proxy".into(),
            "api.anthropic.com".into(),
            trace,
            &["CN".into()],
            previous,
        )
    }

    #[tokio::test]
    async fn region_observation_returns_before_a_dead_proxy_can_answer() {
        use crate::provider::{ProviderMeta, ProviderProxyConfig};
        let db = Database::memory().unwrap();
        let mut provider = Provider::with_id(
            "advisory-test".into(),
            "test".into(),
            serde_json::json!({}),
            None,
        );
        provider.meta = Some(ProviderMeta {
            proxy_config: Some(ProviderProxyConfig {
                enabled: true,
                proxy_type: Some("socks5".into()),
                proxy_host: Some("127.0.0.1".into()),
                proxy_port: Some(1),
                proxy_username: None,
                proxy_password: None,
            }),
            ..Default::default()
        });
        tokio::time::timeout(
            std::time::Duration::from_millis(100),
            ensure_exit_allowed(&db, &provider, "https://api.anthropic.com/cdn-cgi/trace"),
        )
        .await
        .expect("model request waited for region probe")
        .unwrap();
    }

    #[test]
    fn pool_config_defaults_warn_about_china_and_tolerate_old_saved_values() {
        let saved: AccountPoolConfig =
            serde_json::from_str(r#"{"enabled":true,"thresholdPercent":95}"#).unwrap();
        assert_eq!(saved.blocked_exit_countries, vec!["CN".to_string()]);
        assert!(!saved.require_proxy);
        assert_eq!(
            AccountPoolConfig::default().blocked_exit_countries,
            vec!["CN".to_string()]
        );
    }

    #[test]
    fn keep_warm_is_off_in_defaults_and_in_settings_saved_before_it_existed() {
        let saved: AccountPoolConfig =
            serde_json::from_str(r#"{"enabled":true,"thresholdPercent":95}"#).unwrap();
        assert!(!saved.keep_warm_enabled);
        assert_eq!(saved.keep_warm_interval_minutes, 60);
        assert!(!AccountPoolConfig::default().keep_warm_enabled);
    }

    fn quota(used: f64, reset_at: Option<i64>, name: Option<&str>) -> AccountQuota {
        AccountQuota {
            windows: vec![QuotaWindow {
                limit_name: name.map(str::to_string),
                window_minutes: 10080,
                used_percent: used,
                reset_at,
            }],
            observed_at: 1000,
            limited_until: None,
            scoped_limited_until: HashMap::new(),
            ..Default::default()
        }
    }

    fn fable() -> Vec<String> {
        vec!["7d_oi".to_string(), "claude-fable-5-1".to_string()]
    }

    #[test]
    fn account_window_past_threshold_is_spent_until_reset() {
        assert!(quota_is_spent(
            &quota(99.0, Some(2000), None),
            &[],
            98,
            1500
        ));
        assert!(!quota_is_spent(
            &quota(99.0, Some(2000), None),
            &[],
            98,
            2500
        ));
        assert!(!quota_is_spent(
            &quota(50.0, Some(2000), None),
            &[],
            98,
            1500
        ));
    }

    #[test]
    fn model_scoped_window_spends_the_account_only_for_its_model() {
        let q = quota(99.0, Some(2000), Some("7d_oi"));
        assert!(quota_is_spent(&q, &fable(), 98, 1500));
        assert!(!quota_is_spent(
            &q,
            &["claude-opus-5-5".to_string()],
            98,
            1500
        ));
        assert!(!quota_is_spent(&q, &[], 98, 1500));
    }

    #[test]
    fn a_codex_window_named_for_the_model_applies_to_it() {
        let q = quota(99.0, Some(2000), Some("GPT-5.3-Codex-Spark"));
        let spark = applicable_scopes(&HashMap::new(), Some("gpt-5.3-codex-spark"));
        let other = applicable_scopes(&HashMap::new(), Some("gpt-5.5"));
        assert!(quota_is_spent(&q, &spark, 98, 1500));
        assert!(!quota_is_spent(&q, &other, 98, 1500));
    }

    #[test]
    fn a_scoped_refusal_passes_the_account_over_only_for_its_model() {
        let mut q = quota(10.0, None, None);
        q.scoped_limited_until.insert("7d_oi".to_string(), 2000);
        assert!(quota_is_spent(&q, &fable(), 98, 1500));
        assert!(!quota_is_spent(&q, &fable(), 98, 2500));
        assert!(!quota_is_spent(&q, &[], 98, 1500));
    }

    #[test]
    fn a_response_for_another_model_keeps_the_scoped_reading() {
        let mut q = quota(90.0, Some(2000), Some("7d_oi"));
        merge_windows(
            &mut q,
            vec![QuotaWindow {
                limit_name: None,
                window_minutes: 10080,
                used_percent: 50.0,
                reset_at: Some(2000),
            }],
        );
        assert_eq!(q.windows.len(), 2);
        assert_eq!(q.windows[0].used_percent, 50.0);
        assert_eq!(q.windows[1].limit_name.as_deref(), Some("7d_oi"));
        assert_eq!(q.windows[1].used_percent, 90.0);
    }

    #[test]
    fn the_session_window_is_the_shortest_account_wide_one() {
        let mut q = quota(10.0, Some(2000), None);
        q.windows.push(QuotaWindow {
            limit_name: None,
            window_minutes: 300,
            used_percent: 5.0,
            reset_at: Some(1200),
        });
        q.windows.push(QuotaWindow {
            limit_name: Some("7d_oi".to_string()),
            window_minutes: 60,
            used_percent: 5.0,
            reset_at: Some(1100),
        });
        assert_eq!(session_reset_of(&q), Some(1200));
    }

    #[test]
    fn an_account_no_response_has_reported_on_has_no_session_window() {
        assert_eq!(session_reset_of(&AccountQuota::default()), None);
        let model_only = quota(10.0, Some(2000), Some("Spark"));
        assert_eq!(session_reset_of(&model_only), None);
    }

    #[test]
    fn an_account_comes_back_below_its_limit_when_all_that_holds_it_there_ends() {
        let mut q = quota(99.0, Some(2000), None);
        assert_eq!(back_below_limit_at(&q, &[], 98, 1500), Some(2000));
        q.limited_until = Some(2500);
        assert_eq!(back_below_limit_at(&q, &[], 98, 1500), Some(2500));
        q.scoped_limited_until.insert("7d_oi".to_string(), 3000);
        assert_eq!(back_below_limit_at(&q, &fable(), 98, 1500), Some(3000));
        assert_eq!(back_below_limit_at(&q, &[], 98, 1500), Some(2500));
        // Below the limit, or past every end, it is not at its limit.
        assert_eq!(
            back_below_limit_at(&quota(50.0, Some(2000), None), &[], 98, 1500),
            None
        );
        assert_eq!(back_below_limit_at(&q, &fable(), 98, 3500), None);
        // A reading that names no reset gives no time.
        let unknown = quota(99.0, None, None);
        assert!(quota_is_spent(&unknown, &[], 98, 1500));
        assert_eq!(back_below_limit_at(&unknown, &[], 98, 1500), None);
    }

    #[test]
    fn refusal_spends_the_account_until_its_reset() {
        let mut q = quota(10.0, None, None);
        q.limited_until = Some(2000);
        assert!(quota_is_spent(&q, &[], 98, 1500));
        assert!(!quota_is_spent(&q, &[], 98, 2500));
    }

    // A relay answering 403 "insufficient balance" stayed Claude's account.
    // A balance used up holds the card at its limit,
    // for every model and limit, until it is topped up.
    #[test]
    fn a_card_out_of_balance_is_at_its_limit_until_it_is_cleared() {
        let id = "out-of-balance-card";
        let card = Provider::with_id(id.into(), id.into(), serde_json::json!({}), None);
        let now = chrono::Utc::now().timestamp();
        assert!(!is_spent(id, None, 98, now));
        assert!(record_out_of_balance(id, now));
        assert!(!record_out_of_balance(id, now + 60), "held once");
        for threshold in [50, 98, 100] {
            assert!(is_spent(id, None, threshold, now));
            assert!(is_spent(id, Some("claude-fable-5-2"), threshold, now));
        }
        assert!(
            is_spent(id, None, 98, now + 30 * 86_400),
            "no end of its own"
        );
        assert_eq!(
            held_for_balance().iter().find(|h| h.0 == id),
            Some(&(id.to_string(), now, None))
        );
        note_balance_at_refusal(id, -0.05);
        assert_eq!(
            held_for_balance().iter().find(|h| h.0 == id).map(|h| h.2),
            Some(Some(-0.05))
        );
        assert_eq!(
            rotation_reason(&card, None, 98),
            (SwitchReason::Limit, "Its balance is used up".to_string())
        );
        // It names no time it comes back; another card at its limit does.
        let other = "out-of-balance-neighbour";
        record_windows(
            other,
            None,
            vec![QuotaWindow {
                limit_name: None,
                window_minutes: 10080,
                used_percent: 99.0,
                reset_at: Some(now + 3600),
            }],
        );
        let neighbour = Provider::with_id(other.into(), other.into(), serde_json::json!({}), None);
        assert_eq!(first_back_below_limit(&[card.clone()], None, 98, now), None);
        assert_eq!(
            first_back_below_limit(&[card.clone(), neighbour], None, 98, now),
            Some(now + 3600)
        );

        assert!(clear_out_of_balance(id, "test"));
        assert!(!clear_out_of_balance(id, "test"));
        assert!(!is_spent(id, None, 98, now));
        assert!(held_for_balance().iter().all(|h| h.0 != id));
        // A balance read after the hold ended is not kept, and a new hold
        // starts with none.
        note_balance_at_refusal(id, 5.0);
        assert!(record_out_of_balance(id, now));
        assert_eq!(
            held_for_balance().iter().find(|h| h.0 == id).map(|h| h.2),
            Some(None)
        );
        clear_out_of_balance(id, "test");
    }

    fn session_and_week(id: &str, session_used: f64, session_reset: i64, week_reset: i64) {
        record_windows(
            id,
            None,
            vec![
                QuotaWindow {
                    limit_name: None,
                    window_minutes: 300,
                    used_percent: session_used,
                    reset_at: Some(session_reset),
                },
                QuotaWindow {
                    limit_name: None,
                    window_minutes: 10080,
                    used_percent: 40.0,
                    reset_at: Some(week_reset),
                },
            ],
        );
    }

    fn ids(providers: Vec<Provider>) -> Vec<String> {
        providers.into_iter().map(|p| p.id).collect()
    }

    #[test]
    fn the_account_whose_week_ends_first_leads_and_comes_back_after_its_session_resets() {
        let now = chrono::Utc::now().timestamp();
        let day = 86_400;
        let queue = || {
            ["ord-current", "ord-unread", "ord-week-ends"]
                .map(|id| Provider::with_id(id.into(), id.into(), serde_json::json!({}), None))
                .to_vec()
        };
        session_and_week("ord-current", 10.0, now + 3_600, now + 5 * day);
        session_and_week("ord-week-ends", 100.0, now + 3_600, now + day);
        assert_eq!(
            ids(order_by_quota(queue(), None, 98)),
            ["ord-current", "ord-unread", "ord-week-ends"],
            "its session window is spent, so it waits at the back"
        );
        assert_eq!(
            rotation_reason(&queue()[2], None, 98).1,
            "Near its usage limit"
        );

        session_and_week("ord-week-ends", 2.0, now + 5 * 3_600, now + day);
        assert_eq!(
            ids(order_by_quota(queue(), None, 98)),
            ["ord-week-ends", "ord-current", "ord-unread"],
            "its session window reset, and its week ends first"
        );
        assert_eq!(
            rotation_reason(&queue()[0], None, 98).0,
            SwitchReason::Recovered
        );
    }

    fn with_limit(id: &str, limit: Option<u8>) -> Provider {
        let mut provider = Provider::with_id(id.into(), id.into(), serde_json::json!({}), None);
        provider.meta = Some(crate::provider::ProviderMeta {
            rotation_threshold_percent: limit,
            ..Default::default()
        });
        provider
    }

    fn session_at(id: &str, used: f64, week_reset: i64) {
        record_windows(
            id,
            None,
            vec![QuotaWindow {
                limit_name: None,
                window_minutes: 10080,
                used_percent: used,
                reset_at: Some(week_reset),
            }],
        );
    }

    #[test]
    fn an_account_limit_below_the_pool_limit_moves_it_away_sooner() {
        let now = chrono::Utc::now().timestamp();
        let day = 86_400;
        // At 96% with its week ending first: the pool's 99% keeps it in front,
        // its own 90% sends it to the back.
        session_at("own-low-busy", 96.0, now + day);
        session_at("own-low-other", 0.0, now + 5 * day);
        let queue = |limit| {
            vec![
                with_limit("own-low-busy", limit),
                with_limit("own-low-other", None),
            ]
        };
        assert_eq!(
            ids(order_by_quota(queue(None), None, 99)),
            ["own-low-busy", "own-low-other"]
        );
        assert_eq!(
            ids(order_by_quota(queue(Some(90)), None, 99)),
            ["own-low-other", "own-low-busy"]
        );
        assert_eq!(
            rotation_reason(&with_limit("own-low-busy", Some(90)), None, 99),
            (
                SwitchReason::Rotation,
                "Reached its own 90% switch-away limit".to_string()
            )
        );
    }

    #[test]
    fn an_account_limit_above_the_pool_limit_keeps_it_in_use_longer() {
        let now = chrono::Utc::now().timestamp();
        let day = 86_400;
        session_at("own-high-busy", 96.0, now + day);
        session_at("own-high-other", 0.0, now + 5 * day);
        let queue = |limit| {
            vec![
                with_limit("own-high-busy", limit),
                with_limit("own-high-other", None),
            ]
        };
        assert_eq!(
            ids(order_by_quota(queue(None), None, 90)),
            ["own-high-other", "own-high-busy"]
        );
        assert_eq!(
            ids(order_by_quota(queue(Some(99)), None, 90)),
            ["own-high-busy", "own-high-other"]
        );
    }

    fn account(id: &str) -> Provider {
        Provider::with_id(id.into(), id.into(), serde_json::json!({}), None)
    }

    fn queue(ids: &[&str]) -> Vec<Provider> {
        ids.iter().map(|id| account(id)).collect()
    }

    #[test]
    fn a_lower_reading_of_the_same_window_is_an_older_one() {
        // Claude answers can read 99, 98, 99 within seconds at a 99% limit;
        // the account must not be passed over and taken back in turn.
        let now = chrono::Utc::now().timestamp();
        let reset = now + 4 * 86_400;
        session_at("flicker", 99.0, reset);
        session_at("flicker", 98.0, reset + 7);
        assert!(is_spent("flicker", None, 99, now));
        assert_eq!(quota_snapshot()["flicker"].windows[0].used_percent, 99.0);
        // A new window starts low.
        session_at("flicker", 1.0, reset + 7 * 86_400);
        assert!(!is_spent("flicker", None, 99, now));
    }

    #[test]
    fn a_reset_that_lowers_usage_in_the_same_window_is_taken() {
        // After a Fable reset, a card reads lower account-wide and 0% for
        // Fable, its week ending at the same second; the pool must not keep
        // 99% and pass it over.
        let now = chrono::Utc::now().timestamp();
        let reset = now + 4 * 86_400;
        let read = |week: f64, fable: f64| {
            record_windows(
                "fable-reset",
                Some("reset-test-fable"),
                vec![
                    QuotaWindow {
                        limit_name: None,
                        window_minutes: 10080,
                        used_percent: week,
                        reset_at: Some(reset),
                    },
                    QuotaWindow {
                        limit_name: Some("7d_oi".into()),
                        window_minutes: 10080,
                        used_percent: fable,
                        reset_at: Some(reset),
                    },
                ],
            )
        };
        let used = || {
            quota_snapshot()["fable-reset"]
                .windows
                .iter()
                .map(|w| w.used_percent)
                .collect::<Vec<_>>()
        };
        read(99.0, 49.0);
        assert!(is_spent("fable-reset", Some("reset-test-fable"), 99, now));
        read(76.0, 0.0);
        assert_eq!(used(), [76.0, 0.0]);
        assert!(!is_spent("fable-reset", Some("reset-test-fable"), 99, now));
        // An answer from before the reset, arriving after it, does not undo it.
        read(99.0, 49.0);
        assert_eq!(used(), [76.0, 0.0]);
        // Usage then climbs as before, and late answers stay ignored.
        read(77.0, 1.0);
        read(76.0, 0.0);
        assert_eq!(used(), [77.0, 1.0]);
    }

    #[test]
    fn only_a_drop_of_more_than_a_few_points_is_a_reset() {
        let reset = 1_000_000;
        let reading = |used: f64| QuotaWindow {
            limit_name: None,
            window_minutes: 10080,
            used_percent: used,
            reset_at: Some(reset + 30),
        };
        let take = |q: &mut AccountQuota, used: f64, now: i64| {
            let mut windows = vec![reading(used)];
            ignore_late_answers("drop-size", q, &mut windows, now);
            merge_windows(q, windows);
            q.windows[0].used_percent
        };
        let mut q = quota(99.0, Some(reset), None);
        assert_eq!(
            take(&mut q, 94.0, 1000),
            99.0,
            "five points is a late answer"
        );
        assert_eq!(take(&mut q, 93.0, 1000), 93.0, "six points is a reset");
        assert_eq!(take(&mut q, 99.0, 1000 + LATE_ANSWER_SECS - 1), 93.0);
        assert_eq!(take(&mut q, 99.0, 1000 + LATE_ANSWER_SECS), 99.0);
        // A reading of the window after one that has ended is not compared.
        let mut q = quota(99.0, Some(reset - 2 * 3_600), None);
        assert_eq!(take(&mut q, 10.0, reset), 10.0);
        assert!(q.usage_reset_at.is_empty());
    }

    #[test]
    fn a_reset_that_starts_a_new_window_is_taken_and_not_undone_by_a_late_answer() {
        // After a banked Codex reset an account reads 0 % of a fresh week
        // ending later; the pool must not keep it at 99 % or 100 % of the
        // old week, refused until that ends.
        let now = chrono::Utc::now().timestamp();
        let (old_week, new_week) = (now + 2 * 86_400, now + 7 * 86_400);
        let id = "moved-reset";
        let week = |used: f64, reset: i64| {
            record_windows(id, None, vec![window(None, 10080, used, reset)])
        };
        let stored = || {
            let w = quota_snapshot()[id].windows[0].clone();
            (w.used_percent, w.reset_at)
        };
        week(100.0, old_week);
        record_limited_until(id, old_week);
        assert!(is_spent(id, None, 99, now));
        week(0.0, new_week);
        assert_eq!(stored(), (0.0, Some(new_week)));
        assert!(!is_spent(id, None, 99, now));
        // An answer from the week that ended, arriving after, does not undo it.
        week(100.0, old_week + 1);
        assert_eq!(stored(), (0.0, Some(new_week)));
        assert!(!is_spent(id, None, 99, now));
        // The new week climbs as usual.
        week(2.0, new_week + 1);
        assert_eq!(stored(), (2.0, Some(new_week + 1)));
    }

    #[test]
    fn an_answer_from_the_window_a_reset_ended_is_ignored_for_ten_minutes() {
        let (old_week, new_week) = (100_000, 700_000);
        let take = |q: &mut AccountQuota, used: f64, reset: i64, now: i64| {
            let mut windows = vec![window(None, 10080, used, reset)];
            ignore_late_answers("moved-late", q, &mut windows, now);
            merge_windows(q, windows);
            (q.windows[0].used_percent, q.windows[0].reset_at)
        };
        let mut q = quota(99.0, Some(old_week), None);
        assert_eq!(take(&mut q, 0.0, new_week, 1000), (0.0, Some(new_week)));
        assert_eq!(
            take(&mut q, 99.0, old_week, 1000 + LATE_ANSWER_SECS - 1),
            (0.0, Some(new_week))
        );
        assert_eq!(
            take(&mut q, 99.0, old_week, 1000 + LATE_ANSWER_SECS),
            (99.0, Some(old_week))
        );
        // A window that ends later reading no lower is taken, and is no reset.
        let mut q = quota(10.0, Some(old_week), None);
        assert_eq!(take(&mut q, 12.0, new_week, 1000), (12.0, Some(new_week)));
        assert!(q.usage_reset_at.is_empty());
    }

    #[test]
    fn a_reset_of_the_week_resets_the_model_windows_that_end_with_it() {
        // An account at 77 % of its week and 99 % of Fable's, both ending
        // together; after a Fable reset on claude.ai a usage read gives 28 %
        // of the week, and a Fable request must be able to go to it again.
        let now = chrono::Utc::now().timestamp();
        let week = now + 5 * 86_400;
        let id = "model-windows-reset";
        let model = Some("model-windows-reset-fable");
        let names = || {
            quota_snapshot()[id]
                .windows
                .iter()
                .map(|w| (w.limit_name.clone(), w.used_percent))
                .collect::<Vec<_>>()
        };
        record_windows(
            id,
            model,
            vec![
                window(None, 10080, 77.0, week),
                window(Some("7d_oi"), 10080, 99.0, week),
            ],
        );
        // Windows of other models: one of another length, one of a week ending
        // two days later.
        record_windows(
            id,
            None,
            vec![
                window(None, 10080, 77.0, week),
                window(Some("5h_other"), 300, 99.0, now + 3600),
                window(Some("7d_later"), 10080, 99.0, week + 2 * 86_400),
            ],
        );
        record_scoped_limited_until(id, "7d_oi", week);
        assert!(is_spent(id, model, 99, now));
        assert!(!is_spent(id, None, 99, now));
        assert!(is_spent_for_any_model(id, 99, now));

        // A late answer is no reset: Fable's reading stands.
        record_windows(id, None, vec![window(None, 10080, 75.0, week)]);
        assert!(is_spent(id, model, 99, now));

        record_windows(id, None, vec![window(None, 10080, 28.0, week - 1)]);
        assert!(!is_spent(id, model, 99, now));
        assert_eq!(
            names(),
            [
                (None, 28.0),
                (Some("5h_other".to_string()), 99.0),
                (Some("7d_later".to_string()), 99.0),
            ]
        );
        assert!(quota_snapshot()[id].scoped_limited_until.is_empty());
        // Fable's next answer reads its window again.
        record_windows(
            id,
            model,
            vec![
                window(None, 10080, 28.0, week),
                window(Some("7d_oi"), 10080, 0.0, week),
            ],
        );
        assert!(!is_spent(id, model, 99, now));
        assert_eq!(names()[3], (Some("7d_oi".to_string()), 0.0));
    }

    #[test]
    fn a_model_window_read_with_the_reset_keeps_that_reading() {
        keep_quota_history(std::sync::Arc::new(Database::memory().unwrap()));
        let db = QUOTA_HISTORY.get().unwrap();
        let now = chrono::Utc::now().timestamp();
        let week = now + 5 * 86_400;
        let id = "model-window-read-with-reset";
        let model = Some("model-window-read-with-reset-fable");
        let read = |used: f64, fable: f64| {
            record_windows(
                id,
                model,
                vec![
                    window(None, 10080, used, week),
                    window(Some("7d_oi"), 10080, fable, week),
                ],
            )
        };
        read(77.0, 99.0);
        read(28.0, 99.0);
        assert!(is_spent(id, model, 99, now));
        // Kept with the reset though it did not change, so a restart takes it
        // back.
        let kept: Vec<(Option<String>, f64)> = {
            let conn = db.conn.lock().unwrap();
            let mut stmt = conn
                .prepare(
                    "SELECT limit_name, used_percent FROM quota_readings
                     WHERE provider_id = ?1 ORDER BY id",
                )
                .unwrap();
            let rows = stmt
                .query_map([id], |r| Ok((r.get(0)?, r.get(1)?)))
                .unwrap()
                .map(Result::unwrap)
                .collect();
            rows
        };
        let fable = Some("7d_oi".to_string());
        assert_eq!(
            kept,
            [
                (None, 77.0),
                (fable.clone(), 99.0),
                (None, 28.0),
                (fable, 99.0)
            ]
        );
        let readings = db.last_quota_readings(now).unwrap();
        let drops = db.account_wide_drops(now).unwrap();
        let (_, last_fable, read_at) = readings
            .iter()
            .find(|(p, w, _)| p == id && w.limit_name.is_some())
            .unwrap();
        assert!(!reset_after(id, last_fable, *read_at, &drops));

        read(10.0, 0.0);
        assert!(!is_spent(id, model, 99, now));
    }

    #[test]
    fn a_reset_that_starts_a_new_week_resets_the_model_windows_of_the_old_one() {
        let now = chrono::Utc::now().timestamp();
        let (old_week, new_week) = (now + 2 * 86_400, now + 7 * 86_400);
        let id = "model-windows-moved";
        let model = Some("model-windows-moved-fable");
        record_windows(
            id,
            model,
            vec![
                window(None, 10080, 100.0, old_week),
                window(Some("7d_oi"), 10080, 99.0, old_week),
            ],
        );
        record_windows(id, None, vec![window(None, 10080, 0.0, new_week)]);
        assert!(!is_spent(id, model, 99, now));
        assert_eq!(quota_snapshot()[id].windows.len(), 1);
    }

    #[test]
    fn a_model_window_a_later_reset_ended_is_not_taken_back_at_launch() {
        let db = Database::memory().unwrap();
        let now = chrono::Utc::now().timestamp();
        let week = now + 5 * 86_400;
        // Each account's readings, oldest first: Fable's or the week's, the
        // share used, when the window ends, and how long ago it was read.
        let keep = |id: &str, readings: &[(Option<&str>, f64, i64, i64)]| {
            for &(name, used, reset, ago) in readings {
                db.record_quota_reading(id, name, 10080, used, Some(reset), now - ago)
                    .unwrap();
            }
        };
        let fable = |id: &str| {
            quota_snapshot()[id]
                .windows
                .iter()
                .find(|w| w.limit_name.as_deref() == Some("7d_oi"))
                .map(|w| w.used_percent)
        };
        let oi = Some("7d_oi");
        // Reset after Fable's last reading.
        keep(
            "launch-reset",
            &[
                (None, 77.0, week, 300),
                (oi, 99.0, week, 290),
                (None, 28.0, week - 1, 100),
            ],
        );
        // A drop of two points, kept before late answers were ignored, is none.
        keep(
            "launch-late",
            &[
                (None, 77.0, week, 300),
                (oi, 99.0, week, 290),
                (None, 75.0, week, 100),
            ],
        );
        // Fable read again after the reset, and read with it.
        keep(
            "launch-reread",
            &[
                (None, 77.0, week, 300),
                (oi, 99.0, week, 290),
                (None, 28.0, week, 200),
                (oi, 1.0, week, 100),
            ],
        );
        keep(
            "launch-with",
            &[
                (None, 77.0, week, 300),
                (oi, 99.0, week, 290),
                (None, 28.0, week, 100),
                (oi, 99.0, week, 100),
            ],
        );
        // A reset that started a new week.
        let old_week = now + 86_400;
        keep(
            "launch-moved",
            &[
                (None, 99.0, old_week, 300),
                (oi, 99.0, old_week, 290),
                (None, 0.0, week, 100),
            ],
        );

        restore_readings(&db, now);

        assert_eq!(fable("launch-reset"), None);
        assert_eq!(quota_snapshot()["launch-reset"].windows.len(), 1);
        assert_eq!(fable("launch-late"), Some(99.0));
        assert_eq!(fable("launch-reread"), Some(1.0));
        assert_eq!(fable("launch-with"), Some(99.0));
        assert_eq!(fable("launch-moved"), None);
    }

    #[test]
    fn weeks_ending_within_an_hour_keep_the_current_account_in_front() {
        // Two Codex weeks ending at the same minute, each reading's reset
        // seconds off the last: the pool must not move between them on each.
        let now = chrono::Utc::now().timestamp();
        let reset = now + 5 * 86_400;
        for (a, b) in [(reset + 20, reset), (reset, reset + 20)] {
            session_at("same-week-a", 40.0, a);
            session_at("same-week-b", 60.0, b);
            assert_eq!(
                ids(order_by_quota(
                    queue(&["same-week-a", "same-week-b"]),
                    None,
                    98
                )),
                ["same-week-a", "same-week-b"]
            );
            assert_eq!(
                ids(order_by_quota(
                    queue(&["same-week-b", "same-week-a"]),
                    None,
                    98
                )),
                ["same-week-b", "same-week-a"]
            );
        }
        // A week ending more than an hour sooner takes the lead.
        session_at("same-week-b", 60.0, reset - 2 * 3_600);
        assert_eq!(
            ids(order_by_quota(
                queue(&["same-week-a", "same-week-b"]),
                None,
                98
            )),
            ["same-week-b", "same-week-a"]
        );
    }

    // An account whose week ends first is at its limit for Fable alone. One
    // Fable request used to move Claude off it, and the hour's hold that
    // followed kept Opus, Sonnet and Haiku on the only account with Fable
    // left. The Fable request moves; the account keeps its place for every
    // other model.
    #[test]
    fn an_account_at_its_limit_for_one_model_keeps_its_place_for_the_others() {
        let now = chrono::Utc::now().timestamp();
        let day = 86_400;
        let (fable, opus) = (Some("scoped-test-fable"), Some("scoped-test-opus"));
        record_windows(
            "scoped-spent",
            fable,
            vec![
                window(None, 10080, 50.0, now + day),
                window(Some("7d_oi"), 10080, 99.0, now + day),
            ],
        );
        session_at("scoped-other", 10.0, now + 5 * day);
        let spent = account("scoped-spent");
        assert!(at_limit_for_the_model_alone(&spent, fable, 98, now));
        assert!(!at_limit_for_the_model_alone(&spent, opus, 98, now));
        assert!(!at_limit_for_the_model_alone(&spent, None, 98, now));
        assert!(!at_limit_for_the_model_alone(
            &account("scoped-other"),
            fable,
            98,
            now
        ));
        // Its week ends first, so it leads for Opus.
        assert_eq!(
            ids(order_by_quota(
                queue(&["scoped-other", "scoped-spent"]),
                opus,
                98
            )),
            ["scoped-spent", "scoped-other"]
        );
        // A Fable request goes to the other account.
        assert_eq!(
            ids(order_by_quota(
                queue(&["scoped-spent", "scoped-other"]),
                fable,
                98
            )),
            ["scoped-other", "scoped-spent"]
        );
        // The next Opus request still goes to it, whichever account the app
        // is on: nothing holds it.
        for current in ["scoped-spent", "scoped-other"] {
            let other = if current == "scoped-spent" {
                "scoped-other"
            } else {
                "scoped-spent"
            };
            assert_eq!(
                ids(order_by_quota(queue(&[current, other]), opus, 98)),
                ["scoped-spent", "scoped-other"]
            );
        }
        // At its limit account-wide, it is out of more than Fable.
        session_at("scoped-spent", 99.0, now + day);
        assert!(!at_limit_for_the_model_alone(&spent, fable, 98, now));
    }

    #[test]
    fn an_account_that_failed_follows_the_others_until_an_hour_has_passed() {
        let now = chrono::Utc::now().timestamp();
        let day = 86_400;
        session_at("failed-soonest", 10.0, now + day);
        session_at("failed-current", 10.0, now + 3 * day);
        session_at("failed-third", 10.0, now + 5 * day);
        note_passed_over("failed-soonest");
        assert_eq!(
            ids(order_by_quota(
                queue(&["failed-current", "failed-soonest", "failed-third"]),
                None,
                98
            )),
            ["failed-current", "failed-third", "failed-soonest"]
        );
        // When the current account is spent, the pool moves to one that has
        // not failed.
        session_at("failed-current", 99.0, now + 3 * day);
        assert_eq!(
            ids(order_by_quota(
                queue(&["failed-current", "failed-soonest", "failed-third"]),
                None,
                98
            )),
            ["failed-third", "failed-soonest", "failed-current"]
        );
        note_passed_over_at("failed-soonest", now - RECOVERY_HOLD_SECS);
        assert_eq!(
            ids(order_by_quota(
                queue(&["failed-current", "failed-soonest", "failed-third"]),
                None,
                98
            )),
            ["failed-soonest", "failed-third", "failed-current"]
        );
    }

    /// A captured Claude login: a subscription account of the pool.
    fn official(id: &str) -> Provider {
        let mut card = account(id);
        card.category = Some("official".into());
        card.meta = Some(crate::provider::ProviderMeta {
            captured_claude_account: Some(crate::provider::CapturedClaudeAccountMeta {
                account_uuid: format!("{id}-account"),
                email_address: format!("{id}@example.com"),
                captured_at: 1,
            }),
            ..Default::default()
        });
        card
    }

    // Official cards at 99 % of Fable's week were passed over on every Fable
    // request and held for it, and a relay, with no weekly window, used to
    // sort ahead of them for Opus, Sonnet and Haiku too while they had room
    // left in their week.
    #[test]
    fn a_relay_never_leads_a_subscription_account_with_room_held_or_not() {
        let now = chrono::Utc::now().timestamp();
        let day = 86_400;
        let (fable, opus) = (Some("held-relay-fable"), Some("held-relay-opus"));
        for (id, used, reset) in [
            ("held-relay-a", 84.0, now + day),
            ("held-relay-b", 71.0, now + 2 * day),
        ] {
            record_windows(
                id,
                fable,
                vec![
                    window(None, 10080, used, reset),
                    window(Some("7d_oi"), 10080, 99.0, reset),
                ],
            );
        }
        let relay = || account("held-relay-kuai");
        let queue = |current: &str| {
            let mut queue = vec![official("held-relay-a"), official("held-relay-b"), relay()];
            let at = queue.iter().position(|p| p.id == current).unwrap();
            let first = queue.remove(at);
            queue.insert(0, first);
            queue
        };

        // Fable: no subscription account has room, so the relay serves it.
        assert_eq!(
            ids(order_by_quota(queue("held-relay-a"), fable, 98)),
            ["held-relay-kuai", "held-relay-a", "held-relay-b"]
        );
        // Each card then fails a request of its own, and is held for it.
        note_passed_over("held-relay-a");
        note_passed_over("held-relay-b");
        // Opus with the relay current: both accounts are held, and both come
        // first, by weekly reset.
        assert_eq!(
            ids(order_by_quota(queue("held-relay-kuai"), opus, 98)),
            ["held-relay-a", "held-relay-b", "held-relay-kuai"]
        );
        assert_eq!(
            rotation_reason(&relay(), opus, 98),
            (
                SwitchReason::Recovered,
                "A subscription account has room, and serves before a relay".to_string()
            )
        );
        // Opus on an account: it keeps the lead; the held one does not take
        // it by recovery, and still comes before the relay.
        assert_eq!(
            ids(order_by_quota(queue("held-relay-b"), opus, 98)),
            ["held-relay-b", "held-relay-a", "held-relay-kuai"]
        );
        // An account never read comes before the relay too.
        assert_eq!(
            ids(order_by_quota(
                vec![relay(), official("held-relay-unread")],
                opus,
                98
            )),
            ["held-relay-unread", "held-relay-kuai"]
        );
        // With no subscription account below its limit, the relay serves.
        for (id, reset) in [("held-relay-a", now + day), ("held-relay-b", now + 2 * day)] {
            session_at(id, 99.0, reset);
        }
        assert_eq!(
            ids(order_by_quota(queue("held-relay-b"), opus, 98)),
            ["held-relay-kuai", "held-relay-b", "held-relay-a"]
        );
    }

    #[test]
    fn a_request_is_spent_for_its_model_alone_while_an_account_has_room_for_others() {
        let now = chrono::Utc::now().timestamp();
        let day = 86_400;
        let fable = Some("model-alone-fable");
        for id in ["model-alone-a", "model-alone-b"] {
            record_windows(
                id,
                fable,
                vec![
                    window(None, 10080, 70.0, now + day),
                    window(Some("7d_oi"), 10080, 99.0, now + day),
                ],
            );
        }
        let pool = |extra: &[Provider]| {
            let mut pool = vec![official("model-alone-a"), official("model-alone-b")];
            pool.extend_from_slice(extra);
            pool.push(account("model-alone-relay"));
            pool
        };
        assert!(spent_for_the_model_alone(&pool(&[]), fable, 98, now));
        assert!(!spent_for_the_model_alone(
            &pool(&[]),
            Some("model-alone-opus"),
            98,
            now
        ));
        assert!(!spent_for_the_model_alone(&pool(&[]), None, 98, now));
        // An account with room for the model itself.
        assert!(!spent_for_the_model_alone(
            &pool(&[official("model-alone-unread")]),
            fable,
            98,
            now
        ));
        // No account has room for anything: the relay serves for good.
        for id in ["model-alone-a", "model-alone-b"] {
            session_at(id, 99.0, now + day);
        }
        assert!(!spent_for_the_model_alone(&pool(&[]), fable, 98, now));
    }

    #[test]
    fn an_account_limit_outside_the_allowed_range_falls_back_to_the_pool() {
        assert_eq!(threshold_for(&with_limit("own-range", None), 98), 98);
        assert_eq!(threshold_for(&with_limit("own-range", Some(85)), 98), 85);
        assert_eq!(threshold_for(&with_limit("own-range", Some(10)), 98), 98);
        assert_eq!(threshold_for(&with_limit("own-range", Some(101)), 98), 98);
    }
}
