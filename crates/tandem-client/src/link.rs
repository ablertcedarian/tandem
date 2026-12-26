//! One connection's L2 driver on the client side: frames in and out of the sans-IO [`Mux`],
//! whole L3 payloads handed up **in batches, at most one per frame interval** (SPEC §12: the
//! desktop shell forwards each batch over a Tauri `ipc::Channel` to the decode Worker, so the
//! webview pays one IPC hop per animation frame however many messages arrived).
//!
//! The link never decodes L3: the webview's Worker does. [`crate::client::Client`] decodes on
//! top of it for headless use (tests, `bench/ssh`, a future CLI). The write side follows the
//! daemon's loop (`crates/tandemd/src/link.rs`): frames leave the mux only while the write
//! buffer is under its high-water mark, so a bulk upload cannot push an approval behind
//! megabytes of already-encoded data, and a [`DrainPacer`] caps the bytes written but not yet
//! drained (ssh's channel window and the TCP buffers behind the stdio pipe).
//!
//! # Channel plan and compression (M5, `docs/M5-INTERFACES.md` §1)
//!
//! The link speaks L2, so it adds its L2 caps (`channels.v1`, `zstd`, per [`LinkOptions`]) to
//! the `Hello` it carries, whoever wrote it (the webview's Worker or [`crate::client`]), and reads
//! the agreed set back from the `Welcome`. Once the daemon opens `tandem.control` (1), calls go
//! there, except secret-class calls (`Rpc::secret_class`), which stay on channel 0; the link
//! decodes each outgoing call to classify it (calls are small; the authoritative classifier is
//! Rust's). Replies are matched by id per connection whatever channel they arrive on, so the
//! batch boundary is unchanged: one batch per frame interval holds payloads of every L3
//! channel. With `zstd` agreed, frames on channels 1, 2 and PTY channels are compressed in wire
//! order by the frame writer; the reader decompresses before the mux.

use std::collections::HashMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use bytes::Bytes;
use tandem_mux::{
    CONTROL_CHANNEL, ChannelOptions, Frame, Mux, MuxEvent, Priority, RESERVED_CONTROL, Side,
};
use tandem_proto::channels::{CONTROL_LABEL, ChannelClass, client_class};
use tandem_proto::{ClientMsg, ServerMsg, caps, codec};
use tandem_wire::framed::WRITE_HIGH_WATER;
use tandem_wire::pacing::DrainPacer;
use tandem_wire::{FrameReader, FrameWriter, WireError};
use tokio::io::{AsyncRead, AsyncWrite};
use tokio::sync::{mpsc, oneshot};
use tokio::task::JoinHandle;

/// One batch per display frame (60 Hz).
pub const FRAME_INTERVAL: Duration = Duration::from_millis(16);
/// Upload DATA goes out in messages of this size; the mux cuts them into 16 KiB frames.
pub const UPLOAD_CHUNK: usize = 64 * 1024;
/// Mux keepalive tick (PING after 10 s idle, dead after 30 s: `tandem_mux` timers).
const TICK: Duration = Duration::from_secs(1);
/// How long a finished link waits for its last bytes to leave, and then for the peer to hang
/// up. A peer that vanished (a machine that slept) does neither, ever.
const CLOSE_GRACE: Duration = Duration::from_secs(2);

/// Which L2 caps the link offers. The default offers both; [`LinkOptions::legacy`] speaks as a
/// pre-M5 client (everything on channel 0, uncompressed).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LinkOptions {
    pub channels: bool,
    pub zstd: bool,
}

impl Default for LinkOptions {
    fn default() -> Self {
        Self {
            channels: true,
            zstd: true,
        }
    }
}

impl LinkOptions {
    pub fn legacy() -> Self {
        Self {
            channels: false,
            zstd: false,
        }
    }

    /// From `TANDEM_WIRE_CAPS` (`none`, `channels`, `zstd` = channels + zstd; default all):
    /// lets benches and support runs compare the paths without rebuilding.
    pub fn from_env() -> Self {
        match std::env::var("TANDEM_WIRE_CAPS").as_deref() {
            Ok("none") => Self::legacy(),
            Ok("channels") => Self {
                channels: true,
                zstd: false,
            },
            _ => Self::default(),
        }
    }

    fn caps(self) -> Vec<&'static str> {
        let mut v = Vec::new();
        if self.channels {
            v.push(caps::CHANNELS);
            if self.zstd {
                v.push(caps::ZSTD);
            }
        }
        v
    }
}

/// Any ordered byte stream.
pub trait Stream: AsyncRead + AsyncWrite + Send + Unpin + 'static {}
impl<T: AsyncRead + AsyncWrite + Send + Unpin + 'static> Stream for T {}

/// What the link reports upward.
#[derive(Debug)]
pub enum LinkEvent {
    /// Complete L3 payloads in arrival order (every channel the daemon sends on).
    Batch(Vec<Bytes>),
    /// Round trip of a mux PING.
    Rtt(u64),
    /// The daemon opened a raw channel (PTY view, priority Pty or below): its bytes are not
    /// L3 and never join a [`LinkEvent::Batch`]. Keyed by the OPEN label, shared by every
    /// event of the channel (no allocation per message).
    ChannelOpened(Arc<str>),
    /// Bytes on a raw channel, as they arrive. Credit returns only through
    /// [`LinkHandle::channel_ack`] (the consumer's render window, SPEC §3).
    ChannelData(Arc<str>, Bytes),
    /// The daemon closed a raw channel.
    ChannelClosed(Arc<str>),
    /// The connection is over; no further events follow.
    Closed(String),
}

/// The daemon's single reply on an upload channel (an encoded `ServerMsg`), or why none came.
pub type UploadReply = Result<Bytes, String>;

#[derive(Debug)]
enum Command {
    Send(Bytes),
    Upload {
        label: Bytes,
        data: Bytes,
        reply: oneshot::Sender<UploadReply>,
    },
    ChannelSend(String, Bytes),
    ChannelAck(String, u32),
    ChannelClose(String),
    Close,
}

/// Handle to a running link; dropping every handle closes it.
#[derive(Debug, Clone)]
pub struct LinkHandle {
    tx: mpsc::UnboundedSender<Command>,
}

impl LinkHandle {
    /// Queues an L3 payload on the control channel. Returns false once the link is gone.
    pub fn send(&self, payload: Bytes) -> bool {
        self.tx.send(Command::Send(payload)).is_ok()
    }

    /// Sends `data` on its own bulk channel whose OPEN label is `label` (a JSON
    /// `UploadRequest`), resolving with the daemon's reply on that channel.
    pub fn upload(&self, label: Bytes, data: Bytes) -> oneshot::Receiver<UploadReply> {
        let (reply, rx) = oneshot::channel();
        if let Err(mpsc::error::SendError(Command::Upload { reply, .. })) =
            self.tx.send(Command::Upload { label, data, reply })
        {
            let _ = reply.send(Err("connection closed".into()));
        }
        rx
    }

    /// Sends on a daemon-opened raw channel (PTY input). Returns false once the link is gone.
    pub fn channel_send(&self, label: String, data: Bytes) -> bool {
        self.tx.send(Command::ChannelSend(label, data)).is_ok()
    }

    /// Returns credit for `bytes` of a raw channel the consumer finished with.
    pub fn channel_ack(&self, label: String, bytes: u32) -> bool {
        self.tx.send(Command::ChannelAck(label, bytes)).is_ok()
    }

    /// Closes a raw channel (detach).
    pub fn channel_close(&self, label: String) -> bool {
        self.tx.send(Command::ChannelClose(label)).is_ok()
    }

    pub fn close(&self) {
        let _ = self.tx.send(Command::Close);
    }

    pub fn is_closed(&self) -> bool {
        self.tx.is_closed()
    }
}

/// Starts the driver on `transport` with [`LinkOptions::from_env`]; events arrive on the
/// returned receiver.
pub fn spawn<T: Stream>(transport: T) -> (LinkHandle, mpsc::UnboundedReceiver<LinkEvent>) {
    spawn_with(transport, LinkOptions::from_env())
}

/// [`spawn`] with explicit L2 options.
pub fn spawn_with<T: Stream>(
    transport: T,
    options: LinkOptions,
) -> (LinkHandle, mpsc::UnboundedReceiver<LinkEvent>) {
    let (tx, cmds) = mpsc::unbounded_channel();
    let (events, rx) = mpsc::unbounded_channel();
    tokio::spawn(async move {
        let mut reader = None;
        let why = match Driver::new(transport, options) {
            Ok((mut d, task)) => {
                reader = Some(task);
                let why = d.run(cmds, &events).await;
                let rest = d.finish(&why);
                if !rest.is_empty() {
                    let _ = events.send(LinkEvent::Batch(rest));
                }
                let _ = tokio::time::timeout(CLOSE_GRACE, d.writer.shutdown()).await;
                why
            }
            Err(e) => format!("setup: {e}"),
        };
        let _ = events.send(LinkEvent::Closed(why));
        // The reader holds the transport, and with it an attach's ssh process: a read that
        // never returns would keep both for as long as the app runs.
        if let Some(mut reader) = reader
            && tokio::time::timeout(CLOSE_GRACE, &mut reader)
                .await
                .is_err()
        {
            reader.abort();
        }
    });
    (LinkHandle { tx }, rx)
}

struct Driver<T: Stream> {
    mux: Mux,
    writer: FrameWriter<tokio::io::WriteHalf<T>>,
    frames: mpsc::Receiver<Result<Frame, WireError>>,
    started: Instant,
    uploads: HashMap<u32, oneshot::Sender<UploadReply>>,
    /// Daemon-opened raw channels by number, and back by label.
    raw: HashMap<u32, Arc<str>>,
    raw_by_label: HashMap<Arc<str>, u32>,
    pending: Vec<Bytes>,
    last_flush: Instant,
    options: LinkOptions,
    /// `Welcome` seen (the agreed caps are known).
    welcomed: bool,
    /// The daemon opened `tandem.control`: calls go on channel 1.
    plan: bool,
    /// `zstd` agreed: compressible classes are compressed.
    zstd: bool,
    gate: Arc<AtomicBool>,
    pacer: DrainPacer,
}

impl<T: Stream> Driver<T> {
    /// The driver, and the task that reads frames for it.
    fn new(transport: T, options: LinkOptions) -> std::io::Result<(Self, JoinHandle<()>)> {
        let (r, w) = tokio::io::split(transport);
        let (tx, frames) = mpsc::channel(256);
        let mut reader = FrameReader::new(r, false)?;
        let gate = reader.compression_gate();
        let writer = FrameWriter::new(w, false)?;
        let task = tokio::spawn(async move {
            loop {
                let next = reader.read_frame().await;
                let item = match next {
                    Ok(Some(f)) => Ok(f),
                    Ok(None) => break,
                    Err(e) => Err(e),
                };
                let failed = item.is_err();
                if tx.send(item).await.is_err() || failed {
                    break;
                }
            }
        });
        let driver = Self {
            mux: Mux::new(Side::Client),
            writer,
            frames,
            started: Instant::now(),
            uploads: HashMap::new(),
            raw: HashMap::new(),
            raw_by_label: HashMap::new(),
            pending: Vec::new(),
            last_flush: Instant::now() - FRAME_INTERVAL,
            options,
            welcomed: false,
            plan: false,
            zstd: false,
            gate,
            pacer: DrainPacer::new(),
        };
        Ok((driver, task))
    }

    /// Classifies an outgoing L3 payload, adding this link's caps to a `Hello`. Undecodable
    /// payloads go on channel 0 (the daemon will refuse them there, uncompressed).
    fn prepare(&mut self, payload: Bytes) -> (Bytes, ChannelClass) {
        let Ok(msg) = codec::decode::<ClientMsg>(&payload) else {
            return (payload, ChannelClass::Secret);
        };
        match msg {
            ClientMsg::Hello(mut hello) if !self.welcomed => {
                let ours = self.options.caps();
                if ours.is_empty() {
                    return (payload, ChannelClass::Secret);
                }
                for c in ours {
                    if !hello.caps.iter().any(|x| x == c) {
                        hello.caps.push(c.to_owned());
                    }
                }
                if self.options.channels && self.options.zstd {
                    // Before the Hello leaves: the daemon compresses right after its Welcome.
                    self.gate.store(true, Ordering::Release);
                }
                let encoded = codec::encode(&ClientMsg::Hello(hello)).expect("hello serializes");
                (encoded.into(), ChannelClass::Secret)
            }
            msg => (payload, client_class(&msg)),
        }
    }

    /// Reads the agreed caps from the `Welcome` (the first channel-0 payload that is one).
    fn observe(&mut self, channel: u32, payload: &[u8]) {
        if self.welcomed || channel != CONTROL_CHANNEL {
            return;
        }
        if let Ok(ServerMsg::Welcome(w)) = codec::decode::<ServerMsg>(payload) {
            self.welcomed = true;
            let agreed = |c: &str| w.caps.iter().any(|x| x == c);
            if self.options.zstd
                && self.options.channels
                && agreed(caps::CHANNELS)
                && agreed(caps::ZSTD)
                && self.writer.enable_compression().is_ok()
            {
                self.zstd = true;
            }
        }
    }

    fn send_l3(&mut self, payload: Bytes) -> Result<(), tandem_mux::MuxError> {
        let (payload, class) = self.prepare(payload);
        let channel = if class == ChannelClass::Secret || !self.plan {
            CONTROL_CHANNEL
        } else {
            RESERVED_CONTROL
        };
        let compressed = self.zstd && channel != CONTROL_CHANNEL;
        self.mux.send(channel, payload, compressed)
    }

    fn now_ms(&self) -> u64 {
        self.started.elapsed().as_millis() as u64
    }

    /// Microseconds since the link started, for the pacer's rate samples.
    fn now_us(&self) -> u64 {
        self.started.elapsed().as_micros() as u64
    }

    async fn run(
        &mut self,
        mut cmds: mpsc::UnboundedReceiver<Command>,
        events: &mpsc::UnboundedSender<LinkEvent>,
    ) -> String {
        let mut tick = tokio::time::interval(TICK);
        loop {
            if let Err(e) = self.fill() {
                return format!("write: {e}");
            }
            let buffered = self.writer.buffered() > 0;
            let flush_at = (!self.pending.is_empty()).then(|| self.last_flush + FRAME_INTERVAL);
            tokio::select! {
                r = self.writer.flush(), if buffered => {
                    if let Err(e) = r {
                        return format!("write: {e}");
                    }
                }
                frame = self.frames.recv() => {
                    let frame = match frame {
                        Some(Ok(f)) => f,
                        Some(Err(e)) => return format!("read: {e}"),
                        None => return "daemon closed the connection".into(),
                    };
                    let now = self.now_ms();
                    if let Err(e) = self.mux.handle_frame(frame, now) {
                        return format!("protocol: {e}");
                    }
                }
                cmd = cmds.recv() => match cmd {
                    Some(Command::Send(p)) => {
                        if let Err(e) = self.send_l3(p) {
                            return format!("mux: {e}");
                        }
                    }
                    Some(Command::Upload { label, data, reply }) => self.upload(label, data, reply),
                    Some(Command::ChannelSend(label, data)) => {
                        if let Some(&ch) = self.raw_by_label.get(label.as_str()) {
                            // A send racing the daemon's close is dropped, like over the dev link.
                            let z = self.zstd && self.mux.is_secret(ch) == Some(false);
                            let _ = self.mux.send(ch, data, z);
                        }
                    }
                    Some(Command::ChannelAck(label, bytes)) => {
                        if let Some(&ch) = self.raw_by_label.get(label.as_str()) {
                            let _ = self.mux.consumed(ch, bytes);
                        }
                    }
                    Some(Command::ChannelClose(label)) => {
                        if let Some(ch) = self.raw_by_label.remove(label.as_str()) {
                            self.raw.remove(&ch);
                            let _ = self.mux.close(ch);
                        }
                    }
                    Some(Command::Close) | None => return "closed by client".into(),
                },
                _ = tick.tick() => {
                    let now = self.now_ms();
                    self.mux.on_tick(now);
                }
                _ = sleep_until(flush_at), if flush_at.is_some() => {}
            }
            if let Some(why) = self.events(events) {
                return why;
            }
            if !self.pending.is_empty() && self.last_flush.elapsed() >= FRAME_INTERVAL {
                self.last_flush = Instant::now();
                let batch = std::mem::take(&mut self.pending);
                if events.send(LinkEvent::Batch(batch)).is_err() {
                    return "receiver dropped".into();
                }
            }
        }
    }

    fn upload(&mut self, label: Bytes, data: Bytes, reply: oneshot::Sender<UploadReply>) {
        let opts = ChannelOptions {
            priority: Priority::Bulk,
            ..ChannelOptions::default()
        };
        let channel = match self.mux.open(opts, label) {
            Ok(c) => c,
            Err(e) => {
                let _ = reply.send(Err(format!("open: {e}")));
                return;
            }
        };
        let mut off = 0;
        while off < data.len() {
            let end = (off + UPLOAD_CHUNK).min(data.len());
            if let Err(e) = self.mux.send(channel, data.slice(off..end), false) {
                let _ = reply.send(Err(format!("send: {e}")));
                return;
            }
            off = end;
        }
        self.uploads.insert(channel, reply);
    }

    /// Moves frames into the write buffer up to the high-water mark and the pacer's budget;
    /// over budget only control-class frames leave (calls, approvals, secret frames).
    fn fill(&mut self) -> Result<(), WireError> {
        let now = self.now_ms();
        let now_us = self.now_us();
        while self.writer.buffered() < WRITE_HIGH_WATER {
            let encoded = self.writer.encoded_total();
            if self.pacer.want_probe(now_us, encoded)
                && let Some(nonce) = self.mux.probe(now)
            {
                self.pacer.probe_sent(now_us, nonce, encoded);
            }
            let frame = if self.pacer.may_send(encoded) {
                self.mux.poll_transmit()
            } else {
                self.mux.poll_transmit_below(Priority::Control)
            };
            let Some(frame) = frame else {
                break;
            };
            self.writer.feed(frame)?;
        }
        Ok(())
    }

    /// Handles mux events; returns why the link must close, if it must.
    fn events(&mut self, events: &mpsc::UnboundedSender<LinkEvent>) -> Option<String> {
        while let Some(ev) = self.mux.poll_event() {
            match ev {
                MuxEvent::Message {
                    channel, payload, ..
                } if self.raw.contains_key(&channel) => {
                    // A refcount bump, not a copy of the label.
                    let label = self.raw[&channel].clone();
                    if events.send(LinkEvent::ChannelData(label, payload)).is_err() {
                        return Some("receiver dropped".into());
                    }
                }
                MuxEvent::Message {
                    channel, payload, ..
                } => {
                    // Payloads leave the driver at once (the receiver owns them), so credit
                    // returns now; the mux window bounds what can pile up in `pending`.
                    let _ = self.mux.consumed(channel, payload.len() as u32);
                    match self.uploads.remove(&channel) {
                        Some(reply) => {
                            let _ = reply.send(Ok(payload));
                        }
                        None => {
                            self.observe(channel, &payload);
                            self.pending.push(payload);
                        }
                    }
                }
                MuxEvent::Opened {
                    channel,
                    options,
                    label,
                } => {
                    let _ = self.mux.accept(channel);
                    if channel == RESERVED_CONTROL && label.as_ref() == CONTROL_LABEL.as_bytes() {
                        self.plan = true;
                    }
                    // Pty and lower carry raw bytes (PTY views); higher ones (events/control
                    // per the M3 channel plan) carry L3 payloads, as the dev link does.
                    if options.priority >= Priority::Pty {
                        let label: Arc<str> = String::from_utf8_lossy(&label).into();
                        if let Some(old) = self.raw_by_label.insert(label.clone(), channel) {
                            self.raw.remove(&old);
                        }
                        self.raw.insert(channel, label.clone());
                        let _ = events.send(LinkEvent::ChannelOpened(label));
                    }
                }
                MuxEvent::Closed { channel } => {
                    if let Some(label) = self.raw.remove(&channel) {
                        if self.raw_by_label.get(&label) == Some(&channel) {
                            self.raw_by_label.remove(&label);
                        }
                        let _ = events.send(LinkEvent::ChannelClosed(label));
                    }
                    if let Some(reply) = self.uploads.remove(&channel) {
                        let _ = reply.send(Err("the daemon refused the upload".into()));
                    }
                }
                MuxEvent::Goaway { payload } => {
                    if !payload.is_empty() {
                        self.pending.push(payload);
                    }
                }
                MuxEvent::ProbeAcked { nonce, .. } => {
                    let now_us = self.now_us();
                    self.pacer.on_probe_acked(now_us, nonce);
                }
                MuxEvent::Rtt { millis } => {
                    let _ = events.send(LinkEvent::Rtt(millis));
                }
                MuxEvent::PeerDead => return Some("daemon stopped responding".into()),
                MuxEvent::Accepted { .. } => {}
            }
        }
        None
    }

    /// Fails outstanding uploads and returns what arrived but was not delivered yet: nothing
    /// may be lost before `Closed`, so the last partial batch goes out first.
    fn finish(&mut self, why: &str) -> Vec<Bytes> {
        for (_, reply) in self.uploads.drain() {
            let _ = reply.send(Err(why.to_string()));
        }
        std::mem::take(&mut self.pending)
    }
}

async fn sleep_until(at: Option<Instant>) {
    if let Some(at) = at {
        tokio::time::sleep_until(at.into()).await;
    }
}

/// Packs payloads into one buffer for a single IPC message: `u32 count`, then per payload
/// `u32 len | bytes` (little endian). The webview splits it without copying
/// (`apps/ui/src/protocol/batch.ts`).
pub fn pack_batch(payloads: &[Bytes]) -> Vec<u8> {
    let total: usize = payloads.iter().map(|p| 4 + p.len()).sum();
    let mut out = Vec::with_capacity(4 + total);
    out.extend_from_slice(&(payloads.len() as u32).to_le_bytes());
    for p in payloads {
        out.extend_from_slice(&(p.len() as u32).to_le_bytes());
        out.extend_from_slice(p);
    }
    out
}

/// Inverse of [`pack_batch`]; `None` on a malformed buffer.
pub fn unpack_batch(buf: &[u8]) -> Option<Vec<&[u8]>> {
    let n = u32::from_le_bytes(buf.get(..4)?.try_into().ok()?) as usize;
    let mut off = 4;
    let mut out = Vec::with_capacity(n.min(4096));
    for _ in 0..n {
        let len = u32::from_le_bytes(buf.get(off..off + 4)?.try_into().ok()?) as usize;
        off += 4;
        out.push(buf.get(off..off + len)?);
        off += len;
    }
    (off == buf.len()).then_some(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::pin::Pin;
    use std::task::{Context, Poll};
    use tandem_wire::transport::memory_pair;

    #[test]
    fn batches_round_trip() {
        let ps = vec![
            Bytes::from_static(b"a"),
            Bytes::new(),
            Bytes::from(vec![7u8; 70_000]),
        ];
        let packed = pack_batch(&ps);
        let back = unpack_batch(&packed).unwrap();
        assert_eq!(back.len(), 3);
        assert_eq!(back[0], b"a");
        assert!(back[1].is_empty());
        assert_eq!(back[2].len(), 70_000);
        assert!(unpack_batch(&packed[..packed.len() - 1]).is_none());
        let mut extra = packed.clone();
        extra.push(0);
        assert!(unpack_batch(&extra).is_none());
        assert!(unpack_batch(&[1, 0]).is_none());
    }

    type Half = tandem_wire::transport::Joined<tokio::io::DuplexStream, tokio::io::DuplexStream>;

    /// A daemon-side mux on the other end of a memory pipe.
    struct Peer {
        mux: Mux,
        reader: FrameReader<tokio::io::ReadHalf<Half>>,
        writer: FrameWriter<tokio::io::WriteHalf<Half>>,
    }

    impl Peer {
        fn new(t: Half) -> Self {
            let (r, w) = tokio::io::split(t);
            Self {
                mux: Mux::new(Side::Daemon),
                reader: FrameReader::new(r, false).unwrap(),
                writer: FrameWriter::new(w, false).unwrap(),
            }
        }
        async fn pump_out(&mut self) {
            while let Some(f) = self.mux.poll_transmit() {
                self.writer.feed(f).unwrap();
            }
            self.writer.flush().await.unwrap();
        }
        async fn next_event(&mut self) -> MuxEvent {
            loop {
                if let Some(ev) = self.mux.poll_event() {
                    return ev;
                }
                let f = self.reader.read_frame().await.unwrap().unwrap();
                self.mux.handle_frame(f, 0).unwrap();
                self.pump_out().await;
            }
        }
    }

    #[tokio::test]
    async fn bursts_coalesce_into_one_batch_per_frame() {
        let (ours, theirs) = memory_pair(1 << 20);
        let (link, mut events) = spawn(ours);
        let mut peer = Peer::new(theirs);
        // A burst of 200 messages written at once arrives as very few batches.
        for i in 0..200u32 {
            peer.mux
                .send(
                    CONTROL_CHANNEL,
                    Bytes::from(i.to_le_bytes().to_vec()),
                    false,
                )
                .unwrap();
        }
        peer.pump_out().await;
        let mut got = Vec::new();
        let mut batches = 0;
        while got.len() < 200 {
            match tokio::time::timeout(Duration::from_secs(5), events.recv()).await {
                Ok(Some(LinkEvent::Batch(b))) => {
                    batches += 1;
                    got.extend(b);
                }
                Ok(Some(LinkEvent::Rtt(_))) => {}
                other => panic!("unexpected {other:?}"),
            }
        }
        for (i, p) in got.iter().enumerate() {
            assert_eq!(p.as_ref(), (i as u32).to_le_bytes());
        }
        assert!(batches <= 3, "{batches} batches for one burst");
        // And the client's sends reach the daemon on the control channel.
        assert!(link.send(Bytes::from_static(b"hi")));
        match peer.next_event().await {
            MuxEvent::Message {
                channel, payload, ..
            } => {
                assert_eq!(channel, CONTROL_CHANNEL);
                assert_eq!(payload.as_ref(), b"hi");
            }
            other => panic!("{other:?}"),
        }
        link.close();
        loop {
            match events.recv().await {
                Some(LinkEvent::Closed(why)) => {
                    assert_eq!(why, "closed by client");
                    break;
                }
                Some(_) => {}
                None => panic!("no Closed event"),
            }
        }
    }

    /// A transport that tells when it is dropped, as an attach stream then kills its ssh.
    struct Tracked {
        io: Half,
        _alive: oneshot::Sender<()>,
    }

    impl Tracked {
        fn new(io: Half) -> (Self, oneshot::Receiver<()>) {
            let (_alive, dropped) = oneshot::channel();
            (Self { io, _alive }, dropped)
        }
    }

    impl AsyncRead for Tracked {
        fn poll_read(
            mut self: Pin<&mut Self>,
            cx: &mut Context<'_>,
            buf: &mut tokio::io::ReadBuf<'_>,
        ) -> Poll<std::io::Result<()>> {
            Pin::new(&mut self.io).poll_read(cx, buf)
        }
    }

    impl AsyncWrite for Tracked {
        fn poll_write(
            mut self: Pin<&mut Self>,
            cx: &mut Context<'_>,
            buf: &[u8],
        ) -> Poll<std::io::Result<usize>> {
            Pin::new(&mut self.io).poll_write(cx, buf)
        }
        fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
            Pin::new(&mut self.io).poll_flush(cx)
        }
        fn poll_shutdown(
            mut self: Pin<&mut Self>,
            cx: &mut Context<'_>,
        ) -> Poll<std::io::Result<()>> {
            Pin::new(&mut self.io).poll_shutdown(cx)
        }
    }

    async fn closed_reason(events: &mut mpsc::UnboundedReceiver<LinkEvent>) -> String {
        tokio::time::timeout(Duration::from_secs(20), async {
            loop {
                match events.recv().await {
                    Some(LinkEvent::Closed(why)) => return why,
                    Some(_) => {}
                    None => panic!("no Closed event"),
                }
            }
        })
        .await
        .expect("Closed is reported")
    }

    #[tokio::test]
    async fn a_closed_link_drops_its_transport_though_the_peer_stays_silent() {
        let (ours, _theirs) = memory_pair(1 << 20);
        let (ours, dropped) = Tracked::new(ours);
        let (link, mut events) = spawn(ours);
        link.close();
        assert_eq!(closed_reason(&mut events).await, "closed by client");
        tokio::time::timeout(Duration::from_secs(20), dropped)
            .await
            .expect("the transport is dropped")
            .unwrap_err();
    }

    #[tokio::test]
    async fn a_link_with_unsent_data_still_closes_when_the_peer_stopped_reading() {
        let (ours, _theirs) = memory_pair(1024);
        let (ours, dropped) = Tracked::new(ours);
        let (link, mut events) = spawn(ours);
        assert!(link.send(Bytes::from(vec![7u8; 32 * 1024])));
        link.close();
        assert_eq!(closed_reason(&mut events).await, "closed by client");
        tokio::time::timeout(Duration::from_secs(20), dropped)
            .await
            .expect("the transport is dropped")
            .unwrap_err();
    }

    #[tokio::test]
    async fn pty_channels_stay_out_of_batches_and_carry_input_back() {
        let (ours, theirs) = memory_pair(1 << 20);
        let (link, mut events) = spawn(ours);
        let mut peer = Peer::new(theirs);
        let opts = ChannelOptions {
            priority: Priority::Pty,
            ..ChannelOptions::default()
        };
        let ch = peer.mux.open(opts, Bytes::from_static(b"pty:1")).unwrap();
        peer.pump_out().await;
        // Data flows once the client accepts (its window arrives with the accept).
        match peer.next_event().await {
            MuxEvent::Accepted { .. } => {}
            other => panic!("{other:?}"),
        }
        peer.mux
            .send(ch, Bytes::from_static(b"\x1b[0mraw"), false)
            .unwrap();
        peer.mux
            .send(CONTROL_CHANNEL, Bytes::from_static(b"l3"), false)
            .unwrap();
        peer.pump_out().await;
        let mut seen = Vec::new();
        let mut labels: Vec<Arc<str>> = Vec::new();
        while seen.len() < 3 {
            match tokio::time::timeout(Duration::from_secs(5), events.recv())
                .await
                .unwrap()
                .unwrap()
            {
                LinkEvent::ChannelOpened(l) => seen.push(format!("open {l}")),
                LinkEvent::ChannelData(l, b) => {
                    labels.push(l.clone());
                    seen.push(format!("data {l} {}", String::from_utf8_lossy(&b)))
                }
                LinkEvent::Batch(b) => {
                    assert_eq!(b, vec![Bytes::from_static(b"l3")], "raw bytes in a batch");
                    seen.push("batch".into());
                }
                LinkEvent::Rtt(_) => {}
                other => panic!("{other:?}"),
            }
        }
        assert!(seen.contains(&"open pty:1".to_string()), "{seen:?}");
        assert!(
            seen.contains(&"data pty:1 \x1b[0mraw".to_string()),
            "{seen:?}"
        );
        // Another message on the channel carries the same label allocation.
        peer.mux
            .send(ch, Bytes::from_static(b"more"), false)
            .unwrap();
        peer.pump_out().await;
        loop {
            match tokio::time::timeout(Duration::from_secs(5), events.recv())
                .await
                .unwrap()
                .unwrap()
            {
                LinkEvent::ChannelData(l, _) => {
                    assert!(Arc::ptr_eq(&l, &labels[0]), "label copied per message");
                    break;
                }
                LinkEvent::Rtt(_) => {}
                other => panic!("{other:?}"),
            }
        }
        assert!(link.channel_send("pty:1".into(), Bytes::from_static(b"ls\r")));
        assert!(link.channel_ack("pty:1".into(), 9));
        match peer.next_event().await {
            MuxEvent::Message {
                channel, payload, ..
            } => {
                assert_eq!(channel, ch);
                assert_eq!(payload.as_ref(), b"ls\r");
            }
            other => panic!("{other:?}"),
        }
        peer.mux.close(ch).unwrap();
        peer.pump_out().await;
        loop {
            match events.recv().await.unwrap() {
                LinkEvent::ChannelClosed(l) => {
                    assert_eq!(&*l, "pty:1");
                    break;
                }
                LinkEvent::Rtt(_) => {}
                other => panic!("{other:?}"),
            }
        }
    }

    #[tokio::test]
    async fn uploads_get_their_channel_reply_and_calls_overtake_them() {
        let (ours, theirs) = memory_pair(64 * 1024);
        let (link, mut events) = spawn(ours);
        let mut peer = Peer::new(theirs);
        let data = Bytes::from(vec![3u8; 2 * 1024 * 1024]);
        let reply = link.upload(Bytes::from_static(b"{\"label\":1}"), data.clone());
        assert!(link.send(Bytes::from_static(b"approve")));
        let mut upload_channel = None;
        let mut received = 0usize;
        let mut call_seen_after = None;
        while received < data.len() {
            match peer.next_event().await {
                MuxEvent::Opened { channel, label, .. } => {
                    assert_eq!(label.as_ref(), b"{\"label\":1}");
                    peer.mux.accept(channel).unwrap();
                    upload_channel = Some(channel);
                }
                MuxEvent::Message {
                    channel, payload, ..
                } if Some(channel) == upload_channel => {
                    received += payload.len();
                    peer.mux.consumed(channel, payload.len() as u32).unwrap();
                }
                MuxEvent::Message { payload, .. } => {
                    assert_eq!(payload.as_ref(), b"approve");
                    call_seen_after = Some(received);
                }
                _ => {}
            }
        }
        let ch = upload_channel.unwrap();
        // The call left before most of the upload (control outranks bulk).
        let seen = call_seen_after.expect("call arrived");
        assert!(seen < 512 * 1024, "call waited behind {seen} upload bytes");
        peer.mux.send(ch, Bytes::from_static(b"ok"), false).unwrap();
        peer.pump_out().await;
        let r = tokio::time::timeout(Duration::from_secs(5), reply)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(r.unwrap().as_ref(), b"ok");
        drop(link);
        drop(peer);
        while let Some(ev) = events.recv().await {
            if let LinkEvent::Closed(_) = ev {
                break;
            }
        }
    }

    /// The desktop path under the M5 channel plan, against a raw daemon mux: the link adds its
    /// caps to the `Hello`, takes the daemon's reserved channels, sends a secret-class call on
    /// channel 0 uncompressed and every other call on channel 1 compressed.
    #[tokio::test]
    async fn channel_plan_routes_secret_calls_on_zero_and_compresses_the_rest() {
        use tandem_mux::{Flags, RESERVED_EVENTS};
        use tandem_proto::{
            ClientKind, DeviceInfo, Hello, OpId, Principal, PrincipalId, PrincipalKind, Rpc,
            Welcome,
        };
        let (ours, theirs) = memory_pair(1 << 20);
        let (link, mut events) = spawn_with(ours, LinkOptions::default());
        let mut peer = Peer::new(theirs);
        peer.reader
            .compression_gate()
            .store(true, Ordering::Release);
        let hello = ClientMsg::Hello(Hello {
            proto_min: 1,
            proto_max: 1,
            client_version: "test".into(),
            caps: Vec::new(),
            device: DeviceInfo {
                name: "t".into(),
                kind: ClientKind::Desktop,
                platform: "test".into(),
            },
            resume: Vec::new(),
        });
        assert!(link.send(codec::encode(&hello).unwrap().into()));
        // Raw frames from here on, so flags are visible.
        async fn next_data(peer: &mut Peer) -> Result<Frame, tokio::time::error::Elapsed> {
            let fut = async {
                loop {
                    let f = peer.reader.read_frame().await.unwrap().unwrap();
                    if f.ty == tandem_mux::FrameType::Data {
                        return f;
                    }
                    peer.mux.handle_frame(f, 0).unwrap();
                }
            };
            tokio::time::timeout(Duration::from_secs(5), fut).await
        }
        let f = next_data(&mut peer).await.unwrap();
        assert_eq!(f.channel, CONTROL_CHANNEL);
        assert!(!f.flags.contains(Flags::COMPRESSED));
        let ClientMsg::Hello(h) = codec::decode::<ClientMsg>(&f.payload).unwrap() else {
            panic!("not a hello")
        };
        assert!(h.caps.iter().any(|c| c == caps::CHANNELS), "{:?}", h.caps);
        assert!(h.caps.iter().any(|c| c == caps::ZSTD), "{:?}", h.caps);
        // Welcome agreeing both, then the plan's channels, then compression on.
        let welcome = ServerMsg::Welcome(Welcome {
            proto: 1,
            daemon_version: "test".into(),
            daemon_id: "d".into(),
            caps: vec![caps::CHANNELS.into(), caps::ZSTD.into()],
            principal: Principal {
                id: PrincipalId::new(),
                kind: PrincipalKind::Owner,
                name: "owner".into(),
            },
            roles: Vec::new(),
            routes: Vec::new(),
        });
        peer.mux
            .send(
                CONTROL_CHANNEL,
                codec::encode(&welcome).unwrap().into(),
                false,
            )
            .unwrap();
        let opts = |priority| ChannelOptions {
            priority,
            ..ChannelOptions::default()
        };
        peer.mux
            .open_reserved(
                RESERVED_CONTROL,
                opts(Priority::Control),
                Bytes::from_static(CONTROL_LABEL.as_bytes()),
            )
            .unwrap();
        peer.mux
            .open_reserved(
                RESERVED_EVENTS,
                opts(Priority::Events),
                Bytes::from_static(b"tandem.events"),
            )
            .unwrap();
        peer.writer.enable_compression().unwrap();
        peer.pump_out().await;
        // Wait until the Welcome reached the receiver (the link has seen the plan by then).
        loop {
            match tokio::time::timeout(Duration::from_secs(5), events.recv()).await {
                Ok(Some(LinkEvent::Batch(_))) => break,
                Ok(Some(_)) => {}
                other => panic!("{other:?}"),
            }
        }
        let call = |id, rpc| ClientMsg::Call {
            id,
            op_id: Some(OpId::new()),
            rpc,
        };
        let secret = call(
            1,
            Rpc::McpSecretSet {
                name: "k".into(),
                value: Some("hunter2".into()),
            },
        );
        assert!(link.send(codec::encode(&secret).unwrap().into()));
        let f = next_data(&mut peer).await.unwrap();
        assert_eq!(f.channel, CONTROL_CHANNEL, "secret call on 0");
        assert!(!f.flags.contains(Flags::COMPRESSED));
        assert!(matches!(
            codec::decode::<ClientMsg>(&f.payload).unwrap(),
            ClientMsg::Call { id: 1, .. }
        ));
        let plain = call(
            2,
            Rpc::ThreadList {
                project_id: None,
                include_archived: false,
                cursor: None,
                limit: None,
            },
        );
        assert!(link.send(codec::encode(&plain).unwrap().into()));
        let f = next_data(&mut peer).await.unwrap();
        assert_eq!(f.channel, RESERVED_CONTROL, "ordinary call on 1");
        assert!(f.flags.contains(Flags::COMPRESSED));
        assert!(matches!(
            codec::decode::<ClientMsg>(&f.payload).unwrap(),
            ClientMsg::Call { id: 2, .. }
        ));
        link.close();
    }
}
