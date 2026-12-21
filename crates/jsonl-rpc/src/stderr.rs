//! Bounded tail of a child's stderr (R3 §1.1: stderr is diagnostic only; keep an 8 KiB tail and
//! pull an "error line" out of it for crash reports, after T3
//! `packages/effect-codex-app-server/src/_internal/stdio.ts:57-110`).

use std::collections::VecDeque;
use std::sync::Arc;

use parking_lot::Mutex;
use tokio::io::{AsyncRead, AsyncReadExt};

/// Default tail size.
pub const DEFAULT_TAIL: usize = 8 * 1024;

/// A shared byte ring holding the last `cap` bytes written to it. Cheap to clone.
#[derive(Debug, Clone)]
pub struct StderrTail {
    inner: Arc<Mutex<Ring>>,
}

#[derive(Debug)]
struct Ring {
    cap: usize,
    bytes: VecDeque<u8>,
    total: u64,
}

impl Default for StderrTail {
    fn default() -> Self {
        Self::new(DEFAULT_TAIL)
    }
}

impl StderrTail {
    pub fn new(cap: usize) -> Self {
        Self {
            inner: Arc::new(Mutex::new(Ring {
                cap: cap.max(1),
                bytes: VecDeque::with_capacity(cap.min(64 * 1024)),
                total: 0,
            })),
        }
    }

    pub fn push(&self, data: &[u8]) {
        let mut ring = self.inner.lock();
        ring.total += data.len() as u64;
        let cap = ring.cap;
        let data = if data.len() > cap {
            &data[data.len() - cap..]
        } else {
            data
        };
        let overflow = (ring.bytes.len() + data.len()).saturating_sub(cap);
        ring.bytes.drain(..overflow);
        ring.bytes.extend(data);
    }

    /// Total bytes ever written (not just the retained tail).
    pub fn total(&self) -> u64 {
        self.inner.lock().total
    }

    /// The retained tail as (lossy) UTF-8, starting at a line boundary when one exists.
    pub fn excerpt(&self) -> String {
        let ring = self.inner.lock();
        let (a, b) = ring.bytes.as_slices();
        let mut v = Vec::with_capacity(a.len() + b.len());
        v.extend_from_slice(a);
        v.extend_from_slice(b);
        let start = if ring.total > ring.bytes.len() as u64 {
            // Truncated at the front: drop the partial first line.
            v.iter().position(|b| *b == b'\n').map_or(0, |p| p + 1)
        } else {
            0
        };
        String::from_utf8_lossy(&v[start..]).trim_end().to_string()
    }

    /// The most useful single line for an error message: the last line that looks like an
    /// error (`error:`, `fatal`, `panicked at`, `Error:`), else the last non-empty line.
    /// Rust panics print a "note: run with `RUST_BACKTRACE=1`" line after the message; that one
    /// is skipped.
    pub fn error_line(&self) -> Option<String> {
        let text = self.excerpt();
        let lines: Vec<&str> = text
            .lines()
            .map(str::trim)
            .filter(|l| !l.is_empty() && !l.starts_with("note: run with `RUST_BACKTRACE"))
            .collect();
        lines
            .iter()
            .rev()
            .find(|l| looks_like_error(l))
            .or(lines.last())
            .map(|l| l.to_string())
    }

    /// Copies `reader` into the tail until EOF, also forwarding each chunk to `forward`.
    pub async fn pump<R, F>(self, mut reader: R, mut forward: F)
    where
        R: AsyncRead + Unpin,
        F: FnMut(&[u8]),
    {
        let mut buf = vec![0u8; 4096];
        loop {
            match reader.read(&mut buf).await {
                Ok(0) | Err(_) => break,
                Ok(n) => {
                    self.push(&buf[..n]);
                    forward(&buf[..n]);
                }
            }
        }
    }
}

fn looks_like_error(line: &str) -> bool {
    let lower = line.to_ascii_lowercase();
    let first = lower.split_whitespace().next().unwrap_or("");
    (first.ends_with("error:") || first.ends_with("error") && lower.contains(':'))
        || lower.starts_with("fatal")
        || lower.contains("panicked at")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn keeps_only_the_tail() {
        let t = StderrTail::new(16);
        t.push(b"line one\nline two\nline three\n");
        assert_eq!(t.total(), 29);
        // 16 bytes = "two\nline three\n" minus the partial first line.
        assert_eq!(t.excerpt(), "line three");
    }

    #[test]
    fn error_line_prefers_errors_and_skips_backtrace_note() {
        let t = StderrTail::default();
        t.push(b"starting\nError: config file invalid\nnote: run with `RUST_BACKTRACE=1` env\n");
        assert_eq!(
            t.error_line().as_deref(),
            Some("Error: config file invalid")
        );
        let t = StderrTail::default();
        t.push(b"thread 'main' panicked at src/main.rs:3:5:\nboom\n");
        assert_eq!(
            t.error_line().as_deref(),
            Some("thread 'main' panicked at src/main.rs:3:5:")
        );
        let t = StderrTail::default();
        t.push(b"hello\nlast words\n\n");
        assert_eq!(t.error_line().as_deref(), Some("last words"));
        assert_eq!(StderrTail::default().error_line(), None);
    }

    #[test]
    fn huge_push_keeps_last_bytes() {
        let t = StderrTail::new(4);
        t.push(b"abcdefgh");
        t.push(b"ij");
        assert_eq!(t.excerpt(), "ghij");
    }
}
