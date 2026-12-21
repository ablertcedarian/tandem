//! Typed L3 client over a [`crate::link`] (headless use: tests, `bench/ssh`, tooling). The
//! desktop webview speaks L3 itself in its decode Worker; this is the same protocol in Rust.
//!
//! [`Client`] is one connection. [`Session`] adds **reconnect with resume** (SPEC §9): after a
//! drop it reconnects through a [`Connector`] with backoff, restarts subscriptions with the
//! `Hello.resume` cursors it tracked, and re-sends every un-acked mutation under its original
//! `op_id` (the daemon dedups per principal for 24 h, so nothing runs twice). Reads that were in
//! flight fail with `unavailable`, exactly as the UI's `Environment` does
//! (`apps/ui/src/state/environment.ts`).

use std::collections::{BTreeMap, HashMap};
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, Instant};

use bytes::Bytes;
use futures_lite::BoxFuture;
use sha2::Digest;
use tandem_proto::{
    BlobRef, ClientKind, ClientMsg, DeviceInfo, ErrorCode, Goaway, Hello, OpId, PROTO_VERSION,
    ResumeCursor, Rpc, RpcError, RpcOk, Seq, ServerMsg, ThreadId, UploadRequest, Welcome, codec,
};
use tokio::sync::{mpsc, oneshot};

use crate::link::{self, LinkEvent, LinkHandle, Stream};

/// Tiny local stand-in so the crate does not need `futures` for one type alias.
mod futures_lite {
    pub type BoxFuture<'a, T> = std::pin::Pin<Box<dyn std::future::Future<Output = T> + Send + 'a>>;
}

#[derive(Debug, thiserror::Error)]
pub enum ClientError {
    #[error(transparent)]
    Io(#[from] std::io::Error),
    #[error("daemon sent goaway: {0:?}")]
    Goaway(Goaway),
    #[error("connection closed: {0}")]
    Closed(String),
    #[error("handshake timed out")]
    Timeout,
}

/// A non-reply message with its arrival time and encoded size.
#[derive(Debug, Clone)]
pub struct Received {
    pub at: Instant,
    pub size: usize,
    pub msg: ServerMsg,
}

pub fn hello(name: &str, kind: ClientKind, resume: Vec<ResumeCursor>) -> Hello {
    Hello {
        proto_min: PROTO_VERSION,
        proto_max: PROTO_VERSION,
        client_version: env!("CARGO_PKG_VERSION").into(),
        caps: Vec::new(),
        device: DeviceInfo {
            name: name.into(),
            kind,
            platform: std::env::consts::OS.into(),
        },
        resume,
    }
}

fn unavailable(why: &str) -> RpcError {
    RpcError::new(ErrorCode::Unavailable, format!("connection closed: {why}"))
}

type Reply = oneshot::Sender<Result<RpcOk, RpcError>>;
type Pending = Arc<Mutex<HashMap<u32, Reply>>>;

/// One connection, handshake done.
#[derive(Debug)]
pub struct Client {
    link: LinkHandle,
    pending: Pending,
    next_id: AtomicU32,
    stream: tokio::sync::Mutex<mpsc::UnboundedReceiver<Received>>,
    pub welcome: Welcome,
    reason: Arc<Mutex<Option<String>>>,
    task: tokio::task::JoinHandle<()>,
}

impl Drop for Client {
    fn drop(&mut self) {
        self.link.close();
        self.task.abort();
    }
}

impl Client {
    pub async fn connect<T: Stream>(transport: T, hello: Hello) -> Result<Self, ClientError> {
        let (link, events) = link::spawn(transport);
        Self::over(link, events, hello).await
    }

    /// Runs the handshake on an already spawned link.
    pub async fn over(
        link: LinkHandle,
        mut events: mpsc::UnboundedReceiver<LinkEvent>,
        hello: Hello,
    ) -> Result<Self, ClientError> {
        let payload = codec::encode(&ClientMsg::Hello(hello)).expect("hello serializes");
        if !link.send(payload.into()) {
            return Err(ClientError::Closed("before hello".into()));
        }
        let pending: Pending = Arc::default();
        let (stream_tx, mut stream) = mpsc::unbounded_channel();
        let p = pending.clone();
        let reason: Arc<Mutex<Option<String>>> = Arc::default();
        let r = reason.clone();
        let task = tokio::spawn(async move {
            let why = pump(&mut events, &stream_tx, &p).await;
            for (_, tx) in p.lock().unwrap_or_else(PoisonError::into_inner).drain() {
                let _ = tx.send(Err(unavailable(&why)));
            }
            *r.lock().unwrap_or_else(PoisonError::into_inner) = Some(why);
        });
        let welcome = loop {
            match stream.recv().await.map(|r| r.msg) {
                Some(ServerMsg::Welcome(w)) => break w,
                Some(ServerMsg::Goaway(g)) => {
                    task.abort();
                    return Err(ClientError::Goaway(g));
                }
                Some(_) => continue,
                None => return Err(ClientError::Closed("before welcome".into())),
            }
        };
        Ok(Self {
            link,
            pending,
            next_id: AtomicU32::new(1),
            stream: tokio::sync::Mutex::new(stream),
            welcome,
            reason,
            task,
        })
    }

    /// Why the connection ended, once it has.
    pub fn close_reason(&self) -> Option<String> {
        self.reason
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }

    pub async fn call(&self, rpc: Rpc) -> Result<RpcOk, RpcError> {
        let op_id = rpc.is_mutation().then(OpId::new);
        self.call_with(op_id, rpc).await
    }

    pub async fn call_with(&self, op_id: Option<OpId>, rpc: Rpc) -> Result<RpcOk, RpcError> {
        let rx = self.send_call(op_id, rpc);
        rx.await
            .unwrap_or_else(|_| Err(unavailable("driver stopped")))
    }

    fn send_call(
        &self,
        op_id: Option<OpId>,
        rpc: Rpc,
    ) -> oneshot::Receiver<Result<RpcOk, RpcError>> {
        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        let (tx, rx) = oneshot::channel();
        self.pending
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .insert(id, tx);
        let payload = codec::encode(&ClientMsg::Call { id, op_id, rpc }).expect("calls serialize");
        if !self.link.send(payload.into())
            && let Some(tx) = self
                .pending
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .remove(&id)
        {
            let _ = tx.send(Err(unavailable("link closed")));
        }
        rx
    }

    /// Uploads `data` on a bulk channel (SPEC §3) and returns the stored blob.
    pub async fn upload(&self, mime: &str, data: Bytes) -> Result<BlobRef, RpcError> {
        let req = UploadRequest {
            mime: mime.into(),
            size: data.len() as u64,
            sha256: crate::hex(&sha2::Sha256::digest(&data)),
            thread_id: None,
        };
        self.upload_prehashed(&req, data).await
    }

    /// [`Client::upload`] with the request (size and hash) computed by the caller.
    pub async fn upload_prehashed(
        &self,
        req: &UploadRequest,
        data: Bytes,
    ) -> Result<BlobRef, RpcError> {
        let label = serde_json::to_vec(req).expect("upload request serializes");
        let reply = self
            .link
            .upload(label.into(), data)
            .await
            .unwrap_or_else(|_| Err("driver stopped".into()))
            .map_err(|e| unavailable(&e))?;
        match codec::decode::<ServerMsg>(&reply) {
            Ok(ServerMsg::Ok {
                result: RpcOk::Blob { blob },
                ..
            }) => Ok(blob),
            Ok(ServerMsg::Err { error, .. }) => Err(error),
            Ok(other) => Err(RpcError::new(
                ErrorCode::Internal,
                format!("unexpected upload reply {other:?}"),
            )),
            Err(e) => Err(RpcError::new(ErrorCode::Internal, e.to_string())),
        }
    }

    /// Next non-reply message; `None` once the connection ended (see [`Client::close_reason`]).
    pub async fn next(&self) -> Option<Received> {
        self.stream.lock().await.recv().await
    }

    pub async fn next_within(&self, d: Duration) -> Option<Received> {
        tokio::time::timeout(d, self.next()).await.ok().flatten()
    }

    pub fn is_closed(&self) -> bool {
        self.link.is_closed()
    }
}

async fn pump(
    events: &mut mpsc::UnboundedReceiver<LinkEvent>,
    stream: &mpsc::UnboundedSender<Received>,
    pending: &Pending,
) -> String {
    while let Some(ev) = events.recv().await {
        match ev {
            LinkEvent::Batch(payloads) => {
                let at = Instant::now();
                for p in payloads {
                    let msg: ServerMsg = match codec::decode(&p) {
                        Ok(m) => m,
                        Err(e) => return format!("bad payload: {e}"),
                    };
                    match msg {
                        ServerMsg::Ok { id, result } => reply(pending, id, Ok(result)),
                        ServerMsg::Err { id, error } => reply(pending, id, Err(error)),
                        msg => {
                            let _ = stream.send(Received {
                                at,
                                size: p.len(),
                                msg,
                            });
                        }
                    }
                }
            }
            // Headless clients open no PTY views.
            LinkEvent::Rtt(_)
            | LinkEvent::ChannelOpened(_)
            | LinkEvent::ChannelData(..)
            | LinkEvent::ChannelClosed(_) => {}
            LinkEvent::Closed(why) => return why,
        }
    }
    "link dropped".into()
}

fn reply(pending: &Pending, id: u32, r: Result<RpcOk, RpcError>) {
    let tx = pending
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .remove(&id);
    if let Some(tx) = tx {
        let _ = tx.send(r);
    }
}

/// Opens a fresh transport for every (re)connect.
pub trait Connector: Send + Sync + 'static {
    fn connect(&self) -> BoxFuture<'_, std::io::Result<Box<dyn StreamBox>>>;
}

/// Object-safe byte stream.
pub trait StreamBox: tokio::io::AsyncRead + tokio::io::AsyncWrite + Send + Unpin {}
impl<T: tokio::io::AsyncRead + tokio::io::AsyncWrite + Send + Unpin> StreamBox for T {}

/// What a [`Session`] reports besides daemon messages.
#[derive(Debug, Clone)]
pub enum SessionEvent {
    Connected { attempt: u32, welcome: Box<Welcome> },
    Disconnected { reason: String },
    Message(Box<Received>),
}

/// Backoff between reconnect attempts: 250 ms doubling to 5 s.
pub fn backoff(attempt: u32) -> Duration {
    Duration::from_millis((250u64 << attempt.min(5)).min(5_000))
}

struct Unacked {
    op_id: OpId,
    rpc: Rpc,
    reply: Reply,
}

#[derive(Default)]
struct SessionState {
    /// Last seq seen per subscribed thread (the `Hello.resume` cursors).
    cursors: BTreeMap<ThreadId, Seq>,
    /// Mutations without a reply yet, re-sent after every reconnect.
    unacked: BTreeMap<u64, Unacked>,
    next_key: u64,
}

#[derive(Debug)]
enum SessionCmd {
    Call { rpc: Rpc, reply: Reply },
    Close,
}

/// A connection that survives drops (see the module docs).
pub struct Session {
    cmds: mpsc::UnboundedSender<SessionCmd>,
    events: mpsc::UnboundedReceiver<SessionEvent>,
    task: tokio::task::JoinHandle<()>,
}

impl std::fmt::Debug for Session {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Session").finish_non_exhaustive()
    }
}

impl Drop for Session {
    fn drop(&mut self) {
        self.task.abort();
    }
}

impl Session {
    pub fn start(connector: Arc<dyn Connector>, name: &str) -> Self {
        let (cmds, rx) = mpsc::unbounded_channel();
        let (tx, events) = mpsc::unbounded_channel();
        let name = name.to_string();
        let task = tokio::spawn(run_session(connector, name, rx, tx));
        Self { cmds, events, task }
    }

    /// Calls `rpc`. Mutations get an `op_id` and are retried across reconnects until the daemon
    /// answers; reads fail with `unavailable` if the connection drops first.
    pub async fn call(&self, rpc: Rpc) -> Result<RpcOk, RpcError> {
        self.caller().call(rpc).await
    }

    /// A cloneable handle for calls while another task reads [`Session::next`].
    pub fn caller(&self) -> SessionCaller {
        SessionCaller {
            cmds: self.cmds.clone(),
        }
    }

    pub async fn next(&mut self) -> Option<SessionEvent> {
        self.events.recv().await
    }

    pub async fn next_within(&mut self, d: Duration) -> Option<SessionEvent> {
        tokio::time::timeout(d, self.events.recv())
            .await
            .ok()
            .flatten()
    }

    pub fn close(&self) {
        let _ = self.cmds.send(SessionCmd::Close);
    }
}

/// See [`Session::caller`].
#[derive(Debug, Clone)]
pub struct SessionCaller {
    cmds: mpsc::UnboundedSender<SessionCmd>,
}

impl SessionCaller {
    pub async fn call(&self, rpc: Rpc) -> Result<RpcOk, RpcError> {
        let (reply, rx) = oneshot::channel();
        if self.cmds.send(SessionCmd::Call { rpc, reply }).is_err() {
            return Err(unavailable("session stopped"));
        }
        rx.await
            .unwrap_or_else(|_| Err(unavailable("session stopped")))
    }
}

async fn run_session(
    connector: Arc<dyn Connector>,
    name: String,
    mut cmds: mpsc::UnboundedReceiver<SessionCmd>,
    events: mpsc::UnboundedSender<SessionEvent>,
) {
    let mut st = SessionState::default();
    // Reads queued while disconnected wait for the next connection.
    let mut queued_reads: Vec<(Rpc, Reply)> = Vec::new();
    let mut attempt = 0u32;
    loop {
        let resume = st
            .cursors
            .iter()
            .map(|(t, s)| ResumeCursor {
                thread_id: *t,
                from_seq: *s,
            })
            .collect();
        let client = match connector.connect().await {
            Ok(t) => Client::connect(t, hello(&name, ClientKind::Cli, resume)).await,
            Err(e) => Err(ClientError::Io(e)),
        };
        let client = match client {
            Ok(c) => c,
            Err(e) => {
                let _ = events.send(SessionEvent::Disconnected {
                    reason: e.to_string(),
                });
                let wait = tokio::time::sleep(backoff(attempt));
                tokio::pin!(wait);
                attempt += 1;
                loop {
                    tokio::select! {
                        _ = &mut wait => break,
                        cmd = cmds.recv() => match cmd {
                            Some(SessionCmd::Call { rpc, reply }) => {
                                if rpc.is_mutation() {
                                    track(&mut st, rpc, reply);
                                } else {
                                    queued_reads.push((rpc, reply));
                                }
                            }
                            Some(SessionCmd::Close) | None => return,
                        }
                    }
                }
                continue;
            }
        };
        let _ = events.send(SessionEvent::Connected {
            attempt,
            welcome: Box::new(client.welcome.clone()),
        });
        attempt = 0;
        // Per-connection reply routing: connection call id → unacked key (mutations).
        let (done_tx, mut done_rx) = mpsc::unbounded_channel::<(u64, Result<RpcOk, RpcError>)>();
        for (key, u) in &st.unacked {
            spawn_mutation(&client, *key, u.op_id, u.rpc.clone(), &done_tx);
        }
        for (rpc, reply) in queued_reads.drain(..) {
            send_read(&client, &mut st, rpc, reply);
        }
        let reason = loop {
            tokio::select! {
                cmd = cmds.recv() => match cmd {
                    Some(SessionCmd::Call { rpc, reply }) => {
                        if rpc.is_mutation() {
                            let key = track(&mut st, rpc.clone(), reply);
                            let op_id = st.unacked[&key].op_id;
                            spawn_mutation(&client, key, op_id, rpc, &done_tx);
                        } else {
                            send_read(&client, &mut st, rpc, reply);
                        }
                    }
                    Some(SessionCmd::Close) | None => return,
                },
                done = done_rx.recv() => {
                    let Some((key, result)) = done else { continue };
                    // A transport failure leaves the mutation queued for the next connection.
                    let lost = matches!(&result, Err(e) if e.code == ErrorCode::Unavailable
                        && e.message.starts_with("connection closed"));
                    if !lost && let Some(u) = st.unacked.remove(&key) {
                        let _ = u.reply.send(result);
                    }
                }
                msg = client.next() => match msg {
                    Some(r) => {
                        observe(&mut st, &r.msg);
                        let _ = events.send(SessionEvent::Message(Box::new(r)));
                    }
                    None => {
                        // The pump records the reason just before the stream ends.
                        tokio::task::yield_now().await;
                        break client.close_reason().unwrap_or_else(|| "connection ended".into());
                    }
                }
            }
        };
        drop(client);
        let _ = events.send(SessionEvent::Disconnected { reason });
        tokio::time::sleep(backoff(0)).await;
    }
}

fn track(st: &mut SessionState, rpc: Rpc, reply: Reply) -> u64 {
    let key = st.next_key;
    st.next_key += 1;
    st.unacked.insert(
        key,
        Unacked {
            op_id: OpId::new(),
            rpc,
            reply,
        },
    );
    key
}

fn spawn_mutation(
    client: &Client,
    key: u64,
    op_id: OpId,
    rpc: Rpc,
    done: &mpsc::UnboundedSender<(u64, Result<RpcOk, RpcError>)>,
) {
    let rx = client.send_call(Some(op_id), rpc);
    let done = done.clone();
    tokio::spawn(async move {
        let r = rx
            .await
            .unwrap_or_else(|_| Err(unavailable("driver stopped")));
        let _ = done.send((key, r));
    });
}

fn send_read(client: &Client, st: &mut SessionState, rpc: Rpc, reply: Reply) {
    match &rpc {
        Rpc::Subscribe {
            thread_id,
            from_seq,
        } => {
            let cur = st.cursors.entry(*thread_id).or_default();
            *cur = (*cur).max(from_seq.unwrap_or_default());
        }
        Rpc::Unsubscribe { thread_id } => {
            st.cursors.remove(thread_id);
        }
        _ => {}
    }
    let rx = client.send_call(None, rpc);
    tokio::spawn(async move {
        let r = rx
            .await
            .unwrap_or_else(|_| Err(unavailable("driver stopped")));
        let _ = reply.send(r);
    });
}

/// Advances the resume cursors from the stream.
fn observe(st: &mut SessionState, msg: &ServerMsg) {
    match msg {
        ServerMsg::Event(env) => {
            if let Some(cur) = st.cursors.get_mut(&env.thread_id) {
                *cur = (*cur).max(env.seq);
            }
        }
        ServerMsg::Snapshot { snapshot } => {
            if let Some(cur) = st.cursors.get_mut(&snapshot.thread.thread_id) {
                *cur = (*cur).max(snapshot.head_seq);
            }
        }
        _ => {}
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn backoff_doubles_and_caps() {
        assert_eq!(backoff(0), Duration::from_millis(250));
        assert_eq!(backoff(1), Duration::from_millis(500));
        assert_eq!(backoff(4), Duration::from_millis(4000));
        assert_eq!(backoff(5), Duration::from_millis(5000));
        assert_eq!(backoff(40), Duration::from_millis(5000));
    }
}
