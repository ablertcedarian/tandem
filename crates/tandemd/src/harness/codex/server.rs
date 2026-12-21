//! One long-lived `codex app-server` per account (SPEC §5, R3 §1, §4.2), shared by every thread
//! on that account.
//!
//! - Initialize is single-flight and gated on the version in `userAgent` (≥ [`MIN_VERSION`]).
//!   A second `initialize` answered `-32600 "Already initialized"` counts as success: it happens
//!   after an interrupted init and when re-attaching to a shim-held server (R3 §5 #1).
//! - A hung initialize retires the whole process (every thread would wait behind it).
//! - The reader only routes (R3 §5 #11): notifications go to the thread's [`Inbox`] by
//!   `threadId` (sub-agent threads to their parent's), server requests to the thread's session,
//!   which always answers; requests for unknown threads get a safe refusal.
//! - Discovery calls (`model/list`, `account/rateLimits/read`) have deadlines and degrade to
//!   "unknown" (R3 §5 #15).
//!
//! Design after T3 Code (MIT) `apps/server/src/orchestration-v2/Adapters/CodexAdapterV2.ts`
//! (initialize 2341-2393, request routing 3622-3668) and
//! `packages/effect-codex-app-server/src/protocol.ts` (server requests 150-176, 330-401).

use std::collections::HashMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::time::Duration;

use codex_proto::{MIN_VERSION, Version};
use futures::future::BoxFuture;
use jsonl_rpc::rpc::{NotificationSink, RequestHandler};
use jsonl_rpc::{ChildIo, ErrorObject, ExitInfo, Grace, Id, RpcConn, RpcError, RpcOptions};
use parking_lot::Mutex;
use serde_json::{Value, json};
use tokio::sync::oneshot;

use super::inbox::{Inbound, Inbox, Stream};
use super::usage::RateLimits;
use crate::harness::HarnessError;

#[derive(Debug, Clone)]
pub struct ServerOptions {
    pub init_timeout: Duration,
    /// Default deadline for requests the driver sends.
    pub request_timeout: Duration,
    /// Deadline for discovery calls.
    pub discovery_timeout: Duration,
    pub grace: Grace,
    /// Client name/version sent in `initialize`.
    pub client_name: String,
    pub client_version: String,
    /// Skip `model/list` and `account/rateLimits/read` after initialize (replays that do not
    /// record them).
    pub discover: bool,
}

impl Default for ServerOptions {
    fn default() -> Self {
        Self {
            init_timeout: Duration::from_secs(30),
            request_timeout: Duration::from_secs(120),
            discovery_timeout: Duration::from_secs(10),
            // T3 force-kills 2 s after SIGTERM (`CodexAdapterV2.ts:1893`).
            grace: Grace {
                after_eof: Duration::from_secs(3),
                after_term: Duration::from_secs(2),
            },
            client_name: "tandem".into(),
            client_version: env!("CARGO_PKG_VERSION").into(),
            discover: true,
        }
    }
}

/// `initialize` params (R3 §2.1): experimental API on (several fields tandem sends exist only
/// there), and `turn/diff/updated` opted out — tandem computes diffs from git (R3 §5 #8).
pub fn initialize_params(opts: &ServerOptions) -> Value {
    json!({
        "clientInfo": {
            "name": opts.client_name,
            "title": "tandem",
            "version": opts.client_version,
        },
        "capabilities": {
            "experimentalApi": true,
            "optOutNotificationMethods": ["turn/diff/updated"],
        }
    })
}

/// Bounds for notifications that arrive for a thread id no session has registered yet
/// (`thread/started` can beat the `thread/start` reply).
const ORPHAN_THREADS: usize = 64;
const ORPHAN_ENTRIES: usize = 512;

#[derive(Default)]
struct Routes {
    threads: HashMap<String, Arc<Inbox>>,
    /// Sub-agent thread → parent thread.
    aliases: HashMap<String, String>,
    orphans: HashMap<String, Vec<Inbound>>,
}

impl Routes {
    fn inbox(&self, thread: &str) -> Option<Arc<Inbox>> {
        if let Some(i) = self.threads.get(thread) {
            return Some(i.clone());
        }
        let mut t = thread;
        // Nested sub-agents: follow aliases to the root.
        for _ in 0..8 {
            match self.aliases.get(t) {
                Some(parent) => {
                    if let Some(i) = self.threads.get(parent) {
                        return Some(i.clone());
                    }
                    t = parent;
                }
                None => break,
            }
        }
        None
    }

    fn orphan(&mut self, thread: &str, ev: Inbound) {
        if !self.orphans.contains_key(thread) && self.orphans.len() >= ORPHAN_THREADS {
            return;
        }
        let q = self.orphans.entry(thread.to_string()).or_default();
        if q.len() < ORPHAN_ENTRIES {
            q.push(ev);
        }
    }
}

/// Shared state between the reader callbacks and the server handle.
pub struct Router {
    routes: Mutex<Routes>,
    limits: Mutex<RateLimits>,
    exited: Mutex<Option<ExitInfo>>,
}

impl std::fmt::Debug for Router {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Router").finish_non_exhaustive()
    }
}

fn thread_of(params: &Value) -> Option<&str> {
    params
        .get("threadId")
        .and_then(Value::as_str)
        .or_else(|| params.get("thread")?.get("id")?.as_str())
}

impl Router {
    fn new() -> Self {
        Self {
            routes: Mutex::new(Routes::default()),
            limits: Mutex::new(RateLimits::default()),
            exited: Mutex::new(None),
        }
    }

    fn broadcast(&self, method: &str, params: &Value) {
        let inboxes: Vec<Arc<Inbox>> = self.routes.lock().threads.values().cloned().collect();
        for i in inboxes {
            i.push(Inbound::Note {
                method: method.to_string(),
                params: params.clone(),
            });
        }
    }
}

impl NotificationSink for Router {
    fn notify(&self, method: String, params: Option<Value>, _raw: Value) {
        let params = params.unwrap_or(Value::Null);
        match method.as_str() {
            "account/rateLimits/updated" => {
                if let Some(s) = params.get("rateLimits") {
                    self.limits.lock().apply(s);
                }
                self.broadcast(&method, &params);
                return;
            }
            "account/updated" => {
                self.broadcast(&method, &params);
                return;
            }
            "thread/started" => {
                // A sub-agent thread routes to its parent's session.
                let thread = params.get("thread");
                let id = thread.and_then(|t| t.get("id")).and_then(Value::as_str);
                let parent = thread
                    .and_then(|t| t.get("parentThreadId"))
                    .and_then(Value::as_str);
                if let (Some(id), Some(parent)) = (id, parent) {
                    let mut r = self.routes.lock();
                    if id != parent {
                        r.aliases.insert(id.to_string(), parent.to_string());
                    }
                }
            }
            _ => {}
        }
        let Some(thread) = thread_of(&params).map(str::to_owned) else {
            // Thread-less notices (warnings, config warnings) go to every live session.
            if matches!(
                method.as_str(),
                "warning" | "configWarning" | "deprecationNotice"
            ) {
                self.broadcast(&method, &params);
            }
            return;
        };
        let ev = match Stream::for_method(&method, &params) {
            Some(stream) => Inbound::Delta {
                thread_id: thread.clone(),
                item_id: params
                    .get("itemId")
                    .and_then(Value::as_str)
                    .unwrap_or_default()
                    .to_string(),
                stream,
                text: params
                    .get("delta")
                    .and_then(Value::as_str)
                    .unwrap_or_default()
                    .to_string(),
            },
            None => Inbound::Note { method, params },
        };
        let mut r = self.routes.lock();
        match r.inbox(&thread) {
            Some(inbox) => {
                drop(r);
                inbox.push(ev);
            }
            None => r.orphan(&thread, ev),
        }
    }

    fn closed(&self, exit: ExitInfo) {
        *self.exited.lock() = Some(exit);
        let inboxes: Vec<Arc<Inbox>> = self.routes.lock().threads.values().cloned().collect();
        for i in inboxes {
            i.push(Inbound::ServerExited(exit));
        }
    }
}

/// The answer Codex gets when no session can answer a request: refuse without approving
/// anything (and `cancel`, never `decline`, for elicitations: R3 §5 #13).
pub fn refusal(method: &str) -> Result<Value, ErrorObject> {
    Ok(match method {
        "item/commandExecution/requestApproval" | "item/fileChange/requestApproval" => {
            json!({"decision": "cancel"})
        }
        "item/permissions/requestApproval" => json!({"permissions": {}, "scope": "turn"}),
        "item/tool/requestUserInput" => json!({"answers": {}}),
        "mcpServer/elicitation/request" => json!({"action": "cancel"}),
        "item/tool/call" => json!({
            "success": false,
            "contentItems": [{"type": "inputText", "text": "tool not available"}]
        }),
        // Legacy v1 approvals: ReviewDecision.
        "applyPatchApproval" | "execCommandApproval" => json!({"decision": "abort"}),
        other => return Err(ErrorObject::method_not_found(other)),
    })
}

struct Handler {
    router: Arc<Router>,
}

impl RequestHandler for Handler {
    fn handle(
        &self,
        method: String,
        _params: Option<Value>,
    ) -> BoxFuture<'static, Result<Value, ErrorObject>> {
        Box::pin(async move { refusal(&method) })
    }

    fn handle_request(
        &self,
        id: &Id,
        method: String,
        params: Option<Value>,
    ) -> BoxFuture<'static, Result<Value, ErrorObject>> {
        let params = params.unwrap_or(Value::Null);
        let inbox = thread_of(&params).and_then(|t| self.router.routes.lock().inbox(t));
        let id = id.clone();
        Box::pin(async move {
            let Some(inbox) = inbox else {
                return refusal(&method);
            };
            let (tx, rx) = oneshot::channel();
            inbox.push(Inbound::Request {
                id,
                method: method.clone(),
                params,
                reply: tx,
            });
            match rx.await {
                Ok(answer) => answer,
                // The session ended or the request was withdrawn: still answer
                // (R3 §5 #10, "Codex waits for an answer regardless").
                Err(_) => refusal(&method),
            }
        })
    }

    /// Every Codex server request is an approval, elicitation or user-input prompt that may
    /// wait on a person for hours, and the conn is shared by all threads of the account: none
    /// of them may count toward the 32-request flood cap.
    fn parks(&self, _method: &str) -> bool {
        true
    }
}

/// A running, initialized app-server.
pub struct AppServer {
    conn: RpcConn,
    router: Arc<Router>,
    pub version: Version,
    pub user_agent: Option<String>,
    /// The app-server process, when known (port scan root for its threads' tools).
    pub pid: Option<u32>,
    models: Mutex<Vec<Value>>,
    sessions: AtomicUsize,
    retired: AtomicBool,
    opts: ServerOptions,
}

impl std::fmt::Debug for AppServer {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("AppServer")
            .field("version", &self.version)
            .field("sessions", &self.sessions.load(Ordering::Relaxed))
            .finish_non_exhaustive()
    }
}

impl AppServer {
    /// Starts the RPC conn over `io`, initializes and discovers. `known_version` is used when
    /// `initialize` cannot report one (a re-attached, already initialized server).
    pub async fn start(
        io: ChildIo,
        opts: ServerOptions,
        known_version: Option<Version>,
    ) -> Result<Arc<Self>, HarnessError> {
        let router = Arc::new(Router::new());
        let pid = io.control.pid();
        let conn = RpcConn::start(
            io,
            Arc::new(Handler {
                router: router.clone(),
            }),
            router.clone(),
            RpcOptions {
                max_line: jsonl_rpc::CODEX_MAX_LINE,
                jsonrpc_member: false,
                request_timeout: Some(opts.request_timeout),
                ..RpcOptions::default()
            },
        );
        let (version, user_agent) = match initialize(&conn, &opts).await {
            Ok(Some(ua)) => match Version::from_user_agent(&ua) {
                Some(v) => (v, Some(ua)),
                None => {
                    conn.shutdown(opts.grace).await;
                    return Err(HarnessError::Protocol(format!(
                        "codex initialize: no version in userAgent {ua:?}"
                    )));
                }
            },
            Ok(None) => match known_version {
                Some(v) => (v, None),
                None => {
                    conn.shutdown(opts.grace).await;
                    return Err(HarnessError::Protocol(
                        "codex app-server was already initialized and its version is unknown"
                            .into(),
                    ));
                }
            },
            Err(e) => {
                conn.shutdown(opts.grace).await;
                return Err(e);
            }
        };
        if !version.meets_floor() {
            conn.shutdown(opts.grace).await;
            return Err(HarnessError::Unavailable(format!(
                "Codex {version} is older than the supported {MIN_VERSION}"
            )));
        }
        let server = Arc::new(Self {
            conn,
            router,
            version,
            user_agent,
            pid,
            models: Mutex::new(Vec::new()),
            sessions: AtomicUsize::new(0),
            retired: AtomicBool::new(false),
            opts,
        });
        if server.opts.discover {
            server.discover().await;
        }
        Ok(server)
    }

    async fn discover(&self) {
        let t = Some(self.opts.discovery_timeout);
        match self
            .conn
            .request_with_timeout("model/list", Some(json!({})), t)
            .await
        {
            Ok(v) => {
                let models = v
                    .get("data")
                    .and_then(Value::as_array)
                    .cloned()
                    .unwrap_or_default();
                *self.models.lock() = models;
            }
            Err(e) => tracing::warn!(error = %e, "codex model/list failed; models unknown"),
        }
        match self
            .conn
            .request_with_timeout("account/rateLimits/read", None, t)
            .await
        {
            Ok(v) => *self.router.limits.lock() = RateLimits::from_read(&v),
            Err(e) => tracing::debug!(error = %e, "codex account/rateLimits/read failed"),
        }
    }

    pub fn conn(&self) -> &RpcConn {
        &self.conn
    }

    pub fn options(&self) -> &ServerOptions {
        &self.opts
    }

    /// Raw `model/list` entries from startup.
    pub fn models(&self) -> Vec<Value> {
        self.models.lock().clone()
    }

    pub fn rate_limits(&self) -> RateLimits {
        self.router.limits.lock().clone()
    }

    /// Routes `thread`'s notifications and requests to `inbox`, delivering anything that
    /// arrived before registration.
    pub fn register(&self, thread: &str, inbox: Arc<Inbox>) {
        let orphans = {
            let mut r = self.router.routes.lock();
            r.threads.insert(thread.to_string(), inbox.clone());
            r.orphans.remove(thread).unwrap_or_default()
        };
        for ev in orphans {
            inbox.push(ev);
        }
        // Sub-agent threads that already announced themselves under this parent.
        let children: Vec<String> = {
            let r = self.router.routes.lock();
            r.aliases
                .iter()
                .filter(|(_, p)| p.as_str() == thread)
                .map(|(c, _)| c.clone())
                .collect()
        };
        for c in children {
            let orphans = self.router.routes.lock().orphans.remove(&c);
            for ev in orphans.unwrap_or_default() {
                inbox.push(ev);
            }
        }
        if let Some(exit) = *self.router.exited.lock() {
            inbox.push(Inbound::ServerExited(exit));
        }
    }

    /// Routes a sub-agent thread to its parent's inbox.
    pub fn alias(&self, child: &str, parent: &str) {
        let orphans = {
            let mut r = self.router.routes.lock();
            if child != parent {
                r.aliases.insert(child.to_string(), parent.to_string());
            }
            r.orphans.remove(child)
        };
        if let Some(inbox) = self.router.routes.lock().inbox(parent) {
            for ev in orphans.unwrap_or_default() {
                inbox.push(ev);
            }
        }
    }

    pub fn unregister(&self, thread: &str) {
        let mut r = self.router.routes.lock();
        r.threads.remove(thread);
        r.aliases.retain(|_, p| p != thread);
    }

    pub fn session_opened(&self) {
        self.sessions.fetch_add(1, Ordering::Relaxed);
    }

    pub fn session_closed(&self) {
        self.sessions.fetch_sub(1, Ordering::Relaxed);
    }

    pub fn session_count(&self) -> usize {
        self.sessions.load(Ordering::Relaxed)
    }

    pub fn exited(&self) -> Option<ExitInfo> {
        *self.router.exited.lock()
    }

    pub fn is_retired(&self) -> bool {
        self.retired.load(Ordering::Relaxed) || self.exited().is_some()
    }

    /// Stops the process group (stdin EOF, TERM, KILL; grandchildren too: R3 §5 #14).
    pub async fn shutdown(&self) -> ExitInfo {
        self.retired.store(true, Ordering::Relaxed);
        self.conn.shutdown(self.opts.grace).await
    }

    /// Kills a server that stopped responding (an interrupt that never completed).
    pub fn retire_now(&self) {
        self.retired.store(true, Ordering::Relaxed);
        let _ = self.conn.control().signal(jsonl_rpc::Signal::Kill);
    }
}

/// Sends `initialize` and `initialized`. `Ok(Some(userAgent))` on a fresh server, `Ok(None)`
/// when it was already initialized.
pub async fn initialize(
    conn: &RpcConn,
    opts: &ServerOptions,
) -> Result<Option<String>, HarnessError> {
    let reply = conn
        .request_with_timeout(
            "initialize",
            Some(initialize_params(opts)),
            Some(opts.init_timeout),
        )
        .await;
    let ua = match reply {
        Ok(v) => Some(
            v.get("userAgent")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_string(),
        ),
        Err(RpcError::Remote(e)) if is_already_initialized(&e) => None,
        Err(RpcError::Timeout) => {
            return Err(HarnessError::Protocol(
                "codex initialize timed out; the app-server was retired".into(),
            ));
        }
        Err(RpcError::ProcessExited { exit, stderr }) => {
            return Err(HarnessError::Unavailable(format!(
                "codex app-server exited during initialize ({exit}){}",
                if stderr.is_empty() {
                    String::new()
                } else {
                    format!(": {stderr}")
                }
            )));
        }
        Err(e) => return Err(HarnessError::Protocol(format!("codex initialize: {e}"))),
    };
    if ua.is_some() {
        conn.notify("initialized", None)
            .await
            .map_err(|e| HarnessError::Protocol(format!("codex initialized: {e}")))?;
    }
    Ok(ua)
}

/// `{"code":-32600,"message":"Already initialized"}` (verified on 0.166 and 0.173).
pub fn is_already_initialized(e: &ErrorObject) -> bool {
    e.code == ErrorObject::INVALID_REQUEST
        && e.message
            .to_ascii_lowercase()
            .contains("already initialized")
}
