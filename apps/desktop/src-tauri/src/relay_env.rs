//! Remote environments in the native shells (SPEC §10.1-§10.2, `docs/M5-INTERFACES.md` §10,
//! "Joining side", and §15): pairing this device with the owner's daemon, joining someone
//! else's by invite, and reconnecting afterwards with the enrollment, over the daemon's direct
//! listener (LAN, Tailscale) or the relay, whichever route answers first in priority order
//! (`tandem_client::routes::connect_best`).
//!
//! The connection is the same L2 link as ssh and local environments (`tandem_client::link`),
//! so payloads cross the IPC boundary exactly like theirs: packed batches on `on_batch`, raw
//! channel bytes on `on_chan`, and `env_send`/`env_upload`/`env_chan_*`/`env_disconnect` by
//! environment id (the connection lives in the same `AppState::conns` map). Only the connect
//! differs: [`relay_env_connect`] builds a [`Target`] from a link (`Pending` until the owner
//! confirms the SAS or admits the knock) or from the stored enrollment (the `device` psk), and
//! the stream is the best route's (`open`, Noise IKpsk2). The enrollment keeps the routes the
//! daemon last advertised (`Welcome.routes`, [`enrollment_set_routes`]) and the last route
//! that worked (tried second, after the top one). While on a lower-priority route the
//! connection probes the higher ones every [`PROBE_EVERY`] with a real handshake to the pinned
//! key (dropped before any transport message; a TCP answer could be another host); when one
//! reaches the daemon it closes with [`BETTER_ROUTE`] and the webview's reconnect (resume +
//! op_id re-send) takes the better one. When this device's network changes (Wi-Fi to
//! cellular, a new Wi-Fi, Tailscale up or down; `tandem_client::netwatch`) and an address went
//! away, or a higher route now answers, it closes with [`NETWORK_CHANGED`] at once, so the
//! reconnect races the routes again instead of waiting for the dead timer. The user's own route
//! preferences (routes they added, their order; `RoutePrefs`) live next to the enrollment
//! ([`enrollment_routes`], [`enrollment_set_route_prefs`]); [`route_probe`] answers whether a
//! route is reachable from this device (Settings).
//!
//! All of it is native sockets (tokio), not the webview: iOS App Transport Security does not
//! apply, and LAN routes need the Local Network permission (`NSLocalNetworkUsageDescription`,
//! docs/IOS-RELEASE.md).
//!
//! Secrets live in the platform keychain, never in the webview's storage:
//! - this device's X25519 static key (one per install),
//! - per environment, the `Enrollment` (its `device_secret` is the psk) and the link it came
//!   from (the route: relay, daemon id, pinned daemon key).
//!
//! On macOS and iOS the items are `kSecAttrAccessibleAfterFirstUnlockThisDeviceOnly` generic
//! passwords: not synced to iCloud, not in backups restored to another device, readable by a
//! background reconnect after the first unlock. Elsewhere (Linux development builds) they are
//! files with mode 0600 under the app data dir.
//!
//! This file is shared with the phone app (`apps/mobile/src-tauri`, `#[path]`), which provides
//! the same `crate::state::{AppState, Conn, lock}` shape.

use std::collections::HashMap;
use std::sync::{Mutex, OnceLock};

use base64::Engine as _;
use serde::{Deserialize, Serialize};
use tandem_client::link::{self, LinkEvent, pack_batch};
use tandem_client::netwatch;
use tandem_client::relay;
use tandem_client::routes::{self, RouteBook, Target};
use tandem_proto::model::{Enrollment, RouteHint};
use tandem_proto::relay::RoutePrefs;
use tandem_wire::PskRef;
use tauri::State;
use tauri::ipc::{Channel, InvokeResponseBody};

use crate::state::{AppState, Conn, lock};

/// What a relay environment connects with (`NativeRelaySource` in `apps/ui/src/protocol/client.ts`).
#[derive(Debug, Clone, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum RelaySource {
    /// A pairing or invite link: connects as `Pending`.
    Link { link: String },
    /// The enrollment stored for this environment id.
    Enrollment,
}

/// Status for the webview's `Environment`, the same shape as `env_connect`'s.
#[derive(Debug, Clone, Serialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum RelayStatus {
    /// Connected over `route`.
    Open {
        route: RouteHint,
    },
    Rtt {
        millis: u64,
    },
    Closed {
        reason: String,
    },
}

/// Raw-channel event encoding shared with `env_connect` (`decodeChanEvent` in the UI).
mod chan {
    pub const OPENED: u8 = 0;
    pub const DATA: u8 = 1;
    pub const CLOSED: u8 = 2;

    pub fn encode(kind: u8, label: &str, data: &[u8]) -> Vec<u8> {
        let mut out = Vec::with_capacity(5 + label.len() + data.len());
        out.push(kind);
        out.extend_from_slice(&(label.len() as u32).to_le_bytes());
        out.extend_from_slice(label.as_bytes());
        out.extend_from_slice(data);
        out
    }
}

/// The SAS of each environment's current handshake (shown while pairing).
fn sas_codes() -> &'static Mutex<HashMap<String, String>> {
    static SAS: OnceLock<Mutex<HashMap<String, String>>> = OnceLock::new();
    SAS.get_or_init(Mutex::default)
}

/// How often a connection on a lower-priority route checks whether a better one is back.
pub const PROBE_EVERY: std::time::Duration = std::time::Duration::from_secs(30);
/// The close reason when it is.
pub const BETTER_ROUTE: &str = "a better route is available";
/// The close reason when this device's network changed.
pub const NETWORK_CHANGED: &str = "network changed";

/// What the keychain keeps per environment.
#[derive(Debug, Serialize, Deserialize)]
struct Stored {
    enrollment: Enrollment,
    /// The pairing/invite link the enrollment came from (daemon id, pinned key and its routes;
    /// its secret is spent).
    link: String,
    /// The routes the daemon last advertised (`Welcome.routes`); empty until then (the link's
    /// apply).
    #[serde(default)]
    routes: Vec<RouteHint>,
    /// The route the last connection took.
    #[serde(default)]
    last_good: Option<RouteHint>,
    /// The user's own routes and order (never sent to the daemon).
    #[serde(default)]
    prefs: RoutePrefs,
}

impl Stored {
    fn book(&self, link_routes: &[RouteHint]) -> RouteBook {
        let mut book = RouteBook {
            routes: routes::clean_routes(link_routes),
            last_good: None,
            prefs: self.prefs.cleaned(),
        };
        book.update(&self.routes);
        if self
            .last_good
            .as_ref()
            .is_some_and(|g| book.effective().contains(g))
        {
            book.last_good = self.last_good.clone();
        }
        book
    }

    /// The book for this enrollment's own link.
    fn own_book(&self) -> Result<RouteBook, String> {
        let t = routes::target_from_link(&self.link, [0; 32]).map_err(|e| e.to_string())?;
        Ok(self.book(&t.routes))
    }
}

/// What Settings shows for an enrolled environment's routes ([`enrollment_routes`]).
#[derive(Debug, Clone, Serialize)]
pub struct RouteInfo {
    /// The daemon's routes (its last `Welcome.routes`, else the link's), default order.
    advertised: Vec<RouteHint>,
    /// The user's additions and order.
    prefs: RoutePrefs,
    /// What a connection tries, in priority order.
    effective: Vec<RouteHint>,
    last_good: Option<RouteHint>,
}

/// Keychain service of the relay items (macOS/iOS).
#[cfg_attr(not(any(target_os = "macos", target_os = "ios")), allow(dead_code))]
const SERVICE: &str = "dev.tandem.relay";
const DEVICE_KEY: &str = "device-key";

fn b64() -> base64::engine::GeneralPurpose {
    base64::engine::general_purpose::URL_SAFE_NO_PAD
}

/// Keychain (macOS/iOS) or 0600 files (elsewhere).
mod secure {
    #[cfg(any(target_os = "macos", target_os = "ios"))]
    mod imp {
        use security_framework::access_control::{ProtectionMode, SecAccessControl};
        use security_framework::passwords::{
            PasswordOptions, delete_generic_password_options, generic_password,
            set_generic_password_options,
        };

        const NOT_FOUND: i32 = -25300; // errSecItemNotFound

        /// Items live in the data-protection keychain on both macOS and iOS, the only one
        /// that honours accessibility classes such as `AfterFirstUnlockThisDeviceOnly` (the
        /// legacy macOS file keychain ignores them). On macOS this needs the `OSX_10_15`
        /// feature and a signed app with a `keychain-access-groups` entitlement
        /// (docs/IOS-RELEASE.md, "macOS desktop keychain check").
        fn options(account: &str) -> PasswordOptions {
            let mut opts = PasswordOptions::new_generic_password(super::super::SERVICE, account);
            opts.use_protected_keychain();
            opts
        }

        pub fn get(_dir: &std::path::Path, account: &str) -> Result<Option<Vec<u8>>, String> {
            match generic_password(options(account)) {
                Ok(v) => Ok(Some(v)),
                Err(e) if e.code() == NOT_FOUND => Ok(None),
                Err(e) => Err(format!("keychain: {e}")),
            }
        }

        pub fn put(dir: &std::path::Path, account: &str, value: &[u8]) -> Result<(), String> {
            // Replace, so the accessibility class is always the one set here.
            delete(dir, account)?;
            let mut opts = options(account);
            let ac = SecAccessControl::create_with_protection(
                Some(ProtectionMode::AccessibleAfterFirstUnlockThisDeviceOnly),
                0,
            )
            .map_err(|e| format!("keychain: {e}"))?;
            opts.set_access_control(ac);
            opts.set_access_synchronized(Some(false));
            set_generic_password_options(value, opts).map_err(|e| format!("keychain: {e}"))
        }

        pub fn delete(_dir: &std::path::Path, account: &str) -> Result<(), String> {
            match delete_generic_password_options(options(account)) {
                Ok(()) => Ok(()),
                Err(e) if e.code() == NOT_FOUND => Ok(()),
                Err(e) => Err(format!("keychain: {e}")),
            }
        }
    }

    #[cfg(not(any(target_os = "macos", target_os = "ios")))]
    mod imp {
        use std::path::{Path, PathBuf};

        fn path(dir: &Path, account: &str) -> PathBuf {
            // Accounts are `device-key` and `enrollment:<id>`; ids are checked by the caller.
            dir.join("relay").join(account.replace(':', "-"))
        }

        pub fn get(dir: &Path, account: &str) -> Result<Option<Vec<u8>>, String> {
            match std::fs::read(path(dir, account)) {
                Ok(v) => Ok(Some(v)),
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
                Err(e) => Err(format!("key store: {e}")),
            }
        }

        pub fn put(dir: &Path, account: &str, value: &[u8]) -> Result<(), String> {
            use std::io::Write as _;
            #[cfg(unix)]
            use std::os::unix::fs::OpenOptionsExt as _;
            let p = path(dir, account);
            let parent = p.parent().ok_or("key store: no parent")?;
            std::fs::create_dir_all(parent).map_err(|e| format!("key store: {e}"))?;
            let tmp = p.with_extension("tmp");
            let mut o = std::fs::OpenOptions::new();
            o.write(true).create(true).truncate(true);
            #[cfg(unix)]
            o.mode(0o600);
            let mut f = o.open(&tmp).map_err(|e| format!("key store: {e}"))?;
            f.write_all(value).map_err(|e| format!("key store: {e}"))?;
            f.sync_all().map_err(|e| format!("key store: {e}"))?;
            std::fs::rename(&tmp, &p).map_err(|e| format!("key store: {e}"))
        }

        pub fn delete(dir: &Path, account: &str) -> Result<(), String> {
            match std::fs::remove_file(path(dir, account)) {
                Ok(()) => Ok(()),
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
                Err(e) => Err(format!("key store: {e}")),
            }
        }
    }

    pub use imp::{delete, get, put};
}

/// Environment ids name keychain accounts: keep them to the UI's id alphabet.
fn check_env_id(id: &str) -> Result<(), String> {
    if !id.is_empty()
        && id.len() <= 64
        && id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
    {
        Ok(())
    } else {
        Err("bad environment id".into())
    }
}

fn enrollment_account(env_id: &str) -> String {
    format!("enrollment:{env_id}")
}

/// This install's X25519 static private key, created on first use.
fn device_private(state: &AppState) -> Result<[u8; 32], String> {
    static LOCK: Mutex<()> = Mutex::new(());
    let _g = lock(&LOCK);
    if let Some(v) = secure::get(&state.data_dir, DEVICE_KEY)? {
        return <[u8; 32]>::try_from(v.as_slice())
            .map_err(|_| "stored device key is corrupt".into());
    }
    let (private, _public) =
        tandem_wire::noise::generate_keypair().map_err(|e| format!("device key: {e}"))?;
    secure::put(&state.data_dir, DEVICE_KEY, &private)?;
    Ok(private)
}

fn load(state: &AppState, env_id: &str) -> Result<Option<Stored>, String> {
    match secure::get(&state.data_dir, &enrollment_account(env_id))? {
        Some(v) => serde_json::from_slice(&v)
            .map(Some)
            .map_err(|e| format!("stored enrollment: {e}")),
        None => Ok(None),
    }
}

fn save(state: &AppState, env_id: &str, stored: &Stored) -> Result<(), String> {
    let bytes = serde_json::to_vec(stored).map_err(|e| e.to_string())?;
    secure::put(&state.data_dir, &enrollment_account(env_id), &bytes)
}

/// The target for a stored enrollment: the link's daemon id and pinned key, the stored routes,
/// the enrollment's grant and `device` psk.
fn enrolled_route(stored: &Stored, client_private: [u8; 32]) -> Result<Target, String> {
    let mut route =
        routes::target_from_link(&stored.link, client_private).map_err(|e| e.to_string())?;
    route.routes = stored.book(&route.routes).effective();
    let secret = b64()
        .decode(stored.enrollment.device_secret.as_bytes())
        .ok()
        .and_then(|v| <[u8; 32]>::try_from(v.as_slice()).ok())
        .ok_or("stored enrollment has a bad device secret")?;
    route.grant = stored.enrollment.grant.clone();
    route.psk = PskRef::Device(stored.enrollment.device_id.to_string());
    route.secret = secret;
    Ok(route)
}

/// The target, the order to try its routes in, and the book (priority order, for probing).
fn route_for(
    state: &AppState,
    env_id: &str,
    source: &RelaySource,
) -> Result<(Target, Vec<RouteHint>, RouteBook), String> {
    let private = device_private(state)?;
    match source {
        RelaySource::Link { link } => {
            let t = routes::target_from_link(link, private).map_err(|e| e.to_string())?;
            let book = RouteBook {
                routes: t.routes.clone(),
                ..RouteBook::default()
            };
            Ok((t, book.order(), book))
        }
        RelaySource::Enrollment => {
            let stored = load(state, env_id)?.ok_or("no enrollment stored for this environment")?;
            let t = enrolled_route(&stored, private)?;
            let book = stored.own_book()?;
            Ok((t, book.order(), book))
        }
    }
}

/// Remembers the route an enrolled connection took.
fn remember_route(state_dir: &std::path::Path, env_id: &str, route: &RouteHint) {
    let account = enrollment_account(env_id);
    let Ok(Some(v)) = secure::get(state_dir, &account) else {
        return;
    };
    let Ok(mut stored) = serde_json::from_slice::<Stored>(&v) else {
        return;
    };
    if stored.last_good.as_ref() == Some(route) {
        return;
    }
    stored.last_good = Some(route.clone());
    if let Ok(bytes) = serde_json::to_vec(&stored) {
        let _ = secure::put(state_dir, &account, &bytes);
    }
}

/// Whether one of `above` (routes of higher priority than the one in use) reaches this daemon
/// now: a full handshake with the pinned key, dropped before any transport message
/// (`routes::answers`). A TCP answer is not enough: the address may be another host here.
async fn any_better(target: &routes::Target, above: &[RouteHint]) -> bool {
    for r in above {
        if routes::answers(target, r, std::time::Duration::from_secs(5)).await {
            return true;
        }
    }
    false
}

/// Resolves once one of `above` reaches this daemon (probed every [`PROBE_EVERY`]).
async fn better_route_back(target: routes::Target, above: Vec<RouteHint>) {
    if above.is_empty() {
        return std::future::pending().await;
    }
    loop {
        tokio::time::sleep(PROBE_EVERY).await;
        if any_better(&target, &above).await {
            return;
        }
    }
}

/// Resolves once the device's network changed in a way that matters to this session: an
/// address went away (the socket may sit on it), or addresses appeared and a higher-priority
/// route now reaches the daemon. Additions that change nothing re-arm silently.
async fn network_moved(
    mut before: Vec<(String, std::net::IpAddr)>,
    target: routes::Target,
    above: Vec<RouteHint>,
) {
    loop {
        let after = netwatch::network_changed(before.clone()).await;
        if netwatch::lost_any(&before, &after) || any_better(&target, &above).await {
            return;
        }
        before = after;
    }
}

/// Opens one relay connection for `env_id`; returns at once. Like `env_connect`, the webview
/// calls it again for every reconnect and owns retry and resume.
#[tauri::command]
pub async fn relay_env_connect(
    state: State<'_, AppState>,
    env_id: String,
    source: RelaySource,
    on_batch: Channel<InvokeResponseBody>,
    on_status: Channel<RelayStatus>,
    on_chan: Channel<InvokeResponseBody>,
) -> Result<(), String> {
    check_env_id(&env_id)?;
    let route = route_for(&state, &env_id, &source);
    let enrolled = matches!(source, RelaySource::Enrollment);
    let data_dir = state.data_dir.clone();
    let conns = state.conns.clone();
    let generation = state.next_generation();
    let id = env_id.clone();
    let mut all = lock(&state.conns);
    let task = tauri::async_runtime::spawn(async move {
        let status = |s: RelayStatus| {
            let _ = on_status.send(s);
        };
        let (target, order, book) = match route {
            Ok(r) => r,
            Err(reason) => {
                tracing::warn!(env = %id, "no route to connect: {reason}");
                return status(RelayStatus::Closed { reason });
            }
        };
        // The network as this attempt saw it: a change from here on re-races the routes.
        let net_before = netwatch::usable_addrs();
        let (stream, via) =
            match routes::connect_best(&target, &order, routes::Race::default()).await {
                Ok(s) => s,
                Err(e) => {
                    tracing::warn!(env = %id, routes = order.len(), "connect failed: {e}");
                    return status(RelayStatus::Closed {
                        reason: e.to_string(),
                    });
                }
            };
        if enrolled {
            remember_route(&data_dir, &id, &via);
        }
        let above = book.above(&via);
        match relay::sas_of(stream.as_ref()) {
            Some(code) => lock(sas_codes()).insert(id.clone(), code),
            None => lock(sas_codes()).remove(&id),
        };
        let (handle, mut events) = link::spawn(stream);
        match lock(&conns).get_mut(&id) {
            Some(c) if c.generation == generation => c.link = Some(handle.clone()),
            _ => return handle.close(),
        }
        // Route URLs are addresses (no secrets: those stay in the enrollment).
        tracing::info!(env = %id, route = %via.url, "connected");
        status(RelayStatus::Open { route: via });
        let mut better = Box::pin(better_route_back(target.clone(), above.clone()));
        let mut net = Box::pin(network_moved(net_before, target.clone(), above));
        loop {
            let ev = tokio::select! {
                ev = events.recv() => ev,
                () = &mut better => {
                    tracing::info!(env = %id, "a higher-priority route is back; reconnecting");
                    handle.close();
                    status(RelayStatus::Closed { reason: BETTER_ROUTE.into() });
                    break;
                }
                () = &mut net => {
                    tracing::info!(env = %id, "network changed; reconnecting");
                    handle.close();
                    status(RelayStatus::Closed { reason: NETWORK_CHANGED.into() });
                    break;
                }
            };
            let Some(ev) = ev else { break };
            match ev {
                LinkEvent::Batch(payloads) => {
                    let _ = on_batch.send(InvokeResponseBody::Raw(pack_batch(&payloads)));
                }
                LinkEvent::Rtt(millis) => status(RelayStatus::Rtt { millis }),
                LinkEvent::ChannelOpened(label) => {
                    let _ = on_chan.send(InvokeResponseBody::Raw(chan::encode(
                        chan::OPENED,
                        &label,
                        &[],
                    )));
                }
                LinkEvent::ChannelData(label, data) => {
                    let _ = on_chan.send(InvokeResponseBody::Raw(chan::encode(
                        chan::DATA,
                        &label,
                        &data,
                    )));
                }
                LinkEvent::ChannelClosed(label) => {
                    let _ = on_chan.send(InvokeResponseBody::Raw(chan::encode(
                        chan::CLOSED,
                        &label,
                        &[],
                    )));
                }
                LinkEvent::Closed(reason) => {
                    tracing::info!(env = %id, "connection closed: {reason}");
                    status(RelayStatus::Closed { reason });
                    break;
                }
            }
        }
    });
    if let Some(old) = all.insert(
        env_id,
        Conn {
            generation,
            alias: None,
            link: None,
            task,
        },
    ) {
        if let Some(l) = old.link {
            l.close();
        }
        old.task.abort();
    }
    Ok(())
}

/// The SAS of `env_id`'s current relay handshake, if it is connected through the relay.
#[tauri::command]
pub fn relay_env_sas(env_id: String) -> Option<String> {
    lock(sas_codes()).get(&env_id).cloned()
}

/// Keeps the enrollment `pairing.claim`/`invite.knock` returned, with the link it came from.
#[tauri::command]
pub fn enrollment_store(
    state: State<'_, AppState>,
    env_id: String,
    enrollment: Enrollment,
    link: String,
) -> Result<(), String> {
    check_env_id(&env_id)?;
    let stored = Stored {
        enrollment,
        link,
        routes: Vec::new(),
        last_good: None,
        prefs: RoutePrefs::default(),
    };
    // Fail now, not at the next reconnect, if the link cannot give a route.
    let t = enrolled_route(&stored, device_private(&state)?)?;
    if t.routes.is_empty() {
        return Err("the link names no route to the daemon".into());
    }
    save(&state, &env_id, &stored)
}

/// Replaces `env_id`'s stored routes with the ones the daemon advertised (`Welcome.routes`,
/// M5-INTERFACES §15). An empty list (an older daemon) keeps them.
#[tauri::command]
pub fn enrollment_set_routes(
    state: State<'_, AppState>,
    env_id: String,
    routes: Vec<RouteHint>,
) -> Result<(), String> {
    check_env_id(&env_id)?;
    if routes.len() > 32 {
        return Err("too many routes".into());
    }
    let mut stored = load(&state, &env_id)?.ok_or("no enrollment stored for this environment")?;
    let cleaned = routes::clean_routes(&routes);
    if cleaned.is_empty() || cleaned == stored.routes {
        return Ok(());
    }
    stored.routes = cleaned;
    save(&state, &env_id, &stored)
}

/// `env_id`'s routes: the daemon's, the user's preferences, and the resulting order.
#[tauri::command]
pub fn enrollment_routes(state: State<'_, AppState>, env_id: String) -> Result<RouteInfo, String> {
    check_env_id(&env_id)?;
    let stored = load(&state, &env_id)?.ok_or("no enrollment stored for this environment")?;
    let book = stored.own_book()?;
    Ok(route_info(&book))
}

fn route_info(book: &RouteBook) -> RouteInfo {
    RouteInfo {
        advertised: book.routes.clone(),
        prefs: book.prefs.clone(),
        effective: book.effective(),
        last_good: book.last_good.clone(),
    }
}

/// Replaces `env_id`'s route preferences (routes the user added, their order). Takes effect at
/// the next connect; the webview reconnects the environment after saving.
#[tauri::command]
pub fn enrollment_set_route_prefs(
    state: State<'_, AppState>,
    env_id: String,
    prefs: RoutePrefs,
) -> Result<RouteInfo, String> {
    check_env_id(&env_id)?;
    if prefs.extra.len() > RoutePrefs::MAX || prefs.order.len() > RoutePrefs::MAX * 4 {
        return Err("too many routes".into());
    }
    if prefs
        .extra
        .iter()
        .any(|r| !tandem_proto::relay::route_url_ok(&r.url))
    {
        return Err("a route must be ws:// or wss:// with a host and no path".into());
    }
    let mut stored = load(&state, &env_id)?.ok_or("no enrollment stored for this environment")?;
    stored.prefs = prefs.cleaned();
    let book = stored.own_book()?;
    if book.effective().is_empty() {
        return Err("that would leave no route to the daemon".into());
    }
    if let Some(g) = &stored.last_good
        && !book.effective().contains(g)
    {
        stored.last_good = None;
    }
    save(&state, &env_id, &stored)?;
    Ok(route_info(&stored.own_book()?))
}

/// Whether `url` answers at the TCP level from this device within 2 s (Settings: "reachable
/// from this device"). Costs the daemon an accepted-and-closed socket.
#[tauri::command]
pub async fn route_probe(url: String) -> Result<bool, String> {
    let hint = RouteHint {
        kind: tandem_proto::RouteKind::Direct,
        via: tandem_proto::RouteVia::Manual,
        url,
    };
    if !tandem_proto::relay::route_url_ok(&hint.url) {
        return Err("not a ws:// or wss:// route".into());
    }
    Ok(routes::reachable(&hint, std::time::Duration::from_secs(2)).await)
}

/// Whether an enrollment is stored for `env_id` (the secret never goes back to the webview).
#[tauri::command]
pub fn enrollment_load(state: State<'_, AppState>, env_id: String) -> Result<bool, String> {
    check_env_id(&env_id)?;
    Ok(load(&state, &env_id)?.is_some())
}

/// When `env_id`'s stored route grant expires (ms since the epoch), or `None` without an
/// enrollment. The webview refreshes the grant with `relay.grant` before it runs out: a device
/// whose grant expired cannot reach the relay to ask for a new one and must pair again.
#[tauri::command]
pub fn enrollment_grant_expires(
    state: State<'_, AppState>,
    env_id: String,
) -> Result<Option<u64>, String> {
    check_env_id(&env_id)?;
    Ok(load(&state, &env_id)?.map(|s| s.enrollment.grant_expires_ms))
}

/// Replaces `env_id`'s stored route grant with a fresher one from `relay.grant` (one that
/// expires no earlier than the stored one).
#[tauri::command]
pub fn enrollment_set_grant(
    state: State<'_, AppState>,
    env_id: String,
    grant: String,
    expires_ms: u64,
) -> Result<(), String> {
    check_env_id(&env_id)?;
    let mut stored = load(&state, &env_id)?.ok_or("no enrollment stored for this environment")?;
    if !refresh_grant(&mut stored.enrollment, grant, expires_ms) {
        return Ok(());
    }
    save(&state, &env_id, &stored)
}

/// Applies a refreshed grant unless it is empty or older than the one held. `true` when the
/// enrollment changed.
fn refresh_grant(enrollment: &mut Enrollment, grant: String, expires_ms: u64) -> bool {
    if grant.is_empty() || grant.len() > 4096 || expires_ms < enrollment.grant_expires_ms {
        return false;
    }
    enrollment.grant = grant;
    enrollment.grant_expires_ms = expires_ms;
    true
}

/// Forgets `env_id`'s enrollment (leaving or removing the environment).
#[tauri::command]
pub fn enrollment_forget(state: State<'_, AppState>, env_id: String) -> Result<(), String> {
    check_env_id(&env_id)?;
    lock(sas_codes()).remove(&env_id);
    secure::delete(&state.data_dir, &enrollment_account(&env_id))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_refreshed_grant_only_moves_forward() {
        let mut e = Enrollment {
            device_id: tandem_proto::DeviceId::new(),
            principal: tandem_proto::Principal {
                id: tandem_proto::PrincipalId::new(),
                kind: tandem_proto::PrincipalKind::OwnerDevice,
                name: "p".into(),
            },
            roles: vec![],
            device_secret: "x".into(),
            grant: "old".into(),
            grant_expires_ms: 1000,
            expires_ms: None,
        };
        assert!(!refresh_grant(&mut e, "older".into(), 999));
        assert!(!refresh_grant(&mut e, String::new(), 5000));
        assert!(refresh_grant(&mut e, "new".into(), 5000));
        assert_eq!((e.grant.as_str(), e.grant_expires_ms), ("new", 5000));
    }

    fn hint(kind: tandem_proto::RouteKind, via: tandem_proto::RouteVia, url: &str) -> RouteHint {
        RouteHint {
            kind,
            via,
            url: url.into(),
        }
    }

    #[test]
    fn stored_routes_replace_the_links_and_keep_a_valid_last_good() {
        use tandem_proto::{RouteKind as K, RouteVia as V};
        let lan = hint(K::Direct, V::Lan, "ws://192.168.1.5:47821");
        let ts = hint(K::Direct, V::Tailscale, "ws://100.64.1.2:47821");
        let relay = hint(K::Relay, V::Relay, "wss://relay.example");
        let e = Enrollment {
            device_id: tandem_proto::DeviceId::new(),
            principal: tandem_proto::Principal {
                id: tandem_proto::PrincipalId::new(),
                kind: tandem_proto::PrincipalKind::OwnerDevice,
                name: "p".into(),
            },
            roles: vec![],
            device_secret: "x".into(),
            grant: "g".into(),
            grant_expires_ms: 1,
            expires_ms: None,
        };
        // Before any Welcome: the link's routes.
        let mut s = Stored {
            enrollment: e,
            link: String::new(),
            routes: vec![],
            last_good: None,
            prefs: RoutePrefs::default(),
        };
        let link = [relay.clone(), lan.clone()];
        assert_eq!(s.book(&link).routes, vec![lan.clone(), relay.clone()]);
        // After: the advertised ones; the last good route is tried second.
        s.routes = vec![relay.clone(), ts.clone(), lan.clone()];
        s.last_good = Some(relay.clone());
        let b = s.book(&link);
        assert_eq!(b.order(), vec![lan.clone(), relay.clone(), ts.clone()]);
        // A last good route the daemon no longer lists is dropped.
        s.routes = vec![lan.clone()];
        assert_eq!(s.book(&link).last_good, None);
        // The user's route and order survive a Welcome that does not list them, and a last
        // good user route is kept.
        let mine = hint(K::Direct, V::Manual, "ws://box.home.arpa:47821");
        s.prefs = RoutePrefs {
            extra: vec![mine.clone()],
            order: vec![mine.url.clone()],
        };
        s.last_good = Some(mine.clone());
        let b = s.book(&link);
        assert_eq!(b.effective(), vec![mine.clone(), lan.clone()]);
        assert_eq!(b.last_good, Some(mine.clone()));
        assert!(b.above(&mine).is_empty());
        assert_eq!(b.above(&lan), vec![mine]);
        // Old records (no routes/last_good/prefs fields) still load.
        let old = serde_json::json!({"enrollment": s.enrollment, "link": "x"});
        let back: Stored = serde_json::from_value(old).unwrap();
        assert!(back.routes.is_empty() && back.last_good.is_none() && back.prefs.is_empty());
    }

    #[test]
    fn env_ids_are_restricted() {
        assert!(check_env_id("relay-01J_abc").is_ok());
        for bad in ["", "../x", "a:b", "a/b", &"x".repeat(65)] {
            assert!(check_env_id(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn chan_encoding_matches_the_ui() {
        let e = chan::encode(chan::DATA, "pty:1", b"hi");
        assert_eq!(e[0], 1);
        assert_eq!(u32::from_le_bytes(e[1..5].try_into().unwrap()), 5);
        assert_eq!(&e[5..10], b"pty:1");
        assert_eq!(&e[10..], b"hi");
    }

    #[cfg(not(any(target_os = "macos", target_os = "ios")))]
    #[test]
    fn file_store_round_trips_with_private_mode() {
        let dir = tempfile::tempdir().unwrap();
        assert_eq!(secure::get(dir.path(), "enrollment:a").unwrap(), None);
        secure::put(dir.path(), "enrollment:a", b"secret").unwrap();
        assert_eq!(
            secure::get(dir.path(), "enrollment:a").unwrap().as_deref(),
            Some(&b"secret"[..])
        );
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            let m = std::fs::metadata(dir.path().join("relay/enrollment-a")).unwrap();
            assert_eq!(m.permissions().mode() & 0o777, 0o600);
        }
        secure::delete(dir.path(), "enrollment:a").unwrap();
        assert_eq!(secure::get(dir.path(), "enrollment:a").unwrap(), None);
        secure::delete(dir.path(), "enrollment:a").unwrap();
    }
}
