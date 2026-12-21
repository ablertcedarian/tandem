//! Streaming zstd, one context per connection per direction (SPEC §3). Each frame is flushed so
//! the receiver can decode it immediately, while the window carries over between frames: small
//! delta frames compress against everything sent before, which per-frame compression cannot do.
//! Frames on the secret class bypass these contexts entirely (compression oracles).

use std::io;

use zstd::stream::raw::{CParameter, DParameter, Decoder, Encoder, InBuffer, Operation, OutBuffer};

pub const DEFAULT_LEVEL: i32 = 3;
/// Encoder window: 256 KiB. Level 3's default (2 MiB for an unknown-size stream) would cost two
/// such windows per connection on each end; a thread stream's repeats (ids, envelopes, recent
/// text) sit well within 256 KiB.
pub const WINDOW_LOG: u32 = 18;
/// Largest window a decoder accepts (1 MiB), so a peer cannot make us allocate more.
pub const MAX_WINDOW_LOG: u32 = 20;
const SCRATCH: usize = 16 * 1024;

pub struct ZstdEncoder {
    ctx: Encoder<'static>,
}

impl std::fmt::Debug for ZstdEncoder {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ZstdEncoder").finish_non_exhaustive()
    }
}

impl ZstdEncoder {
    pub fn new(level: i32) -> io::Result<Self> {
        let mut ctx = Encoder::new(level)?;
        ctx.set_parameter(CParameter::WindowLog(WINDOW_LOG))?;
        ctx.set_parameter(CParameter::ChecksumFlag(false))?;
        Ok(Self { ctx })
    }

    /// Appends the compressed, flushed form of `input` to `out`.
    pub fn compress(&mut self, input: &[u8], out: &mut Vec<u8>) -> io::Result<()> {
        let mut scratch = [0u8; SCRATCH];
        let mut inb = InBuffer::around(input);
        while inb.pos() < input.len() {
            let mut ob = OutBuffer::around(&mut scratch[..]);
            self.ctx.run(&mut inb, &mut ob)?;
            out.extend_from_slice(ob.as_slice());
        }
        loop {
            let mut ob = OutBuffer::around(&mut scratch[..]);
            let remaining = self.ctx.flush(&mut ob)?;
            out.extend_from_slice(ob.as_slice());
            if remaining == 0 {
                return Ok(());
            }
        }
    }
}

pub struct ZstdDecoder {
    ctx: Decoder<'static>,
}

impl std::fmt::Debug for ZstdDecoder {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ZstdDecoder").finish_non_exhaustive()
    }
}

impl ZstdDecoder {
    pub fn new() -> io::Result<Self> {
        let mut ctx = Decoder::new()?;
        ctx.set_parameter(DParameter::WindowLogMax(MAX_WINDOW_LOG))?;
        Ok(Self { ctx })
    }

    /// Appends the decompressed form of one flushed frame to `out`. Fails once the output would
    /// exceed `limit` bytes, so a hostile peer cannot inflate a 16 KiB frame into gigabytes.
    pub fn decompress(&mut self, input: &[u8], out: &mut Vec<u8>, limit: usize) -> io::Result<()> {
        let start = out.len();
        let mut scratch = [0u8; SCRATCH];
        let mut inb = InBuffer::around(input);
        loop {
            let mut ob = OutBuffer::around(&mut scratch[..]);
            self.ctx.run(&mut inb, &mut ob)?;
            let produced = ob.pos();
            if out.len() - start + produced > limit {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "decompressed frame over limit",
                ));
            }
            out.extend_from_slice(&scratch[..produced]);
            // Done when all input is consumed and the decoder had room to spare (nothing buffered).
            if inb.pos() == input.len() && produced < SCRATCH {
                return Ok(());
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn context_carries_across_frames() {
        let mut enc = ZstdEncoder::new(DEFAULT_LEVEL).unwrap();
        let mut dec = ZstdDecoder::new().unwrap();
        let frame = br#"{"type":"delta","thread_id":"01KBGR4F01E40R2081040G2081","item_id":"01KBGR4F02E81040G2081040G2","offset":1200,"text":"hello"}"#;
        let mut sizes = Vec::new();
        for _ in 0..3 {
            let mut c = Vec::new();
            enc.compress(frame, &mut c).unwrap();
            sizes.push(c.len());
            let mut d = Vec::new();
            dec.decompress(&c, &mut d, 1 << 20).unwrap();
            assert_eq!(&d[..], &frame[..]);
        }
        // A repeat of a frame already in the window costs a few bytes, not the whole frame.
        assert!(sizes[1] * 4 < sizes[0], "sizes {sizes:?}");
    }

    #[test]
    fn large_frames_and_output_limit() {
        let mut enc = ZstdEncoder::new(DEFAULT_LEVEL).unwrap();
        let mut dec = ZstdDecoder::new().unwrap();
        let big = vec![b'a'; 200_000];
        let mut c = Vec::new();
        enc.compress(&big, &mut c).unwrap();
        let mut d = Vec::new();
        dec.decompress(&c, &mut d, big.len()).unwrap();
        assert_eq!(d, big);

        let mut c2 = Vec::new();
        enc.compress(&big, &mut c2).unwrap();
        let err = dec.decompress(&c2, &mut Vec::new(), 1000).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::InvalidData);
    }
}
