//! Direct connections (SPEC §10.1a, `docs/M5-INTERFACES.md` §15): remote devices reach the
//! daemon straight over the LAN or Tailscale, without the relay.
//!
//! Off by default (`network.direct.enabled`). When on, the daemon listens on the addresses
//! `network.direct.bind` names (`tailscale`, `lan`, or explicit addresses; never all
//! interfaces unless the owner lists `0.0.0.0` or `::`) at `network.direct.port`. L0 is a
//! WebSocket (binary messages), so WKWebView, browsers and native clients share it; L1 is the
//! same Noise_IKpsk2 responder and trust rules as a relay splice ([`crate::noise_accept`],
//! `Daemon::serve` with `trust::proof`). The client speaks the relay's client protocol to the
//! daemon itself: `GET /v1/connect?d=<daemon_id>` with subprotocol `tandem-relay.v1`, one
//! `open` with its route grant (which the daemon verifies against its own key and which names
//! the psk record), `opened`, then one Noise message per binary message. Prologue:
//! `prologue(daemon_id, "direct")` (`tandem_proto::relay::DIRECT_BINDING`), so one
//! enrollment works over every route.
//!
//! Routes: the supervisor here re-reads the settings and the machine's addresses every couple
//! of seconds (and `tailscale status --json` every 30 s, read-only) and keeps the list of
//! routes clients can use: one per bound address, the MagicDNS name when a Tailscale address
//! is bound, and the relay when `relay.url` is set. Links carry it (fragment only),
//! `Welcome.routes` and `network.status` advertise it.

pub mod listener;
pub mod net;
pub mod web;

use std::collections::{BTreeMap, HashMap};
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};
use std::sync::Arc;
use std::sync::atomic::{AtomicU32, Ordering};
use std::time::{Duration, Instant};

use parking_lot::Mutex;
use tandem_proto::relay::DIRECT_DEFAULT_PORT;
use tandem_proto::{
    DetectedAddr, NetworkStatus, RouteHint, RouteKind, RouteVia, SettingsScope, TailscaleInfo,
};

use crate::daemon::Daemon;

/// The route label `PeerInfo::Noise` peers of the direct listener carry (audit rows show it).
pub const DIRECT_ROUTE: &str = "direct";
/// How often the supervisor re-reads settings and interface addresses.
const TICK: Duration = Duration::from_secs(2);
/// How often it asks `tailscale status` (and at once when the addresses change).
const TAILSCALE_EVERY: Duration = Duration::from_secs(30);

/// One entry of `network.direct.bind`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum BindItem {
    /// Every Tailscale address of this machine.
    Tailscale,
    /// Every private LAN address.
    Lan,
    /// Exactly this address (`0.0.0.0`/`::` = all interfaces, only when listed).
    Addr(IpAddr),
}

/// Parses `network.direct.bind`: comma- or space-separated `tailscale`, `lan` or addresses.
pub fn parse_bind(s: &str) -> Result<Vec<BindItem>, String> {
    let mut out = Vec::new();
    for word in s.split([',', ' ', '\t']).filter(|w| !w.is_empty()) {
        let item = match word.to_ascii_lowercase().as_str() {
            "tailscale" => BindItem::Tailscale,
            "lan" => BindItem::Lan,
            w => BindItem::Addr(
                w.trim_start_matches('[')
                    .trim_end_matches(']')
                    .parse()
                    .map_err(|_| {
                        format!(
                            "network.direct.bind: {word:?} is not tailscale, lan or an IP address"
                        )
                    })?,
            ),
        };
        if !out.contains(&item) {
            out.push(item);
        }
    }
    if out.is_empty() {
        return Err("network.direct.bind is empty".into());
    }
    Ok(out)
}

/// Parses `network.direct.port` (`0` picks a free port, for tests).
pub fn parse_port(s: &str) -> Result<u16, String> {
    s.trim()
        .parse()
        .map_err(|_| format!("network.direct.port: {s:?} is not a port number"))
}

/// The listener's configuration (settings, or the `serve` override for development).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DirectConfig {
    pub enabled: bool,
    pub bind: Vec<BindItem>,
    pub port: u16,
    /// PEM certificate chain and key (e.g. the files `tailscale cert <name>` writes). With
    /// them the listener also accepts TLS on the same port and advertises `wss://` routes.
    pub tls: Option<(std::path::PathBuf, std::path::PathBuf)>,
}

impl Default for DirectConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            bind: vec![BindItem::Tailscale],
            port: DIRECT_DEFAULT_PORT,
            tls: None,
        }
    }
}

/// Reads the `network.direct.*` settings (and `relay.url`). Bad values give an error that
/// `network.status` shows; the listener then stays down.
async fn read_settings(daemon: &Daemon) -> (Result<DirectConfig, String>, Option<String>) {
    let settings = match daemon.store().settings(SettingsScope::Daemon).await {
        Ok(s) => s,
        Err(e) => return (Err(format!("settings: {e}")), None),
    };
    let text = |k: &str| {
        settings
            .get(k)
            .and_then(|v| v.as_str())
            .map(str::to_owned)
            .filter(|s| !s.trim().is_empty())
    };
    let relay = text("relay.url");
    let enabled = settings
        .get("network.direct.enabled")
        .and_then(|v| v.as_bool())
        .unwrap_or(false);
    let cfg = (|| {
        let d = DirectConfig::default();
        let bind = match text("network.direct.bind") {
            Some(b) => parse_bind(&b)?,
            None => d.bind,
        };
        let port = match text("network.direct.port") {
            Some(p) => parse_port(&p)?,
            None => d.port,
        };
        let tls = match (
            text("network.direct.tls_cert"),
            text("network.direct.tls_key"),
        ) {
            (Some(c), Some(k)) => Some((c.into(), k.into())),
            (None, None) => None,
            _ => return Err("set both network.direct.tls_cert and network.direct.tls_key".into()),
        };
        Ok(DirectConfig {
            enabled,
            bind,
            port,
            tls,
        })
    })();
    (cfg, relay)
}

/// What the supervisor knows, shared with the listeners, `Welcome` and `network.status`.
#[derive(Default)]
pub struct DirectState {
    status: Mutex<NetworkStatus>,
    relay_url: Mutex<Option<String>>,
    clients: AtomicU32,
    tls: Mutex<Option<tokio_rustls::TlsAcceptor>>,
    /// The last `tailscale status` answer and when it was asked (also while the listener
    /// is off, on demand from `network.status`, so Settings can show the MagicDNS name).
    tailscale: Mutex<(Option<net::TailscaleSelf>, Option<Instant>)>,
}

impl std::fmt::Debug for DirectState {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("DirectState")
            .field("status", &*self.status.lock())
            .finish_non_exhaustive()
    }
}

impl DirectState {
    fn direct_routes(&self) -> Vec<RouteHint> {
        self.status
            .lock()
            .routes
            .iter()
            .filter(|r| r.kind == RouteKind::Direct)
            .cloned()
            .collect()
    }

    pub(crate) fn tls(&self) -> Option<tokio_rustls::TlsAcceptor> {
        self.tls.lock().clone()
    }

    pub(crate) fn client_count(&self) -> &AtomicU32 {
        &self.clients
    }
}

fn registry() -> &'static Mutex<HashMap<String, Arc<DirectState>>> {
    static R: std::sync::OnceLock<Mutex<HashMap<String, Arc<DirectState>>>> =
        std::sync::OnceLock::new();
    R.get_or_init(Default::default)
}

fn state_of(daemon: &Daemon) -> Option<Arc<DirectState>> {
    registry().lock().get(&daemon.config().daemon_id).cloned()
}

/// The relay as a route.
pub fn relay_route(url: &str) -> RouteHint {
    RouteHint {
        kind: RouteKind::Relay,
        via: RouteVia::Relay,
        url: url.to_owned(),
    }
}

/// The daemon's direct routes right now (empty while the listener is off).
pub fn direct_routes(daemon: &Daemon) -> Vec<RouteHint> {
    state_of(daemon)
        .map(|s| s.direct_routes())
        .unwrap_or_default()
}

/// Every route, direct first, then the relay (`Welcome.routes`).
pub fn routes(daemon: &Daemon) -> Vec<RouteHint> {
    let Some(s) = state_of(daemon) else {
        return Vec::new();
    };
    let mut out = s.direct_routes();
    if let Some(url) = s.relay_url.lock().clone() {
        out.push(relay_route(&url));
    }
    out
}

/// `network.status`: the supervisor's view plus the machine's addresses as they are now and
/// what Tailscale says (asked at most every 30 s, read-only, also while the listener is off).
pub async fn status(daemon: &Daemon) -> NetworkStatus {
    let Some(s) = state_of(daemon) else {
        return NetworkStatus::default();
    };
    let stale = s
        .tailscale
        .lock()
        .1
        .is_none_or(|t| t.elapsed() >= TAILSCALE_EVERY);
    if stale {
        let ts = net::tailscale_self().await;
        *s.tailscale.lock() = (ts, Some(Instant::now()));
    }
    let ts = s.tailscale.lock().0.clone();
    let mut st = s.status.lock().clone();
    st.clients = s.clients.load(Ordering::Relaxed);
    if let Some(url) = s.relay_url.lock().clone() {
        st.routes.push(relay_route(&url));
    }
    st.detected = detected(&net::interface_addrs(), &st.listening, ts.as_ref());
    st.tailscale = ts.map(|t| TailscaleInfo {
        dns_name: t.dns_name,
        ips: t.ips.iter().map(ToString::to_string).collect(),
    });
    st
}

/// The addresses a remote device could use (LAN and Tailscale; loopback only when bound),
/// marking the ones the listener is bound to.
pub fn detected(
    addrs: &[net::IfAddr],
    listening: &[String],
    ts: Option<&net::TailscaleSelf>,
) -> Vec<DetectedAddr> {
    let bound_ips: Vec<IpAddr> = listening
        .iter()
        .filter_map(|l| l.parse::<SocketAddr>().ok())
        .map(|sa| sa.ip())
        .collect();
    let all = bound_ips.iter().any(IpAddr::is_unspecified);
    let mut out: Vec<DetectedAddr> = Vec::new();
    for a in addrs {
        let Some(via) = net::classify_iface(a, ts) else {
            continue;
        };
        let bound = bound_ips.contains(&a.ip) || (all && via != RouteVia::Loopback);
        if via == RouteVia::Loopback && !bound {
            continue;
        }
        if out.iter().any(|d| d.ip == a.ip.to_string()) {
            continue;
        }
        out.push(DetectedAddr {
            iface: a.name.clone(),
            ip: a.ip.to_string(),
            via,
            bound,
        });
    }
    // Tailscale's own list (userspace networking has no interface: shown, never bindable).
    for ip in ts.map(|t| t.ips.as_slice()).unwrap_or_default() {
        if !out.iter().any(|d| d.ip == ip.to_string()) {
            out.push(DetectedAddr {
                iface: "tailscale".into(),
                ip: ip.to_string(),
                via: RouteVia::Tailscale,
                bound: bound_ips.contains(ip),
            });
        }
    }
    // Anything listening that no interface lists by name (127.0.0.2 inside lo's 127/8).
    for ip in bound_ips.iter().filter(|ip| !ip.is_unspecified()) {
        if !out.iter().any(|d| d.ip == ip.to_string()) {
            out.push(DetectedAddr {
                iface: String::new(),
                ip: ip.to_string(),
                via: net::classify(*ip).unwrap_or(RouteVia::Manual),
                bound: true,
            });
        }
    }
    out.sort_by_key(|d| d.via.rank());
    out
}

/// Starts the supervisor (`serve.rs`, after the relay link). `dev` replaces the settings with
/// a fixed configuration (`serve --dev-ws` binds loopback for local tools and UI tests). A
/// daemon without identity keys (in-process tests) has no direct listener.
pub fn start(daemon: &Daemon, dev: Option<DirectConfig>) {
    if daemon.identity().is_none() {
        return;
    }
    let state = Arc::new(DirectState::default());
    registry()
        .lock()
        .insert(daemon.config().daemon_id.clone(), state.clone());
    tokio::spawn(supervise(daemon.clone(), state, dev));
}

/// A bound listener and the task accepting on it. Dropping it stops accepting and closes the
/// sessions accepted on it (`_unbound`: their `watch` receivers end).
struct Bound {
    local: SocketAddr,
    task: tokio::task::JoinHandle<()>,
    _unbound: tokio::sync::watch::Sender<()>,
}

impl Drop for Bound {
    fn drop(&mut self) {
        self.task.abort();
    }
}

/// The addresses to bind for `cfg` on a machine with `addrs`, given what `tailscale status`
/// said (`ts`). `tailscale` binds only this node's Tailscale addresses and `lan` only private
/// addresses of real interfaces ([`net::classify_iface`]): never a container or VM bridge,
/// never a carrier-grade-NAT address that merely looks like Tailscale.
pub fn wanted(
    cfg: &DirectConfig,
    addrs: &[net::IfAddr],
    ts: Option<&net::TailscaleSelf>,
) -> Vec<IpAddr> {
    let mut out: Vec<IpAddr> = Vec::new();
    let mut add = |ip: IpAddr| {
        if !out.contains(&ip) {
            out.push(ip);
        }
    };
    for item in &cfg.bind {
        match item {
            BindItem::Addr(ip) => add(*ip),
            BindItem::Tailscale | BindItem::Lan => {
                let want = if *item == BindItem::Tailscale {
                    RouteVia::Tailscale
                } else {
                    RouteVia::Lan
                };
                // Userspace-networking Tailscale has no interface: nothing to bind then.
                for a in addrs {
                    if net::classify_iface(a, ts) == Some(want) {
                        add(a.ip);
                    }
                }
            }
        }
    }
    out
}

fn ws_url(scheme: &str, host: &str, port: u16) -> String {
    if host.contains(':') {
        format!("{scheme}://[{host}]:{port}")
    } else {
        format!("{scheme}://{host}:{port}")
    }
}

/// Routes for the bound sockets: one per reachable address (an unspecified bind expands to
/// the machine's LAN and Tailscale addresses, judged with [`net::classify_iface`]), the
/// MagicDNS name when a Tailscale address is covered, a `wss://` twin of the MagicDNS name when
/// TLS is on (IP routes stay `ws://`: no certificate names an IP). Sorted by `RouteVia::rank`,
/// stable.
pub fn routes_for(
    bound: &[SocketAddr],
    addrs: &[net::IfAddr],
    ts: Option<&net::TailscaleSelf>,
    tls: bool,
) -> Vec<RouteHint> {
    let mut out: Vec<RouteHint> = Vec::new();
    let mut push = |via: RouteVia, url: String| {
        let r = RouteHint {
            kind: RouteKind::Direct,
            via,
            url,
        };
        if !out.contains(&r) {
            out.push(r);
        }
    };
    let mut tailscale_port = None;
    for sa in bound {
        let unspecified = sa.ip().is_unspecified();
        let candidates: Vec<(IpAddr, Option<RouteVia>)> = if unspecified {
            addrs
                .iter()
                .filter(|a| sa.is_ipv6() || a.ip.is_ipv4())
                .filter_map(|a| match net::classify_iface(a, ts) {
                    Some(RouteVia::Loopback) | None => None,
                    v => Some((a.ip, v)),
                })
                .collect()
        } else {
            let ip = sa.ip();
            // An address an interface carries is judged with it; anything else by range.
            let via = match addrs.iter().find(|a| a.ip == ip) {
                Some(a) => net::classify_iface(a, ts),
                None => net::classify(ip),
            };
            vec![(ip, via)]
        };
        for (ip, via) in candidates {
            let via = via.unwrap_or(RouteVia::Manual);
            if via == RouteVia::Tailscale {
                tailscale_port.get_or_insert(sa.port());
            }
            push(via, ws_url("ws", &ip.to_string(), sa.port()));
        }
    }
    if let (Some(port), Some(name)) = (tailscale_port, ts.and_then(|t| t.dns_name.as_deref())) {
        if tls {
            push(RouteVia::MagicDns, ws_url("wss", name, port));
        }
        push(RouteVia::MagicDns, ws_url("ws", name, port));
    }
    out.sort_by_key(|r| r.via.rank());
    out
}

/// Loads a PEM chain and key into an acceptor.
fn load_tls(
    cert: &std::path::Path,
    key: &std::path::Path,
) -> Result<tokio_rustls::TlsAcceptor, String> {
    use rustls_pki_types::pem::PemObject;
    use rustls_pki_types::{CertificateDer, PrivateKeyDer};
    let certs: Vec<CertificateDer<'static>> = CertificateDer::pem_file_iter(cert)
        .map_err(|e| format!("tls_cert {}: {e}", cert.display()))?
        .collect::<Result<_, _>>()
        .map_err(|e| format!("tls_cert {}: {e}", cert.display()))?;
    if certs.is_empty() {
        return Err(format!("tls_cert {}: no certificate", cert.display()));
    }
    let key =
        PrivateKeyDer::from_pem_file(key).map_err(|e| format!("tls_key {}: {e}", key.display()))?;
    // ring, like the rest of the workspace (aws-lc-rs needs a C toolchain for every target);
    // the Noise session inside carries the end-to-end security, TLS only satisfies browsers.
    #[allow(deprecated)]
    let provider = Arc::new(rustls::crypto::ring::default_provider());
    let config = rustls::ServerConfig::builder_with_provider(provider)
        .with_safe_default_protocol_versions()
        .map_err(|e| format!("tls: {e}"))?
        .with_no_client_auth()
        .with_single_cert(certs, key)
        .map_err(|e| format!("tls: {e}"))?;
    Ok(tokio_rustls::TlsAcceptor::from(Arc::new(config)))
}

fn mtime(p: &std::path::Path) -> Option<std::time::SystemTime> {
    std::fs::metadata(p).and_then(|m| m.modified()).ok()
}

async fn supervise(daemon: Daemon, state: Arc<DirectState>, dev: Option<DirectConfig>) {
    let limits = Arc::new(listener::Limits::default());
    let mut bound: BTreeMap<(IpAddr, u16), Bound> = BTreeMap::new();
    // The phone web app (`web.rs`), on the same addresses as the listener.
    let mut web_bound: BTreeMap<(IpAddr, u16), Bound> = BTreeMap::new();
    let mut ts: Option<net::TailscaleSelf> = None;
    let mut ts_at: Option<Instant> = None;
    let mut last_addrs: Vec<IpAddr> = Vec::new();
    let mut tls_loaded: Option<(
        std::path::PathBuf,
        std::path::PathBuf,
        Option<std::time::SystemTime>,
    )> = None;
    loop {
        let (cfg, relay) = read_settings(&daemon).await;
        *state.relay_url.lock() = relay;
        let cfg = match dev.clone() {
            Some(d) => Ok(d),
            None => cfg,
        };
        let mut errors: Vec<String> = Vec::new();
        let cfg = match cfg {
            Ok(c) => c,
            Err(e) => {
                errors.push(e);
                DirectConfig::default()
            }
        };
        if !cfg.enabled {
            bound.clear();
            web_bound.clear();
            *state.tls.lock() = None;
            tls_loaded = None;
            *state.status.lock() = NetworkStatus {
                enabled: false,
                last_error: errors.pop(),
                ..NetworkStatus::default()
            };
            tokio::time::sleep(TICK).await;
            continue;
        }
        let ifaddrs = net::interface_addrs();
        let addrs: Vec<IpAddr> = ifaddrs.iter().map(|a| a.ip).collect();
        limits.set_local(&addrs);
        let wants_tailscale = cfg.bind.contains(&BindItem::Tailscale)
            || cfg.bind.iter().any(|b| matches!(b, BindItem::Addr(ip) if ip.is_unspecified() || net::classify(*ip) == Some(RouteVia::Tailscale)));
        if wants_tailscale
            && (addrs != last_addrs || ts_at.is_none_or(|t| t.elapsed() >= TAILSCALE_EVERY))
        {
            ts = net::tailscale_self().await;
            ts_at = Some(Instant::now());
            *state.tailscale.lock() = (ts.clone(), ts_at);
        }
        last_addrs.clone_from(&addrs);
        // TLS: (re)load when the paths or the certificate file change (`tailscale cert` renews).
        match &cfg.tls {
            Some((c, k)) => {
                let m = mtime(c);
                let stale = tls_loaded
                    .as_ref()
                    .is_none_or(|(lc, lk, lm)| lc != c || lk != k || *lm != m);
                if stale {
                    match load_tls(c, k) {
                        Ok(a) => {
                            *state.tls.lock() = Some(a);
                            tls_loaded = Some((c.clone(), k.clone(), m));
                        }
                        Err(e) => {
                            *state.tls.lock() = None;
                            tls_loaded = None;
                            errors.push(e);
                        }
                    }
                }
            }
            None => {
                *state.tls.lock() = None;
                tls_loaded = None;
            }
        }
        let want = wanted(&cfg, &ifaddrs, ts.as_ref());
        let keys: Vec<(IpAddr, u16)> = want.iter().map(|ip| (*ip, cfg.port)).collect();
        bound.retain(|k, _| keys.contains(k));
        for key in keys {
            if bound.contains_key(&key) {
                continue;
            }
            match tokio::net::TcpListener::bind(SocketAddr::new(key.0, key.1)).await {
                Ok(l) => {
                    let local = l.local_addr().unwrap_or(SocketAddr::new(key.0, key.1));
                    tracing::info!(%local, "direct listener up");
                    let (unbound, rx) = tokio::sync::watch::channel(());
                    let task = tokio::spawn(listener::accept_loop(
                        daemon.clone(),
                        state.clone(),
                        limits.clone(),
                        l,
                        rx,
                    ));
                    bound.insert(
                        key,
                        Bound {
                            local,
                            task,
                            _unbound: unbound,
                        },
                    );
                }
                Err(e) => errors.push(format!("bind {}: {e}", SocketAddr::new(key.0, key.1))),
            }
        }
        if want.is_empty() {
            errors.push(match cfg.bind.as_slice() {
                [BindItem::Tailscale] => {
                    "no Tailscale address on this machine (is Tailscale up?)".into()
                }
                _ => "no address on this machine matches network.direct.bind".into(),
            });
        }
        // The web app: settings in production only (dev overrides are for tests), and only
        // when a bundle is installed.
        let web_root = if dev.is_none() {
            web::root(&daemon)
        } else {
            None
        };
        let web_port = match web_root {
            Some(_) => web::port(&daemon).await,
            None => None,
        };
        let web_keys: Vec<(IpAddr, u16)> = match web_port {
            Some(p) => want.iter().map(|ip| (*ip, p)).collect(),
            None => Vec::new(),
        };
        web_bound.retain(|k, _| web_keys.contains(k));
        if let Some(root) = &web_root {
            for key in web_keys {
                if web_bound.contains_key(&key) {
                    continue;
                }
                match tokio::net::TcpListener::bind(SocketAddr::new(key.0, key.1)).await {
                    Ok(l) => {
                        let local = l.local_addr().unwrap_or(SocketAddr::new(key.0, key.1));
                        tracing::info!(%local, "phone web app up");
                        let (unbound, rx) = tokio::sync::watch::channel(());
                        let task = tokio::spawn(web::serve(
                            daemon.clone(),
                            state.clone(),
                            limits.clone(),
                            l,
                            root.clone(),
                            rx,
                        ));
                        web_bound.insert(
                            key,
                            Bound {
                                local,
                                task,
                                _unbound: unbound,
                            },
                        );
                    }
                    Err(e) => errors.push(format!("bind {}: {e}", SocketAddr::new(key.0, key.1))),
                }
            }
        }
        let mut web_urls: Vec<(u8, String)> = web_bound
            .values()
            .map(|b| {
                let rank = match net::classify(b.local.ip()) {
                    Some(RouteVia::Tailscale) => 0,
                    Some(RouteVia::Lan) => 1,
                    _ => 2,
                } + u8::from(b.local.is_ipv6()) * 3;
                (rank, web::url(b.local))
            })
            .collect();
        web_urls.sort();
        let locals: Vec<SocketAddr> = bound.values().map(|b| b.local).collect();
        let tls = state.tls.lock().is_some();
        let routes = routes_for(&locals, &ifaddrs, ts.as_ref(), tls);
        *state.status.lock() = NetworkStatus {
            enabled: true,
            listening: locals.iter().map(ToString::to_string).collect(),
            tls,
            routes,
            clients: 0,
            last_error: errors.pop(),
            detected: Vec::new(),
            tailscale: None,
            web: web_urls.into_iter().map(|(_, u)| u).collect(),
        };
        tokio::time::sleep(TICK).await;
    }
}

/// `0.0.0.0` / `::`, for docs and tests.
pub const ALL_V4: IpAddr = IpAddr::V4(Ipv4Addr::UNSPECIFIED);
pub const ALL_V6: IpAddr = IpAddr::V6(Ipv6Addr::UNSPECIFIED);

#[cfg(test)]
mod tests {
    use super::*;

    fn ip(s: &str) -> IpAddr {
        s.parse().unwrap()
    }

    #[test]
    fn bind_settings_parse() {
        assert_eq!(parse_bind("tailscale").unwrap(), vec![BindItem::Tailscale]);
        assert_eq!(
            parse_bind("Tailscale, lan 127.0.0.1 [::1]").unwrap(),
            vec![
                BindItem::Tailscale,
                BindItem::Lan,
                BindItem::Addr(ip("127.0.0.1")),
                BindItem::Addr(ip("::1"))
            ]
        );
        assert!(parse_bind("").is_err());
        assert!(parse_bind("everywhere").is_err());
        assert_eq!(parse_port("0").unwrap(), 0);
        assert!(parse_port("70000").is_err());
    }

    fn ifa(name: &str, s: &str) -> net::IfAddr {
        net::IfAddr {
            name: name.into(),
            ip: ip(s),
        }
    }

    #[test]
    fn tailscale_and_lan_pick_their_addresses_and_never_all_interfaces() {
        let addrs = [
            ifa("lo", "127.0.0.1"),
            ifa("en0", "192.168.1.20"),
            ifa("tailscale0", "100.101.102.103"),
            ifa("tailscale0", "fd7a:115c:a1e0::5"),
            ifa("en1", "8.8.4.4"),
            ifa("en0", "fe80::1"),
        ];
        let cfg = DirectConfig {
            enabled: true,
            ..DirectConfig::default()
        };
        assert_eq!(
            wanted(&cfg, &addrs, None),
            vec![ip("100.101.102.103"), ip("fd7a:115c:a1e0::5")]
        );
        let lan = DirectConfig {
            bind: vec![BindItem::Lan],
            ..cfg.clone()
        };
        assert_eq!(wanted(&lan, &addrs, None), vec![ip("192.168.1.20")]);
        // Tailscale's list only adds addresses this machine actually has.
        let ts = net::TailscaleSelf {
            dns_name: None,
            ips: vec![ip("100.99.0.1")],
        };
        assert_eq!(
            wanted(&cfg, &[ifa("lo", "127.0.0.1")], Some(&ts)),
            Vec::<IpAddr>::new()
        );
        let all = DirectConfig {
            bind: vec![BindItem::Addr(ALL_V4)],
            ..cfg
        };
        assert_eq!(wanted(&all, &addrs, None), vec![ALL_V4]);
    }

    /// This dev box: Docker, k3s/flannel and a compose bridge besides eth0 and tailscale0.
    fn devbox() -> Vec<net::IfAddr> {
        vec![
            ifa("br-9857e7d06a6a", "172.18.0.1"),
            ifa("cni0", "10.42.0.1"),
            ifa("docker0", "172.17.0.1"),
            ifa("eth0", "10.104.0.63"),
            ifa("flannel.1", "10.42.0.0"),
            ifa("lo", "127.0.0.1"),
            ifa("tailscale0", "100.101.102.103"),
            ifa("wwan0", "100.72.1.9"),
        ]
    }

    #[test]
    fn lan_skips_container_bridges_and_tailscale_skips_cgnat() {
        let addrs = devbox();
        let ts = net::TailscaleSelf {
            dns_name: Some("devbox.tail1234.ts.net".into()),
            ips: vec![ip("100.101.102.103")],
        };
        let lan = DirectConfig {
            enabled: true,
            bind: vec![BindItem::Lan],
            ..DirectConfig::default()
        };
        assert_eq!(wanted(&lan, &addrs, Some(&ts)), vec![ip("10.104.0.63")]);
        let tailscale = DirectConfig {
            enabled: true,
            ..DirectConfig::default()
        };
        // The CGNAT address on wwan0 is not Tailscale, with or without `tailscale status`.
        assert_eq!(
            wanted(&tailscale, &addrs, Some(&ts)),
            vec![ip("100.101.102.103")]
        );
        assert_eq!(wanted(&tailscale, &addrs, None), vec![ip("100.101.102.103")]);
        // All interfaces: routes still name only the real LAN and Tailscale addresses.
        let r = routes_for(&[SocketAddr::new(ALL_V4, 9)], &addrs, Some(&ts), false);
        let urls: Vec<_> = r.iter().map(|r| r.url.as_str()).collect();
        assert_eq!(
            urls,
            vec![
                "ws://10.104.0.63:9",
                "ws://100.101.102.103:9",
                "ws://devbox.tail1234.ts.net:9"
            ]
        );
        // Settings shows only what a remote device could reach.
        let d = detected(&addrs, &[], Some(&ts));
        let shown: Vec<_> = d
            .iter()
            .map(|d| (d.iface.as_str(), d.ip.as_str()))
            .collect();
        assert_eq!(
            shown,
            vec![("eth0", "10.104.0.63"), ("tailscale0", "100.101.102.103")]
        );
    }

    #[test]
    fn routes_name_each_address_and_magicdns() {
        let ts = net::TailscaleSelf {
            dns_name: Some("devbox.tail1234.ts.net".into()),
            ips: vec![ip("100.101.102.103"), ip("fd7a:115c:a1e0::5")],
        };
        let bound = [
            SocketAddr::new(ip("100.101.102.103"), 47821),
            SocketAddr::new(ip("fd7a:115c:a1e0::5"), 47821),
        ];
        let r = routes_for(&bound, &[], Some(&ts), false);
        let urls: Vec<_> = r.iter().map(|r| (r.via, r.url.as_str())).collect();
        assert_eq!(
            urls,
            vec![
                (RouteVia::Tailscale, "ws://100.101.102.103:47821"),
                (RouteVia::Tailscale, "ws://[fd7a:115c:a1e0::5]:47821"),
                (RouteVia::MagicDns, "ws://devbox.tail1234.ts.net:47821"),
            ]
        );
        let r = routes_for(&bound[..1], &[], Some(&ts), true);
        assert_eq!(r[1].url, "wss://devbox.tail1234.ts.net:47821");
        // All interfaces: every reachable address, never loopback or public ones.
        let addrs = [
            ifa("lo", "127.0.0.1"),
            ifa("en0", "192.168.1.20"),
            ifa("en1", "8.8.4.4"),
            ifa("tailscale0", "100.101.102.103"),
        ];
        let r = routes_for(&[SocketAddr::new(ALL_V4, 9)], &addrs, None, false);
        let urls: Vec<_> = r.iter().map(|r| r.url.as_str()).collect();
        assert_eq!(urls, vec!["ws://192.168.1.20:9", "ws://100.101.102.103:9"]);
        // Explicit loopback (tests, same-machine tools) and explicit public addresses.
        let r = routes_for(
            &[
                SocketAddr::new(ip("127.0.0.1"), 5),
                SocketAddr::new(ip("8.8.4.4"), 5),
            ],
            &addrs,
            None,
            false,
        );
        assert_eq!(r[0].via, RouteVia::Loopback);
        assert_eq!(r[1].via, RouteVia::Manual);
    }
}
