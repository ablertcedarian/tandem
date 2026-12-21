//! Newline framing (R3 §4.1). One reader that never loses framing on an oversize line, and one
//! writer task fed by a bounded queue, so frames from many callers never interleave and a
//! stalled child applies backpressure instead of growing memory.

use bytes::{Bytes, BytesMut};
use tokio::io::{AsyncBufReadExt, AsyncRead, AsyncWrite, AsyncWriteExt, BufReader};
use tokio::sync::mpsc;
use tokio::task::JoinHandle;

/// One framed line, without its `\n`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Line {
    Data(Bytes),
    /// A line longer than the reader's limit; its bytes were discarded up to the newline,
    /// except the first [`OVERSIZE_HEAD`] bytes (`head`), kept so a JSON-RPC reader can still
    /// find the message's `id` and `method` and answer it.
    Oversize {
        len: u64,
        head: Bytes,
    },
}

/// Bytes of an oversize line kept in [`Line::Oversize::head`].
pub const OVERSIZE_HEAD: usize = 4096;

/// Reads `\n`-terminated lines with a maximum length.
#[derive(Debug)]
pub struct LineReader<R> {
    inner: BufReader<R>,
    max: usize,
    consumed: u64,
}

impl<R: AsyncRead + Unpin> LineReader<R> {
    pub fn new(reader: R, max_line: usize) -> Self {
        Self::with_offset(reader, max_line, 0)
    }

    /// `offset` is the stream position of the first byte `reader` yields (a shim replay
    /// resumes mid-stream).
    pub fn with_offset(reader: R, max_line: usize, offset: u64) -> Self {
        Self {
            inner: BufReader::with_capacity(64 * 1024, reader),
            max: max_line.max(1),
            consumed: offset,
        }
    }

    /// Stream offset just past the last line returned (what a re-attach resumes from).
    pub fn offset(&self) -> u64 {
        self.consumed
    }

    /// Next line; `Ok(None)` at EOF. A final line without a trailing newline is still returned.
    pub async fn next_line(&mut self) -> std::io::Result<Option<Line>> {
        let mut line = BytesMut::new();
        let mut oversize: Option<u64> = None;
        loop {
            let available = self.inner.fill_buf().await?;
            if available.is_empty() {
                // EOF.
                return Ok(match (oversize, line.is_empty()) {
                    (Some(len), _) => Some(Line::Oversize {
                        len,
                        head: line.freeze(),
                    }),
                    (None, true) => None,
                    (None, false) => Some(Line::Data(line.freeze())),
                });
            }
            let (chunk, done) = match memchr(available) {
                Some(i) => (&available[..i], Some(i + 1)),
                None => (available, None),
            };
            match oversize.as_mut() {
                Some(len) => *len += chunk.len() as u64,
                None if line.len() + chunk.len() > self.max => {
                    oversize = Some((line.len() + chunk.len()) as u64);
                    // Keep only a bounded head (the buffer so far is at most `max`).
                    let keep = OVERSIZE_HEAD.saturating_sub(line.len()).min(chunk.len());
                    line.extend_from_slice(&chunk[..keep]);
                    line.truncate(OVERSIZE_HEAD);
                    line = BytesMut::from(&line[..]);
                }
                None => line.extend_from_slice(chunk),
            }
            let used = done.unwrap_or(available.len());
            self.inner.consume(used);
            self.consumed += used as u64;
            if done.is_some() {
                return Ok(Some(match oversize {
                    Some(len) => Line::Oversize {
                        len,
                        head: line.freeze(),
                    },
                    None => Line::Data(line.freeze()),
                }));
            }
        }
    }
}

fn memchr(hay: &[u8]) -> Option<usize> {
    hay.iter().position(|b| *b == b'\n')
}

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum WriteError {
    /// The writer task ended: the child closed its stdin (EPIPE) or the conn shut down. Callers
    /// report this as a process exit, not a write failure (R3 §4.1).
    #[error("writer closed")]
    Closed,
    /// `try_send` only: the bounded queue is full.
    #[error("writer queue full")]
    Full,
    #[error("frame contains a newline")]
    EmbeddedNewline,
}

/// Cheap, cloneable handle to the single writer task. Dropping every sender flushes the queue
/// and closes the underlying writer (stdin EOF).
#[derive(Debug, Clone)]
pub struct LineSender {
    tx: mpsc::Sender<Bytes>,
    close: std::sync::Arc<tokio::sync::watch::Sender<bool>>,
}

impl LineSender {
    /// Queues one frame (without its newline); waits while the queue is full.
    pub async fn send(&self, frame: impl Into<Bytes>) -> Result<(), WriteError> {
        let frame = check(frame.into())?;
        self.tx.send(frame).await.map_err(|_| WriteError::Closed)
    }

    pub fn try_send(&self, frame: impl Into<Bytes>) -> Result<(), WriteError> {
        let frame = check(frame.into())?;
        self.tx.try_send(frame).map_err(|e| match e {
            mpsc::error::TrySendError::Full(_) => WriteError::Full,
            mpsc::error::TrySendError::Closed(_) => WriteError::Closed,
        })
    }

    /// Serializes `value` compactly (serde_json never emits a raw newline) and queues it.
    pub async fn send_json(&self, value: &serde_json::Value) -> Result<(), WriteError> {
        let bytes = serde_json::to_vec(value).map_err(|_| WriteError::EmbeddedNewline)?;
        self.send(bytes).await
    }

    pub fn is_closed(&self) -> bool {
        self.tx.is_closed()
    }

    /// Ends the writer even while other senders exist: frames already queued are written, then
    /// the writer is shut down (stdin EOF). Later sends fail with [`WriteError::Closed`].
    pub fn close(&self) {
        let _ = self.close.send(true);
    }

    /// Resolves once the writer task has ended.
    pub async fn closed(&self) {
        self.tx.closed().await
    }
}

fn check(frame: Bytes) -> Result<Bytes, WriteError> {
    if frame.contains(&b'\n') {
        Err(WriteError::EmbeddedNewline)
    } else {
        Ok(frame)
    }
}

/// The writer task.
#[derive(Debug)]
pub struct LineWriter;

impl LineWriter {
    /// Spawns the writer over `writer` with a queue of `capacity` frames. The task ends with
    /// `Ok` once every sender is gone (after shutting the writer down), or with the first I/O
    /// error (EPIPE when the child exited).
    pub fn spawn<W>(writer: W, capacity: usize) -> (LineSender, JoinHandle<std::io::Result<()>>)
    where
        W: AsyncWrite + Unpin + Send + 'static,
    {
        let (tx, mut rx) = mpsc::channel::<Bytes>(capacity.max(1));
        let (close, mut closing) = tokio::sync::watch::channel(false);
        let task = tokio::spawn(async move {
            let mut writer = tokio::io::BufWriter::with_capacity(64 * 1024, writer);
            loop {
                let next = tokio::select! {
                    biased;
                    frame = rx.recv() => frame,
                    _ = closing.wait_for(|c| *c) => None,
                };
                let Some(frame) = next else {
                    // Closed explicitly, or every sender is gone: write what is queued, then EOF.
                    rx.close();
                    while let Ok(frame) = rx.try_recv() {
                        writer.write_all(&frame).await?;
                        writer.write_all(b"\n").await?;
                    }
                    break;
                };
                writer.write_all(&frame).await?;
                writer.write_all(b"\n").await?;
                // Batch whatever is already queued, then flush once.
                while let Ok(frame) = rx.try_recv() {
                    writer.write_all(&frame).await?;
                    writer.write_all(b"\n").await?;
                }
                writer.flush().await?;
            }
            writer.flush().await?;
            writer.shutdown().await
        });
        (
            LineSender {
                tx,
                close: std::sync::Arc::new(close),
            },
            task,
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::io::AsyncReadExt;

    #[tokio::test]
    async fn reads_lines_tracks_offset_and_skips_oversize() {
        let input = b"{\"a\":1}\nxxxxxxxxxxxxxxxxxxxx\n\n{\"b\":2}\npartial".to_vec();
        let mut r = LineReader::new(&input[..], 10);
        assert_eq!(
            r.next_line().await.unwrap(),
            Some(Line::Data(Bytes::from_static(b"{\"a\":1}")))
        );
        assert_eq!(r.offset(), 8);
        assert_eq!(
            r.next_line().await.unwrap(),
            Some(Line::Oversize {
                len: 20,
                head: Bytes::from_static(b"xxxxxxxxxxxxxxxxxxxx"),
            })
        );
        assert_eq!(r.offset(), 29);
        assert_eq!(r.next_line().await.unwrap(), Some(Line::Data(Bytes::new())));
        assert_eq!(
            r.next_line().await.unwrap(),
            Some(Line::Data(Bytes::from_static(b"{\"b\":2}")))
        );
        assert_eq!(
            r.next_line().await.unwrap(),
            Some(Line::Data(Bytes::from_static(b"partial")))
        );
        assert_eq!(r.next_line().await.unwrap(), None);
    }

    #[tokio::test]
    async fn oversize_across_buffer_refills() {
        // Longer than the BufReader capacity, so the discard spans several fill_buf calls.
        let mut input = vec![b'x'; 200 * 1024];
        input.extend_from_slice(b"\nok\n");
        let mut r = LineReader::new(&input[..], 1024);
        match r.next_line().await.unwrap() {
            Some(Line::Oversize { len, head }) => {
                assert_eq!(len, 200 * 1024);
                assert_eq!(head.len(), OVERSIZE_HEAD);
            }
            other => panic!("{other:?}"),
        }
        assert_eq!(
            r.next_line().await.unwrap(),
            Some(Line::Data(Bytes::from_static(b"ok")))
        );
    }

    #[tokio::test]
    async fn writer_frames_and_closes_on_drop() {
        let (a, mut b) = tokio::io::duplex(1024);
        let (tx, task) = LineWriter::spawn(a, 4);
        tx.send(Bytes::from_static(b"one")).await.unwrap();
        tx.send_json(&serde_json::json!({"k": "v\nw"}))
            .await
            .unwrap();
        assert_eq!(
            tx.send(Bytes::from_static(b"bad\nframe")).await,
            Err(WriteError::EmbeddedNewline)
        );
        drop(tx);
        task.await.unwrap().unwrap();
        let mut out = String::new();
        b.read_to_string(&mut out).await.unwrap();
        assert_eq!(out, "one\n{\"k\":\"v\\nw\"}\n");
    }

    #[tokio::test]
    async fn close_ends_writer_while_clones_live() {
        let (a, mut b) = tokio::io::duplex(1024);
        let (tx, task) = LineWriter::spawn(a, 4);
        let other = tx.clone();
        tx.send(Bytes::from_static(b"last")).await.unwrap();
        other.close();
        task.await.unwrap().unwrap();
        assert_eq!(
            tx.send(Bytes::from_static(b"x")).await,
            Err(WriteError::Closed)
        );
        let mut out = String::new();
        b.read_to_string(&mut out).await.unwrap();
        assert_eq!(out, "last\n");
    }

    #[tokio::test]
    async fn writer_reports_closed_after_peer_hangs_up() {
        let (a, b) = tokio::io::duplex(8);
        let (tx, task) = LineWriter::spawn(a, 1);
        drop(b);
        // The first write fails with BrokenPipe and ends the task.
        let _ = tx.send(Bytes::from_static(b"hello world")).await;
        assert!(task.await.unwrap().is_err());
        assert_eq!(
            tx.send(Bytes::from_static(b"again")).await,
            Err(WriteError::Closed)
        );
    }
}
