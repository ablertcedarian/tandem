//! The gateway as an MCP client (SPEC §7 "Upstream"): one connection per server, either a
//! stdio child (newline-delimited JSON-RPC, own process group) or a streamable-HTTP endpoint
//! (POST with JSON or SSE replies, `Mcp-Session-Id`, a GET stream for server notifications).
//!
//! The official `rmcp` SDK was considered and not used: the gateway forwards JSON-RPC verbatim
//! (unknown methods and fields included), rewrites only ids and headers, and runs its own OAuth
//! (CIMD, paste-back, relay redirects), which a typed client API gets in the way of. This client
//! is the small part of the protocol that forwarding needs.

use std::collections::HashMap;
use std::process::Stdio;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, PoisonError, RwLock, Weak};
use std::time::Duration;

use futures::StreamExt;
use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::process::{Child, ChildStdin};
use tokio::sync::{broadcast, oneshot};

use super::jsonrpc;

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum UpstreamError {
    /// HTTP 401, or 403 `insufficient_scope`: the gateway needs (new) consent.
    #[error("sign-in required")]
    Auth {
        resource_metadata: Option<String>,
        scope: Option<String>,
        insufficient_scope: bool,
    },
    /// The server's HTTP session is gone (404 with `Mcp-Session-Id`): re-initialize.
    #[error("upstream session expired")]
    SessionExpired,
    #[error("timed out")]
    Timeout,
    /// The request provably never reached the server (the connection was already closed, the
    /// write to the child failed, the TCP connect failed): safe to resend on a new connection.
    #[error("{0}")]
    NotSent(String),
    /// Anything else, including a connection lost after the request went out. The server may
    /// have acted on it, so this is never resent automatically.
    #[error("{0}")]
    Unavailable(String),
}

/// `http://` is allowed only to loopback hosts (local servers, tests) unless `allow_any_http`
/// is set; everything else must be `https://`. Used for upstream MCP servers and for OAuth
/// endpoints, which carry bearer tokens and secrets.
pub fn transport_allowed(url: &reqwest::Url, allow_any_http: bool) -> bool {
    match url.scheme() {
        "https" => true,
        "http" => allow_any_http || is_loopback(url),
        _ => false,
    }
}

/// `localhost`, `127.0.0.0/8` or `::1`.
pub fn is_loopback(url: &reqwest::Url) -> bool {
    let Some(host) = url.host_str() else {
        return false;
    };
    let host = host.trim_start_matches('[').trim_end_matches(']');
    host.eq_ignore_ascii_case("localhost")
        || host
            .parse::<std::net::IpAddr>()
            .is_ok_and(|ip| ip.is_loopback())
}

/// A connection target with every `${...}` reference already resolved.
#[derive(Debug, Clone)]
pub enum Target {
    Stdio {
        command: String,
        args: Vec<String>,
        env: Vec<(String, String)>,
    },
    Http {
        url: String,
        headers: Vec<(String, String)>,
        bearer: Option<String>,
        /// Plain `http://` to non-loopback hosts too (tests only; never in production).
        allow_insecure: bool,
    },
}

/// Parses `WWW-Authenticate: Bearer k="v", k2=v2` into its parameters.
pub fn parse_www_authenticate(h: &str) -> HashMap<String, String> {
    let mut out = HashMap::new();
    let rest = h.trim();
    if !rest.contains('=') {
        // A bare scheme (`Bearer`) has no parameters.
        return out;
    }
    let rest = rest
        .split_once(char::is_whitespace)
        .filter(|(scheme, _)| !scheme.contains('='))
        .map_or(rest, |(_, r)| r);
    let mut chars = rest.chars().peekable();
    loop {
        while matches!(chars.peek(), Some(c) if c.is_whitespace() || *c == ',') {
            chars.next();
        }
        let key: String = chars
            .by_ref()
            .take_while(|c| *c != '=')
            .collect::<String>()
            .trim()
            .to_ascii_lowercase();
        if key.is_empty() {
            break;
        }
        let mut val = String::new();
        if chars.peek() == Some(&'"') {
            chars.next();
            while let Some(c) = chars.next() {
                match c {
                    '\\' => {
                        if let Some(n) = chars.next() {
                            val.push(n);
                        }
                    }
                    '"' => break,
                    c => val.push(c),
                }
            }
        } else {
            while let Some(c) = chars.peek() {
                if *c == ',' {
                    break;
                }
                val.push(*c);
                chars.next();
            }
            val = val.trim().to_owned();
        }
        out.insert(key, val);
    }
    out
}

/// Incremental `text/event-stream` parser: yields each event's joined `data:` lines.
#[derive(Debug, Default)]
pub struct SseParser {
    buf: String,
    data: Vec<String>,
}

impl SseParser {
    pub fn push(&mut self, bytes: &[u8]) -> Vec<String> {
        self.buf.push_str(&String::from_utf8_lossy(bytes));
        let mut out = Vec::new();
        while let Some(nl) = self.buf.find('\n') {
            let line: String = self.buf.drain(..=nl).collect();
            let line = line.trim_end_matches(['\n', '\r']);
            if line.is_empty() {
                if !self.data.is_empty() {
                    out.push(self.data.join("\n"));
                    self.data.clear();
                }
            } else if let Some(d) = line.strip_prefix("data:") {
                self.data.push(d.strip_prefix(' ').unwrap_or(d).to_owned());
            }
            // `event:`, `id:`, `retry:` and comments carry nothing the gateway needs.
        }
        out
    }
}

type Pending = Arc<Mutex<HashMap<u64, oneshot::Sender<Value>>>>;

struct Shared {
    pending: Pending,
    notes: broadcast::Sender<Value>,
    closed: AtomicBool,
    stderr_tail: Mutex<String>,
}

impl Shared {
    fn fail_all(&self) {
        self.closed.store(true, Ordering::SeqCst);
        self.pending
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clear();
    }
}

/// Answers a request the server sends to the client. tandem offers no sampling or elicitation
/// to upstream servers yet; `ping` and an empty `roots/list` keep well-behaved servers happy.
fn answer_server_request(msg: &Value) -> Value {
    let id = jsonrpc::id(msg).cloned().unwrap_or(Value::Null);
    match jsonrpc::method(msg) {
        Some("ping") => jsonrpc::result(&id, json!({})),
        Some("roots/list") => jsonrpc::result(&id, json!({"roots": []})),
        _ => jsonrpc::error(
            &id,
            jsonrpc::METHOD_NOT_FOUND,
            "not offered by the tandem gateway",
        ),
    }
}

struct StdioConn {
    stdin: Arc<tokio::sync::Mutex<ChildStdin>>,
    _child: Mutex<Child>,
    /// The child's process group (it leads it): `npx -> node`, `sh -c` wrappers and other
    /// grandchildren are in it and are signalled together (SPEC §4.4).
    pgid: Option<u32>,
    terminated: AtomicBool,
}

impl StdioConn {
    /// SIGTERM to the whole group, then SIGKILL after a grace period. Idempotent. Uses
    /// `kill(1)` because the workspace forbids `unsafe` (no direct `killpg`).
    fn terminate_group(&self) {
        let Some(pgid) = self.pgid else { return };
        if self.terminated.swap(true, Ordering::SeqCst) {
            return;
        }
        signal_group("TERM", pgid);
        std::thread::spawn(move || {
            std::thread::sleep(Duration::from_secs(2));
            signal_group("KILL", pgid);
        });
    }
}

impl Drop for StdioConn {
    fn drop(&mut self) {
        self.terminate_group();
    }
}

fn signal_group(sig: &str, pgid: u32) {
    let _ = std::process::Command::new("kill")
        .arg(format!("-{sig}"))
        .arg("--")
        .arg(format!("-{pgid}"))
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status();
}

struct HttpConn {
    client: reqwest::Client,
    url: reqwest::Url,
    headers: Vec<(String, String)>,
    bearer: RwLock<Option<String>>,
    session_id: RwLock<Option<String>>,
    protocol: RwLock<Option<String>>,
}

enum Kind {
    Stdio(Box<StdioConn>),
    Http(Arc<HttpConn>),
}

/// One initialized connection to an upstream server.
pub struct Upstream {
    kind: Kind,
    shared: Arc<Shared>,
    next_id: AtomicU64,
    timeout: Duration,
    /// The server's `initialize` result (capabilities, serverInfo, protocolVersion).
    pub init: Value,
}

impl std::fmt::Debug for Upstream {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Upstream")
            .field(
                "kind",
                &match self.kind {
                    Kind::Stdio(_) => "stdio",
                    Kind::Http(_) => "http",
                },
            )
            .field("closed", &self.is_closed())
            .finish_non_exhaustive()
    }
}

impl Upstream {
    /// Connects and runs `initialize` / `notifications/initialized`.
    pub async fn connect(
        target: Target,
        connect_timeout: Duration,
        call_timeout: Duration,
    ) -> Result<Self, UpstreamError> {
        let shared = Arc::new(Shared {
            pending: Arc::default(),
            notes: broadcast::channel(64).0,
            closed: AtomicBool::new(false),
            stderr_tail: Mutex::default(),
        });
        let kind = match target {
            Target::Stdio { command, args, env } => {
                Kind::Stdio(Box::new(spawn_stdio(&command, &args, &env, &shared)?))
            }
            Target::Http {
                url,
                headers,
                bearer,
                allow_insecure,
            } => {
                let url = reqwest::Url::parse(&url)
                    .map_err(|e| UpstreamError::Unavailable(format!("bad url: {e}")))?;
                if !transport_allowed(&url, allow_insecure) {
                    return Err(UpstreamError::Unavailable(
                        "upstream MCP servers must use https (http only on loopback)".into(),
                    ));
                }
                let client = reqwest::Client::builder()
                    .connect_timeout(connect_timeout)
                    .redirect(reqwest::redirect::Policy::limited(5))
                    .build()
                    .map_err(|e| UpstreamError::Unavailable(e.to_string()))?;
                Kind::Http(Arc::new(HttpConn {
                    client,
                    url,
                    headers,
                    bearer: RwLock::new(bearer),
                    session_id: RwLock::default(),
                    protocol: RwLock::default(),
                }))
            }
        };
        let mut up = Self {
            kind,
            shared,
            next_id: AtomicU64::new(1),
            timeout: connect_timeout,
            init: Value::Null,
        };
        let resp = up
            .call(
                "initialize",
                Some(json!({
                    "protocolVersion": jsonrpc::PROTOCOL_VERSIONS[0],
                    "capabilities": {"roots": {"listChanged": false}},
                    "clientInfo": {"name": "tandem", "version": env!("CARGO_PKG_VERSION")},
                })),
            )
            .await?;
        let init = match resp.get("result") {
            Some(r) => r.clone(),
            None => {
                return Err(UpstreamError::Unavailable(format!(
                    "initialize failed: {}",
                    resp.get("error").unwrap_or(&Value::Null)
                )));
            }
        };
        if let Kind::Http(h) = &up.kind {
            *h.protocol.write().unwrap_or_else(PoisonError::into_inner) = init
                .get("protocolVersion")
                .and_then(Value::as_str)
                .map(str::to_owned);
        }
        up.notify(jsonrpc::notification("notifications/initialized", None))
            .await?;
        up.init = init;
        up.timeout = call_timeout;
        if let Kind::Http(h) = &up.kind {
            spawn_get_stream(Arc::downgrade(h), Arc::downgrade(&up.shared));
        }
        Ok(up)
    }

    pub fn is_closed(&self) -> bool {
        self.shared.closed.load(Ordering::SeqCst)
    }

    /// Server-originated notifications (`notifications/tools/list_changed`, ...).
    pub fn notifications(&self) -> broadcast::Receiver<Value> {
        self.shared.notes.subscribe()
    }

    /// Replaces the OAuth access token used on later requests.
    pub fn set_bearer(&self, token: Option<String>) {
        if let Kind::Http(h) = &self.kind {
            *h.bearer.write().unwrap_or_else(PoisonError::into_inner) = token;
        }
    }

    pub fn last_stderr(&self) -> String {
        self.shared
            .stderr_tail
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }

    /// A request of our own; answers the whole response message.
    pub async fn call(&self, method: &str, params: Option<Value>) -> Result<Value, UpstreamError> {
        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        self.roundtrip(id, jsonrpc::request(&json!(id), method, params))
            .await
    }

    /// Forwards a downstream request verbatim apart from its id, which is mapped to one of
    /// ours and back. `on_id` learns the upstream id (for `notifications/cancelled`).
    pub async fn forward(
        &self,
        mut msg: Value,
        on_id: impl FnOnce(u64),
    ) -> Result<Value, UpstreamError> {
        let original = msg.get("id").cloned().unwrap_or(Value::Null);
        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        on_id(id);
        msg["id"] = json!(id);
        let mut resp = self.roundtrip(id, msg).await?;
        resp["id"] = original;
        Ok(resp)
    }

    pub async fn notify(&self, msg: Value) -> Result<(), UpstreamError> {
        match &self.kind {
            Kind::Stdio(s) => write_line(&s.stdin, &msg).await,
            Kind::Http(h) => post(h, &self.shared, &msg, None).await.map(|_| ()),
        }
    }

    async fn roundtrip(&self, id: u64, msg: Value) -> Result<Value, UpstreamError> {
        if self.is_closed() {
            return Err(UpstreamError::NotSent(self.closed_message()));
        }
        let fut = async {
            match &self.kind {
                Kind::Stdio(s) => {
                    let (tx, rx) = oneshot::channel();
                    self.shared
                        .pending
                        .lock()
                        .unwrap_or_else(PoisonError::into_inner)
                        .insert(id, tx);
                    // The reader may have failed everything between the check above and the
                    // insert; the request has not been written yet.
                    if self.is_closed() {
                        self.forget(id);
                        return Err(UpstreamError::NotSent(self.closed_message()));
                    }
                    if let Err(e) = write_line(&s.stdin, &msg).await {
                        self.forget(id);
                        return Err(UpstreamError::NotSent(e.to_string()));
                    }
                    // Written: from here a lost connection means "may have run".
                    rx.await.map_err(|_| {
                        UpstreamError::Unavailable(format!(
                            "the connection was lost mid-request ({})",
                            self.closed_message()
                        ))
                    })
                }
                Kind::Http(h) => post(h, &self.shared, &msg, Some(id))
                    .await?
                    .ok_or_else(|| UpstreamError::Unavailable("no response".into())),
            }
        };
        match tokio::time::timeout(self.timeout, fut).await {
            Ok(r) => r,
            Err(_) => {
                self.forget(id);
                Err(UpstreamError::Timeout)
            }
        }
    }

    fn forget(&self, id: u64) {
        self.shared
            .pending
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .remove(&id);
    }

    fn closed_message(&self) -> String {
        let tail = self.last_stderr();
        if tail.is_empty() {
            "the server exited".into()
        } else {
            format!("the server exited: {}", tail.trim())
        }
    }

    /// Ends an HTTP session (DELETE) or the stdio child.
    pub async fn close(&self) {
        self.shared.fail_all();
        if let Kind::Stdio(s) = &self.kind {
            s.terminate_group();
        }
        if let Kind::Http(h) = &self.kind {
            let sid = h
                .session_id
                .read()
                .unwrap_or_else(PoisonError::into_inner)
                .clone();
            if let Some(sid) = sid {
                let _ = h
                    .client
                    .delete(h.url.clone())
                    .header("Mcp-Session-Id", sid)
                    .timeout(Duration::from_secs(2))
                    .send()
                    .await;
            }
        }
    }
}

async fn write_line(
    stdin: &tokio::sync::Mutex<ChildStdin>,
    msg: &Value,
) -> Result<(), UpstreamError> {
    let mut line =
        serde_json::to_vec(msg).map_err(|e| UpstreamError::Unavailable(e.to_string()))?;
    line.push(b'\n');
    let mut w = stdin.lock().await;
    w.write_all(&line)
        .await
        .map_err(|e| UpstreamError::Unavailable(format!("writing to the server: {e}")))?;
    w.flush()
        .await
        .map_err(|e| UpstreamError::Unavailable(e.to_string()))
}

fn spawn_stdio(
    command: &str,
    args: &[String],
    env: &[(String, String)],
    shared: &Arc<Shared>,
) -> Result<StdioConn, UpstreamError> {
    let mut cmd = tokio::process::Command::new(command);
    cmd.args(args)
        .env_clear()
        .envs(env.iter().map(|(k, v)| (k, v)))
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        // Own process group (SPEC §4.4) so a teardown reaches the server's children too.
        .process_group(0)
        .kill_on_drop(true);
    let gate = crate::sandbox::spawning();
    let mut child = cmd
        .spawn()
        .map_err(|e| UpstreamError::Unavailable(format!("cannot start `{command}`: {e}")))?;
    let pgid = child.id();
    crate::sandbox::register(
        pgid.unwrap_or(0),
        crate::sandbox::SpawnKind::McpServer,
        None,
        None,
    );
    drop(gate);
    let stdin = Arc::new(tokio::sync::Mutex::new(
        child.stdin.take().expect("piped stdin"),
    ));
    let stdout = child.stdout.take().expect("piped stdout");
    let stderr = child.stderr.take().expect("piped stderr");

    let s = shared.clone();
    tokio::spawn(async move {
        let mut lines = BufReader::new(stderr).lines();
        while let Ok(Some(line)) = lines.next_line().await {
            tracing::debug!(target: "tandemd::mcp::stderr", "{line}");
            let mut tail = s.stderr_tail.lock().unwrap_or_else(PoisonError::into_inner);
            tail.push_str(&line);
            tail.push('\n');
            if tail.len() > 2048 {
                let cut = tail.len() - 2048;
                let cut = (cut..tail.len())
                    .find(|i| tail.is_char_boundary(*i))
                    .unwrap_or(0);
                tail.drain(..cut);
            }
        }
    });

    let s = shared.clone();
    let writer = stdin.clone();
    tokio::spawn(async move {
        let mut lines = BufReader::new(stdout).lines();
        while let Ok(Some(line)) = lines.next_line().await {
            let Ok(msg) = serde_json::from_str::<Value>(&line) else {
                tracing::debug!("non-JSON line from an MCP server");
                continue;
            };
            dispatch(&s, msg, |reply| {
                let writer = writer.clone();
                tokio::spawn(async move {
                    let _ = write_line(&writer, &reply).await;
                });
            });
        }
        s.fail_all();
    });
    Ok(StdioConn {
        stdin,
        _child: Mutex::new(child),
        pgid,
        terminated: AtomicBool::new(false),
    })
}

/// Routes one message from the server: responses to their waiter, requests answered through
/// `reply`, notifications broadcast.
fn dispatch(shared: &Shared, msg: Value, reply: impl FnOnce(Value)) {
    if jsonrpc::is_response(&msg) {
        let id = msg.get("id").and_then(Value::as_u64);
        let tx = id.and_then(|id| {
            shared
                .pending
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .remove(&id)
        });
        if let Some(tx) = tx {
            let _ = tx.send(msg);
        }
    } else if jsonrpc::is_request(&msg) {
        reply(answer_server_request(&msg));
    } else if jsonrpc::is_notification(&msg) {
        let _ = shared.notes.send(msg);
    }
}

/// The `error.message` of a JSON-RPC (or `{"error": "..."}`) body, else the body itself.
fn error_message(body: &str) -> String {
    let v: Option<serde_json::Value> = serde_json::from_str(body).ok();
    let msg = v.as_ref().and_then(|v| {
        let e = v.get("error")?;
        e.get("message")
            .and_then(|m| m.as_str())
            .or(e.as_str())
            .map(str::to_owned)
    });
    msg.unwrap_or_else(|| body.trim().to_owned())
}

fn auth_error(resp: &reqwest::Response) -> Option<UpstreamError> {
    let status = resp.status().as_u16();
    if status != 401 && status != 403 {
        return None;
    }
    let params = resp
        .headers()
        .get_all(reqwest::header::WWW_AUTHENTICATE)
        .iter()
        .filter_map(|v| v.to_str().ok())
        .map(parse_www_authenticate)
        .next()
        .unwrap_or_default();
    let insufficient = params.get("error").map(String::as_str) == Some("insufficient_scope");
    if status == 403 && !insufficient {
        return None;
    }
    Some(UpstreamError::Auth {
        resource_metadata: params.get("resource_metadata").cloned(),
        scope: params.get("scope").cloned(),
        insufficient_scope: insufficient,
    })
}

fn request_builder(h: &HttpConn, method: reqwest::Method) -> reqwest::RequestBuilder {
    let mut b = h.client.request(method, h.url.clone());
    for (k, v) in &h.headers {
        b = b.header(k, v);
    }
    if let Some(t) = h
        .bearer
        .read()
        .unwrap_or_else(PoisonError::into_inner)
        .as_ref()
    {
        b = b.bearer_auth(t);
    }
    if let Some(s) = h
        .session_id
        .read()
        .unwrap_or_else(PoisonError::into_inner)
        .as_ref()
    {
        b = b.header("Mcp-Session-Id", s);
    }
    if let Some(p) = h
        .protocol
        .read()
        .unwrap_or_else(PoisonError::into_inner)
        .as_ref()
    {
        b = b.header("MCP-Protocol-Version", p);
    }
    b
}

/// POSTs one message. For a request (`want = Some(id)`), answers its response, read from a
/// JSON body or from the SSE stream the server opened for it.
async fn post(
    h: &Arc<HttpConn>,
    shared: &Arc<Shared>,
    msg: &Value,
    want: Option<u64>,
) -> Result<Option<Value>, UpstreamError> {
    let resp = request_builder(h, reqwest::Method::POST)
        .header(
            reqwest::header::ACCEPT,
            "application/json, text/event-stream",
        )
        .json(msg)
        .send()
        .await
        .map_err(|e| {
            if e.is_connect() || e.is_builder() {
                UpstreamError::NotSent(format!("request failed: {e}"))
            } else {
                UpstreamError::Unavailable(format!("request failed: {e}"))
            }
        })?;
    if let Some(e) = auth_error(&resp) {
        return Err(e);
    }
    let status = resp.status();
    if status.as_u16() == 404
        && h.session_id
            .read()
            .unwrap_or_else(PoisonError::into_inner)
            .is_some()
    {
        return Err(UpstreamError::SessionExpired);
    }
    if let Some(sid) = resp
        .headers()
        .get("mcp-session-id")
        .and_then(|v| v.to_str().ok())
    {
        *h.session_id.write().unwrap_or_else(PoisonError::into_inner) = Some(sid.to_owned());
    }
    if !status.is_success() {
        let body = resp.text().await.unwrap_or_default();
        let snippet: String = error_message(&body).chars().take(300).collect();
        return Err(UpstreamError::Unavailable(format!(
            "HTTP {status}: {snippet}"
        )));
    }
    let Some(want) = want else {
        return Ok(None);
    };
    if status.as_u16() == 202 {
        return Ok(None);
    }
    let is_sse = resp
        .headers()
        .get(reqwest::header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .is_some_and(|t| t.starts_with("text/event-stream"));
    let matches =
        |m: &Value| jsonrpc::is_response(m) && m.get("id").and_then(Value::as_u64) == Some(want);
    if !is_sse {
        let body: Value = resp
            .json()
            .await
            .map_err(|e| UpstreamError::Unavailable(format!("bad JSON reply: {e}")))?;
        let msgs = match body {
            Value::Array(a) => a,
            v => vec![v],
        };
        let mut found = None;
        for m in msgs {
            if found.is_none() && matches(&m) {
                found = Some(m);
            } else {
                dispatch(shared, m, |r| reply_over_http(h, shared, r));
            }
        }
        return Ok(found);
    }
    let mut stream = resp.bytes_stream();
    let mut parser = SseParser::default();
    while let Some(chunk) = stream.next().await {
        let chunk = chunk.map_err(|e| UpstreamError::Unavailable(format!("stream: {e}")))?;
        for data in parser.push(&chunk) {
            let Ok(m) = serde_json::from_str::<Value>(&data) else {
                continue;
            };
            if matches(&m) {
                return Ok(Some(m));
            }
            dispatch(shared, m, |r| reply_over_http(h, shared, r));
        }
    }
    Err(UpstreamError::Unavailable(
        "the server closed the stream without a response".into(),
    ))
}

fn reply_over_http(h: &Arc<HttpConn>, shared: &Arc<Shared>, reply: Value) {
    let (h, shared) = (h.clone(), shared.clone());
    tokio::spawn(async move {
        let _ = post(&h, &shared, &reply, None).await;
    });
}

/// The optional GET stream on which a streamable-HTTP server sends notifications outside any
/// request. Reconnects with backoff while the connection lives; a 405 means "not offered".
fn spawn_get_stream(h: Weak<HttpConn>, shared: Weak<Shared>) {
    tokio::spawn(async move {
        let mut backoff = Duration::from_millis(500);
        loop {
            let (Some(conn), Some(sh)) = (h.upgrade(), shared.upgrade()) else {
                return;
            };
            if sh.closed.load(Ordering::SeqCst) {
                return;
            }
            let resp = request_builder(&conn, reqwest::Method::GET)
                .header(reqwest::header::ACCEPT, "text/event-stream")
                .send()
                .await;
            let resp = match resp {
                Ok(r) if r.status().is_success() => r,
                Ok(r) if matches!(r.status().as_u16(), 405 | 404 | 400) => return,
                _ => {
                    drop((conn, sh));
                    tokio::time::sleep(backoff).await;
                    backoff = (backoff * 2).min(Duration::from_secs(30));
                    continue;
                }
            };
            backoff = Duration::from_millis(500);
            drop(conn);
            let mut stream = resp.bytes_stream();
            let mut parser = SseParser::default();
            while let Some(Ok(chunk)) = stream.next().await {
                for data in parser.push(&chunk) {
                    if let Ok(m) = serde_json::from_str::<Value>(&data) {
                        let Some(conn) = h.upgrade() else { return };
                        dispatch(&sh, m, |r| reply_over_http(&conn, &sh, r));
                    }
                }
                if sh.closed.load(Ordering::SeqCst) {
                    return;
                }
            }
            drop(sh);
            tokio::time::sleep(backoff).await;
        }
    });
}

#[cfg(test)]
mod tests {
    #[test]
    fn error_message_prefers_the_json_rpc_message() {
        let body = r#"{"jsonrpc":"2.0","id":null,"error":{"code":-32600,"message":"App is not enabled for Slack MCP server access."}}"#;
        assert_eq!(
            super::error_message(body),
            "App is not enabled for Slack MCP server access."
        );
        assert_eq!(super::error_message(r#"{"error":"nope"}"#), "nope");
        assert_eq!(super::error_message(" plain text \n"), "plain text");
    }

    use super::*;

    #[test]
    fn www_authenticate() {
        let p = parse_www_authenticate(
            r#"Bearer resource_metadata="https://x/.well-known/oauth-protected-resource", scope="a b", error=insufficient_scope"#,
        );
        assert_eq!(
            p["resource_metadata"],
            "https://x/.well-known/oauth-protected-resource"
        );
        assert_eq!(p["scope"], "a b");
        assert_eq!(p["error"], "insufficient_scope");
        assert!(parse_www_authenticate("Bearer").is_empty());
        assert_eq!(
            parse_www_authenticate(r#"Bearer realm="a\"b""#)["realm"],
            "a\"b"
        );
    }

    fn alive(pid: &str) -> bool {
        std::process::Command::new("kill")
            .args(["-0", pid])
            .stderr(Stdio::null())
            .status()
            .is_ok_and(|s| s.success())
    }

    /// Closing a stdio upstream signals its whole process group: a grandchild the server
    /// started (`npx -> node`, `sh -c` wrappers) does not outlive it.
    #[tokio::test]
    async fn close_reaches_the_servers_grandchildren() {
        let dir = tempfile::tempdir().unwrap();
        let pidfile = dir.path().join("pid");
        let fixture = concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/tests/fixtures/mcp/stdio_server.py"
        );
        let script = format!(
            "sleep 300 & echo $! > '{}'; exec python3 '{fixture}'",
            pidfile.display()
        );
        let up = Upstream::connect(
            Target::Stdio {
                command: "/bin/sh".into(),
                args: vec!["-c".into(), script],
                env: vec![("PATH".into(), "/usr/bin:/bin".into())],
            },
            Duration::from_secs(10),
            Duration::from_secs(10),
        )
        .await
        .unwrap();
        let pid = std::fs::read_to_string(&pidfile).unwrap().trim().to_owned();
        assert!(alive(&pid));
        up.close().await;
        drop(up);
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        while alive(&pid) && std::time::Instant::now() < deadline {
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        assert!(!alive(&pid), "grandchild {pid} survived the teardown");
    }

    #[tokio::test]
    async fn plain_http_only_to_loopback() {
        let ok = |u: &str, any: bool| transport_allowed(&reqwest::Url::parse(u).unwrap(), any);
        assert!(ok("https://mcp.example.com/mcp", false));
        assert!(ok("http://127.0.0.1:3000/mcp", false));
        assert!(!ok("http://mcp.example.com/mcp", false));
        assert!(ok("http://mcp.example.com/mcp", true));
        assert!(!ok("ftp://127.0.0.1/x", true));
        let err = Upstream::connect(
            Target::Http {
                url: "http://mcp.example.com/mcp".into(),
                headers: vec![],
                bearer: Some("tok".into()),
                allow_insecure: false,
            },
            Duration::from_secs(1),
            Duration::from_secs(1),
        )
        .await
        .unwrap_err();
        assert!(err.to_string().contains("https"), "{err}");
    }

    #[test]
    fn sse_parses_across_chunks() {
        let mut p = SseParser::default();
        assert!(p.push(b"event: message\r\ndata: {\"a\":").is_empty());
        assert_eq!(
            p.push(b"1}\r\n\r\n: comment\n\ndata: x\ndata: y\n\n"),
            ["{\"a\":1}", "x\ny"]
        );
    }
}
