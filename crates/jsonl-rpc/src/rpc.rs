//! JSON-RPC 2.0 over a [`ChildIo`] (R3 §4.1), for Codex app-server and ACP agents.
//!
//! - Messages are classified by shape (T3 `protocol.ts:94-111`): `method`+`id` is a request from
//!   the child, `method` alone a notification, `id` with `result`/`error` a response.
//! - Codex omits the `"jsonrpc":"2.0"` member; [`RpcOptions::jsonrpc_member`] picks the dialect.
//!   Incoming messages are accepted either way.
//! - Requests from the child run on their own task, at most [`RpcOptions::max_server_requests`]
//!   at once (beyond that: `-32001` overloaded). Requests the handler says wait on a person
//!   ([`RequestHandler::parks`], e.g. approvals) count toward the separate, much larger
//!   [`RpcOptions::max_parked_requests`] instead, so hours-long prompts never starve the cap
//!   that protects against floods. Every request is answered: a handler error becomes an error
//!   response, a panicking handler `-32603`, and an oversize request whose `id` and `method`
//!   appear in the kept head of the line `-32600` "request too large".
//! - When stdout ends, the conn waits up to 250 ms for the exit status (T3
//!   `EXIT_STATUS_GRACE`), then fails every pending call with
//!   [`RpcError::ProcessExited`] carrying the status and a stderr excerpt. A failed write is
//!   reported the same way (EPIPE means the child is gone).

use std::sync::Arc;
use std::sync::atomic::{AtomicI64, AtomicU64, Ordering};
use std::time::Duration;

use futures::future::BoxFuture;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};
use tokio::sync::{Semaphore, watch};

use crate::line::{Line, LineReader, LineSender, LineWriter};
use crate::pending::Pending;
use crate::process::{ChildIo, ExitInfo, ExitWatch, ProcessControl};
use crate::stderr::StderrTail;

/// Grace for the exit status after stdout EOF.
pub const EXIT_STATUS_GRACE: Duration = Duration::from_millis(250);

#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(untagged)]
pub enum Id {
    Num(i64),
    Str(String),
}

impl std::fmt::Display for Id {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Num(n) => write!(f, "{n}"),
            Self::Str(s) => f.write_str(s),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, thiserror::Error)]
#[error("{message} ({code})")]
pub struct ErrorObject {
    pub code: i64,
    pub message: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub data: Option<Value>,
}

impl ErrorObject {
    pub const PARSE_ERROR: i64 = -32700;
    pub const INVALID_REQUEST: i64 = -32600;
    pub const METHOD_NOT_FOUND: i64 = -32601;
    pub const INVALID_PARAMS: i64 = -32602;
    pub const INTERNAL_ERROR: i64 = -32603;
    pub const OVERLOADED: i64 = -32001;

    pub fn new(code: i64, message: impl Into<String>) -> Self {
        Self {
            code,
            message: message.into(),
            data: None,
        }
    }

    pub fn method_not_found(method: &str) -> Self {
        Self::new(
            Self::METHOD_NOT_FOUND,
            format!("method not found: {method}"),
        )
    }
}

#[derive(Debug, Clone, PartialEq, thiserror::Error)]
pub enum RpcError {
    #[error("remote error: {0}")]
    Remote(ErrorObject),
    #[error("process exited ({exit}){}", stderr_suffix(.stderr))]
    ProcessExited { exit: ExitInfo, stderr: String },
    #[error("request timed out")]
    Timeout,
    #[error("malformed response: {0}")]
    Malformed(String),
}

fn stderr_suffix(s: &str) -> String {
    if s.is_empty() {
        String::new()
    } else {
        format!(": {s}")
    }
}

/// Answers requests the child sends (approvals, `fs/*`, `terminal/*`, ...). The future runs on
/// its own task; whatever it returns is sent back.
pub trait RequestHandler: Send + Sync + 'static {
    fn handle(
        &self,
        method: String,
        params: Option<Value>,
    ) -> BoxFuture<'static, Result<Value, ErrorObject>>;

    /// Like [`handle`](Self::handle), with the request's id (Codex names requests by id in
    /// `serverRequest/resolved`). The reader calls this one; the default ignores the id.
    fn handle_request(
        &self,
        id: &Id,
        method: String,
        params: Option<Value>,
    ) -> BoxFuture<'static, Result<Value, ErrorObject>> {
        let _ = id;
        self.handle(method, params)
    }

    /// Whether requests named `method` wait on a person (an approval or question). Those count
    /// toward [`RpcOptions::max_parked_requests`] instead of
    /// [`RpcOptions::max_server_requests`]. Decided before the handler runs, so the choice is
    /// deterministic however fast the child sends.
    fn parks(&self, method: &str) -> bool {
        let _ = method;
        false
    }
}

/// Receives notifications. Must not block: the reader calls it inline, and a blocked reader
/// would also stall responses. Drivers coalesce deltas here rather than queue without bound.
pub trait NotificationSink: Send + Sync + 'static {
    fn notify(&self, method: String, params: Option<Value>, raw: Value);
    /// The child is gone; called once after pending calls have failed.
    fn closed(&self, exit: ExitInfo) {
        let _ = exit;
    }
}

/// Refuses every request with method-not-found.
#[derive(Debug, Default, Clone, Copy)]
pub struct NoHandler;

impl RequestHandler for NoHandler {
    fn handle(
        &self,
        method: String,
        _params: Option<Value>,
    ) -> BoxFuture<'static, Result<Value, ErrorObject>> {
        Box::pin(async move { Err(ErrorObject::method_not_found(&method)) })
    }
}

#[derive(Debug, Clone)]
pub struct RpcOptions {
    pub max_line: usize,
    /// Bounded writer queue, in frames.
    pub write_queue: usize,
    pub max_server_requests: usize,
    /// Cap on requests waiting on a person at once (see [`RequestHandler::parks`]).
    pub max_parked_requests: usize,
    /// Write `"jsonrpc":"2.0"` on outgoing messages (ACP yes, Codex no).
    pub jsonrpc_member: bool,
    /// Default deadline for [`RpcConn::request`]; `None` waits forever.
    pub request_timeout: Option<Duration>,
    /// Id of the first request this conn sends. A conn re-attached to a child that an earlier
    /// conn already talked to starts far above the old ids, so a late reply to an old request
    /// can never be mistaken for a reply to a new one.
    pub first_request_id: i64,
}

impl Default for RpcOptions {
    fn default() -> Self {
        Self {
            max_line: crate::DEFAULT_MAX_LINE,
            write_queue: 256,
            max_server_requests: 32,
            max_parked_requests: 4096,
            jsonrpc_member: true,
            request_timeout: None,
            first_request_id: 1,
        }
    }
}

type Reply = Result<Value, RpcError>;

struct Inner {
    sender: LineSender,
    pending: Pending<Id, Reply>,
    next_id: AtomicI64,
    /// Stream offset just past the last line the reader dispatched.
    offset: Arc<AtomicU64>,
    opts: RpcOptions,
    stderr: StderrTail,
    exit: ExitWatch,
    control: Arc<dyn ProcessControl>,
    closed: watch::Receiver<Option<ExitInfo>>,
}

/// A JSON-RPC connection to one child. Cheap to clone.
#[derive(Clone)]
pub struct RpcConn {
    inner: Arc<Inner>,
}

impl std::fmt::Debug for RpcConn {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("RpcConn")
            .field("pending", &self.inner.pending.len())
            .field("closed", &*self.inner.closed.borrow())
            .finish_non_exhaustive()
    }
}

impl RpcConn {
    /// Starts the reader and writer tasks over `io`.
    pub fn start(
        io: ChildIo,
        handler: Arc<dyn RequestHandler>,
        sink: Arc<dyn NotificationSink>,
        opts: RpcOptions,
    ) -> Self {
        let ChildIo {
            stdout,
            stdin,
            stderr,
            exit,
            control,
            stdout_offset,
        } = io;
        let (sender, _writer) = LineWriter::spawn(stdin, opts.write_queue);
        let (closed_tx, closed) = watch::channel(None);
        let offset = Arc::new(AtomicU64::new(stdout_offset));
        let inner = Arc::new(Inner {
            sender,
            pending: Pending::new(),
            next_id: AtomicI64::new(opts.first_request_id),
            offset: offset.clone(),
            opts,
            stderr,
            exit,
            control,
            closed,
        });
        let reader = LineReader::with_offset(stdout, inner.opts.max_line, stdout_offset);
        tokio::spawn(read_loop(
            Arc::downgrade(&inner),
            inner.exit.clone(),
            inner.stderr.clone(),
            inner.opts.clone(),
            reader,
            handler,
            sink,
            closed_tx,
            offset,
        ));
        Self { inner }
    }

    /// Stream offset just past the last stdout line dispatched (what a shim re-attach resumes
    /// from).
    pub fn stdout_offset(&self) -> u64 {
        self.inner.offset.load(Ordering::Relaxed)
    }

    /// Sends a request and waits for its result, using the default timeout.
    pub async fn request(&self, method: &str, params: Option<Value>) -> Result<Value, RpcError> {
        self.request_with_timeout(method, params, self.inner.opts.request_timeout)
            .await
    }

    pub async fn request_with_timeout(
        &self,
        method: &str,
        params: Option<Value>,
        timeout: Option<Duration>,
    ) -> Result<Value, RpcError> {
        self.send_request(method, params, timeout).await?.await
    }

    /// Writes a request and returns a future for its reply. The request is on the wire (in
    /// the writer queue, in call order) when this returns, so a caller can issue several
    /// requests in a fixed order and await the replies elsewhere without ever blocking the
    /// task that issued them (R3 §2.5: never await replies on the reader or an event loop).
    pub async fn send_request(
        &self,
        method: &str,
        params: Option<Value>,
        timeout: Option<Duration>,
    ) -> Result<BoxFuture<'static, Result<Value, RpcError>>, RpcError> {
        let id = Id::Num(self.inner.next_id.fetch_add(1, Ordering::Relaxed));
        let mut msg = Map::new();
        if self.inner.opts.jsonrpc_member {
            msg.insert("jsonrpc".into(), json!("2.0"));
        }
        msg.insert(
            "id".into(),
            serde_json::to_value(&id).unwrap_or(Value::Null),
        );
        msg.insert("method".into(), json!(method));
        if let Some(p) = params {
            msg.insert("params".into(), p);
        }
        // Register before writing: the reply may beat the write call back.
        let rx = self.inner.pending.register(id.clone());
        // The reader fails pending calls *before* publishing `closed`, so a call registered
        // after that point would wait forever: check now that we are registered.
        if self.inner.closed.borrow().is_some() {
            self.inner.pending.remove(&id);
            return Err(self.exited_error().await);
        }
        if self
            .inner
            .sender
            .send_json(&Value::Object(msg))
            .await
            .is_err()
        {
            self.inner.pending.remove(&id);
            return Err(self.exited_error().await);
        }
        let conn = self.clone();
        Ok(Box::pin(async move {
            let wait = async {
                match rx.await {
                    Ok(reply) => reply,
                    // The reader dropped the waiter without a value: it is shutting down.
                    Err(_) => Err(conn.exited_error().await),
                }
            };
            match timeout {
                Some(limit) => match tokio::time::timeout(limit, wait).await {
                    Ok(reply) => reply,
                    Err(_) => {
                        conn.inner.pending.remove(&id);
                        Err(RpcError::Timeout)
                    }
                },
                None => wait.await,
            }
        }))
    }

    /// The default request timeout this conn was built with.
    pub fn default_timeout(&self) -> Option<Duration> {
        self.inner.opts.request_timeout
    }

    pub async fn notify(&self, method: &str, params: Option<Value>) -> Result<(), RpcError> {
        let mut msg = Map::new();
        if self.inner.opts.jsonrpc_member {
            msg.insert("jsonrpc".into(), json!("2.0"));
        }
        msg.insert("method".into(), json!(method));
        if let Some(p) = params {
            msg.insert("params".into(), p);
        }
        match self.inner.sender.send_json(&Value::Object(msg)).await {
            Ok(()) => Ok(()),
            Err(_) => Err(self.exited_error().await),
        }
    }

    pub fn stderr(&self) -> &StderrTail {
        &self.inner.stderr
    }

    pub fn control(&self) -> &Arc<dyn ProcessControl> {
        &self.inner.control
    }

    /// The exit status once the reader has seen EOF.
    pub fn closed_status(&self) -> Option<ExitInfo> {
        *self.inner.closed.borrow()
    }

    /// Waits until the child's stdout ended and pending calls failed.
    pub async fn closed(&self) -> ExitInfo {
        let mut rx = self.inner.closed.clone();
        match rx.wait_for(Option::is_some).await {
            Ok(v) => v.unwrap_or_default(),
            Err(_) => ExitInfo::default(),
        }
    }

    /// Graceful end: close stdin, then TERM/KILL the group per `grace`.
    pub async fn shutdown(&self, grace: crate::process::Grace) -> ExitInfo {
        self.inner.sender.close();
        let mut exit = self.inner.exit.clone();
        crate::process::shutdown_gracefully(self.inner.control.as_ref(), &mut exit, grace).await
    }

    pub fn pending_len(&self) -> usize {
        self.inner.pending.len()
    }

    async fn exited_error(&self) -> RpcError {
        let mut exit = self.inner.exit.clone();
        let info = exit
            .wait_timeout(EXIT_STATUS_GRACE)
            .await
            .unwrap_or_default();
        RpcError::ProcessExited {
            exit: info,
            stderr: self.inner.stderr.error_line().unwrap_or_default(),
        }
    }
}

#[allow(clippy::too_many_arguments)]
async fn read_loop<R>(
    inner: std::sync::Weak<Inner>,
    mut exit: ExitWatch,
    stderr: StderrTail,
    opts: RpcOptions,
    mut reader: LineReader<R>,
    handler: Arc<dyn RequestHandler>,
    sink: Arc<dyn NotificationSink>,
    closed_tx: watch::Sender<Option<ExitInfo>>,
    offset: Arc<AtomicU64>,
) where
    R: tokio::io::AsyncRead + Unpin,
{
    let in_flight = Arc::new(Semaphore::new(opts.max_server_requests.max(1)));
    let parked = Arc::new(Semaphore::new(opts.max_parked_requests.max(1)));
    loop {
        offset.store(reader.offset(), Ordering::Relaxed);
        let line = match reader.next_line().await {
            Ok(Some(Line::Data(bytes))) => bytes,
            Ok(Some(Line::Oversize { len, head })) => {
                on_oversize(&inner, opts.jsonrpc_member, len, &head);
                continue;
            }
            Ok(None) | Err(_) => break,
        };
        if line.iter().all(u8::is_ascii_whitespace) {
            continue;
        }
        let value: Value = match serde_json::from_slice(&line) {
            Ok(v) => v,
            Err(e) => {
                tracing::warn!(error = %e, "jsonl-rpc: non-JSON line from child");
                continue;
            }
        };
        let Value::Object(mut obj) = value else {
            tracing::warn!("jsonl-rpc: non-object message from child");
            continue;
        };
        let method = obj.get("method").and_then(Value::as_str).map(str::to_owned);
        let id = obj
            .get("id")
            .filter(|v| !v.is_null())
            .and_then(|v| Id::deserialize(v).ok());
        match (method, id) {
            (Some(method), Some(id)) => {
                let params = obj.remove("params");
                // Replies go through the conn's sender; once every `RpcConn` is gone the writer
                // closes (stdin EOF) and nothing is left to answer to.
                let Some(reply_to) = inner.upgrade().map(|i| i.sender.clone()) else {
                    continue;
                };
                let jsonrpc = opts.jsonrpc_member;
                let cap = if handler.parks(&method) {
                    &parked
                } else {
                    &in_flight
                };
                match cap.clone().try_acquire_owned() {
                    Ok(permit) => {
                        let fut = handler.handle_request(&id, method, params);
                        tokio::spawn(async move {
                            // A nested task turns a handler panic into an error reply.
                            let result = match tokio::spawn(fut).await {
                                Ok(r) => r,
                                Err(_) => Err(ErrorObject::new(
                                    ErrorObject::INTERNAL_ERROR,
                                    "request handler failed",
                                )),
                            };
                            drop(permit);
                            let _ = reply_to.send_json(&response(jsonrpc, &id, result)).await;
                        });
                    }
                    Err(_) => {
                        let err = ErrorObject::new(ErrorObject::OVERLOADED, "overloaded");
                        tokio::spawn(async move {
                            let _ = reply_to.send_json(&response(jsonrpc, &id, Err(err))).await;
                        });
                    }
                }
            }
            (Some(method), None) => {
                let params = obj.get("params").cloned();
                sink.notify(method, params, Value::Object(obj));
            }
            (None, Some(id)) => {
                let reply = if let Some(err) = obj.remove("error") {
                    match ErrorObject::deserialize(&err) {
                        Ok(e) => Err(RpcError::Remote(e)),
                        Err(e) => Err(RpcError::Malformed(e.to_string())),
                    }
                } else {
                    Ok(obj.remove("result").unwrap_or(Value::Null))
                };
                let resolved = match inner.upgrade() {
                    Some(inner) => inner.pending.resolve(&id, reply),
                    None => false,
                };
                if !resolved {
                    tracing::debug!(%id, "jsonl-rpc: response for unknown or expired request");
                }
            }
            (None, None) => tracing::warn!("jsonl-rpc: message with neither method nor id"),
        }
    }
    let info = exit
        .wait_timeout(EXIT_STATUS_GRACE)
        .await
        .unwrap_or_default();
    let excerpt = stderr.error_line().unwrap_or_default();
    if let Some(inner) = inner.upgrade() {
        inner.pending.fail_all(|| {
            Err(RpcError::ProcessExited {
                exit: info,
                stderr: excerpt.clone(),
            })
        });
    }
    let _ = closed_tx.send(Some(info));
    sink.closed(info);
}

/// An oversize line was dropped. If its kept head shows a request from the child (`id` and
/// `method`), answer it with `-32600` so the child is not left waiting forever; if it shows a
/// response (`id` without `method`), fail that pending call instead of letting it time out.
fn on_oversize(inner: &std::sync::Weak<Inner>, jsonrpc: bool, len: u64, head: &[u8]) {
    let (id, method) = top_level_id_method(head);
    let Some(inner) = inner.upgrade() else {
        return;
    };
    match (id, method) {
        (Some(id), Some(method)) => {
            tracing::warn!(len, %id, method, "jsonl-rpc: oversize request answered with an error");
            let err = ErrorObject::new(ErrorObject::INVALID_REQUEST, "request too large");
            let reply_to = inner.sender.clone();
            tokio::spawn(async move {
                let _ = reply_to.send_json(&response(jsonrpc, &id, Err(err))).await;
            });
        }
        (Some(id), None) => {
            tracing::warn!(len, %id, "jsonl-rpc: oversize response");
            let msg = format!("response of {len} bytes exceeds the line limit");
            inner.pending.resolve(&id, Err(RpcError::Malformed(msg)));
        }
        (None, method) => {
            tracing::warn!(len, method, "jsonl-rpc: dropped oversize line");
        }
    }
}

/// Finds the top-level `id` and `method` members in a (possibly truncated) JSON object.
/// Nested members are skipped, so an `id` inside `params` is never mistaken for the message's.
fn top_level_id_method(head: &[u8]) -> (Option<Id>, Option<String>) {
    let mut id = None;
    let mut method = None;
    let mut depth = 0usize;
    let mut i = 0usize;
    // At depth 1, whether the next string is an object key.
    let mut expect_key = false;
    while i < head.len() {
        match head[i] {
            b'{' | b'[' => {
                depth += 1;
                expect_key = depth == 1 && head[i] == b'{';
                i += 1;
            }
            b'}' | b']' => {
                depth = depth.saturating_sub(1);
                i += 1;
            }
            b',' => {
                expect_key = depth == 1;
                i += 1;
            }
            b'"' => {
                let Some(end) = string_end(head, i) else {
                    break;
                };
                if depth == 1 && expect_key {
                    expect_key = false;
                    let key = &head[i + 1..end];
                    let mut j = end + 1;
                    while j < head.len() && (head[j].is_ascii_whitespace() || head[j] == b':') {
                        j += 1;
                    }
                    let value_end = scalar_end(head, j);
                    if let Some(ve) = value_end {
                        let raw = &head[j..ve];
                        match key {
                            b"id" => id = serde_json::from_slice::<Id>(raw).ok(),
                            b"method" => method = serde_json::from_slice::<String>(raw).ok(),
                            _ => {}
                        }
                    }
                    i = j;
                } else {
                    i = end + 1;
                }
            }
            _ => i += 1,
        }
    }
    (id, method)
}

/// Index of the closing quote of the string starting at `start`.
fn string_end(b: &[u8], start: usize) -> Option<usize> {
    let mut i = start + 1;
    while i < b.len() {
        match b[i] {
            b'\\' => i += 2,
            b'"' => return Some(i),
            _ => i += 1,
        }
    }
    None
}

/// End (exclusive) of a string or number scalar starting at `start`; `None` for anything else
/// or a value cut off by the end of `b`.
fn scalar_end(b: &[u8], start: usize) -> Option<usize> {
    match b.get(start)? {
        b'"' => string_end(b, start).map(|e| e + 1),
        c if c.is_ascii_digit() || *c == b'-' => {
            let end = (start..b.len()).find(|&k| !matches!(b[k], b'0'..=b'9' | b'-'))?;
            Some(end)
        }
        _ => None,
    }
}

fn response(jsonrpc: bool, id: &Id, result: Result<Value, ErrorObject>) -> Value {
    let mut msg = Map::new();
    if jsonrpc {
        msg.insert("jsonrpc".into(), json!("2.0"));
    }
    msg.insert("id".into(), serde_json::to_value(id).unwrap_or(Value::Null));
    match result {
        Ok(v) => msg.insert("result".into(), v),
        Err(e) => msg.insert(
            "error".into(),
            serde_json::to_value(e).unwrap_or(Value::Null),
        ),
    };
    Value::Object(msg)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn finds_top_level_id_and_method_in_a_truncated_head() {
        let head =
            br#"{"id":7,"method":"item/x/requestApproval","params":{"id":"nested","text":"aaaa"#;
        assert_eq!(
            top_level_id_method(head),
            (Some(Id::Num(7)), Some("item/x/requestApproval".into()))
        );
        let head = br#"{"jsonrpc":"2.0","params":{"id":3,"method":"no"},"method":"m","id":"s1"}"#;
        assert_eq!(
            top_level_id_method(head),
            (Some(Id::Str("s1".into())), Some("m".into()))
        );
        let head = br#"{"id":12,"result":{"method":"x","data":"zzzz"#;
        assert_eq!(top_level_id_method(head), (Some(Id::Num(12)), None));
        let head = br#"{"method":"note","params":{"text":"a\"b"#;
        assert_eq!(top_level_id_method(head), (None, Some("note".into())));
        // An id cut off mid-number is not trusted.
        assert_eq!(top_level_id_method(br#"{"id":12"#), (None, None));
    }
}
