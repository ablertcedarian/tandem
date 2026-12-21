//! Shared relay state: the in-memory rendezvous map `daemon_id -> daemon socket` (one instance,
//! Cloud Run min = max = 1), per-conn splice state and credit accounting.

use std::collections::HashMap;
use std::net::IpAddr;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use bytes::Bytes;
use data_encoding::BASE64URL_NOPAD;
use ed25519_dalek::{Signature, VerifyingKey};
use parking_lot::Mutex;
use tandem_proto::relay::{GRANT_CONTEXT, GrantClaims, SPLICE_WINDOW, SpliceFrame, SpliceKind};
use tokio::sync::{Notify, mpsc, oneshot, watch};

use crate::config::Config;
use crate::push::PushSender;
use crate::ratelimit::{ByteBucket, KeyedLimiter};

pub fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| u64::try_from(d.as_millis()).unwrap_or(u64::MAX))
        .unwrap_or(0)
}

/// What the daemon socket's writer task sends.
#[derive(Debug)]
pub enum DaemonOut {
    Text(String),
    Binary(Vec<u8>),
    Ping,
    Close { code: u16, reason: &'static str },
}

/// What a client socket's writer task sends.
#[derive(Debug)]
pub enum ClientOut {
    /// One Noise message from the daemon.
    Data(Bytes),
    Text(String),
    /// WebSocket close (`4000 + SpliceClose` for daemon-initiated closes).
    Close {
        code: u16,
        reason: String,
    },
}

/// The relay process state, shared by every handler.
pub struct Relay {
    pub config: Config,
    /// Valid registration token hashes (config plus the reloaded file).
    token_hashes: parking_lot::RwLock<std::collections::HashSet<[u8; 32]>>,
    daemons: Mutex<HashMap<String, Arc<DaemonHandle>>>,
    next_session: AtomicU64,
    next_oauth: AtomicU64,
    pub clients: AtomicU64,
    pub register_limiter: KeyedLimiter<IpAddr>,
    pub connect_ip_limiter: KeyedLimiter<IpAddr>,
    pub connect_grant_limiter: KeyedLimiter<[u8; 32]>,
    pub oauth_limiter: KeyedLimiter<IpAddr>,
    pub push: PushSender,
    /// Flips to `true` when the instance starts draining (SIGTERM).
    pub draining: watch::Sender<bool>,
}

impl std::fmt::Debug for Relay {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Relay")
            .field("daemons", &self.daemons.lock().len())
            .field("clients", &self.clients.load(Ordering::Relaxed))
            .finish_non_exhaustive()
    }
}

impl Relay {
    pub fn new(config: Config) -> anyhow::Result<Arc<Self>> {
        let l = config.limits.clone();
        let push = PushSender::new(&config)?;
        Ok(Arc::new(Self {
            register_limiter: KeyedLimiter::new(l.register_per_ip_per_min),
            connect_ip_limiter: KeyedLimiter::new(l.connect_per_ip_per_min),
            connect_grant_limiter: KeyedLimiter::new(l.connect_per_grant_per_min),
            oauth_limiter: KeyedLimiter::new(l.oauth_per_ip_per_min),
            push,
            token_hashes: parking_lot::RwLock::new(config.token_hashes.clone()),
            config,
            daemons: Mutex::new(HashMap::new()),
            next_session: AtomicU64::new(1),
            next_oauth: AtomicU64::new(1),
            clients: AtomicU64::new(0),
            draining: watch::channel(false).0,
        }))
    }

    pub fn token_allowed(&self, hash: &[u8; 32]) -> bool {
        self.token_hashes.read().contains(hash)
    }

    /// Re-reads the token file (configured hashes stay). Keeps the old set if the file is
    /// unreadable or malformed.
    pub fn reload_tokens(&self) {
        let Some(path) = &self.config.token_hashes_file else {
            return;
        };
        match crate::config::load_token_file(path) {
            Ok(mut set) => {
                set.extend(self.config.token_hashes.iter().copied());
                let n = set.len();
                let mut cur = self.token_hashes.write();
                if *cur != set {
                    *cur = set;
                    tracing::info!(tokens = n, "registration tokens reloaded");
                }
            }
            Err(_) => tracing::warn!("registration token file unreadable; keeping the old set"),
        }
    }

    pub fn daemon(&self, daemon_id: &str) -> Option<Arc<DaemonHandle>> {
        self.daemons.lock().get(daemon_id).cloned()
    }

    pub fn daemon_count(&self) -> usize {
        self.daemons.lock().len()
    }

    pub fn next_session(&self) -> u64 {
        self.next_session.fetch_add(1, Ordering::Relaxed)
    }

    pub fn next_oauth_id(&self) -> u64 {
        self.next_oauth.fetch_add(1, Ordering::Relaxed)
    }

    /// Puts `new` in the map if the current entry is `expected` (by session), returning whether
    /// it did.
    pub fn swap_daemon(&self, expected: Option<u64>, new: Arc<DaemonHandle>) -> bool {
        let mut map = self.daemons.lock();
        let current = map.get(&new.daemon_id).map(|h| h.session);
        if current != expected {
            return false;
        }
        map.insert(new.daemon_id.clone(), new);
        true
    }

    /// Removes the entry for `daemon_id` only if it is still `session`.
    pub fn remove_daemon(&self, daemon_id: &str, session: u64) {
        let mut map = self.daemons.lock();
        if map.get(daemon_id).is_some_and(|h| h.session == session) {
            map.remove(daemon_id);
        }
    }

    pub fn all_daemons(&self) -> Vec<Arc<DaemonHandle>> {
        self.daemons.lock().values().cloned().collect()
    }

    pub fn begin_drain(&self) {
        self.draining.send_replace(true);
    }
}

/// Resolves an OAuth callback with the daemon's `(ok, message)`.
pub type OauthWaiter = oneshot::Sender<(bool, Option<String>)>;

/// One registered daemon socket.
pub struct DaemonHandle {
    pub daemon_id: String,
    pub key: VerifyingKey,
    /// Unique per socket; distinguishes a replaced socket from its successor.
    pub session: u64,
    pub tx: mpsc::UnboundedSender<DaemonOut>,
    /// Bumped on every message heard from the daemon (pong included); the duplicate probe
    /// watches it.
    pub heard: watch::Sender<u64>,
    /// Sent `goaway`: a new registration replaces it at once.
    pub draining: AtomicBool,
    pub closed: watch::Sender<bool>,
    conns: Mutex<HashMap<u32, Arc<ConnHandle>>>,
    next_conn: AtomicU32,
    pub oauth_waiters: Mutex<HashMap<u64, OauthWaiter>>,
    pub bytes: ByteBucket,
}

impl std::fmt::Debug for DaemonHandle {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("DaemonHandle")
            .field("daemon_id", &self.daemon_id)
            .field("session", &self.session)
            .finish_non_exhaustive()
    }
}

impl DaemonHandle {
    pub fn new(
        daemon_id: String,
        key: VerifyingKey,
        session: u64,
        tx: mpsc::UnboundedSender<DaemonOut>,
        bits_per_sec: u64,
    ) -> Self {
        Self {
            daemon_id,
            key,
            session,
            tx,
            heard: watch::channel(0).0,
            draining: AtomicBool::new(false),
            closed: watch::channel(false).0,
            conns: Mutex::new(HashMap::new()),
            next_conn: AtomicU32::new(1),
            oauth_waiters: Mutex::new(HashMap::new()),
            bytes: ByteBucket::new(bits_per_sec),
        }
    }

    pub fn send_frame(&self, kind: SpliceKind, conn_id: u32, payload: Vec<u8>) {
        let frame = SpliceFrame {
            kind,
            conn_id,
            payload,
        };
        if let Ok(bytes) = frame.encode() {
            let _ = self.tx.send(DaemonOut::Binary(bytes));
        }
    }

    pub fn send_text<T: serde::Serialize>(&self, msg: &T) {
        if let Ok(text) = serde_json::to_string(msg) {
            let _ = self.tx.send(DaemonOut::Text(text));
        }
    }

    pub fn close(&self, code: u16, reason: &'static str) {
        let _ = self.tx.send(DaemonOut::Close { code, reason });
    }

    pub fn is_closed(&self) -> bool {
        *self.closed.borrow()
    }

    /// Registers a new conn, or `None` when a limit is reached: `max_conns` in all,
    /// `per_subject` for one grant subject (`kind:id`, so one guest or link cannot take every
    /// slot), and a quarter of `max_conns` held back for enrolled devices (`device`) so the
    /// owner's own devices can always connect.
    pub fn add_conn(
        &self,
        max_conns: u32,
        per_subject: u32,
        subject: String,
        device: bool,
    ) -> Option<(Arc<ConnHandle>, mpsc::UnboundedReceiver<ClientOut>)> {
        let mut conns = self.conns.lock();
        let max = max_conns as usize;
        let cap = if device { max } else { max - max / 4 };
        if conns.len() >= cap {
            return None;
        }
        if conns.values().filter(|c| c.subject == subject).count() >= per_subject as usize {
            return None;
        }
        let mut id = self.next_conn.fetch_add(1, Ordering::Relaxed);
        while id == 0 || conns.contains_key(&id) {
            id = self.next_conn.fetch_add(1, Ordering::Relaxed);
        }
        let (tx, rx) = mpsc::unbounded_channel();
        let conn = Arc::new(ConnHandle::new(id, tx, subject));
        conns.insert(id, conn.clone());
        Some((conn, rx))
    }

    pub fn conn(&self, conn_id: u32) -> Option<Arc<ConnHandle>> {
        self.conns.lock().get(&conn_id).cloned()
    }

    /// Whether `conn_id` was ever handed out on this socket (frames for recently closed conns
    /// are dropped quietly; frames for never-opened ones are a protocol error).
    pub fn was_allocated(&self, conn_id: u32) -> bool {
        conn_id != 0 && conn_id < self.next_conn.load(Ordering::Relaxed)
    }

    pub fn remove_conn(&self, conn_id: u32) -> Option<Arc<ConnHandle>> {
        self.conns.lock().remove(&conn_id)
    }

    pub fn take_conns(&self) -> Vec<Arc<ConnHandle>> {
        self.conns.lock().drain().map(|(_, c)| c).collect()
    }

    pub fn conn_count(&self) -> usize {
        self.conns.lock().len()
    }
}

/// One spliced client connection.
#[derive(Debug)]
pub struct ConnHandle {
    pub conn_id: u32,
    /// The grant subject (`kind:id`) the conn was admitted under.
    pub subject: String,
    pub tx: mpsc::UnboundedSender<ClientOut>,
    /// Daemon→client bytes received but not yet credited back (written to the client).
    outstanding: Mutex<u32>,
    /// Client→daemon credit the daemon has granted and the relay has not used.
    to_daemon: Mutex<u32>,
    credit_notify: Notify,
    /// Set when the daemon closed this conn (so the relay does not echo a CLOSE back).
    pub closed_by_daemon: AtomicBool,
}

impl ConnHandle {
    fn new(conn_id: u32, tx: mpsc::UnboundedSender<ClientOut>, subject: String) -> Self {
        Self {
            conn_id,
            subject,
            tx,
            outstanding: Mutex::new(0),
            to_daemon: Mutex::new(SPLICE_WINDOW),
            credit_notify: Notify::new(),
            closed_by_daemon: AtomicBool::new(false),
        }
    }

    /// Accounts `len` bytes of daemon `DATA`; `false` when it exceeds the credit the relay gave
    /// (`CLOSE flow_control`).
    pub fn accept_from_daemon(&self, len: usize) -> bool {
        let mut out = self.outstanding.lock();
        match u32::try_from(len).ok().and_then(|l| out.checked_add(l)) {
            Some(total) if total <= SPLICE_WINDOW => {
                *out = total;
                true
            }
            _ => false,
        }
    }

    /// `len` daemon bytes were written to the client: they can be credited back.
    pub fn written_to_client(&self, len: usize) {
        let mut out = self.outstanding.lock();
        *out = out.saturating_sub(u32::try_from(len).unwrap_or(u32::MAX));
    }

    /// The daemon granted `n` more bytes of client→daemon credit.
    pub fn grant_to_daemon(&self, n: u32) {
        let mut c = self.to_daemon.lock();
        *c = c.saturating_add(n);
        drop(c);
        self.credit_notify.notify_one();
    }

    pub fn to_daemon_credit(&self) -> u32 {
        *self.to_daemon.lock()
    }

    /// Waits until at least `need` bytes of client→daemon credit are available and takes them
    /// (`need = 0` waits for any credit and takes none). `false` after `stall` without enough.
    pub async fn take_to_daemon(&self, need: u32, stall: Duration) -> bool {
        let deadline = Instant::now() + stall;
        loop {
            let notified = self.credit_notify.notified();
            {
                let mut c = self.to_daemon.lock();
                if (need == 0 && *c > 0) || (need > 0 && *c >= need) {
                    *c -= need;
                    return true;
                }
            }
            let left = deadline.saturating_duration_since(Instant::now());
            if left.is_zero() || tokio::time::timeout(left, notified).await.is_err() {
                return false;
            }
        }
    }
}

/// Why a grant was refused.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GrantError {
    Bad,
    Expired,
}

/// Verifies a route grant (`base64url(json(claims)) "." base64url(sig)`, signature over
/// `GRANT_CONTEXT || first part`) against the daemon's registered key, for `daemon_id`.
pub fn verify_grant(
    grant: &str,
    key: &VerifyingKey,
    daemon_id: &str,
    now_secs: u64,
) -> Result<GrantClaims, GrantError> {
    if grant.len() > 4096 {
        return Err(GrantError::Bad);
    }
    let (head, sig) = grant.split_once('.').ok_or(GrantError::Bad)?;
    let sig = BASE64URL_NOPAD
        .decode(sig.as_bytes())
        .map_err(|_| GrantError::Bad)?;
    let sig: [u8; 64] = sig.try_into().map_err(|_| GrantError::Bad)?;
    let mut signed = Vec::with_capacity(GRANT_CONTEXT.len() + head.len());
    signed.extend_from_slice(GRANT_CONTEXT);
    signed.extend_from_slice(head.as_bytes());
    key.verify_strict(&signed, &Signature::from_bytes(&sig))
        .map_err(|_| GrantError::Bad)?;
    let json = BASE64URL_NOPAD
        .decode(head.as_bytes())
        .map_err(|_| GrantError::Bad)?;
    let claims: GrantClaims = serde_json::from_slice(&json).map_err(|_| GrantError::Bad)?;
    if claims.v != 1 || claims.d != daemon_id || claims.id.is_empty() || claims.id.len() > 64 {
        return Err(GrantError::Bad);
    }
    if claims.exp <= now_secs {
        return Err(GrantError::Expired);
    }
    Ok(claims)
}

#[cfg(test)]
mod tests {
    use super::*;
    use ed25519_dalek::{Signer, SigningKey};
    use tandem_proto::relay::GrantKind;

    fn mint(key: &SigningKey, claims: &GrantClaims) -> String {
        let head = BASE64URL_NOPAD.encode(&serde_json::to_vec(claims).unwrap());
        let mut signed = GRANT_CONTEXT.to_vec();
        signed.extend_from_slice(head.as_bytes());
        format!(
            "{head}.{}",
            BASE64URL_NOPAD.encode(&key.sign(&signed).to_bytes())
        )
    }

    #[test]
    fn grants_verify_against_the_registered_key() {
        let key = SigningKey::from_bytes(&[5; 32]);
        let claims = GrantClaims {
            v: 1,
            d: "D1".into(),
            kind: GrantKind::Pairing,
            id: "P1".into(),
            exp: 1000,
            n: "nn".into(),
        };
        let g = mint(&key, &claims);
        let vk = key.verifying_key();
        assert_eq!(verify_grant(&g, &vk, "D1", 999), Ok(claims.clone()));
        assert_eq!(verify_grant(&g, &vk, "D1", 1000), Err(GrantError::Expired));
        assert_eq!(verify_grant(&g, &vk, "D2", 1), Err(GrantError::Bad));
        let other = SigningKey::from_bytes(&[6; 32]).verifying_key();
        assert_eq!(verify_grant(&g, &other, "D1", 1), Err(GrantError::Bad));
        let tampered = g.replacen('e', "f", 1);
        assert_eq!(verify_grant(&tampered, &vk, "D1", 1), Err(GrantError::Bad));
        assert_eq!(verify_grant("x", &vk, "D1", 1), Err(GrantError::Bad));
    }

    #[test]
    fn daemon_data_beyond_the_window_is_refused() {
        let (tx, _rx) = mpsc::unbounded_channel();
        let c = ConnHandle::new(1, tx, String::new());
        assert!(c.accept_from_daemon(65_535));
        assert!(c.accept_from_daemon(65_535));
        assert!(!c.accept_from_daemon(3), "131,073 > 128 KiB");
        assert!(c.accept_from_daemon(2), "exactly 128 KiB is allowed");
        c.written_to_client(65_535);
        assert!(c.accept_from_daemon(65_535));
    }

    #[tokio::test]
    async fn client_credit_waits_for_window() {
        let (tx, _rx) = mpsc::unbounded_channel();
        let c = Arc::new(ConnHandle::new(1, tx, String::new()));
        assert!(
            c.take_to_daemon(SPLICE_WINDOW, Duration::from_millis(10))
                .await
        );
        assert!(!c.take_to_daemon(1, Duration::from_millis(20)).await);
        let c2 = c.clone();
        let t = tokio::spawn(async move { c2.take_to_daemon(100, Duration::from_secs(5)).await });
        tokio::time::sleep(Duration::from_millis(20)).await;
        c.grant_to_daemon(150);
        assert!(t.await.unwrap());
        assert_eq!(c.to_daemon_credit(), 50);
    }
}
