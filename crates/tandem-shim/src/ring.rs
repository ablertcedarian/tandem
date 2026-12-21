//! Replay buffer: the last `cap` bytes of the child's stdout, addressed by absolute offset.

use std::collections::VecDeque;

#[derive(Debug)]
pub struct Ring {
    cap: usize,
    buf: VecDeque<u8>,
    /// Absolute offset of `buf[0]`.
    start: u64,
}

impl Ring {
    pub fn new(cap: usize) -> Self {
        Self {
            cap: cap.max(1),
            buf: VecDeque::new(),
            start: 0,
        }
    }

    pub fn start(&self) -> u64 {
        self.start
    }

    pub fn end(&self) -> u64 {
        self.start + self.buf.len() as u64
    }

    /// Appends and returns the offset of the first appended byte.
    pub fn push(&mut self, data: &[u8]) -> u64 {
        let at = self.end();
        self.buf.extend(data);
        let excess = self.buf.len().saturating_sub(self.cap);
        if excess > 0 {
            self.buf.drain(..excess);
            self.start += excess as u64;
        }
        at
    }

    /// Bytes from `from` (clamped into the buffer) to the end, in chunks of `chunk`.
    pub fn chunks_from(&self, from: u64, chunk: usize) -> Vec<(u64, Vec<u8>)> {
        let from = from.clamp(self.start, self.end());
        let skip = (from - self.start) as usize;
        let mut out = Vec::new();
        let mut offset = from;
        let mut cur = Vec::with_capacity(chunk.min(self.buf.len() - skip));
        for b in self.buf.iter().skip(skip) {
            cur.push(*b);
            if cur.len() == chunk {
                let n = cur.len() as u64;
                out.push((offset, std::mem::take(&mut cur)));
                offset += n;
            }
        }
        if !cur.is_empty() {
            out.push((offset, cur));
        }
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn keeps_last_cap_bytes_with_offsets() {
        let mut r = Ring::new(8);
        assert_eq!(r.push(b"abcd"), 0);
        assert_eq!(r.push(b"efghij"), 4);
        assert_eq!((r.start(), r.end()), (2, 10));
        assert_eq!(
            r.chunks_from(0, 3),
            vec![
                (2, b"cde".to_vec()),
                (5, b"fgh".to_vec()),
                (8, b"ij".to_vec())
            ]
        );
        assert_eq!(r.chunks_from(9, 64), vec![(9, b"j".to_vec())]);
        assert!(r.chunks_from(10, 64).is_empty());
        assert!(r.chunks_from(99, 64).is_empty());
    }
}
