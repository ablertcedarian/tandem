//! L2 frame codec (SPEC §3): `u32 len | u8 type | u8 flags | varint channel | payload`.
//!
//! `len` is big-endian and counts every byte after itself. Payloads are at most
//! [`MAX_PAYLOAD`]; larger messages are split into DATA frames and the last carries
//! [`Flags::FIN`]. The 16 KiB cap keeps a frame inside one Noise message with headroom and bounds
//! how long a bulk frame can delay an approval behind it.

use bytes::{Buf, BufMut, Bytes, BytesMut};

pub const MAX_PAYLOAD: usize = 16 * 1024;
/// Longest varint for a u32.
const MAX_VARINT: usize = 5;
/// Largest legal `len` value: type + flags + channel varint + payload.
pub const MAX_FRAME_BODY: usize = 2 + MAX_VARINT + MAX_PAYLOAD;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[repr(u8)]
pub enum FrameType {
    Data = 0,
    Open = 1,
    OpenAck = 2,
    Close = 3,
    Window = 4,
    Ping = 5,
    Pong = 6,
    Goaway = 7,
}

impl TryFrom<u8> for FrameType {
    type Error = FrameError;
    fn try_from(v: u8) -> Result<Self, FrameError> {
        Ok(match v {
            0 => Self::Data,
            1 => Self::Open,
            2 => Self::OpenAck,
            3 => Self::Close,
            4 => Self::Window,
            5 => Self::Ping,
            6 => Self::Pong,
            7 => Self::Goaway,
            t => return Err(FrameError::UnknownType(t)),
        })
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub struct Flags(pub u8);

impl Flags {
    /// Last fragment of a message.
    pub const FIN: Self = Self(0x01);
    /// Payload went through the connection's streaming zstd context.
    pub const COMPRESSED: Self = Self(0x02);

    pub fn contains(self, other: Self) -> bool {
        self.0 & other.0 == other.0
    }

    pub fn with(self, other: Self) -> Self {
        Self(self.0 | other.0)
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Frame {
    pub ty: FrameType,
    pub flags: Flags,
    pub channel: u32,
    pub payload: Bytes,
}

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum FrameError {
    #[error("unknown frame type {0}")]
    UnknownType(u8),
    #[error("payload of {0} bytes exceeds the {MAX_PAYLOAD}-byte frame limit")]
    PayloadTooLarge(usize),
    #[error("frame length {0} is outside 3..={MAX_FRAME_BODY}")]
    BadLength(usize),
    #[error("malformed channel varint")]
    BadVarint,
    #[error("malformed {0:?} payload")]
    BadPayload(FrameType),
}

impl Frame {
    pub fn new(ty: FrameType, channel: u32, payload: impl Into<Bytes>) -> Self {
        Self {
            ty,
            flags: Flags::default(),
            channel,
            payload: payload.into(),
        }
    }

    pub fn encoded_len(&self) -> usize {
        4 + 2 + varint_len(self.channel) + self.payload.len()
    }

    pub fn encode(&self, dst: &mut BytesMut) -> Result<(), FrameError> {
        if self.payload.len() > MAX_PAYLOAD {
            return Err(FrameError::PayloadTooLarge(self.payload.len()));
        }
        let body = 2 + varint_len(self.channel) + self.payload.len();
        dst.reserve(4 + body);
        dst.put_u32(body as u32);
        dst.put_u8(self.ty as u8);
        dst.put_u8(self.flags.0);
        put_varint(dst, self.channel);
        dst.put_slice(&self.payload);
        Ok(())
    }

    /// Takes one frame off the front of `src`, or returns `Ok(None)` if more bytes are needed.
    /// A length outside the legal range is an error rather than a wait, so a corrupt or hostile
    /// stream cannot make the reader buffer unbounded data.
    pub fn decode(src: &mut BytesMut) -> Result<Option<Self>, FrameError> {
        if src.len() < 4 {
            return Ok(None);
        }
        let body = u32::from_be_bytes([src[0], src[1], src[2], src[3]]) as usize;
        if !(3..=MAX_FRAME_BODY).contains(&body) {
            return Err(FrameError::BadLength(body));
        }
        if src.len() < 4 + body {
            src.reserve(4 + body - src.len());
            return Ok(None);
        }
        src.advance(4);
        let mut frame = src.split_to(body);
        let ty = FrameType::try_from(frame.get_u8())?;
        let flags = Flags(frame.get_u8());
        let channel = get_varint(&mut frame)?;
        if frame.len() > MAX_PAYLOAD {
            return Err(FrameError::PayloadTooLarge(frame.len()));
        }
        Ok(Some(Self {
            ty,
            flags,
            channel,
            payload: frame.freeze(),
        }))
    }
}

pub fn varint_len(mut v: u32) -> usize {
    let mut n = 1;
    while v >= 0x80 {
        v >>= 7;
        n += 1;
    }
    n
}

pub fn put_varint(dst: &mut impl BufMut, mut v: u32) {
    while v >= 0x80 {
        dst.put_u8((v as u8) | 0x80);
        v >>= 7;
    }
    dst.put_u8(v as u8);
}

/// LEB128 u32; rejects truncation, overlong encodings and overflow.
pub fn get_varint(src: &mut impl Buf) -> Result<u32, FrameError> {
    let mut v: u32 = 0;
    for i in 0..MAX_VARINT {
        if !src.has_remaining() {
            return Err(FrameError::BadVarint);
        }
        let b = src.get_u8();
        if i == MAX_VARINT - 1 && b > 0x0f {
            return Err(FrameError::BadVarint);
        }
        v |= u32::from(b & 0x7f) << (7 * i);
        if b & 0x80 == 0 {
            if i > 0 && b == 0 {
                return Err(FrameError::BadVarint);
            }
            return Ok(v);
        }
    }
    Err(FrameError::BadVarint)
}

/// Scheduler class: lower sends first. Secret channels ride the control class and are never
/// compressed.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
#[repr(u8)]
pub enum Priority {
    Control = 0,
    /// Approvals and thread events.
    Events = 1,
    Pty = 2,
    Bulk = 3,
}

impl TryFrom<u8> for Priority {
    type Error = FrameError;
    fn try_from(v: u8) -> Result<Self, FrameError> {
        Ok(match v {
            0 => Self::Control,
            1 => Self::Events,
            2 => Self::Pty,
            3 => Self::Bulk,
            _ => return Err(FrameError::BadPayload(FrameType::Open)),
        })
    }
}

/// OPEN payload: `u8 priority | u8 flags | u32 initial_window | label`. The label is an L3
/// payload saying what the channel carries (thread stream, PTY `ChannelId`, forward, upload).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OpenParams {
    pub priority: Priority,
    /// Exclude from compression (auth, invites, secrets, OAuth material).
    pub secret: bool,
    pub initial_window: u32,
    pub label: Bytes,
}

impl OpenParams {
    const SECRET: u8 = 0x01;

    pub fn encode(&self) -> Bytes {
        let mut b = BytesMut::with_capacity(6 + self.label.len());
        b.put_u8(self.priority as u8);
        b.put_u8(if self.secret { Self::SECRET } else { 0 });
        b.put_u32(self.initial_window);
        b.put_slice(&self.label);
        b.freeze()
    }

    pub fn decode(mut p: Bytes) -> Result<Self, FrameError> {
        if p.len() < 6 {
            return Err(FrameError::BadPayload(FrameType::Open));
        }
        let priority = Priority::try_from(p.get_u8())?;
        let secret = p.get_u8() & Self::SECRET != 0;
        let initial_window = p.get_u32();
        Ok(Self {
            priority,
            secret,
            initial_window,
            label: p,
        })
    }
}

/// WINDOW payload: big-endian u32 credit increment in bytes.
pub fn window_frame(channel: u32, increment: u32) -> Frame {
    Frame::new(
        FrameType::Window,
        channel,
        Bytes::copy_from_slice(&increment.to_be_bytes()),
    )
}

pub fn window_increment(f: &Frame) -> Result<u32, FrameError> {
    <[u8; 4]>::try_from(&f.payload[..])
        .map(u32::from_be_bytes)
        .map_err(|_| FrameError::BadPayload(FrameType::Window))
}

/// PING/PONG payload: an opaque u64 nonce echoed back, used for RTT measurement.
pub fn ping_frame(ty: FrameType, nonce: u64) -> Frame {
    Frame::new(ty, 0, Bytes::copy_from_slice(&nonce.to_be_bytes()))
}

pub fn ping_nonce(f: &Frame) -> Result<u64, FrameError> {
    <[u8; 8]>::try_from(&f.payload[..])
        .map(u64::from_be_bytes)
        .map_err(|_| FrameError::BadPayload(f.ty))
}

#[cfg(test)]
mod tests {
    use super::*;
    use proptest::prelude::*;

    #[test]
    fn layout_is_exact() {
        let mut f = Frame::new(FrameType::Data, 300, &b"hi"[..]);
        f.flags = Flags::FIN;
        let mut buf = BytesMut::new();
        f.encode(&mut buf).unwrap();
        // len=6 (type, flags, 2-byte varint 300, 2 payload bytes)
        assert_eq!(&buf[..], &[0, 0, 0, 6, 0, 1, 0xac, 0x02, b'h', b'i']);
        assert_eq!(f.encoded_len(), buf.len());
    }

    #[test]
    fn partial_input_waits_and_oversize_is_rejected() {
        let mut buf = BytesMut::new();
        Frame::new(FrameType::Ping, 0, vec![0u8; 8])
            .encode(&mut buf)
            .unwrap();
        let mut half = buf.split_to(5);
        assert_eq!(Frame::decode(&mut half).unwrap(), None);
        let mut huge = BytesMut::from(&(MAX_FRAME_BODY as u32 + 1).to_be_bytes()[..]);
        assert_eq!(
            Frame::decode(&mut huge),
            Err(FrameError::BadLength(MAX_FRAME_BODY + 1))
        );
        let big = Frame::new(FrameType::Data, 1, vec![0u8; MAX_PAYLOAD + 1]);
        assert_eq!(
            big.encode(&mut BytesMut::new()),
            Err(FrameError::PayloadTooLarge(MAX_PAYLOAD + 1))
        );
    }

    #[test]
    fn varint_rejects_overlong_and_overflow() {
        assert_eq!(
            get_varint(&mut &[0x80, 0x00][..]),
            Err(FrameError::BadVarint)
        );
        assert_eq!(
            get_varint(&mut &[0xff, 0xff, 0xff, 0xff, 0x1f][..]),
            Err(FrameError::BadVarint)
        );
        assert_eq!(
            get_varint(&mut &[0xff, 0xff, 0xff, 0xff, 0x0f][..]),
            Ok(u32::MAX)
        );
        assert_eq!(get_varint(&mut &[0x80][..]), Err(FrameError::BadVarint));
    }

    #[test]
    fn control_payloads_round_trip() {
        let open = OpenParams {
            priority: Priority::Pty,
            secret: true,
            initial_window: 256 * 1024,
            label: Bytes::from_static(b"\x00{}"),
        };
        assert_eq!(OpenParams::decode(open.encode()).unwrap(), open);
        assert_eq!(window_increment(&window_frame(3, 65536)).unwrap(), 65536);
        assert_eq!(ping_nonce(&ping_frame(FrameType::Pong, 42)).unwrap(), 42);
        assert!(OpenParams::decode(Bytes::from_static(&[9, 0, 0, 0, 0, 0])).is_err());
    }

    proptest! {
        #[test]
        fn frames_round_trip_back_to_back(
            frames in proptest::collection::vec(
                (0u8..8, any::<u8>(), any::<u32>(), proptest::collection::vec(any::<u8>(), 0..2048)),
                1..8,
            )
        ) {
            let frames: Vec<Frame> = frames
                .into_iter()
                .map(|(t, fl, ch, p)| Frame {
                    ty: FrameType::try_from(t).unwrap(),
                    flags: Flags(fl),
                    channel: ch,
                    payload: p.into(),
                })
                .collect();
            let mut buf = BytesMut::new();
            for f in &frames {
                f.encode(&mut buf).unwrap();
            }
            let mut out = Vec::new();
            while let Some(f) = Frame::decode(&mut buf).unwrap() {
                out.push(f);
            }
            prop_assert!(buf.is_empty());
            prop_assert_eq!(out, frames);
        }
    }
}
