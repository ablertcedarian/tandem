//! Relay protocol v1 (SPEC §10.1, `docs/M5-INTERFACES.md` §3): what the daemon, the relay and
//! clients say to each other *outside* the end-to-end Noise session. Rust-only (not exported to
//! TypeScript): the relay, `tandemd`'s relay connector and the native/WASM client transports all
//! link this module. Wasm-safe (serde + sha2 only).
//!
//! Wire summary:
//! - WebSocket subprotocol [`SUBPROTOCOL`]. Text messages are JSON control messages
//!   ([`DaemonCtl`], [`ClientCtl`], [`RelayToDaemon`], [`RelayToClient`]); binary messages are data.
//! - Daemon socket `GET /v1/daemon`: binary messages are [`SpliceFrame`]s
//!   (`u8 kind | u32 BE conn_id | payload`).
//! - Client socket `GET /v1/connect?d=<daemon_id>`: after `opened`, each binary message is one
//!   Noise message, no header.
//! - Browser OAuth redirect `GET /v1/oauth/cb/<daemon_id>?<query>`: forwarded to the daemon as
//!   [`RelayToDaemon::OauthCallback`].

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::enums::{PushEnvironment, PushPhase, PushPlatform};
use crate::id::{ID_TEXT_LEN, encode_u128};

/// `Sec-WebSocket-Protocol` for both sockets.
pub const SUBPROTOCOL: &str = "tandem-relay.v1";
pub const DAEMON_PATH: &str = "/v1/daemon";
pub const CONNECT_PATH: &str = "/v1/connect";
/// `GET {OAUTH_PATH}/<daemon_id>?code=..&state=..`
pub const OAUTH_PATH: &str = "/v1/oauth/cb";
/// Domain separator of the registration signature.
pub const REGISTER_CONTEXT: &[u8] = b"tandem-relay-register-v1\0";
/// Domain separator of route grant signatures.
pub const GRANT_CONTEXT: &[u8] = b"tandem-grant-v1\0";
/// Largest splice frame payload: one Noise message.
pub const MAX_DATA: usize = 65_535;
/// Largest WebSocket message the relay accepts on either socket.
pub const MAX_WS_MESSAGE: usize = 80 * 1024;
/// Cloud Run cuts WebSockets at 60 min; the relay sends `goaway` at this age (± jitter) and both
/// sides reconnect on their own at [`SELF_RECONNECT_MS`] if no goaway came.
pub const GOAWAY_AFTER_MS: u64 = 55 * 60 * 1000;
pub const SELF_RECONNECT_MS: u64 = 58 * 60 * 1000;
/// The relay closes a socket that sent nothing (WebSocket ping included) for this long.
pub const IDLE_CLOSE_MS: u64 = 75_000;
/// Daemon-socket liveness, both ways: each side sends a WebSocket ping this often and treats
/// the socket as dead when nothing (pong or data) arrived for [`DAEMON_DEAD_AFTER_MS`]. A dead
/// daemon socket is closed and, on the daemon side, reconnected at once (backoff restarts at
/// 1 s). The mux PING inside client sessions is separate (`tandem_mux::mux::PING_INTERVAL_MS`).
pub const DAEMON_PING_MS: u64 = 10_000;
pub const DAEMON_DEAD_AFTER_MS: u64 = 25_000;
/// When a registration arrives for a `daemon_id` that already has a live socket, the relay
/// pings the old socket and waits this long for its pong before deciding (§3.1 duplicates).
pub const DUPLICATE_PROBE_MS: u64 = 5_000;
/// After `refused{duplicate}` the daemon waits this long (± 20 % jitter) before registering
/// again, and keeps retrying at this pace (a real duplicate is another process holding the same
/// key: the owner is alerted, the retries are cheap).
pub const DUPLICATE_RETRY_MS: u64 = 30_000;
/// Per-connection splice flow control: each direction of each `conn_id` starts with this many
/// bytes of credit for `DATA` payloads; the receiver of the bytes returns credit with
/// [`SpliceKind::Window`] once it has passed them on (relay: written to the client socket;
/// daemon: read into its Noise session). Sending past the credit is a protocol error
/// (`CLOSE` with [`SpliceClose::FlowControl`]). It bounds what the relay buffers per client
/// and keeps a slow client from stalling the shared daemon socket.
pub const SPLICE_WINDOW: u32 = 128 * 1024;
/// Hard limit of Noise transport messages per direction of one session. There is no in-band
/// rekey in v1: at this count the sender closes the session (`CLOSE` with
/// [`SpliceClose::Rekey`]) and the client reconnects with a fresh handshake and L3 resume. The
/// hourly relay cycle normally renews keys long before.
pub const MAX_NOISE_MESSAGES: u64 = 1 << 32;
/// Route grant lifetimes, seconds. A device grant expires at `min(now + DEVICE_GRANT_TTL_SECS,
/// enrollment expiry)` ([`device_grant_exp`]); a pairing grant after [`PAIRING_GRANT_TTL_SECS`];
/// an invite grant with its invite.
pub const DEVICE_GRANT_TTL_SECS: u64 = 90 * 24 * 3600;
pub const PAIRING_GRANT_TTL_SECS: u64 = 600;

/// `exp` (unix seconds) of a device grant minted at `now_secs` for an enrollment that expires at
/// `enrollment_expires_ms` (guest keys expire with their invite; member and owner devices have
/// none). `Enrollment.grant_expires_ms` follows the same rule.
pub fn device_grant_exp(now_secs: u64, enrollment_expires_ms: Option<u64>) -> u64 {
    let ttl = now_secs.saturating_add(DEVICE_GRANT_TTL_SECS);
    match enrollment_expires_ms {
        Some(ms) => ttl.min(ms / 1000),
        None => ttl,
    }
}

/// The canonical relay host that the registration signature and the Noise prologue bind:
/// lowercase `host[:port]`, no scheme, no userinfo, no path, and no port when it is the scheme's
/// default (443 for `wss`/`https`, 80 for `ws`/`http`). Every party derives it the same way from
/// a relay URL (`wss://Relay.Example:443/x` → `relay.example`); a bare host is accepted as is.
/// The daemon uses the host of its own configured `relay.url` and refuses a `challenge` whose
/// `relay_host` differs; clients use the host of the link's `relay`. `None` for URLs with
/// userinfo, an empty host or an unknown scheme.
pub fn canonical_host(url: &str) -> Option<String> {
    let url = url.trim();
    let (default_port, rest) = match url.split_once("://") {
        Some((scheme, rest)) => match scheme.to_ascii_lowercase().as_str() {
            "wss" | "https" => (Some("443"), rest),
            "ws" | "http" => (Some("80"), rest),
            _ => return None,
        },
        None => (None, url),
    };
    let authority = rest.split(['/', '?', '#']).next().unwrap_or_default();
    if authority.is_empty() || authority.contains('@') {
        return None;
    }
    let authority = authority.to_ascii_lowercase();
    // `[v6]:port` or `host:port`; a bare IPv6 literal must be bracketed.
    let (host, port) = if let Some(end) = authority.strip_prefix('[').and_then(|a| a.find(']')) {
        let host = &authority[..end + 2];
        match &authority[end + 2..] {
            "" => (host, None),
            p => (host, Some(p.strip_prefix(':')?)),
        }
    } else {
        match authority.rsplit_once(':') {
            Some((h, p)) => (h, Some(p)),
            None => (authority.as_str(), None),
        }
    };
    if host.is_empty() || host.trim_end_matches('.').is_empty() {
        return None;
    }
    let host = host.trim_end_matches('.');
    match port {
        None => Some(host.to_owned()),
        Some(p) if p.is_empty() || !p.bytes().all(|b| b.is_ascii_digit()) => None,
        Some(p) if Some(p) == default_port => Some(host.to_owned()),
        Some(p) => Some(format!("{host}:{p}")),
    }
}

/// `daemon_id` = Crockford base32 (26 chars, the id text layout) of the first 16 bytes of
/// SHA-256(Ed25519 public key).
pub fn daemon_id_for(ed25519_public: &[u8; 32]) -> String {
    let digest = Sha256::digest(ed25519_public);
    let mut first = [0u8; 16];
    first.copy_from_slice(&digest[..16]);
    let mut out = [0u8; ID_TEXT_LEN];
    encode_u128(u128::from_be_bytes(first), &mut out);
    String::from_utf8_lossy(&out).into_owned()
}

/// The bytes the daemon signs (Ed25519) to register: `REGISTER_CONTEXT || u16 BE len ||
/// relay_host || nonce` (nonce = the 32 challenge bytes).
pub fn register_message(relay_host: &str, nonce: &[u8]) -> Vec<u8> {
    let mut m = Vec::with_capacity(REGISTER_CONTEXT.len() + 2 + relay_host.len() + nonce.len());
    m.extend_from_slice(REGISTER_CONTEXT);
    let len = u16::try_from(relay_host.len()).unwrap_or(u16::MAX);
    m.extend_from_slice(&len.to_be_bytes());
    m.extend_from_slice(&relay_host.as_bytes()[..usize::from(len)]);
    m.extend_from_slice(nonce);
    m
}

/// Short, human-comparable fingerprint of a Noise static key (shown in device lists and
/// knocks): the first 8 bytes of SHA-256, Crockford base32, grouped `XXXX-XXXX-XXXX-X`.
pub fn key_fingerprint(x25519_public: &[u8; 32]) -> String {
    let digest = Sha256::digest(x25519_public);
    let mut first = [0u8; 16];
    first[..8].copy_from_slice(&digest[..8]);
    let mut out = [0u8; ID_TEXT_LEN];
    encode_u128(u128::from_be_bytes(first) >> 64, &mut out);
    // 64 bits = 13 significant characters at the end of the 26.
    let s = &out[ID_TEXT_LEN - 13..];
    let s = String::from_utf8_lossy(s);
    format!("{}-{}-{}-{}", &s[0..4], &s[4..8], &s[8..12], &s[12..])
}

// ---- daemon socket

/// Relay → daemon (text).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "t", rename_all = "snake_case")]
pub enum RelayToDaemon {
    /// First message on a new daemon socket.
    Challenge {
        /// 32 random bytes, base64url.
        nonce: String,
        /// The host the relay serves as (what the signature and the Noise prologue bind).
        relay_host: String,
        relay_time_ms: u64,
    },
    Ready {
        daemon_id: String,
        /// Concurrent client connections the relay will splice for this daemon.
        max_conns: u32,
        /// Push is configured on this relay.
        push: bool,
        /// Public base URL for OAuth redirects (`https://<host>/v1/oauth/cb/<daemon_id>`).
        oauth_redirect: String,
    },
    Refused {
        reason: RegisterRefusal,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        message: Option<String>,
    },
    /// Another registration of this daemon id was attempted while this socket is live (and not
    /// draining); the daemon tells the owner (SPEC §10.1).
    Alert { kind: AlertKind, at_ms: u64 },
    Goaway {
        reason: GoawayKind,
        /// Reconnect within this long (jittered by the relay per socket).
        reconnect_in_ms: u32,
    },
    PushResult {
        id: u64,
        ok: bool,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        error: Option<PushError>,
    },
    /// A browser hit `/v1/oauth/cb/<daemon_id>`; `query` is the raw query string. The daemon
    /// matches `state` against its pending MCP sign-ins (PKCE makes a leaked code useless).
    OauthCallback { id: u64, query: String },
}

/// Daemon → relay (text).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "t", rename_all = "snake_case")]
pub enum DaemonCtl {
    Register {
        /// Ed25519 public key, base64url.
        daemon_pub: String,
        /// Ed25519 signature of [`register_message`], base64url.
        sig: String,
        /// Issued by the owner's account allowlist (the relay keeps SHA-256 hashes of valid
        /// tokens). Sent on every registration: the relay has no database.
        registration_token: String,
        version: String,
    },
    Push(PushRequest),
    OauthCallbackResult {
        id: u64,
        ok: bool,
        /// One line for the browser page; never the code.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        message: Option<String>,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RegisterRefusal {
    BadSignature,
    BadToken,
    /// A live (non-draining) socket already holds this daemon id.
    Duplicate,
    Version,
    RateLimited,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AlertKind {
    DuplicateRegistration,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum GoawayKind {
    /// Cloud Run's 60-minute cut is near.
    Hourly,
    /// The instance is being replaced.
    Draining,
}

/// A content-free push (SPEC §10.7): the relay turns `phase` into a fixed, generic alert
/// ("Approval needed", ...) and puts `opaque` in the custom data; the app fetches the details
/// over the end-to-end session. Nothing here names a thread, a model or any content.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PushRequest {
    /// Correlates the `push_result`.
    pub id: u64,
    pub platform: PushPlatform,
    pub token: String,
    #[serde(default)]
    pub environment: PushEnvironment,
    pub app_id: String,
    pub phase: PushPhase,
    /// Random per notification (≤ 64 chars); the daemon maps it back to the thread.
    pub opaque: String,
    /// Opaque (≤ 64 chars); notifications with the same id replace each other.
    pub collapse_id: String,
    #[serde(default)]
    pub priority: PushPriority,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PushPriority {
    #[default]
    High,
    Normal,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PushError {
    /// The token is dead; the daemon forgets it.
    Unregistered,
    RateLimited,
    BadRequest,
    /// APNs/FCM failed; the daemon may retry once.
    Upstream,
    NotConfigured,
}

/// One binary message on the daemon socket: `u8 kind | u32 BE conn_id | payload`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SpliceFrame {
    pub kind: SpliceKind,
    pub conn_id: u32,
    pub payload: Vec<u8>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
pub enum SpliceKind {
    /// Relay → daemon: a client was admitted; payload = JSON [`OpenInfo`].
    Open = 1,
    /// Both ways: one Noise message (≤ [`MAX_DATA`]).
    Data = 2,
    /// Both ways: `u16 BE code | utf-8 reason` (may be empty); codes are [`SpliceClose`].
    Close = 3,
    /// Both ways: `u32 BE` bytes of additional `DATA` credit for this `conn_id`
    /// ([`SPLICE_WINDOW`]).
    Window = 4,
}

/// `CLOSE` codes on the daemon socket (`u16 BE`). The relay passes the reason on to the client
/// as the WebSocket close reason; codes ≥ 4000 there mirror these (`4000 + code`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u16)]
pub enum SpliceClose {
    /// Orderly close by either end.
    Normal = 0,
    /// The client's WebSocket closed or died.
    ClientGone = 1,
    /// The daemon had no psk for the claims (`TrustDirectory::psk_for` returned `None`), or the
    /// handshake failed.
    Handshake = 2,
    /// More `DATA` than the credit allowed, or a frame for an unknown `conn_id`.
    FlowControl = 3,
    /// [`MAX_NOISE_MESSAGES`] reached; reconnect for fresh keys.
    Rekey = 4,
    /// The daemon or relay is shutting down / draining.
    Going = 5,
    /// The client sat at zero credit (daemon not reading) or the relay could not write to it
    /// for [`DAEMON_DEAD_AFTER_MS`].
    Stalled = 6,
}

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum SpliceError {
    #[error("splice frame shorter than its header")]
    Short,
    #[error("unknown splice kind {0}")]
    Kind(u8),
    #[error("splice payload too large ({0} bytes)")]
    TooLarge(usize),
}

impl SpliceFrame {
    pub const HEADER: usize = 5;

    pub fn encode(&self) -> Result<Vec<u8>, SpliceError> {
        if self.payload.len() > MAX_DATA {
            return Err(SpliceError::TooLarge(self.payload.len()));
        }
        let mut out = Vec::with_capacity(Self::HEADER + self.payload.len());
        out.push(self.kind as u8);
        out.extend_from_slice(&self.conn_id.to_be_bytes());
        out.extend_from_slice(&self.payload);
        Ok(out)
    }

    pub fn decode(bytes: &[u8]) -> Result<Self, SpliceError> {
        if bytes.len() < Self::HEADER {
            return Err(SpliceError::Short);
        }
        let kind = match bytes[0] {
            1 => SpliceKind::Open,
            2 => SpliceKind::Data,
            3 => SpliceKind::Close,
            4 => SpliceKind::Window,
            k => return Err(SpliceError::Kind(k)),
        };
        let payload = bytes[Self::HEADER..].to_vec();
        if payload.len() > MAX_DATA {
            return Err(SpliceError::TooLarge(payload.len()));
        }
        Ok(Self {
            kind,
            conn_id: u32::from_be_bytes([bytes[1], bytes[2], bytes[3], bytes[4]]),
            payload,
        })
    }
}

/// Payload of [`SpliceKind::Open`]: the verified grant claims (they tell the daemon which psk
/// to load before it reads Noise message 1) plus what the relay saw, for the audit log.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct OpenInfo {
    pub claims: GrantClaims,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ip_country: Option<String>,
}

// ---- client socket

/// Client → relay (text). Exactly one, first.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "t", rename_all = "snake_case")]
pub enum ClientCtl {
    Open { grant: String, version: String },
}

/// Relay → client (text).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "t", rename_all = "snake_case")]
pub enum RelayToClient {
    /// Spliced: binary messages are Noise messages from here on. The client starts the
    /// handshake (it is the IK initiator).
    Opened,
    Refused {
        reason: ConnectRefusal,
    },
    Goaway {
        reason: GoawayKind,
        reconnect_in_ms: u32,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ConnectRefusal {
    /// No live daemon socket for that id.
    Offline,
    BadGrant,
    Expired,
    /// The daemon's `max_conns` is reached.
    Busy,
    RateLimited,
}

// ---- grants and links

/// What a route grant authorizes. Encoded as
/// `base64url(json(claims)) "." base64url(Ed25519(GRANT_CONTEXT || first part))`, signed by the
/// daemon's Ed25519 key; the relay checks it against the key the daemon registered with. A
/// stolen grant alone gets nowhere: the Noise handshake still needs the psk (and, for devices,
/// the enrolled static key).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct GrantClaims {
    pub v: u8,
    /// daemon_id.
    pub d: String,
    pub kind: GrantKind,
    /// The device, pairing or invite id (Crockford text), naming the psk to use.
    pub id: String,
    /// Expiry, unix seconds.
    pub exp: u64,
    /// 16 random bytes, base64url (makes grants unique).
    pub n: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum GrantKind {
    /// Enrolled device: psk = `psk_device(device_secret, device_id)`; the static key must be
    /// the enrolled one.
    Device,
    /// Pairing link: psk = `psk_pairing(secret, pairing_id)`.
    Pairing,
    /// Invite link: psk = `psk_invite(secret, invite_id)`.
    Invite,
}

/// The `tandem://pair#<base64url(json)>` payload (fragment only; never sent to any server).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PairingLink {
    pub v: u8,
    /// `wss://relay.example`, or empty when the daemon has no relay (direct routes only).
    #[serde(default)]
    pub relay: String,
    pub d: String,
    /// Daemon X25519 static public key, base64url.
    pub dk: String,
    /// pairing_id.
    pub p: String,
    /// 32-byte secret, base64url.
    pub s: String,
    /// Route grant (kind pairing).
    pub g: String,
    /// Daemon display name ("user's devbox").
    pub n: String,
    /// Direct routes (and the relay again, as a route), in the daemon's default order (M5 §15).
    /// Added after v1 shipped: old clients ignore it and use `relay`.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub r: Vec<crate::model::RouteHint>,
}

/// The invite link payload: `https://<guest origin>/j#<base64url(json)>` (and
/// `tandem://join#...` for native clients), fragment only.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct InviteLink {
    pub v: u8,
    /// Empty when the daemon has no relay (direct routes only).
    #[serde(default)]
    pub relay: String,
    pub d: String,
    pub dk: String,
    /// invite_id.
    pub i: String,
    pub s: String,
    pub g: String,
    pub n: String,
    /// Informational only: the daemon's invite record decides the role.
    pub role: crate::enums::Role,
    /// Expiry, unix seconds (informational).
    pub exp: u64,
    /// Routes, as in [`PairingLink::r`].
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub r: Vec<crate::model::RouteHint>,
}

// ---- direct connections (M5 §15)

/// The Noise prologue binding of every direct route: `prologue(daemon_id, DIRECT_BINDING)`.
/// It names the route *type*, not an address, because a client reaching the daemon by LAN
/// address, Tailscale address or MagicDNS name cannot agree with the daemon on which one it
/// used (NAT, DNS); the pinned `dk` already binds the handshake to this daemon. Relay routes
/// keep `canonical_host(relay_url)` (§3.4), so nothing paired through a relay changes.
pub const DIRECT_BINDING: &str = "direct";

/// Default TCP port of the direct listener (`network.direct.port`).
pub const DIRECT_DEFAULT_PORT: u16 = 47821;

/// The prologue host part for a route: [`DIRECT_BINDING`] for direct routes, the relay's
/// canonical host for relay routes (`None` for a relay URL that does not parse).
pub fn route_binding(route: &crate::model::RouteHint) -> Option<String> {
    match route.kind {
        crate::model::RouteKind::Direct => Some(DIRECT_BINDING.to_owned()),
        crate::model::RouteKind::Relay => canonical_host(&route.url),
    }
}

/// The routes of a link: its `r` list, plus its `relay` as a relay route when `r` does not
/// already name it (links from daemons before direct routes carry only `relay`). Sorted by
/// [`crate::model::RouteVia::rank`], stable.
pub fn link_routes(relay: &str, r: &[crate::model::RouteHint]) -> Vec<crate::model::RouteHint> {
    use crate::model::{RouteHint, RouteKind, RouteVia};
    let mut out: Vec<RouteHint> = r.to_vec();
    if !relay.trim().is_empty()
        && !out
            .iter()
            .any(|x| x.kind == RouteKind::Relay && canonical_host(&x.url) == canonical_host(relay))
    {
        out.push(RouteHint {
            kind: RouteKind::Relay,
            via: RouteVia::Relay,
            url: relay.to_owned(),
        });
    }
    out.sort_by_key(|x| x.via.rank());
    out.dedup();
    out
}

/// Checks a route's URL shape: `ws://` or `wss://`, a host, no credentials, path or query
/// (clients add the path). Links and `Welcome` come from the daemon but a link can be forged,
/// so clients filter with this before dialing.
pub fn route_url_ok(url: &str) -> bool {
    let lower = url.to_ascii_lowercase();
    let Some(rest) = lower
        .strip_prefix("wss://")
        .or_else(|| lower.strip_prefix("ws://"))
    else {
        return false;
    };
    let rest = rest.trim_end_matches('/');
    !rest.is_empty() && !rest.contains(['@', '/', '?', '#', ' ']) && canonical_host(url).is_some()
}

/// A device's own preferences for one daemon's routes (M5 §15.7). They stay on the device
/// (keychain or the browser's enrollment record) and are never sent to the daemon:
/// - `extra`: routes the user added (an address the daemon cannot see, such as a port
///   forward or another name for the machine); they survive `Welcome.routes` replacing the
///   advertised list;
/// - `order`: route URLs in the order the user put them; routes it does not name follow in
///   default priority order.
///
/// A preference never adds trust: every route still ends in the handshake with the pinned
/// `dk`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct RoutePrefs {
    #[serde(default)]
    pub extra: Vec<crate::model::RouteHint>,
    #[serde(default)]
    pub order: Vec<String>,
}

impl RoutePrefs {
    /// At most this many user-added routes and ordered URLs.
    pub const MAX: usize = 16;

    /// Keeps well-formed entries only, without duplicates, at most [`Self::MAX`] each. User
    /// routes are `direct` routes labelled `manual`, or the user's relay.
    pub fn cleaned(&self) -> Self {
        let mut extra: Vec<crate::model::RouteHint> = Vec::new();
        for r in &self.extra {
            if route_url_ok(&r.url) && !extra.iter().any(|x| x.url == r.url) {
                let via = match r.kind {
                    crate::model::RouteKind::Direct => crate::model::RouteVia::Manual,
                    crate::model::RouteKind::Relay => crate::model::RouteVia::Relay,
                };
                extra.push(crate::model::RouteHint {
                    kind: r.kind,
                    via,
                    url: r.url.clone(),
                });
            }
            if extra.len() == Self::MAX {
                break;
            }
        }
        let mut order: Vec<String> = Vec::new();
        for u in &self.order {
            if route_url_ok(u) && !order.contains(u) && order.len() < Self::MAX * 4 {
                order.push(u.clone());
            }
        }
        Self { extra, order }
    }

    /// The routes to use, in the order to use them: `advertised` (already in default order)
    /// plus `extra`, then sorted by position in `order` (unnamed routes after the named ones,
    /// keeping their default order).
    pub fn apply(&self, advertised: &[crate::model::RouteHint]) -> Vec<crate::model::RouteHint> {
        let prefs = self.cleaned();
        let mut out: Vec<crate::model::RouteHint> = Vec::new();
        for r in advertised.iter().chain(prefs.extra.iter()) {
            if !out.iter().any(|x| x.url == r.url) {
                out.push(r.clone());
            }
        }
        let key = |r: &crate::model::RouteHint| -> (usize, u8) {
            match prefs.order.iter().position(|u| *u == r.url) {
                Some(i) => (i, 0),
                None => (prefs.order.len(), r.via.rank()),
            }
        };
        out.sort_by_key(key);
        out
    }

    /// Whether nothing is set.
    pub fn is_empty(&self) -> bool {
        self.extra.is_empty() && self.order.is_empty()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn route_prefs_add_and_order_without_losing_advertised_routes() {
        use crate::model::{RouteHint, RouteKind, RouteVia};
        let h = |via, url: &str| RouteHint {
            kind: if via == RouteVia::Relay {
                RouteKind::Relay
            } else {
                RouteKind::Direct
            },
            via,
            url: url.into(),
        };
        let lan = h(RouteVia::Lan, "ws://192.168.1.20:47821");
        let ts = h(RouteVia::Tailscale, "ws://100.101.102.103:47821");
        let relay = h(RouteVia::Relay, "wss://relay.example");
        let advertised = vec![lan.clone(), ts.clone(), relay.clone()];
        assert_eq!(RoutePrefs::default().apply(&advertised), advertised);
        // A user route is relabelled manual and goes by default rank (after Tailscale).
        let mine = RouteHint {
            kind: RouteKind::Direct,
            via: RouteVia::Lan,
            url: "ws://box.home.arpa:47821".into(),
        };
        let p = RoutePrefs {
            extra: vec![mine.clone(), mine.clone(), h(RouteVia::Lan, "http://x")],
            order: vec![],
        };
        let got = p.apply(&advertised);
        assert_eq!(got.len(), 4);
        assert_eq!(got[2].url, mine.url);
        assert_eq!(got[2].via, RouteVia::Manual);
        // Order: Tailscale first, then the user route; the rest keep default order.
        let p = RoutePrefs {
            extra: vec![mine.clone()],
            order: vec![ts.url.clone(), mine.url.clone(), "ws://gone:1".into()],
        };
        let urls: Vec<_> = p.apply(&advertised).into_iter().map(|r| r.url).collect();
        assert_eq!(
            urls,
            vec![
                ts.url.clone(),
                mine.url.clone(),
                lan.url.clone(),
                relay.url.clone()
            ]
        );
        // An advertised route the user also added stays once.
        let p = RoutePrefs {
            extra: vec![lan.clone()],
            order: vec![],
        };
        assert_eq!(p.apply(&advertised).len(), 3);
    }

    #[test]
    fn splice_frames_round_trip() {
        let f = SpliceFrame {
            kind: SpliceKind::Data,
            conn_id: 0x0102_0304,
            payload: vec![9; 10],
        };
        let bytes = f.encode().unwrap();
        assert_eq!(&bytes[..5], &[2, 1, 2, 3, 4]);
        assert_eq!(SpliceFrame::decode(&bytes).unwrap(), f);
        assert_eq!(SpliceFrame::decode(&[2, 0]), Err(SpliceError::Short));
        assert_eq!(
            SpliceFrame::decode(&[7, 0, 0, 0, 0]),
            Err(SpliceError::Kind(7))
        );
    }

    #[test]
    fn control_messages_are_tagged_by_t() {
        let m = serde_json::to_value(ClientCtl::Open {
            grant: "g".into(),
            version: "0.0.1".into(),
        })
        .unwrap();
        assert_eq!(m["t"], "open");
        let r: RelayToClient =
            serde_json::from_str(r#"{"t":"refused","reason":"offline"}"#).unwrap();
        assert_eq!(
            r,
            RelayToClient::Refused {
                reason: ConnectRefusal::Offline
            }
        );
    }

    #[test]
    fn canonical_hosts() {
        for (url, want) in [
            ("wss://relay.example", Some("relay.example")),
            (
                "wss://Relay.Example:443/v1/connect?d=x",
                Some("relay.example"),
            ),
            ("https://relay.example.", Some("relay.example")),
            ("ws://localhost:80", Some("localhost")),
            ("ws://127.0.0.1:8787", Some("127.0.0.1:8787")),
            ("wss://[::1]:9000/", Some("[::1]:9000")),
            ("wss://[::1]", Some("[::1]")),
            ("relay.example:8443", Some("relay.example:8443")),
            ("relay.example", Some("relay.example")),
            ("wss://user@relay.example", None),
            ("ftp://relay.example", None),
            ("wss://", None),
            ("wss://relay.example:x", None),
        ] {
            assert_eq!(canonical_host(url).as_deref(), want, "{url}");
        }
    }

    #[test]
    fn device_grants_never_outlive_their_enrollment() {
        assert_eq!(device_grant_exp(100, None), 100 + DEVICE_GRANT_TTL_SECS);
        assert_eq!(device_grant_exp(100, Some(500_000)), 500);
        assert_eq!(
            device_grant_exp(100, Some(u64::MAX)),
            100 + DEVICE_GRANT_TTL_SECS
        );
        let w = SpliceFrame {
            kind: SpliceKind::Window,
            conn_id: 7,
            payload: SPLICE_WINDOW.to_be_bytes().to_vec(),
        };
        assert_eq!(SpliceFrame::decode(&w.encode().unwrap()).unwrap(), w);
    }

    #[test]
    fn link_routes_add_the_relay_and_route_urls_are_checked() {
        use crate::model::{RouteHint, RouteKind, RouteVia};
        let direct = RouteHint {
            kind: RouteKind::Direct,
            via: RouteVia::Tailscale,
            url: "ws://100.101.102.103:47821".into(),
        };
        // A pre-direct link: the relay becomes the only route.
        let r = link_routes("wss://relay.example", &[]);
        assert_eq!((r.len(), r[0].kind), (1, RouteKind::Relay));
        // Direct first, the relay once even when `r` names it too.
        let both = link_routes(
            "wss://Relay.Example:443",
            &[
                RouteHint {
                    kind: RouteKind::Relay,
                    via: RouteVia::Relay,
                    url: "wss://relay.example".into(),
                },
                direct.clone(),
            ],
        );
        assert_eq!(both.len(), 2);
        assert_eq!(both[0], direct);
        assert!(link_routes("", &[]).is_empty());
        assert_eq!(route_binding(&direct).as_deref(), Some(DIRECT_BINDING));
        assert_eq!(route_binding(&both[1]).as_deref(), Some("relay.example"));
        for (url, ok) in [
            ("ws://100.101.102.103:47821", true),
            ("wss://devbox.tail1234.ts.net:47821", true),
            ("ws://[fd7a:115c:a1e0::1]:47821", true),
            ("http://x:1", false),
            ("ws://u@x:1", false),
            ("ws://x:1/path", false),
            ("ws://x:1?q", false),
            ("ws://", false),
        ] {
            assert_eq!(route_url_ok(url), ok, "{url}");
        }
    }

    #[test]
    fn daemon_id_and_fingerprint_shapes() {
        let id = daemon_id_for(&[7; 32]);
        assert_eq!(id.len(), 26);
        assert_eq!(id, daemon_id_for(&[7; 32]));
        assert_ne!(id, daemon_id_for(&[8; 32]));
        let fp = key_fingerprint(&[7; 32]);
        assert_eq!(fp.len(), 16);
        assert_eq!(fp.matches('-').count(), 3);
        let m = register_message("relay.example", &[1; 32]);
        assert!(m.starts_with(REGISTER_CONTEXT));
        assert!(m.ends_with(&[1; 32]));
    }
}
