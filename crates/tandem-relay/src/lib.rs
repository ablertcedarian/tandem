//! tandem relay (SPEC §10.1, `docs/M5-INTERFACES.md` §3): one Cloud Run instance that
//!
//! - registers daemons (`GET /v1/daemon`) with an Ed25519 challenge signature plus a
//!   registration token from the owner's allowlist, refusing a second live registration of a
//!   `daemon_id` and alerting the first;
//! - splices clients (`GET /v1/connect?d=<daemon_id>`) holding a daemon-signed route grant to
//!   the daemon socket, Noise ciphertext only, with per-conn credit so one slow client never
//!   stalls the shared daemon socket;
//! - sends content-free APNs/FCM pushes for daemons, rate limited per daemon and device token;
//! - forwards OAuth redirects (`/v1/oauth/cb/<daemon_id>`) to the daemon;
//! - answers `GET /healthz`;
//! - sends `goaway` before Cloud Run's 60-minute WebSocket cut so both ends reconnect.
//!
//! Logs carry counts and latencies only, never grants, tokens or payloads.

pub mod client;
pub mod config;
pub mod daemon;
pub mod oauth;
pub mod push;
pub mod ratelimit;
pub mod state;

use std::net::{IpAddr, SocketAddr};
use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::time::Duration;

use axum::Router;
use axum::extract::ws::{Message, WebSocket, WebSocketUpgrade};
use axum::extract::{ConnectInfo, Path, Query, RawQuery, State};
use axum::http::{HeaderMap, StatusCode, header};
use axum::response::{IntoResponse, Response};
use axum::routing::get;
use futures::StreamExt;
use futures::stream::SplitStream;
use serde::Deserialize;
use tandem_proto::relay::{CONNECT_PATH, DAEMON_PATH, MAX_WS_MESSAGE, OAUTH_PATH, SUBPROTOCOL};
use tokio::net::TcpListener;

pub use config::Config;
pub use state::Relay;

pub const VERSION: &str = env!("CARGO_PKG_VERSION");

/// The HTTP surface.
pub fn router(relay: Arc<Relay>) -> Router {
    Router::new()
        .route(DAEMON_PATH, get(daemon_socket))
        .route(CONNECT_PATH, get(client_socket))
        .route(
            &format!("{OAUTH_PATH}/{{daemon_id}}"),
            get(oauth_get).post(oauth_post),
        )
        .route("/healthz", get(health))
        // Cloud Run's front end reserves paths ending in `z`, so `/healthz` answers only the
        // in-container probes; external checks use `/health`.
        .route("/health", get(health))
        .with_state(relay)
}

/// Serves until `shutdown` resolves, then drains: every socket gets `goaway{draining}` and the
/// process keeps splicing for `drain_grace` (or until every socket is gone).
pub async fn serve(
    listener: TcpListener,
    relay: Arc<Relay>,
    shutdown: impl std::future::Future<Output = ()> + Send + 'static,
) -> std::io::Result<()> {
    use axum::serve::ListenerExt;
    let listener = listener.tap_io(|tcp| {
        // TCP_NOTSENT_LOWAT + TCP_NODELAY on every relay socket (`M5-INTERFACES.md` §1.4).
        // Without NODELAY each small Noise message waits out the peer's delayed ACK (~40 ms per
        // hop, measured).
        let _ = tandem_wire::pacing::tune_tcp(tcp);
    });
    if relay.config.token_hashes_file.is_some() {
        let r = Arc::downgrade(&relay);
        let every = relay.config.timers.token_reload;
        tokio::spawn(async move {
            let mut tick = tokio::time::interval(every);
            tick.tick().await;
            loop {
                tick.tick().await;
                let Some(r) = r.upgrade() else { return };
                r.reload_tokens();
            }
        });
    }
    let app = router(relay.clone()).into_make_service_with_connect_info::<SocketAddr>();
    let server = axum::serve(listener, app);
    tokio::select! {
        r = server => r,
        () = shutdown => {
            tracing::info!(daemons = relay.daemon_count(), clients = relay.clients.load(Ordering::Relaxed), "draining");
            relay.begin_drain();
            let grace = relay.config.timers.drain_grace;
            let until = tokio::time::Instant::now() + grace;
            while tokio::time::Instant::now() < until
                && (relay.daemon_count() > 0 || relay.clients.load(Ordering::Relaxed) > 0)
            {
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
            Ok(())
        }
    }
}

fn client_ip(relay: &Relay, headers: &HeaderMap, peer: SocketAddr) -> IpAddr {
    if relay.config.trust_forwarded_for
        && let Some(ip) = headers
            .get("x-forwarded-for")
            .and_then(|v| v.to_str().ok())
            .and_then(|v| v.rsplit(',').next())
            .and_then(|v| v.trim().parse().ok())
    {
        return ip;
    }
    peer.ip()
}

fn offers_subprotocol(headers: &HeaderMap) -> bool {
    headers
        .get_all(header::SEC_WEBSOCKET_PROTOCOL)
        .iter()
        .filter_map(|v| v.to_str().ok())
        .flat_map(|v| v.split(','))
        .any(|p| p.trim() == SUBPROTOCOL)
}

fn upgrade(ws: WebSocketUpgrade) -> WebSocketUpgrade {
    ws.protocols([SUBPROTOCOL])
        .max_message_size(MAX_WS_MESSAGE)
        .max_frame_size(MAX_WS_MESSAGE)
}

async fn daemon_socket(
    State(relay): State<Arc<Relay>>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
    ws: WebSocketUpgrade,
) -> Response {
    if !offers_subprotocol(&headers) {
        return (StatusCode::BAD_REQUEST, "subprotocol").into_response();
    }
    let host = headers.get(header::HOST).and_then(|h| h.to_str().ok());
    let Some(relay_host) = relay.config.relay_host(host) else {
        return (StatusCode::BAD_REQUEST, "host").into_response();
    };
    let ip = client_ip(&relay, &headers, peer);
    upgrade(ws).on_upgrade(move |socket| daemon::run(relay, socket, ip, relay_host))
}

#[derive(Deserialize)]
struct ConnectQuery {
    d: String,
}

async fn client_socket(
    State(relay): State<Arc<Relay>>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    Query(q): Query<ConnectQuery>,
    headers: HeaderMap,
    ws: WebSocketUpgrade,
) -> Response {
    if !offers_subprotocol(&headers) {
        return (StatusCode::BAD_REQUEST, "subprotocol").into_response();
    }
    if q.d.is_empty() || q.d.len() > 64 {
        return (StatusCode::BAD_REQUEST, "d").into_response();
    }
    let ip = client_ip(&relay, &headers, peer);
    upgrade(ws).on_upgrade(move |socket| client::run(relay, socket, ip, q.d))
}

async fn oauth_get(
    State(relay): State<Arc<Relay>>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    Path(daemon_id): Path<String>,
    RawQuery(query): RawQuery,
    headers: HeaderMap,
) -> Response {
    if !relay
        .oauth_limiter
        .allow(&client_ip(&relay, &headers, peer))
    {
        return oauth::page(
            StatusCode::TOO_MANY_REQUESTS,
            "Sign-in failed",
            "Too many requests. Try again in a minute.",
        );
    }
    oauth::forward(relay, &daemon_id, query.unwrap_or_default()).await
}

/// `response_mode=form_post`: the form body is forwarded like a query string.
async fn oauth_post(
    State(relay): State<Arc<Relay>>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    Path(daemon_id): Path<String>,
    headers: HeaderMap,
    body: axum::body::Bytes,
) -> Response {
    if !relay
        .oauth_limiter
        .allow(&client_ip(&relay, &headers, peer))
    {
        return oauth::page(
            StatusCode::TOO_MANY_REQUESTS,
            "Sign-in failed",
            "Too many requests. Try again in a minute.",
        );
    }
    let form = headers
        .get(header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .is_some_and(|v| v.starts_with("application/x-www-form-urlencoded"));
    if !form || body.len() > oauth::MAX_QUERY {
        return oauth::page(
            StatusCode::BAD_REQUEST,
            "Sign-in failed",
            "Unexpected request.",
        );
    }
    let query = String::from_utf8_lossy(&body).into_owned();
    oauth::forward(relay, &daemon_id, query).await
}

async fn health(State(relay): State<Arc<Relay>>) -> Response {
    let draining = *relay.draining.borrow();
    let body = serde_json::json!({
        "ok": !draining,
        "version": VERSION,
        "daemons": relay.daemon_count(),
        "clients": relay.clients.load(Ordering::Relaxed),
        "push": relay.push.configured(),
    });
    let status = if draining {
        StatusCode::SERVICE_UNAVAILABLE
    } else {
        StatusCode::OK
    };
    (
        status,
        [
            (header::CACHE_CONTROL, "no-store"),
            (header::CONTENT_TYPE, "application/json"),
        ],
        body.to_string(),
    )
        .into_response()
}

/// `base` ± up to `jitter`, uniformly.
pub fn jittered(base: Duration, jitter: Duration) -> Duration {
    let j = u64::try_from(jitter.as_millis()).unwrap_or(u64::MAX);
    if j == 0 {
        return base;
    }
    let offset = rand::random_range(0..=2 * j);
    let base_ms = u64::try_from(base.as_millis()).unwrap_or(u64::MAX);
    Duration::from_millis(base_ms.saturating_add(offset).saturating_sub(j))
}

/// A random `reconnect_in_ms` hint in `[0, spread]`, so a fleet does not reconnect at once.
pub fn reconnect_hint(spread: Duration) -> u32 {
    let s = u32::try_from(spread.as_millis()).unwrap_or(u32::MAX);
    if s == 0 { 0 } else { rand::random_range(0..=s) }
}

/// The first text message within `limit` (pings are skipped); `None` on anything else.
pub(crate) async fn recv_text_within(
    stream: &mut SplitStream<WebSocket>,
    limit: Duration,
) -> Option<String> {
    let deadline = tokio::time::Instant::now() + limit;
    loop {
        match tokio::time::timeout_at(deadline, stream.next()).await {
            Ok(Some(Ok(Message::Text(t)))) => return Some(t.as_str().to_owned()),
            Ok(Some(Ok(Message::Ping(_) | Message::Pong(_)))) => {}
            _ => return None,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn jitter_stays_in_range() {
        for _ in 0..200 {
            let d = jittered(Duration::from_secs(100), Duration::from_secs(10));
            assert!(d >= Duration::from_secs(90) && d <= Duration::from_secs(110));
            assert!(reconnect_hint(Duration::from_secs(1)) <= 1000);
        }
        assert_eq!(
            jittered(Duration::from_secs(5), Duration::ZERO),
            Duration::from_secs(5)
        );
    }
}
