//! Client side of the relay (SPEC §10.1, `docs/M5-INTERFACES.md` §3): WebSocket to the relay,
//! `open` with the route grant, then Noise_IKpsk2 as initiator with one Noise message per binary
//! WebSocket message, yielding a byte stream the existing L2 link runs on unchanged. Owner: M5
//! relay track (native here; the browser build is `crates/tandem-client-wasm`, same contract).
//!
//! Liveness: the mux PINGs every 10 s when idle, so a relay path that delivers nothing for
//! [`DEAD_AFTER_RELAY_MS`] (25 s) is dead; the stream's reads then fail and a [`Session`]
//! (via [`RelayConnector`]) reconnects with a fresh handshake, resumes its subscriptions and
//! re-sends un-acked mutations under their original `op_id`.
//!
//! [`Session`]: crate::client::Session

use std::future::Future;
use std::io;
use std::pin::Pin;
use std::task::{Context, Poll};
use std::time::Duration;

use data_encoding::BASE64URL_NOPAD;
use futures::{Sink, SinkExt, Stream, StreamExt};
use tandem_mux::mux::DEAD_AFTER_RELAY_MS;
use tandem_proto::relay::{
    CONNECT_PATH, ClientCtl, ConnectRefusal, InviteLink, PairingLink, RelayToClient,
    SELF_RECONNECT_MS, SUBPROTOCOL, canonical_host,
};
use tandem_wire::noise::{MessagePipe, NoiseHandshake, NoiseKeys, NoiseMessages, prologue};
use tandem_wire::{PeerInfo, PskRef, derive_psk};
use tokio_tungstenite::tungstenite::Message;
use tokio_tungstenite::tungstenite::client::IntoClientRequest;

/// Time for the relay to answer `open`, and for the daemon to answer Noise message 1.
pub const OPEN_TIMEOUT: Duration = Duration::from_secs(10);

/// Everything needed to reach one daemon through the relay. Built from a pairing or invite
/// link the first time, then from the keychain (`device` psk) after enrollment.
#[derive(Clone)]
pub struct RelayRoute {
    /// `wss://relay.example`
    pub relay_url: String,
    pub daemon_id: String,
    /// The daemon's X25519 static key (`dk`), pinned.
    pub daemon_static: [u8; 32],
    /// Route grant for `GET /v1/connect` (`ClientCtl::Open`).
    pub grant: String,
    /// Which psk, and its 32-byte secret (pairing/invite link `s`, or the enrolled
    /// `device_secret`). `tandem_wire::derive_psk` turns them into the Noise psk.
    pub psk: PskRef,
    pub secret: [u8; 32],
    /// This device's X25519 static private key (keychain).
    pub client_private: [u8; 32],
}

impl std::fmt::Debug for RelayRoute {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("RelayRoute")
            .field("relay_url", &self.relay_url)
            .field("daemon_id", &self.daemon_id)
            .field("psk", &self.psk)
            .finish_non_exhaustive()
    }
}

#[derive(Debug, thiserror::Error)]
pub enum RelayError {
    #[error("relay transport is not built yet (M5 relay track)")]
    NotBuilt,
    #[error("bad link: {0}")]
    BadLink(String),
    #[error("relay refused: {0:?}")]
    Refused(ConnectRefusal),
    #[error("noise handshake failed: {0}")]
    Handshake(String),
    #[error(transparent)]
    Io(#[from] std::io::Error),
}

impl From<RelayError> for io::Error {
    fn from(e: RelayError) -> Self {
        match e {
            RelayError::Io(e) => e,
            RelayError::Refused(ConnectRefusal::Offline) => {
                io::Error::new(io::ErrorKind::NotConnected, e.to_string())
            }
            other => io::Error::other(other.to_string()),
        }
    }
}

/// A connected, end-to-end encrypted byte stream to the daemon. Its `peer()` is always
/// `PeerInfo::Noise{remote_static: <the pinned dk>, psk: route.psk, handshake_hash, route:
/// <canonical relay host>}`, so the pairing UI can show [`sas_of`] and the client can audit
/// which key it reached.
pub type RelayStream = Box<dyn tandem_wire::Transport>;

/// The 6-character SAS the device shows while pairing (`tandem_wire::sas_code` of the Noise
/// handshake hash); the owner types it into `pairing.confirm`. `None` if `stream` is not a
/// Noise stream.
pub fn sas_of(stream: &dyn tandem_wire::Transport) -> Option<String> {
    match stream.peer() {
        tandem_wire::PeerInfo::Noise { handshake_hash, .. } => {
            Some(tandem_wire::sas_code(handshake_hash))
        }
        _ => None,
    }
}

type Ws =
    tokio_tungstenite::WebSocketStream<tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>>;

fn other(why: impl Into<String>) -> io::Error {
    io::Error::other(why.into())
}

/// Opens `base + path` with the relay subprotocol on a TCP socket tuned for bounded bytes in
/// flight (`tandem_wire::pacing::tune_tcp`).
async fn open_ws(base: &str, path: &str, step: Duration) -> Result<Ws, RelayError> {
    let url = format!("{}{path}", base.trim_end_matches('/'));
    let mut req = url
        .as_str()
        .into_client_request()
        .map_err(|e| RelayError::BadLink(e.to_string()))?;
    req.headers_mut().insert(
        "Sec-WebSocket-Protocol",
        SUBPROTOCOL
            .parse()
            .map_err(|_| RelayError::BadLink("subprotocol".into()))?,
    );
    let uri = req.uri().clone();
    let host = uri
        .host()
        .ok_or_else(|| RelayError::BadLink("relay url has no host".into()))?
        .trim_start_matches('[')
        .trim_end_matches(']')
        .to_owned();
    let tls = uri.scheme_str() == Some("wss");
    let port = uri.port_u16().unwrap_or(if tls { 443 } else { 80 });
    let tcp = tokio::time::timeout(step, tokio::net::TcpStream::connect((host.as_str(), port)))
        .await
        .map_err(|_| other("relay connect timed out"))??;
    // TCP_NOTSENT_LOWAT + TCP_NODELAY (M5-INTERFACES §1.4).
    let _ = tandem_wire::pacing::tune_tcp(&tcp);
    let (ws, resp) = tokio::time::timeout(
        step,
        tokio_tungstenite::client_async_tls_with_config(req, tcp, None, None),
    )
    .await
    .map_err(|_| other("relay handshake timed out"))?
    .map_err(|e| other(format!("relay websocket: {e}")))?;
    if resp
        .headers()
        .get("sec-websocket-protocol")
        .and_then(|v| v.to_str().ok())
        != Some(SUBPROTOCOL)
    {
        return Err(other("relay did not accept the subprotocol").into());
    }
    Ok(ws)
}

/// When a client splice is renewed on purpose (M5 §3.3): `reconnect_in_ms` after the relay's
/// `goaway`, or at [`SELF_RECONNECT_MS`] (58 min) after opening if none came, before Cloud
/// Run's 60-minute cut.
struct Renewal {
    at: Pin<Box<tokio::time::Sleep>>,
    goaway_seen: bool,
}

impl Renewal {
    fn new(self_reconnect: Duration) -> Self {
        Self {
            at: Box::pin(tokio::time::sleep(self_reconnect)),
            goaway_seen: false,
        }
    }

    /// A goaway moves the renewal earlier (never later); later goaways are ignored.
    fn goaway(&mut self, reconnect_in: Duration) {
        if self.goaway_seen {
            return;
        }
        self.goaway_seen = true;
        let at = tokio::time::Instant::now() + reconnect_in;
        if at < self.at.deadline() {
            self.at.as_mut().reset(at);
        }
    }

    fn poll_due(&mut self, cx: &mut Context<'_>) -> bool {
        self.at.as_mut().poll(cx).is_ready()
    }
}

/// One Noise message per binary WebSocket message. Control text from the relay is `goaway`:
/// the splice ends itself `reconnect_in_ms` later (or at the 58-minute self-reconnect), as a
/// clean end of stream, and the [`crate::client::Session`] above reconnects with L3 resume
/// and re-sends un-acked calls under their `op_id`.
struct WsPipe {
    ws: Ws,
    /// Relay splices only: direct connections have no hourly cut.
    renewal: Option<Renewal>,
}

impl MessagePipe for WsPipe {
    fn poll_recv(&mut self, cx: &mut Context<'_>) -> Poll<io::Result<Option<Vec<u8>>>> {
        if self.renewal.as_mut().is_some_and(|r| r.poll_due(cx)) {
            tracing::debug!("relay client splice renewed");
            return Poll::Ready(Ok(None));
        }
        loop {
            match std::task::ready!(Pin::new(&mut self.ws).poll_next(cx)) {
                Some(Ok(Message::Binary(b))) => return Poll::Ready(Ok(Some(b.to_vec()))),
                Some(Ok(Message::Text(t))) => {
                    if let Ok(RelayToClient::Goaway {
                        reason,
                        reconnect_in_ms,
                    }) = serde_json::from_str::<RelayToClient>(t.as_str())
                        && let Some(renewal) = self.renewal.as_mut()
                    {
                        tracing::debug!(
                            ?reason,
                            reconnect_in_ms,
                            "relay goaway on a client socket"
                        );
                        renewal.goaway(Duration::from_millis(u64::from(reconnect_in_ms)));
                        if renewal.poll_due(cx) {
                            return Poll::Ready(Ok(None));
                        }
                    }
                }
                Some(Ok(Message::Close(_))) | None => return Poll::Ready(Ok(None)),
                Some(Ok(_)) => {}
                Some(Err(e)) => return Poll::Ready(Err(other(format!("relay: {e}")))),
            }
        }
    }

    fn poll_ready(&mut self, cx: &mut Context<'_>, _len: usize) -> Poll<io::Result<()>> {
        Pin::new(&mut self.ws)
            .poll_ready(cx)
            .map_err(|e| other(format!("relay: {e}")))
    }

    fn send(&mut self, message: Vec<u8>) -> io::Result<()> {
        Pin::new(&mut self.ws)
            .start_send(Message::Binary(message.into()))
            .map_err(|e| other(format!("relay: {e}")))
    }

    fn poll_flush(&mut self, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.ws)
            .poll_flush(cx)
            .map_err(|e| other(format!("relay: {e}")))
    }

    fn poll_close(&mut self, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.ws)
            .poll_close(cx)
            .map_err(|e| other(format!("relay: {e}")))
    }
}

async fn next_message(ws: &mut Ws, step: Duration) -> Result<Message, RelayError> {
    let deadline = tokio::time::Instant::now() + step;
    loop {
        match tokio::time::timeout_at(deadline, ws.next()).await {
            Err(_) => return Err(other("relay timed out").into()),
            Ok(None) => return Err(other("relay closed the connection").into()),
            Ok(Some(Err(e))) => return Err(other(format!("relay: {e}")).into()),
            Ok(Some(Ok(Message::Ping(_) | Message::Pong(_)))) => {}
            Ok(Some(Ok(Message::Close(frame)))) => {
                let why = frame.map(|f| f.reason.to_string()).unwrap_or_default();
                return Err(RelayError::Handshake(format!("closed: {why}")));
            }
            Ok(Some(Ok(m))) => return Ok(m),
        }
    }
}

/// Connects through the relay and completes the Noise handshake (each step bounded by
/// [`OPEN_TIMEOUT`]).
pub async fn connect(route: &RelayRoute) -> Result<RelayStream, RelayError> {
    let host =
        canonical_host(&route.relay_url).ok_or_else(|| RelayError::BadLink("relay url".into()))?;
    Dial {
        url: &route.relay_url,
        daemon_id: &route.daemon_id,
        daemon_static: route.daemon_static,
        grant: &route.grant,
        psk: &route.psk,
        secret: &route.secret,
        client_private: route.client_private,
        binding: &host,
        route_label: &host,
        renewal: Some(Duration::from_millis(SELF_RECONNECT_MS)),
        dead_after: Duration::from_millis(DEAD_AFTER_RELAY_MS),
        step: OPEN_TIMEOUT,
    }
    .run()
    .await
}

/// One connection attempt over one route: WebSocket `GET /v1/connect?d=..` (to the relay, or
/// straight to the daemon's direct listener, which speaks the same client protocol), `open`
/// with the grant, then the Noise_IKpsk2 initiator with prologue `daemon_id || binding`.
pub(crate) struct Dial<'a> {
    pub url: &'a str,
    pub daemon_id: &'a str,
    pub daemon_static: [u8; 32],
    pub grant: &'a str,
    pub psk: &'a PskRef,
    pub secret: &'a [u8; 32],
    pub client_private: [u8; 32],
    /// Prologue host part: the relay's canonical host, or `DIRECT_BINDING`.
    pub binding: &'a str,
    /// What `peer().route` says.
    pub route_label: &'a str,
    pub renewal: Option<Duration>,
    pub dead_after: Duration,
    /// Bound on each step (TCP connect, upgrade, `open` answer, Noise message 2).
    pub step: Duration,
}

impl Dial<'_> {
    pub(crate) async fn run(self) -> Result<RelayStream, RelayError> {
        let path = format!("{CONNECT_PATH}?d={}", self.daemon_id);
        let mut ws = open_ws(self.url, &path, self.step).await?;
        let open = ClientCtl::Open {
            grant: self.grant.to_owned(),
            version: env!("CARGO_PKG_VERSION").into(),
        };
        ws.send(Message::Text(
            serde_json::to_string(&open).unwrap_or_default().into(),
        ))
        .await
        .map_err(|e| other(format!("relay: {e}")))?;
        match next_message(&mut ws, self.step).await? {
            Message::Text(t) => match serde_json::from_str::<RelayToClient>(t.as_str()) {
                Ok(RelayToClient::Opened) => {}
                Ok(RelayToClient::Refused { reason }) => return Err(RelayError::Refused(reason)),
                _ => return Err(other("relay: unexpected answer to open").into()),
            },
            _ => return Err(other("relay: unexpected answer to open").into()),
        }
        let keys = NoiseKeys {
            local_private: self.client_private,
            remote_public: Some(self.daemon_static),
            psk: derive_psk(self.secret, self.psk),
            prologue: prologue(self.daemon_id, self.binding),
        };
        let handshake = |e: tandem_wire::WireError| RelayError::Handshake(e.to_string());
        let mut hs = NoiseHandshake::initiator(&keys).map_err(handshake)?;
        let m1 = hs.write_message(&[]).map_err(handshake)?;
        ws.send(Message::Binary(m1.into()))
            .await
            .map_err(|e| other(format!("relay: {e}")))?;
        let Message::Binary(m2) = next_message(&mut ws, self.step).await? else {
            return Err(RelayError::Handshake("expected noise message 2".into()));
        };
        hs.read_message(&m2).map_err(handshake)?;
        let handshake_hash = hs.handshake_hash();
        let session = hs.into_session().map_err(handshake)?;
        let peer = PeerInfo::Noise {
            remote_static: self.daemon_static,
            psk: self.psk.clone(),
            handshake_hash,
            route: self.route_label.to_owned(),
        };
        Ok(Box::new(
            NoiseMessages::new(
                WsPipe {
                    ws,
                    renewal: self.renewal.map(Renewal::new),
                },
                session,
                peer,
            )
            .dead_after(self.dead_after),
        ))
    }
}

fn b64_32(s: &str, what: &str) -> Result<[u8; 32], RelayError> {
    BASE64URL_NOPAD
        .decode(s.as_bytes())
        .ok()
        .and_then(|b| b.try_into().ok())
        .ok_or_else(|| RelayError::BadLink(format!("{what} is not 32 bytes of base64url")))
}

/// Parses a `tandem://pair#...`, `tandem://join#...` or `https://<guest origin>/j#...` link
/// into a route for `client_private`.
pub fn route_from_link(link: &str, client_private: [u8; 32]) -> Result<RelayRoute, RelayError> {
    let link = link.trim();
    let (head, fragment) = link
        .split_once('#')
        .ok_or_else(|| RelayError::BadLink("no fragment".into()))?;
    let json = BASE64URL_NOPAD
        .decode(fragment.trim_end_matches('=').as_bytes())
        .map_err(|_| RelayError::BadLink("fragment is not base64url".into()))?;
    let lower = head.to_ascii_lowercase();
    if lower == "tandem://pair" {
        let p: PairingLink =
            serde_json::from_slice(&json).map_err(|e| RelayError::BadLink(e.to_string()))?;
        if p.v != 1 {
            return Err(RelayError::BadLink(format!("pairing link version {}", p.v)));
        }
        return Ok(RelayRoute {
            relay_url: p.relay,
            daemon_id: p.d,
            daemon_static: b64_32(&p.dk, "dk")?,
            grant: p.g,
            psk: PskRef::Pairing(p.p),
            secret: b64_32(&p.s, "s")?,
            client_private,
        });
    }
    let invite = lower == "tandem://join"
        || ((lower.starts_with("https://") || lower.starts_with("http://"))
            && lower.ends_with("/j"));
    if !invite {
        return Err(RelayError::BadLink("not a pairing or invite link".into()));
    }
    let i: InviteLink =
        serde_json::from_slice(&json).map_err(|e| RelayError::BadLink(e.to_string()))?;
    if i.v != 1 {
        return Err(RelayError::BadLink(format!("invite link version {}", i.v)));
    }
    Ok(RelayRoute {
        relay_url: i.relay,
        daemon_id: i.d,
        daemon_static: b64_32(&i.dk, "dk")?,
        grant: i.g,
        psk: PskRef::Invite(i.i),
        secret: b64_32(&i.s, "s")?,
        client_private,
    })
}

/// A [`crate::client::Connector`] that opens a fresh relay + Noise stream for every
/// (re)connect of a [`crate::client::Session`].
#[derive(Debug, Clone)]
pub struct RelayConnector {
    pub route: RelayRoute,
}

impl crate::client::Connector for RelayConnector {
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
            let stream = connect(&self.route).await?;
            Ok(Box::new(stream) as Box<dyn crate::client::StreamBox>)
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn due(r: &mut Renewal) -> bool {
        let waker = futures::task::noop_waker();
        r.poll_due(&mut Context::from_waker(&waker))
    }

    #[tokio::test(start_paused = true)]
    async fn renewal_follows_goaway_and_self_reconnects() {
        // No goaway: renew at the self-reconnect time.
        let mut r = Renewal::new(Duration::from_millis(SELF_RECONNECT_MS));
        tokio::time::advance(Duration::from_millis(SELF_RECONNECT_MS - 1)).await;
        assert!(!due(&mut r));
        tokio::time::advance(Duration::from_millis(1)).await;
        assert!(due(&mut r));

        // A goaway moves it to reconnect_in; a second goaway does not push it back.
        let mut r = Renewal::new(Duration::from_millis(SELF_RECONNECT_MS));
        r.goaway(Duration::from_millis(500));
        r.goaway(Duration::from_secs(600));
        tokio::time::advance(Duration::from_millis(499)).await;
        assert!(!due(&mut r));
        tokio::time::advance(Duration::from_millis(1)).await;
        assert!(due(&mut r));

        // A goaway never delays a renewal that is already sooner.
        let mut r = Renewal::new(Duration::from_millis(100));
        r.goaway(Duration::from_secs(5));
        tokio::time::advance(Duration::from_millis(100)).await;
        assert!(due(&mut r));
    }

    fn b64(b: &[u8]) -> String {
        BASE64URL_NOPAD.encode(b)
    }

    #[test]
    fn pairing_and_invite_links_parse() {
        let p = PairingLink {
            v: 1,
            relay: "wss://relay.example".into(),
            d: "D".into(),
            dk: b64(&[1; 32]),
            p: "P".into(),
            s: b64(&[2; 32]),
            g: "grant".into(),
            n: "box".into(),
            r: Vec::new(),
        };
        let link = format!("tandem://pair#{}", b64(&serde_json::to_vec(&p).unwrap()));
        let r = route_from_link(&link, [9; 32]).unwrap();
        assert_eq!(r.psk, PskRef::Pairing("P".into()));
        assert_eq!(r.daemon_static, [1; 32]);
        assert_eq!(r.secret, [2; 32]);
        assert_eq!(r.client_private, [9; 32]);

        let i = InviteLink {
            v: 1,
            relay: "wss://relay.example".into(),
            d: "D".into(),
            dk: b64(&[1; 32]),
            i: "I".into(),
            s: b64(&[3; 32]),
            g: "grant".into(),
            n: "box".into(),
            role: tandem_proto::Role::Viewer,
            exp: 1,
            r: Vec::new(),
        };
        let frag = b64(&serde_json::to_vec(&i).unwrap());
        for head in ["https://guest.example/j", "tandem://join"] {
            let r = route_from_link(&format!("{head}#{frag}"), [9; 32]).unwrap();
            assert_eq!(r.psk, PskRef::Invite("I".into()));
        }
        assert!(route_from_link(&format!("https://evil.example/x#{frag}"), [9; 32]).is_err());
        assert!(route_from_link("tandem://pair", [9; 32]).is_err());
        // A route's Debug never prints the secret or the private key.
        let dbg = format!("{r:?}");
        assert!(!dbg.contains("secret") && !dbg.contains("client_private"));
    }
}
