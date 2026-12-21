//! The direct listener's accept path (M5 §15): pre-auth limits, optional TLS, the WebSocket
//! upgrade, the `open` with a route grant, then the shared Noise responder and
//! `Daemon::serve`.
//!
//! Before the Noise handshake finishes a peer has proven nothing, so everything up to there
//! is bounded and says as little as possible:
//! - per source group ([`SourceGroup`]: an IPv4 address, an IPv6 /64, or every local source
//!   together): a token bucket of handshakes ([`Limits::RATE_BURST`], refilling
//!   [`Limits::RATE_PER_SEC`]) and at most [`Limits::PER_GROUP_PREAUTH`] sockets at once;
//!   overall at most [`Limits::MAX_PREAUTH`] unauthenticated sockets, and when that is full a
//!   newcomer evicts the oldest socket of the busiest group. Over a limit the TCP connection
//!   is closed without a byte.
//! - [`OPEN_TIMEOUT`] (3 s) from accept to the `open`, [`HANDSHAKE_TIMEOUT`] (10 s) from accept
//!   to the peer's first authenticated transport byte; the socket holds its pre-auth slot until
//!   that byte arrives (IKpsk2 proves the psk only there, so a grant without the secret buys
//!   no more than any other unauthenticated socket);
//! - WebSocket messages and frames at most `MAX_WS_MESSAGE` (80 KiB);
//! - a wrong path or daemon id gets a bare 404, a bad or expired grant the relay's `refused`,
//!   and a grant whose record is gone (revoked device, spent pairing) runs the handshake with
//!   a random psk, indistinguishable from a wrong secret.

use std::collections::HashMap;
use std::io;
use std::net::{IpAddr, SocketAddr};
use std::pin::Pin;
use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::task::{Context, Poll};
use std::time::{Duration, Instant};

use futures::{Sink, SinkExt, Stream, StreamExt};
use parking_lot::Mutex;
use tandem_proto::relay::{
    CONNECT_PATH, ClientCtl, ConnectRefusal, DIRECT_BINDING, MAX_WS_MESSAGE, RelayToClient,
    SUBPROTOCOL,
};
use tandem_wire::noise::MessagePipe;
use tokio::io::{AsyncRead, AsyncWrite};
use tokio_tungstenite::WebSocketStream;
use tokio_tungstenite::tungstenite::Message;
use tokio_tungstenite::tungstenite::handshake::server::{ErrorResponse, Request, Response};
use tokio_tungstenite::tungstenite::protocol::WebSocketConfig;

use super::{DIRECT_ROUTE, DirectState};
use crate::daemon::Daemon;

/// From accept to Noise message 2 (TLS, upgrade, `open`, message 1 included) and on to the
/// peer's first authenticated transport byte, which proves the psk.
pub const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(10);
/// From accept to the `open` (TLS, WebSocket upgrade and the grant): a peer that only holds a
/// socket open is cut after this, the rest of [`HANDSHAKE_TIMEOUT`] is for Noise.
pub const OPEN_TIMEOUT: Duration = Duration::from_secs(3);
/// A direct session is dead after this much silence (the mux PINGs every 10 s; SPEC §3).
pub const DEAD_AFTER: Duration = Duration::from_secs(30);

/// Which allowance a source address counts against. Addresses are grouped so one host cannot
/// multiply its share: an IPv6 source by its /64 (one LAN host can use a whole /64), and every
/// loopback source (any of 127/8) or source that is one of this machine's own addresses into
/// one `Local` group, so local processes (sandboxed agents run on the host network) share a
/// single allowance instead of picking a fresh 127.x.y.z per socket.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum SourceGroup {
    Local,
    V4(std::net::Ipv4Addr),
    V6Prefix(u64),
}

/// Unauthenticated sockets are held up to this many per group, and overall
/// [`Limits::MAX_PREAUTH`]; when the total is full a newcomer evicts the oldest socket of the
/// group holding the most, unless its own group already holds as many.
#[derive(Debug)]
pub struct Limits {
    inner: Mutex<LimitState>,
    burst: f64,
    per_sec: f64,
}

#[derive(Debug, Default)]
struct LimitState {
    buckets: HashMap<SourceGroup, (f64, Instant)>,
    /// Admitted pre-auth sockets per group, oldest first: (id, eviction signal).
    open: HashMap<SourceGroup, std::collections::VecDeque<(u64, Arc<tokio::sync::Notify>)>>,
    total: u32,
    next_id: u64,
    /// This machine's own addresses (the supervisor refreshes them).
    local: Vec<IpAddr>,
}

impl Default for Limits {
    fn default() -> Self {
        Self::new(Self::RATE_BURST, Self::RATE_PER_SEC)
    }
}

impl Limits {
    /// Handshakes a source group may start back to back.
    pub const RATE_BURST: f64 = 20.0;
    /// ... and then per second.
    pub const RATE_PER_SEC: f64 = 1.0;
    /// Unauthenticated sockets at once, per source group and overall.
    pub const PER_GROUP_PREAUTH: u32 = 8;
    pub const MAX_PREAUTH: u32 = 64;
    /// Rate buckets kept at most (full ones are dropped first, then the least recently used).
    const MAX_TRACKED: usize = 4096;

    pub fn new(burst: f64, per_sec: f64) -> Self {
        Self {
            inner: Mutex::new(LimitState::default()),
            burst,
            per_sec,
        }
    }

    /// Tells the limits which addresses are this machine's own (they count as `Local`).
    pub fn set_local(&self, addrs: &[IpAddr]) {
        let mut s = self.inner.lock();
        if s.local != addrs {
            s.local = addrs.to_vec();
        }
    }

    /// The group `ip` counts against.
    pub fn group(&self, ip: IpAddr) -> SourceGroup {
        let ip = match ip {
            IpAddr::V6(v6) => v6.to_ipv4_mapped().map_or(ip, IpAddr::V4),
            v4 => v4,
        };
        if ip.is_loopback() || ip.is_unspecified() || self.inner.lock().local.contains(&ip) {
            return SourceGroup::Local;
        }
        match ip {
            IpAddr::V4(v4) => SourceGroup::V4(v4),
            IpAddr::V6(v6) => SourceGroup::V6Prefix((u128::from(v6) >> 64) as u64),
        }
    }

    /// Admits one pre-auth socket from `ip`, or `None` (close it without a word).
    pub fn admit(self: &Arc<Self>, ip: IpAddr) -> Option<PreAuth> {
        let group = self.group(ip);
        let now = Instant::now();
        let mut s = self.inner.lock();
        let mine = s.open.get(&group).map_or(0, |q| q.len() as u32);
        if mine >= Self::PER_GROUP_PREAUTH {
            return None;
        }
        if s.buckets.len() >= Self::MAX_TRACKED && !s.buckets.contains_key(&group) {
            let (burst, per_sec) = (self.burst, self.per_sec);
            s.buckets
                .retain(|_, (tokens, at)| *tokens + at.elapsed().as_secs_f64() * per_sec < burst);
            if s.buckets.len() >= Self::MAX_TRACKED
                && let Some(oldest) = s
                    .buckets
                    .iter()
                    .min_by_key(|(_, (_, at))| *at)
                    .map(|(g, _)| *g)
            {
                s.buckets.remove(&oldest);
            }
        }
        let (burst, per_sec) = (self.burst, self.per_sec);
        let (tokens, at) = s.buckets.entry(group).or_insert((burst, now));
        *tokens = (*tokens + now.duration_since(*at).as_secs_f64() * per_sec).min(burst);
        *at = now;
        if *tokens < 1.0 {
            return None;
        }
        *tokens -= 1.0;
        if s.total >= Self::MAX_PREAUTH {
            // Evict the oldest socket of the busiest group, if it holds more than ours would.
            let busiest = s
                .open
                .iter()
                .max_by_key(|(_, q)| q.len())
                .map(|(g, q)| (*g, q.len() as u32));
            match busiest {
                Some((g, n)) if n > mine + 1 => {
                    if let Some((_, signal)) = s.open.get_mut(&g).and_then(|q| q.pop_front()) {
                        signal.notify_one();
                        s.total = s.total.saturating_sub(1);
                    }
                }
                _ => return None,
            }
        }
        let id = s.next_id;
        s.next_id += 1;
        let evicted = Arc::new(tokio::sync::Notify::new());
        s.open
            .entry(group)
            .or_default()
            .push_back((id, evicted.clone()));
        s.total += 1;
        Some(PreAuth {
            limits: self.clone(),
            group,
            id,
            evicted,
        })
    }
}

/// One admitted pre-auth socket; dropping it frees the slot. [`PreAuth::evicted`] resolves
/// when a newcomer took the slot over (the socket is then closed).
#[derive(Debug)]
pub struct PreAuth {
    limits: Arc<Limits>,
    group: SourceGroup,
    id: u64,
    evicted: Arc<tokio::sync::Notify>,
}

impl PreAuth {
    /// Resolves once this socket was evicted to make room.
    pub async fn evicted(&self) {
        self.evicted.notified().await;
    }
}

impl Drop for PreAuth {
    fn drop(&mut self) {
        let mut s = self.limits.inner.lock();
        let mut freed = false;
        if let Some(q) = s.open.get_mut(&self.group) {
            if let Some(i) = q.iter().position(|(id, _)| *id == self.id) {
                q.remove(i);
                freed = true;
            }
            if q.is_empty() {
                s.open.remove(&self.group);
            }
        }
        // An evicted permit's slot was already given back.
        if freed {
            s.total = s.total.saturating_sub(1);
        }
    }
}

/// Accepts on one bound address until the supervisor drops it. `unbound` ends when the
/// supervisor drops the address (the owner turned that interface off, or it went away):
/// sessions accepted on it close too, so turning off LAN access cuts LAN sessions at once.
pub async fn accept_loop(
    daemon: Daemon,
    state: Arc<DirectState>,
    limits: Arc<Limits>,
    listener: tokio::net::TcpListener,
    unbound: tokio::sync::watch::Receiver<()>,
) {
    loop {
        let (tcp, peer) = match listener.accept().await {
            Ok(x) => x,
            Err(e) => {
                tracing::warn!(error = %e, "direct accept failed");
                tokio::time::sleep(Duration::from_millis(50)).await;
                continue;
            }
        };
        spawn_peer(&daemon, &state, &limits, tcp, peer, &unbound);
    }
}

/// Runs one accepted socket through the pre-auth limits, the upgrade, `open` and Noise. Also
/// used by the phone web app's port (`web.rs`) for `/v1/connect` upgrades on its origin.
pub(super) fn spawn_peer(
    daemon: &Daemon,
    state: &Arc<DirectState>,
    limits: &Arc<Limits>,
    tcp: tokio::net::TcpStream,
    peer: SocketAddr,
    unbound: &tokio::sync::watch::Receiver<()>,
) {
    let Some(permit) = limits.admit(peer.ip()) else {
        tracing::debug!(%peer, "direct: pre-auth limit, closed");
        return;
    };
    let (daemon, state) = (daemon.clone(), state.clone());
    let mut unbound = unbound.clone();
    tokio::spawn(async move {
        tokio::select! {
            r = handle(&daemon, &state, tcp, peer, permit) => {
                if let Err(why) = r {
                    tracing::info!(%peer, why, "direct peer refused");
                }
            }
            _ = unbound.changed() => {
                tracing::info!(%peer, "direct address turned off: session closed");
            }
        }
    });
}

/// Anything the WebSocket can run over (plain TCP or TLS).
pub trait Io: AsyncRead + AsyncWrite + Unpin + Send + 'static {}
impl<T: AsyncRead + AsyncWrite + Unpin + Send + 'static> Io for T {}

type Ws = WebSocketStream<Box<dyn Io>>;

/// WebSocket limits of the direct listener (the relay's: 80 KiB).
pub fn ws_config() -> WebSocketConfig {
    WebSocketConfig::default()
        .max_message_size(Some(MAX_WS_MESSAGE))
        .max_frame_size(Some(MAX_WS_MESSAGE))
        .max_write_buffer_size(4 * MAX_WS_MESSAGE)
}

/// Checks the upgrade request: `GET /v1/connect?d=<this daemon>` offering `tandem-relay.v1`.
fn check_request(req: &Request, daemon_id: &str) -> bool {
    if req.uri().path() != CONNECT_PATH {
        return false;
    }
    let d_ok = req
        .uri()
        .query()
        .unwrap_or("")
        .split('&')
        .any(|kv| kv.strip_prefix("d=") == Some(daemon_id));
    let proto_ok = req
        .headers()
        .get_all("sec-websocket-protocol")
        .iter()
        .filter_map(|v| v.to_str().ok())
        .flat_map(|v| v.split(','))
        .any(|p| p.trim() == SUBPROTOCOL);
    d_ok && proto_ok
}

fn not_found() -> ErrorResponse {
    let mut r = ErrorResponse::new(None);
    *r.status_mut() = tokio_tungstenite::tungstenite::http::StatusCode::NOT_FOUND;
    r
}

async fn upgrade(io: Box<dyn Io>, daemon_id: &str) -> Result<Ws, &'static str> {
    let id = daemon_id.to_owned();
    let callback = move |req: &Request, mut resp: Response| {
        if !check_request(req, &id) {
            return Err(not_found());
        }
        resp.headers_mut().insert(
            "sec-websocket-protocol",
            tokio_tungstenite::tungstenite::http::HeaderValue::from_static(SUBPROTOCOL),
        );
        Ok(resp)
    };
    tokio_tungstenite::accept_hdr_async_with_config(io, callback, Some(ws_config()))
        .await
        .map_err(|_| "websocket upgrade")
}

async fn send_ctl(ws: &mut Ws, msg: &RelayToClient) -> Result<(), &'static str> {
    let text = serde_json::to_string(msg).map_err(|_| "encode")?;
    ws.send(Message::Text(text.into()))
        .await
        .map_err(|_| "send")
}

async fn handle(
    daemon: &Daemon,
    state: &Arc<DirectState>,
    tcp: tokio::net::TcpStream,
    peer: SocketAddr,
    permit: PreAuth,
) -> Result<(), &'static str> {
    let deadline = tokio::time::Instant::now() + HANDSHAKE_TIMEOUT;
    // Everything until the peer's first authenticated byte counts against the pre-auth
    // limits (IKpsk2 proves the psk only then), and stops if a newcomer evicts this socket.
    let proven = tokio::select! {
        r = preauth(daemon, state, tcp, peer, deadline) => r?,
        () = permit.evicted() => return Err("evicted by a newer pre-auth socket"),
    };
    drop(permit);
    let (stream, noise_peer) = proven;
    let _counted = Counted::new(state.client_count());
    // `serve` reads the (already received) first byte again from the prefix at once.
    daemon.serve(stream, noise_peer).await;
    Ok(())
}

type Proven = (
    crate::trust::proof::Prefixed<tandem_wire::noise::NoiseMessages<WsPipe>>,
    tandem_wire::PeerInfo,
);

async fn preauth(
    daemon: &Daemon,
    state: &Arc<DirectState>,
    tcp: tokio::net::TcpStream,
    peer: SocketAddr,
    deadline: tokio::time::Instant,
) -> Result<Proven, &'static str> {
    let identity = daemon.identity().ok_or("no identity")?;
    let _ = tandem_wire::pacing::tune_tcp(&tcp);
    let open_deadline = (tokio::time::Instant::now() + OPEN_TIMEOUT).min(deadline);
    // TLS and plain WebSocket share the port: a TLS ClientHello starts with 0x16.
    let mut first = [0u8; 1];
    let n = tokio::time::timeout_at(open_deadline, tcp.peek(&mut first))
        .await
        .map_err(|_| "timeout")?
        .map_err(|_| "read")?;
    if n == 0 {
        return Err("eof");
    }
    let io: Box<dyn Io> = match (first[0], state.tls()) {
        (0x16, Some(acceptor)) => Box::new(
            tokio::time::timeout_at(open_deadline, acceptor.accept(tcp))
                .await
                .map_err(|_| "timeout")?
                .map_err(|_| "tls")?,
        ),
        (0x16, None) => return Err("tls without a certificate"),
        _ => Box::new(tcp),
    };
    let mut ws = tokio::time::timeout_at(open_deadline, upgrade(io, identity.daemon_id()))
        .await
        .map_err(|_| "timeout")??;
    // Exactly one `open` first.
    let open = loop {
        match tokio::time::timeout_at(open_deadline, ws.next())
            .await
            .map_err(|_| "timeout")?
        {
            Some(Ok(Message::Text(t))) => break t,
            Some(Ok(Message::Ping(_) | Message::Pong(_))) => {}
            _ => return Err("no open"),
        }
    };
    let Ok(ClientCtl::Open { grant, .. }) = serde_json::from_str::<ClientCtl>(open.as_str()) else {
        let _ = send_ctl(
            &mut ws,
            &RelayToClient::Refused {
                reason: ConnectRefusal::BadGrant,
            },
        )
        .await;
        return Err("bad open");
    };
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_secs());
    let claims = match crate::relay::verify_grant(&*identity, &grant, now) {
        Ok(c) => c,
        Err(reason) => {
            let _ = tokio::time::timeout_at(
                deadline,
                send_ctl(&mut ws, &RelayToClient::Refused { reason }),
            )
            .await;
            let _ = ws.close(None).await;
            return Err("bad grant");
        }
    };
    tokio::time::timeout_at(deadline, send_ctl(&mut ws, &RelayToClient::Opened))
        .await
        .map_err(|_| "timeout")??;
    let psk_ref = crate::relay::grant_psk_ref(&claims);
    // `None` (no live record) runs the handshake with a random psk: see `noise_accept`.
    let psk = daemon.trust().psk_for(&psk_ref);
    let left = deadline.saturating_duration_since(tokio::time::Instant::now());
    let pipe = WsPipe { ws };
    let (stream, noise_peer) = match crate::noise_accept::respond(
        &*identity,
        pipe,
        psk_ref,
        psk,
        DIRECT_BINDING,
        DIRECT_ROUTE,
        left.max(Duration::from_millis(1)),
        DEAD_AFTER,
    )
    .await
    {
        Ok(ok) => ok,
        Err((pipe, why)) => {
            drop(pipe);
            tracing::debug!(%peer, why = why.as_str(), "direct handshake failed");
            return Err(why.as_str());
        }
    };
    let left = deadline.saturating_duration_since(tokio::time::Instant::now());
    let Some(stream) =
        crate::trust::proof::first_message(stream, left.max(Duration::from_millis(1))).await
    else {
        tracing::debug!(%peer, "direct peer sent nothing it could prove");
        return Err("no proof");
    };
    Ok((stream, noise_peer))
}

/// Counts an authenticated session while it lives (also when its task is cancelled).
struct Counted<'a>(&'a std::sync::atomic::AtomicU32);

impl<'a> Counted<'a> {
    fn new(c: &'a std::sync::atomic::AtomicU32) -> Self {
        c.fetch_add(1, Ordering::Relaxed);
        Self(c)
    }
}

impl Drop for Counted<'_> {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::Relaxed);
    }
}

/// One Noise message per binary WebSocket message (the server side of the client's pipe).
struct WsPipe {
    ws: Ws,
}

fn other(e: impl std::fmt::Display) -> io::Error {
    io::Error::other(format!("direct: {e}"))
}

impl MessagePipe for WsPipe {
    fn poll_recv(&mut self, cx: &mut Context<'_>) -> Poll<io::Result<Option<Vec<u8>>>> {
        loop {
            match std::task::ready!(Pin::new(&mut self.ws).poll_next(cx)) {
                Some(Ok(Message::Binary(b))) => return Poll::Ready(Ok(Some(b.to_vec()))),
                Some(Ok(Message::Close(_))) | None => return Poll::Ready(Ok(None)),
                // Control text after `open` is a protocol error.
                Some(Ok(Message::Text(_))) => {
                    return Poll::Ready(Err(io::Error::new(
                        io::ErrorKind::InvalidData,
                        "direct: text after open",
                    )));
                }
                Some(Ok(_)) => {}
                Some(Err(e)) => return Poll::Ready(Err(other(e))),
            }
        }
    }

    fn poll_ready(&mut self, cx: &mut Context<'_>, _len: usize) -> Poll<io::Result<()>> {
        Pin::new(&mut self.ws).poll_ready(cx).map_err(other)
    }

    fn send(&mut self, message: Vec<u8>) -> io::Result<()> {
        Pin::new(&mut self.ws)
            .start_send(Message::Binary(message.into()))
            .map_err(other)
    }

    fn poll_flush(&mut self, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.ws).poll_flush(cx).map_err(other)
    }

    fn poll_close(&mut self, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.ws).poll_close(cx).map_err(other)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rate_limit_refills_and_slots_free_on_drop() {
        let l = Arc::new(Limits::new(3.0, 1000.0));
        let ip: IpAddr = "10.0.0.1".parse().unwrap();
        let a = l.admit(ip).unwrap();
        let b = l.admit(ip).unwrap();
        drop((a, b));
        let l = Arc::new(Limits::new(2.0, 0.0));
        let _a = l.admit(ip).unwrap();
        let _b = l.admit(ip).unwrap();
        assert!(l.admit(ip).is_none(), "bucket empty");
        // Another address has its own bucket.
        assert!(l.admit("10.0.0.2".parse().unwrap()).is_some());
    }

    #[test]
    fn per_group_preauth_cap() {
        let l = Arc::new(Limits::new(1000.0, 0.0));
        let ip: IpAddr = "10.0.0.3".parse().unwrap();
        let held: Vec<_> = (0..Limits::PER_GROUP_PREAUTH)
            .map(|_| l.admit(ip).unwrap())
            .collect();
        assert!(l.admit(ip).is_none());
        drop(held);
        assert!(l.admit(ip).is_some());
    }

    #[test]
    fn sources_group_by_host() {
        let l = Limits::default();
        l.set_local(&["100.101.102.103".parse().unwrap()]);
        let g = |s: &str| l.group(s.parse().unwrap());
        // Any loopback source and this machine's own addresses share one allowance.
        assert_eq!(g("127.0.0.2"), SourceGroup::Local);
        assert_eq!(g("127.9.9.9"), SourceGroup::Local);
        assert_eq!(g("::1"), SourceGroup::Local);
        assert_eq!(g("100.101.102.103"), SourceGroup::Local);
        assert_eq!(g("::ffff:127.0.0.5"), SourceGroup::Local);
        // An IPv6 host by its /64.
        assert_eq!(g("2001:db8:1:2::1"), g("2001:db8:1:2:ffff::9"));
        assert_ne!(g("2001:db8:1:2::1"), g("2001:db8:1:3::1"));
        assert_ne!(g("192.168.1.2"), g("192.168.1.3"));
        // So many loopback addresses get one group's cap, not eight times it.
        let l = Arc::new(Limits::new(1000.0, 0.0));
        let held: Vec<_> = (2..40u8)
            .filter_map(|i| l.admit(IpAddr::from([127, 0, 0, i])))
            .collect();
        assert_eq!(held.len() as u32, Limits::PER_GROUP_PREAUTH);
    }

    #[test]
    fn a_full_table_evicts_the_busiest_group_not_the_newcomer() {
        let l = Arc::new(Limits::new(1000.0, 0.0));
        let groups = Limits::MAX_PREAUTH / Limits::PER_GROUP_PREAUTH;
        let mut held = Vec::new();
        for g in 0..groups {
            for _ in 0..Limits::PER_GROUP_PREAUTH {
                held.push(l.admit(IpAddr::from([10, 1, 0, g as u8])).unwrap());
            }
        }
        // A fresh client still gets in, and the oldest socket of a full group is told to go.
        let fresh = l
            .admit("192.168.7.7".parse().unwrap())
            .expect("newcomer admitted");
        use futures::FutureExt;
        let gone: Vec<usize> = (0..held.len())
            .filter(|i| held[*i].evicted().now_or_never().is_some())
            .collect();
        assert_eq!(gone.len(), 1, "exactly one old socket evicted");
        drop(held.remove(gone[0]));
        // The attacker's groups cannot push back in: no group holds more than theirs would.
        assert!(l.admit(IpAddr::from([10, 1, 0, 0])).is_none());
        assert!(l.admit(IpAddr::from([10, 1, 0, 1])).is_none());
        assert!(fresh.evicted().now_or_never().is_none());
        drop((held, fresh));
        assert_eq!(l.inner.lock().total, 0);
    }
}
