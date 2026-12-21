//! The daemon's outbound relay socket (`docs/M5-INTERFACES.md` §3.1, §3.3): one persistent
//! WebSocket to `relay.url` + `/v1/daemon`, registered with the daemon's Ed25519 key and the
//! registration token, kept alive with WebSocket pings (10 s, dead after 25 s), replaced
//! make-before-break on the relay's hourly `goaway` (and on our own 58-minute timer), and
//! reconnected with jittered backoff (1 s → 30 s; a `duplicate` refusal retries every
//! 30 s ± 20 %). Every client the relay splices in becomes a [`super::splice`] conn.

use std::collections::HashMap;
use std::sync::Arc;
use std::time::{Duration, Instant};

use data_encoding::BASE64URL_NOPAD;
use futures::{SinkExt, StreamExt};
use parking_lot::Mutex;
use tandem_proto::relay::{
    DAEMON_DEAD_AFTER_MS, DAEMON_PATH, DAEMON_PING_MS, DUPLICATE_RETRY_MS, DaemonCtl, GoawayKind,
    OpenInfo, RegisterRefusal, RelayToDaemon, SELF_RECONNECT_MS, SUBPROTOCOL, SpliceClose,
    SpliceFrame, SpliceKind, canonical_host, register_message,
};
use tandem_proto::{RelayLinkState, RelayStatus, ShellChange};
use tokio::sync::{mpsc, watch};
use tokio_tungstenite::tungstenite::Message;
use tokio_tungstenite::tungstenite::client::IntoClientRequest;

use super::DaemonIdentity;
use super::splice::{self, Conns, Out};
use crate::daemon::Daemon;

/// Environment override for the registration token (headless hosts, tests). Otherwise the
/// daemon's secret store holds it under [`TOKEN_SECRET_KEY`].
pub const TOKEN_ENV: &str = "TANDEM_RELAY_TOKEN";
/// Secret store key of the registration token (M5 §3.1; set with `mcp.secret_set`).
pub const TOKEN_SECRET_KEY: &str = "relay.registration_token";
/// How often the link re-reads `relay.enabled` and `relay.url` (settings only: the token is
/// read from the secret store once per connection attempt, not on every poll).
const CONFIG_POLL: Duration = Duration::from_secs(2);
/// How often an enabled link without a registration token looks for one again (each look is
/// a Keychain / Secret Service read).
const TOKEN_POLL: Duration = Duration::from_secs(15);
/// Time the relay has to send its challenge, and then its verdict.
const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(10);
const BACKOFF_MIN: Duration = Duration::from_secs(1);
const BACKOFF_MAX: Duration = Duration::from_secs(30);
/// A registered socket that lasted at least this long counts as healthy when it ends.
const MIN_HEALTHY: Duration = Duration::from_secs(5);

/// Timers, shrinkable for tests (`TANDEM_RELAY_TEST_*`, like the relay's own).
#[derive(Debug, Clone)]
pub struct Timers {
    pub ping: Duration,
    pub dead_after: Duration,
    pub self_reconnect: Duration,
    pub duplicate_retry: Duration,
}

impl Timers {
    pub fn from_env() -> Self {
        let ms = |k: &str, d: u64| {
            Duration::from_millis(
                std::env::var(k)
                    .ok()
                    .and_then(|v| v.parse().ok())
                    .unwrap_or(d),
            )
        };
        Self {
            ping: ms("TANDEM_RELAY_TEST_PING_MS", DAEMON_PING_MS),
            dead_after: ms("TANDEM_RELAY_TEST_DEAD_AFTER_MS", DAEMON_DEAD_AFTER_MS),
            self_reconnect: ms("TANDEM_RELAY_TEST_SELF_RECONNECT_MS", SELF_RECONNECT_MS),
            duplicate_retry: ms("TANDEM_RELAY_TEST_DUPLICATE_RETRY_MS", DUPLICATE_RETRY_MS),
        }
    }
}

/// What the link is doing, for `relay.status` and `ShellChange::Relay`.
pub struct RelayLink {
    daemon_id: String,
    status: watch::Sender<RelayStatus>,
    conns: Conns,
    /// A relay alert (another process registered this daemon's key). It stays in
    /// `last_error` across later state changes until the owner changes the relay settings
    /// or the daemon restarts, so it cannot vanish at the next hourly renewal.
    alert: Mutex<Option<&'static str>>,
    /// The registered socket's control writer (push requests, OAuth callback results) and what
    /// its `ready` offered; `None` while no socket is registered.
    ctl: Mutex<Option<Registered>>,
}

/// What the current registered socket offers.
#[derive(Clone)]
struct Registered {
    socket_id: u64,
    out: mpsc::UnboundedSender<Out>,
    push: bool,
    oauth_redirect: String,
}

impl std::fmt::Debug for RelayLink {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("RelayLink")
            .field("status", &*self.status.borrow())
            .finish_non_exhaustive()
    }
}

impl RelayLink {
    pub fn new(daemon_id: &str) -> Arc<Self> {
        Arc::new(Self {
            daemon_id: daemon_id.to_owned(),
            status: watch::Sender::new(RelayStatus {
                state: RelayLinkState::Off,
                url: None,
                daemon_id: daemon_id.to_owned(),
                clients: 0,
                last_error: None,
            }),
            conns: Conns::default(),
            alert: Mutex::new(None),
            ctl: Mutex::new(None),
        })
    }

    /// Sends a control message on the registered socket; false when none is registered (or,
    /// for a push, when the relay has no push configured).
    pub fn send_ctl(&self, msg: &DaemonCtl) -> bool {
        let Some(r) = self.ctl.lock().clone() else {
            return false;
        };
        if matches!(msg, DaemonCtl::Push(_)) && !r.push {
            return false;
        }
        let Ok(text) = serde_json::to_string(msg) else {
            return false;
        };
        r.out.send(Out::Text(text)).is_ok()
    }

    /// The relay's OAuth redirect (`ready.oauth_redirect`) while registered.
    pub fn oauth_redirect(&self) -> Option<String> {
        self.ctl
            .lock()
            .as_ref()
            .map(|r| r.oauth_redirect.clone())
            .filter(|u| !u.is_empty())
    }

    pub fn status(&self) -> RelayStatus {
        let mut s = self.status.borrow().clone();
        s.clients = self.conns.len() as u32;
        s
    }

    /// Records a relay alert and publishes it (see [`Self::alert`]).
    fn raise_alert(&self, daemon: &Daemon, alert: &'static str) {
        *self.alert.lock() = Some(alert);
        let (state, url) = {
            let s = self.status.borrow();
            (s.state, s.url.clone())
        };
        self.set(daemon, state, url.as_deref(), None);
    }

    fn clear_alert(&self) {
        *self.alert.lock() = None;
    }

    pub fn subscribe(&self) -> watch::Receiver<RelayStatus> {
        self.status.subscribe()
    }

    fn set(&self, daemon: &Daemon, state: RelayLinkState, url: Option<&str>, error: Option<&str>) {
        let alert = *self.alert.lock();
        let error = error.or(alert);
        let changed = self.status.send_if_modified(|s| {
            let next = RelayStatus {
                state,
                url: url.map(str::to_owned),
                daemon_id: self.daemon_id.clone(),
                clients: self.conns.len() as u32,
                last_error: error.map(str::to_owned),
            };
            if *s == next {
                false
            } else {
                *s = next;
                true
            }
        });
        if changed {
            tracing::info!(?state, error, "relay link");
            daemon.publish_shell(ShellChange::Relay {
                status: self.status(),
            });
        }
    }
}

/// The relay link configuration as read from settings and the secret store.
#[derive(Clone, PartialEq, Eq)]
pub struct LinkConfig {
    pub url: String,
    /// `canonical_host(url)`: what the registration signature and Noise prologue bind.
    pub host: String,
    pub token: String,
}

impl std::fmt::Debug for LinkConfig {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("LinkConfig")
            .field("url", &self.url)
            .field("host", &self.host)
            .finish_non_exhaustive()
    }
}

/// The relay settings: `(url, canonical host)`. `Ok(None)`: the link is off (`relay.enabled`
/// false or no `relay.url`); `Err`: misconfigured, with the `last_error` to show.
async fn read_settings(daemon: &Daemon) -> Result<Option<(String, String)>, &'static str> {
    let values = daemon
        .store()
        .settings(tandem_proto::SettingsScope::Daemon)
        .await
        .unwrap_or_default();
    let eff = crate::settings::resolve(&values, None);
    let enabled = eff
        .get("relay.enabled")
        .and_then(serde_json::Value::as_bool)
        .unwrap_or(false);
    let url = eff
        .get("relay.url")
        .and_then(serde_json::Value::as_str)
        .map(str::trim)
        .filter(|u| !u.is_empty());
    let (true, Some(url)) = (enabled, url) else {
        return Ok(None);
    };
    let lower = url.to_ascii_lowercase();
    let host = canonical_host(url).ok_or("relay_url_invalid")?;
    // The registration token goes to whatever host the URL names: plain `ws://` only to a
    // loopback relay (tests, local runs), `wss://` everywhere else.
    if !(lower.starts_with("wss://") || lower.starts_with("ws://") && is_loopback_host(&host)) {
        return Err("relay_url_scheme");
    }
    Ok(Some((url.trim_end_matches('/').to_owned(), host)))
}

/// `localhost`, `127.0.0.0/8` or `[::1]` (a canonical host, port stripped).
fn is_loopback_host(host: &str) -> bool {
    let name = match host.strip_prefix('[') {
        Some(v6) => v6.split(']').next().unwrap_or_default(),
        None => host.split(':').next().unwrap_or_default(),
    };
    name == "localhost"
        || name
            .parse::<std::net::IpAddr>()
            .is_ok_and(|ip| ip.is_loopback())
}

/// The full configuration: the settings plus the registration token (env, else the secret
/// store). Called once per connection attempt.
async fn read_config(daemon: &Daemon) -> Result<Option<LinkConfig>, &'static str> {
    let Some((url, host)) = read_settings(daemon).await? else {
        return Ok(None);
    };
    let token = match std::env::var(TOKEN_ENV) {
        Ok(t) if !t.is_empty() => t,
        _ => daemon
            .mcp()
            .secrets()
            .get_async(TOKEN_SECRET_KEY)
            .await
            .ok()
            .flatten()
            .filter(|t| !t.is_empty())
            .ok_or("no_registration_token")?,
    };
    Ok(Some(LinkConfig { url, host, token }))
}

/// Why one socket's session ended.
#[derive(Debug)]
enum Ended {
    /// Make-before-break: the old socket keeps serving its conns while we register anew.
    Goaway {
        reconnect_in: Duration,
    },
    /// Died or was closed: reconnect at once.
    Lost(String),
    Refused(RegisterRefusal),
    /// Could not connect or register (network, TLS, protocol, host mismatch).
    Failed(&'static str),
    ConfigChanged,
    Shutdown,
}

/// Runs the link for the daemon's lifetime.
pub async fn run(daemon: Daemon, identity: Arc<dyn DaemonIdentity>, link: Arc<RelayLink>) {
    let timers = Timers::from_env();
    let mut shutdown = daemon.shutdown_signal();
    let mut failures = 0u32;
    loop {
        if *shutdown.borrow() {
            return;
        }
        let cfg = match read_config(&daemon).await {
            Ok(Some(c)) => c,
            other => {
                let error = other.err();
                link.set(&daemon, RelayLinkState::Off, None, error);
                // Without a token, look again only every TOKEN_POLL (each look reads the
                // secret store) unless the settings change in the meantime.
                let before = read_settings(&daemon).await;
                let deadline = Instant::now()
                    + if error == Some("no_registration_token") {
                        TOKEN_POLL
                    } else {
                        CONFIG_POLL
                    };
                loop {
                    tokio::select! {
                        () = tokio::time::sleep(CONFIG_POLL) => {}
                        _ = shutdown.changed() => {}
                    }
                    if *shutdown.borrow()
                        || Instant::now() >= deadline
                        || read_settings(&daemon).await != before
                    {
                        break;
                    }
                }
                continue;
            }
        };
        link.set(&daemon, RelayLinkState::Connecting, Some(&cfg.url), None);
        let started = Instant::now();
        let ended = session(&daemon, &identity, &link, &cfg, &timers).await;
        tracing::debug!(?ended, "relay socket session ended");
        let wait = match ended {
            Ended::Shutdown => return,
            Ended::ConfigChanged => {
                // Changing the relay settings is the owner's acknowledgement of an alert.
                link.clear_alert();
                Duration::ZERO
            }
            Ended::Goaway { reconnect_in } => {
                failures = 0;
                reconnect_in
            }
            Ended::Lost(why) => {
                link.set(
                    &daemon,
                    RelayLinkState::Connecting,
                    Some(&cfg.url),
                    Some(&why),
                );
                // A socket that lived a while is replaced at once (backoff restarts at 1 s); one
                // that keeps dying right after registering backs off like a failure.
                if started.elapsed() >= MIN_HEALTHY {
                    failures = 0;
                    Duration::ZERO
                } else {
                    failures = failures.saturating_add(1);
                    backoff(failures)
                }
            }
            Ended::Refused(RegisterRefusal::Duplicate) => {
                link.set(
                    &daemon,
                    RelayLinkState::Refused,
                    Some(&cfg.url),
                    Some("duplicate"),
                );
                jitter(timers.duplicate_retry, 20)
            }
            Ended::Refused(reason) => {
                let error = match reason {
                    RegisterRefusal::BadSignature => "bad_signature",
                    RegisterRefusal::BadToken => "bad_token",
                    RegisterRefusal::Version => "version",
                    RegisterRefusal::RateLimited => "rate_limited",
                    RegisterRefusal::Duplicate => "duplicate",
                };
                link.set(
                    &daemon,
                    RelayLinkState::Refused,
                    Some(&cfg.url),
                    Some(error),
                );
                failures = failures.saturating_add(1);
                backoff(failures)
            }
            Ended::Failed(error) => {
                link.set(
                    &daemon,
                    RelayLinkState::Backoff,
                    Some(&cfg.url),
                    Some(error),
                );
                failures = failures.saturating_add(1);
                backoff(failures)
            }
        };
        if !wait.is_zero() {
            tokio::select! {
                () = tokio::time::sleep(wait) => {}
                _ = shutdown.changed() => {}
            }
        }
    }
}

/// One short line for the relay's static page (never more than 200 chars).
fn one_line(s: &str) -> String {
    let line: String = s
        .chars()
        .map(|c| if c.is_control() { ' ' } else { c })
        .take(200)
        .collect();
    line.trim().to_owned()
}

/// Jittered exponential backoff: 1 s doubling to 30 s, each ±25 %.
pub fn backoff(failures: u32) -> Duration {
    let base = BACKOFF_MIN
        .saturating_mul(1 << failures.saturating_sub(1).min(5))
        .min(BACKOFF_MAX);
    jitter(base, 25)
}

/// `base` ± `pct` %.
pub fn jitter(base: Duration, pct: u64) -> Duration {
    let ms = base.as_millis() as u64;
    let span = ms * pct / 100;
    if span == 0 {
        return base;
    }
    let r = random_u64() % (2 * span + 1);
    Duration::from_millis(ms - span + r)
}

pub(crate) fn random_u64() -> u64 {
    use std::io::Read;
    let mut b = [0u8; 8];
    if std::fs::File::open("/dev/urandom")
        .and_then(|mut f| f.read_exact(&mut b))
        .is_err()
    {
        let t = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |d| d.as_nanos() as u64);
        return t ^ u64::from(std::process::id()).rotate_left(32);
    }
    u64::from_le_bytes(b)
}

pub(crate) type Ws =
    tokio_tungstenite::WebSocketStream<tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>>;

/// Opens a relay WebSocket (`ws://` or `wss://` + `path`) with the relay subprotocol, on a TCP
/// socket tuned for bounded bytes in flight (`tandem_wire::pacing::tune_tcp`).
pub(crate) async fn open_ws(base: &str, path: &str) -> Result<Ws, &'static str> {
    let url = format!("{}{path}", base.trim_end_matches('/'));
    let mut req = url
        .as_str()
        .into_client_request()
        .map_err(|_| "relay_url_invalid")?;
    req.headers_mut().insert(
        "Sec-WebSocket-Protocol",
        SUBPROTOCOL.parse().map_err(|_| "relay_url_invalid")?,
    );
    let uri = req.uri().clone();
    let host = uri.host().ok_or("relay_url_invalid")?;
    let host = host.trim_start_matches('[').trim_end_matches(']');
    let tls = uri.scheme_str() == Some("wss");
    let port = uri.port_u16().unwrap_or(if tls { 443 } else { 80 });
    let tcp = tokio::time::timeout(
        HANDSHAKE_TIMEOUT,
        tokio::net::TcpStream::connect((host, port)),
    )
    .await
    .map_err(|_| "connect_timeout")?
    .map_err(|_| "connect_failed")?;
    // TCP_NOTSENT_LOWAT + TCP_NODELAY (M5-INTERFACES §1.4).
    let _ = tandem_wire::pacing::tune_tcp(&tcp);
    let (ws, resp) = tokio::time::timeout(
        HANDSHAKE_TIMEOUT,
        tokio_tungstenite::client_async_tls_with_config(req, tcp, None, None),
    )
    .await
    .map_err(|_| "handshake_timeout")?
    .map_err(|_| "websocket_failed")?;
    if resp
        .headers()
        .get("sec-websocket-protocol")
        .and_then(|v| v.to_str().ok())
        != Some(SUBPROTOCOL)
    {
        return Err("subprotocol");
    }
    Ok(ws)
}

async fn next_text(ws: &mut Ws) -> Option<String> {
    let deadline = tokio::time::Instant::now() + HANDSHAKE_TIMEOUT;
    loop {
        match tokio::time::timeout_at(deadline, ws.next()).await {
            Ok(Some(Ok(Message::Text(t)))) => return Some(t.as_str().to_owned()),
            Ok(Some(Ok(Message::Ping(_) | Message::Pong(_)))) => {}
            _ => return None,
        }
    }
}

/// Registers one socket and serves it. Returns when the link should move on; on `goaway` the
/// socket keeps serving its existing conns in the background until the relay closes it.
async fn session(
    daemon: &Daemon,
    identity: &Arc<dyn DaemonIdentity>,
    link: &Arc<RelayLink>,
    cfg: &LinkConfig,
    timers: &Timers,
) -> Ended {
    let mut ws = match open_ws(&cfg.url, DAEMON_PATH).await {
        Ok(ws) => ws,
        Err(e) => return Ended::Failed(e),
    };
    let Some(Ok(RelayToDaemon::Challenge {
        nonce, relay_host, ..
    })) = next_text(&mut ws).await.map(|t| serde_json::from_str(&t))
    else {
        return Ended::Failed("no_challenge");
    };
    if canonical_host(&relay_host).as_deref() != Some(cfg.host.as_str()) {
        let _ = ws.close(None).await;
        return Ended::Failed("relay_host_mismatch");
    }
    let Ok(nonce) = BASE64URL_NOPAD.decode(nonce.as_bytes()) else {
        return Ended::Failed("protocol");
    };
    if nonce.len() != 32 {
        return Ended::Failed("protocol");
    }
    let sig = identity.sign(&register_message(&cfg.host, &nonce));
    let register = DaemonCtl::Register {
        daemon_pub: BASE64URL_NOPAD.encode(&identity.ed25519_public()),
        sig: BASE64URL_NOPAD.encode(&sig),
        registration_token: cfg.token.clone(),
        version: env!("CARGO_PKG_VERSION").to_owned(),
    };
    let text = serde_json::to_string(&register).unwrap_or_default();
    if ws.send(Message::Text(text.into())).await.is_err() {
        return Ended::Failed("websocket_failed");
    }
    let offered = match next_text(&mut ws).await.map(|t| serde_json::from_str(&t)) {
        Some(Ok(RelayToDaemon::Ready {
            daemon_id,
            push,
            oauth_redirect,
            ..
        })) if daemon_id == identity.daemon_id() => (push, oauth_redirect),
        Some(Ok(RelayToDaemon::Ready { .. })) => return Ended::Failed("daemon_id_mismatch"),
        Some(Ok(RelayToDaemon::Refused { reason, .. })) => return Ended::Refused(reason),
        _ => return Ended::Failed("no_verdict"),
    };
    link.set(daemon, RelayLinkState::Online, Some(&cfg.url), None);

    let (events_tx, mut events) = mpsc::unbounded_channel::<Ended>();
    // `true` stops the socket. Dropping the sender does not: after a goaway the old socket
    // keeps serving its conns until the relay closes it.
    let (stop_tx, stop_rx) = watch::channel(false);
    let socket = Socket {
        daemon: daemon.clone(),
        identity: identity.clone(),
        link: link.clone(),
        host: cfg.host.clone(),
        timers: timers.clone(),
        offered,
    };
    tokio::spawn(socket.serve(ws, events_tx, stop_rx));

    let mut shutdown = daemon.shutdown_signal();
    let mut config_poll = tokio::time::interval(CONFIG_POLL);
    config_poll.tick().await;
    let self_reconnect = tokio::time::sleep(timers.self_reconnect);
    tokio::pin!(self_reconnect);
    loop {
        tokio::select! {
            ev = events.recv() => {
                return ev.unwrap_or_else(|| Ended::Lost("socket task ended".into()));
            }
            () = &mut self_reconnect => {
                // No goaway came in time (58 min): renew on our own. The relay does not know
                // this socket is draining, so a second registration would look like a
                // duplicate: close this one first, then register again at once.
                let _ = stop_tx.send(true);
                return Ended::Lost("self_reconnect".into());
            }
            _ = config_poll.tick() => {
                // Settings only; a token change shows up as a refusal (`bad_token`) at the
                // next registration, which re-reads it.
                if read_settings(daemon).await.ok().flatten() != Some((cfg.url.clone(), cfg.host.clone())) {
                    let _ = stop_tx.send(true);
                    return Ended::ConfigChanged;
                }
            }
            _ = shutdown.changed() => {
                if *shutdown.borrow() {
                    let _ = stop_tx.send(true);
                    return Ended::Shutdown;
                }
            }
        }
    }
}

/// One registered socket: reads splice frames and control messages, writes through `Out`.
struct Socket {
    daemon: Daemon,
    identity: Arc<dyn DaemonIdentity>,
    link: Arc<RelayLink>,
    host: String,
    timers: Timers,
    /// `ready.push` and `ready.oauth_redirect`.
    offered: (bool, String),
}

impl Socket {
    async fn serve(
        self,
        ws: Ws,
        events: mpsc::UnboundedSender<Ended>,
        mut stop: watch::Receiver<bool>,
    ) {
        let (mut sink, mut stream) = ws.split();
        let (out_tx, mut out_rx) = mpsc::unbounded_channel::<Out>();
        let writer = tokio::spawn(async move {
            while let Some(out) = out_rx.recv().await {
                let msg = match out {
                    Out::Frame(f) => match f.encode() {
                        Ok(b) => Message::Binary(b.into()),
                        Err(_) => continue,
                    },
                    Out::Text(t) => Message::Text(t.into()),
                    Out::Ping => Message::Ping(Default::default()),
                    Out::Close => {
                        let _ = sink.close().await;
                        return;
                    }
                };
                if sink.send(msg).await.is_err() {
                    return;
                }
            }
        });
        // Conns spliced over this socket (the link's map spans sockets: an old socket keeps
        // its conns while a new one registers).
        let mine: Arc<Mutex<HashMap<u32, ()>>> = Arc::default();
        let mut ping = tokio::time::interval(self.timers.ping);
        ping.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        ping.tick().await;
        let mut last_heard = Instant::now();
        let mut goaway_seen = false;
        let mut stop_dropped = false;
        let socket_id = splice::next_socket_id();
        // The newest registered socket takes the control messages (make-before-break: an old
        // socket draining after a goaway keeps only its conns).
        *self.link.ctl.lock() = Some(Registered {
            socket_id,
            out: out_tx.clone(),
            push: self.offered.0,
            oauth_redirect: self.offered.1.clone(),
        });
        let why = loop {
            tokio::select! {
                msg = stream.next() => {
                    let Some(Ok(msg)) = msg else { break "relay closed the socket".to_owned() };
                    last_heard = Instant::now();
                    match msg {
                        Message::Binary(b) => {
                            if let Err(e) = self.on_frame(socket_id, &b, &out_tx, &mine) {
                                break format!("protocol: {e}");
                            }
                        }
                        Message::Text(t) => match serde_json::from_str::<RelayToDaemon>(t.as_str()) {
                            Ok(RelayToDaemon::Goaway { reason, reconnect_in_ms }) => {
                                if !goaway_seen {
                                    goaway_seen = true;
                                    tracing::info!(?reason, reconnect_in_ms, "relay goaway");
                                    let reconnect_in = match reason {
                                        GoawayKind::Hourly | GoawayKind::Draining => {
                                            Duration::from_millis(u64::from(reconnect_in_ms))
                                        }
                                    };
                                    let _ = events.send(Ended::Goaway { reconnect_in });
                                }
                            }
                            Ok(RelayToDaemon::Alert { kind, .. }) => {
                                tracing::warn!(?kind, "relay alert: another process registered this daemon's key");
                                self.link.raise_alert(&self.daemon, "duplicate_registration");
                            }
                            Ok(RelayToDaemon::OauthCallback { id, query }) => {
                                // M5 §3.6: the browser's query string (opaque to the relay) goes
                                // to the MCP gateway, which matches `state` to a pending flow;
                                // PKCE keeps a code the relay saw useless.
                                let gw = self.daemon.mcp().clone();
                                let out = out_tx.clone();
                                tokio::spawn(async move {
                                    let (ok, message) = match gw.oauth_callback(&query).await {
                                        Ok(m) => (true, m),
                                        Err(m) => (false, m),
                                    };
                                    let reply = DaemonCtl::OauthCallbackResult {
                                        id,
                                        ok,
                                        message: Some(one_line(&message)),
                                    };
                                    let _ = out.send(Out::Text(
                                        serde_json::to_string(&reply).unwrap_or_default(),
                                    ));
                                });
                            }
                            Ok(RelayToDaemon::PushResult { id, ok, error }) => {
                                super::push::on_result(&self.daemon, id, ok, error);
                            }
                            Ok(RelayToDaemon::Challenge { .. } | RelayToDaemon::Ready { .. } | RelayToDaemon::Refused { .. })
                            | Err(_) => break "protocol: unexpected control message".to_owned(),
                        },
                        Message::Close(_) => break "relay closed the socket".to_owned(),
                        Message::Ping(_) | Message::Pong(_) | Message::Frame(_) => {}
                    }
                }
                _ = ping.tick() => {
                    if last_heard.elapsed() >= self.timers.dead_after {
                        break "relay socket dead".to_owned();
                    }
                    let _ = out_tx.send(Out::Ping);
                }
                r = stop.changed(), if !stop_dropped => match r {
                    Ok(()) if *stop.borrow() => break "stopped".to_owned(),
                    Ok(()) => {}
                    Err(_) => stop_dropped = true,
                },
            }
        };
        tracing::debug!(%why, "relay socket closed");
        {
            let mut ctl = self.link.ctl.lock();
            if ctl.as_ref().is_some_and(|r| r.socket_id == socket_id) {
                *ctl = None;
            }
        }
        // Every conn on this socket is gone; clients resume at L3 on a new one.
        let ids: Vec<u32> = mine.lock().drain().map(|(id, ())| id).collect();
        for id in ids {
            self.link.conns.remove(socket_id, id);
        }
        let _ = out_tx.send(Out::Close);
        drop(out_tx);
        let _ = tokio::time::timeout(Duration::from_secs(1), writer).await;
        if !goaway_seen {
            let _ = events.send(Ended::Lost(why));
        }
        self.link.touch(&self.daemon);
    }

    fn on_frame(
        &self,
        socket_id: u64,
        bytes: &[u8],
        out: &mpsc::UnboundedSender<Out>,
        mine: &Arc<Mutex<HashMap<u32, ()>>>,
    ) -> Result<(), &'static str> {
        let frame = SpliceFrame::decode(bytes).map_err(|_| "bad splice frame")?;
        let id = frame.conn_id;
        match frame.kind {
            SpliceKind::Open => {
                let Ok(info) = serde_json::from_slice::<OpenInfo>(&frame.payload) else {
                    splice::send_close(out, id, SpliceClose::Handshake, "bad open");
                    return Ok(());
                };
                let entry = self.link.conns.insert(socket_id, id, out.clone());
                mine.lock().insert(id, ());
                let conn = splice::Conn {
                    daemon: self.daemon.clone(),
                    identity: self.identity.clone(),
                    host: self.host.clone(),
                    conn_id: id,
                    socket_id,
                    info,
                    entry,
                    out: out.clone(),
                    conns: self.link.conns.clone(),
                    mine: mine.clone(),
                };
                let link = self.link.clone();
                let daemon = self.daemon.clone();
                link.touch(&daemon);
                tokio::spawn(async move {
                    conn.run().await;
                    link.touch(&daemon);
                });
            }
            SpliceKind::Data => {
                if let Err(e) = self.link.conns.data(socket_id, id, frame.payload) {
                    splice::send_close(out, id, SpliceClose::FlowControl, e);
                    self.link.conns.remove(socket_id, id);
                    mine.lock().remove(&id);
                }
            }
            SpliceKind::Window => {
                let n: [u8; 4] = frame
                    .payload
                    .as_slice()
                    .try_into()
                    .map_err(|_| "bad window")?;
                self.link.conns.window(socket_id, id, u32::from_be_bytes(n));
            }
            SpliceKind::Close => {
                self.link.conns.closed_by_relay(socket_id, id);
                mine.lock().remove(&id);
            }
        }
        Ok(())
    }
}

impl RelayLink {
    /// Re-publishes the status when the client count changed.
    fn touch(&self, daemon: &Daemon) {
        let n = self.conns.len() as u32;
        let changed = self.status.send_if_modified(|s| {
            if s.clients == n {
                false
            } else {
                s.clients = n;
                true
            }
        });
        if changed {
            daemon.publish_shell(ShellChange::Relay {
                status: self.status(),
            });
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn backoff_grows_to_thirty_seconds_with_jitter() {
        for f in 1..20 {
            let d = backoff(f);
            let base = Duration::from_secs(1 << (f - 1).min(5)).min(BACKOFF_MAX);
            assert!(
                d >= base.mul_f64(0.75) && d <= base.mul_f64(1.25),
                "{f}: {d:?}"
            );
        }
        let j = jitter(Duration::from_secs(30), 20);
        assert!(j >= Duration::from_secs(24) && j <= Duration::from_secs(36));
    }

    #[test]
    fn plain_ws_only_to_loopback() {
        for (host, want) in [
            ("127.0.0.1:8080", true),
            ("127.3.4.5", true),
            ("localhost:9", true),
            ("[::1]:443", true),
            ("relay.example", false),
            ("10.0.0.1:80", false),
            ("localhost.evil.example", false),
            ("[2001:db8::1]", false),
        ] {
            assert_eq!(is_loopback_host(host), want, "{host}");
        }
    }
}
