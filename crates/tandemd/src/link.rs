//! One connection's L1/L2 plumbing, shared by the daemon side ([`crate::conn`]) and the client
//! ([`crate::client`]): a reader task decodes frames, the owning loop feeds them to the sans-IO
//! [`Mux`] and pulls frames back out only while the write buffer is under its high-water mark
//! and the [`DrainPacer`] has budget, so scheduler priorities still hold when the transport is
//! slow (after the reference loop in `crates/tandem-wire/tests/stack.rs`).
//!
//! # Channel plan (M5, `docs/M5-INTERFACES.md` §1)
//!
//! L3 payloads ride three channels, by [`ChannelClass`]: 0 (secret: handshake, secret calls and
//! replies, never compressed), 1 (`tandem.control`: calls and their replies) and 2
//! (`tandem.events`: the thread and shell streams). Without the `channels.v1` cap everything
//! stays on 0, uncompressed, exactly as before M5. The daemon opens 1 and 2 right after
//! `Welcome` ([`Link::start_plan`]); a client routes calls to 1 once the daemon's OPEN for it
//! arrived. With `zstd` agreed, frames on 1, 2 and PTY channels go through the connection's
//! streaming zstd context (`tandem_wire::framed`), except frames the sender keeps plain.
//!
//! Other channels surface as [`Inbound::Opened`] / [`Inbound::ChannelData`] /
//! [`Inbound::ChannelClosed`], and the owner dispatches them by kind (PTY views, uploads); their
//! messages keep their credit until the owner reports them consumed. The PTY channel format is
//! in `docs/M0-INTERFACES.md` (channel plan).

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::Instant;

use bytes::Bytes;
use tandem_mux::{
    CONTROL_CHANNEL, ChannelOptions, Frame, INITIAL_WINDOW, Mux, MuxError, MuxEvent, Priority,
    RESERVED_CONTROL, RESERVED_EVENTS, Side,
};
use tandem_proto::caps;
use tandem_proto::channels::{CONTROL_LABEL, ChannelClass, EVENTS_LABEL};
use tandem_wire::framed::WRITE_HIGH_WATER;
use tandem_wire::pacing::DrainPacer;
use tandem_wire::{FrameReader, FrameWriter, WireError};
use tokio::io::{AsyncRead, AsyncWrite, ReadHalf, WriteHalf};
use tokio::sync::mpsc;

/// Something the owning loop must act on.
#[derive(Debug)]
pub enum Inbound {
    /// A complete L3 payload on channel 0, 1 or 2; `class` says which (Secret, Control,
    /// Events). With `defer_credit` its credit waits for [`Link::consumed_on`]`(channel, ..)`.
    Payload {
        channel: u32,
        class: ChannelClass,
        payload: Bytes,
    },
    /// The peer opened a channel; accept or close it with [`Link::mux`].
    Opened {
        channel: u32,
        label: Bytes,
    },
    /// A complete message on a channel other than the L3 channels. Its credit is held until
    /// the owner calls [`Link::consumed_on`].
    ChannelData {
        channel: u32,
        payload: Bytes,
    },
    /// A channel closed (by the peer, or its close completed).
    ChannelClosed {
        channel: u32,
    },
    Goaway(Bytes),
    /// The peer is gone or broke the protocol; close.
    Closed(String),
}

/// Any ordered byte stream (a `tandem_wire::Transport`, or a boxed one).
pub trait Stream: AsyncRead + AsyncWrite + Send + Unpin + 'static {}
impl<T: AsyncRead + AsyncWrite + Send + Unpin + 'static> Stream for T {}

/// The caps both ends agree on, from the peer's list and what this build supports. `zstd`
/// only rides along with `channels.v1` (channel 0 is never compressed, so without the plan
/// there is nothing to compress).
pub fn negotiate(offered: &[String]) -> Vec<String> {
    let has = |c: &str| offered.iter().any(|o| o == c);
    let mut agreed = Vec::new();
    if has(caps::CHANNELS) {
        agreed.push(caps::CHANNELS.to_owned());
        if has(caps::ZSTD) {
            agreed.push(caps::ZSTD.to_owned());
        }
    }
    agreed
}

/// The L2 caps this build offers in `Hello` / accepts in `Welcome`.
pub fn wire_caps() -> Vec<String> {
    vec![caps::CHANNELS.to_owned(), caps::ZSTD.to_owned()]
}

/// Wire-size counters for one connection (`bench/replay`).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct WireStats {
    /// Bytes read off the transport (after compression, before decoding).
    pub read: u64,
    /// Bytes this side encoded for the transport.
    pub written: u64,
    /// Plaintext payload bytes this side compressed, and what they became.
    pub compressed_in: u64,
    pub compressed_out: u64,
}

pub struct Link<T: Stream> {
    pub mux: Mux,
    pub writer: FrameWriter<WriteHalf<T>>,
    pub frames: mpsc::Receiver<Result<Frame, WireError>>,
    started: Instant,
    /// Bytes read off the transport (for wire-size measurements).
    pub read_bytes: Arc<AtomicU64>,
    /// When set, received payloads keep their flow-control credit until the owner reports
    /// them with [`Link::consumed_on`]; the daemon uses this to stop a peer that sends calls
    /// faster than it reads replies at the mux window instead of in daemon memory.
    pub defer_credit: bool,
    /// The channel plan is in force: daemon after [`Link::start_plan`], client once the daemon
    /// opened `tandem.control`.
    plan: bool,
    /// Compress compressible classes (the `zstd` cap was agreed).
    zstd: bool,
    /// Opens the reader to COMPRESSED frames.
    gate: Arc<AtomicBool>,
    pacer: DrainPacer,
}

impl<T: Stream> std::fmt::Debug for Link<T> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Link")
            .field("buffered", &self.writer.buffered())
            .field("plan", &self.plan)
            .field("zstd", &self.zstd)
            .field("budget", &self.pacer.budget)
            .finish_non_exhaustive()
    }
}

/// Counts bytes as they are read, below the frame decoder.
struct Counting<R> {
    inner: R,
    count: Arc<AtomicU64>,
}

impl<R: tokio::io::AsyncRead + Unpin> tokio::io::AsyncRead for Counting<R> {
    fn poll_read(
        mut self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
        buf: &mut tokio::io::ReadBuf<'_>,
    ) -> std::task::Poll<std::io::Result<()>> {
        let before = buf.filled().len();
        let r = std::pin::Pin::new(&mut self.inner).poll_read(cx, buf);
        let n = buf.filled().len() - before;
        self.count.fetch_add(n as u64, Ordering::Relaxed);
        r
    }
}

/// The class an L3 channel number stands for. Channels 1 and 2 are L3 channels only when the
/// mux opened them as the plan's reserved channels; with a pre-M5 peer they are ordinary
/// channels (a pre-M5 client's first upload, a pre-M5 daemon's first PTY view).
fn class_of(mux: &Mux, channel: u32) -> Option<ChannelClass> {
    match channel {
        CONTROL_CHANNEL => Some(ChannelClass::Secret),
        RESERVED_CONTROL if mux.is_plan_channel(channel) => Some(ChannelClass::Control),
        RESERVED_EVENTS if mux.is_plan_channel(channel) => Some(ChannelClass::Events),
        _ => None,
    }
}

impl<T: Stream> Link<T> {
    pub fn new(transport: T, side: Side) -> std::io::Result<Self> {
        let (r, w) = tokio::io::split(transport);
        // Bounded: a peer flooding frames waits on TCP instead of growing our memory.
        let (tx, frames) = mpsc::channel(256);
        let read_bytes = Arc::new(AtomicU64::new(0));
        let counted = Counting {
            inner: r,
            count: read_bytes.clone(),
        };
        let mut reader: FrameReader<Counting<ReadHalf<T>>> = FrameReader::new(counted, false)?;
        let gate = reader.compression_gate();
        tokio::spawn(async move {
            loop {
                let next = reader.read_frame().await;
                let done = !matches!(next, Ok(Some(_)));
                let item = match next {
                    Ok(Some(f)) => Ok(f),
                    Ok(None) => break,
                    Err(e) => Err(e),
                };
                if tx.send(item).await.is_err() || done {
                    break;
                }
            }
        });
        Ok(Self {
            mux: Mux::new(side),
            writer: FrameWriter::new(w, false)?,
            frames,
            started: Instant::now(),
            read_bytes,
            defer_credit: false,
            plan: false,
            zstd: false,
            gate,
            pacer: DrainPacer::new(),
        })
    }

    pub fn now_ms(&self) -> u64 {
        self.started.elapsed().as_millis() as u64
    }

    /// Microseconds since the link started, for the pacer's rate samples.
    fn now_us(&self) -> u64 {
        self.started.elapsed().as_micros() as u64
    }

    /// Lets the reader accept COMPRESSED frames from now on. The daemon calls it before it
    /// sends a `Welcome` agreeing to `zstd`; a client before it sends a `Hello` offering it.
    pub fn allow_compressed_input(&self) {
        self.gate.store(true, Ordering::Release);
    }

    /// Daemon: puts the channel plan in force right after `Welcome` went into the mux: opens
    /// `tandem.control` (1) and `tandem.events` (2), and with `zstd` starts compressing.
    pub fn start_plan(&mut self, zstd: bool) -> Result<(), MuxError> {
        let control = ChannelOptions {
            priority: Priority::Control,
            secret: false,
            initial_window: INITIAL_WINDOW,
        };
        let events = ChannelOptions {
            priority: Priority::Events,
            secret: false,
            initial_window: INITIAL_WINDOW,
        };
        self.mux.open_reserved(
            RESERVED_CONTROL,
            control,
            Bytes::from_static(CONTROL_LABEL.as_bytes()),
        )?;
        self.mux.open_reserved(
            RESERVED_EVENTS,
            events,
            Bytes::from_static(EVENTS_LABEL.as_bytes()),
        )?;
        self.plan = true;
        if zstd {
            self.enable_compression()
                .map_err(|_| MuxError::Protocol("zstd context"))?;
        }
        Ok(())
    }

    /// Starts compressing compressible classes (`zstd` agreed in the handshake).
    pub fn enable_compression(&mut self) -> std::io::Result<()> {
        self.writer.enable_compression()?;
        self.zstd = true;
        Ok(())
    }

    /// Whether the channel plan is in force.
    pub fn plan(&self) -> bool {
        self.plan
    }

    /// Whether compressible classes are compressed.
    pub fn compressing(&self) -> bool {
        self.zstd
    }

    /// The channel an L3 message of `class` goes on now.
    pub fn channel_for(&self, class: ChannelClass) -> u32 {
        if !self.plan {
            return CONTROL_CHANNEL;
        }
        match class {
            ChannelClass::Control if self.mux.is_open(RESERVED_CONTROL) => RESERVED_CONTROL,
            ChannelClass::Events
                if self.mux.side() == Side::Daemon && self.mux.is_open(RESERVED_EVENTS) =>
            {
                RESERVED_EVENTS
            }
            // A client never sends on the events channel; a reply or call it would carry goes
            // on control.
            ChannelClass::Events if self.mux.is_open(RESERVED_CONTROL) => RESERVED_CONTROL,
            _ => CONTROL_CHANNEL,
        }
    }

    /// Queues an L3 payload of `class` on its channel. `compress` is the sender's verdict for
    /// this message (false keeps it out of the streaming context, §1.1); channel 0 is never
    /// compressed whatever it says.
    pub fn send_class(
        &mut self,
        class: ChannelClass,
        payload: Bytes,
        compress: bool,
    ) -> Result<(), MuxError> {
        let channel = self.channel_for(class);
        let compressed = compress && self.zstd && channel != CONTROL_CHANNEL;
        self.mux.send(channel, payload, compressed)
    }

    /// Queues an L3 payload on channel 0 (handshake, secret class, and everything without the
    /// channel plan).
    pub fn send(&mut self, payload: Bytes) -> Result<(), MuxError> {
        self.mux.send(CONTROL_CHANNEL, payload, false)
    }

    /// Returns credit for a payload taken off `channel` (see `defer_credit`), or for a message
    /// on another channel.
    pub fn consumed_on(&mut self, channel: u32, len: usize) {
        let _ = self
            .mux
            .consumed(channel, u32::try_from(len).unwrap_or(u32::MAX));
    }

    /// Bytes queued in the mux on the L3 channels (0, 1, 2) and not yet handed to the writer.
    pub fn queued(&self) -> usize {
        [CONTROL_CHANNEL, RESERVED_CONTROL, RESERVED_EVENTS]
            .iter()
            .filter(|c| class_of(&self.mux, **c).is_some())
            .filter_map(|c| self.mux.queued_bytes(*c))
            .sum()
    }

    /// Bytes queued on the channel `class` currently maps to.
    pub fn queued_class(&self, class: ChannelClass) -> usize {
        self.mux.queued_bytes(self.channel_for(class)).unwrap_or(0)
    }

    /// The pacer's current budget (tests, diagnostics).
    pub fn pacing_budget(&self) -> usize {
        self.pacer.budget
    }

    pub fn wire_stats(&self) -> WireStats {
        let (compressed_in, compressed_out) = self.writer.compression_totals();
        WireStats {
            read: self.read_bytes.load(Ordering::Relaxed),
            written: self.writer.encoded_total(),
            compressed_in,
            compressed_out,
        }
    }

    /// Moves frames from the mux into the write buffer, up to the high-water mark and the
    /// pacer's budget. Over budget only control-class frames (and connection frames) leave.
    pub fn fill(&mut self) -> Result<(), WireError> {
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

    /// Feeds a received frame (or the reader's end) and collects what the loop must handle.
    pub fn on_frame(&mut self, frame: Option<Result<Frame, WireError>>, out: &mut Vec<Inbound>) {
        let frame = match frame {
            Some(Ok(f)) => f,
            Some(Err(e)) => return out.push(Inbound::Closed(format!("read: {e}"))),
            None => return out.push(Inbound::Closed("peer closed the connection".into())),
        };
        let now = self.now_ms();
        if let Err(e) = self.mux.handle_frame(frame, now) {
            return out.push(Inbound::Closed(format!("protocol: {e}")));
        }
        self.events(out);
    }

    pub fn tick(&mut self, out: &mut Vec<Inbound>) {
        let now = self.now_ms();
        self.mux.on_tick(now);
        self.events(out);
    }

    fn events(&mut self, out: &mut Vec<Inbound>) {
        while let Some(ev) = self.mux.poll_event() {
            match ev {
                MuxEvent::Message {
                    channel, payload, ..
                } if class_of(&self.mux, channel).is_some() => {
                    let class = class_of(&self.mux, channel).unwrap_or(ChannelClass::Secret);
                    if self.mux.side() == Side::Daemon && class == ChannelClass::Events {
                        out.push(Inbound::Closed(
                            "protocol: client sent on the events channel".into(),
                        ));
                        return;
                    }
                    // Decoding happens right away in the owning loop, so the credit returns now
                    // unless the owner asked to pace it.
                    if !self.defer_credit {
                        self.consumed_on(channel, payload.len());
                    }
                    out.push(Inbound::Payload {
                        channel,
                        class,
                        payload,
                    });
                }
                MuxEvent::Message {
                    channel, payload, ..
                } => out.push(Inbound::ChannelData { channel, payload }),
                // The daemon's reserved channels (client side): the mux accepted them already.
                MuxEvent::Opened { channel, label, .. }
                    if self.mux.side() == Side::Client
                        && class_of(&self.mux, channel).is_some() =>
                {
                    if channel == RESERVED_CONTROL && label.as_ref() == CONTROL_LABEL.as_bytes() {
                        self.plan = true;
                    }
                }
                MuxEvent::Opened { channel, label, .. } => {
                    out.push(Inbound::Opened { channel, label });
                }
                MuxEvent::Closed { channel } => out.push(Inbound::ChannelClosed { channel }),
                MuxEvent::Goaway { payload } => out.push(Inbound::Goaway(payload)),
                MuxEvent::PeerDead => out.push(Inbound::Closed("peer stopped responding".into())),
                MuxEvent::ProbeAcked { nonce, .. } => {
                    let now_us = self.now_us();
                    self.pacer.on_probe_acked(now_us, nonce);
                }
                MuxEvent::Rtt { .. } => {}
                MuxEvent::Accepted { .. } => {}
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn zstd_needs_the_channel_plan() {
        let s = |v: &[&str]| v.iter().map(|x| (*x).to_owned()).collect::<Vec<_>>();
        assert_eq!(negotiate(&s(&[])), s(&[]));
        assert_eq!(negotiate(&s(&["zstd"])), s(&[]));
        assert_eq!(negotiate(&s(&["channels.v1"])), s(&["channels.v1"]));
        assert_eq!(
            negotiate(&s(&["zstd", "x", "channels.v1"])),
            s(&["channels.v1", "zstd"])
        );
    }
}
