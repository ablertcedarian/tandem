//! The browser transport's logic without I/O (`docs/M5-INTERFACES.md` §3.2, §3.4, §10): relay
//! `open` with the route grant, Noise_IKpsk2 as initiator (one Noise message per binary
//! WebSocket message), then the L2 mux. The wasm-bindgen layer (`web.rs`) only moves bytes
//! between this and a browser `WebSocket`; everything here also runs (and is tested) natively.
//!
//! Mirrors of native code, kept equal by tests against the native crates (which do not build
//! for `wasm32` because of their tokio transports): [`prologue`], [`derive_psk`], [`sas_code`]
//! (`tandem_wire::noise`), [`pack_batch`] (`tandem_client::link`).

use std::collections::{HashMap, VecDeque};

use bytes::{Bytes, BytesMut};
use data_encoding::BASE64URL_NOPAD;
use tandem_mux::mux::DEAD_AFTER_RELAY_MS;
use tandem_mux::{CONTROL_CHANNEL, Frame, Mux, MuxEvent, Priority, Side};
use tandem_proto::channels::{CONTROL_LABEL, ChannelClass, client_class};
use tandem_proto::relay::{
    CONNECT_PATH, ClientCtl, ConnectRefusal, InviteLink, PairingLink, RelayToClient,
    SELF_RECONNECT_MS, canonical_host, link_routes, route_binding, route_url_ok,
};
use tandem_proto::{ClientMsg, RouteHint, RouteKind, RouteVia, codec};

/// A direct session is dead after this much silence (SPEC §3; the relay's is 25 s).
pub const DEAD_AFTER_DIRECT_MS: u64 = 30_000;

/// Wire caps this core supports (`tandem_proto::caps`): the L2 channel plan only.
pub const CORE_CAPS: &[&str] = &[tandem_proto::caps::CHANNELS];

pub const NOISE_PARAMS: &str = "Noise_IKpsk2_25519_ChaChaPoly_BLAKE2s";
pub const MAX_NOISE_MSG: usize = 65_535;
pub const TAG_LEN: usize = 16;
pub const MAX_NOISE_PLAINTEXT: usize = MAX_NOISE_MSG - TAG_LEN;
/// Transport messages per direction before the session must be renewed (no in-band rekey).
pub const MAX_NOISE_MESSAGES: u64 = 1 << 32;
const PSK_SALT: &[u8] = b"tandem-psk-v1";

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum CoreError {
    #[error("bad link: {0}")]
    BadLink(String),
    #[error("noise: {0}")]
    Noise(String),
    #[error("protocol: {0}")]
    Protocol(String),
    #[error("not connected")]
    NotOpen,
}

impl From<snow::Error> for CoreError {
    fn from(e: snow::Error) -> Self {
        Self::Noise(e.to_string())
    }
}

/// Which secret keys the psk (`tandem_wire::PskRef`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Psk {
    Device(String),
    Pairing(String),
    Invite(String),
}

impl Psk {
    fn label(&self) -> (&'static [u8], &str) {
        match self {
            Self::Device(id) => (b"device", id),
            Self::Pairing(id) => (b"pairing", id),
            Self::Invite(id) => (b"invite", id),
        }
    }
}

/// `daemon_id || relay_host`, each u16-length-prefixed (`tandem_wire::noise::prologue`).
pub fn prologue(daemon_id: &str, relay_host: &str) -> Vec<u8> {
    let mut out = Vec::with_capacity(4 + daemon_id.len() + relay_host.len());
    for part in [daemon_id, relay_host] {
        let len = u16::try_from(part.len()).unwrap_or(u16::MAX);
        out.extend_from_slice(&len.to_be_bytes());
        out.extend_from_slice(&part.as_bytes()[..usize::from(len)]);
    }
    out
}

/// `HKDF-SHA256(salt = "tandem-psk-v1", ikm = secret, info = label || 0 || id)`
/// (`tandem_wire::derive_psk`).
pub fn derive_psk(secret: &[u8; 32], which: &Psk) -> [u8; 32] {
    let (label, id) = which.label();
    let mut info = Vec::with_capacity(label.len() + 1 + id.len());
    info.extend_from_slice(label);
    info.push(0);
    info.extend_from_slice(id.as_bytes());
    let hk = hkdf::Hkdf::<sha2::Sha256>::new(Some(PSK_SALT), secret);
    let mut out = [0u8; 32];
    if hk.expand(&info, &mut out).is_err() {
        out = [0u8; 32];
    }
    out
}

/// 6 Crockford characters of `SHA-256("tandem-sas-v1\0" || h)` (`tandem_wire::sas_code`).
pub fn sas_code(handshake_hash: &[u8]) -> String {
    use sha2::Digest;
    const ALPHABET: &[u8; 32] = b"0123456789ABCDEFGHJKMNPQRSTVWXYZ";
    let mut h = sha2::Sha256::new();
    h.update(b"tandem-sas-v1\0");
    h.update(handshake_hash);
    let d = h.finalize();
    let v = u32::from_be_bytes([d[0], d[1], d[2], d[3]]) >> 2;
    (0..6)
        .map(|i| ALPHABET[((v >> (5 * (5 - i))) & 0x1f) as usize] as char)
        .collect()
}

/// `u32 count | (u32 len | bytes)*`, little endian (`tandem_client::link::pack_batch`).
pub fn pack_batch(payloads: &[Bytes]) -> Vec<u8> {
    let total: usize = payloads.iter().map(|p| 4 + p.len()).sum();
    let mut out = Vec::with_capacity(4 + total);
    out.extend_from_slice(&(payloads.len() as u32).to_le_bytes());
    for p in payloads {
        out.extend_from_slice(&(p.len() as u32).to_le_bytes());
        out.extend_from_slice(p);
    }
    out
}

fn params() -> Result<snow::params::NoiseParams, CoreError> {
    NOISE_PARAMS
        .parse()
        .map_err(|e: snow::Error| CoreError::Noise(e.to_string()))
}

/// A fresh X25519 keypair `(private, public)` for a guest or device.
pub fn generate_keypair() -> Result<([u8; 32], [u8; 32]), CoreError> {
    let kp = snow::Builder::new(params()?).generate_keypair()?;
    let private = kp
        .private
        .as_slice()
        .try_into()
        .map_err(|_| CoreError::Noise("key length".into()))?;
    let public = kp
        .public
        .as_slice()
        .try_into()
        .map_err(|_| CoreError::Noise("key length".into()))?;
    Ok((private, public))
}

/// How to reach one daemon (`tandem_client::routes::Target`): its routes in priority order
/// and this device's credentials.
#[derive(Clone)]
pub struct Route {
    pub routes: Vec<RouteHint>,
    pub daemon_id: String,
    pub daemon_static: [u8; 32],
    pub grant: String,
    pub psk: Psk,
    pub secret: [u8; 32],
    pub client_private: [u8; 32],
}

impl std::fmt::Debug for Route {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Route")
            .field("routes", &self.routes)
            .field("daemon_id", &self.daemon_id)
            .field("psk", &self.psk)
            .finish_non_exhaustive()
    }
}

/// The relay as a route.
pub fn relay_route(url: &str) -> RouteHint {
    RouteHint {
        kind: RouteKind::Relay,
        via: RouteVia::Relay,
        url: url.to_owned(),
    }
}

/// The routes a page can open: from an `https:` page (`secure`), browsers block `ws://` to
/// anything but loopback (mixed content), so only `wss://` routes (the relay, or a direct
/// listener with a certificate, `network.direct.tls_*`) and loopback remain. Well-formed
/// routes only, priority order kept.
pub fn browser_routes(routes: &[RouteHint], secure: bool) -> Vec<RouteHint> {
    routes
        .iter()
        .filter(|r| route_url_ok(&r.url))
        .filter(|r| {
            let lower = r.url.to_ascii_lowercase();
            if !secure || lower.starts_with("wss://") {
                return true;
            }
            let host = canonical_host(&r.url).unwrap_or_default();
            let host = match host.strip_prefix('[') {
                Some(v6) => format!("[{}]", v6.split(']').next().unwrap_or_default()),
                None => host.split(':').next().unwrap_or_default().to_owned(),
            };
            let host = host.as_str();
            matches!(host, "localhost" | "127.0.0.1" | "[::1]")
        })
        .cloned()
        .collect()
}

/// Routes from a link or a stored record: its `r` list plus its `relay`, well-formed, in
/// default priority order.
pub fn clean_routes(relay: &str, r: &[RouteHint]) -> Vec<RouteHint> {
    link_routes(relay, r)
        .into_iter()
        .filter(|x| route_url_ok(&x.url))
        .collect()
}

/// The guest key store's enrollment record (`enrollment:<daemon_id>`, M5-INTERFACES §10.1),
/// flattened: `{relay, routes?, daemon_id, dk, enrollment: {device_id, device_secret, grant, ..}}`.
#[derive(Debug, Clone)]
pub struct StoredEnrollment {
    pub relay: String,
    /// Routes from the link, later replaced by each `Welcome.routes` (M5 §15).
    pub routes: Vec<RouteHint>,
    pub daemon_id: String,
    pub dk: String,
    pub device_id: String,
    pub device_secret: String,
    pub grant: String,
    /// The user's own routes and order (`prefs` in the record, M5 §15.7).
    pub prefs: tandem_proto::relay::RoutePrefs,
}

/// The route of an enrolled reconnect: the device psk and the pinned daemon key from the
/// record, which must be the one stored for `daemon_id`.
pub fn route_from_enrollment(
    e: &StoredEnrollment,
    daemon_id: &str,
    client_private: [u8; 32],
) -> Result<Route, CoreError> {
    if e.daemon_id != daemon_id {
        return Err(CoreError::BadLink(
            "the stored enrollment is for another daemon".into(),
        ));
    }
    if e.device_id.is_empty() || e.grant.is_empty() {
        return Err(CoreError::BadLink(
            "the stored enrollment is incomplete".into(),
        ));
    }
    let routes = e.prefs.apply(&clean_routes(&e.relay, &e.routes));
    if routes.is_empty() {
        return Err(CoreError::BadLink(
            "the stored enrollment has no route to the daemon".into(),
        ));
    }
    Ok(Route {
        routes,
        daemon_id: e.daemon_id.clone(),
        daemon_static: key32(&e.dk, "dk")?,
        grant: e.grant.clone(),
        psk: Psk::Device(e.device_id.clone()),
        secret: key32(&e.device_secret, "device_secret")?,
        client_private,
    })
}

pub fn key32(s: &str, what: &str) -> Result<[u8; 32], CoreError> {
    BASE64URL_NOPAD
        .decode(s.trim_end_matches('=').as_bytes())
        .ok()
        .and_then(|b| b.try_into().ok())
        .ok_or_else(|| CoreError::BadLink(format!("{what} is not 32 bytes of base64url")))
}

/// Parses an invite (`https://<origin>/j#…`, `tandem://join#…`), a pairing link
/// (`tandem://pair#…`) or a bare fragment (the guest page reads `location.hash`).
pub fn route_from_link(link: &str, client_private: [u8; 32]) -> Result<Route, CoreError> {
    let link = link.trim();
    let (head, fragment) = match link.split_once('#') {
        Some((h, f)) => (h.to_ascii_lowercase(), f),
        None => (String::new(), link),
    };
    let json = BASE64URL_NOPAD
        .decode(fragment.trim_end_matches('=').as_bytes())
        .map_err(|_| CoreError::BadLink("fragment is not base64url".into()))?;
    let bad = |e: serde_json::Error| CoreError::BadLink(e.to_string());
    if head == "tandem://pair" {
        let p: PairingLink = serde_json::from_slice(&json).map_err(bad)?;
        return Ok(Route {
            routes: non_empty(clean_routes(&p.relay, &p.r))?,
            daemon_id: p.d,
            daemon_static: key32(&p.dk, "dk")?,
            grant: p.g,
            psk: Psk::Pairing(p.p),
            secret: key32(&p.s, "s")?,
            client_private,
        });
    }
    let i: InviteLink = serde_json::from_slice(&json).map_err(bad)?;
    if i.v != 1 {
        return Err(CoreError::BadLink(format!("invite link version {}", i.v)));
    }
    Ok(Route {
        routes: non_empty(clean_routes(&i.relay, &i.r))?,
        daemon_id: i.d,
        daemon_static: key32(&i.dk, "dk")?,
        grant: i.g,
        psk: Psk::Invite(i.i),
        secret: key32(&i.s, "s")?,
        client_private,
    })
}

fn non_empty(routes: Vec<RouteHint>) -> Result<Vec<RouteHint>, CoreError> {
    if routes.is_empty() {
        return Err(CoreError::BadLink(
            "the link names no route to the daemon".into(),
        ));
    }
    Ok(routes)
}

/// What the WebSocket must send next.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum WsOut {
    Text(String),
    Binary(Vec<u8>),
}

/// What happened, for the embedding layer.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CoreEvent {
    /// Handshake done: L3 may flow (send `Hello` now).
    Open,
    Refused(ConnectRefusal),
    /// The session is over (protocol error, dead peer, message limit); reconnect for a new one.
    Closed(String),
    /// A daemon-opened raw channel (PTY view), by its OPEN label.
    ChannelOpened(String),
    ChannelData(String, Bytes),
    ChannelClosed(String),
}

enum Phase {
    /// Waiting for the WebSocket, then for `opened`.
    Opening,
    Handshake(Box<snow::HandshakeState>),
    Open(Box<snow::TransportState>),
    Closed,
}

/// One connection attempt through the relay. Feed it WebSocket events; drain [`Core::poll_ws`],
/// [`Core::take_batch`] and [`Core::poll_event`] after each.
pub struct Core {
    route: Route,
    /// The route this attempt takes.
    via: RouteHint,
    host: String,
    phase: Phase,
    mux: Mux,
    rx: BytesMut,
    out: VecDeque<WsOut>,
    batch: Vec<Bytes>,
    events: VecDeque<CoreEvent>,
    raw: HashMap<u32, String>,
    raw_by_label: HashMap<String, u32>,
    /// The channel the daemon opened as `tandem.control` (`channels.v1`), if any.
    control: Option<u32>,
    sas: Option<String>,
    sent: u64,
    received: u64,
    /// `Closed` was reported.
    failed: bool,
    /// Planned renewal (M5 §3.3): `reconnect_in_ms` of a relay `goaway` not yet scheduled,
    /// and the time (ms, the embedder's clock) at which this splice ends itself so the
    /// embedder reconnects; first set to `SELF_RECONNECT_MS` after the first tick.
    goaway_in: Option<u64>,
    goaway_seen: bool,
    renew_at: Option<u64>,
    self_reconnect_ms: u64,
}

impl std::fmt::Debug for Core {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Core")
            .field("route", &self.route)
            .field("open", &self.is_open())
            .finish_non_exhaustive()
    }
}

impl Core {
    /// An attempt over the route's first route.
    pub fn new(route: Route) -> Result<Self, CoreError> {
        let via = route
            .routes
            .first()
            .cloned()
            .ok_or_else(|| CoreError::BadLink("no route".into()))?;
        Self::over(route, via)
    }

    /// An attempt over `via` (direct: prologue binding `direct`, no hourly renewal; relay:
    /// the relay's canonical host).
    pub fn over(route: Route, via: RouteHint) -> Result<Self, CoreError> {
        if !route_url_ok(&via.url) {
            return Err(CoreError::BadLink(format!("bad route {}", via.url)));
        }
        let host = route_binding(&via).ok_or_else(|| CoreError::BadLink("route url".into()))?;
        let mut mux = Mux::new(Side::Client);
        let direct = via.kind == RouteKind::Direct;
        mux.set_dead_after(if direct {
            DEAD_AFTER_DIRECT_MS
        } else {
            DEAD_AFTER_RELAY_MS
        });
        Ok(Self {
            route,
            via,
            host,
            phase: Phase::Opening,
            mux,
            rx: BytesMut::new(),
            out: VecDeque::new(),
            batch: Vec::new(),
            events: VecDeque::new(),
            raw: HashMap::new(),
            raw_by_label: HashMap::new(),
            control: None,
            sas: None,
            sent: 0,
            received: 0,
            failed: false,
            goaway_in: None,
            goaway_seen: false,
            renew_at: None,
            // Direct connections have no hourly cut to get ahead of.
            self_reconnect_ms: if direct { u64::MAX } else { SELF_RECONNECT_MS },
        })
    }

    /// The route this attempt takes.
    pub fn via(&self) -> &RouteHint {
        &self.via
    }

    /// Overrides the 58-minute self-reconnect (tests).
    pub fn set_self_reconnect_ms(&mut self, ms: u64) {
        self.self_reconnect_ms = ms;
    }

    /// `wss://relay/v1/connect?d=<daemon_id>` (the direct listener serves the same path).
    pub fn connect_url(&self) -> String {
        format!(
            "{}{CONNECT_PATH}?d={}",
            self.via.url.trim_end_matches('/'),
            self.route.daemon_id
        )
    }

    pub fn route(&self) -> &Route {
        &self.route
    }

    pub fn is_open(&self) -> bool {
        matches!(self.phase, Phase::Open(_))
    }

    /// The SAS of the finished handshake (pairing and knock screens).
    pub fn sas(&self) -> Option<&str> {
        self.sas.as_deref()
    }

    fn fail(&mut self, why: impl Into<String>) {
        self.phase = Phase::Closed;
        if !self.failed {
            self.failed = true;
            self.events.push_back(CoreEvent::Closed(why.into()));
        }
    }

    /// The WebSocket opened: present the grant.
    pub fn on_ws_open(&mut self) {
        let open = ClientCtl::Open {
            grant: self.route.grant.clone(),
            version: env!("CARGO_PKG_VERSION").into(),
        };
        self.out.push_back(WsOut::Text(
            serde_json::to_string(&open).unwrap_or_default(),
        ));
    }

    pub fn on_text(&mut self, text: &str) {
        match serde_json::from_str::<RelayToClient>(text) {
            Ok(RelayToClient::Opened) if matches!(self.phase, Phase::Opening) => {
                if let Err(e) = self.start_handshake() {
                    self.fail(e.to_string());
                }
            }
            Ok(RelayToClient::Refused { reason }) => {
                self.events.push_back(CoreEvent::Refused(reason));
                self.fail(format!("relay refused: {reason:?}"));
            }
            // The relay renews its sockets: end this splice `reconnect_in_ms` from now (at
            // the next tick) and let the embedding layer reconnect; only the first counts.
            Ok(RelayToClient::Goaway {
                reconnect_in_ms, ..
            }) => {
                if !self.goaway_seen {
                    self.goaway_seen = true;
                    self.goaway_in = Some(u64::from(reconnect_in_ms));
                }
            }
            _ => self.fail("unexpected relay message"),
        }
    }

    fn start_handshake(&mut self) -> Result<(), CoreError> {
        let psk = derive_psk(&self.route.secret, &self.route.psk);
        let mut hs = snow::Builder::new(params()?)
            .local_private_key(&self.route.client_private)?
            .remote_public_key(&self.route.daemon_static)?
            .psk(2, &psk)?
            .prologue(&prologue(&self.route.daemon_id, &self.host))?
            .build_initiator()?;
        let mut m1 = vec![0u8; MAX_NOISE_MSG];
        let n = hs.write_message(&[], &mut m1)?;
        m1.truncate(n);
        self.out.push_back(WsOut::Binary(m1));
        self.phase = Phase::Handshake(Box::new(hs));
        Ok(())
    }

    /// One binary WebSocket message (one Noise message).
    pub fn on_binary(&mut self, data: &[u8], now_ms: u64) {
        let phase = std::mem::replace(&mut self.phase, Phase::Closed);
        match phase {
            Phase::Handshake(mut hs) => {
                let mut scratch = vec![0u8; MAX_NOISE_MSG];
                let done = hs
                    .read_message(data, &mut scratch)
                    .map_err(CoreError::from)
                    .and_then(|_| {
                        let h = hs.get_handshake_hash().to_vec();
                        Ok((h, hs.into_transport_mode()?))
                    });
                match done {
                    Ok((h, t)) => {
                        self.sas = Some(sas_code(&h));
                        self.phase = Phase::Open(Box::new(t));
                        self.events.push_back(CoreEvent::Open);
                    }
                    Err(e) => self.fail(format!("handshake: {e}")),
                }
            }
            Phase::Open(mut t) => {
                self.received += 1;
                if self.received > MAX_NOISE_MESSAGES {
                    self.fail("noise message limit");
                    return;
                }
                let mut plain = vec![0u8; data.len()];
                match t.read_message(data, &mut plain) {
                    Ok(n) => {
                        self.phase = Phase::Open(t);
                        self.rx.extend_from_slice(&plain[..n]);
                        if let Err(e) = self.on_frames(now_ms) {
                            self.fail(e.to_string());
                        }
                    }
                    Err(e) => self.fail(format!("decrypt: {e}")),
                }
            }
            other => {
                self.phase = other;
                self.fail("binary data before the handshake");
            }
        }
    }

    fn on_frames(&mut self, now_ms: u64) -> Result<(), CoreError> {
        while let Some(frame) =
            Frame::decode(&mut self.rx).map_err(|e| CoreError::Protocol(e.to_string()))?
        {
            if frame.flags.contains(tandem_mux::Flags::COMPRESSED) {
                // This build never offers `zstd`.
                return Err(CoreError::Protocol("compressed frame".into()));
            }
            self.mux
                .handle_frame(frame, now_ms)
                .map_err(|e| CoreError::Protocol(e.to_string()))?;
        }
        self.mux_events();
        Ok(())
    }

    fn mux_events(&mut self) {
        while let Some(ev) = self.mux.poll_event() {
            match ev {
                MuxEvent::Message {
                    channel, payload, ..
                } if self.raw.contains_key(&channel) => {
                    let label = self.raw[&channel].clone();
                    self.events
                        .push_back(CoreEvent::ChannelData(label, payload));
                }
                MuxEvent::Message {
                    channel, payload, ..
                } => {
                    let _ = self.mux.consumed(channel, payload.len() as u32);
                    self.batch.push(payload);
                }
                MuxEvent::Opened {
                    channel,
                    options,
                    label,
                } => {
                    let _ = self.mux.accept(channel);
                    let label = String::from_utf8_lossy(&label).into_owned();
                    if options.priority >= Priority::Pty {
                        self.raw_by_label.insert(label.clone(), channel);
                        self.raw.insert(channel, label.clone());
                        self.events.push_back(CoreEvent::ChannelOpened(label));
                    } else if label == CONTROL_LABEL {
                        self.control = Some(channel);
                    }
                }
                MuxEvent::Closed { channel } => {
                    if self.control == Some(channel) {
                        self.control = None;
                    }
                    if let Some(label) = self.raw.remove(&channel) {
                        self.raw_by_label.remove(&label);
                        self.events.push_back(CoreEvent::ChannelClosed(label));
                    }
                }
                MuxEvent::Goaway { payload } => {
                    if !payload.is_empty() {
                        self.batch.push(payload);
                    }
                }
                MuxEvent::PeerDead => self.fail("daemon stopped responding"),
                MuxEvent::Accepted { .. } | MuxEvent::Rtt { .. } | MuxEvent::ProbeAcked { .. } => {}
            }
        }
    }

    /// Queues one L3 payload: secret-class messages (and everything before the daemon opened
    /// its control channel) on channel 0, the rest on the control channel.
    pub fn send(&mut self, payload: Bytes) -> Result<(), CoreError> {
        if !self.is_open() {
            return Err(CoreError::NotOpen);
        }
        let decoded = codec::decode::<ClientMsg>(&payload);
        // The Hello offers only what this core speaks: the channel plan, never `zstd` (this
        // build has no zstd decoder; M5-INTERFACES §1.1 "a client that cannot run zstd just
        // omits the cap"), whatever the UI put in it.
        if let Ok(ClientMsg::Hello(mut hello)) = decoded {
            hello.caps.retain(|c| CORE_CAPS.contains(&c.as_str()));
            let payload = codec::encode(&ClientMsg::Hello(hello))
                .map_err(|e| CoreError::Protocol(e.to_string()))?;
            return self
                .mux
                .send(CONTROL_CHANNEL, payload.into(), false)
                .map_err(|e| CoreError::Protocol(e.to_string()));
        }
        let channel = match (self.control, decoded) {
            (Some(ch), Ok(msg)) if client_class(&msg) == ChannelClass::Control => ch,
            _ => CONTROL_CHANNEL,
        };
        self.mux
            .send(channel, payload, false)
            .map_err(|e| CoreError::Protocol(e.to_string()))
    }

    pub fn channel_send(&mut self, label: &str, data: Bytes) -> bool {
        match self.raw_by_label.get(label) {
            Some(&ch) => self.mux.send(ch, data, false).is_ok(),
            None => false,
        }
    }

    pub fn channel_ack(&mut self, label: &str, bytes: u32) -> bool {
        match self.raw_by_label.get(label) {
            Some(&ch) => self.mux.consumed(ch, bytes).is_ok(),
            None => false,
        }
    }

    pub fn channel_close(&mut self, label: &str) -> bool {
        match self.raw_by_label.remove(label) {
            Some(ch) => {
                self.raw.remove(&ch);
                self.mux.close(ch).is_ok()
            }
            None => false,
        }
    }

    /// Keepalive: the mux PINGs after 10 s idle and declares the peer dead after 25 s.
    pub fn tick(&mut self, now_ms: u64) {
        if self.failed {
            return;
        }
        let mut at = *self
            .renew_at
            .get_or_insert(now_ms.saturating_add(self.self_reconnect_ms));
        if let Some(d) = self.goaway_in.take() {
            at = at.min(now_ms.saturating_add(d));
            self.renew_at = Some(at);
        }
        if now_ms >= at {
            let why = if self.goaway_seen {
                "relay goaway: reconnecting"
            } else {
                "self reconnect"
            };
            self.fail(why);
            return;
        }
        if self.is_open() {
            self.mux.on_tick(now_ms);
            self.mux_events();
        }
    }

    /// The next message for the WebSocket: control text, the handshake, or mux frames sealed
    /// into Noise messages of at most [`MAX_NOISE_PLAINTEXT`] bytes.
    pub fn poll_ws(&mut self) -> Option<WsOut> {
        if let Some(m) = self.out.pop_front() {
            return Some(m);
        }
        let Phase::Open(t) = &mut self.phase else {
            return None;
        };
        let mut plain = BytesMut::new();
        while plain.len() < MAX_NOISE_PLAINTEXT - tandem_mux::MAX_PAYLOAD - 64 {
            let Some(frame) = self.mux.poll_transmit() else {
                break;
            };
            if frame.encode(&mut plain).is_err() {
                break;
            }
        }
        if plain.is_empty() {
            return None;
        }
        let mut sealed = Vec::new();
        for chunk in plain.chunks(MAX_NOISE_PLAINTEXT) {
            if self.sent >= MAX_NOISE_MESSAGES {
                self.fail("noise message limit; reconnect for fresh keys");
                return None;
            }
            let mut msg = vec![0u8; chunk.len() + TAG_LEN];
            match t.write_message(chunk, &mut msg) {
                Ok(n) => {
                    msg.truncate(n);
                    self.sent += 1;
                    sealed.push(WsOut::Binary(msg));
                }
                Err(e) => {
                    let why = format!("encrypt: {e}");
                    self.fail(why);
                    return None;
                }
            }
        }
        self.out.extend(sealed);
        self.out.pop_front()
    }

    /// Everything that arrived since the last call, as one packed batch.
    pub fn take_batch(&mut self) -> Option<Vec<u8>> {
        if self.batch.is_empty() {
            return None;
        }
        let b = std::mem::take(&mut self.batch);
        Some(pack_batch(&b))
    }

    pub fn has_batch(&self) -> bool {
        !self.batch.is_empty()
    }

    pub fn poll_event(&mut self) -> Option<CoreEvent> {
        self.events.pop_front()
    }

    /// The socket closed (`code`/`reason` from the WebSocket close).
    pub fn on_ws_close(&mut self, code: u16, reason: &str) {
        self.fail(format!("relay closed ({code}) {reason}"));
    }
}

#[cfg(all(test, not(target_arch = "wasm32")))]
mod tests {
    use super::*;

    #[test]
    fn enrollment_record_routes_with_the_device_psk() {
        let k = BASE64URL_NOPAD.encode(&[7u8; 32]);
        let rec = StoredEnrollment {
            relay: "wss://relay.example".into(),
            routes: Vec::new(),
            daemon_id: "D".into(),
            dk: k.clone(),
            device_id: "dev1".into(),
            device_secret: BASE64URL_NOPAD.encode(&[9u8; 32]),
            grant: "g.s".into(),
            prefs: Default::default(),
        };
        let r = route_from_enrollment(&rec, "D", [1; 32]).unwrap();
        assert_eq!(r.psk, Psk::Device("dev1".into()));
        // The user's own route, put first, comes before the relay.
        let mut mine = rec.clone();
        mine.prefs = tandem_proto::relay::RoutePrefs {
            extra: vec![RouteHint {
                kind: RouteKind::Direct,
                via: tandem_proto::RouteVia::Manual,
                url: "ws://127.0.0.1:9".into(),
            }],
            order: vec!["ws://127.0.0.1:9".into()],
        };
        let r2 = route_from_enrollment(&mine, "D", [1; 32]).unwrap();
        assert_eq!(r2.routes[0].url, "ws://127.0.0.1:9");
        assert_eq!(r2.routes[1].kind, RouteKind::Relay);
        assert_eq!(r.secret, [9; 32]);
        assert_eq!(r.daemon_static, [7; 32]);
        assert!(route_from_enrollment(&rec, "other", [1; 32]).is_err());
        let mut bad = rec;
        bad.device_secret = "short".into();
        assert!(route_from_enrollment(&bad, "D", [1; 32]).is_err());
    }

    fn core() -> Core {
        Core::new(Route {
            routes: vec![relay_route("wss://relay.example")],
            daemon_id: "D".into(),
            daemon_static: [1; 32],
            grant: "g".into(),
            psk: Psk::Device("x".into()),
            secret: [2; 32],
            client_private: [3; 32],
        })
        .unwrap()
    }

    fn closed(c: &mut Core) -> Option<String> {
        std::iter::from_fn(|| c.poll_event()).find_map(|e| match e {
            CoreEvent::Closed(w) => Some(w),
            _ => None,
        })
    }

    #[test]
    fn goaway_and_self_reconnect_end_the_splice() {
        let mut c = core();
        c.tick(1_000);
        c.on_text(r#"{"t":"goaway","reason":"hourly","reconnect_in_ms":500}"#);
        c.on_text(r#"{"t":"goaway","reason":"hourly","reconnect_in_ms":90000}"#);
        c.tick(1_100);
        c.tick(1_599);
        assert_eq!(closed(&mut c), None);
        c.tick(1_600);
        assert_eq!(
            closed(&mut c).as_deref(),
            Some("relay goaway: reconnecting")
        );

        let mut c = core();
        c.set_self_reconnect_ms(10_000);
        c.tick(5);
        c.tick(10_004);
        assert_eq!(closed(&mut c), None);
        c.tick(10_005);
        assert_eq!(closed(&mut c).as_deref(), Some("self reconnect"));

        // Production default: 58 minutes.
        let mut c = core();
        c.tick(0);
        c.tick(SELF_RECONNECT_MS - 1);
        assert_eq!(closed(&mut c), None);
        c.tick(SELF_RECONNECT_MS);
        assert!(closed(&mut c).is_some());
    }

    #[test]
    fn mirrors_match_the_native_implementations() {
        assert_eq!(
            prologue("D", "relay.example"),
            tandem_wire::noise::prologue("D", "relay.example")
        );
        for (mine, native) in [
            (
                Psk::Device("x".into()),
                tandem_wire::PskRef::Device("x".into()),
            ),
            (
                Psk::Pairing("x".into()),
                tandem_wire::PskRef::Pairing("x".into()),
            ),
            (
                Psk::Invite("x".into()),
                tandem_wire::PskRef::Invite("x".into()),
            ),
        ] {
            assert_eq!(
                derive_psk(&[4; 32], &mine),
                tandem_wire::derive_psk(&[4; 32], &native)
            );
        }
        assert_eq!(sas_code(&[9; 32]), tandem_wire::sas_code(&[9; 32]));
        let ps = [
            Bytes::from_static(b"ab"),
            Bytes::new(),
            Bytes::from_static(b"c"),
        ];
        assert_eq!(pack_batch(&ps), tandem_client::link::pack_batch(&ps));
        assert_eq!(MAX_NOISE_MESSAGES, tandem_proto::relay::MAX_NOISE_MESSAGES);
        assert_eq!(MAX_NOISE_MSG, tandem_wire::noise::MAX_NOISE_MSG);
    }

    fn route(daemon_static: [u8; 32]) -> Route {
        Route {
            routes: vec![relay_route("wss://Relay.Example:443")],
            daemon_id: "D".into(),
            daemon_static,
            grant: "g.s".into(),
            psk: Psk::Invite("I".into()),
            secret: [3; 32],
            client_private: generate_keypair().unwrap().0,
        }
    }

    /// The core against the native responder: open, handshake, a Hello down and frames back.
    #[test]
    fn handshake_and_mux_against_the_native_responder() {
        let (dpriv, dpub) = generate_keypair().unwrap();
        let mut core = Core::new(route(dpub)).unwrap();
        assert_eq!(core.connect_url(), "wss://Relay.Example:443/v1/connect?d=D");
        core.on_ws_open();
        let Some(WsOut::Text(open)) = core.poll_ws() else {
            panic!()
        };
        assert!(open.contains("\"t\":\"open\"") && open.contains("g.s"));
        core.on_text(r#"{"t":"opened"}"#);
        let Some(WsOut::Binary(m1)) = core.poll_ws() else {
            panic!()
        };
        let keys = tandem_wire::NoiseKeys {
            local_private: dpriv,
            remote_public: None,
            psk: tandem_wire::derive_psk(&[3; 32], &tandem_wire::PskRef::Invite("I".into())),
            prologue: tandem_wire::noise::prologue("D", "relay.example"),
        };
        let mut hs = tandem_wire::NoiseHandshake::responder(&keys).unwrap();
        hs.read_message(&m1).unwrap();
        let m2 = hs.write_message(&[]).unwrap();
        let daemon_sas = tandem_wire::sas_code(&hs.handshake_hash());
        let mut daemon = hs.into_session().unwrap();
        core.on_binary(&m2, 0);
        assert_eq!(core.poll_event(), Some(CoreEvent::Open));
        assert_eq!(core.sas(), Some(daemon_sas.as_str()));

        // A Hello goes out on channel 0 inside one Noise message.
        let hello = codec::encode(&ClientMsg::Hello(tandem_proto::Hello {
            proto_min: tandem_proto::PROTO_VERSION,
            proto_max: tandem_proto::PROTO_VERSION,
            client_version: "t".into(),
            caps: Vec::new(),
            device: tandem_proto::DeviceInfo {
                name: "guest".into(),
                kind: tandem_proto::ClientKind::Web,
                platform: "web".into(),
            },
            resume: Vec::new(),
        }))
        .unwrap();
        core.send(hello.clone().into()).unwrap();
        let Some(WsOut::Binary(sealed)) = core.poll_ws() else {
            panic!()
        };
        let mut plain = Vec::new();
        daemon.decrypt(&sealed, &mut plain).unwrap();
        let mut buf = BytesMut::from(&plain[..]);
        let f = Frame::decode(&mut buf).unwrap().unwrap();
        assert_eq!(f.channel, CONTROL_CHANNEL);
        assert_eq!(&f.payload[..], &hello[..]);

        // Two payloads back from the daemon arrive as one packed batch.
        let mut dmux = Mux::new(Side::Daemon);
        dmux.send(CONTROL_CHANNEL, Bytes::from_static(b"one"), false)
            .unwrap();
        dmux.send(CONTROL_CHANNEL, Bytes::from_static(b"two"), false)
            .unwrap();
        let mut down = BytesMut::new();
        while let Some(f) = dmux.poll_transmit() {
            f.encode(&mut down).unwrap();
        }
        let mut msg = Vec::new();
        daemon.encrypt(&down, &mut msg).unwrap();
        core.on_binary(&msg, 1);
        let batch = core.take_batch().unwrap();
        let parts = tandem_client::link::unpack_batch(&batch).unwrap();
        assert_eq!(parts, vec![&b"one"[..], &b"two"[..]]);

        // Silence past 25 s is a dead peer.
        core.tick(1_000);
        core.tick(1 + DEAD_AFTER_RELAY_MS + 10_000);
        assert!(matches!(core.poll_event(), Some(CoreEvent::Closed(_))));
    }

    #[test]
    fn a_wrong_psk_fails_the_handshake() {
        let (dpriv, dpub) = generate_keypair().unwrap();
        let mut core = Core::new(route(dpub)).unwrap();
        core.on_ws_open();
        core.poll_ws();
        core.on_text(r#"{"t":"opened"}"#);
        let Some(WsOut::Binary(m1)) = core.poll_ws() else {
            panic!()
        };
        let keys = tandem_wire::NoiseKeys {
            local_private: dpriv,
            remote_public: None,
            psk: [0; 32],
            prologue: tandem_wire::noise::prologue("D", "relay.example"),
        };
        let mut hs = tandem_wire::NoiseHandshake::responder(&keys).unwrap();
        let _ = hs.read_message(&m1);
        let m2 = hs.write_message(&[]).unwrap();
        core.on_binary(&m2, 0);
        let ev = core.poll_event();
        assert!(matches!(ev, Some(CoreEvent::Closed(_))), "{ev:?}");
        assert!(core.send(Bytes::from_static(b"x")).is_err());
    }

    #[test]
    fn refusals_and_links() {
        let (_, dpub) = generate_keypair().unwrap();
        let mut core = Core::new(route(dpub)).unwrap();
        core.on_text(r#"{"t":"refused","reason":"offline"}"#);
        assert_eq!(
            core.poll_event(),
            Some(CoreEvent::Refused(ConnectRefusal::Offline))
        );
        let i = InviteLink {
            v: 1,
            relay: "wss://relay.example".into(),
            d: "D".into(),
            dk: BASE64URL_NOPAD.encode(&[1; 32]),
            i: "I".into(),
            s: BASE64URL_NOPAD.encode(&[2; 32]),
            g: "g".into(),
            n: "box".into(),
            role: tandem_proto::Role::Viewer,
            exp: 9,
            r: Vec::new(),
        };
        let frag = BASE64URL_NOPAD.encode(&serde_json::to_vec(&i).unwrap());
        for link in [
            format!("https://guest.example/j#{frag}"),
            frag.clone(),
            format!("tandem://join#{frag}"),
        ] {
            let r = route_from_link(&link, [5; 32]).unwrap();
            assert_eq!(r.psk, Psk::Invite("I".into()));
            assert_eq!(r.secret, [2; 32]);
        }
        assert!(route_from_link("#nope", [5; 32]).is_err());
    }

    fn direct(url: &str, via: RouteVia) -> RouteHint {
        RouteHint {
            kind: RouteKind::Direct,
            via,
            url: url.into(),
        }
    }

    #[test]
    fn https_pages_keep_only_wss_and_loopback_routes() {
        let routes = vec![
            direct("ws://127.0.0.1:47821", RouteVia::Loopback),
            direct("ws://192.168.1.2:47821", RouteVia::Lan),
            direct("ws://100.101.102.103:47821", RouteVia::Tailscale),
            direct("wss://devbox.tail1234.ts.net:47821", RouteVia::MagicDns),
            relay_route("wss://relay.example"),
        ];
        let urls = |v: Vec<RouteHint>| v.into_iter().map(|r| r.url).collect::<Vec<_>>();
        assert_eq!(
            urls(browser_routes(&routes, true)),
            vec![
                "ws://127.0.0.1:47821",
                "wss://devbox.tail1234.ts.net:47821",
                "wss://relay.example"
            ]
        );
        assert_eq!(browser_routes(&routes, false).len(), 5);
    }

    /// A direct route: the URL is the listener's, the prologue binds `direct`, no hourly
    /// renewal, and the handshake completes against the native responder.
    #[test]
    fn direct_routes_bind_direct_and_never_self_reconnect() {
        let (dpriv, dpub) = generate_keypair().unwrap();
        let mut r = route(dpub);
        r.routes = vec![direct("ws://100.101.102.103:47821", RouteVia::Tailscale)];
        let mut core = Core::new(r).unwrap();
        assert_eq!(
            core.connect_url(),
            "ws://100.101.102.103:47821/v1/connect?d=D"
        );
        core.tick(0);
        core.tick(u64::MAX / 2);
        assert_eq!(closed(&mut core), None, "no self reconnect on direct");
        core.on_ws_open();
        let _open = core.poll_ws();
        core.on_text(r#"{"t":"opened"}"#);
        let Some(WsOut::Binary(m1)) = core.poll_ws() else {
            panic!("message 1")
        };
        let keys = tandem_wire::NoiseKeys {
            local_private: dpriv,
            remote_public: None,
            psk: tandem_wire::derive_psk(&[3; 32], &tandem_wire::PskRef::Invite("I".into())),
            prologue: tandem_wire::noise::prologue("D", tandem_proto::relay::DIRECT_BINDING),
        };
        let mut hs = tandem_wire::noise::NoiseHandshake::responder(&keys).unwrap();
        hs.read_message(&m1).unwrap();
        let m2 = hs.write_message(&[]).unwrap();
        core.on_binary(&m2, 0);
        assert_eq!(core.poll_event(), Some(CoreEvent::Open));
    }
}
