//! L0 transports: ordered, reliable byte streams. Everything above (Noise, zstd, mux) is the
//! same on every transport.

use std::io;
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::task::{Context, Poll};

use tokio::io::{AsyncRead, AsyncWrite, ReadBuf};
use tokio::net::{UnixListener as TokioUnixListener, UnixStream};

/// How the peer reached us. The daemon derives the principal from this (SPEC §10.6: the unix
/// socket checks uid and process ancestry), never from anything the peer says.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PeerInfo {
    /// Local socket peer, from `SO_PEERCRED` / `getpeereid`.
    Unix {
        uid: u32,
        gid: u32,
        pid: Option<i32>,
    },
    /// Our own stdin/stdout (`tandemd attach --stdio` under ssh, which already authenticated
    /// the uid).
    Stdio,
    /// Dev-only loopback WebSocket, authenticated by a bearer token.
    DevWebSocket { remote: std::net::SocketAddr },
    /// Through the relay; the Noise static key identifies the principal.
    Relay,
    /// After a completed Noise_IKpsk2 handshake (relay, or a future direct listener), M5. The
    /// daemon maps it to a principal in `tandemd::auth::resolve_principal`: `psk` says which
    /// record the secret belongs to, `remote_static` must match it for devices.
    Noise {
        remote_static: [u8; 32],
        psk: crate::noise::PskRef,
        handshake_hash: Vec<u8>,
        /// The relay host (or `direct`), for the audit log.
        route: String,
    },
    /// In-process pipe (tests, benches).
    Memory,
}

/// An async byte stream plus who is on the other end.
pub trait Transport: AsyncRead + AsyncWrite + Send + Unpin + 'static {
    fn peer(&self) -> &PeerInfo;
}

/// Joins a reader and a writer into one transport (stdio, child pipes, in-memory duplex).
#[derive(Debug)]
pub struct Joined<R, W> {
    reader: R,
    writer: W,
    peer: PeerInfo,
}

impl<R, W> Joined<R, W> {
    pub fn new(reader: R, writer: W, peer: PeerInfo) -> Self {
        Self {
            reader,
            writer,
            peer,
        }
    }

    pub fn into_parts(self) -> (R, W) {
        (self.reader, self.writer)
    }
}

impl<R: AsyncRead + Unpin, W: Unpin> AsyncRead for Joined<R, W> {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        Pin::new(&mut self.reader).poll_read(cx, buf)
    }
}

impl<R: Unpin, W: AsyncWrite + Unpin> AsyncWrite for Joined<R, W> {
    fn poll_write(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<io::Result<usize>> {
        Pin::new(&mut self.writer).poll_write(cx, buf)
    }

    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.writer).poll_flush(cx)
    }

    fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.writer).poll_shutdown(cx)
    }
}

impl<R, W> Transport for Joined<R, W>
where
    R: AsyncRead + Send + Unpin + 'static,
    W: AsyncWrite + Send + Unpin + 'static,
{
    fn peer(&self) -> &PeerInfo {
        &self.peer
    }
}

pub type StdioTransport = Joined<tokio::io::Stdin, tokio::io::Stdout>;

/// The process's own stdin/stdout.
pub fn stdio() -> StdioTransport {
    Joined::new(tokio::io::stdin(), tokio::io::stdout(), PeerInfo::Stdio)
}

/// In-memory transport pair for tests and benches.
pub fn memory_pair(
    buffer: usize,
) -> (
    Joined<tokio::io::DuplexStream, tokio::io::DuplexStream>,
    Joined<tokio::io::DuplexStream, tokio::io::DuplexStream>,
) {
    let (a_read, b_write) = tokio::io::duplex(buffer);
    let (b_read, a_write) = tokio::io::duplex(buffer);
    (
        Joined::new(a_read, a_write, PeerInfo::Memory),
        Joined::new(b_read, b_write, PeerInfo::Memory),
    )
}

#[derive(Debug)]
pub struct UnixTransport {
    stream: UnixStream,
    peer: PeerInfo,
}

impl UnixTransport {
    pub async fn connect(path: impl AsRef<Path>) -> io::Result<Self> {
        Self::from_stream(UnixStream::connect(path).await?)
    }

    fn from_stream(stream: UnixStream) -> io::Result<Self> {
        let cred = stream.peer_cred()?;
        let peer = PeerInfo::Unix {
            uid: cred.uid(),
            gid: cred.gid(),
            pid: cred.pid(),
        };
        Ok(Self { stream, peer })
    }
}

impl AsyncRead for UnixTransport {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        Pin::new(&mut self.stream).poll_read(cx, buf)
    }
}

impl AsyncWrite for UnixTransport {
    fn poll_write(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<io::Result<usize>> {
        Pin::new(&mut self.stream).poll_write(cx, buf)
    }

    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.stream).poll_flush(cx)
    }

    fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.stream).poll_shutdown(cx)
    }
}

impl Transport for UnixTransport {
    fn peer(&self) -> &PeerInfo {
        &self.peer
    }
}

/// The daemon socket. Created 0600 inside a 0700 directory by the caller; peer credentials are
/// captured on accept.
#[derive(Debug)]
pub struct UnixListener {
    inner: TokioUnixListener,
    path: PathBuf,
}

impl UnixListener {
    /// Binds `path`, replacing a stale socket file. Callers hold the daemon flock first, so a
    /// leftover file can only belong to a dead daemon.
    pub fn bind(path: impl Into<PathBuf>) -> io::Result<Self> {
        let path = path.into();
        match std::fs::remove_file(&path) {
            Ok(()) => {}
            Err(e) if e.kind() == io::ErrorKind::NotFound => {}
            Err(e) => return Err(e),
        }
        let inner = TokioUnixListener::bind(&path)?;
        Ok(Self { inner, path })
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    pub async fn accept(&self) -> io::Result<UnixTransport> {
        let (stream, _) = self.inner.accept().await?;
        UnixTransport::from_stream(stream)
    }
}

/// Dev-only loopback WebSocket listener (Playwright, browser UI during development). Binary
/// messages carry the byte stream; the first message must be the bearer token. Browsers cannot
/// set headers on a WebSocket, hence a message rather than `Authorization`; the token is what
/// stops another local web page (or a DNS-rebound one) from driving the daemon.
#[derive(Debug)]
pub struct DevWsListener {
    pub addr: std::net::SocketAddr,
    accepted: tokio::sync::Mutex<tokio::sync::mpsc::Receiver<AcceptResult>>,
    acceptor: tokio::task::JoinHandle<()>,
}

type AcceptResult = Result<Box<dyn Transport>, crate::WireError>;

/// How long a connecting client has to finish the upgrade and present its token. Each
/// handshake runs on its own task, so a stalled client only ever holds up itself.
pub const DEV_WS_AUTH_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(5);
/// The stream is cut into binary messages of at most this size.
const WS_CHUNK: usize = 64 * 1024;
/// Authenticated clients waiting for [`DevWsListener::accept`].
const DEV_WS_BACKLOG: usize = 16;

fn ws_config() -> tokio_tungstenite::tungstenite::protocol::WebSocketConfig {
    let mut c = tokio_tungstenite::tungstenite::protocol::WebSocketConfig::default();
    c.max_message_size = Some(4 * WS_CHUNK);
    c.max_frame_size = Some(4 * WS_CHUNK);
    c
}

impl DevWsListener {
    /// Binds a loopback address; non-loopback addresses must be refused.
    pub async fn bind(addr: std::net::SocketAddr, token: String) -> Result<Self, crate::WireError> {
        if !addr.ip().is_loopback() {
            return Err(crate::WireError::Refused(
                "dev websocket binds loopback only",
            ));
        }
        if token.len() < 16 {
            return Err(crate::WireError::Refused(
                "bearer token shorter than 16 bytes",
            ));
        }
        let listener = tokio::net::TcpListener::bind(addr).await?;
        let addr = listener.local_addr()?;
        let token: std::sync::Arc<str> = token.into();
        let (tx, rx) = tokio::sync::mpsc::channel(DEV_WS_BACKLOG);
        let acceptor = tokio::spawn(async move {
            loop {
                let (tcp, remote) = match listener.accept().await {
                    Ok(accepted) => accepted,
                    Err(e) => {
                        if tx.send(Err(e.into())).await.is_err() {
                            return;
                        }
                        continue;
                    }
                };
                let (tx, token) = (tx.clone(), token.clone());
                tokio::spawn(async move {
                    let shaken =
                        tokio::time::timeout(DEV_WS_AUTH_TIMEOUT, handshake(tcp, remote, &token));
                    match shaken.await {
                        Ok(Ok(t)) => {
                            let _ = tx.send(Ok(Box::new(t) as Box<dyn Transport>)).await;
                        }
                        Ok(Err(e)) => {
                            tracing::debug!(%remote, error = %e, "dev websocket client refused");
                        }
                        Err(_) => tracing::debug!(%remote, "dev websocket client timed out"),
                    }
                });
            }
        });
        Ok(Self {
            addr,
            accepted: tokio::sync::Mutex::new(rx),
            acceptor,
        })
    }

    /// Next authenticated client. Clients that fail the upgrade or the token check are dropped
    /// and the wait continues; only listener errors are returned.
    pub async fn accept(&self) -> AcceptResult {
        match self.accepted.lock().await.recv().await {
            Some(r) => r,
            None => Err(crate::WireError::Refused("dev websocket listener stopped")),
        }
    }
}

impl Drop for DevWsListener {
    fn drop(&mut self) {
        self.acceptor.abort();
    }
}

async fn handshake(
    tcp: tokio::net::TcpStream,
    remote: std::net::SocketAddr,
    token: &str,
) -> Result<WsTransport<tokio::net::TcpStream>, crate::WireError> {
    use futures::{SinkExt, StreamExt};
    use tokio_tungstenite::tungstenite::Message;
    use tokio_tungstenite::tungstenite::protocol::CloseFrame;
    use tokio_tungstenite::tungstenite::protocol::frame::coding::CloseCode;

    crate::pacing::tune_tcp(&tcp)?;
    let mut ws = tokio_tungstenite::accept_async_with_config(tcp, Some(ws_config())).await?;
    let presented = match ws.next().await {
        Some(Ok(Message::Text(t))) => t.as_bytes().to_vec(),
        Some(Ok(Message::Binary(b))) => b.to_vec(),
        Some(Err(e)) => return Err(e.into()),
        _ => return Err(crate::WireError::Refused("expected the bearer token first")),
    };
    if !constant_time_eq(&presented, token.as_bytes()) {
        let _ = ws
            .send(Message::Close(Some(CloseFrame {
                code: CloseCode::Policy,
                reason: "bad token".into(),
            })))
            .await;
        return Err(crate::WireError::Refused("bad bearer token"));
    }
    Ok(WsTransport::new(ws, PeerInfo::DevWebSocket { remote }))
}

/// Client side of the dev transport (CLI, tests); the browser does the same in TS.
pub async fn dev_ws_connect(
    addr: std::net::SocketAddr,
    token: &str,
) -> Result<WsTransport<tokio::net::TcpStream>, crate::WireError> {
    use futures::SinkExt;
    let tcp = tokio::net::TcpStream::connect(addr).await?;
    crate::pacing::tune_tcp(&tcp)?;
    let (mut ws, _) = tokio_tungstenite::client_async_with_config(
        format!("ws://{addr}/"),
        tcp,
        Some(ws_config()),
    )
    .await?;
    ws.send(tokio_tungstenite::tungstenite::Message::text(token))
        .await?;
    Ok(WsTransport::new(
        ws,
        PeerInfo::DevWebSocket { remote: addr },
    ))
}

fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    a.len() == b.len() && a.iter().zip(b).fold(0u8, |acc, (x, y)| acc | (x ^ y)) == 0
}

/// A WebSocket carrying the tandem byte stream in binary messages. Message boundaries mean
/// nothing; text messages are a protocol error.
pub struct WsTransport<S> {
    ws: tokio_tungstenite::WebSocketStream<S>,
    rx: bytes::Bytes,
    peer: PeerInfo,
}

impl<S> std::fmt::Debug for WsTransport<S> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("WsTransport")
            .field("peer", &self.peer)
            .finish_non_exhaustive()
    }
}

impl<S> WsTransport<S> {
    pub fn new(ws: tokio_tungstenite::WebSocketStream<S>, peer: PeerInfo) -> Self {
        Self {
            ws,
            rx: bytes::Bytes::new(),
            peer,
        }
    }
}

fn ws_io_error(e: tokio_tungstenite::tungstenite::Error) -> io::Error {
    use tokio_tungstenite::tungstenite::Error;
    match e {
        Error::Io(e) => e,
        Error::ConnectionClosed | Error::AlreadyClosed => io::ErrorKind::BrokenPipe.into(),
        e => io::Error::other(e),
    }
}

impl<S: AsyncRead + AsyncWrite + Unpin> AsyncRead for WsTransport<S> {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        use futures::StreamExt;
        use tokio_tungstenite::tungstenite::{Error, Message};
        loop {
            if !self.rx.is_empty() {
                let n = self.rx.len().min(buf.remaining());
                buf.put_slice(&self.rx.split_to(n));
                return Poll::Ready(Ok(()));
            }
            match std::task::ready!(self.ws.poll_next_unpin(cx)) {
                Some(Ok(Message::Binary(b))) => self.rx = b,
                Some(Ok(Message::Ping(_) | Message::Pong(_) | Message::Frame(_))) => {}
                Some(Ok(Message::Text(_))) => {
                    return Poll::Ready(Err(io::Error::new(
                        io::ErrorKind::InvalidData,
                        "text message on the tandem stream",
                    )));
                }
                Some(Ok(Message::Close(_))) | None => return Poll::Ready(Ok(())),
                Some(Err(Error::ConnectionClosed)) => return Poll::Ready(Ok(())),
                Some(Err(e)) => return Poll::Ready(Err(ws_io_error(e))),
            }
        }
    }
}

impl<S: AsyncRead + AsyncWrite + Unpin> AsyncWrite for WsTransport<S> {
    fn poll_write(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<io::Result<usize>> {
        use futures::SinkExt;
        std::task::ready!(self.ws.poll_ready_unpin(cx)).map_err(ws_io_error)?;
        let n = buf.len().min(WS_CHUNK);
        self.ws
            .start_send_unpin(tokio_tungstenite::tungstenite::Message::Binary(
                bytes::Bytes::copy_from_slice(&buf[..n]),
            ))
            .map_err(ws_io_error)?;
        Poll::Ready(Ok(n))
    }

    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        use futures::SinkExt;
        self.ws.poll_flush_unpin(cx).map_err(ws_io_error)
    }

    fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        use futures::SinkExt;
        self.ws.poll_close_unpin(cx).map_err(ws_io_error)
    }
}

impl<S> Transport for WsTransport<S>
where
    S: AsyncRead + AsyncWrite + Send + Unpin + 'static,
{
    fn peer(&self) -> &PeerInfo {
        &self.peer
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    #[tokio::test]
    async fn unix_socket_carries_bytes_and_peer_credentials() {
        let dir = tempfile::tempdir().unwrap();
        let listener = UnixListener::bind(dir.path().join("d.sock")).unwrap();
        let path = listener.path().to_owned();
        let server = tokio::spawn(async move {
            let mut t = listener.accept().await.unwrap();
            let mut buf = [0u8; 5];
            t.read_exact(&mut buf).await.unwrap();
            t.write_all(&buf).await.unwrap();
            t.peer().clone()
        });
        let mut c = UnixTransport::connect(&path).await.unwrap();
        c.write_all(b"hello").await.unwrap();
        let mut back = [0u8; 5];
        c.read_exact(&mut back).await.unwrap();
        assert_eq!(&back, b"hello");
        let PeerInfo::Unix { uid, pid, .. } = server.await.unwrap() else {
            panic!("not unix")
        };
        assert_eq!(pid, Some(std::process::id() as i32));
        let PeerInfo::Unix { uid: our_view, .. } = c.peer().clone() else {
            panic!()
        };
        assert_eq!(uid, our_view);
    }

    #[tokio::test]
    async fn rebinding_replaces_a_stale_socket() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("d.sock");
        drop(UnixListener::bind(&path).unwrap());
        assert!(path.exists());
        UnixListener::bind(&path).unwrap();
    }

    const TOKEN: &str = "0123456789abcdef-dev";

    #[tokio::test]
    async fn dev_ws_carries_bytes_after_the_token() {
        let l = DevWsListener::bind("127.0.0.1:0".parse().unwrap(), TOKEN.into())
            .await
            .unwrap();
        let addr = l.addr;
        let server = tokio::spawn(async move {
            let mut t = l.accept().await.unwrap();
            assert!(
                matches!(t.peer(), PeerInfo::DevWebSocket { remote } if remote.ip().is_loopback())
            );
            let mut buf = vec![0u8; 200_000];
            t.read_exact(&mut buf).await.unwrap();
            t.write_all(&buf).await.unwrap();
            t.flush().await.unwrap();
            t.shutdown().await.unwrap();
        });
        let mut c = dev_ws_connect(addr, TOKEN).await.unwrap();
        // Larger than one WebSocket message, so the stream is re-chunked both ways.
        let data: Vec<u8> = (0..200_000u32).map(|i| (i % 251) as u8).collect();
        c.write_all(&data).await.unwrap();
        c.flush().await.unwrap();
        let mut back = Vec::new();
        c.read_to_end(&mut back).await.unwrap();
        assert_eq!(back, data);
        server.await.unwrap();
    }

    #[tokio::test]
    async fn dev_ws_drops_bad_tokens_and_keeps_listening() {
        let l = DevWsListener::bind("127.0.0.1:0".parse().unwrap(), TOKEN.into())
            .await
            .unwrap();
        let addr = l.addr;
        let server = tokio::spawn(async move {
            let mut t = l.accept().await.unwrap();
            let mut buf = [0u8; 2];
            t.read_exact(&mut buf).await.unwrap();
            buf
        });
        let mut bad = dev_ws_connect(addr, "wrong-token-wrong-token")
            .await
            .unwrap();
        // The server closes on us: the read ends without data.
        let mut sink = Vec::new();
        let _ = bad.read_to_end(&mut sink).await;
        assert!(sink.is_empty());
        let mut good = dev_ws_connect(addr, TOKEN).await.unwrap();
        good.write_all(b"ok").await.unwrap();
        good.flush().await.unwrap();
        assert_eq!(&server.await.unwrap(), b"ok");
    }

    #[tokio::test]
    async fn a_silent_dev_ws_client_does_not_block_others() {
        let l = DevWsListener::bind("127.0.0.1:0".parse().unwrap(), TOKEN.into())
            .await
            .unwrap();
        // Connects and never upgrades.
        let _silent = tokio::net::TcpStream::connect(l.addr).await.unwrap();
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        let addr = l.addr;
        let client = tokio::spawn(async move { dev_ws_connect(addr, TOKEN).await.unwrap() });
        let accepted = tokio::time::timeout(DEV_WS_AUTH_TIMEOUT / 5, l.accept()).await;
        assert!(
            accepted
                .expect("accepted while the silent client stalls")
                .is_ok()
        );
        client.await.unwrap();
    }

    #[tokio::test]
    async fn dev_ws_refuses_non_loopback_and_weak_tokens() {
        let err = DevWsListener::bind("0.0.0.0:0".parse().unwrap(), TOKEN.into())
            .await
            .unwrap_err();
        assert!(matches!(err, crate::WireError::Refused(_)));
        let err = DevWsListener::bind("127.0.0.1:0".parse().unwrap(), "short".into())
            .await
            .unwrap_err();
        assert!(matches!(err, crate::WireError::Refused(_)));
    }

    #[tokio::test]
    async fn memory_pair_is_duplex() {
        let (mut a, mut b) = memory_pair(64);
        a.write_all(b"ping").await.unwrap();
        b.write_all(b"pong").await.unwrap();
        let mut buf = [0u8; 4];
        b.read_exact(&mut buf).await.unwrap();
        assert_eq!(&buf, b"ping");
        a.read_exact(&mut buf).await.unwrap();
        assert_eq!(&buf, b"pong");
        assert_eq!(a.peer(), &PeerInfo::Memory);
    }
}
