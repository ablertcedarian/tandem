//! Shim ⇄ daemon framing on the per-session unix socket: `u8 kind | u32 len (BE) | payload`.
//! Byte streams travel raw; control messages are small JSON objects.

use bytes::{BufMut, Bytes, BytesMut};
use serde::{Deserialize, Serialize};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};

/// Bumped on incompatible changes; the client refuses a shim with another version.
pub const PROTOCOL_VERSION: u32 = 1;
/// Upper bound on one frame's payload.
pub const MAX_FRAME: usize = 1024 * 1024;
/// Stdout is forwarded in chunks of at most this many bytes.
pub const CHUNK: usize = 64 * 1024;

pub mod kind {
    // shim → daemon
    pub const HELLO: u8 = 1;
    pub const STDOUT: u8 = 2;
    pub const STDERR: u8 = 3;
    pub const EXIT: u8 = 4;
    // daemon → shim
    pub const ATTACH: u8 = 10;
    pub const STDIN: u8 = 11;
    pub const CLOSE_STDIN: u8 = 12;
    pub const SIGNAL: u8 = 13;
    pub const SHUTDOWN: u8 = 14;
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Frame {
    pub kind: u8,
    pub payload: Bytes,
}

impl Frame {
    pub fn new(kind: u8, payload: impl Into<Bytes>) -> Self {
        Self {
            kind,
            payload: payload.into(),
        }
    }

    pub fn json<T: Serialize>(kind: u8, value: &T) -> Self {
        Self::new(kind, serde_json::to_vec(value).unwrap_or_default())
    }

    pub fn stdout(offset: u64, data: &[u8]) -> Self {
        let mut b = BytesMut::with_capacity(8 + data.len());
        b.put_u64(offset);
        b.put_slice(data);
        Self::new(kind::STDOUT, b.freeze())
    }

    /// Splits a STDOUT payload into (offset, bytes).
    pub fn stdout_parts(&self) -> Option<(u64, Bytes)> {
        if self.payload.len() < 8 {
            return None;
        }
        let mut off = [0u8; 8];
        off.copy_from_slice(&self.payload[..8]);
        Some((u64::from_be_bytes(off), self.payload.slice(8..)))
    }

    pub fn parse<T: for<'de> Deserialize<'de>>(&self) -> std::io::Result<T> {
        serde_json::from_slice(&self.payload).map_err(std::io::Error::other)
    }
}

pub async fn write_frame<W: AsyncWrite + Unpin>(w: &mut W, f: &Frame) -> std::io::Result<()> {
    let len =
        u32::try_from(f.payload.len()).map_err(|_| std::io::Error::other("frame too large"))?;
    let mut head = [0u8; 5];
    head[0] = f.kind;
    head[1..].copy_from_slice(&len.to_be_bytes());
    w.write_all(&head).await?;
    w.write_all(&f.payload).await
}

/// Next frame; `Ok(None)` on a clean EOF between frames.
pub async fn read_frame<R: AsyncRead + Unpin>(r: &mut R) -> std::io::Result<Option<Frame>> {
    let mut head = [0u8; 5];
    match r.read_exact(&mut head[..1]).await {
        Ok(_) => {}
        Err(e) if e.kind() == std::io::ErrorKind::UnexpectedEof => return Ok(None),
        Err(e) => return Err(e),
    }
    r.read_exact(&mut head[1..]).await?;
    let mut len = [0u8; 4];
    len.copy_from_slice(&head[1..]);
    let len = u32::from_be_bytes(len) as usize;
    if len > MAX_FRAME {
        return Err(std::io::Error::other(format!("frame of {len} bytes")));
    }
    let mut payload = vec![0u8; len];
    r.read_exact(&mut payload).await?;
    Ok(Some(Frame::new(head[0], payload)))
}

/// First frame a daemon sends.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Attach {
    pub version: u32,
    /// Stdout offset to resume from (just past the last line the daemon processed). `None`
    /// replays everything still buffered.
    #[serde(default)]
    pub from: Option<u64>,
    /// The per-launch secret the shim wrote to [`key_path`] (0600, inside the daemon's run
    /// directory, which the agent sandbox denies). Without it the shim refuses the attachment:
    /// a same-uid peer is not enough, since a sandboxed harness can still reach other shims'
    /// sockets under landlock (SPEC §10.6).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub key: Option<String>,
}

/// Where the shim serving `socket` keeps its attach key: `<socket>.key`.
pub fn key_path(socket: &std::path::Path) -> std::path::PathBuf {
    let mut name = socket.file_name().unwrap_or_default().to_os_string();
    name.push(".key");
    socket.with_file_name(name)
}

/// Compares two secrets without an early exit on the first differing byte.
pub fn key_eq(a: &str, b: &str) -> bool {
    let (a, b) = (a.as_bytes(), b.as_bytes());
    a.len() == b.len() && a.iter().zip(b).fold(0u8, |acc, (x, y)| acc | (x ^ y)) == 0
}

/// `n` random bytes from the kernel, hex-encoded.
pub fn random_hex(n: usize) -> std::io::Result<String> {
    use std::io::Read;
    let mut buf = vec![0u8; n];
    std::fs::File::open("/dev/urandom")?.read_exact(&mut buf)?;
    Ok(buf.iter().map(|b| format!("{b:02x}")).collect())
}

/// The shim's answer to `Attach`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Hello {
    pub version: u32,
    pub shim_pid: u32,
    pub child_pid: u32,
    /// Offset of the first stdout byte that follows this frame.
    pub resume_at: u64,
    /// Set when `from` was older than the buffer: output in `[requested, resume_at)` is lost.
    #[serde(default)]
    pub gap: Option<Gap>,
    /// Stdout bytes produced so far.
    pub stdout_end: u64,
    /// Already exited (the EXIT frame follows the replay).
    #[serde(default)]
    pub exited: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct Gap {
    pub requested: u64,
    pub resume_at: u64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct ExitMsg {
    pub code: Option<i32>,
    pub signal: Option<i32>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct SignalMsg {
    pub sig: i32,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct ShutdownMsg {
    pub after_eof_ms: u64,
    pub after_term_ms: u64,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn round_trip() {
        let (mut a, mut b) = tokio::io::duplex(1 << 16);
        let frames = vec![
            Frame::stdout(42, b"hello\n"),
            Frame::json(
                kind::ATTACH,
                &Attach {
                    version: 1,
                    from: Some(7),
                    key: Some("k".into()),
                },
            ),
            Frame::new(kind::CLOSE_STDIN, Bytes::new()),
        ];
        for f in &frames {
            write_frame(&mut a, f).await.unwrap();
        }
        drop(a);
        for f in &frames {
            assert_eq!(read_frame(&mut b).await.unwrap().as_ref(), Some(f));
        }
        assert_eq!(read_frame(&mut b).await.unwrap(), None);
        assert_eq!(
            frames[0].stdout_parts(),
            Some((42, Bytes::from_static(b"hello\n")))
        );
        let at: Attach = frames[1].parse().unwrap();
        assert_eq!(at.from, Some(7));
    }
}
