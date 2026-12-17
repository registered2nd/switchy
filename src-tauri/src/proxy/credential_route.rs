//! Which card a model request is sent as, read from the credential it carries.
//!
//! Switchy sends a request only out of the exit of the card whose credential
//! it carries. A request that reaches a model route comes in one of three
//! ways:
//!
//! - At a card's own address, `/card/<card id>/<API path>`: it is served by
//!   that card alone, with the card's credential, out of the card's exit,
//!   whatever key it carries. Scripts and tests address a card this way
//!   instead of carrying its key. The card does not become the app's. A
//!   request no model handler serves goes to the card's provider API as it
//!   came (`card_api`), for a card with a key.
//! - With no credential, Switchy's placeholder, or a sign-in login (a Claude,
//!   ChatGPT or Google access token): the pool serves it and the serving
//!   card's own credential replaces whatever it carried, as before.
//! - With a key: the key must be a card's. A card's key is served as that
//!   card, as at its address; a key that matches no card is refused with an
//!   error naming the rule, and the login alert command is told.

use std::sync::Arc;

use axum::response::{IntoResponse, Response};
use http::{HeaderMap, StatusCode};

use super::card_api::{is_api_path, serves_api, CardApi};
use crate::database::Database;
use crate::provider::Provider;

/// The placeholder Switchy writes into a taken-over tool in place of its key.
const PLACEHOLDER: &str = "PROXY_MANAGED";

/// The path prefix of a card's own address.
const CARD_PREFIX: &str = "/card/";

/// A card id given in an address can be cut to its first characters, as
/// long as at least this many are left and they name one card.
const MIN_PREFIX: usize = 8;

/// The card a request is served by alone: set at its address, or by its key.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct PinnedCard {
    pub app: &'static str,
    pub id: String,
}

/// The app a model path belongs to, and whether a request on it can be served
/// by one card alone (its handler takes a pinned card).
fn model_path(path: &str) -> Option<(&'static str, bool)> {
    let pinnable = |app| Some((app, true));
    match path {
        "/v1/messages" | "/claude/v1/messages" => pinnable("claude"),
        "/v1/messages/count_tokens" => pinnable("claude"),
        "/chat/completions"
        | "/v1/chat/completions"
        | "/v1/v1/chat/completions"
        | "/codex/v1/chat/completions"
        | "/responses"
        | "/v1/responses"
        | "/v1/v1/responses"
        | "/codex/v1/responses"
        | "/responses/compact"
        | "/v1/responses/compact"
        | "/v1/v1/responses/compact"
        | "/codex/v1/responses/compact" => pinnable("codex"),
        _ if path.starts_with("/v1beta/")
            || path.starts_with("/gemini/v1beta/")
            || path.starts_with("/upload/")
            || path.starts_with("/download/") =>
        {
            pinnable("gemini")
        }
        // Codex in ChatGPT mode, and Claude Code's identity-plane calls: the
        // pool serves them; a card's key there is replaced by the pool's.
        _ if path.starts_with("/backend-api/codex/") => Some(("codex", false)),
        _ if path.starts_with("/api/")
            || path.starts_with("/v1/code/")
            || path.starts_with("/v1/messages/") =>
        {
            Some(("claude", false))
        }
        _ => None,
    }
}

/// The credentials a request carries, whichever header (or Gemini's `key`
/// query parameter) each arrives in.
fn presented(headers: &HeaderMap, query: Option<&str>) -> Vec<String> {
    let mut values = Vec::new();
    for name in ["authorization", "x-api-key", "x-goog-api-key"] {
        for value in headers.get_all(name) {
            let Ok(value) = value.to_str() else {
                values.push(String::from_utf8_lossy(value.as_bytes()).into_owned());
                continue;
            };
            let value = value.trim();
            let value = value
                .split_once(' ')
                .filter(|(scheme, _)| scheme.eq_ignore_ascii_case("bearer"))
                .map_or(value, |(_, token)| token.trim());
            values.push(value.to_string());
        }
    }
    if let Some(query) = query {
        for (name, value) in url::form_urlencoded::parse(query.as_bytes()) {
            if name == "key" {
                values.push(value.trim().to_string());
            }
        }
    }
    values.retain(|v| !v.is_empty());
    values
}

/// A sign-in login rather than a key: an Anthropic OAuth access token, a JWT
/// (ChatGPT's access token) or a Google OAuth access token. The pool replaces
/// it with the serving card's own login, so it never leaves Switchy.
fn is_login(value: &str) -> bool {
    value.starts_with("sk-ant-oat")
        || value.starts_with("ya29.")
        || (value.starts_with("eyJ") && value.matches('.').count() == 2)
}

/// The keys a card sends, from every field the adapters read one from.
fn card_keys(provider: &Provider) -> Vec<&str> {
    let config = &provider.settings_config;
    let env = config.get("env");
    let mut fields: Vec<Option<&serde_json::Value>> = [
        "ANTHROPIC_AUTH_TOKEN",
        "ANTHROPIC_API_KEY",
        "OPENROUTER_API_KEY",
        "OPENAI_API_KEY",
        "GEMINI_API_KEY",
    ]
    .into_iter()
    .map(|name| env.and_then(|env| env.get(name)))
    .collect();
    fields.push(
        config
            .get("auth")
            .and_then(|auth| auth.get("OPENAI_API_KEY")),
    );
    for table in [Some(config), config.get("config")].into_iter().flatten() {
        fields.push(table.get("apiKey"));
        fields.push(table.get("api_key"));
    }
    fields
        .into_iter()
        .flatten()
        .filter_map(|value| value.as_str())
        .map(str::trim)
        .filter(|key| !key.is_empty() && *key != PLACEHOLDER)
        .collect()
}

/// How a request's credentials decide who serves it.
#[derive(Debug, PartialEq, Eq)]
enum Verdict {
    /// The pool serves it.
    Pool,
    /// Served by this card alone.
    Card(String),
    /// Another app's card: refused, naming the card's app.
    OtherApp { app: &'static str, name: String },
    /// A key that matches no card: refused.
    Unknown(String),
}

/// The apps whose cards a key is looked for in.
const PROXY_APPS: [&str; 3] = ["claude", "codex", "gemini"];

fn verdict(db: &Database, app: &'static str, values: &[String]) -> Verdict {
    let keys: Vec<&String> = values
        .iter()
        .filter(|v| v.as_str() != PLACEHOLDER && !is_login(v))
        .collect();
    let Some(&first) = keys.first() else {
        return Verdict::Pool;
    };
    let find = |app: &str, key: &str| {
        db.get_all_providers(app).ok().and_then(|cards| {
            let mut cards: Vec<Provider> = cards.into_values().collect();
            cards.sort_by(|a, b| a.id.cmp(&b.id));
            cards
                .into_iter()
                .find(|card| card_keys(card).contains(&key))
        })
    };
    let mut card: Option<Provider> = None;
    for key in keys.iter().map(|key| key.as_str()) {
        match find(app, key) {
            // Two different cards' keys on one request: neither can be told
            // to be the one it is sent as.
            Some(found) if card.as_ref().is_some_and(|c| c.id != found.id) => {
                return Verdict::Unknown(mask(key));
            }
            Some(found) => card = Some(found),
            None => {
                let elsewhere = PROXY_APPS
                    .into_iter()
                    .filter(|other| *other != app)
                    .find_map(|other| find(other, key).map(|card| (other, card)));
                return match elsewhere {
                    Some((other, card)) => Verdict::OtherApp {
                        app: other,
                        name: card.name,
                    },
                    None => Verdict::Unknown(mask(key)),
                };
            }
        }
    }
    card.map_or_else(
        || Verdict::Unknown(mask(first.as_str())),
        |c| Verdict::Card(c.id),
    )
}

/// Shows enough of a key to tell it apart, never the key.
fn mask(key: &str) -> String {
    let chars: Vec<char> = key.chars().collect();
    if chars.len() <= 12 {
        return "***".to_string();
    }
    let head: String = chars[..4].iter().collect();
    let tail: String = chars[chars.len() - 4..].iter().collect();
    format!("{head}…{tail}")
}

pub(super) fn app_label(app: &str) -> &'static str {
    match app {
        "codex" => "Codex",
        "gemini" => "Gemini",
        _ => "Claude",
    }
}

/// The cards `given` names in `app`: the one with that id, or every card
/// whose id starts with it.
fn cards_named(db: &Database, app: &str, given: &str) -> Result<Vec<Provider>, String> {
    if let Some(card) = db
        .get_provider_by_id(given, app)
        .map_err(|e| e.to_string())?
    {
        return Ok(vec![card]);
    }
    if given.chars().count() < MIN_PREFIX {
        return Ok(Vec::new());
    }
    let mut found: Vec<Provider> = db
        .get_all_providers(app)
        .map_err(|e| e.to_string())?
        .into_values()
        .filter(|card| card.id.starts_with(given))
        .collect();
    found.sort_by(|a, b| a.id.cmp(&b.id));
    Ok(found)
}

/// The card `given` names in any app, for a path no app owns (`/v1/models`).
fn find_any_card(db: &Database, given: &str) -> Result<(&'static str, Provider), String> {
    let mut matches = Vec::new();
    for app in PROXY_APPS {
        for card in cards_named(db, app, given)? {
            matches.push((app, card));
        }
    }
    if matches.iter().any(|(_, card)| card.id == given) {
        matches.retain(|(_, card)| card.id == given);
    }
    match matches.len() {
        1 => Ok(matches.into_iter().next().expect("one card")),
        0 => Err(format!(
            "Switchy has no card \"{given}\". A card's address takes its id, or at least its first {MIN_PREFIX} characters."
        )),
        _ => Err(format!(
            "\"{given}\" names several cards ({}); give more of the id.",
            matches
                .iter()
                .map(|(app, c)| format!("{} {}", app_label(app), c.id))
                .collect::<Vec<_>>()
                .join(", ")
        )),
    }
}

/// The card `given` names in `app`: its id, or the first characters of it.
fn find_card(db: &Database, app: &str, given: &str) -> Result<Provider, String> {
    let label = app_label(app);
    let matches = cards_named(db, app, given)?;
    match matches.len() {
        1 => Ok(matches.into_iter().next().expect("one card")),
        0 => Err(format!(
            "Switchy has no {label} card \"{given}\". A card's address takes its id, or at least its first {MIN_PREFIX} characters."
        )),
        _ => Err(format!(
            "\"{given}\" names several {label} cards ({}); give more of the id.",
            matches
                .iter()
                .map(|c| c.id.as_str())
                .collect::<Vec<_>>()
                .join(", ")
        )),
    }
}

pub(super) fn error(status: StatusCode, kind: &str, code: &str, message: String) -> Response {
    let body = serde_json::json!({
        "type": "error",
        "error": { "type": kind, "code": code, "message": message },
    });
    (status, axum::Json(body)).into_response()
}

/// What a card's address serves, for the error that names it.
const CARD_PATHS: &str = "the model paths of the card's app (Claude's /v1/messages, Codex's /v1/chat/completions, /v1/responses and /v1/responses/compact, Gemini's /v1beta/…) and, for a card with a key, the rest of its provider's API: any path under a version (/v1/…, /v1beta/…) and Gemini's /upload/… and /download/…";

/// Whether one of the proxy's model handlers serves this request as the card:
/// a POST to a model path of the card's app, or `count_tokens` for a Claude
/// card with a sign-in (the identity-plane handler counts with its login).
fn model_route_serves(method: &http::Method, app: &str, path: &str, card: &Provider) -> bool {
    if path == "/v1/messages/count_tokens" {
        return app == "claude" && super::providers::ClaudeAdapter::serves_captured_login(card);
    }
    *method == http::Method::POST
        && !path.starts_with("/upload/")
        && !path.starts_with("/download/")
        && matches!(model_path(path), Some((owner, true)) if owner == app)
}

fn card_api(app: &'static str, card: &Provider, headers: &HeaderMap) -> CardApi {
    CardApi {
        app,
        id: card.id.clone(),
        address: format!("{}{CARD_PREFIX}{}", origin(headers), card.id),
    }
}

/// Reads a model request's card from its address or its credential before
/// it is routed: rewrites a card's address to the API path behind it and
/// marks the request with its card — for its model handler, or for its
/// provider API when no model handler serves it — or answers the request
/// itself when it cannot be served. Requests outside the model routes pass
/// untouched.
pub(crate) fn admit(db: &Arc<Database>, parts: &mut http::request::Parts) -> Result<(), Response> {
    let path = parts.uri.path().to_string();
    if let Some(after) = path.strip_prefix(CARD_PREFIX) {
        return admit_card_address(db, parts, after);
    }
    let Some((app, pinnable)) = model_path(&path) else {
        return Ok(());
    };
    let values = presented(&parts.headers, parts.uri.query());
    match verdict(db, app, &values) {
        Verdict::Pool => Ok(()),
        Verdict::Card(id) => {
            let card = pinnable
                .then(|| db.get_provider_by_id(&id, app).ok().flatten())
                .flatten();
            if let Some(card) = card {
                if model_route_serves(&parts.method, app, &path, &card) {
                    parts.extensions.insert(PinnedCard { app, id });
                } else if is_api_path(&path) && serves_api(app, &card) {
                    let api = card_api(app, &card, &parts.headers);
                    parts.extensions.insert(api);
                }
            }
            Ok(())
        }
        Verdict::OtherApp {
            app: other,
            name,
        } => Err(error(
            StatusCode::FORBIDDEN,
            "permission_error",
            "credential_of_another_app",
            format!(
                "Switchy refused this request: its key is the {} card \"{name}\"'s, and {path} is a {} route. Send it to that card's own address, {}/card/<card id>, without a key.",
                app_label(other),
                app_label(app),
                origin(&parts.headers)
            ),
        )),
        Verdict::Unknown(masked) => {
            log::warn!(
                "[credential_route] refused a {} request to {path}: its credential ({masked}) matches no card",
                app_label(app)
            );
            if let Some(key) = values
                .iter()
                .find(|v| v.as_str() != PLACEHOLDER && !is_login(v))
            {
                super::login_watch::credential_refused(app_label(app), &path, &masked, key);
            }
            Err(error(
                StatusCode::FORBIDDEN,
                "permission_error",
                "credential_matches_no_card",
                format!(
                    "Switchy refused this request: Switchy sends a request only out of the exit of the card whose credential it carries, and this request's credential ({masked}) matches no Switchy card. Add the key to Switchy as a card, or send the request to a card's own address, {}/card/<card id>, without a key.",
                    origin(&parts.headers)
                ),
            ))
        }
    }
}

fn origin(headers: &HeaderMap) -> String {
    let host = headers
        .get(http::header::HOST)
        .and_then(|h| h.to_str().ok())
        .filter(|h| !h.is_empty())
        .unwrap_or("127.0.0.1:15721");
    format!("http://{host}")
}

fn admit_card_address(
    db: &Arc<Database>,
    parts: &mut http::request::Parts,
    after: &str,
) -> Result<(), Response> {
    let (given, rest) = after
        .split_once('/')
        .map_or((after, ""), |(id, rest)| (id, rest));
    let rest = format!("/{rest}");
    let not_served = |message: String| {
        Err(error(
            StatusCode::NOT_FOUND,
            "not_found_error",
            "not_served_at_card_address",
            message,
        ))
    };
    if given.is_empty() {
        return not_served(format!(
            "A card's address is {}/card/<card id>, followed by the API path. It serves {CARD_PATHS}.",
            origin(&parts.headers)
        ));
    }
    let route = model_path(&rest);
    let api_path = is_api_path(&rest);
    let method = parts.method.clone();
    let off_the_api = || {
        not_served(format!(
            "{method} {rest} is not served at a card's address. A card's address serves {CARD_PATHS}."
        ))
    };
    if !api_path && !matches!(route, Some((_, true))) {
        return off_the_api();
    }
    let found = match route {
        Some((app, _)) => find_card(db, app, given).map(|card| (app, card)),
        None => find_any_card(db, given),
    };
    let (app, card) = match found {
        Ok(found) => found,
        Err(message) => return not_served(message),
    };
    let api = if model_route_serves(&method, app, &rest, &card) {
        None
    } else if api_path && serves_api(app, &card) {
        Some(card_api(app, &card, &parts.headers))
    } else if api_path {
        return not_served(format!(
            "\"{}\" serves only its model paths at its address: {method} {rest} goes to the provider only from a card with a key and an API base.",
            card.name
        ));
    } else {
        return off_the_api();
    };
    let target = match parts.uri.query() {
        Some(query) => format!("{rest}?{query}"),
        None => rest.clone(),
    };
    parts.uri = match target.parse() {
        Ok(uri) => uri,
        Err(e) => return not_served(format!("{target} is not a valid path: {e}")),
    };
    log::debug!(
        "[credential_route] {} card {} serves {method} {rest} at its address{}",
        app_label(app),
        card.id,
        if api.is_some() {
            ", from its provider API"
        } else {
            ""
        }
    );
    match api {
        Some(api) => {
            parts.extensions.insert(api);
        }
        None => {
            parts.extensions.insert(PinnedCard { app, id: card.id });
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn db_with(cards: &[(&str, &str, serde_json::Value)]) -> Arc<Database> {
        let db = Arc::new(Database::memory().expect("db"));
        for (app, id, config) in cards {
            let card = Provider::with_id((*id).into(), format!("card {id}"), config.clone(), None);
            db.save_provider(app, &card).expect("save card");
        }
        db
    }

    fn relay_db() -> Arc<Database> {
        db_with(&[
            (
                "claude",
                "a1b2c3d4-0000-4000-8000-000000000001",
                json!({"env": {"ANTHROPIC_BASE_URL": "https://api.routemux.com", "ANTHROPIC_AUTH_TOKEN": "sk-routemux-0123456789"}}),
            ),
            (
                "claude",
                "b2c3d4e5-0000-4000-8000-000000000002",
                json!({"env": {"ANTHROPIC_BASE_URL": "https://api.anthropic.com", "ANTHROPIC_API_KEY": "sk-ant-api03-payg-0123456789"}}),
            ),
            (
                "codex",
                "c0dexkey-0000-4000-8000-000000000003",
                json!({"auth": {"OPENAI_API_KEY": "sk-proj-codex-0123456789"}, "config": "base_url = \"https://api.openai.com/v1\""}),
            ),
            (
                "gemini",
                "9e111111-0000-4000-8000-000000000004",
                json!({"env": {"GOOGLE_GEMINI_BASE_URL": "https://generativelanguage.googleapis.com", "GEMINI_API_KEY": "AIzaSy-gemini-0123456789"}}),
            ),
        ])
    }

    /// A Claude card holding a captured sign-in, with no key of its own.
    fn sign_in_card(id: &str) -> Provider {
        let mut card = Provider::with_id(
            id.into(),
            "Claude Official".into(),
            json!({"env": {}}),
            None,
        );
        card.category = Some("official".into());
        card.meta = Some(crate::provider::ProviderMeta {
            captured_claude_account: Some(crate::provider::CapturedClaudeAccountMeta {
                account_uuid: "signed-in-uuid".into(),
                email_address: "signed-in@example.com".into(),
                captured_at: 1,
            }),
            ..Default::default()
        });
        card
    }

    fn parts(method: &str, uri: &str, headers: &[(&str, &str)]) -> http::request::Parts {
        let mut builder = http::Request::builder().method(method).uri(uri);
        for (name, value) in headers {
            builder = builder.header(*name, *value);
        }
        builder.body(()).expect("request").into_parts().0
    }

    async fn body_text(response: Response) -> (StatusCode, String) {
        use http_body_util::BodyExt;
        let status = response.status();
        let bytes = response
            .into_body()
            .collect()
            .await
            .expect("body")
            .to_bytes();
        (status, String::from_utf8_lossy(&bytes).into_owned())
    }

    #[test]
    fn a_credential_is_read_from_whichever_header_it_arrives_in() {
        let mut headers = HeaderMap::new();
        headers.insert("authorization", "Bearer sk-one".parse().unwrap());
        headers.insert("x-api-key", "sk-two".parse().unwrap());
        headers.insert("x-goog-api-key", " sk-three ".parse().unwrap());
        assert_eq!(
            presented(&headers, Some("alt=sse&key=sk-four")),
            vec!["sk-one", "sk-two", "sk-three", "sk-four"]
        );
        let mut lower = HeaderMap::new();
        lower.insert("authorization", "bearer sk-five".parse().unwrap());
        assert_eq!(presented(&lower, None), vec!["sk-five"]);
        assert!(presented(&HeaderMap::new(), Some("alt=sse")).is_empty());
    }

    #[test]
    fn no_credential_the_placeholder_and_sign_in_logins_go_to_the_pool() {
        let db = relay_db();
        for values in [
            vec![],
            vec![PLACEHOLDER.to_string()],
            vec!["sk-ant-oat01-abcdefghijklmnop".to_string()],
            vec!["eyJhbGciOiJSUzI1NiJ9.eyJzdWIiOiJ4In0.c2ln".to_string()],
            vec!["ya29.a0AfH6SMBexample".to_string()],
        ] {
            assert_eq!(verdict(&db, "claude", &values), Verdict::Pool, "{values:?}");
        }
    }

    #[test]
    fn a_cards_key_is_served_as_that_card_in_any_header() {
        let db = relay_db();
        let routemux = "a1b2c3d4-0000-4000-8000-000000000001".to_string();
        for header in ["authorization", "x-api-key"] {
            let value = if header == "authorization" {
                "Bearer sk-routemux-0123456789"
            } else {
                "sk-routemux-0123456789"
            };
            let mut request = parts("POST", "/v1/messages", &[(header, value)]);
            admit(&db, &mut request).expect("admitted");
            assert_eq!(
                request.extensions.get::<PinnedCard>(),
                Some(&PinnedCard {
                    app: "claude",
                    id: routemux.clone()
                }),
                "{header}"
            );
            assert_eq!(request.uri.path(), "/v1/messages");
        }
        // A pay-as-you-go Anthropic key that is a card is that card's.
        let mut request = parts(
            "POST",
            "/v1/messages",
            &[("x-api-key", "sk-ant-api03-payg-0123456789")],
        );
        admit(&db, &mut request).expect("admitted");
        assert_eq!(
            request
                .extensions
                .get::<PinnedCard>()
                .map(|p| p.id.as_str()),
            Some("b2c3d4e5-0000-4000-8000-000000000002")
        );
        let mut request = parts(
            "POST",
            "/v1/responses",
            &[("authorization", "Bearer sk-proj-codex-0123456789")],
        );
        admit(&db, &mut request).expect("admitted");
        assert_eq!(
            request.extensions.get::<PinnedCard>().map(|p| p.app),
            Some("codex")
        );
        let mut request = parts(
            "POST",
            "/v1beta/models/gemini-3-pro:generateContent?key=AIzaSy-gemini-0123456789",
            &[],
        );
        admit(&db, &mut request).expect("admitted");
        assert_eq!(
            request.extensions.get::<PinnedCard>().map(|p| p.app),
            Some("gemini")
        );
    }

    #[tokio::test]
    async fn a_key_that_matches_no_card_is_refused_with_the_rule() {
        let db = relay_db();
        for (header, value) in [
            ("x-api-key", "sk-ant-api03-not-a-card-key-9999"),
            ("authorization", "Bearer sk-ant-api03-not-a-card-key-9999"),
            ("authorization", "Bearer switchy"),
        ] {
            let mut request = parts(
                "POST",
                "/v1/messages",
                &[(header, value), ("host", "127.0.0.1:15721")],
            );
            let refused = admit(&db, &mut request).expect_err("refused");
            let (status, body) = body_text(refused).await;
            assert_eq!(status, StatusCode::FORBIDDEN);
            assert!(body.contains("credential_matches_no_card"), "{body}");
            assert!(
                body.contains("Switchy sends a request only out of the exit of the card whose credential it carries"),
                "{body}"
            );
            assert!(
                body.contains("http://127.0.0.1:15721/card/<card id>"),
                "{body}"
            );
            assert!(
                !body.contains("not-a-card-key"),
                "the key is never echoed: {body}"
            );
        }
        // Identity-plane and Codex routes refuse an unknown key too.
        for path in [
            "/v1/messages/count_tokens",
            "/api/oauth/profile",
            "/backend-api/codex/responses",
        ] {
            let mut request = parts("POST", path, &[("x-api-key", "sk-unknown-0123456789")]);
            assert!(admit(&db, &mut request).is_err(), "{path}");
        }
        // Outside the model routes nothing is read.
        for path in ["/health", "/switchy/accounts", "/status"] {
            let mut request = parts("GET", path, &[("x-api-key", "sk-unknown-0123456789")]);
            assert!(admit(&db, &mut request).is_ok(), "{path}");
        }
    }

    #[tokio::test]
    async fn another_apps_card_key_is_refused_naming_its_card() {
        let db = relay_db();
        let mut request = parts(
            "POST",
            "/v1/messages",
            &[("authorization", "Bearer sk-proj-codex-0123456789")],
        );
        let (status, body) = body_text(admit(&db, &mut request).expect_err("refused")).await;
        assert_eq!(status, StatusCode::FORBIDDEN);
        assert!(body.contains("credential_of_another_app"), "{body}");
        assert!(body.contains("Codex card"), "{body}");
    }

    #[test]
    fn a_cards_key_on_a_pool_only_route_is_left_to_the_pool() {
        let db = relay_db();
        let mut request = parts(
            "POST",
            "/backend-api/codex/responses",
            &[("authorization", "Bearer sk-proj-codex-0123456789")],
        );
        admit(&db, &mut request).expect("admitted");
        assert!(request.extensions.get::<PinnedCard>().is_none());
    }

    #[test]
    fn a_cards_address_serves_its_api_paths_as_that_card() {
        let db = relay_db();
        for (address, path, app) in [
            (
                "/card/a1b2c3d4-0000-4000-8000-000000000001/v1/messages",
                "/v1/messages",
                "claude",
            ),
            (
                "/card/a1b2c3d4/v1/messages?beta=true",
                "/v1/messages",
                "claude",
            ),
            ("/card/c0dexkey/v1/responses", "/v1/responses", "codex"),
            (
                "/card/c0dexkey/v1/chat/completions",
                "/v1/chat/completions",
                "codex",
            ),
            (
                "/card/9e111111/v1beta/models/gemini-3-pro:streamGenerateContent?alt=sse",
                "/v1beta/models/gemini-3-pro:streamGenerateContent",
                "gemini",
            ),
        ] {
            // Whatever key it carries, the card's own replaces it.
            let mut request = parts("POST", address, &[("x-api-key", "sk-anything-at-all-0000")]);
            admit(&db, &mut request).expect(address);
            assert_eq!(request.uri.path(), path, "{address}");
            let pin = request.extensions.get::<PinnedCard>().expect("pinned");
            assert_eq!(pin.app, app, "{address}");
            assert!(pin.id.starts_with(address.split('/').nth(2).unwrap()));
        }
        let mut request = parts("POST", "/card/a1b2c3d4/v1/messages?beta=true", &[]);
        admit(&db, &mut request).expect("admitted");
        assert_eq!(request.uri.query(), Some("beta=true"));
    }

    #[tokio::test]
    async fn the_rest_of_a_key_cards_api_goes_to_its_provider() {
        let db = relay_db();
        db.save_provider("claude", &sign_in_card("5160a000-signin"))
            .expect("save card");
        let gemini = "9e111111-0000-4000-8000-000000000004";
        let relay = "a1b2c3d4-0000-4000-8000-000000000001";
        let codex = "c0dexkey-0000-4000-8000-000000000003";
        let host = [("host", "127.0.0.1:15721")];
        // At the card's address: every method, any versioned path, Gemini's
        // upload and download services; the query is kept as it came.
        for (method, address, path, app, id) in [
            (
                "GET",
                "/card/9e111111/v1beta/models?pageSize=5",
                "/v1beta/models",
                "gemini",
                gemini,
            ),
            (
                "POST",
                "/card/9e111111/upload/v1beta/files",
                "/upload/v1beta/files",
                "gemini",
                gemini,
            ),
            (
                "POST",
                "/card/9e111111/upload/v1beta/files?upload_id=U1&upload_protocol=resumable",
                "/upload/v1beta/files",
                "gemini",
                gemini,
            ),
            (
                "GET",
                "/card/9e111111/v1beta/files/abc",
                "/v1beta/files/abc",
                "gemini",
                gemini,
            ),
            (
                "DELETE",
                "/card/9e111111/v1beta/files/abc",
                "/v1beta/files/abc",
                "gemini",
                gemini,
            ),
            (
                "GET",
                "/card/9e111111/download/v1beta/files/abc:download?alt=media",
                "/download/v1beta/files/abc:download",
                "gemini",
                gemini,
            ),
            (
                "POST",
                "/card/a1b2c3d4/v1/messages/count_tokens",
                "/v1/messages/count_tokens",
                "claude",
                relay,
            ),
            (
                "GET",
                "/card/a1b2c3d4/v1/models",
                "/v1/models",
                "claude",
                relay,
            ),
            (
                "GET",
                "/card/c0dexkey/v1/models",
                "/v1/models",
                "codex",
                codex,
            ),
        ] {
            let mut request = parts(method, address, &host);
            admit(&db, &mut request).expect(address);
            assert_eq!(request.uri.path(), path, "{address}");
            assert_eq!(
                request.uri.query(),
                address.split_once('?').map(|(_, q)| q),
                "{address}"
            );
            assert_eq!(
                request.extensions.get::<CardApi>(),
                Some(&CardApi {
                    app,
                    id: id.to_string(),
                    address: format!("http://127.0.0.1:15721/card/{id}"),
                }),
                "{method} {address}"
            );
            assert!(
                request.extensions.get::<PinnedCard>().is_none(),
                "{address}"
            );
        }
        // A model call stays with its model handler.
        for (address, app) in [
            (
                "/card/9e111111/v1beta/models/gemini-3-pro:generateContent",
                "gemini",
            ),
            ("/card/a1b2c3d4/v1/messages", "claude"),
            ("/card/c0dexkey/v1/responses", "codex"),
            ("/card/5160a000-signin/v1/messages/count_tokens", "claude"),
        ] {
            let mut request = parts("POST", address, &host);
            admit(&db, &mut request).expect(address);
            assert!(request.extensions.get::<CardApi>().is_none(), "{address}");
            assert_eq!(
                request.extensions.get::<PinnedCard>().map(|pin| pin.app),
                Some(app),
                "{address}"
            );
        }
        // By a card's key on the open route, the same.
        for (method, uri, header, app) in [
            (
                "GET",
                "/v1beta/models?key=AIzaSy-gemini-0123456789",
                None,
                "gemini",
            ),
            (
                "POST",
                "/upload/v1beta/files",
                Some(("x-goog-api-key", "AIzaSy-gemini-0123456789")),
                "gemini",
            ),
            (
                "POST",
                "/v1/messages/count_tokens",
                Some(("x-api-key", "sk-routemux-0123456789")),
                "claude",
            ),
        ] {
            let mut headers = host.to_vec();
            headers.extend(header);
            let mut request = parts(method, uri, &headers);
            admit(&db, &mut request).expect(uri);
            assert_eq!(
                request.extensions.get::<CardApi>().map(|api| api.app),
                Some(app),
                "{uri}"
            );
        }
        // An upload carrying a key that is no card's is refused.
        let mut request = parts(
            "POST",
            "/upload/v1beta/files",
            &[("x-goog-api-key", "AIzaSy-not-a-card-0123456789")],
        );
        let refused = admit(&db, &mut request).expect_err("refused");
        assert_eq!(refused.status(), StatusCode::FORBIDDEN);
    }

    #[tokio::test]
    async fn a_cards_address_names_what_it_cannot_serve() {
        let db = db_with(&[
            (
                "claude",
                "a1b2c3d4-aaaa",
                json!({"env": {"ANTHROPIC_AUTH_TOKEN": "sk-a-0123456789ab"}}),
            ),
            (
                "claude",
                "a1b2c3d4-bbbb",
                json!({"env": {"ANTHROPIC_AUTH_TOKEN": "sk-b-0123456789ab"}}),
            ),
        ]);
        db.save_provider("claude", &sign_in_card("5160a000-signin"))
            .expect("save card");
        for (address, says) in [
            ("/card/", "A card's address is"),
            (
                "/card/a1b2c3d4-aaaa/switchy/invoke",
                "is not served at a card's address",
            ),
            (
                "/card/a1b2c3d4-aaaa/backend-api/codex/responses",
                "is not served at a card's address",
            ),
            ("/card/1b8f/v1/messages", "has no Claude card"),
            ("/card/nonexistent-card/v1/messages", "has no Claude card"),
            ("/card/a1b2c3d4/v1/messages", "names several Claude cards"),
            ("/card/a1b2c3d4-aaaa/v1/responses", "has no Codex card"),
            ("/card/nonexistent-card/v1/models", "has no card"),
            ("/card/a1b2c3d4/v1/models", "names several cards"),
            // A sign-in card serves its model paths alone; so does a card
            // with a key but no API base.
            (
                "/card/5160a000-signin/v1/models",
                "serves only its model paths",
            ),
            (
                "/card/a1b2c3d4-aaaa/v1/messages/count_tokens",
                "serves only its model paths",
            ),
        ] {
            let mut request = parts("POST", address, &[]);
            let (status, body) = body_text(admit(&db, &mut request).expect_err(address)).await;
            assert_eq!(status, StatusCode::NOT_FOUND, "{address}");
            assert!(body.contains(says), "{address}: {body}");
        }
    }

    #[test]
    fn a_masked_key_shows_only_its_ends() {
        assert_eq!(mask("sk-ant-api03-abcdefghijklmnop"), "sk-a…mnop");
        assert_eq!(mask("switchy"), "***");
    }
}
