//! Mux frames on a byte stream, with the connection's streaming zstd contexts (SPEC §3).
//!
//! Compression happens here, per frame and in wire order, because that is the only order both
//! ends agree on: the mux scheduler interleaves channels, so compressing messages before they
//! are scheduled would feed the receiver's context out of order. The mux marks compressible
//! frames with [`Flags::COMPRESSED`] and never marks secret channels; this layer compresses
//! exactly the marked frames, so secret payloads never touch a shared context.
//!
//! Both halves are cancel-safe: all progress lives in their buffers, so `read_frame` and
//! `flush` can sit in a `select!` next to timers and outbound work.

use std::io;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use bytes::{Buf, BytesMut};
use tandem_mux::{Flags, Frame, MAX_PAYLOAD};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};

use crate::WireError;
use crate::zstd_ctx::{DEFAULT_LEVEL, ZstdDecoder, ZstdEncoder};

/// Bytes [`FrameWriter::feed`] callers should let accumulate before flushing. Small enough that
/// an approval queued now waits behind at most this much already-encoded data.
pub const WRITE_HIGH_WATER: usize = 64 * 1024;

#[derive(Debug)]
pub struct FrameReader<R> {
    inner: R,
    buf: BytesMut,
    /// Created on the first COMPRESSED frame (most connections never negotiate zstd).
    zstd: Option<ZstdDecoder>,
    /// Whether COMPRESSED frames are accepted; see [`FrameReader::compression_gate`].
    allow: Arc<AtomicBool>,
    scratch: Vec<u8>,
}

impl<R: AsyncRead + Unpin> FrameReader<R> {
    /// `compression` is the negotiated cap: without it a COMPRESSED frame is a protocol error.
    /// The cap is usually agreed after the reader started (in `Hello`/`Welcome`); open it
    /// later through [`FrameReader::compression_gate`].
    pub fn new(inner: R, compression: bool) -> io::Result<Self> {
        Ok(Self {
            inner,
            buf: BytesMut::with_capacity(32 * 1024),
            zstd: None,
            allow: Arc::new(AtomicBool::new(compression)),
            scratch: Vec::new(),
        })
    }

    /// A handle that opens (or closes) this reader to COMPRESSED frames from another task: the
    /// reader usually runs in its own task while the connection loop negotiates. The daemon
    /// opens it before it sends a `Welcome` that agrees to `zstd` (the client compresses only
    /// after reading that `Welcome`); a client opens it before sending a `Hello` that offers it.
    pub fn compression_gate(&self) -> Arc<AtomicBool> {
        self.allow.clone()
    }

    /// Next frame with its payload decompressed (the COMPRESSED flag is kept so the mux can
    /// enforce the secret-channel rule). `Ok(None)` is a clean end of stream.
    pub async fn read_frame(&mut self) -> Result<Option<Frame>, WireError> {
        loop {
            if let Some(mut frame) = Frame::decode(&mut self.buf)? {
                if frame.flags.contains(Flags::COMPRESSED) {
                    if !self.allow.load(Ordering::Acquire) {
                        return Err(io::Error::new(
                            io::ErrorKind::InvalidData,
                            "compression not negotiated",
                        )
                        .into());
                    }
                    if self.zstd.is_none() {
                        self.zstd = Some(ZstdDecoder::new()?);
                    }
                    let zstd = self.zstd.as_mut().expect("just created");
                    self.scratch.clear();
                    // The sender compressed at most MAX_PAYLOAD plaintext bytes.
                    zstd.decompress(&frame.payload, &mut self.scratch, MAX_PAYLOAD)?;
                    frame.payload = self.scratch.as_slice().to_vec().into();
                }
                return Ok(Some(frame));
            }
            self.buf.reserve(16 * 1024);
            if self.inner.read_buf(&mut self.buf).await? == 0 {
                return if self.buf.is_empty() {
                    Ok(None)
                } else {
                    Err(io::Error::from(io::ErrorKind::UnexpectedEof).into())
                };
            }
        }
    }

    pub fn into_inner(self) -> R {
        self.inner
    }
}

#[derive(Debug)]
pub struct FrameWriter<W> {
    inner: W,
    buf: BytesMut,
    zstd: Option<ZstdEncoder>,
    scratch: Vec<u8>,
    /// Bytes encoded so far (what goes on the wire, after compression).
    encoded: u64,
    /// Bytes handed to the transport so far.
    written: u64,
    /// Plaintext payload bytes of COMPRESSED frames, and what they became (wire-size stats).
    plain_in: u64,
    compressed_out: u64,
}

impl<W: AsyncWrite + Unpin> FrameWriter<W> {
    /// Without `compression` frames go out plain and lose their COMPRESSED mark.
    pub fn new(inner: W, compression: bool) -> io::Result<Self> {
        Ok(Self {
            inner,
            buf: BytesMut::with_capacity(WRITE_HIGH_WATER + MAX_PAYLOAD),
            zstd: compression
                .then(|| ZstdEncoder::new(DEFAULT_LEVEL))
                .transpose()?,
            scratch: Vec::new(),
            encoded: 0,
            written: 0,
            plain_in: 0,
            compressed_out: 0,
        })
    }

    /// Starts compressing COMPRESSED-marked frames from the next [`FrameWriter::feed`] on (the
    /// `zstd` cap is agreed in the handshake, after the writer exists). Idempotent.
    pub fn enable_compression(&mut self) -> io::Result<()> {
        if self.zstd.is_none() {
            self.zstd = Some(ZstdEncoder::new(DEFAULT_LEVEL)?);
        }
        Ok(())
    }

    pub fn compressing(&self) -> bool {
        self.zstd.is_some()
    }

    /// Total bytes encoded (on-the-wire size, compression included).
    pub fn encoded_total(&self) -> u64 {
        self.encoded
    }

    /// Total bytes handed to the transport.
    pub fn written_total(&self) -> u64 {
        self.written
    }

    /// `(plaintext, compressed)` payload bytes of every compressed frame so far.
    pub fn compression_totals(&self) -> (u64, u64) {
        (self.plain_in, self.compressed_out)
    }

    /// Encodes `frame` into the write buffer. Frames are compressed here, so the order of
    /// `feed` calls is the order the peer's context sees.
    pub fn feed(&mut self, mut frame: Frame) -> Result<(), WireError> {
        if frame.flags.contains(Flags::COMPRESSED) {
            match self.zstd.as_mut() {
                Some(zstd) => {
                    self.scratch.clear();
                    zstd.compress(&frame.payload, &mut self.scratch)?;
                    self.plain_in += frame.payload.len() as u64;
                    self.compressed_out += self.scratch.len() as u64;
                    // The mux caps compressible plaintext well below MAX_PAYLOAD, so this
                    // only trips if a caller bypassed it; encode reports PayloadTooLarge.
                    frame.payload = self.scratch.as_slice().to_vec().into();
                }
                None => frame.flags = Flags(frame.flags.0 & !Flags::COMPRESSED.0),
            }
        }
        let before = self.buf.len();
        frame.encode(&mut self.buf)?;
        self.encoded += (self.buf.len() - before) as u64;
        Ok(())
    }

    /// Bytes encoded but not yet written.
    pub fn buffered(&self) -> usize {
        self.buf.len()
    }

    /// Writes everything buffered and flushes the transport.
    pub async fn flush(&mut self) -> Result<(), WireError> {
        while self.buf.has_remaining() {
            let n = self.inner.write_buf(&mut self.buf).await?;
            if n == 0 {
                return Err(io::Error::from(io::ErrorKind::WriteZero).into());
            }
            self.written += n as u64;
        }
        self.inner.flush().await?;
        Ok(())
    }

    pub async fn send(&mut self, frame: Frame) -> Result<(), WireError> {
        self.feed(frame)?;
        self.flush().await
    }

    pub async fn shutdown(&mut self) -> Result<(), WireError> {
        self.flush().await?;
        self.inner.shutdown().await?;
        Ok(())
    }

    pub fn into_inner(self) -> W {
        self.inner
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use bytes::Bytes;
    use proptest::prelude::*;
    use tandem_mux::FrameType;
    use tandem_mux::mux::MAX_COMPRESSIBLE_CHUNK;

    fn compressible(channel: u32, payload: Vec<u8>) -> Frame {
        let mut f = Frame::new(FrameType::Data, channel, payload);
        f.flags = Flags::FIN.with(Flags::COMPRESSED);
        f
    }

    #[tokio::test]
    async fn compresses_marked_frames_in_wire_order() {
        let (a, b) = tokio::io::duplex(1 << 20);
        let mut w = FrameWriter::new(a, true).unwrap();
        let mut r = FrameReader::new(b, true).unwrap();
        let event =
            br#"{"type":"event","thread_id":"01KBGR4F01E40R2081040G2081","seq":1}"#.to_vec();
        let secret = Frame::new(FrameType::Data, 0, &b"token=hunter2"[..]);
        w.feed(compressible(3, event.clone())).unwrap();
        let first = w.buffered();
        w.feed(secret.clone()).unwrap();
        w.feed(compressible(5, event.clone())).unwrap();
        // The repeat compresses against the first copy despite a different channel in between.
        let third = w.buffered() - first - secret.encoded_len();
        assert!(third * 3 < first, "{third} vs {first}");
        w.flush().await.unwrap();
        drop(w);

        let f1 = r.read_frame().await.unwrap().unwrap();
        assert_eq!((f1.channel, &f1.payload[..]), (3, &event[..]));
        assert!(f1.flags.contains(Flags::COMPRESSED));
        // The secret frame went through verbatim: its plaintext is on the wire.
        assert_eq!(r.read_frame().await.unwrap().unwrap(), secret);
        let f3 = r.read_frame().await.unwrap().unwrap();
        assert_eq!(&f3.payload[..], &event[..]);
        assert_eq!(r.read_frame().await.unwrap(), None);
    }

    #[tokio::test]
    async fn uncompressed_connection_strips_and_rejects_the_flag() {
        let (a, b) = tokio::io::duplex(1 << 16);
        let mut w = FrameWriter::new(a, false).unwrap();
        w.send(compressible(3, b"plain".to_vec())).await.unwrap();
        let mut r = FrameReader::new(b, false).unwrap();
        let f = r.read_frame().await.unwrap().unwrap();
        assert!(!f.flags.contains(Flags::COMPRESSED));
        assert_eq!(&f.payload[..], b"plain");

        // A peer that compresses anyway is refused.
        let (a, b) = tokio::io::duplex(1 << 16);
        FrameWriter::new(a, true)
            .unwrap()
            .send(compressible(3, b"x".to_vec()))
            .await
            .unwrap();
        let err = FrameReader::new(b, false)
            .unwrap()
            .read_frame()
            .await
            .unwrap_err();
        assert!(matches!(err, WireError::Io(e) if e.kind() == io::ErrorKind::InvalidData));
    }

    #[tokio::test]
    async fn truncated_stream_is_an_error() {
        let (mut a, b) = tokio::io::duplex(1 << 16);
        let mut buf = BytesMut::new();
        Frame::new(FrameType::Data, 1, Bytes::from_static(b"hello"))
            .encode(&mut buf)
            .unwrap();
        a.write_all(&buf[..buf.len() - 1]).await.unwrap();
        drop(a);
        let err = FrameReader::new(b, false)
            .unwrap()
            .read_frame()
            .await
            .unwrap_err();
        assert!(matches!(err, WireError::Io(e) if e.kind() == io::ErrorKind::UnexpectedEof));
    }

    /// The `zstd` cap is agreed after both halves exist: the writer starts compressing and the
    /// reader starts accepting mid-stream, in the order the handshake guarantees.
    #[tokio::test]
    async fn compression_starts_mid_stream() {
        let (a, b) = tokio::io::duplex(1 << 20);
        let mut w = FrameWriter::new(a, false).unwrap();
        let mut r = FrameReader::new(b, false).unwrap();
        let gate = r.compression_gate();
        // Before agreement a marked frame goes out plain.
        w.feed(compressible(1, b"hello hello hello".to_vec()))
            .unwrap();
        gate.store(true, Ordering::Release);
        w.enable_compression().unwrap();
        assert!(w.compressing());
        let big = b"{\"type\":\"delta\",\"text\":\"aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa\"}"
            .repeat(50);
        w.feed(compressible(2, big.clone())).unwrap();
        let (plain, packed) = w.compression_totals();
        assert_eq!(plain, big.len() as u64);
        assert!(packed * 5 < plain, "{packed} of {plain}");
        assert_eq!(w.encoded_total(), w.buffered() as u64);
        w.flush().await.unwrap();
        assert_eq!(w.written_total(), w.encoded_total());
        let f1 = r.read_frame().await.unwrap().unwrap();
        assert!(!f1.flags.contains(Flags::COMPRESSED));
        let f2 = r.read_frame().await.unwrap().unwrap();
        assert_eq!(&f2.payload[..], &big[..]);
    }

    proptest! {
        #![proptest_config(ProptestConfig::with_cases(256))]

        /// Arbitrary bytes (including frames claiming COMPRESSED with garbage zstd) never
        /// panic the reader: it yields frames, an error, or end of stream.
        #[test]
        fn garbage_never_panics(
            frames in proptest::collection::vec(
                (0u8..8, any::<u8>(), 0u32..4, proptest::collection::vec(any::<u8>(), 0..300)),
                0..6,
            ),
            tail in proptest::collection::vec(any::<u8>(), 0..64),
        ) {
            let rt = tokio::runtime::Builder::new_current_thread().build().unwrap();
            rt.block_on(async {
                let mut buf = BytesMut::new();
                for (t, fl, ch, p) in frames {
                    let mut f = Frame::new(FrameType::try_from(t).unwrap(), ch, p);
                    f.flags = Flags(fl);
                    f.encode(&mut buf).unwrap();
                }
                buf.extend_from_slice(&tail);
                let (mut a, b) = tokio::io::duplex(1 << 16);
                a.write_all(&buf).await.unwrap();
                drop(a);
                let mut r = FrameReader::new(b, true).unwrap();
                for _ in 0..16 {
                    match r.read_frame().await {
                        Ok(Some(f)) => prop_assert!(f.payload.len() <= MAX_PAYLOAD),
                        Ok(None) | Err(_) => break,
                    }
                }
                Ok(())
            })?;
        }

        /// Incompressible chunks at the mux's cap still fit one frame after zstd, and mixed
        /// streams round-trip through both contexts.
        #[test]
        fn worst_case_chunks_fit_and_round_trip(
            chunks in proptest::collection::vec(
                (any::<bool>(), proptest::collection::vec(any::<u8>(), 0..=MAX_COMPRESSIBLE_CHUNK)),
                1..6,
            )
        ) {
            let rt = tokio::runtime::Builder::new_current_thread().build().unwrap();
            rt.block_on(async {
                let (a, b) = tokio::io::duplex(1 << 20);
                let mut w = FrameWriter::new(a, true).unwrap();
                let mut r = FrameReader::new(b, true).unwrap();
                let frames: Vec<Frame> = chunks
                    .into_iter()
                    .enumerate()
                    .map(|(i, (c, p))| {
                        if c { compressible(i as u32, p) } else { Frame::new(FrameType::Data, i as u32, p) }
                    })
                    .collect();
                for f in &frames {
                    w.feed(f.clone()).unwrap();
                }
                w.flush().await.unwrap();
                for f in &frames {
                    prop_assert_eq!(&r.read_frame().await.unwrap().unwrap(), f);
                }
                Ok(())
            })?;
        }
    }
}
