//! A card's provider API beyond the model routes.
//!
//! A request to a card's address (or carrying a card's key) that no model
//! handler serves — Gemini's file uploads, a model list, a key card's token
//! count, a file deleted — is passed to the card's provider as it came, with
//! the card's own credential in place of whatever it carried, out of the
//! card's own route. Both bodies are streamed, so an upload of any size goes
//! through. An address the provider hands back for the client to call next
//! (Gemini's resumable upload URL) is pointed back at the card's address,
//! since the client cannot reach the provider's host itself.

use std::time::Duration;

use axum::response::Response;
use http::{HeaderMap, HeaderValue, StatusCode};

use crate::app_config::AppType;
use crate::database::Database;
use crate::provider::Provider;
use crate::proxy::providers::{get_adapter, AuthStrategy, ProviderAdapter};

/// A request served by passing it to its card's provider API.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct CardApi {
    pub app: &'static str,
    pub id: String,
    /// The card's own address, `http://<host>/card/<card id>`.
    pub address: String,
}

/// Uploads and downloads run as long as they take, up to this.
const TIMEOUT: Duration = Duration::from_secs(3600);

/// Request headers not passed on: the connection's own, and every
/// credential, which the card's replaces.
const DROPPED: [&str; 12] = [
    "host",
    "connection",
    "keep-alive",
    "proxy-connection",
    "proxy-authorization",
    "te",
    "trailer",
    "transfer-encoding",
    "upgrade",
    "authorization",
    "x-api-key",
    "x-goog-api-key",
];

/// Response headers that carry an address for the client to call next.
const POINTED_BACK: [&str; 3] = ["x-goog-upload-url", "x-goog-upload-control-url", "location"];

fn app_type(app: &str) -> Option<AppType> {
    match app {
        "claude" => Some(AppType::Claude),
        "codex" => Some(AppType::Codex),
        "gemini" => Some(AppType::Gemini),
        _ => None,
    }
}

/// A card with a key of its own and an API base passes its provider's API
/// through. A sign-in card (a Claude or ChatGPT login, a Google sign-in,
/// Copilot) and a card whose base is a full endpoint serve the model routes
/// only.
pub(crate) fn serves_api(app: &str, card: &Provider) -> bool {
    let Some(app_type) = app_type(app) else {
        return false;
    };
    let adapter = get_adapter(&app_type);
    let full_url = card
        .meta
        .as_ref()
        .and_then(|meta| meta.is_full_url)
        .unwrap_or(false);
    !full_url
        && adapter.extract_base_url(card).is_ok()
        && adapter.extract_auth(card).is_some_and(|auth| {
            !auth.api_key.trim().is_empty()
                && matches!(
                    auth.strategy,
                    AuthStrategy::Anthropic
                        | AuthStrategy::ClaudeAuth
                        | AuthStrategy::Bearer
                        | AuthStrategy::Google
                )
        })
}

fn is_version(segment: &str) -> bool {
    segment
        .strip_prefix('v')
        .and_then(|rest| rest.chars().next())
        .is_some_and(|c| c.is_ascii_digit())
}

/// A path of a provider's own API: its first segment a version (`v1`,
/// `v1beta`, `v1alpha`, `v2`…), or Gemini's upload or download service
/// before one.
pub(crate) fn is_api_path(path: &str) -> bool {
    let mut segments = path.trim_start_matches('/').split('/');
    match segments.next() {
        Some(first) if is_version(first) => true,
        Some("upload" | "download") => segments.next().is_some_and(is_version),
        _ => false,
    }
}

/// The base URL without a trailing version segment: the prefix every path of
/// the provider's API sits under.
fn api_root(base: &str) -> &str {
    let base = base.trim_end_matches('/');
    match base.rsplit_once('/') {
        Some((root, last)) if is_version(last) && !root.ends_with(':') && !root.ends_with('/') => {
            root
        }
        _ => base,
    }
}

fn is_transfer_service(path: &str) -> bool {
    path.starts_with("/upload/") || path.starts_with("/download/")
}

fn upstream_url(app: &str, adapter: &dyn ProviderAdapter, base: &str, path: &str) -> String {
    // Gemini's upload and download services sit beside its versioned API.
    if app == "gemini" && is_transfer_service(path) {
        return format!("{}{path}", api_root(base));
    }
    adapter.build_url(base, path)
}

/// The query without Gemini's `key` parameter, every other pair as it came.
fn without_key(query: Option<&str>) -> Option<String> {
    let kept: Vec<&str> = query?
        .split('&')
        .filter(|pair| !pair.is_empty() && pair.split('=').next() != Some("key"))
        .collect();
    (!kept.is_empty()).then(|| kept.join("&"))
}

/// An address on the card's provider, as the same path at the card's own
/// address; `None` for an address anywhere else.
fn back_to_card(value: &str, base: &str, address: &str) -> Option<String> {
    let given = url::Url::parse(value).ok()?;
    let root = url::Url::parse(api_root(base)).ok()?;
    if given.origin() != root.origin() {
        return None;
    }
    let rest = given
        .path()
        .strip_prefix(root.path().trim_end_matches('/'))?;
    if !(rest.is_empty() || rest.starts_with('/')) {
        return None;
    }
    let mut pointed = format!("{address}{rest}");
    if let Some(query) = given.query() {
        pointed.push('?');
        pointed.push_str(query);
    }
    Some(pointed)
}

/// Whether the request has a body to pass on.
fn carries_body(headers: &HeaderMap) -> bool {
    headers.contains_key(http::header::TRANSFER_ENCODING)
        || headers
            .get(http::header::CONTENT_LENGTH)
            .and_then(|v| v.to_str().ok())
            .and_then(|v| v.trim().parse::<u64>().ok())
            .is_some_and(|len| len > 0)
}

/// Passes the request to its card's provider API and streams the answer back.
pub(crate) async fn serve(
    db: &Database,
    api: CardApi,
    parts: http::request::Parts,
    body: axum::body::Body,
) -> Response {
    let label = super::credential_route::app_label(api.app);
    let method = parts.method.clone();
    let path = parts.uri.path().to_string();
    match send(db, &api, parts, body).await {
        Ok(response) => {
            log::info!(
                "[card_api] {label} card {}: {method} {path} -> {}",
                api.id,
                response.status().as_u16()
            );
            response
        }
        Err((status, code, message)) => {
            log::warn!(
                "[card_api] {label} card {}: {method} {path} failed: {message}",
                api.id
            );
            super::credential_route::error(status, "api_error", code, message)
        }
    }
}

type Failure = (StatusCode, &'static str, String);

async fn send(
    db: &Database,
    api: &CardApi,
    parts: http::request::Parts,
    body: axum::body::Body,
) -> Result<Response, Failure> {
    let unavailable = |message: String| (StatusCode::BAD_GATEWAY, "card_api_unavailable", message);
    let label = super::credential_route::app_label(api.app);
    let card = app_type(api.app)
        .and_then(|_| db.get_provider_by_id(&api.id, api.app).ok().flatten())
        .ok_or_else(|| {
            (
                StatusCode::NOT_FOUND,
                "not_served_at_card_address",
                format!("Switchy has no {label} card {}.", api.id),
            )
        })?;
    let adapter = get_adapter(&app_type(api.app).expect("a proxy app"));
    let base = adapter
        .extract_base_url(&card)
        .map_err(|e| unavailable(format!("the card has no API base: {e}")))?;
    let auth = adapter
        .extract_auth(&card)
        .ok_or_else(|| unavailable("the card has no key".to_string()))?;

    let mut url = upstream_url(api.app, adapter.as_ref(), &base, parts.uri.path());
    if let Some(query) = without_key(parts.uri.query()) {
        url.push('?');
        url.push_str(&query);
    }

    // The card's own route: its proxy, or the one every card without one takes.
    let proxy_config = card.meta.as_ref().and_then(|m| m.proxy_config.as_ref());
    let client = super::http_client::get_for_provider(proxy_config)
        .map_err(|e| unavailable(format!("the card's route: {e}")))?;
    let with_body = carries_body(&parts.headers);
    let mut request = client.request(parts.method.clone(), &url).timeout(TIMEOUT);
    let mut versioned = false;
    for (name, value) in &parts.headers {
        let name_str = name.as_str();
        if DROPPED.contains(&name_str) || (!with_body && name_str == "content-length") {
            continue;
        }
        versioned |= name_str == "anthropic-version";
        request = request.header(name, value);
    }
    for (name, value) in adapter.get_auth_headers(&auth) {
        request = request.header(name, value);
    }
    if api.app == "claude" && !versioned {
        request = request.header("anthropic-version", HeaderValue::from_static("2023-06-01"));
    }
    if with_body {
        request = request.body(reqwest::Body::wrap_stream(body.into_data_stream()));
    }

    let response = request.send().await.map_err(|e| {
        unavailable(format!(
            "{label} did not answer through the card's route: {e}"
        ))
    })?;

    let mut builder = Response::builder().status(response.status());
    for (name, value) in response.headers() {
        if matches!(
            name.as_str(),
            "connection" | "keep-alive" | "proxy-connection" | "transfer-encoding"
        ) {
            continue;
        }
        let pointed = POINTED_BACK
            .contains(&name.as_str())
            .then(|| value.to_str().ok())
            .flatten()
            .and_then(|v| back_to_card(v, &base, &api.address))
            .and_then(|v| HeaderValue::from_str(&v).ok());
        builder = builder.header(name, pointed.unwrap_or_else(|| value.clone()));
    }
    builder
        .body(axum::body::Body::from_stream(response.bytes_stream()))
        .map_err(|e| unavailable(e.to_string()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::proxy::providers::{ClaudeAdapter, CodexAdapter, GeminiAdapter};

    #[test]
    fn an_api_path_starts_with_a_version_or_a_transfer_service() {
        for path in [
            "/v1/models",
            "/v1beta/files/abc",
            "/v1alpha/models",
            "/v2/x",
            "/upload/v1beta/files",
            "/download/v1beta/files/abc:download",
        ] {
            assert!(is_api_path(path), "{path}");
        }
        for path in [
            "/switchy/invoke",
            "/api/oauth/profile",
            "/backend-api/codex/responses",
            "/responses",
            "/upload/files",
            "/gemini/v1beta/models",
            "/vx/models",
            "/",
        ] {
            assert!(!is_api_path(path), "{path}");
        }
    }

    #[test]
    fn a_path_is_sent_under_the_cards_base() {
        let gemini = GeminiAdapter::new();
        for (base, path, url) in [
            (
                "https://generativelanguage.googleapis.com",
                "/upload/v1beta/files",
                "https://generativelanguage.googleapis.com/upload/v1beta/files",
            ),
            (
                "https://generativelanguage.googleapis.com/v1beta",
                "/upload/v1beta/files",
                "https://generativelanguage.googleapis.com/upload/v1beta/files",
            ),
            (
                "https://relay.example/gemini/v1beta",
                "/download/v1beta/files/a:download",
                "https://relay.example/gemini/download/v1beta/files/a:download",
            ),
            (
                "https://generativelanguage.googleapis.com/v1beta",
                "/v1beta/models",
                "https://generativelanguage.googleapis.com/v1beta/models",
            ),
        ] {
            assert_eq!(upstream_url("gemini", &gemini, base, path), url);
        }
        assert_eq!(
            upstream_url(
                "claude",
                &ClaudeAdapter::new(),
                "https://api.routemux.com",
                "/v1/messages/count_tokens"
            ),
            "https://api.routemux.com/v1/messages/count_tokens"
        );
        assert_eq!(
            upstream_url(
                "codex",
                &CodexAdapter::new(),
                "https://api.openai.com/v1",
                "/v1/models"
            ),
            "https://api.openai.com/v1/models"
        );
    }

    #[test]
    fn the_key_parameter_is_left_out_of_the_query() {
        assert_eq!(
            without_key(Some("key=AIza-x&alt=sse&pageToken=a%3D")),
            Some("alt=sse&pageToken=a%3D".to_string())
        );
        assert_eq!(without_key(Some("key=AIza-x")), None);
        assert_eq!(without_key(Some("keys=1")), Some("keys=1".to_string()));
        assert_eq!(without_key(None), None);
    }

    #[test]
    fn an_address_on_the_provider_is_pointed_back_at_the_card() {
        let address = "http://127.0.0.1:15721/card/d1e2f3a4-3d8c";
        assert_eq!(
            back_to_card(
                "https://generativelanguage.googleapis.com/upload/v1beta/files?upload_id=U1&upload_protocol=resumable",
                "https://generativelanguage.googleapis.com",
                address
            )
            .as_deref(),
            Some("http://127.0.0.1:15721/card/d1e2f3a4-3d8c/upload/v1beta/files?upload_id=U1&upload_protocol=resumable")
        );
        // Under a base with a prefix, the address keeps what follows it.
        assert_eq!(
            back_to_card(
                "https://relay.example/gemini/upload/v1beta/files?upload_id=U2",
                "https://relay.example/gemini/v1beta",
                address
            )
            .as_deref(),
            Some("http://127.0.0.1:15721/card/d1e2f3a4-3d8c/upload/v1beta/files?upload_id=U2")
        );
        // Another host, or outside the prefix, is left as it is.
        for (value, base) in [
            (
                "https://storage.googleapis.com/x?upload_id=U1",
                "https://generativelanguage.googleapis.com",
            ),
            (
                "https://relay.example/other/upload/v1beta/files",
                "https://relay.example/gemini",
            ),
            ("not a url", "https://generativelanguage.googleapis.com"),
        ] {
            assert_eq!(back_to_card(value, base, address), None, "{value}");
        }
    }

    #[test]
    fn only_a_card_with_a_key_passes_its_api_through() {
        let card =
            |config: serde_json::Value| Provider::with_id("c".into(), "card".into(), config, None);
        let gemini_key = card(serde_json::json!({"env": {
            "GOOGLE_GEMINI_BASE_URL": "https://generativelanguage.googleapis.com",
            "GEMINI_API_KEY": "AIzaSy-0123456789"}}));
        assert!(serves_api("gemini", &gemini_key));
        let gemini_login = card(serde_json::json!({"env": {
            "GOOGLE_GEMINI_BASE_URL": "https://generativelanguage.googleapis.com",
            "GEMINI_API_KEY": "ya29.a0-sign-in"}}));
        assert!(!serves_api("gemini", &gemini_login));
        assert!(!serves_api("gemini", &card(serde_json::json!({"env": {}}))));
        let relay = card(serde_json::json!({"env": {
            "ANTHROPIC_BASE_URL": "https://api.routemux.com",
            "ANTHROPIC_AUTH_TOKEN": "sk-routemux-0123456789"}}));
        assert!(serves_api("claude", &relay));
        let mut full = relay.clone();
        full.meta = Some(crate::provider::ProviderMeta {
            is_full_url: Some(true),
            ..Default::default()
        });
        assert!(!serves_api("claude", &full));
        let codex_key = card(serde_json::json!({
            "auth": {"OPENAI_API_KEY": "sk-proj-0123456789"},
            "config": "base_url = \"https://api.openai.com/v1\""}));
        assert!(serves_api("codex", &codex_key));
        assert!(!serves_api("cursor", &codex_key));
    }

    use crate::provider::{ProviderMeta, ProviderProxyConfig};
    use axum::response::IntoResponse;
    use http_body_util::BodyExt;
    use serde_json::json;
    use std::sync::{Arc, Mutex};

    /// What the provider saw of one request.
    #[derive(Clone, Debug)]
    struct Seen {
        method: String,
        uri: String,
        headers: HeaderMap,
        body: Vec<u8>,
    }

    impl Seen {
        fn header(&self, name: &str) -> Option<&str> {
            self.headers.get(name).and_then(|v| v.to_str().ok())
        }
    }

    /// A provider reached only as the card's HTTP proxy: a request arrives in
    /// absolute form, naming a host that does not resolve, so it can only
    /// have come through the card's own route. It answers a resumable upload
    /// as Gemini does and anything else with what it was asked.
    async fn provider_as_the_cards_proxy(
    ) -> (u16, Arc<Mutex<Vec<Seen>>>, tokio::task::JoinHandle<()>) {
        let seen = Arc::new(Mutex::new(Vec::new()));
        let record = seen.clone();
        let provider = axum::Router::new()
            .fallback(
                move |method: http::Method,
                      uri: http::Uri,
                      headers: HeaderMap,
                      body: bytes::Bytes| {
                    let record = record.clone();
                    async move {
                        let command = headers
                            .get("x-goog-upload-command")
                            .and_then(|v| v.to_str().ok())
                            .unwrap_or_default()
                            .to_string();
                        record.lock().unwrap().push(Seen {
                            method: method.to_string(),
                            uri: uri.to_string(),
                            headers,
                            body: body.to_vec(),
                        });
                        match (method.as_str(), uri.path()) {
                            ("POST", "/upload/v1beta/files") if command == "start" => {
                                Response::builder()
                                    .header(
                                        "x-goog-upload-url",
                                        "http://gemini-card.invalid/upload/v1beta/files?upload_id=U1&upload_protocol=resumable",
                                    )
                                    .header("x-goog-upload-status", "active")
                                    .body(axum::body::Body::empty())
                                    .unwrap()
                            }
                            ("POST", "/upload/v1beta/files") => Response::builder()
                                .header("x-goog-upload-status", "final")
                                .header("content-type", "application/json")
                                .body(axum::body::Body::from(
                                    json!({"file": {"name": "files/abc", "sizeBytes": body.len().to_string()}})
                                        .to_string(),
                                ))
                                .unwrap(),
                            _ => axum::Json(json!({"answered": format!("{method} {}", uri.path())}))
                                .into_response(),
                        }
                    }
                },
            )
            .layer(axum::extract::DefaultBodyLimit::disable());
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let server = tokio::spawn(async move {
            axum::serve(listener, provider).await.unwrap();
        });
        (port, seen, server)
    }

    fn card_behind(id: &str, settings: serde_json::Value, proxy_port: u16) -> Provider {
        let mut card = Provider::with_id(id.into(), "card".into(), settings, None);
        card.meta = Some(ProviderMeta {
            proxy_config: Some(ProviderProxyConfig {
                enabled: true,
                proxy_type: Some("http".into()),
                proxy_host: Some("127.0.0.1".into()),
                proxy_port: Some(proxy_port),
                proxy_username: None,
                proxy_password: None,
            }),
            ..Default::default()
        });
        card
    }

    /// As the server takes a request: admitted, then passed to the card's API.
    async fn through_switchy(
        db: &Arc<Database>,
        method: &str,
        uri: &str,
        headers: &[(&str, &str)],
        body: Vec<u8>,
    ) -> (StatusCode, HeaderMap, Vec<u8>) {
        let mut builder = http::Request::builder()
            .method(method)
            .uri(uri)
            .header("host", "127.0.0.1:15721");
        for (name, value) in headers {
            builder = builder.header(*name, *value);
        }
        if !body.is_empty() {
            builder = builder.header("content-length", body.len());
        }
        let (mut parts, body) = builder
            .body(axum::body::Body::from(body))
            .unwrap()
            .into_parts();
        crate::proxy::credential_route::admit(db, &mut parts).expect("admitted");
        let api = parts
            .extensions
            .remove::<CardApi>()
            .expect("passed to the card's API");
        let response = serve(db, api, parts, body).await;
        let status = response.status();
        let headers = response.headers().clone();
        let body = response.into_body().collect().await.unwrap().to_bytes();
        (status, headers, body.to_vec())
    }

    #[tokio::test]
    async fn a_gemini_cards_address_uploads_lists_and_deletes_files_with_its_key_through_its_route()
    {
        const KEY: &str = "AIzaSy-card-key-0123456789";
        let id = "d1e2f3a4-0000-4000-8000-000000000001";
        let (port, seen, server) = provider_as_the_cards_proxy().await;
        let db = Arc::new(Database::memory().unwrap());
        let card = card_behind(
            id,
            json!({"env": {"GOOGLE_GEMINI_BASE_URL": "http://gemini-card.invalid", "GEMINI_API_KEY": KEY}}),
            port,
        );
        db.save_provider("gemini", &card).unwrap();

        // The upload starts at the card's address with a stand-in key, as
        // google-genai sends it.
        let start = br#"{"file":{"display_name":"clip"}}"#.to_vec();
        let (status, headers, _) = through_switchy(
            &db,
            "POST",
            "/card/d1e2f3a4/upload/v1beta/files",
            &[
                ("x-goog-api-key", "switchy-card"),
                ("x-goog-upload-protocol", "resumable"),
                ("x-goog-upload-command", "start"),
                ("x-goog-upload-header-content-length", "3000000"),
                ("content-type", "application/json"),
            ],
            start.clone(),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        // The address to send the bytes to is the card's own.
        let upload_url = headers
            .get("x-goog-upload-url")
            .and_then(|v| v.to_str().ok())
            .expect("an upload address")
            .to_string();
        assert_eq!(
            upload_url,
            format!("http://127.0.0.1:15721/card/{id}/upload/v1beta/files?upload_id=U1&upload_protocol=resumable")
        );

        // The bytes, past axum's 2 MB default, streamed through.
        let clip: Vec<u8> = (0..3_000_000u32).map(|i| (i % 251) as u8).collect();
        let next = upload_url
            .strip_prefix("http://127.0.0.1:15721")
            .expect("a local address");
        let (status, headers, body) = through_switchy(
            &db,
            "POST",
            &format!("{next}&key=switchy-card"),
            &[
                ("x-goog-upload-command", "upload, finalize"),
                ("x-goog-upload-offset", "0"),
            ],
            clip.clone(),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(
            headers.get("x-goog-upload-status").map(|v| v.as_bytes()),
            Some(&b"final"[..])
        );
        let body = String::from_utf8_lossy(&body).into_owned();
        assert!(body.contains(r#""sizeBytes":"3000000""#), "{body}");

        // The model list, a file read and a file deleted.
        for (method, address) in [
            ("GET", "/card/d1e2f3a4/v1beta/models?pageSize=50"),
            ("GET", "/card/d1e2f3a4/v1beta/files/abc"),
            ("DELETE", "/card/d1e2f3a4/v1beta/files/abc"),
        ] {
            let (status, _, body) = through_switchy(
                &db,
                method,
                address,
                &[("x-goog-api-key", "switchy-card")],
                Vec::new(),
            )
            .await;
            assert_eq!(status, StatusCode::OK, "{method} {address}");
            let body = String::from_utf8_lossy(&body).into_owned();
            assert!(body.contains(&format!("{method} /v1beta/")), "{body}");
        }
        server.abort();

        let seen = seen.lock().unwrap().clone();
        assert_eq!(
            seen.iter()
                .map(|s| (s.method.as_str(), s.uri.as_str()))
                .collect::<Vec<_>>(),
            [
                ("POST", "http://gemini-card.invalid/upload/v1beta/files"),
                (
                    "POST",
                    "http://gemini-card.invalid/upload/v1beta/files?upload_id=U1&upload_protocol=resumable"
                ),
                ("GET", "http://gemini-card.invalid/v1beta/models?pageSize=50"),
                ("GET", "http://gemini-card.invalid/v1beta/files/abc"),
                ("DELETE", "http://gemini-card.invalid/v1beta/files/abc"),
            ]
        );
        // Every request carried the card's key and no other.
        for request in &seen {
            assert_eq!(
                request.header("x-goog-api-key"),
                Some(KEY),
                "{}",
                request.uri
            );
            assert_eq!(request.headers.get_all("x-goog-api-key").iter().count(), 1);
            assert!(!request.uri.contains("switchy-card"), "{}", request.uri);
        }
        assert_eq!(seen[0].body, start);
        assert_eq!(seen[0].header("x-goog-upload-command"), Some("start"));
        assert_eq!(seen[1].body.len(), clip.len());
        assert!(seen[1].body == clip, "the clip arrives as it was sent");
        assert!(seen[2..].iter().all(|s| s.body.is_empty()));
    }

    #[tokio::test]
    async fn a_relay_cards_count_tokens_is_sent_with_its_key_through_its_route() {
        const KEY: &str = "sk-relay-card-0123456789";
        let id = "a1b2c3d4-0000-4000-8000-000000000001";
        let (port, seen, server) = provider_as_the_cards_proxy().await;
        let db = Arc::new(Database::memory().unwrap());
        let card = card_behind(
            id,
            json!({"env": {"ANTHROPIC_BASE_URL": "http://claude-relay.invalid", "ANTHROPIC_AUTH_TOKEN": KEY}}),
            port,
        );
        db.save_provider("claude", &card).unwrap();
        let count = br#"{"model":"claude-x","messages":[{"role":"user","content":"hi"}]}"#.to_vec();
        // At its address, whatever key the request carries; and by its key.
        for (uri, key) in [
            (
                "/card/a1b2c3d4/v1/messages/count_tokens",
                "sk-anything-0000",
            ),
            ("/v1/messages/count_tokens", KEY),
        ] {
            let (status, _, body) = through_switchy(
                &db,
                "POST",
                uri,
                &[("x-api-key", key), ("content-type", "application/json")],
                count.clone(),
            )
            .await;
            assert_eq!(status, StatusCode::OK, "{uri}");
            assert!(
                String::from_utf8_lossy(&body).contains("POST /v1/messages/count_tokens"),
                "{uri}"
            );
        }
        server.abort();
        let seen = seen.lock().unwrap().clone();
        assert_eq!(seen.len(), 2);
        for request in &seen {
            assert_eq!(
                request.uri,
                "http://claude-relay.invalid/v1/messages/count_tokens"
            );
            assert_eq!(
                request.header("authorization"),
                Some(format!("Bearer {KEY}").as_str())
            );
            assert_eq!(request.header("x-api-key"), None);
            assert_eq!(request.header("anthropic-version"), Some("2023-06-01"));
            assert_eq!(request.body, count);
        }
    }
}
