//! A Rust client for the daemon protocol: the `tandem` CLI, end-to-end tests and
//! `bench/replay` use it. [`Client`] runs one connection (handshake, calls matched to replies by
//! id, everything else as a stream); [`ThreadView`] applies a thread's stream the way a UI must
//! (dense seqs, offset-checked deltas, repairs through `item.text` and resubscribe).

use std::collections::{BTreeMap, HashMap};
use std::path::Path;
use std::sync::atomic::{AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, Instant};

use bytes::Bytes;
use tandem_proto::{
    ClientKind, ClientMsg, DeviceInfo, ErrorCode, Event, EventEnvelope, Goaway, Hello, ItemId,
    OpId, PROTO_VERSION, ResumeCursor, Rpc, RpcError, RpcOk, Seq, ServerMsg, ThreadId,
    ThreadSnapshot, Welcome, codec,
};
use tokio::sync::{mpsc, oneshot};

use tandem_proto::channels::{ChannelClass, client_class};

use crate::link::{Inbound, Link, Stream, WireStats};

#[derive(Debug, thiserror::Error)]
pub enum ClientError {
    #[error(transparent)]
    Io(#[from] std::io::Error),
    #[error("daemon sent goaway: {0:?}")]
    Goaway(Goaway),
    #[error("connection closed: {0}")]
    Closed(String),
}

/// A message from the daemon that is not a reply, with when and how big it arrived.
#[derive(Debug, Clone)]
pub struct Received {
    pub at: Instant,
    /// Encoded L3 payload size.
    pub size: usize,
    pub msg: ServerMsg,
}

type Pending = Arc<Mutex<HashMap<u32, oneshot::Sender<Result<RpcOk, RpcError>>>>>;

/// Something on a byte-stream channel the daemon opened (PTY views, SPEC §8).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ChannelEvent {
    /// Already accepted; `label` is the proto `ChannelId` the RPC reply named.
    Opened {
        channel: u32,
        label: String,
    },
    /// Its credit stays withheld until [`Client::channel_consumed`].
    Data {
        channel: u32,
        payload: Bytes,
    },
    Closed {
        channel: u32,
    },
}

#[derive(Debug)]
enum Out {
    /// An L3 payload and its class (channel 0 for secret calls, 1 for the rest once the
    /// daemon opened it).
    Control(Bytes, ChannelClass),
    Data(u32, Bytes),
    Consumed(u32, usize),
    Close(u32),
}

#[derive(Debug)]
pub struct Client {
    out: mpsc::UnboundedSender<Out>,
    channels: mpsc::UnboundedReceiver<ChannelEvent>,
    pending: Pending,
    next_id: AtomicU32,
    stream: mpsc::UnboundedReceiver<Received>,
    pub welcome: Welcome,
    read_bytes: Arc<AtomicU64>,
    stats: Arc<Mutex<WireStats>>,
    task: tokio::task::JoinHandle<()>,
}

impl Drop for Client {
    fn drop(&mut self) {
        self.task.abort();
    }
}

/// A `Hello` offering this build's L2 caps (`channels.v1`, `zstd`); clear `caps` to speak as a
/// pre-M5 client.
pub fn hello(name: &str, resume: Vec<ResumeCursor>) -> Hello {
    Hello {
        proto_min: PROTO_VERSION,
        proto_max: PROTO_VERSION,
        client_version: env!("CARGO_PKG_VERSION").into(),
        caps: crate::link::wire_caps(),
        device: DeviceInfo {
            name: name.into(),
            kind: ClientKind::Cli,
            platform: std::env::consts::OS.into(),
        },
        resume,
    }
}

fn unavailable(why: &str) -> RpcError {
    RpcError::new(ErrorCode::Unavailable, format!("connection closed: {why}"))
}

impl Client {
    pub async fn connect_unix(path: &Path, hello: Hello) -> Result<Self, ClientError> {
        let t = tandem_wire::UnixTransport::connect(path).await?;
        Self::connect(t, hello).await
    }

    /// Runs the handshake on `transport` and returns once `Welcome` arrived.
    pub async fn connect<T: Stream>(transport: T, hello: Hello) -> Result<Self, ClientError> {
        let mut link = Link::new(transport, tandem_mux::Side::Client)?;
        let read_bytes = link.read_bytes.clone();
        let stats: Arc<Mutex<WireStats>> = Arc::default();
        let driver_stats = stats.clone();
        let offered_zstd = hello.caps.iter().any(|c| c == tandem_proto::caps::ZSTD)
            && hello.caps.iter().any(|c| c == tandem_proto::caps::CHANNELS);
        if offered_zstd {
            link.allow_compressed_input();
        }
        let (out, mut out_rx) = mpsc::unbounded_channel::<Out>();
        let (stream_tx, mut stream) = mpsc::unbounded_channel();
        let (chan_tx, channels) = mpsc::unbounded_channel();
        let pending: Pending = Arc::default();
        let driver_pending = pending.clone();
        let hello = codec::encode(&ClientMsg::Hello(hello)).expect("hello serializes");
        link.send(hello.into())
            .map_err(|e| ClientError::Closed(e.to_string()))?;
        let task = tokio::spawn(async move {
            let why = drive(
                &mut link,
                &mut out_rx,
                &stream_tx,
                &chan_tx,
                &driver_pending,
                &driver_stats,
                offered_zstd,
            )
            .await;
            for (_, tx) in driver_pending
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .drain()
            {
                let _ = tx.send(Err(unavailable(&why)));
            }
            let _ = link.writer.shutdown().await;
        });
        let welcome = loop {
            match stream.recv().await.map(|r| r.msg) {
                Some(ServerMsg::Welcome(w)) => break w,
                Some(ServerMsg::Goaway(g)) => return Err(ClientError::Goaway(g)),
                Some(_) => continue,
                None => return Err(ClientError::Closed("before welcome".into())),
            }
        };
        Ok(Self {
            out,
            channels,
            pending,
            next_id: AtomicU32::new(1),
            stream,
            welcome,
            read_bytes,
            stats,
            task,
        })
    }

    /// Calls `rpc`, minting an `op_id` when it is a mutation.
    pub async fn call(&self, rpc: Rpc) -> Result<RpcOk, RpcError> {
        let op_id = rpc.is_mutation().then(OpId::new);
        self.call_with(op_id, rpc).await
    }

    pub async fn call_with(&self, op_id: Option<OpId>, rpc: Rpc) -> Result<RpcOk, RpcError> {
        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        let (tx, rx) = oneshot::channel();
        self.pending
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .insert(id, tx);
        let msg = ClientMsg::Call { id, op_id, rpc };
        let class = client_class(&msg);
        let payload = codec::encode(&msg).expect("calls serialize");
        if self.out.send(Out::Control(payload.into(), class)).is_err() {
            self.pending
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .remove(&id);
            return Err(unavailable("driver stopped"));
        }
        rx.await
            .unwrap_or_else(|_| Err(unavailable("driver stopped")))
    }

    /// Next non-reply message; `None` once the connection closed.
    pub async fn next(&mut self) -> Option<Received> {
        self.stream.recv().await
    }

    /// Like [`Client::next`] with a deadline.
    pub async fn next_within(&mut self, d: Duration) -> Option<Received> {
        tokio::time::timeout(d, self.stream.recv())
            .await
            .ok()
            .flatten()
    }

    /// Next event on a daemon-opened channel, with a deadline.
    pub async fn next_channel_within(&mut self, d: Duration) -> Option<ChannelEvent> {
        tokio::time::timeout(d, self.channels.recv())
            .await
            .ok()
            .flatten()
    }

    /// Sends one message on a channel the daemon opened.
    pub fn channel_send(&self, channel: u32, payload: impl Into<Bytes>) {
        let _ = self.out.send(Out::Data(channel, payload.into()));
    }

    /// Returns credit for bytes taken off a channel (the client's render window).
    pub fn channel_consumed(&self, channel: u32, len: usize) {
        let _ = self.out.send(Out::Consumed(channel, len));
    }

    /// Closes a channel (for a PTY view: detach).
    pub fn channel_close(&self, channel: u32) {
        let _ = self.out.send(Out::Close(channel));
    }

    /// Bytes read from the transport so far (compressed size when zstd was agreed).
    pub fn wire_bytes(&self) -> u64 {
        self.read_bytes.load(Ordering::Relaxed)
    }

    /// Both directions' wire counters, as of the driver's last loop turn.
    pub fn wire_stats(&self) -> WireStats {
        let mut s = *self.stats.lock().unwrap_or_else(PoisonError::into_inner);
        s.read = self.wire_bytes();
        s
    }

    /// Whether the daemon agreed to `zstd` on this connection.
    pub fn compressed(&self) -> bool {
        self.welcome
            .caps
            .iter()
            .any(|c| c == tandem_proto::caps::ZSTD)
    }
}

async fn drive<T: Stream>(
    link: &mut Link<T>,
    out: &mut mpsc::UnboundedReceiver<Out>,
    stream: &mpsc::UnboundedSender<Received>,
    channels: &mpsc::UnboundedSender<ChannelEvent>,
    pending: &Pending,
    stats: &Mutex<WireStats>,
    offered_zstd: bool,
) -> String {
    let mut tick = tokio::time::interval(Duration::from_secs(1));
    let mut inbound = Vec::new();
    loop {
        if let Err(e) = link.fill() {
            return format!("write: {e}");
        }
        *stats.lock().unwrap_or_else(PoisonError::into_inner) = link.wire_stats();
        let buffered = link.writer.buffered() > 0;
        tokio::select! {
            r = link.writer.flush(), if buffered => {
                if let Err(e) = r {
                    return format!("write: {e}");
                }
            }
            frame = link.frames.recv() => link.on_frame(frame, &mut inbound),
            item = out.recv() => match item {
                Some(Out::Control(p, class)) => {
                    if let Err(e) = link.send_class(class, p, true) {
                        return format!("mux: {e}");
                    }
                }
                Some(Out::Data(channel, p)) => {
                    // PTY input: compressible like the channel's output.
                    let z = link.compressing() && link.mux.is_secret(channel) == Some(false);
                    let _ = link.mux.send(channel, p, z);
                }
                Some(Out::Consumed(channel, n)) => link.consumed_on(channel, n),
                Some(Out::Close(channel)) => {
                    let _ = link.mux.close(channel);
                }
                None => return "client dropped".into(),
            },
            _ = tick.tick() => link.tick(&mut inbound),
        }
        for ev in inbound.drain(..) {
            let payload = match ev {
                Inbound::Payload { payload, .. } | Inbound::Goaway(payload) => payload,
                Inbound::Closed(why) => return why,
                Inbound::ChannelData { channel, payload } => {
                    let _ = channels.send(ChannelEvent::Data { channel, payload });
                    continue;
                }
                // Only the daemon opens channels toward a client: PTY views, raw `pty_wire`.
                Inbound::Opened { channel, label } => {
                    if link.mux.accept(channel).is_err() {
                        continue;
                    }
                    let label = String::from_utf8_lossy(&label).into_owned();
                    let _ = channels.send(ChannelEvent::Opened { channel, label });
                    continue;
                }
                Inbound::ChannelClosed { channel } => {
                    let _ = channels.send(ChannelEvent::Closed { channel });
                    continue;
                }
            };
            let at = Instant::now();
            let msg: ServerMsg = match codec::decode(&payload) {
                Ok(m) => m,
                Err(e) => return format!("bad payload: {e}"),
            };
            if let ServerMsg::Welcome(w) = &msg
                && offered_zstd
                && w.caps.iter().any(|c| c == tandem_proto::caps::ZSTD)
                && let Err(e) = link.enable_compression()
            {
                return format!("zstd: {e}");
            }
            match msg {
                ServerMsg::Ok { id, result } => reply(pending, id, Ok(result)),
                ServerMsg::Err { id, error } => reply(pending, id, Err(error)),
                msg => {
                    let _ = stream.send(Received {
                        at,
                        size: payload.len(),
                        msg,
                    });
                }
            }
        }
    }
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

/// One item as a client holds it.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct ViewItem {
    pub ordinal: Option<u64>,
    pub text: String,
    pub complete: bool,
    /// Final length announced by `item.completed`.
    pub final_len: Option<u64>,
}

/// What the client must do to repair its view.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Repair {
    /// Fetch `item.text(item_id, from)` and apply it with [`ThreadView::apply_text`].
    FetchText { item_id: ItemId, from: u64 },
    /// Subscribe again from this seq (gap or RESYNC).
    Resubscribe { from_seq: Seq },
}

/// A thread's state as a client builds it from the stream.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct ThreadView {
    pub head_seq: Seq,
    /// Every durable event applied, in seq order (complete only when the stream started at 0).
    pub events: Vec<EventEnvelope>,
    pub items: BTreeMap<ItemId, ViewItem>,
    pub snapshot: Option<ThreadSnapshot>,
    pub resyncs: u32,
}

impl ThreadView {
    /// Applies one stream message for this thread and says what needs repairing.
    pub fn apply(&mut self, msg: &ServerMsg) -> Vec<Repair> {
        match msg {
            ServerMsg::Snapshot { snapshot } => {
                self.head_seq = snapshot.head_seq;
                self.items = snapshot
                    .items
                    .iter()
                    .map(|i| {
                        let complete = i.status != tandem_proto::ItemStatus::InProgress;
                        let view = ViewItem {
                            ordinal: Some(i.ordinal),
                            text: i.text.clone(),
                            complete,
                            final_len: complete.then_some(i.text_len),
                        };
                        (i.item_id, view)
                    })
                    .collect();
                self.snapshot = Some(snapshot.clone());
                let mut repairs = Vec::new();
                for i in &snapshot.items {
                    if (i.text.len() as u64) < i.text_len {
                        repairs.push(Repair::FetchText {
                            item_id: i.item_id,
                            from: i.text.len() as u64,
                        });
                    }
                }
                repairs
            }
            ServerMsg::Event(env) => {
                if env.seq <= self.head_seq {
                    return Vec::new();
                }
                if env.seq != self.head_seq.next() {
                    return vec![Repair::Resubscribe {
                        from_seq: self.head_seq,
                    }];
                }
                self.head_seq = env.seq;
                self.events.push(env.clone());
                self.apply_event(&env.event)
            }
            ServerMsg::Delta {
                item_id,
                offset,
                text,
                ..
            } => {
                let item = self.items.entry(*item_id).or_default();
                let len = item.text.len() as u64;
                if *offset == len {
                    item.text.push_str(text);
                    Vec::new()
                } else if *offset < len
                    && item.text.as_bytes()[*offset as usize..].starts_with(text.as_bytes())
                {
                    // Already have it (a catch-up delta overlapping text we kept).
                    Vec::new()
                } else {
                    vec![Repair::FetchText {
                        item_id: *item_id,
                        from: if *offset > len { len } else { 0 },
                    }]
                }
            }
            ServerMsg::Resync { from_seq, .. } => {
                self.resyncs += 1;
                vec![Repair::Resubscribe {
                    from_seq: *from_seq,
                }]
            }
            _ => Vec::new(),
        }
    }

    fn apply_event(&mut self, event: &Event) -> Vec<Repair> {
        match event {
            Event::MessageUser { item_id, input } => {
                self.items.insert(
                    *item_id,
                    ViewItem {
                        ordinal: None,
                        text: input.text.clone(),
                        complete: true,
                        final_len: Some(input.text.len() as u64),
                    },
                );
            }
            Event::CommentAdded { item_id, text, .. } => {
                self.items.insert(
                    *item_id,
                    ViewItem {
                        ordinal: None,
                        text: text.clone(),
                        complete: true,
                        final_len: Some(text.len() as u64),
                    },
                );
            }
            Event::ItemStarted {
                item_id, ordinal, ..
            } => {
                let item = self.items.entry(*item_id).or_default();
                item.ordinal = Some(*ordinal);
            }
            Event::ItemCompleted {
                item_id, text_len, ..
            } => {
                let item = self.items.entry(*item_id).or_default();
                item.complete = true;
                item.final_len = Some(*text_len);
                let len = item.text.len() as u64;
                if len != *text_len {
                    let from = if len < *text_len { len } else { 0 };
                    return vec![Repair::FetchText {
                        item_id: *item_id,
                        from,
                    }];
                }
            }
            _ => {}
        }
        Vec::new()
    }

    /// Applies an `item.text` reply.
    pub fn apply_text(&mut self, ok: &RpcOk) {
        if let RpcOk::ItemText {
            item_id,
            from,
            text,
            ..
        } = ok
        {
            let item = self.items.entry(*item_id).or_default();
            item.text.truncate(*from as usize);
            item.text.push_str(text);
        }
    }

    /// Drops text that streamed without being confirmed (SPEC §4.2: on reconnect, clients
    /// truncate in-progress items; the daemon re-sends what it has).
    pub fn drop_provisional(&mut self) {
        for item in self.items.values_mut() {
            if !item.complete {
                item.text.clear();
            }
        }
    }

    /// Text of every item in ordinal order (user messages, which carry no ordinal in their
    /// event, sort by first appearance).
    pub fn texts(&self) -> Vec<(ItemId, String, bool)> {
        let mut v: Vec<_> = self
            .items
            .iter()
            .map(|(id, i)| (i.ordinal, *id, i.text.clone(), i.complete))
            .collect();
        v.sort_by_key(|(o, id, ..)| (*o, *id));
        v.into_iter().map(|(_, id, t, c)| (id, t, c)).collect()
    }
}

/// Applies `msg` to `view` and performs every repair over `client` until the view is
/// consistent. Returns the number of repairs made.
pub async fn apply_and_repair(
    client: &Client,
    thread_id: ThreadId,
    view: &mut ThreadView,
    msg: &ServerMsg,
) -> Result<usize, RpcError> {
    let mut repairs = view.apply(msg);
    let mut n = 0;
    while let Some(r) = repairs.pop() {
        n += 1;
        match r {
            Repair::FetchText { item_id, from } => {
                let ok = client
                    .call(Rpc::ItemText {
                        thread_id,
                        item_id,
                        from,
                    })
                    .await?;
                view.apply_text(&ok);
            }
            Repair::Resubscribe { from_seq } => {
                client
                    .call(Rpc::Subscribe {
                        thread_id,
                        from_seq: Some(from_seq),
                    })
                    .await?;
            }
        }
    }
    Ok(n)
}

#[cfg(test)]
mod tests {
    use super::*;
    use tandem_proto::{ItemKind, ItemMeta, ItemStatus};

    fn env(thread_id: ThreadId, seq: u64, event: Event) -> ServerMsg {
        ServerMsg::Event(EventEnvelope {
            thread_id,
            seq: Seq(seq),
            at_ms: 0,
            author: None,
            op_id: None,
            event,
        })
    }

    #[test]
    fn view_checks_seqs_and_offsets() {
        let t = ThreadId::new();
        let item = ItemId::new();
        let mut v = ThreadView::default();
        let started = Event::ItemStarted {
            item_id: item,
            run_id: None,
            ordinal: 0,
            kind: ItemKind::AssistantMessage,
            meta: ItemMeta::default(),
        };
        assert!(v.apply(&env(t, 1, started.clone())).is_empty());
        assert!(v.apply(&env(t, 1, started)).is_empty(), "duplicate ignored");
        let delta = |offset, text: &str| ServerMsg::Delta {
            thread_id: t,
            item_id: item,
            offset,
            text: text.into(),
        };
        assert!(v.apply(&delta(0, "héllo")).is_empty());
        assert!(
            v.apply(&delta(0, "hé")).is_empty(),
            "overlap we already hold"
        );
        assert_eq!(
            v.apply(&delta(9, "x")),
            vec![Repair::FetchText {
                item_id: item,
                from: 6
            }]
        );
        assert_eq!(
            v.apply(&env(t, 3, Event::ThreadPinned { pinned: true })),
            vec![Repair::Resubscribe { from_seq: Seq(1) }]
        );
        let done = Event::ItemCompleted {
            item_id: item,
            status: ItemStatus::Completed,
            text_len: 8,
        };
        assert_eq!(
            v.apply(&env(t, 2, done)),
            vec![Repair::FetchText {
                item_id: item,
                from: 6
            }]
        );
        v.apply_text(&RpcOk::ItemText {
            item_id: item,
            from: 6,
            text: "!!".into(),
            text_len: 8,
            complete: true,
        });
        assert_eq!(v.items[&item].text, "héllo!!");
        assert_eq!(v.head_seq, Seq(2));
    }
}
