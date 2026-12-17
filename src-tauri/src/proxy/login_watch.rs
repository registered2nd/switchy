//! Pooled accounts whose login needs a new sign-in.
//!
//! When Anthropic or OpenAI refuses a card's login, or a Claude login passes
//! the deadline its sign-in gave it, someone has to sign the card in again
//! from its own browser profile. This module tells them: it runs the command
//! set in `login_alert_command` with one line naming the card, what happened
//! and the call that signs it in. A Claude login's deadline is known ahead
//! (`refreshTokenExpiresAt`), so the same line goes out a day before it, while
//! the card still serves.
//!
//! A Claude card whose login has lapsed is passed over the way one at its
//! usage limit is: `provider_router` orders it behind every other account, and
//! when it is the account Claude is on, this module moves Claude off it at
//! once, without waiting for a request, so Claude Code's saved login is a
//! working one before Claude Code tries to renew the dead one itself.
//!
//! The same command is told when a model request carrying a key that matches
//! no card is refused (`credential_route`).

use std::collections::HashSet;
use std::sync::{Arc, Mutex, OnceLock};

use once_cell::sync::Lazy;

use crate::app_config::AppType;
use crate::database::{Database, SwitchReason};
use crate::provider::Provider;
use crate::proxy::claude_pool;

/// How long before a Claude login's deadline the warning goes out.
const WARN_AHEAD_MS: i64 = 24 * 3600 * 1000;
/// How often deadlines, and the account Claude is on, are looked at.
const SWEEP_INTERVAL_SECS: u64 = 60;
/// The first look waits until the proxy state has been restored.
const STARTUP_DELAY_SECS: u64 = 60;

static DB: OnceLock<Arc<Database>> = OnceLock::new();
static APP: OnceLock<tauri::AppHandle> = OnceLock::new();

/// Alerts already sent in this run, so each event is told once.
static SENT: Lazy<Mutex<HashSet<String>>> = Lazy::new(|| Mutex::new(HashSet::new()));

/// Starts the sweep. Returns at once; the loop runs for the life of the app.
pub fn start(db: Arc<Database>, app: tauri::AppHandle) {
    let _ = DB.set(db.clone());
    let _ = APP.set(app);
    tauri::async_runtime::spawn(async move {
        tokio::time::sleep(std::time::Duration::from_secs(STARTUP_DELAY_SECS)).await;
        loop {
            sweep(&db).await;
            tokio::time::sleep(std::time::Duration::from_secs(SWEEP_INTERVAL_SECS)).await;
        }
    });
}

/// Anthropic refused a Claude card's login: tell whoever signs it in, and move
/// Claude off the card if it is the one Claude is on.
pub(crate) fn claude_login_refused(provider: &Provider, refresh_token: &str, why: &str) {
    login_refused("claude", provider, refresh_token, why);
    if let Some(db) = DB.get().cloned() {
        tauri::async_runtime::spawn(async move {
            pass_over_current(&db).await;
        });
    }
}

/// A card's login was refused: tell whoever signs it in. `app_type` is
/// `claude` or `codex`.
pub(crate) fn login_refused(app_type: &str, provider: &Provider, refresh_token: &str, why: &str) {
    let key = format!("lapsed:{}:{}", provider.id, token_key(refresh_token));
    if first_time(&key) {
        send(lapsed_line(app_type, provider, why, host().as_deref()));
    }
}

/// A model request carried a key that matches no card and was refused: tell
/// the login alert command, once per key in a run. `masked` shows the key's ends.
pub(crate) fn credential_refused(app_label: &str, path: &str, masked: &str, key: &str) {
    if first_time(&format!("refused:{}", token_key(key))) {
        send(refused_line(app_label, path, masked, host().as_deref()));
    }
}

fn refused_line(app_label: &str, path: &str, masked: &str, host: Option<&str>) -> String {
    one_line(format!(
        "{}: refused a {app_label} request to {path} carrying a key that matches no card ({masked}). Switchy sends a request only out of the exit of the card whose credential it carries: add the key as a card, or send the request to a card's own address, /card/<card id>, without a key.",
        source(host)
    ))
}

async fn sweep(db: &Arc<Database>) {
    let now_ms = chrono::Utc::now().timestamp_millis();
    let cards = db
        .get_all_providers("claude")
        .map(|all| {
            all.into_values()
                .filter(claude_pool::is_oauth_provider)
                .collect::<Vec<_>>()
        })
        .unwrap_or_default();
    for card in &cards {
        let Some((deadline, refresh_token)) = claude_pool::refresh_deadline(card) else {
            continue;
        };
        match due(deadline, now_ms) {
            Due::Nothing => {}
            Due::Warning => {
                if first_time(&format!("lapsing:{}:{deadline}", card.id)) {
                    send(lapsing_line(card, deadline, now_ms, host().as_deref()));
                }
            }
            // Read again through the check that takes a newer sign-in from
            // Windows or WSL: only a login still past its deadline is told.
            Due::Expired if claude_pool::login_lapsed(card) => {
                let why = format!("its login expired at {}", utc(deadline));
                login_refused("claude", card, &refresh_token, &why);
            }
            Due::Expired => {}
        }
    }
    pass_over_current(db).await;
}

#[derive(Debug, PartialEq, Eq)]
enum Due {
    Nothing,
    /// Less than a day left.
    Warning,
    Expired,
}

fn due(deadline_ms: i64, now_ms: i64) -> Due {
    if deadline_ms <= now_ms {
        Due::Expired
    } else if deadline_ms - now_ms <= WARN_AHEAD_MS {
        Due::Warning
    } else {
        Due::Nothing
    }
}

/// Moves Claude off the account it is on when that account's login has
/// lapsed, to the first account the pool would serve that can, as a request
/// would once the switching order puts the lapsed card last. Nothing moves
/// while Claude is not taken over, does not switch automatically, or is held
/// on an account picked by hand.
async fn pass_over_current(db: &Arc<Database>) {
    let Some(app) = APP.get() else {
        return;
    };
    let Ok(config) = db.get_proxy_config_for_app("claude").await else {
        return;
    };
    if !config.enabled || !config.auto_failover_enabled {
        return;
    }
    let Some(current) = crate::settings::get_effective_current_provider(db, &AppType::Claude)
        .ok()
        .flatten()
        .and_then(|id| db.get_provider_by_id(&id, "claude").ok().flatten())
    else {
        return;
    };
    if !claude_pool::login_lapsed(&current) {
        return;
    }
    let router = super::provider_router::ProviderRouter::new(db.clone());
    let Ok(order) = router.select_providers("claude", None).await else {
        return;
    };
    let Some(next) = order
        .into_iter()
        .find(|p| p.id != current.id && !claude_pool::login_lapsed(p))
    else {
        static NOTED: Mutex<Option<String>> = Mutex::new(None);
        let mut noted = NOTED.lock().unwrap_or_else(|e| e.into_inner());
        if noted.as_deref() != Some(current.id.as_str()) {
            *noted = Some(current.id.clone());
            log::warn!(
                "[login_watch] provider={}'s login has lapsed and no other account can take Claude",
                current.id
            );
        }
        return;
    };
    log::info!(
        "[login_watch] provider={}'s login has lapsed; moving Claude to provider={}",
        current.id,
        next.id
    );
    let reason = (SwitchReason::SignedOut, claude_pool::lapse_reason(&current));
    let switcher = super::failover_switch::FailoverSwitchManager::new(db.clone());
    if let Err(e) = switcher
        .try_switch(Some(app), "claude", &next.id, &next.name, Some(reason))
        .await
    {
        log::warn!(
            "[login_watch] could not move Claude off provider={}: {e}",
            current.id
        );
    }
}

fn first_time(key: &str) -> bool {
    SENT.lock()
        .unwrap_or_else(|e| e.into_inner())
        .insert(key.to_string())
}

/// Names a login without the token itself.
fn token_key(refresh_token: &str) -> String {
    use sha2::{Digest, Sha256};
    let hash = format!("{:x}", Sha256::digest(refresh_token.as_bytes()));
    hash[..16].to_string()
}

/// This machine's name, so a reader with several Switchys knows which one.
fn host() -> Option<String> {
    ["COMPUTERNAME", "HOSTNAME"]
        .into_iter()
        .find_map(|key| std::env::var(key).ok())
        .filter(|name| !name.trim().is_empty())
}

fn utc(ms: i64) -> String {
    chrono::DateTime::from_timestamp_millis(ms)
        .map(|at| at.format("%Y-%m-%d %H:%M UTC").to_string())
        .unwrap_or_else(|| ms.to_string())
}

fn app_label(app_type: &str) -> &'static str {
    if app_type == "codex" {
        "Codex"
    } else {
        "Claude"
    }
}

fn card(app_type: &str, provider: &Provider) -> String {
    let account = provider
        .account_email()
        .map(|email| format!(", {email}"))
        .unwrap_or_default();
    format!(
        "{} card \"{}\" ({}{account})",
        app_label(app_type),
        provider.name,
        provider.id
    )
}

fn sign_in_call(app_type: &str, provider: &Provider) -> String {
    format!(
        "sign_in_start {{\"app\":\"{app_type}\",\"providerId\":\"{}\"}}",
        provider.id
    )
}

fn source(host: Option<&str>) -> String {
    host.map_or_else(|| "Switchy".to_string(), |h| format!("Switchy on {h}"))
}

/// One line: the text of an answer may carry line breaks.
fn one_line(text: String) -> String {
    text.split_whitespace().collect::<Vec<_>>().join(" ")
}

fn lapsed_line(app_type: &str, provider: &Provider, why: &str, host: Option<&str>) -> String {
    one_line(format!(
        "{}: {} needs a new sign-in: {why}. The pool passes it over until then. Sign it in from its own profile: {}.",
        source(host),
        card(app_type, provider),
        sign_in_call(app_type, provider)
    ))
}

fn lapsing_line(provider: &Provider, deadline_ms: i64, now_ms: i64, host: Option<&str>) -> String {
    let hours = ((deadline_ms - now_ms) as f64 / 3_600_000.0).round() as i64;
    one_line(format!(
        "{}: {}'s login expires at {}, in {hours} h. Sign it in again from its own profile before then: {}.",
        source(host),
        card("claude", provider),
        utc(deadline_ms),
        sign_in_call("claude", provider)
    ))
}

/// Logs the line and runs the alert command with it, in the background; the
/// command's result is logged when it ends.
fn send(line: String) {
    log::warn!("[login_watch] {line}");
    // A test build can read the installed app's settings: it never runs the
    // alert command they name.
    if cfg!(test) {
        return;
    }
    let command = crate::settings::get_login_alert_command();
    let Some((program, args)) = command.split_first() else {
        return;
    };
    let (program, args) = (program.clone(), args.to_vec());
    let spawned = std::thread::Builder::new()
        .name("login-alert".to_string())
        .spawn(move || report(&program, run_alert(&program, &args, &line)));
    if let Err(e) = spawned {
        log::warn!("[login_watch] could not start the alert: {e}");
    }
}

/// Runs `program` with `args` and the line after them, with no window.
fn run_alert(program: &str, args: &[String], line: &str) -> std::io::Result<std::process::Output> {
    let mut command = std::process::Command::new(program);
    command
        .args(args)
        .arg(line)
        .stdin(std::process::Stdio::null());
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        command.creation_flags(CREATE_NO_WINDOW);
    }
    command.output()
}

fn report(program: &str, result: std::io::Result<std::process::Output>) {
    match result {
        Ok(output) => {
            let said = |bytes: &[u8]| {
                String::from_utf8_lossy(bytes)
                    .lines()
                    .rev()
                    .find(|l| !l.trim().is_empty())
                    .unwrap_or_default()
                    .trim()
                    .to_string()
            };
            if output.status.success() {
                log::info!("[login_watch] alert sent: {}", said(&output.stdout));
            } else {
                let mut why = said(&output.stderr);
                if why.is_empty() {
                    why = said(&output.stdout);
                }
                log::warn!(
                    "[login_watch] the alert command {program} ended with {}: {why}",
                    output.status
                );
            }
        }
        Err(e) => log::warn!("[login_watch] could not run the alert command {program}: {e}"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::provider::{CapturedClaudeAccountMeta, ProviderMeta};
    use serde_json::json;

    fn card_named(id: &str) -> Provider {
        let mut p = Provider::with_id(
            id.into(),
            "Claude Official (pooled-a)".into(),
            json!({}),
            None,
        );
        p.category = Some("official".into());
        p.meta = Some(ProviderMeta {
            captured_claude_account: Some(CapturedClaudeAccountMeta {
                account_uuid: "u-1".into(),
                email_address: "s@example.com".into(),
                captured_at: 1,
            }),
            ..Default::default()
        });
        p
    }

    #[test]
    fn a_day_ahead_warns_and_a_past_deadline_is_expired() {
        let now = 1_800_000_000_000;
        assert_eq!(due(now + WARN_AHEAD_MS + 1, now), Due::Nothing);
        assert_eq!(due(now + WARN_AHEAD_MS, now), Due::Warning);
        assert_eq!(due(now + 1, now), Due::Warning);
        assert_eq!(due(now, now), Due::Expired);
        assert_eq!(due(now - 1, now), Due::Expired);
    }

    #[test]
    fn the_line_names_the_card_the_reason_and_the_sign_in_call_on_one_line() {
        let card = card_named("c3d4e5f6");
        let line = lapsed_line(
            "claude",
            &card,
            "Anthropic refused its login (400 Bad Request): {\"error\": \"invalid_grant\",\n \"error_description\": \"Refresh token expired\"}",
            Some("WORKSTATION"),
        );
        assert!(!line.contains('\n'));
        assert!(line.starts_with("Switchy on WORKSTATION: Claude card \"Claude Official (pooled-a)\" (c3d4e5f6, s@example.com) needs a new sign-in: Anthropic refused its login"));
        assert!(line.contains("Refresh token expired"));
        assert!(line.ends_with(
            "Sign it in from its own profile: sign_in_start {\"app\":\"claude\",\"providerId\":\"c3d4e5f6\"}."
        ));

        let now = 1_800_000_000_000;
        let warning = lapsing_line(&card, now + 23 * 3_600_000, now, None);
        assert!(warning.starts_with("Switchy: Claude card"));
        assert!(warning.contains("'s login expires at "));
        assert!(warning.contains(", in 23 h."));
    }

    #[test]
    fn a_refused_key_is_told_once_without_the_key() {
        let line = refused_line("Claude", "/v1/messages", "sk-a…9999", Some("WORKSTATION"));
        assert!(!line.contains('\n'));
        assert!(line.starts_with(
            "Switchy on WORKSTATION: refused a Claude request to /v1/messages carrying a key that matches no card (sk-a…9999)."
        ));
        assert!(line.contains("out of the exit of the card whose credential it carries"));
        let key = format!("refused:{}", token_key("sk-ant-api03-refused-once"));
        assert!(first_time(&key));
        assert!(!first_time(&key));
    }

    #[test]
    fn each_event_is_told_once() {
        let key = format!("lapsed:once-test:{}", token_key("r-1"));
        assert!(first_time(&key));
        assert!(!first_time(&key));
        assert_ne!(token_key("r-1"), token_key("r-2"));
        assert_eq!(token_key("r-1").len(), 16);
    }

    #[test]
    fn the_alert_command_gets_the_line_after_its_own_arguments() {
        let line = "Switchy: Claude card needs a new sign-in";
        #[cfg(windows)]
        let (program, args) = ("cmd", vec!["/C".to_string(), "echo".to_string()]);
        #[cfg(not(windows))]
        let (program, args) = ("echo", Vec::new());
        let output = run_alert(program, &args, line).expect("the command ran");
        assert!(output.status.success());
        assert!(String::from_utf8_lossy(&output.stdout).contains(line));
    }
}
