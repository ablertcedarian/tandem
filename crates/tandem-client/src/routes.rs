//! Reaching one daemon several ways (M5 §15): direct over the LAN or Tailscale, or through
//! the relay. Enrollment is per daemon (its `dk`, the grant and the psk), routes are only
//! addresses: hints that the Noise handshake with the pinned `dk` verifies, so a stale or
//! forged route can cost time but never reach another daemon.
//!
//! - [`Target`]: the daemon and this device's credentials, plus its routes in priority order
//!   (from a link's fragment, then from every `Welcome.routes`).
//! - [`connect_best`]: priority-biased racing (T3's "reach one machine several ways"): routes
//!   start in order, [`Race::stagger`] apart or as soon as the one before fails, each bounded
//!   by its own short timeout; a lower-priority route that answers first still waits
//!   [`Race::grace`] for higher ones in flight. Losing handshakes are dropped before any
//!   transport message, so the daemon never resolves them (`trust::proof`): racing is safe even
//!   with a single-use pairing secret.
//! - [`RouteConnector`]: a [`crate::client::Connector`] that remembers the last good route
//!   (tried first next time, alongside the top route) and, while it runs on a lower-priority
//!   route, probes the higher ones every [`RouteConnector::probe_every`]; when one answers, the
//!   stream ends cleanly so the [`crate::client::Session`] reconnects (resume + op_id re-send)
//!   over the better route.

use std::io;
use std::pin::Pin;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::task::{Context, Poll};
use std::time::Duration;

use data_encoding::BASE64URL_NOPAD;
use futures::StreamExt;
use futures::stream::FuturesUnordered;
use parking_lot_like::Mutex;
use tandem_mux::mux::DEAD_AFTER_RELAY_MS;
use tandem_proto::relay::RoutePrefs;
use tandem_proto::relay::{
    DIRECT_BINDING, InviteLink, PairingLink, SELF_RECONNECT_MS, canonical_host, link_routes,
    route_url_ok,
};
use tandem_proto::{RouteHint, RouteKind};
use tandem_wire::PskRef;
use tokio::io::{AsyncRead, AsyncWrite, ReadBuf};

use crate::relay::{Dial, OPEN_TIMEOUT, RelayError, RelayStream};

/// A tiny `std` mutex wrapper (tandem-client has no parking_lot dependency).
mod parking_lot_like {
    #[derive(Debug, Default)]
    pub struct Mutex<T>(std::sync::Mutex<T>);
    impl<T> Mutex<T> {
        pub fn new(v: T) -> Self {
            Self(std::sync::Mutex::new(v))
        }
        pub fn lock(&self) -> std::sync::MutexGuard<'_, T> {
            self.0
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
        }
    }
}

/// Per-step bound on a direct route (TCP connect, upgrade, `open`, Noise message 2). Direct
/// routes are on the LAN or the tailnet: a route that has not answered in this long is not
/// the one to use now.
pub const DIRECT_STEP_TIMEOUT: Duration = Duration::from_millis(2500);
/// A direct session is dead after this much silence (SPEC §3: 30 s; relay 25 s).
pub const DIRECT_DEAD_AFTER: Duration = Duration::from_secs(30);

/// One daemon and how this device authenticates to it.
#[derive(Clone)]
pub struct Target {
    pub daemon_id: String,
    /// The daemon's X25519 static key (`dk`), pinned.
    pub daemon_static: [u8; 32],
    /// Route grant (`ClientCtl::Open`); the relay and the direct listener both check it.
    pub grant: String,
    pub psk: PskRef,
    pub secret: [u8; 32],
    pub client_private: [u8; 32],
    /// Routes in priority order (only well-formed `ws://`/`wss://` ones are kept).
    pub routes: Vec<RouteHint>,
}

impl std::fmt::Debug for Target {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Target")
            .field("daemon_id", &self.daemon_id)
            .field("psk", &self.psk)
            .field("routes", &self.routes)
            .finish_non_exhaustive()
    }
}

/// Keeps well-formed routes, sorted by default priority, without duplicates.
pub fn clean_routes(routes: &[RouteHint]) -> Vec<RouteHint> {
    let mut out: Vec<RouteHint> = routes
        .iter()
        .filter(|r| route_url_ok(&r.url))
        .cloned()
        .collect();
    out.sort_by_key(|r| r.via.rank());
    out.dedup();
    out
}

fn b64_32(s: &str, what: &str) -> Result<[u8; 32], RelayError> {
    BASE64URL_NOPAD
        .decode(s.as_bytes())
        .ok()
        .and_then(|b| b.try_into().ok())
        .ok_or_else(|| RelayError::BadLink(format!("{what} is not 32 bytes of base64url")))
}

/// Parses a `tandem://pair#...`, `tandem://join#...` or `https://<guest origin>/j#...` link
/// into a [`Target`] with every route it names (its `r` list plus its `relay`).
pub fn target_from_link(link: &str, client_private: [u8; 32]) -> Result<Target, RelayError> {
    let link = link.trim();
    let (head, fragment) = link
        .split_once('#')
        .ok_or_else(|| RelayError::BadLink("no fragment".into()))?;
    let json = BASE64URL_NOPAD
        .decode(fragment.trim_end_matches('=').as_bytes())
        .map_err(|_| RelayError::BadLink("fragment is not base64url".into()))?;
    let lower = head.to_ascii_lowercase();
    let t = if lower == "tandem://pair" {
        let p: PairingLink =
            serde_json::from_slice(&json).map_err(|e| RelayError::BadLink(e.to_string()))?;
        if p.v != 1 {
            return Err(RelayError::BadLink(format!("pairing link version {}", p.v)));
        }
        Target {
            routes: clean_routes(&link_routes(&p.relay, &p.r)),
            daemon_id: p.d,
            daemon_static: b64_32(&p.dk, "dk")?,
            grant: p.g,
            psk: PskRef::Pairing(p.p),
            secret: b64_32(&p.s, "s")?,
            client_private,
        }
    } else if lower == "tandem://join"
        || ((lower.starts_with("https://") || lower.starts_with("http://"))
            && lower.ends_with("/j"))
    {
        let i: InviteLink =
            serde_json::from_slice(&json).map_err(|e| RelayError::BadLink(e.to_string()))?;
        if i.v != 1 {
            return Err(RelayError::BadLink(format!("invite link version {}", i.v)));
        }
        Target {
            routes: clean_routes(&link_routes(&i.relay, &i.r)),
            daemon_id: i.d,
            daemon_static: b64_32(&i.dk, "dk")?,
            grant: i.g,
            psk: PskRef::Invite(i.i),
            secret: b64_32(&i.s, "s")?,
            client_private,
        }
    } else {
        return Err(RelayError::BadLink("not a pairing or invite link".into()));
    };
    if t.routes.is_empty() {
        return Err(RelayError::BadLink(
            "the link names no route to the daemon".into(),
        ));
    }
    Ok(t)
}

/// One attempt over one route.
pub async fn connect_route(target: &Target, route: &RouteHint) -> Result<RelayStream, RelayError> {
    if !route_url_ok(&route.url) {
        return Err(RelayError::BadLink(format!("bad route {}", route.url)));
    }
    match route.kind {
        RouteKind::Direct => {
            Dial {
                url: &route.url,
                daemon_id: &target.daemon_id,
                daemon_static: target.daemon_static,
                grant: &target.grant,
                psk: &target.psk,
                secret: &target.secret,
                client_private: target.client_private,
                binding: DIRECT_BINDING,
                route_label: DIRECT_BINDING,
                renewal: None,
                dead_after: DIRECT_DEAD_AFTER,
                step: DIRECT_STEP_TIMEOUT,
            }
            .run()
            .await
        }
        RouteKind::Relay => {
            let host = canonical_host(&route.url)
                .ok_or_else(|| RelayError::BadLink("relay url".into()))?;
            Dial {
                url: &route.url,
                daemon_id: &target.daemon_id,
                daemon_static: target.daemon_static,
                grant: &target.grant,
                psk: &target.psk,
                secret: &target.secret,
                client_private: target.client_private,
                binding: &host,
                route_label: &host,
                renewal: Some(Duration::from_millis(SELF_RECONNECT_MS)),
                dead_after: Duration::from_millis(DEAD_AFTER_RELAY_MS),
                step: OPEN_TIMEOUT,
            }
            .run()
            .await
        }
    }
}

/// Racing parameters.
#[derive(Debug, Clone, Copy)]
pub struct Race {
    /// Delay before starting the next route while the current one is still trying.
    pub stagger: Duration,
    /// How long a route that won while a higher-priority one is still trying waits for it.
    pub grace: Duration,
}

impl Default for Race {
    fn default() -> Self {
        Self {
            stagger: Duration::from_millis(300),
            grace: Duration::from_millis(250),
        }
    }
}

/// Every route failed: one line per route, in order.
fn summarize(errors: &[(String, RelayError)]) -> RelayError {
    // A refusal is the most useful answer (expired grant, revoked device): surface it.
    for (_, e) in errors {
        if let RelayError::Refused(r) = e {
            return RelayError::Refused(*r);
        }
    }
    // Next, a route that reached the daemon but whose handshake failed: the secret is wrong
    // or spent (or the daemon's key changed), which no other route will fix.
    for (url, e) in errors {
        if let RelayError::Handshake(h) = e {
            return RelayError::Handshake(format!("{h} (via {url})"));
        }
    }
    let lines: Vec<String> = errors.iter().map(|(u, e)| format!("{u}: {e}")).collect();
    RelayError::Io(io::Error::new(
        io::ErrorKind::NotConnected,
        format!("no route answered ({})", lines.join("; ")),
    ))
}

/// Connects over the best route of `order` that answers (see the module docs). Returns the
/// stream and the route it took.
pub async fn connect_best(
    target: &Target,
    order: &[RouteHint],
    race: Race,
) -> Result<(RelayStream, RouteHint), RelayError> {
    if order.is_empty() {
        return Err(RelayError::BadLink("no route to the daemon".into()));
    }
    let mut pending = FuturesUnordered::new();
    let mut in_flight: Vec<usize> = Vec::new();
    let mut next = 0usize;
    let mut errors: Vec<(String, RelayError)> = Vec::new();
    let start = |i: usize| {
        let route = order[i].clone();
        async move { (i, connect_route(target, &route).await) }
    };
    pending.push(start(next));
    in_flight.push(next);
    next += 1;
    // The best success so far (lowest index) and when its grace ends.
    let mut best: Option<(usize, RelayStream)> = None;
    let mut grace_end: Option<tokio::time::Instant> = None;
    let mut stagger = Box::pin(tokio::time::sleep(race.stagger));
    loop {
        tokio::select! {
            done = pending.next(), if !pending.is_empty() => {
                let Some((i, result)) = done else { continue };
                in_flight.retain(|x| *x != i);
                match result {
                    Ok(stream) => {
                        if best.as_ref().is_none_or(|(b, _)| i < *b) {
                            best = Some((i, stream));
                        }
                        grace_end.get_or_insert(tokio::time::Instant::now() + race.grace);
                    }
                    Err(e) => {
                        tracing::debug!(route = %order[i].url, error = %e, "route failed");
                        errors.push((order[i].url.clone(), e));
                        if best.is_none() && next < order.len() {
                            pending.push(start(next));
                            in_flight.push(next);
                            next += 1;
                            stagger.as_mut().reset(tokio::time::Instant::now() + race.stagger);
                        }
                    }
                }
                match &best {
                    // Nothing better is still trying: take it.
                    Some((b, _)) if !in_flight.iter().any(|x| x < b) => break,
                    Some(_) => {}
                    None if pending.is_empty() && next >= order.len() => break,
                    None => {}
                }
            }
            () = &mut stagger, if best.is_none() && next < order.len() => {
                pending.push(start(next));
                in_flight.push(next);
                next += 1;
                stagger.as_mut().reset(tokio::time::Instant::now() + race.stagger);
            }
            () = async {
                match grace_end {
                    Some(at) => tokio::time::sleep_until(at).await,
                    None => std::future::pending().await,
                }
            } => break,
        }
    }
    // Dropping `pending` drops every losing attempt before it sent a transport message.
    drop(pending);
    match best {
        Some((i, stream)) => Ok((stream, order[i].clone())),
        None => Err(summarize(&errors)),
    }
}

/// Whether `route` reaches *this* daemon: the full `open` and Noise handshake with the pinned
/// key and the device's psk, dropped before any transport message (so it proves nothing to
/// the daemon and consumes nothing). The probe for "is the better route back?": a TCP answer
/// alone is not enough, since a higher-priority address may belong to another host on this
/// network (a stale LAN address, the device's own Docker bridge), and switching to it would
/// fail the handshake and fall back again every probe.
pub async fn answers(target: &Target, route: &RouteHint, timeout: Duration) -> bool {
    matches!(
        tokio::time::timeout(timeout, connect_route(target, route)).await,
        Ok(Ok(_))
    )
}

/// Whether a route answers at the TCP level (Settings' quick "does it answer?" test; it costs
/// the daemon nothing beyond an accepted-and-closed socket).
pub async fn reachable(route: &RouteHint, timeout: Duration) -> bool {
    let Some(host) = canonical_host(&route.url) else {
        return false;
    };
    let tls = route.url.to_ascii_lowercase().starts_with("wss://");
    let (h, port) = host_port(&host, if tls { 443 } else { 80 });
    matches!(
        tokio::time::timeout(timeout, tokio::net::TcpStream::connect((h.as_str(), port))).await,
        Ok(Ok(_))
    )
}

/// Splits a canonical host (`host`, `host:port`, `[v6]`, `[v6]:port`).
fn host_port(canon: &str, default: u16) -> (String, u16) {
    if let Some(rest) = canon.strip_prefix('[') {
        let (h, after) = rest.split_once(']').unwrap_or((rest, ""));
        let port = after
            .strip_prefix(':')
            .and_then(|p| p.parse().ok())
            .unwrap_or(default);
        return (h.to_owned(), port);
    }
    match canon.rsplit_once(':') {
        Some((h, p)) => (h.to_owned(), p.parse().unwrap_or(default)),
        None => (canon.to_owned(), default),
    }
}

/// The stored state of a [`RouteConnector`]: the routes the daemon advertised (default
/// order), the device's own preferences (user-added routes and order, M5 §15.7) and the last
/// good route.
#[derive(Debug, Clone, Default)]
pub struct RouteBook {
    pub routes: Vec<RouteHint>,
    pub last_good: Option<RouteHint>,
    pub prefs: RoutePrefs,
}

impl RouteBook {
    /// The routes in priority order: advertised plus user-added, in the user's order.
    pub fn effective(&self) -> Vec<RouteHint> {
        self.prefs.apply(&self.routes)
    }

    /// The order to try: the top route, then the last good one, then the rest in priority
    /// order. Racing starts the first two together-ish; the top still wins within the grace.
    pub fn order(&self) -> Vec<RouteHint> {
        let mut out = self.effective();
        if let Some(good) = &self.last_good
            && let Some(pos) = out.iter().position(|r| r == good)
            && pos > 1
        {
            let g = out.remove(pos);
            out.insert(1, g);
        }
        out
    }

    /// Routes from `Welcome.routes` replace the advertised ones (the daemon knows its
    /// addresses best; user-added routes stay); an empty list (an older daemon) keeps them.
    /// Returns whether anything changed.
    pub fn update(&mut self, routes: &[RouteHint]) -> bool {
        let cleaned = clean_routes(routes);
        if cleaned.is_empty() || cleaned == self.routes {
            return false;
        }
        self.routes = cleaned;
        if let Some(g) = &self.last_good
            && !self.effective().contains(g)
        {
            self.last_good = None;
        }
        true
    }

    /// Routes ranked above `route` in priority order (what to probe while on it).
    pub fn above(&self, route: &RouteHint) -> Vec<RouteHint> {
        let eff = self.effective();
        if !eff.contains(route) {
            return Vec::new();
        }
        eff.into_iter().take_while(|r| r != route).collect()
    }
}

/// A [`crate::client::Connector`] over a [`Target`]'s routes (module docs).
#[derive(Debug)]
pub struct RouteConnector {
    target: Mutex<Target>,
    book: Mutex<RouteBook>,
    pub race: Race,
    /// How often to probe higher-priority routes while on a lower one (`None`: never).
    pub probe_every: Option<Duration>,
}

impl RouteConnector {
    pub fn new(target: Target) -> Self {
        let book = RouteBook {
            routes: clean_routes(&target.routes),
            last_good: None,
            prefs: RoutePrefs::default(),
        };
        Self {
            target: Mutex::new(target),
            book: Mutex::new(book),
            race: Race::default(),
            probe_every: Some(Duration::from_secs(30)),
        }
    }

    /// Replaces the routes with the ones a `Welcome` advertised.
    pub fn set_routes(&self, routes: &[RouteHint]) -> bool {
        let changed = self.book.lock().update(routes);
        if changed {
            self.target.lock().routes = self.book.lock().effective();
        }
        changed
    }

    /// Replaces the device's own route preferences (user-added routes, order).
    pub fn set_prefs(&self, prefs: RoutePrefs) {
        let mut book = self.book.lock();
        book.prefs = prefs.cleaned();
        self.target.lock().routes = book.effective();
    }

    /// Switches the credentials (after `Enrolled`: the device psk and grant).
    pub fn set_credentials(&self, grant: String, psk: PskRef, secret: [u8; 32]) {
        let mut t = self.target.lock();
        t.grant = grant;
        t.psk = psk;
        t.secret = secret;
    }

    pub fn book(&self) -> RouteBook {
        self.book.lock().clone()
    }

    /// Connects over the best route and remembers it.
    pub async fn connect_once(&self) -> Result<(RelayStream, RouteHint), RelayError> {
        let target = self.target.lock().clone();
        let order = self.book.lock().order();
        let (stream, route) = connect_best(&target, &order, self.race).await?;
        self.book.lock().last_good = Some(route.clone());
        Ok((stream, route))
    }
}

impl crate::client::Connector for RouteConnector {
    fn connect(
        &self,
    ) -> Pin<
        Box<
            dyn std::future::Future<Output = io::Result<Box<dyn crate::client::StreamBox>>>
                + Send
                + '_,
        >,
    > {
        Box::pin(async move {
            let (stream, route) = self.connect_once().await?;
            let above = self.book.lock().above(&route);
            let target = self.target.lock().clone();
            let switch = Arc::new(AtomicBool::new(false));
            let probe = match (self.probe_every, above.is_empty()) {
                (Some(every), false) => {
                    let switch = switch.clone();
                    Some(tokio::spawn(async move {
                        loop {
                            tokio::time::sleep(every).await;
                            for r in &above {
                                if answers(&target, r, 2 * DIRECT_STEP_TIMEOUT).await {
                                    tracing::info!(route = %r.url, "a higher-priority route is back");
                                    switch.store(true, Ordering::SeqCst);
                                    return;
                                }
                            }
                        }
                    }))
                }
                _ => None,
            };
            Ok(Box::new(Switching {
                inner: stream,
                switch,
                probe,
                waker_armed: None,
            }) as Box<dyn crate::client::StreamBox>)
        })
    }
}

/// A stream that ends cleanly (EOF) once a better route is known, so the session reconnects.
struct Switching {
    inner: RelayStream,
    switch: Arc<AtomicBool>,
    probe: Option<tokio::task::JoinHandle<()>>,
    /// Re-polls reads every 500 ms while idle so a switch is noticed without traffic.
    waker_armed: Option<Pin<Box<tokio::time::Sleep>>>,
}

impl Drop for Switching {
    fn drop(&mut self) {
        if let Some(p) = self.probe.take() {
            p.abort();
        }
    }
}

impl AsyncRead for Switching {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        if self.switch.load(Ordering::SeqCst) {
            return Poll::Ready(Ok(()));
        }
        let r = Pin::new(&mut self.inner).poll_read(cx, buf);
        if r.is_pending() && self.probe.is_some() {
            let tick = self
                .waker_armed
                .get_or_insert_with(|| Box::pin(tokio::time::sleep(Duration::from_millis(500))));
            if tick.as_mut().poll(cx).is_ready() {
                self.waker_armed = None;
                cx.waker().wake_by_ref();
            }
        }
        r
    }
}

impl AsyncWrite for Switching {
    fn poll_write(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<io::Result<usize>> {
        Pin::new(&mut self.inner).poll_write(cx, buf)
    }
    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.inner).poll_flush(cx)
    }
    fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.inner).poll_shutdown(cx)
    }
}

impl tandem_wire::Transport for Switching {
    fn peer(&self) -> &tandem_wire::PeerInfo {
        self.inner.peer()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tandem_proto::RouteVia;

    fn r(kind: RouteKind, via: RouteVia, url: &str) -> RouteHint {
        RouteHint {
            kind,
            via,
            url: url.into(),
        }
    }

    #[test]
    fn routes_are_cleaned_and_ordered() {
        let routes = vec![
            r(RouteKind::Relay, RouteVia::Relay, "wss://relay.example"),
            r(
                RouteKind::Direct,
                RouteVia::Tailscale,
                "ws://100.101.102.103:47821",
            ),
            r(RouteKind::Direct, RouteVia::Lan, "ws://192.168.1.2:47821"),
            r(RouteKind::Direct, RouteVia::Lan, "http://192.168.1.2:47821"),
            r(
                RouteKind::Direct,
                RouteVia::Lan,
                "ws://user@192.168.1.2:47821",
            ),
            r(
                RouteKind::Direct,
                RouteVia::Lan,
                "ws://192.168.1.2:47821/evil?x",
            ),
        ];
        let c = clean_routes(&routes);
        let urls: Vec<_> = c.iter().map(|r| r.url.as_str()).collect();
        assert_eq!(
            urls,
            vec![
                "ws://192.168.1.2:47821",
                "ws://100.101.102.103:47821",
                "wss://relay.example"
            ]
        );
    }

    #[test]
    fn the_last_good_route_is_tried_second_and_welcome_replaces_routes() {
        let a = r(RouteKind::Direct, RouteVia::Lan, "ws://192.168.1.2:1");
        let b = r(RouteKind::Direct, RouteVia::Tailscale, "ws://100.100.1.1:1");
        let c = r(RouteKind::Relay, RouteVia::Relay, "wss://relay.example");
        let mut book = RouteBook {
            routes: vec![a.clone(), b.clone(), c.clone()],
            last_good: Some(c.clone()),
            prefs: RoutePrefs::default(),
        };
        assert_eq!(book.order(), vec![a.clone(), c.clone(), b.clone()]);
        assert_eq!(book.above(&c), vec![a.clone(), b.clone()]);
        assert!(!book.update(&[]), "an empty Welcome list keeps the routes");
        assert!(book.update(&[b.clone(), a.clone()]));
        assert_eq!(book.routes, vec![a.clone(), b.clone()]);
        assert_eq!(book.last_good, None, "a route that is gone is forgotten");
        assert!(!book.update(&[a.clone(), b.clone()]));
    }

    #[test]
    fn user_routes_survive_welcome_and_the_user_order_wins() {
        let a = r(RouteKind::Direct, RouteVia::Lan, "ws://192.168.1.2:1");
        let b = r(RouteKind::Direct, RouteVia::Tailscale, "ws://100.100.1.1:1");
        let mine = r(RouteKind::Direct, RouteVia::Manual, "ws://box.home.arpa:1");
        let mut book = RouteBook {
            routes: vec![a.clone(), b.clone()],
            last_good: Some(mine.clone()),
            prefs: RoutePrefs {
                extra: vec![mine.clone()],
                order: vec![b.url.clone()],
            },
        };
        assert_eq!(book.effective(), vec![b.clone(), a.clone(), mine.clone()]);
        // The last good (user) route is tried second.
        assert_eq!(book.order(), vec![b.clone(), mine.clone(), a.clone()]);
        // A Welcome without `a` keeps the user route and the last good one.
        assert!(book.update(std::slice::from_ref(&b)));
        assert_eq!(book.effective(), vec![b.clone(), mine.clone()]);
        assert_eq!(book.last_good, Some(mine.clone()));
        // While on the user route, only Tailscale is above it.
        assert_eq!(book.above(&mine), vec![b]);
    }

    #[test]
    fn links_give_targets_with_routes() {
        let b64 = |b: &[u8]| BASE64URL_NOPAD.encode(b);
        let p = PairingLink {
            v: 1,
            relay: String::new(),
            d: "D".into(),
            dk: b64(&[1; 32]),
            p: "P".into(),
            s: b64(&[2; 32]),
            g: "grant".into(),
            n: "box".into(),
            r: vec![r(
                RouteKind::Direct,
                RouteVia::Tailscale,
                "ws://100.101.102.103:47821",
            )],
        };
        let link = format!("tandem://pair#{}", b64(&serde_json::to_vec(&p).unwrap()));
        let t = target_from_link(&link, [9; 32]).unwrap();
        assert_eq!(t.routes.len(), 1);
        assert_eq!(t.psk, PskRef::Pairing("P".into()));
        // A pre-direct link (relay only) still works, and one with no route at all does not.
        let old = PairingLink {
            relay: "wss://relay.example".into(),
            r: Vec::new(),
            ..p.clone()
        };
        let link = format!("tandem://pair#{}", b64(&serde_json::to_vec(&old).unwrap()));
        let t = target_from_link(&link, [9; 32]).unwrap();
        assert_eq!(t.routes[0].kind, RouteKind::Relay);
        let none = PairingLink { r: Vec::new(), ..p };
        let link = format!("tandem://pair#{}", b64(&serde_json::to_vec(&none).unwrap()));
        assert!(target_from_link(&link, [9; 32]).is_err());
        assert!(!format!("{t:?}").contains("secret"));
    }

    #[tokio::test]
    async fn dead_routes_fail_fast_and_reachable_probes() {
        let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = l.local_addr().unwrap().port();
        let up = r(
            RouteKind::Direct,
            RouteVia::Loopback,
            &format!("ws://127.0.0.1:{port}"),
        );
        assert!(reachable(&up, Duration::from_secs(1)).await);
        // Something answers TCP there, but it is not this daemon: no switch to it.
        let accept = tokio::spawn(async move {
            loop {
                if let Ok((s, _)) = l.accept().await {
                    tokio::spawn(async move {
                        tokio::time::sleep(Duration::from_secs(5)).await;
                        drop(s);
                    });
                }
            }
        });
        let target = Target {
            daemon_id: "d".into(),
            daemon_static: [1; 32],
            grant: "g".into(),
            psk: PskRef::Device("x".into()),
            secret: [2; 32],
            client_private: [3; 32],
            routes: vec![up.clone()],
        };
        assert!(!answers(&target, &up, Duration::from_secs(1)).await);
        accept.abort();
        let _ = accept.await;
        assert!(!reachable(&up, Duration::from_secs(1)).await);
        let v6 = r(RouteKind::Direct, RouteVia::Loopback, "ws://[::1]:1");
        assert!(!reachable(&v6, Duration::from_millis(500)).await);
    }
}
