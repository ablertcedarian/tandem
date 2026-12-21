//! The proof a Noise peer gives before the daemon resolves it (M5-INTERFACES §7.4).
//!
//! A Noise_IKpsk2 responder completes the handshake before it can tell a wrong psk: the
//! initiator proves the psk only with its first transport message (a wrong psk makes it fail to
//! decrypt). [`TrustDirectory::principal_for_noise`](super::TrustDirectory::principal_for_noise)
//! consumes a pairing's single use and an invite's use count, so resolving a peer right after
//! the handshake would let anyone without the link's secret use up the record. Every path that
//! serves a `PeerInfo::Noise` stream (the relay connector, the dev Noise listener, the wire
//! track's connection loop) must go through `Daemon::serve`, which calls [`first_message`]
//! before `resolve_principal`, or call it itself. `tests/trust.rs` pins this: a wrong secret
//! first, then the right one, must still pair and join.

use std::pin::Pin;
use std::task::{Context, Poll};
use std::time::Duration;

use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, ReadBuf};

/// Waits up to `timeout` for the peer's first authenticated byte (`NoiseStream` only yields
/// bytes that decrypted under the session keys, so one byte proves the psk). `None`: the peer
/// sent nothing it could prove (a wrong psk, a timeout, or EOF).
pub async fn first_message<T: AsyncRead + Unpin>(
    mut transport: T,
    timeout: Duration,
) -> Option<Prefixed<T>> {
    let mut first = [0u8; 1];
    match tokio::time::timeout(timeout, transport.read(&mut first)).await {
        Ok(Ok(1)) => Some(Prefixed {
            first: Some(first[0]),
            inner: transport,
        }),
        _ => None,
    }
}

/// A stream whose first byte was already read (to authenticate a Noise peer).
#[derive(Debug)]
pub struct Prefixed<T> {
    first: Option<u8>,
    inner: T,
}

impl<T: AsyncRead + Unpin> AsyncRead for Prefixed<T> {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<std::io::Result<()>> {
        if let Some(b) = self.first.take() {
            if buf.remaining() == 0 {
                self.first = Some(b);
            } else {
                buf.put_slice(&[b]);
            }
            return Poll::Ready(Ok(()));
        }
        Pin::new(&mut self.inner).poll_read(cx, buf)
    }
}

impl<T: AsyncWrite + Unpin> AsyncWrite for Prefixed<T> {
    fn poll_write(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<std::io::Result<usize>> {
        Pin::new(&mut self.inner).poll_write(cx, buf)
    }
    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
        Pin::new(&mut self.inner).poll_flush(cx)
    }
    fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
        Pin::new(&mut self.inner).poll_shutdown(cx)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::io::AsyncWriteExt;

    #[tokio::test]
    async fn the_first_byte_is_replayed_and_silence_is_refused() {
        let (mut a, b) = tokio::io::duplex(64);
        a.write_all(b"hello").await.unwrap();
        let mut p = first_message(b, Duration::from_secs(1)).await.unwrap();
        let mut got = [0u8; 5];
        p.read_exact(&mut got).await.unwrap();
        assert_eq!(&got, b"hello");
        let (_a, b) = tokio::io::duplex(64);
        assert!(first_message(b, Duration::from_millis(20)).await.is_none());
    }
}
