//! `RelaySession` for the browser (`docs/M5-INTERFACES.md` §10, §15): a browser `WebSocket`
//! to the daemon (its direct listener) or the relay, driving [`crate::core::Core`]. Routes are
//! tried in priority order (those the page may open, [`crate::core::browser_routes`]); a
//! route that fails before the session opens, or takes longer than
//! [`ATTEMPT_MS`], hands over to the next. Every reconnect starts again from the top, so a
//! higher-priority route that comes back is used again. Reconnects on its own (status `reconnecting`, backoff
//! 250 ms doubling to 5 s) with a fresh handshake; after every `open` the embedding `Link`
//! sends `Hello` (with its resume cursors) and re-sends its un-acked mutations under their
//! `op_id`s, as over any other transport.

use std::cell::RefCell;
use std::rc::Rc;

use bytes::Bytes;
use js_sys::{Function, Promise, Uint8Array};
use wasm_bindgen::JsCast;
use wasm_bindgen::prelude::*;
use web_sys::{BinaryType, CloseEvent, MessageEvent, WebSocket};

use crate::core::{
    Core, CoreEvent, Route, WsOut, browser_routes, clean_routes, generate_keypair, key32,
    route_from_link,
};
use tandem_proto::model::{RouteHint, RouteKind};
use tandem_proto::relay::SUBPROTOCOL;

#[wasm_bindgen(typescript_custom_section)]
const TS: &str = r#"
/**
 * The guest key store (`apps/ui/src/features/join/keystore.ts`, IndexedDB): this module keeps
 * its X25519 device key under `wasm:device_key` and reads enrollments from
 * `enrollment:<daemon_id>` = `{relay, routes?, daemon_id, dk, enrollment}` (M5-INTERFACES
 * §10.1, §15).
 */
export interface KeyStore {
  get(key: string): Promise<unknown>;
  put(key: string, value: unknown): Promise<void>;
}
/** One way to reach a daemon (`RouteHint`, M5-INTERFACES §15). */
export interface RouteHintJs { kind: "direct" | "relay"; via: string; url: string }
/** An enrolled device (after `Enrolled`): reconnect with the device psk. */
export interface DeviceRoute {
  relay?: string; routes?: RouteHintJs[]; daemonId: string; dk: string; deviceId: string;
  deviceSecret: string; grant: string;
}
"#;

#[wasm_bindgen]
extern "C" {
    #[wasm_bindgen(typescript_type = "KeyStore")]
    pub type KeyStore;
    #[wasm_bindgen(method)]
    fn get(this: &KeyStore, key: &str) -> Promise;
    #[wasm_bindgen(method)]
    fn put(this: &KeyStore, key: &str, value: JsValue) -> Promise;
}

/// Key-store key of this module's X25519 device key.
const DEVICE_KEY: &str = "wasm:device_key";

/// Bytes the WebSocket may hold unsent before the session stops draining the mux (the mux and
/// its windows keep the rest, where priorities still apply).
const WS_HIGH_WATER: u32 = 256 * 1024;
/// One batch per display frame.
const FRAME_MS: i32 = 16;
/// How long one direct route may take to open before the next one is tried (a dead LAN or
/// tailnet address often black-holes rather than refusing).
pub const ATTEMPT_MS: u64 = 4_000;

/// Whether the page is `https:` (it may then open only `wss://` and loopback routes).
fn page_secure() -> bool {
    web_sys::window()
        .and_then(|w| w.location().protocol().ok())
        .is_some_and(|p| p == "https:")
}

/// Routes from a JS array of `{kind, via, url}` (missing or malformed entries are skipped).
fn routes_from_js(v: &JsValue) -> Vec<RouteHint> {
    if v.is_undefined() || v.is_null() {
        return Vec::new();
    }
    let Some(json) = js_sys::JSON::stringify(v).ok().and_then(|s| s.as_string()) else {
        return Vec::new();
    };
    let items: Vec<serde_json::Value> = serde_json::from_str(&json).unwrap_or_default();
    items
        .into_iter()
        .filter_map(|i| serde_json::from_value(i).ok())
        .collect()
}

/// The record's `prefs` (`{extra, order}`); anything malformed counts as none.
fn prefs_from_js(v: &JsValue) -> tandem_proto::relay::RoutePrefs {
    if v.is_undefined() || v.is_null() {
        return Default::default();
    }
    js_sys::JSON::stringify(v)
        .ok()
        .and_then(|s| s.as_string())
        .and_then(|j| serde_json::from_str(&j).ok())
        .unwrap_or_default()
}

fn now_ms() -> u64 {
    js_sys::Date::now() as u64
}

fn set_timeout(f: &Closure<dyn FnMut()>, ms: i32) -> i32 {
    web_sys::window()
        .and_then(|w| {
            w.set_timeout_with_callback_and_timeout_and_arguments_0(f.as_ref().unchecked_ref(), ms)
                .ok()
        })
        .unwrap_or(0)
}

struct Inner {
    route: Route,
    /// The routes this page may open, in priority order, and the one being tried.
    usable: Vec<RouteHint>,
    idx: usize,
    /// When the current attempt started (cleared once it opens).
    attempt_started: Option<u64>,
    core: Option<Core>,
    ws: Option<WebSocket>,
    on_batch: Option<Function>,
    on_status: Option<Function>,
    on_channel: Option<Function>,
    connect_waiters: Vec<(Function, Function)>,
    closed: bool,
    attempt: u32,
    ever_open: bool,
    flush_scheduled: bool,
    /// Whether the current socket's handshake finished (its core reports `Closed` once it
    /// drops, so `Core::is_open` alone cannot tell a failed attempt from a dropped session).
    socket_opened: bool,
    sas: Option<String>,
    // Keep the JS callbacks alive.
    handlers: Vec<Closure<dyn FnMut(JsValue)>>,
    tick: Option<(i32, Closure<dyn FnMut()>)>,
    flush: Option<Closure<dyn FnMut()>>,
    retry: Option<Closure<dyn FnMut()>>,
}

type Shared = Rc<RefCell<Inner>>;

fn status(inner: &Shared, s: &str, reason: Option<&str>) {
    let cb = inner.borrow().on_status.clone();
    if let Some(cb) = cb {
        let r = reason.map_or(JsValue::UNDEFINED, JsValue::from_str);
        let _ = cb.call2(&JsValue::NULL, &JsValue::from_str(s), &r);
    }
}

/// Moves queued output to the socket and events to their callbacks.
fn pump(inner: &Shared) {
    loop {
        let (out, ws) = {
            let mut b = inner.borrow_mut();
            let Some(ws) = b.ws.clone() else { return };
            if ws.ready_state() != WebSocket::OPEN || ws.buffered_amount() > WS_HIGH_WATER {
                break;
            }
            match b.core.as_mut().and_then(Core::poll_ws) {
                Some(o) => (o, ws),
                None => break,
            }
        };
        let r = match out {
            WsOut::Text(t) => ws.send_with_str(&t),
            WsOut::Binary(b) => ws.send_with_u8_array(&b),
        };
        if r.is_err() {
            break;
        }
    }
    loop {
        let ev = inner.borrow_mut().core.as_mut().and_then(Core::poll_event);
        let Some(ev) = ev else { break };
        match ev {
            CoreEvent::Open => {
                let waiters = {
                    let mut b = inner.borrow_mut();
                    b.attempt = 0;
                    b.attempt_started = None;
                    b.ever_open = true;
                    b.socket_opened = true;
                    b.sas = b.core.as_ref().and_then(|c| c.sas().map(str::to_owned));
                    std::mem::take(&mut b.connect_waiters)
                };
                for (resolve, _) in waiters {
                    let _ = resolve.call0(&JsValue::NULL);
                }
                status(inner, "open", None);
            }
            CoreEvent::Refused(_) | CoreEvent::Closed(_) => {
                let why = match &ev {
                    CoreEvent::Refused(r) => format!("refused: {r:?}"),
                    CoreEvent::Closed(w) => w.clone(),
                    _ => String::new(),
                };
                drop_socket(inner, &why);
            }
            CoreEvent::ChannelOpened(label) => channel_cb(inner, "opened", &label, None),
            CoreEvent::ChannelData(label, data) => channel_cb(inner, "data", &label, Some(&data)),
            CoreEvent::ChannelClosed(label) => channel_cb(inner, "closed", &label, None),
        }
    }
    schedule_flush(inner);
}

fn channel_cb(inner: &Shared, what: &str, label: &str, data: Option<&[u8]>) {
    let cb = inner.borrow().on_channel.clone();
    if let Some(cb) = cb {
        let d = data.map_or(JsValue::UNDEFINED, |d| Uint8Array::from(d).into());
        let _ = cb.call3(
            &JsValue::NULL,
            &JsValue::from_str(what),
            &JsValue::from_str(label),
            &d,
        );
    }
}

fn schedule_flush(inner: &Shared) {
    let mut b = inner.borrow_mut();
    if b.flush_scheduled || !b.core.as_ref().is_some_and(Core::has_batch) {
        return;
    }
    b.flush_scheduled = true;
    let weak = Rc::downgrade(inner);
    let f = Closure::<dyn FnMut()>::new(move || {
        let Some(inner) = weak.upgrade() else { return };
        let (batch, cb) = {
            let mut b = inner.borrow_mut();
            b.flush_scheduled = false;
            (
                b.core.as_mut().and_then(Core::take_batch),
                b.on_batch.clone(),
            )
        };
        if let (Some(batch), Some(cb)) = (batch, cb) {
            let _ = cb.call1(&JsValue::NULL, &Uint8Array::from(&batch[..]));
        }
    });
    set_timeout(&f, FRAME_MS);
    b.flush = Some(f);
}

/// An attempt that failed before opening hands over to the next usable route at once.
fn next_route(inner: &Shared) -> bool {
    let ws = {
        let mut b = inner.borrow_mut();
        // Only an attempt that never opened moves on; a session that opened and then dropped
        // delivers what it received and reconnects from the top (`drop_socket`).
        let opened = b.socket_opened || b.core.as_ref().is_some_and(Core::is_open);
        if b.closed || opened || b.idx + 1 >= b.usable.len() {
            return false;
        }
        b.idx += 1;
        b.core = None;
        b.handlers.clear();
        b.ws.take()
    };
    if let Some(ws) = ws {
        ws.set_onclose(None);
        let _ = ws.close();
    }
    open_socket(inner);
    true
}

/// Ends the current socket; reconnects unless the session was closed.
fn drop_socket(inner: &Shared, why: &str) {
    if next_route(inner) {
        return;
    }
    let (ws, closed, waiters, ever_open) = {
        let mut b = inner.borrow_mut();
        // Deliver what already arrived before the session reports the drop.
        let rest = b.core.as_mut().and_then(Core::take_batch);
        let cb = b.on_batch.clone();
        if let (Some(rest), Some(cb)) = (rest, cb) {
            let _ = cb.call1(&JsValue::NULL, &Uint8Array::from(&rest[..]));
        }
        b.core = None;
        b.handlers.clear();
        // The next attempt starts from the highest-priority route again.
        b.idx = 0;
        b.attempt_started = None;
        let w = if b.ever_open {
            Vec::new()
        } else {
            std::mem::take(&mut b.connect_waiters)
        };
        (b.ws.take(), b.closed, w, b.ever_open)
    };
    if let Some(ws) = ws {
        let _ = ws.close();
    }
    for (_, reject) in waiters {
        let _ = reject.call1(&JsValue::NULL, &JsValue::from_str(why));
    }
    if closed {
        status(inner, "closed", Some(why));
        return;
    }
    if !ever_open {
        // The first connect failed: the caller's promise carries the error.
        status(inner, "closed", Some(why));
        return;
    }
    status(inner, "reconnecting", Some(why));
    let attempt = {
        let mut b = inner.borrow_mut();
        b.attempt += 1;
        b.attempt
    };
    let wait = (250i32 << attempt.min(5)).min(5_000);
    let weak = Rc::downgrade(inner);
    let f = Closure::<dyn FnMut()>::new(move || {
        if let Some(inner) = weak.upgrade() {
            open_socket(&inner);
        }
    });
    set_timeout(&f, wait);
    inner.borrow_mut().retry = Some(f);
}

fn open_socket(inner: &Shared) {
    let picked = {
        let b = inner.borrow();
        b.usable
            .get(b.idx)
            .cloned()
            .map(|via| (b.route.clone(), via))
    };
    let Some((route, via)) = picked else {
        return drop_socket(
            inner,
            "no route this page can open (an https page needs a wss:// route: the relay, or a \
             direct listener with a certificate)",
        );
    };
    let core = match Core::over(route, via) {
        Ok(c) => c,
        Err(e) => return drop_socket(inner, &e.to_string()),
    };
    let url = core.connect_url();
    let ws = match WebSocket::new_with_str(&url, SUBPROTOCOL) {
        Ok(ws) => ws,
        Err(_) => return drop_socket(inner, "websocket"),
    };
    ws.set_binary_type(BinaryType::Arraybuffer);
    let weak = Rc::downgrade(inner);
    let on_open = Closure::<dyn FnMut(JsValue)>::new(move |_| {
        let Some(inner) = weak.upgrade() else { return };
        if let Some(c) = inner.borrow_mut().core.as_mut() {
            c.on_ws_open();
        }
        pump(&inner);
    });
    let weak = Rc::downgrade(inner);
    let on_message = Closure::<dyn FnMut(JsValue)>::new(move |e: JsValue| {
        let Some(inner) = weak.upgrade() else { return };
        let Ok(e) = e.dyn_into::<MessageEvent>() else {
            return;
        };
        let data = e.data();
        {
            let mut b = inner.borrow_mut();
            let Some(c) = b.core.as_mut() else { return };
            if let Some(t) = data.as_string() {
                c.on_text(&t);
            } else if let Ok(buf) = data.dyn_into::<js_sys::ArrayBuffer>() {
                c.on_binary(&Uint8Array::new(&buf).to_vec(), now_ms());
            }
        }
        pump(&inner);
    });
    let weak = Rc::downgrade(inner);
    let on_close = Closure::<dyn FnMut(JsValue)>::new(move |e: JsValue| {
        let Some(inner) = weak.upgrade() else { return };
        let (code, reason) = e
            .dyn_into::<CloseEvent>()
            .map(|c| (c.code(), c.reason()))
            .unwrap_or((1006, String::new()));
        let has_core = {
            let mut b = inner.borrow_mut();
            match b.core.as_mut() {
                Some(c) => {
                    c.on_ws_close(code, &reason);
                    true
                }
                None => false,
            }
        };
        if has_core {
            pump(&inner);
        }
    });
    ws.set_onopen(Some(on_open.as_ref().unchecked_ref()));
    ws.set_onmessage(Some(on_message.as_ref().unchecked_ref()));
    ws.set_onclose(Some(on_close.as_ref().unchecked_ref()));
    let mut b = inner.borrow_mut();
    b.core = Some(core);
    b.socket_opened = false;
    b.ws = Some(ws);
    b.attempt_started = Some(now_ms());
    b.handlers = vec![on_open, on_message, on_close];
}

/// The browser relay transport (`apps/ui/src/protocol/client.ts` wraps it as a `Link`).
#[wasm_bindgen]
pub struct RelaySession {
    inner: Shared,
}

impl std::fmt::Debug for RelaySession {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("RelaySession").finish_non_exhaustive()
    }
}

async fn private_key(store: &KeyStore) -> Result<[u8; 32], JsValue> {
    let got = wasm_bindgen_futures::JsFuture::from(store.get(DEVICE_KEY)).await?;
    if let Some(arr) = got.dyn_ref::<Uint8Array>()
        && arr.length() == 32
    {
        let mut k = [0u8; 32];
        arr.copy_to(&mut k);
        return Ok(k);
    }
    let (private, _) = generate_keypair().map_err(|e| JsValue::from_str(&e.to_string()))?;
    wasm_bindgen_futures::JsFuture::from(
        store.put(DEVICE_KEY, Uint8Array::from(&private[..]).into()),
    )
    .await?;
    Ok(private)
}

fn session(route: Route) -> RelaySession {
    let usable = browser_routes(&route.routes, page_secure());
    RelaySession {
        inner: Rc::new(RefCell::new(Inner {
            route,
            usable,
            idx: 0,
            attempt_started: None,
            core: None,
            ws: None,
            on_batch: None,
            on_status: None,
            on_channel: None,
            connect_waiters: Vec::new(),
            closed: false,
            attempt: 0,
            ever_open: false,
            flush_scheduled: false,
            socket_opened: false,
            sas: None,
            handlers: Vec::new(),
            tick: None,
            flush: None,
            retry: None,
        })),
    }
}

#[wasm_bindgen]
impl RelaySession {
    /// From an invite or pairing link (or its bare fragment); the guest key comes from
    /// `keyStore` (created and stored on first use).
    #[wasm_bindgen(js_name = fromLink)]
    pub async fn from_link(fragment: String, key_store: KeyStore) -> Result<RelaySession, JsValue> {
        let private = private_key(&key_store).await?;
        let route =
            route_from_link(&fragment, private).map_err(|e| JsValue::from_str(&e.to_string()))?;
        Ok(session(route))
    }

    /// From an enrollment (device psk).
    #[wasm_bindgen(js_name = fromDevice)]
    pub async fn from_device(
        device: JsValue,
        key_store: KeyStore,
    ) -> Result<RelaySession, JsValue> {
        let get = |k: &str| -> Result<String, JsValue> {
            js_sys::Reflect::get(&device, &JsValue::from_str(k))?
                .as_string()
                .ok_or_else(|| JsValue::from_str(&format!("missing {k}")))
        };
        let err = |e: crate::core::CoreError| JsValue::from_str(&e.to_string());
        let private = private_key(&key_store).await?;
        let relay = js_sys::Reflect::get(&device, &JsValue::from_str("relay"))?
            .as_string()
            .unwrap_or_default();
        let routes = clean_routes(
            &relay,
            &routes_from_js(&js_sys::Reflect::get(
                &device,
                &JsValue::from_str("routes"),
            )?),
        );
        if routes.is_empty() {
            return Err(JsValue::from_str("missing relay or routes"));
        }
        Ok(session(Route {
            routes,
            daemon_id: get("daemonId")?,
            daemon_static: key32(&get("dk")?, "dk").map_err(err)?,
            grant: get("grant")?,
            psk: crate::core::Psk::Device(get("deviceId")?),
            secret: key32(&get("deviceSecret")?, "deviceSecret").map_err(err)?,
            client_private: private,
        }))
    }

    /// An enrolled reconnect (M5-INTERFACES §10.1): reads `enrollment:<daemon_id>` from the key
    /// store and handshakes with the device psk (HKDF(`device_secret`, label `device`)) and the
    /// same device key the join used.
    #[wasm_bindgen(js_name = fromEnrollment)]
    pub async fn from_enrollment(
        daemon_id: String,
        key_store: KeyStore,
    ) -> Result<RelaySession, JsValue> {
        let record =
            wasm_bindgen_futures::JsFuture::from(key_store.get(&format!("enrollment:{daemon_id}")))
                .await?;
        if record.is_undefined() || record.is_null() {
            return Err(JsValue::from_str("no enrollment stored for this daemon"));
        }
        let field = |obj: &JsValue, k: &str| -> Result<String, JsValue> {
            js_sys::Reflect::get(obj, &JsValue::from_str(k))?
                .as_string()
                .ok_or_else(|| JsValue::from_str(&format!("enrollment record has no {k}")))
        };
        let enrollment = js_sys::Reflect::get(&record, &JsValue::from_str("enrollment"))?;
        let private = private_key(&key_store).await?;
        let route = crate::core::route_from_enrollment(
            &crate::core::StoredEnrollment {
                relay: js_sys::Reflect::get(&record, &JsValue::from_str("relay"))?
                    .as_string()
                    .unwrap_or_default(),
                routes: routes_from_js(&js_sys::Reflect::get(
                    &record,
                    &JsValue::from_str("routes"),
                )?),
                daemon_id: field(&record, "daemon_id")?,
                dk: field(&record, "dk")?,
                device_id: field(&enrollment, "device_id")?,
                device_secret: field(&enrollment, "device_secret")?,
                grant: field(&enrollment, "grant")?,
                prefs: prefs_from_js(&js_sys::Reflect::get(&record, &JsValue::from_str("prefs"))?),
            },
            &daemon_id,
            private,
        )
        .map_err(|e| JsValue::from_str(&e.to_string()))?;
        Ok(session(route))
    }

    /// Route open + Noise IKpsk2 + mux. Resolves when L3 may flow (send `Hello` then).
    pub fn connect(&self) -> Promise {
        let inner = self.inner.clone();
        Promise::new(&mut |resolve, reject| {
            inner.borrow_mut().closed = false;
            inner.borrow_mut().idx = 0;
            inner.borrow_mut().connect_waiters.push((resolve, reject));
            status(&inner, "connecting", None);
            if inner.borrow().tick.is_none() {
                let weak = Rc::downgrade(&inner);
                let f = Closure::<dyn FnMut()>::new(move || {
                    let Some(inner) = weak.upgrade() else { return };
                    let now = now_ms();
                    let stuck = {
                        let b = inner.borrow();
                        let direct = b
                            .core
                            .as_ref()
                            .is_some_and(|c| c.via().kind == RouteKind::Direct && !c.is_open());
                        direct
                            && b.attempt_started
                                .is_some_and(|t| now.saturating_sub(t) >= ATTEMPT_MS)
                    };
                    if stuck {
                        return drop_socket(&inner, "route timed out");
                    }
                    if let Some(c) = inner.borrow_mut().core.as_mut() {
                        c.tick(now);
                    }
                    pump(&inner);
                });
                let id = web_sys::window()
                    .and_then(|w| {
                        w.set_interval_with_callback_and_timeout_and_arguments_0(
                            f.as_ref().unchecked_ref(),
                            1000,
                        )
                        .ok()
                    })
                    .unwrap_or(0);
                inner.borrow_mut().tick = Some((id, f));
            }
            open_socket(&inner);
        })
    }

    /// One L3 payload (codec tag included); channel 0 or the control channel is chosen inside.
    pub fn send(&self, payload: &[u8]) -> Result<(), JsValue> {
        {
            let mut b = self.inner.borrow_mut();
            let core = b
                .core
                .as_mut()
                .ok_or_else(|| JsValue::from_str("not connected"))?;
            core.send(Bytes::copy_from_slice(payload))
                .map_err(|e| JsValue::from_str(&e.to_string()))?;
        }
        pump(&self.inner);
        Ok(())
    }

    /// `cb(packed)`: payloads in `tandem_client::link::pack_batch` format, one call per frame.
    #[wasm_bindgen(js_name = onBatch)]
    pub fn on_batch(&self, cb: Function) {
        self.inner.borrow_mut().on_batch = Some(cb);
    }

    /// `cb(status, reason?)`: "connecting" | "open" | "reconnecting" | "closed".
    #[wasm_bindgen(js_name = onStatus)]
    pub fn on_status(&self, cb: Function) {
        self.inner.borrow_mut().on_status = Some(cb);
    }

    /// `cb(event, label, data?)` for daemon-opened raw channels (PTY views): "opened" | "data"
    /// | "closed".
    #[wasm_bindgen(js_name = onChannel)]
    pub fn on_channel(&self, cb: Function) {
        self.inner.borrow_mut().on_channel = Some(cb);
    }

    #[wasm_bindgen(js_name = channelSend)]
    pub fn channel_send(&self, label: &str, data: &[u8]) -> bool {
        let ok = self
            .inner
            .borrow_mut()
            .core
            .as_mut()
            .is_some_and(|c| c.channel_send(label, Bytes::copy_from_slice(data)));
        pump(&self.inner);
        ok
    }

    #[wasm_bindgen(js_name = channelAck)]
    pub fn channel_ack(&self, label: &str, bytes: u32) -> bool {
        let ok = self
            .inner
            .borrow_mut()
            .core
            .as_mut()
            .is_some_and(|c| c.channel_ack(label, bytes));
        pump(&self.inner);
        ok
    }

    #[wasm_bindgen(js_name = channelClose)]
    pub fn channel_close(&self, label: &str) -> bool {
        let ok = self
            .inner
            .borrow_mut()
            .core
            .as_mut()
            .is_some_and(|c| c.channel_close(label));
        pump(&self.inner);
        ok
    }

    /// Replaces the stored routes (from each `Welcome.routes`, M5-INTERFACES §15); the relay,
    /// if any, stays. Takes effect at the next (re)connect.
    #[wasm_bindgen(js_name = setRoutes)]
    pub fn set_routes(&self, routes: JsValue) {
        let mut b = self.inner.borrow_mut();
        let relay = b
            .route
            .routes
            .iter()
            .find(|r| r.kind == RouteKind::Relay)
            .map(|r| r.url.clone())
            .unwrap_or_default();
        let next = clean_routes(&relay, &routes_from_js(&routes));
        if next.is_empty() {
            return;
        }
        b.usable = browser_routes(&next, page_secure());
        b.route.routes = next;
    }

    /// The route in use or being tried, `{kind, via, url}` (undefined before `connect`).
    pub fn route(&self) -> JsValue {
        let b = self.inner.borrow();
        let Some(r) = b.core.as_ref().map(Core::via) else {
            return JsValue::UNDEFINED;
        };
        serde_json::to_string(r)
            .ok()
            .and_then(|j| js_sys::JSON::parse(&j).ok())
            .unwrap_or(JsValue::UNDEFINED)
    }

    /// The 6-character SAS of the current handshake ("" before the first one).
    pub fn sas(&self) -> String {
        self.inner.borrow().sas.clone().unwrap_or_default()
    }

    pub fn close(&self) {
        let tick = {
            let mut b = self.inner.borrow_mut();
            b.closed = true;
            b.tick.take()
        };
        if let (Some((id, _)), Some(w)) = (tick, web_sys::window()) {
            w.clear_interval_with_handle(id);
        }
        drop_socket(&self.inner, "closed by the page");
    }
}
