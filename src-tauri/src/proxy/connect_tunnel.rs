//! `CONNECT` tunnels for the traffic Claude Code sends outside its API address.
//!
//! While Claude is routed, its settings carry `HTTPS_PROXY` pointing at the
//! proxy's own port, so its sign-in, its own login renewals and its telemetry
//! arrive here as `CONNECT host:port`, and so does everything its child
//! processes send (git, npm, curl), which inherit the variable. A tunnel to a
//! Claude host leaves through the own proxy of the Claude card whose login
//! the process that opened it holds (`login_holder`), the current card's when
//! that is not known, or the global proxy when the card has none; when the
//! card's proxy cannot be reached it is refused rather than opened directly.
//! A tunnel to any other host takes the route it would take with no account
//! proxy: the global proxy, else directly.

use std::sync::Arc;

use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;

use super::hyper_client::ProxyStream;
use super::login_holder::{self, Client, ProcessKey};
use super::outbound_route::OutboundRoute;
use crate::app_config::AppType;
use crate::database::Database;

const MAX_HEAD: usize = 8192;

/// Anthropic's domains, each with all its subdomains: the domains Claude Code
/// itself treats as Anthropic's own. They carry its API, MCP proxy, sign-in and
/// renewals, updates, connectors (`*.mcp.claude.com`), its bridge
/// (`bridge.claudeusercontent.com`) and its MCP sandbox
/// (`sandbox.claudemcpcontent.com`).
const CLAUDE_DOMAINS: [&str; 12] = [
    "anthropic.com",
    "claude.ai",
    "claude.com",
    "claudeusercontent.com",
    "claudemcpcontent.com",
    "clau.de",
    "claude.app",
    "claude.dev",
    "claude.site",
    "claude-staging.ai",
    "anthropic.dev",
    "ant.dev",
];

/// Hosts outside Anthropic's domains that Claude Code calls for Anthropic: its
/// Datadog log intake and error tracking, and Anthropic's bucket holding its
/// plugin catalog (`storage.googleapis.com/claude-code-dist-…`). A tunnel shows
/// only the host, so other traffic to these hosts takes the card's route too.
const CLAUDE_HOSTS: [&str; 3] = [
    "http-intake.logs.us5.datadoghq.com",
    "browser-intake-us5-datadoghq.com",
    "storage.googleapis.com",
];

/// Whether a tunnel to `host` takes the current Claude account's route.
fn is_claude_host(host: &str) -> bool {
    let host = host.trim_end_matches('.').to_ascii_lowercase();
    CLAUDE_HOSTS.contains(&host.as_str())
        || CLAUDE_DOMAINS.iter().any(|domain| {
            host == *domain
                || host
                    .strip_suffix(domain)
                    .is_some_and(|rest| rest.ends_with('.'))
        })
}

/// The route a tunnel to `host` from `process` takes: a Claude host takes the
/// route of the card whose login the process holds, else the current card's;
/// any other host the one it would take with no account proxy. Also names the
/// card whose route it is when that is not the current card.
async fn route_for(
    db: &Arc<Database>,
    host: &str,
    process: Option<ProcessKey>,
) -> Result<(OutboundRoute, Option<String>), String> {
    if is_claude_host(host) {
        claude_route(db, process).await
    } else {
        crate::proxy::http_client::resolve_route(None).map(|route| (route, None))
    }
}

/// Whether the first bytes of a connection open a `CONNECT` request.
pub fn is_connect(peeked: &[u8]) -> bool {
    peeked.starts_with(b"CONNECT ")
}

pub async fn serve(mut client: TcpStream, db: Arc<Database>, opener: Arc<Client>) {
    let (target, leftover) = match read_target(&mut client).await {
        Ok(v) => v,
        Err(e) => {
            log::debug!("[connect_tunnel] bad request: {e}");
            let _ = client.write_all(b"HTTP/1.1 400 Bad Request\r\n\r\n").await;
            return;
        }
    };
    let host = target_host(&target).to_string();
    // Only a tunnel to a Claude host needs the process that opened it.
    let process = if is_claude_host(&host) {
        opener.process().await
    } else {
        None
    };
    // A process seen to hold another card's login from here on has this
    // tunnel checked at once, before it sends that login through it.
    let mut holders = login_holder::watch_changes();
    let (route, held) = match route_for(&db, &host, process).await {
        Ok(route) => route,
        Err(e) => {
            log::warn!("[connect_tunnel] outbound route refused: {e}");
            let _ = client.write_all(b"HTTP/1.1 502 Bad Gateway\r\n\r\n").await;
            return;
        }
    };
    let label = crate::proxy::http_client::mask_url(&route.cache_key());

    let mut upstream =
        match tokio::time::timeout(std::time::Duration::from_secs(30), open(&target, &route))
            .await
            .unwrap_or_else(|_| Err("outbound connection timed out".into()))
        {
            Ok(s) => s,
            Err(e) => {
                log::warn!("[connect_tunnel] {target} via {label} failed: {e}");
                let _ = client.write_all(b"HTTP/1.1 502 Bad Gateway\r\n\r\n").await;
                return;
            }
        };
    match (&held, process) {
        (Some(card), Some(process)) => log::info!(
            "[connect_tunnel] {target} via {label}: {process} holds the login of card {card}, not the current card's"
        ),
        _ => log::info!("[connect_tunnel] {target} via {label}"),
    }

    if client
        .write_all(b"HTTP/1.1 200 Connection Established\r\n\r\n")
        .await
        .is_err()
    {
        return;
    }
    if !leftover.is_empty() && upstream.write_all(&leftover).await.is_err() {
        return;
    }
    let opened_route = route.cache_key();
    let transfer = tokio::io::copy_bidirectional(&mut client, &mut upstream);
    tokio::pin!(transfer);
    let mut check = tokio::time::interval(std::time::Duration::from_secs(3));
    check.tick().await;
    loop {
        tokio::select! {
            _ = &mut transfer => break,
            _ = check.tick() => {}
            _ = holders.changed() => {}
        }
        if !route_for(&db, &host, process)
            .await
            .is_ok_and(|(route, _)| route.cache_key() == opened_route)
        {
            log::info!(
                "[connect_tunnel] {target}: outbound route changed or unavailable; closing tunnel"
            );
            break;
        }
    }
}

/// The route of the Claude card whose login `process` holds, else of the
/// current card: its own proxy when it has one, otherwise the global proxy,
/// otherwise none. Names the held card when it is not the current one.
async fn claude_route(
    db: &Arc<Database>,
    process: Option<ProcessKey>,
) -> Result<(OutboundRoute, Option<String>), String> {
    let current = crate::settings::get_effective_current_provider(db, &AppType::Claude)
        .map_err(|e| e.to_string())?;
    let held = process
        .and_then(|process| login_holder::held_card(db, process))
        .filter(|card| current.as_ref() != Some(card))
        .and_then(|card| db.get_provider_by_id(&card, "claude").ok().flatten());
    let held_id = held.as_ref().map(|card| card.id.clone());
    let provider = match (held, current) {
        (Some(card), _) => Some(card),
        (None, Some(id)) => db
            .get_provider_by_id(&id, "claude")
            .map_err(|e| e.to_string())?,
        (None, None) => None,
    };
    let config = provider
        .as_ref()
        .and_then(|p| p.meta.as_ref())
        .and_then(|m| m.proxy_config.as_ref());
    if let Some(provider) = &provider {
        // This only schedules the background observation, including sign-in
        // traffic from clients that have not made a model request yet.
        let _ = super::account_pool::ensure_exit_allowed(
            db,
            provider,
            super::claude_pool::EXIT_TRACE_URL,
        )
        .await;
    }
    crate::proxy::http_client::resolve_route(config).map(|route| (route, held_id))
}

/// Reads the request head and returns `host:port` plus any bytes after it.
async fn read_target(client: &mut TcpStream) -> Result<(String, Vec<u8>), String> {
    let mut buf = Vec::with_capacity(1024);
    let mut chunk = [0u8; 1024];
    let end = loop {
        if let Some(i) = find_head_end(&buf) {
            break i;
        }
        if buf.len() > MAX_HEAD {
            return Err("request head too long".into());
        }
        let n = client.read(&mut chunk).await.map_err(|e| e.to_string())?;
        if n == 0 {
            return Err("closed before the request head ended".into());
        }
        buf.extend_from_slice(&chunk[..n]);
    };
    let head = String::from_utf8_lossy(&buf[..end]);
    let line = head.lines().next().unwrap_or_default();
    let mut parts = line.split_whitespace();
    let (Some("CONNECT"), Some(target)) = (parts.next(), parts.next()) else {
        return Err(format!("not a CONNECT request: {line}"));
    };
    if !target.contains(':') {
        return Err(format!("target without a port: {target}"));
    }
    Ok((target.to_string(), buf[end..].to_vec()))
}

fn find_head_end(buf: &[u8]) -> Option<usize> {
    buf.windows(4).position(|w| w == b"\r\n\r\n").map(|i| i + 4)
}

/// The host of a `host:port` target, without the brackets of an IPv6 address.
fn target_host(target: &str) -> &str {
    let host = target.rsplit_once(':').map_or(target, |(host, _)| host);
    host.trim_start_matches('[').trim_end_matches(']')
}

async fn open(target: &str, route: &OutboundRoute) -> Result<ProxyStream, String> {
    let (_, target_port) = target.rsplit_once(':').ok_or("target without a port")?;
    let target_host = target_host(target);
    let target_port = target_port.parse::<u16>().map_err(|_| "bad target port")?;
    let OutboundRoute::Proxy(route) = route else {
        return super::outbound_route::connect_direct(target_host, target_port, route)
            .await
            .map(ProxyStream::Tcp);
    };
    let url = url::Url::parse(route).map_err(|e| format!("bad proxy address: {e}"))?;
    let host = url.host_str().ok_or("proxy address without a host")?;
    let port = url
        .port_or_known_default()
        .ok_or("proxy address without a port")?;
    let decode = |s: &str| {
        percent_encoding::percent_decode_str(s)
            .decode_utf8_lossy()
            .into_owned()
    };
    let user = decode(url.username());
    let pass = url.password().map(decode).unwrap_or_default();
    if matches!(url.scheme(), "http" | "https") {
        return super::hyper_client::connect_via_proxy(route, target_host, target_port)
            .await
            .map_err(|e| e.to_string());
    }
    let mut stream = TcpStream::connect((host, port))
        .await
        .map_err(|e| format!("proxy unreachable: {e}"))?;
    match url.scheme() {
        "socks5" | "socks5h" => socks5_connect(&mut stream, target, &user, &pass).await?,
        other => return Err(format!("unsupported proxy type {other}")),
    }
    Ok(ProxyStream::Tcp(stream))
}

/// SOCKS5 (RFC 1928) with username/password auth (RFC 1929); the target name
/// is resolved by the proxy.
async fn socks5_connect(
    stream: &mut TcpStream,
    target: &str,
    user: &str,
    pass: &str,
) -> Result<(), String> {
    let (host, port) = target.rsplit_once(':').ok_or("target without a port")?;
    let host = host.trim_start_matches('[').trim_end_matches(']');
    let port: u16 = port.parse().map_err(|_| "bad target port")?;
    let io = |e: std::io::Error| e.to_string();

    let with_auth = !user.is_empty();
    let methods: &[u8] = if with_auth { &[0x00, 0x02] } else { &[0x00] };
    let mut hello = vec![0x05, methods.len() as u8];
    hello.extend_from_slice(methods);
    stream.write_all(&hello).await.map_err(io)?;
    let mut reply = [0u8; 2];
    stream.read_exact(&mut reply).await.map_err(io)?;
    match reply {
        [0x05, 0x00] => {}
        [0x05, 0x02] if with_auth => {
            if user.len() > 255 || pass.len() > 255 {
                return Err("SOCKS credentials too long".into());
            }
            let mut auth = vec![0x01, user.len() as u8];
            auth.extend_from_slice(user.as_bytes());
            auth.push(pass.len() as u8);
            auth.extend_from_slice(pass.as_bytes());
            stream.write_all(&auth).await.map_err(io)?;
            let mut status = [0u8; 2];
            stream.read_exact(&mut status).await.map_err(io)?;
            if status[1] != 0x00 {
                return Err("SOCKS proxy rejected the credentials".into());
            }
        }
        _ => {
            return Err(format!(
                "SOCKS proxy refused the methods offered: {reply:?}"
            ))
        }
    }

    if host.len() > 255 {
        return Err("target host too long".into());
    }
    let mut req = vec![0x05, 0x01, 0x00, 0x03, host.len() as u8];
    req.extend_from_slice(host.as_bytes());
    req.extend_from_slice(&port.to_be_bytes());
    stream.write_all(&req).await.map_err(io)?;

    let mut head = [0u8; 4];
    stream.read_exact(&mut head).await.map_err(io)?;
    if head[1] != 0x00 {
        return Err(format!("SOCKS proxy could not connect (code {})", head[1]));
    }
    let addr_len = match head[3] {
        0x01 => 4,
        0x04 => 16,
        0x03 => {
            let mut len = [0u8; 1];
            stream.read_exact(&mut len).await.map_err(io)?;
            len[0] as usize
        }
        other => return Err(format!("SOCKS reply with unknown address type {other}")),
    };
    let mut rest = vec![0u8; addr_len + 2];
    stream.read_exact(&mut rest).await.map_err(io)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn recognises_a_connect_request() {
        assert!(is_connect(b"CONNECT platform.claude.com:443 HTTP/1.1\r\n"));
        assert!(!is_connect(b"POST /v1/messages HTTP/1.1\r\n"));
    }

    #[test]
    fn finds_the_end_of_the_head() {
        assert_eq!(find_head_end(b"CONNECT a:1 HTTP/1.1\r\n\r\nxy"), Some(24));
        assert_eq!(find_head_end(b"CONNECT a:1 HTTP/1.1\r\n"), None);
    }

    #[test]
    fn takes_the_host_of_a_target() {
        assert_eq!(target_host("api.anthropic.com:443"), "api.anthropic.com");
        assert_eq!(target_host("[::1]:443"), "::1");
    }

    #[test]
    fn claude_hosts_are_anthropics_domains_and_claude_codes_own_hosts() {
        for host in [
            // Every Claude host tunnelled in switchy.log and switchy.prev.log.
            "api.anthropic.com",
            "mcp-proxy.anthropic.com",
            "downloads.claude.ai",
            "platform.claude.com",
            "http-intake.logs.us5.datadoghq.com",
            // Claude hosts the logs have not shown yet.
            "anthropic.com",
            "claude.ai",
            "claude.com",
            "statsig.anthropic.com",
            "microsoft365.mcp.claude.com",
            "bridge.claudeusercontent.com",
            "sandbox.claudemcpcontent.com",
            "browser-intake-us5-datadoghq.com",
            "storage.googleapis.com",
            "clau.de",
            "API.Anthropic.COM.",
        ] {
            assert!(is_claude_host(host), "{host} should take the card's route");
        }
        for host in [
            // Agents' traffic tunnelled in the same logs.
            "github.com",
            "raw.githubusercontent.com",
            "registry.npmjs.org",
            "pypi.org",
            "console.vast.ai",
            "api.definite.app",
            "agentboard.cc",
            "mcp.figma.com",
            "huggingface.co",
            "ip.net.coffee",
            "scamalytics.com",
            "proxycheck.io",
            "ipinfo.io",
            "api.ip2location.io",
            "chatgpt.com",
            "api.openai.com",
            "www.googleapis.com",
            "oauth2.googleapis.com",
            "192.168.160.154",
            // Look-alikes.
            "notanthropic.com",
            "myclaude.ai",
            "anthropic.com.example.net",
            "claude.ai.example.com",
            "api.datadoghq.com",
            "http-intake.logs.datadoghq.com",
            "googleapis.com",
            "",
        ] {
            assert!(!is_claude_host(host), "{host} should take the normal route");
        }
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn only_claude_hosts_take_the_card_proxy() {
        use crate::provider::{Provider, ProviderMeta, ProviderProxyConfig};
        let home = tempfile::TempDir::new().expect("temp home");
        let previous_home = std::env::var_os(crate::paths::ENV_TEST_HOME);
        std::env::set_var(crate::paths::ENV_TEST_HOME, home.path());
        crate::settings::reload_settings().expect("reload settings");

        let db = Arc::new(Database::memory().expect("db"));
        let config = ProviderProxyConfig {
            enabled: true,
            proxy_type: Some("socks5".into()),
            proxy_host: Some("192.0.2.10".into()),
            proxy_port: Some(1080),
            proxy_username: None,
            proxy_password: None,
        };
        let card_route = crate::proxy::http_client::effective_proxy_url(Some(&config))
            .expect("card proxy")
            .expect("card proxy set");
        let mut card = Provider::with_id(
            "tunnel-card".into(),
            "C".into(),
            serde_json::json!({ "env": {} }),
            None,
        );
        card.meta = Some(ProviderMeta {
            proxy_config: Some(config),
            ..Default::default()
        });
        db.save_provider("claude", &card).expect("save card");
        db.set_current_provider("claude", "tunnel-card")
            .expect("set current card");

        for host in [
            "api.anthropic.com",
            "platform.claude.com",
            "downloads.claude.ai",
            "mcp-proxy.anthropic.com",
            "http-intake.logs.us5.datadoghq.com",
        ] {
            let (route, _) = route_for(&db, host, None).await.expect("card route");
            assert_eq!(route.cache_key(), card_route, "{host}");
        }
        let normal = crate::proxy::http_client::resolve_route(None)
            .map(|route| route.cache_key())
            .ok();
        for host in [
            "github.com",
            "registry.npmjs.org",
            "ipinfo.io",
            "192.168.160.154",
        ] {
            let route = route_for(&db, host, None)
                .await
                .map(|(route, _)| route.cache_key())
                .ok();
            assert_ne!(route.as_deref(), Some(card_route.as_str()), "{host}");
            assert_eq!(route, normal, "{host}");
        }

        match previous_home {
            Some(value) => std::env::set_var(crate::paths::ENV_TEST_HOME, value),
            None => std::env::remove_var(crate::paths::ENV_TEST_HOME),
        }
        crate::settings::reload_settings().expect("reload settings");
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn a_tunnel_takes_the_route_of_the_card_whose_login_its_process_holds() {
        use crate::provider::{
            CapturedClaudeAccountMeta, Provider, ProviderMeta, ProviderProxyConfig,
        };
        let home = tempfile::TempDir::new().expect("temp home");
        let previous_home = std::env::var_os(crate::paths::ENV_TEST_HOME);
        std::env::set_var(crate::paths::ENV_TEST_HOME, home.path());
        crate::settings::reload_settings().expect("reload settings");
        login_holder::forget_all();

        let db = Arc::new(Database::memory().expect("db"));
        let later = chrono::Utc::now().timestamp_millis() + 8 * 60 * 60 * 1000;
        let mut routes = std::collections::HashMap::new();
        for (id, port) in [("card-x", 1081u16), ("card-y", 1082u16)] {
            let config = ProviderProxyConfig {
                enabled: true,
                proxy_type: Some("socks5".into()),
                proxy_host: Some("192.0.2.10".into()),
                proxy_port: Some(port),
                proxy_username: None,
                proxy_password: None,
            };
            routes.insert(
                id,
                crate::proxy::http_client::effective_proxy_url(Some(&config))
                    .expect("card proxy")
                    .expect("card proxy set"),
            );
            let mut card =
                Provider::with_id(id.into(), id.into(), serde_json::json!({ "env": {} }), None);
            card.category = Some("official".into());
            card.meta = Some(ProviderMeta {
                proxy_config: Some(config),
                captured_claude_account: Some(CapturedClaudeAccountMeta {
                    account_uuid: format!("uuid-{id}"),
                    email_address: format!("{id}@example.invalid"),
                    captured_at: 1,
                }),
                ..Default::default()
            });
            db.save_provider("claude", &card).expect("save card");
            let path = crate::services::claude_account::paths::snapshot_credentials_path(id);
            std::fs::create_dir_all(path.parent().unwrap()).expect("snapshot dir");
            let login = serde_json::json!({ "claudeAiOauth": {
                "accessToken": format!("sk-ant-oat01-{id}"), "refreshToken": "r", "expiresAt": later } });
            std::fs::write(path, login.to_string()).expect("store login");
        }
        // The switch has made Y current; the session still holds X's login.
        db.set_current_provider("claude", "card-y")
            .expect("set current card");
        let session = ProcessKey {
            pid: 9001,
            started_ms: 1,
            claude_code: true,
            in_wsl: false,
        };
        login_holder::note_login_for_test(&db, session, "sk-ant-oat01-card-x");

        for host in ["api.anthropic.com", "platform.claude.com"] {
            let (route, held) = route_for(&db, host, Some(session)).await.expect("route");
            assert_eq!(route.cache_key(), routes["card-x"], "{host}");
            assert_eq!(held.as_deref(), Some("card-x"));
        }
        // Other hosts, and a process whose login is not known, are as before.
        let (route, held) = route_for(&db, "github.com", Some(session))
            .await
            .expect("route");
        assert_ne!(route.cache_key(), routes["card-x"]);
        assert_eq!(held, None);
        let stranger = ProcessKey {
            pid: 9002,
            started_ms: 1,
            claude_code: true,
            in_wsl: false,
        };
        let (route, held) = route_for(&db, "api.anthropic.com", Some(stranger))
            .await
            .expect("route");
        assert_eq!(route.cache_key(), routes["card-y"]);
        assert_eq!(held, None);
        let (route, _) = route_for(&db, "api.anthropic.com", None)
            .await
            .expect("route");
        assert_eq!(route.cache_key(), routes["card-y"]);

        // Its next model request carries Y's login: its tunnels follow.
        let changes = login_holder::watch_changes();
        login_holder::note_login_for_test(&db, session, "sk-ant-oat01-card-y");
        assert!(changes.has_changed().unwrap());
        let (route, held) = route_for(&db, "api.anthropic.com", Some(session))
            .await
            .expect("route");
        assert_eq!(route.cache_key(), routes["card-y"]);
        assert_eq!(held, None);

        login_holder::forget_all();
        match previous_home {
            Some(value) => std::env::set_var(crate::paths::ENV_TEST_HOME, value),
            None => std::env::remove_var(crate::paths::ENV_TEST_HOME),
        }
        crate::settings::reload_settings().expect("reload settings");
    }

    #[tokio::test]
    async fn failed_connect_proxy_cannot_open_a_direct_tunnel() {
        let target = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let target_addr = target.local_addr().unwrap().to_string();
        let dead = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let dead_addr = dead.local_addr().unwrap();
        drop(dead);
        for scheme in ["http", "socks5"] {
            assert!(open(
                &target_addr,
                &OutboundRoute::Proxy(format!("{scheme}://{dead_addr}"))
            )
            .await
            .is_err());
        }
        assert!(
            tokio::time::timeout(std::time::Duration::from_millis(80), target.accept())
                .await
                .is_err()
        );
    }
}
