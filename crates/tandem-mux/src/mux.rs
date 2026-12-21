//! Channel multiplexer over one byte stream (SPEC §3 L2). Sans-IO: the caller feeds received
//! frames in and drains frames to send, so the same core runs under tokio, in the WASM guest
//! client and in tests with no runtime at all. Time is passed in as milliseconds because
//! `std::time::Instant` is unavailable on wasm32.
//!
//! # Compression
//!
//! The connection has one streaming zstd context per direction, so the receiver must decompress
//! in exactly the order the sender compressed. The scheduler reorders and interleaves messages
//! across channels, so compressing whole messages before [`Mux::send`] would desynchronise the
//! contexts. Instead `send(.., compressed = true)` marks a message *compressible*: its DATA frames
//! leave [`Mux::poll_transmit`] with [`Flags::COMPRESSED`] set and plaintext payloads of at most
//! [`MAX_COMPRESSIBLE_CHUNK`], and the I/O layer compresses each frame in wire order (and
//! decompresses before [`Mux::handle_frame`]). Credits therefore count plaintext bytes, which is
//! also what the receiver buffers. Secret channels refuse the flag in both directions.
//!
//! # Flow control
//!
//! Credit covers bytes in flight plus delivered messages the application has not reported
//! through [`Mux::consumed`], so a slow consumer bounds what the peer can make us hold. Returns
//! are batched to a quarter window. Fragments of a message larger than the window are credited
//! by the mux itself (see `Channel::grant_partial`), bounded by [`MAX_MESSAGE`].
//!
//! # Lifecycle
//!
//! OPEN carries the window for both directions. The opener may queue data at once; it leaves only
//! after OPEN_ACK, so a refused channel never receives bytes. Every CLOSE is answered by a CLOSE
//! unless one was already sent, after which both sides forget the channel. Channel numbers are
//! never reused.
//!
//! # Reserved channels
//!
//! Under the M5 channel plan (`channels.v1`) the daemon opens [`RESERVED_CONTROL`] (1) and
//! [`RESERVED_EVENTS`] (2) right after `Welcome` with [`Mux::open_reserved`]. A client that
//! negotiated the plan must take them, so the client's mux accepts them by itself and the daemon
//! may send DATA right behind the OPEN, without waiting a round trip for OPEN_ACK (the ACK is
//! still sent and absorbed). Clients allocate their own channels from 3 on, daemons from 4 on.
//!
//! Only a connection that agreed the plan reserves them, so pre-M5 peers keep working (SPEC §3:
//! version skew is normal). A pre-M5 client allocates from 1: the daemon takes its OPEN on 1 as an
//! ordinary client channel, and [`Mux::open_reserved`] refuses a number the client already used
//! (it never agrees the plan with such a client anyway). A pre-M5 daemon allocates from 2 and
//! never opens 1: the client treats an OPEN on 1 as the plan's control channel (no other peer can
//! send it, being odd), and an OPEN on 2 as reserved only after that one; otherwise channel 2 is
//! an ordinary daemon channel that waits for [`Mux::accept`].

use std::collections::{HashMap, VecDeque};

use bytes::{Bytes, BytesMut};

use crate::frame::{
    Flags, Frame, FrameError, FrameType, MAX_PAYLOAD, OpenParams, Priority, ping_frame, ping_nonce,
    window_frame, window_increment,
};

/// Initial per-channel credit in bytes.
pub const INITIAL_WINDOW: u32 = 256 * 1024;
/// Largest window either side may propose; bounds what a peer can make us buffer per channel.
pub const MAX_WINDOW: u32 = 16 * 1024 * 1024;
/// Largest reassembled message. Bigger transfers (uploads, forwards) stream as many messages.
pub const MAX_MESSAGE: usize = 16 * 1024 * 1024;
/// Idle time before a PING is sent.
pub const PING_INTERVAL_MS: u64 = 10_000;
/// No frame received for this long means the peer is dead.
pub const DEAD_AFTER_MS: u64 = 30_000;
/// Shorter over the relay so reconnect beats Cloud Run's idle cuts.
pub const DEAD_AFTER_RELAY_MS: u64 = 25_000;
/// Channel 0 carries Hello/Welcome/Goaway and is open from the start.
pub const CONTROL_CHANNEL: u32 = 0;
/// Drain probes a writer may have in flight at once.
pub const MAX_PROBES: usize = 8;

/// Daemon-owned channel 1 (`tandem.control` in the channel plan), opened with
/// [`Mux::open_reserved`].
pub const RESERVED_CONTROL: u32 = 1;
/// Daemon-owned channel 2 (`tandem.events` in the channel plan).
pub const RESERVED_EVENTS: u32 = 2;

fn is_reserved(channel: u32) -> bool {
    channel == RESERVED_CONTROL || channel == RESERVED_EVENTS
}

/// Plaintext cap for a compressible DATA frame. zstd's worst case for a flushed block is a few
/// bytes over its input, so this leaves the compressed frame safely under [`MAX_PAYLOAD`].
pub const MAX_COMPRESSIBLE_CHUNK: usize = MAX_PAYLOAD - 512;

/// Who opened the connection; decides channel-number parity so both sides can open channels
/// without coordination (client odd, daemon even, 0 reserved).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Side {
    Client,
    Daemon,
}

impl Side {
    /// Whether channel numbers of `channel`'s parity belong to `self`.
    fn owns(self, channel: u32) -> bool {
        channel != CONTROL_CHANNEL && (channel % 2 == 1) == (self == Side::Client)
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ChannelOptions {
    pub priority: Priority,
    pub secret: bool,
    pub initial_window: u32,
}

impl Default for ChannelOptions {
    fn default() -> Self {
        Self {
            priority: Priority::Events,
            secret: false,
            initial_window: INITIAL_WINDOW,
        }
    }
}

impl ChannelOptions {
    /// Secret traffic rides the control class: auth and sign-in codes must not queue behind
    /// bulk transfers either.
    fn class(&self) -> Priority {
        if self.secret {
            Priority::Control
        } else {
            self.priority
        }
    }
}

/// Something the application must react to.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MuxEvent {
    /// The peer opened a channel; answer with [`Mux::accept`] or [`Mux::close`].
    Opened {
        channel: u32,
        options: ChannelOptions,
        label: Bytes,
    },
    /// Our open was acknowledged.
    Accepted {
        channel: u32,
    },
    /// A complete message (fragments reassembled). Call [`Mux::consumed`] once processed to
    /// return its credit.
    Message {
        channel: u32,
        payload: Bytes,
        compressed: bool,
    },
    Closed {
        channel: u32,
    },
    /// Round trip measured from a PING we sent.
    Rtt {
        millis: u64,
    },
    /// The PONG for drain probe `nonce` ([`Mux::probe`]) arrived after `millis`.
    ProbeAcked {
        nonce: u64,
        millis: u64,
    },
    Goaway {
        payload: Bytes,
    },
    /// Nothing received for the dead-peer interval.
    PeerDead,
}

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum MuxError {
    #[error(transparent)]
    Frame(#[from] FrameError),
    #[error("unknown channel {0}")]
    UnknownChannel(u32),
    #[error("channel {0} is closed")]
    Closed(u32),
    #[error("peer exceeded its credit on channel {0}")]
    CreditViolation(u32),
    #[error("peer used channel number {0} of the wrong parity")]
    BadChannelNumber(u32),
    #[error("secret channel {0} cannot carry compressed data")]
    SecretCompressed(u32),
    #[error("connection is going away; no new channels")]
    GoingAway,
    #[error("message of {0} bytes exceeds the {MAX_MESSAGE}-byte limit")]
    MessageTooLarge(usize),
    #[error("protocol violation: {0}")]
    Protocol(&'static str),
    #[error("channel {0} is not a reserved channel this side may open")]
    NotReserved(u32),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum State {
    /// We sent OPEN and wait for OPEN_ACK.
    Opening,
    /// The peer sent OPEN and the application has not answered.
    Accepting,
    Open,
    /// The application closed the channel; queued data still drains before our CLOSE.
    LocalClosed,
}

#[derive(Debug)]
enum Outgoing {
    Message { payload: Bytes, compressed: bool },
    Close,
}

#[derive(Debug)]
struct Channel {
    options: ChannelOptions,
    state: State,
    /// Bytes we may still send.
    send_credit: u64,
    /// Bytes the peer may still send.
    recv_credit: u64,
    /// Consumed bytes not yet returned through WINDOW.
    pending_grant: u64,
    /// Bytes of delivered messages the application has not reported consumed.
    held: u64,
    /// Credit the mux returned on its own for fragments of messages delivered since; repaid
    /// from the application's next consumption so the window stays the bound.
    debt: u64,
    /// Bytes of the current partial message already returned as credit.
    partial_granted: u64,
    outq: VecDeque<Outgoing>,
    /// Bytes of the head message already sent.
    head_offset: usize,
    /// Unsent payload bytes in `outq`, kept as a running total: producers poll
    /// [`Mux::queued_bytes`] once per message they queue.
    queued: usize,
    in_ring: bool,
    close_sent: bool,
    partial: Option<(BytesMut, bool)>,
    /// A reserved channel we opened and already treat as open; its OPEN_ACK is still due.
    ack_due: bool,
    /// One of the plan's reserved channels (opened with `open_reserved`, or pre-accepted).
    reserved: bool,
}

impl Channel {
    fn new(options: ChannelOptions, state: State) -> Self {
        let window = u64::from(options.initial_window);
        Self {
            options,
            state,
            send_credit: window,
            recv_credit: window,
            pending_grant: 0,
            held: 0,
            debt: 0,
            partial_granted: 0,
            outq: VecDeque::new(),
            head_offset: 0,
            queued: 0,
            in_ring: false,
            close_sent: false,
            partial: None,
            ack_due: false,
            reserved: false,
        }
    }

    /// Batches credit returns: a WINDOW frame per small message would double the frame count on
    /// chatty channels. A quarter window keeps the sender from ever stalling on a full window
    /// the receiver has already drained.
    fn grant_threshold(&self) -> u64 {
        (u64::from(self.options.initial_window) / 4).max(1)
    }

    /// A message larger than the window could never complete if its fragments held credit, so
    /// the mux returns credit for partial bytes itself, but only while the application holds
    /// nothing else on the channel; otherwise a peer could stack up unconsumed messages.
    /// [`MAX_MESSAGE`] bounds the reassembly buffer instead.
    fn grant_partial(&mut self) {
        if let Some((buf, _)) = &self.partial {
            let ungranted = buf.len() as u64 - self.partial_granted;
            self.partial_granted += ungranted;
            self.pending_grant += ungranted;
        }
    }

    fn take_grant(&mut self, channel: u32) -> Option<Frame> {
        if self.state != State::Open || self.pending_grant < self.grant_threshold() {
            return None;
        }
        // Grants never exceed what was charged, which is bounded by MAX_WINDOW + MAX_MESSAGE.
        let inc = u32::try_from(self.pending_grant).ok()?;
        self.recv_credit += self.pending_grant;
        self.pending_grant = 0;
        Some(window_frame(channel, inc))
    }

    /// Takes the next DATA or CLOSE frame if the head of the queue may leave now.
    fn next_frame(&mut self, channel: u32) -> Option<Frame> {
        match self.outq.front()? {
            Outgoing::Close => {
                self.outq.clear();
                self.queued = 0;
                self.close_sent = true;
                Some(Frame::new(FrameType::Close, channel, Bytes::new()))
            }
            Outgoing::Message { .. } if matches!(self.state, State::Opening | State::Accepting) => {
                None
            }
            Outgoing::Message {
                payload,
                compressed,
            } => {
                let remaining = payload.len() - self.head_offset;
                let cap = if *compressed {
                    MAX_COMPRESSIBLE_CHUNK
                } else {
                    MAX_PAYLOAD
                };
                let n = remaining
                    .min(cap)
                    .min(usize::try_from(self.send_credit).unwrap_or(usize::MAX));
                if n == 0 && remaining > 0 {
                    return None;
                }
                let start = self.head_offset;
                let mut frame =
                    Frame::new(FrameType::Data, channel, payload.slice(start..start + n));
                if *compressed {
                    frame.flags = frame.flags.with(Flags::COMPRESSED);
                }
                self.send_credit -= n as u64;
                self.queued -= n;
                if n == remaining {
                    frame.flags = frame.flags.with(Flags::FIN);
                    self.outq.pop_front();
                    self.head_offset = 0;
                } else {
                    self.head_offset += n;
                }
                Some(frame)
            }
        }
    }
}

/// Connection-wide multiplexer state.
#[derive(Debug)]
pub struct Mux {
    side: Side,
    channels: HashMap<u32, Channel>,
    next_local: u32,
    /// Highest channel number the peer has opened; new ones must be larger.
    last_remote: u32,
    /// Connection-level frames (OPEN, OPEN_ACK, WINDOW, PING, PONG, GOAWAY, CLOSE replies).
    /// They carry no credit and always leave before any channel data.
    ctrl: VecDeque<Frame>,
    /// Round-robin ring per priority class of channels with queued output.
    rings: [VecDeque<u32>; 4],
    events: VecDeque<MuxEvent>,
    local_goaway: bool,
    remote_goaway: bool,
    last_recv_ms: Option<u64>,
    /// The keepalive PING in flight: (nonce, sent at).
    ping_outstanding: Option<(u64, u64)>,
    /// Drain probes in flight, oldest first: (nonce, sent at).
    probes: VecDeque<(u64, u64)>,
    next_nonce: u64,
    dead_after_ms: u64,
    dead_reported: bool,
}

impl Mux {
    pub fn new(side: Side) -> Self {
        let control = ChannelOptions {
            priority: Priority::Control,
            secret: true,
            initial_window: INITIAL_WINDOW,
        };
        Self {
            side,
            channels: HashMap::from([(CONTROL_CHANNEL, Channel::new(control, State::Open))]),
            // 1 and 2 stay free for the channel plan's reserved channels, see the module docs.
            next_local: match side {
                Side::Client => 3,
                Side::Daemon => 4,
            },
            last_remote: 0,
            ctrl: VecDeque::new(),
            rings: Default::default(),
            events: VecDeque::new(),
            local_goaway: false,
            remote_goaway: false,
            last_recv_ms: None,
            ping_outstanding: None,
            probes: VecDeque::new(),
            next_nonce: 1,
            dead_after_ms: DEAD_AFTER_MS,
            dead_reported: false,
        }
    }

    pub fn side(&self) -> Side {
        self.side
    }

    /// Use [`DEAD_AFTER_RELAY_MS`] on relay connections.
    pub fn set_dead_after(&mut self, millis: u64) {
        self.dead_after_ms = millis;
    }

    /// Allocates a channel number and queues an OPEN frame.
    pub fn open(&mut self, options: ChannelOptions, label: Bytes) -> Result<u32, MuxError> {
        if self.local_goaway || self.remote_goaway {
            return Err(MuxError::GoingAway);
        }
        check_window(options.initial_window)?;
        let channel = self.next_local;
        self.next_local = channel
            .checked_add(2)
            .ok_or(MuxError::Protocol("channel numbers exhausted"))?;
        let params = OpenParams {
            priority: options.priority,
            secret: options.secret,
            initial_window: options.initial_window,
            label,
        };
        self.ctrl
            .push_back(Frame::new(FrameType::Open, channel, params.encode()));
        self.channels
            .insert(channel, Channel::new(options, State::Opening));
        Ok(channel)
    }

    /// Opens reserved channel `channel` ([`RESERVED_CONTROL`] or [`RESERVED_EVENTS`]); daemon
    /// only, once per connection. The channel is usable at once: the peer's mux accepts it by
    /// itself, so DATA may follow the OPEN without waiting for OPEN_ACK.
    pub fn open_reserved(
        &mut self,
        channel: u32,
        options: ChannelOptions,
        label: Bytes,
    ) -> Result<(), MuxError> {
        // An odd number the client already used (a pre-M5 client allocates from 1) is taken.
        let used_by_peer = channel % 2 == 1 && channel <= self.last_remote;
        if self.side != Side::Daemon
            || !is_reserved(channel)
            || self.channels.contains_key(&channel)
            || used_by_peer
        {
            return Err(MuxError::NotReserved(channel));
        }
        if self.local_goaway || self.remote_goaway {
            return Err(MuxError::GoingAway);
        }
        check_window(options.initial_window)?;
        let params = OpenParams {
            priority: options.priority,
            secret: options.secret,
            initial_window: options.initial_window,
            label,
        };
        self.ctrl
            .push_back(Frame::new(FrameType::Open, channel, params.encode()));
        let mut ch = Channel::new(options, State::Open);
        ch.ack_due = true;
        ch.reserved = true;
        self.channels.insert(channel, ch);
        Ok(())
    }

    /// Whether `channel` is one of the channel plan's reserved channels on this connection
    /// (false for an ordinary channel that merely has number 1 or 2, as with pre-M5 peers).
    pub fn is_plan_channel(&self, channel: u32) -> bool {
        self.channels.get(&channel).is_some_and(|c| c.reserved)
    }

    /// Whether `channel` exists and may carry DATA now.
    pub fn is_open(&self, channel: u32) -> bool {
        self.channels
            .get(&channel)
            .is_some_and(|c| c.state == State::Open)
    }

    /// Scheduler class of an existing channel (secret channels report `Control`).
    pub fn class_of(&self, channel: u32) -> Option<Priority> {
        self.channels.get(&channel).map(|c| c.options.class())
    }

    /// Whether `channel` was opened secret (never compressed).
    pub fn is_secret(&self, channel: u32) -> Option<bool> {
        self.channels.get(&channel).map(|c| c.options.secret)
    }

    /// Accepts a channel the peer opened (queues OPEN_ACK). A no-op for reserved channels,
    /// which the mux accepted by itself.
    pub fn accept(&mut self, channel: u32) -> Result<(), MuxError> {
        let ch = self
            .channels
            .get_mut(&channel)
            .ok_or(MuxError::UnknownChannel(channel))?;
        if ch.reserved && ch.state == State::Open {
            return Ok(());
        }
        if ch.state != State::Accepting {
            return Err(MuxError::Protocol(
                "accept on a channel that is not pending",
            ));
        }
        ch.state = State::Open;
        self.ctrl
            .push_back(Frame::new(FrameType::OpenAck, channel, Bytes::new()));
        Ok(())
    }

    /// Queues a message; fragments into ≤ 16 KiB DATA frames, FIN on the last. Never blocks:
    /// frames wait in the channel's queue until credit allows [`Mux::poll_transmit`] to emit
    /// them. Callers bound their own queues (the hub's outboxes do).
    pub fn send(&mut self, channel: u32, payload: Bytes, compressed: bool) -> Result<(), MuxError> {
        let ch = self
            .channels
            .get_mut(&channel)
            .ok_or(MuxError::UnknownChannel(channel))?;
        if ch.state == State::LocalClosed {
            return Err(MuxError::Closed(channel));
        }
        if compressed && ch.options.secret {
            return Err(MuxError::SecretCompressed(channel));
        }
        if payload.len() > MAX_MESSAGE {
            return Err(MuxError::MessageTooLarge(payload.len()));
        }
        ch.queued += payload.len();
        ch.outq.push_back(Outgoing::Message {
            payload,
            compressed,
        });
        let class = ch.options.class();
        Self::schedule(&mut self.rings, ch, channel, class);
        Ok(())
    }

    /// Bytes the application finished processing on `channel`; returns credit via WINDOW.
    /// Reports for channels that have since closed are ignored.
    pub fn consumed(&mut self, channel: u32, bytes: u32) -> Result<(), MuxError> {
        let Some(ch) = self.channels.get_mut(&channel) else {
            return Ok(());
        };
        let bytes = u64::from(bytes).min(ch.held);
        ch.held -= bytes;
        let repaid = bytes.min(ch.debt);
        ch.debt -= repaid;
        ch.pending_grant += bytes - repaid;
        if ch.held == 0 {
            ch.grant_partial();
        }
        if let Some(f) = ch.take_grant(channel) {
            self.ctrl.push_back(f);
        }
        Ok(())
    }

    /// Closes after the channel's queued data has been sent. Refuses a pending peer open when
    /// called instead of [`Mux::accept`].
    pub fn close(&mut self, channel: u32) -> Result<(), MuxError> {
        if channel == CONTROL_CHANNEL {
            return Err(MuxError::BadChannelNumber(channel));
        }
        let ch = self
            .channels
            .get_mut(&channel)
            .ok_or(MuxError::UnknownChannel(channel))?;
        if ch.state == State::LocalClosed {
            return Err(MuxError::Closed(channel));
        }
        if matches!(ch.state, State::Opening | State::Accepting) {
            // DATA is only legal after OPEN_ACK, and closing now means there will be none.
            ch.outq.clear();
            ch.head_offset = 0;
            ch.queued = 0;
        }
        ch.state = State::LocalClosed;
        ch.partial = None;
        ch.partial_granted = 0;
        ch.outq.push_back(Outgoing::Close);
        let class = ch.options.class();
        Self::schedule(&mut self.rings, ch, channel, class);
        Ok(())
    }

    /// Queues GOAWAY with an L3 payload; no new channels are accepted afterwards.
    pub fn goaway(&mut self, payload: Bytes) -> Result<(), MuxError> {
        if payload.len() > MAX_PAYLOAD {
            return Err(FrameError::PayloadTooLarge(payload.len()).into());
        }
        self.local_goaway = true;
        self.ctrl
            .push_back(Frame::new(FrameType::Goaway, CONTROL_CHANNEL, payload));
        Ok(())
    }

    /// Feeds one received frame. An error means the peer broke the protocol; drop the
    /// connection.
    pub fn handle_frame(&mut self, frame: Frame, now_ms: u64) -> Result<(), MuxError> {
        self.last_recv_ms = Some(now_ms);
        match frame.ty {
            FrameType::Data => self.on_data(frame),
            FrameType::Open => self.on_open(frame),
            FrameType::OpenAck => {
                match self
                    .channels
                    .get_mut(&frame.channel)
                    .map(|c| (c.state, c.ack_due))
                {
                    Some((_, true)) => {
                        if let Some(ch) = self.channels.get_mut(&frame.channel) {
                            ch.ack_due = false;
                        }
                        self.events.push_back(MuxEvent::Accepted {
                            channel: frame.channel,
                        });
                    }
                    Some((State::Opening, _)) => {
                        if let Some(ch) = self.channels.get_mut(&frame.channel) {
                            ch.state = State::Open;
                        }
                        self.events.push_back(MuxEvent::Accepted {
                            channel: frame.channel,
                        });
                    }
                    // We closed before the ack arrived; our CLOSE is on its way.
                    Some((State::LocalClosed, _)) => {}
                    _ => return Err(MuxError::Protocol("unexpected OPEN_ACK")),
                }
                Ok(())
            }
            FrameType::Close => self.on_close(frame.channel),
            FrameType::Window => {
                let inc = window_increment(&frame)?;
                // Late WINDOW for a channel both sides already forgot is harmless.
                if let Some(ch) = self.channels.get_mut(&frame.channel) {
                    ch.send_credit += u64::from(inc);
                    // Partial-message grants can lift credit above the window by one message.
                    if ch.send_credit > u64::from(MAX_WINDOW) + MAX_MESSAGE as u64 {
                        return Err(MuxError::CreditViolation(frame.channel));
                    }
                }
                Ok(())
            }
            FrameType::Ping => {
                let nonce = ping_nonce(&frame)?;
                self.ctrl.push_back(ping_frame(FrameType::Pong, nonce));
                Ok(())
            }
            FrameType::Pong => {
                let nonce = ping_nonce(&frame)?;
                if let Some(pos) = self.probes.iter().position(|(n, _)| *n == nonce) {
                    // PONGs come back in order: older probes were lost only if the peer is
                    // broken; forget them.
                    let (_, sent_ms) = self
                        .probes
                        .drain(..=pos)
                        .next_back()
                        .unwrap_or((nonce, now_ms));
                    self.events.push_back(MuxEvent::ProbeAcked {
                        nonce,
                        millis: now_ms.saturating_sub(sent_ms),
                    });
                } else if let Some((sent_nonce, sent_ms)) = self.ping_outstanding
                    && sent_nonce == nonce
                {
                    self.ping_outstanding = None;
                    self.events.push_back(MuxEvent::Rtt {
                        millis: now_ms.saturating_sub(sent_ms),
                    });
                }
                Ok(())
            }
            FrameType::Goaway => {
                self.remote_goaway = true;
                self.events.push_back(MuxEvent::Goaway {
                    payload: frame.payload,
                });
                Ok(())
            }
        }
    }

    pub fn poll_event(&mut self) -> Option<MuxEvent> {
        self.events.pop_front()
    }

    /// Next frame to write, chosen by priority class (control > events > PTY > bulk) and
    /// round-robin within a class, among channels with credit. Pull one frame at a time and
    /// only when the transport can take it: frames already handed out cannot be overtaken, so
    /// buffering below the mux is what bounds an approval's delay.
    pub fn poll_transmit(&mut self) -> Option<Frame> {
        self.poll_transmit_below(Priority::Bulk)
    }

    /// Like [`Mux::poll_transmit`], but only connection frames and channels of class `max` or
    /// higher priority. A writer whose bytes in flight are at their bound still lets control
    /// traffic (calls, replies, secret frames) through while PTY and bulk wait.
    pub fn poll_transmit_below(&mut self, max: Priority) -> Option<Frame> {
        if let Some(f) = self.ctrl.pop_front() {
            return Some(f);
        }
        // Secret first on ties within the control class (M5-INTERFACES §1.3): a queued secret
        // channel (0) goes ahead of `tandem.control` whatever the arrival order.
        let control = &mut self.rings[Priority::Control as usize];
        if control.len() > 1
            && let Some(pos) = control.iter().position(|id| {
                self.channels
                    .get(id)
                    .is_some_and(|c| c.options.secret && !c.outq.is_empty())
            })
            && pos > 0
            && let Some(id) = control.remove(pos)
        {
            control.push_front(id);
        }
        for ring in self.rings.iter_mut().take(max as usize + 1) {
            for _ in 0..ring.len() {
                let Some(id) = ring.pop_front() else {
                    break;
                };
                let Some(ch) = self.channels.get_mut(&id) else {
                    continue;
                };
                if ch.outq.is_empty() {
                    ch.in_ring = false;
                    continue;
                }
                let frame = ch.next_frame(id);
                if ch.outq.is_empty() {
                    ch.in_ring = false;
                } else {
                    ring.push_back(id);
                }
                if frame.is_some() {
                    return frame;
                }
            }
        }
        None
    }

    /// Whether connection frames (OPEN, OPEN_ACK, WINDOW, PING, PONG, GOAWAY) are queued.
    pub fn has_ctrl(&self) -> bool {
        !self.ctrl.is_empty()
    }

    /// Sends a PING now as a drain probe for a pacing writer: the peer answers it only after
    /// reading everything sent before it. Up to [`MAX_PROBES`] may be in flight; each PONG
    /// surfaces as [`MuxEvent::ProbeAcked`] with the returned nonce.
    pub fn probe(&mut self, now_ms: u64) -> Option<u64> {
        if self.probes.len() >= MAX_PROBES || self.dead_reported {
            return None;
        }
        let nonce = self.next_nonce;
        self.next_nonce += 1;
        self.probes.push_back((nonce, now_ms));
        self.ctrl.push_back(ping_frame(FrameType::Ping, nonce));
        Some(nonce)
    }

    /// Drives PING and dead-peer detection; call at least once a second.
    pub fn on_tick(&mut self, now_ms: u64) {
        let last = *self.last_recv_ms.get_or_insert(now_ms);
        let idle = now_ms.saturating_sub(last);
        if idle >= self.dead_after_ms {
            if !self.dead_reported {
                self.dead_reported = true;
                self.events.push_back(MuxEvent::PeerDead);
            }
        } else if idle >= PING_INTERVAL_MS && self.ping_outstanding.is_none() {
            let nonce = self.next_nonce;
            self.next_nonce += 1;
            self.ping_outstanding = Some((nonce, now_ms));
            self.ctrl.push_back(ping_frame(FrameType::Ping, nonce));
        }
    }

    /// Plaintext bytes queued on `channel` and not yet handed to [`Mux::poll_transmit`].
    /// Producers use it to apply their own backpressure.
    pub fn queued_bytes(&self, channel: u32) -> Option<usize> {
        self.channels.get(&channel).map(|ch| ch.queued)
    }

    fn schedule(rings: &mut [VecDeque<u32>; 4], ch: &mut Channel, id: u32, class: Priority) {
        if !ch.in_ring {
            ch.in_ring = true;
            rings[class as usize].push_back(id);
        }
    }

    fn on_open(&mut self, frame: Frame) -> Result<(), MuxError> {
        let channel = frame.channel;
        // Client side: 1 can only come from a daemon speaking the plan (daemons allocate even
        // numbers); 2 is the plan's events channel only right behind it, else it is a pre-M5
        // daemon's first ordinary channel.
        let reserved = self.side == Side::Client
            && (channel == RESERVED_CONTROL
                || (channel == RESERVED_EVENTS && self.is_plan_channel(RESERVED_CONTROL)));
        if reserved {
            if self.channels.contains_key(&channel) || channel <= self.last_remote {
                return Err(MuxError::BadChannelNumber(channel));
            }
        } else if !self.side_of_peer().owns(channel)
            || channel <= self.last_remote
            || self.channels.contains_key(&channel)
        {
            return Err(MuxError::BadChannelNumber(channel));
        }
        self.last_remote = channel;
        let params = OpenParams::decode(frame.payload)?;
        check_window(params.initial_window)?;
        let options = ChannelOptions {
            priority: params.priority,
            secret: params.secret,
            initial_window: params.initial_window,
        };
        if reserved && !self.local_goaway {
            // Pre-accepted: the daemon may already be sending on it.
            let mut ch = Channel::new(options.clone(), State::Open);
            ch.reserved = true;
            self.channels.insert(channel, ch);
            self.ctrl
                .push_back(Frame::new(FrameType::OpenAck, channel, Bytes::new()));
            self.events.push_back(MuxEvent::Opened {
                channel,
                options,
                label: params.label,
            });
            return Ok(());
        }
        if self.local_goaway {
            // Refuse without involving the application; the peer's CLOSE reply clears it.
            let mut ch = Channel::new(options, State::LocalClosed);
            ch.close_sent = true;
            self.channels.insert(channel, ch);
            self.ctrl
                .push_back(Frame::new(FrameType::Close, channel, Bytes::new()));
            return Ok(());
        }
        self.channels
            .insert(channel, Channel::new(options.clone(), State::Accepting));
        self.events.push_back(MuxEvent::Opened {
            channel,
            options,
            label: params.label,
        });
        Ok(())
    }

    fn on_data(&mut self, frame: Frame) -> Result<(), MuxError> {
        let channel = frame.channel;
        let ch = self
            .channels
            .get_mut(&channel)
            .ok_or(MuxError::UnknownChannel(channel))?;
        let compressed = frame.flags.contains(Flags::COMPRESSED);
        if compressed && ch.options.secret {
            return Err(MuxError::SecretCompressed(channel));
        }
        match ch.state {
            State::Open => {}
            // We already closed; the peer had not seen our CLOSE when it sent this.
            State::LocalClosed => return Ok(()),
            State::Opening | State::Accepting => {
                return Err(MuxError::Protocol("DATA before OPEN_ACK"));
            }
        }
        let len = frame.payload.len() as u64;
        if len > ch.recv_credit {
            return Err(MuxError::CreditViolation(channel));
        }
        ch.recv_credit -= len;
        let fin = frame.flags.contains(Flags::FIN);
        let (payload, compressed) = match (ch.partial.take(), fin) {
            // Single-frame message: hand the received buffer through without copying.
            (None, true) => (frame.payload, compressed),
            (partial, fin) => {
                let (mut buf, c) = partial.unwrap_or_else(|| (BytesMut::new(), false));
                if buf.len() + frame.payload.len() > MAX_MESSAGE {
                    return Err(MuxError::MessageTooLarge(buf.len() + frame.payload.len()));
                }
                buf.extend_from_slice(&frame.payload);
                if !fin {
                    ch.partial = Some((buf, c || compressed));
                    if ch.held == 0 {
                        ch.grant_partial();
                    }
                    if let Some(f) = ch.take_grant(channel) {
                        self.ctrl.push_back(f);
                    }
                    return Ok(());
                }
                ch.debt += std::mem::take(&mut ch.partial_granted);
                (buf.freeze(), c || compressed)
            }
        };
        ch.held += payload.len() as u64;
        self.events.push_back(MuxEvent::Message {
            channel,
            payload,
            compressed,
        });
        Ok(())
    }

    fn on_close(&mut self, channel: u32) -> Result<(), MuxError> {
        if channel == CONTROL_CHANNEL {
            return Err(MuxError::BadChannelNumber(channel));
        }
        let Some(ch) = self.channels.remove(&channel) else {
            return Ok(());
        };
        if !ch.close_sent {
            // Unsent data is dropped: the peer will not read it.
            self.ctrl
                .push_back(Frame::new(FrameType::Close, channel, Bytes::new()));
        }
        if ch.state != State::LocalClosed {
            self.events.push_back(MuxEvent::Closed { channel });
        }
        Ok(())
    }

    fn side_of_peer(&self) -> Side {
        match self.side {
            Side::Client => Side::Daemon,
            Side::Daemon => Side::Client,
        }
    }
}

fn check_window(window: u32) -> Result<(), MuxError> {
    if window == 0 || window > MAX_WINDOW {
        return Err(MuxError::Protocol("initial window outside 1..=16 MiB"));
    }
    Ok(())
}
