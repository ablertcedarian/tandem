//! L1 over the relay: Noise_IKpsk2 (X25519, ChaChaPoly, BLAKE2s) via `snow` (SPEC §3, §10.2).
//! The client (initiator) knows the daemon's static key from pairing or the invite; the psk is
//! derived from the pairing or invite secret; the prologue binds `daemon_id || relay_host` so a
//! transcript cannot be replayed against another daemon or relay.

use std::future::Future;
use std::io;
use std::pin::Pin;
use std::task::{Context, Poll, ready};

use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt, ReadBuf};

use crate::WireError;
use crate::transport::{PeerInfo, Transport};

pub const NOISE_PARAMS: &str = "Noise_IKpsk2_25519_ChaChaPoly_BLAKE2s";
/// Noise's hard message limit; L2 frames (≤ 16 KiB + header) fit with room for the tag.
pub const MAX_NOISE_MSG: usize = 65_535;
pub const TAG_LEN: usize = 16;
/// Largest plaintext per Noise transport message.
pub const MAX_NOISE_PLAINTEXT: usize = MAX_NOISE_MSG - TAG_LEN;

/// The Noise prologue `daemon_id || relay_host` (SPEC §3). Each part is length-prefixed (u16
/// big-endian) so the concatenation is unambiguous: "ab" + "c" and "a" + "bc" must not bind
/// the same transcript.
pub fn prologue(daemon_id: &str, relay_host: &str) -> Vec<u8> {
    let mut out = Vec::with_capacity(4 + daemon_id.len() + relay_host.len());
    for part in [daemon_id, relay_host] {
        let len = u16::try_from(part.len()).unwrap_or(u16::MAX);
        out.extend_from_slice(&len.to_be_bytes());
        out.extend_from_slice(&part.as_bytes()[..usize::from(len)]);
    }
    out
}

/// Which secret keyed a Noise psk (M5, `docs/M5-INTERFACES.md` §3.4). The responder learns
/// it from the relay OPEN's verified grant claims *before* it reads message 1 (IKpsk2 mixes the
/// psk into message 1, so it cannot be chosen afterwards). Ids are the proto ids' text form.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum PskRef {
    /// Enrolled device; secret = the `Enrollment.device_secret`.
    Device(String),
    /// Pairing link; secret = the link's `s`.
    Pairing(String),
    /// Invite link; secret = the link's `s`.
    Invite(String),
}

impl PskRef {
    fn label(&self) -> (&'static [u8], &str) {
        match self {
            Self::Device(id) => (b"device", id),
            Self::Pairing(id) => (b"pairing", id),
            Self::Invite(id) => (b"invite", id),
        }
    }
}

/// HKDF salt of every psk.
pub const PSK_SALT: &[u8] = b"tandem-psk-v1";

/// The IKpsk2 psk for `secret` used as `which`:
/// `HKDF-SHA256(salt = "tandem-psk-v1", ikm = secret, info = label || 0x00 || id)` with label
/// `device` / `pairing` / `invite`, 32 bytes. Domain separation means a pairing secret can
/// never complete an invite handshake (or the other way round), and binding the id means a
/// secret is only good for the record it was minted for.
pub fn derive_psk(secret: &[u8; 32], which: &PskRef) -> [u8; 32] {
    let (label, id) = which.label();
    let mut info = Vec::with_capacity(label.len() + 1 + id.len());
    info.extend_from_slice(label);
    info.push(0);
    info.extend_from_slice(id.as_bytes());
    let hk = hkdf::Hkdf::<sha2::Sha256>::new(Some(PSK_SALT), secret);
    let mut out = [0u8; 32];
    // 32 bytes is far below HKDF-SHA256's 8160-byte limit, so expand cannot fail.
    if hk.expand(&info, &mut out).is_err() {
        out = [0u8; 32];
    }
    out
}

/// The short authentication string both screens show when an owner device pairs (SPEC §10.2):
/// the first 30 bits of `SHA-256("tandem-sas-v1\0" || handshake_hash)` as 6 Crockford base32
/// characters. The owner types the code the new device shows into `pairing.confirm`; a
/// man-in-the-middle with the shoulder-surfed QR has a different handshake hash.
pub fn sas_code(handshake_hash: &[u8]) -> String {
    use sha2::Digest;
    const ALPHABET: &[u8; 32] = b"0123456789ABCDEFGHJKMNPQRSTVWXYZ";
    let mut h = sha2::Sha256::new();
    h.update(b"tandem-sas-v1\0");
    h.update(handshake_hash);
    let d = h.finalize();
    let v = u32::from_be_bytes([d[0], d[1], d[2], d[3]]) >> 2;
    (0..6)
        .map(|i| ALPHABET[((v >> (5 * (5 - i))) & 0x1f) as usize] as char)
        .collect()
}

#[derive(Clone)]
pub struct NoiseKeys {
    pub local_private: [u8; 32],
    /// Required for the initiator (IK); learned during the handshake by the responder.
    pub remote_public: Option<[u8; 32]>,
    pub psk: [u8; 32],
    pub prologue: Vec<u8>,
}

impl std::fmt::Debug for NoiseKeys {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("NoiseKeys")
            .field("remote_public", &self.remote_public)
            .finish_non_exhaustive()
    }
}

/// An X25519 keypair for a daemon or device identity.
pub fn generate_keypair() -> Result<([u8; 32], [u8; 32]), WireError> {
    let kp = snow::Builder::new(params()?).generate_keypair()?;
    let private = kp
        .private
        .as_slice()
        .try_into()
        .map_err(|_| WireError::Noise("bad key length".into()))?;
    let public = kp
        .public
        .as_slice()
        .try_into()
        .map_err(|_| WireError::Noise("bad key length".into()))?;
    Ok((private, public))
}

/// The X25519 public key of `private` (for key files that store only the private half).
pub fn x25519_public(private: &[u8; 32]) -> Result<[u8; 32], WireError> {
    use snow::resolvers::CryptoResolver;
    let mut dh = snow::resolvers::DefaultResolver
        .resolve_dh(&snow::params::DHChoice::Curve25519)
        .ok_or_else(|| WireError::Noise("no X25519 implementation".into()))?;
    dh.set(private);
    dh.pubkey()
        .try_into()
        .map_err(|_| WireError::Noise("bad key length".into()))
}

fn params() -> Result<snow::params::NoiseParams, WireError> {
    NOISE_PARAMS.parse().map_err(WireError::from)
}

/// IK is one round trip: initiator writes, responder reads and writes, initiator reads.
pub struct NoiseHandshake {
    state: snow::HandshakeState,
}

impl std::fmt::Debug for NoiseHandshake {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("NoiseHandshake")
            .field("initiator", &self.state.is_initiator())
            .finish()
    }
}

impl NoiseHandshake {
    pub fn initiator(keys: &NoiseKeys) -> Result<Self, WireError> {
        let remote = keys
            .remote_public
            .ok_or_else(|| WireError::Noise("IK initiator needs the remote static key".into()))?;
        let state = snow::Builder::new(params()?)
            .local_private_key(&keys.local_private)?
            .remote_public_key(&remote)?
            .psk(2, &keys.psk)?
            .prologue(&keys.prologue)?
            .build_initiator()?;
        Ok(Self { state })
    }

    pub fn responder(keys: &NoiseKeys) -> Result<Self, WireError> {
        let state = snow::Builder::new(params()?)
            .local_private_key(&keys.local_private)?
            .psk(2, &keys.psk)?
            .prologue(&keys.prologue)?
            .build_responder()?;
        Ok(Self { state })
    }

    pub fn write_message(&mut self, payload: &[u8]) -> Result<Vec<u8>, WireError> {
        let mut out = vec![0u8; MAX_NOISE_MSG];
        let n = self.state.write_message(payload, &mut out)?;
        out.truncate(n);
        Ok(out)
    }

    pub fn read_message(&mut self, message: &[u8]) -> Result<Vec<u8>, WireError> {
        let mut out = vec![0u8; MAX_NOISE_MSG];
        let n = self.state.read_message(message, &mut out)?;
        out.truncate(n);
        Ok(out)
    }

    /// The peer's static key, available to the responder after the first message. The daemon
    /// maps it to a principal (enrolled device or member).
    pub fn remote_static(&self) -> Option<[u8; 32]> {
        self.state
            .get_remote_static()
            .and_then(|k| k.try_into().ok())
    }

    pub fn is_finished(&self) -> bool {
        self.state.is_handshake_finished()
    }

    /// Handshake hash, the input for the SAS shown on both screens when enrolling an owner
    /// device.
    pub fn handshake_hash(&self) -> Vec<u8> {
        self.state.get_handshake_hash().to_vec()
    }

    pub fn into_session(self) -> Result<NoiseSession, WireError> {
        Ok(NoiseSession {
            state: self.state.into_transport_mode()?,
        })
    }
}

pub struct NoiseSession {
    state: snow::TransportState,
}

impl std::fmt::Debug for NoiseSession {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("NoiseSession").finish_non_exhaustive()
    }
}

impl NoiseSession {
    /// Encrypts one message (≤ `MAX_NOISE_MSG - TAG_LEN` bytes) and appends it to `out`.
    pub fn encrypt(&mut self, plaintext: &[u8], out: &mut Vec<u8>) -> Result<(), WireError> {
        let start = out.len();
        out.resize(start + plaintext.len() + TAG_LEN, 0);
        let n = self.state.write_message(plaintext, &mut out[start..])?;
        out.truncate(start + n);
        Ok(())
    }

    pub fn decrypt(&mut self, message: &[u8], out: &mut Vec<u8>) -> Result<(), WireError> {
        let start = out.len();
        out.resize(start + message.len(), 0);
        let n = self.state.read_message(message, &mut out[start..])?;
        out.truncate(start + n);
        Ok(())
    }

    pub fn remote_static(&self) -> Option<[u8; 32]> {
        self.state
            .get_remote_static()
            .and_then(|k| k.try_into().ok())
    }
}

/// A Noise session over a byte stream. Each Noise message travels as `u16 len | ciphertext`;
/// the relay WebSocket already frames messages, but the same stream must also work over direct
/// TCP and in-memory pipes, so the length prefix is part of the stream format everywhere.
pub struct NoiseStream<T> {
    inner: T,
    session: NoiseSession,
    handshake_hash: Vec<u8>,
    rx_cipher: Vec<u8>,
    rx_plain: Vec<u8>,
    rx_plain_pos: usize,
    tx: Vec<u8>,
    tx_pos: usize,
    scratch: Box<[u8]>,
    peer: PeerInfo,
}

impl<T> std::fmt::Debug for NoiseStream<T> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("NoiseStream")
            .field("peer", &self.peer)
            .finish_non_exhaustive()
    }
}

async fn write_msg<T: AsyncWrite + Unpin>(io: &mut T, msg: &[u8]) -> Result<(), WireError> {
    let len = u16::try_from(msg.len()).map_err(|_| WireError::Noise("message too long".into()))?;
    io.write_all(&len.to_be_bytes()).await?;
    io.write_all(msg).await?;
    io.flush().await?;
    Ok(())
}

async fn read_msg<T: AsyncRead + Unpin>(io: &mut T) -> Result<Vec<u8>, WireError> {
    let len = io.read_u16().await?;
    let mut msg = vec![0u8; usize::from(len)];
    io.read_exact(&mut msg).await?;
    Ok(msg)
}

impl<T: AsyncRead + AsyncWrite + Unpin> NoiseStream<T> {
    /// Runs the initiator side of the handshake. `payload` rides in the first message
    /// (encrypted to the daemon's static key, so a Hello costs no extra round trip); returns
    /// the responder's payload too. Callers bound the handshake with a timeout.
    pub async fn connect(
        mut io: T,
        keys: &NoiseKeys,
        payload: &[u8],
    ) -> Result<(Self, Vec<u8>), WireError> {
        let mut hs = NoiseHandshake::initiator(keys)?;
        write_msg(&mut io, &hs.write_message(payload)?).await?;
        let reply = hs.read_message(&read_msg(&mut io).await?)?;
        Ok((Self::from_handshake(io, hs)?, reply))
    }

    /// Runs the responder side: reads the initiator's message, answers with `reply`, and
    /// returns the initiator's payload. Check [`NoiseStream::remote_static`] against enrolled
    /// keys before trusting anything else.
    pub async fn accept(
        mut io: T,
        keys: &NoiseKeys,
        reply: &[u8],
    ) -> Result<(Self, Vec<u8>), WireError> {
        let mut hs = NoiseHandshake::responder(keys)?;
        let payload = hs.read_message(&read_msg(&mut io).await?)?;
        write_msg(&mut io, &hs.write_message(reply)?).await?;
        Ok((Self::from_handshake(io, hs)?, payload))
    }

    fn from_handshake(inner: T, hs: NoiseHandshake) -> Result<Self, WireError> {
        let handshake_hash = hs.handshake_hash();
        Ok(Self {
            inner,
            session: hs.into_session()?,
            handshake_hash,
            rx_cipher: Vec::new(),
            rx_plain: Vec::new(),
            rx_plain_pos: 0,
            tx: Vec::new(),
            tx_pos: 0,
            scratch: vec![0u8; 16 * 1024].into_boxed_slice(),
            peer: PeerInfo::Relay,
        })
    }

    pub fn remote_static(&self) -> Option<[u8; 32]> {
        self.session.remote_static()
    }

    /// Replaces the default [`PeerInfo::Relay`] with what the responder learned (M5: the relay
    /// connector sets [`PeerInfo::Noise`] before handing the stream to the daemon).
    pub fn set_peer(&mut self, peer: PeerInfo) {
        self.peer = peer;
    }

    /// Input for the SAS shown when enrolling an owner device.
    pub fn handshake_hash(&self) -> &[u8] {
        &self.handshake_hash
    }

    /// Writes buffered ciphertext; `Ready(Ok)` once all of it reached `inner`.
    fn poll_drain(&mut self, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        while self.tx_pos < self.tx.len() {
            let n = ready!(Pin::new(&mut self.inner).poll_write(cx, &self.tx[self.tx_pos..]))?;
            if n == 0 {
                return Poll::Ready(Err(io::ErrorKind::WriteZero.into()));
            }
            self.tx_pos += n;
        }
        self.tx.clear();
        self.tx_pos = 0;
        Poll::Ready(Ok(()))
    }

    /// Moves one complete Noise message from `rx_cipher` into `rx_plain`, if there is one.
    fn decrypt_one(&mut self) -> io::Result<bool> {
        let Some(&[hi, lo]) = self.rx_cipher.get(..2) else {
            return Ok(false);
        };
        let len = usize::from(u16::from_be_bytes([hi, lo]));
        if self.rx_cipher.len() < 2 + len {
            return Ok(false);
        }
        self.rx_plain.clear();
        self.rx_plain_pos = 0;
        self.session
            .decrypt(&self.rx_cipher[2..2 + len], &mut self.rx_plain)
            .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e.to_string()))?;
        self.rx_cipher.drain(..2 + len);
        Ok(true)
    }
}

impl<T: AsyncRead + AsyncWrite + Unpin> AsyncRead for NoiseStream<T> {
    fn poll_read(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        let this = self.get_mut();
        loop {
            if this.rx_plain_pos < this.rx_plain.len() {
                let avail = &this.rx_plain[this.rx_plain_pos..];
                let n = avail.len().min(buf.remaining());
                buf.put_slice(&avail[..n]);
                this.rx_plain_pos += n;
                return Poll::Ready(Ok(()));
            }
            if this.decrypt_one()? {
                continue;
            }
            let mut rb = ReadBuf::new(&mut this.scratch);
            ready!(Pin::new(&mut this.inner).poll_read(cx, &mut rb))?;
            if rb.filled().is_empty() {
                return Poll::Ready(if this.rx_cipher.is_empty() {
                    Ok(())
                } else {
                    Err(io::ErrorKind::UnexpectedEof.into())
                });
            }
            this.rx_cipher.extend_from_slice(rb.filled());
        }
    }
}

impl<T: AsyncRead + AsyncWrite + Unpin> AsyncWrite for NoiseStream<T> {
    fn poll_write(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<io::Result<usize>> {
        let this = self.get_mut();
        // At most one message stays buffered: earlier ciphertext must leave first.
        ready!(this.poll_drain(cx))?;
        if buf.is_empty() {
            return Poll::Ready(Ok(0));
        }
        let n = buf.len().min(MAX_NOISE_PLAINTEXT);
        let len = (n + TAG_LEN) as u16;
        this.tx.extend_from_slice(&len.to_be_bytes());
        this.session
            .encrypt(&buf[..n], &mut this.tx)
            .map_err(|e| io::Error::other(e.to_string()))?;
        // Start writing now; anything left goes out on the next write or flush.
        if let Poll::Ready(Err(e)) = this.poll_drain(cx) {
            return Poll::Ready(Err(e));
        }
        Poll::Ready(Ok(n))
    }

    fn poll_flush(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        let this = self.get_mut();
        ready!(this.poll_drain(cx))?;
        Pin::new(&mut this.inner).poll_flush(cx)
    }

    fn poll_shutdown(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        let this = self.get_mut();
        ready!(this.poll_drain(cx))?;
        Pin::new(&mut this.inner).poll_shutdown(cx)
    }
}

impl<T> Transport for NoiseStream<T>
where
    T: AsyncRead + AsyncWrite + Send + Unpin + 'static,
{
    fn peer(&self) -> &PeerInfo {
        &self.peer
    }
}

// ---- M5 relay: message-based Noise transport (`docs/M5-INTERFACES.md` §3.4)

/// Transport messages one session may send per direction before it must close and reconnect
/// with a fresh handshake (no in-band rekey in v1; `tandem_proto::relay::MAX_NOISE_MESSAGES`).
pub const MAX_NOISE_MESSAGES: u64 = 1 << 32;

/// What a [`NoiseMessages`] stream runs on: something that already frames messages (the relay's
/// client WebSocket, or one `conn_id` of the daemon's relay socket), so no length prefix is
/// added. Each message is one Noise transport message (≤ [`MAX_NOISE_MSG`] bytes).
pub trait MessagePipe: Send + Unpin + 'static {
    /// The next ciphertext message; `Ok(None)` is a clean end.
    fn poll_recv(&mut self, cx: &mut Context<'_>) -> Poll<io::Result<Option<Vec<u8>>>>;
    /// Ready to take one message of `len` bytes (splice credit, socket buffer).
    fn poll_ready(&mut self, cx: &mut Context<'_>, len: usize) -> Poll<io::Result<()>>;
    /// Queues one message; only after `poll_ready` returned `Ready(Ok)` for its length.
    fn send(&mut self, message: Vec<u8>) -> io::Result<()>;
    fn poll_flush(&mut self, cx: &mut Context<'_>) -> Poll<io::Result<()>>;
    fn poll_close(&mut self, cx: &mut Context<'_>) -> Poll<io::Result<()>>;
    /// A received message of `len` bytes was decrypted and handed up (the daemon's splice
    /// returns that much `WINDOW` credit to the relay here).
    fn consumed(&mut self, len: usize) {
        let _ = len;
    }
    /// [`MAX_NOISE_MESSAGES`] reached: close so that the peer reconnects (`CLOSE rekey`).
    fn rekey(&mut self) {}
}

/// A finished Noise session over a [`MessagePipe`], as a byte stream for the L2 link: each
/// write becomes one transport message (at most [`MAX_NOISE_PLAINTEXT`] bytes of it), each
/// received message is decrypted and read out in order. With [`NoiseMessages::dead_after`],
/// a read fails with `TimedOut` when nothing arrived for that long (relay connections: the mux
/// PINGs every 10 s, so silence for 25 s means the path is gone).
pub struct NoiseMessages<P> {
    pipe: P,
    session: NoiseSession,
    peer: PeerInfo,
    rx_plain: Vec<u8>,
    rx_pos: usize,
    received: u64,
    sent: u64,
    dead_after: Option<std::time::Duration>,
    dead: Option<Pin<Box<tokio::time::Sleep>>>,
}

impl<P> std::fmt::Debug for NoiseMessages<P> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("NoiseMessages")
            .field("peer", &self.peer)
            .field("received", &self.received)
            .field("sent", &self.sent)
            .finish_non_exhaustive()
    }
}

impl<P: MessagePipe> NoiseMessages<P> {
    pub fn new(pipe: P, session: NoiseSession, peer: PeerInfo) -> Self {
        Self {
            pipe,
            session,
            peer,
            rx_plain: Vec::new(),
            rx_pos: 0,
            received: 0,
            sent: 0,
            dead_after: None,
            dead: None,
        }
    }

    /// Fails reads after `after` without any incoming message.
    pub fn dead_after(mut self, after: std::time::Duration) -> Self {
        self.dead_after = Some(after);
        self.dead = Some(Box::pin(tokio::time::sleep(after)));
        self
    }

    pub fn pipe(&self) -> &P {
        &self.pipe
    }

    /// Messages received and sent so far.
    pub fn counts(&self) -> (u64, u64) {
        (self.received, self.sent)
    }

    fn heard(&mut self) {
        if let (Some(after), Some(dead)) = (self.dead_after, self.dead.as_mut()) {
            dead.as_mut().reset(tokio::time::Instant::now() + after);
        }
    }
}

impl<P: MessagePipe> AsyncRead for NoiseMessages<P> {
    fn poll_read(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        let this = self.get_mut();
        loop {
            if this.rx_pos < this.rx_plain.len() {
                let avail = &this.rx_plain[this.rx_pos..];
                let n = avail.len().min(buf.remaining());
                buf.put_slice(&avail[..n]);
                this.rx_pos += n;
                return Poll::Ready(Ok(()));
            }
            match this.pipe.poll_recv(cx) {
                Poll::Ready(Ok(Some(msg))) => {
                    this.heard();
                    this.received += 1;
                    if this.received > MAX_NOISE_MESSAGES {
                        return Poll::Ready(Err(io::Error::new(
                            io::ErrorKind::InvalidData,
                            "noise message limit exceeded",
                        )));
                    }
                    this.rx_plain.clear();
                    this.rx_pos = 0;
                    this.session
                        .decrypt(&msg, &mut this.rx_plain)
                        .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e.to_string()))?;
                    this.pipe.consumed(msg.len());
                }
                Poll::Ready(Ok(None)) => return Poll::Ready(Ok(())),
                Poll::Ready(Err(e)) => return Poll::Ready(Err(e)),
                Poll::Pending => {
                    if let Some(dead) = this.dead.as_mut()
                        && dead.as_mut().poll(cx).is_ready()
                    {
                        return Poll::Ready(Err(io::Error::new(
                            io::ErrorKind::TimedOut,
                            "nothing heard from the peer",
                        )));
                    }
                    return Poll::Pending;
                }
            }
        }
    }
}

impl<P: MessagePipe> AsyncWrite for NoiseMessages<P> {
    fn poll_write(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<io::Result<usize>> {
        let this = self.get_mut();
        if buf.is_empty() {
            return Poll::Ready(Ok(0));
        }
        if this.sent >= MAX_NOISE_MESSAGES {
            this.pipe.rekey();
            return Poll::Ready(Err(io::Error::new(
                io::ErrorKind::ConnectionAborted,
                "noise message limit reached; reconnect for fresh keys",
            )));
        }
        let n = buf.len().min(MAX_NOISE_PLAINTEXT);
        ready!(this.pipe.poll_ready(cx, n + TAG_LEN))?;
        let mut msg = Vec::with_capacity(n + TAG_LEN);
        this.session
            .encrypt(&buf[..n], &mut msg)
            .map_err(|e| io::Error::other(e.to_string()))?;
        this.pipe.send(msg)?;
        this.sent += 1;
        Poll::Ready(Ok(n))
    }

    fn poll_flush(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        self.get_mut().pipe.poll_flush(cx)
    }

    fn poll_shutdown(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        self.get_mut().pipe.poll_close(cx)
    }
}

impl<P: MessagePipe> Transport for NoiseMessages<P> {
    fn peer(&self) -> &PeerInfo {
        &self.peer
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn public_key_derives_from_private() {
        let (private, public) = generate_keypair().unwrap();
        assert_eq!(x25519_public(&private).unwrap(), public);
    }
    use tokio::io::DuplexStream;

    fn pair(psk_b: [u8; 32]) -> (NoiseKeys, NoiseKeys, [u8; 32]) {
        let (cpriv, cpub) = generate_keypair().unwrap();
        let (dpriv, dpub) = generate_keypair().unwrap();
        let prologue = prologue("01KBGR4F01E40R2081040G2081", "relay.example");
        let client = NoiseKeys {
            local_private: cpriv,
            remote_public: Some(dpub),
            psk: [7; 32],
            prologue: prologue.clone(),
        };
        let daemon = NoiseKeys {
            local_private: dpriv,
            remote_public: None,
            psk: psk_b,
            prologue,
        };
        (client, daemon, cpub)
    }

    #[test]
    fn ikpsk2_handshake_then_transport() {
        let (ck, dk, cpub) = pair([7; 32]);
        let mut c = NoiseHandshake::initiator(&ck).unwrap();
        let mut d = NoiseHandshake::responder(&dk).unwrap();
        let m1 = c.write_message(b"hello").unwrap();
        assert_eq!(d.read_message(&m1).unwrap(), b"hello");
        assert_eq!(d.remote_static(), Some(cpub));
        let m2 = d.write_message(b"welcome").unwrap();
        assert_eq!(c.read_message(&m2).unwrap(), b"welcome");
        assert!(c.is_finished() && d.is_finished());
        assert_eq!(c.handshake_hash(), d.handshake_hash());

        let (mut c, mut d) = (c.into_session().unwrap(), d.into_session().unwrap());
        let mut wire = Vec::new();
        c.encrypt(b"frame", &mut wire).unwrap();
        assert_eq!(wire.len(), 5 + TAG_LEN);
        let mut plain = Vec::new();
        d.decrypt(&wire, &mut plain).unwrap();
        assert_eq!(plain, b"frame");
        // Replaying the same ciphertext fails: nonces only move forward.
        assert!(d.decrypt(&wire, &mut Vec::new()).is_err());
    }

    #[test]
    fn wrong_psk_fails_the_handshake() {
        let (ck, dk, _) = pair([8; 32]);
        let mut c = NoiseHandshake::initiator(&ck).unwrap();
        let mut d = NoiseHandshake::responder(&dk).unwrap();
        // psk2 mixes the key in at the end of the responder's message, so the mismatch shows
        // when the initiator reads it.
        let m1 = c.write_message(b"").unwrap();
        d.read_message(&m1).unwrap();
        let m2 = d.write_message(b"").unwrap();
        assert!(c.read_message(&m2).is_err());
    }

    #[test]
    fn initiator_requires_remote_key() {
        let (mut ck, _, _) = pair([7; 32]);
        ck.remote_public = None;
        assert!(NoiseHandshake::initiator(&ck).is_err());
    }

    async fn stream_pair(
        ck: NoiseKeys,
        dk: NoiseKeys,
    ) -> Result<
        (
            NoiseStream<tokio::io::DuplexStream>,
            NoiseStream<tokio::io::DuplexStream>,
        ),
        WireError,
    > {
        let (a, b) = tokio::io::duplex(8 * 1024);
        let daemon = tokio::spawn(async move { NoiseStream::accept(b, &dk, b"").await });
        let client = NoiseStream::connect(a, &ck, b"").await;
        let daemon = daemon.await.unwrap();
        Ok((client?.0, daemon?.0))
    }

    #[tokio::test]
    async fn stream_carries_writes_larger_than_one_noise_message() {
        let (ck, dk, _) = pair([7; 32]);
        let (mut c, mut d) = stream_pair(ck, dk).await.unwrap();
        let data: Vec<u8> = (0..300_000u32).map(|i| (i * 7) as u8).collect();
        let expected = data.clone();
        let writer = tokio::spawn(async move {
            c.write_all(&data).await.unwrap();
            c.shutdown().await.unwrap();
        });
        let mut got = Vec::new();
        d.read_to_end(&mut got).await.unwrap();
        writer.await.unwrap();
        assert_eq!(got, expected);
    }

    #[tokio::test]
    async fn stream_rejects_a_mismatched_prologue() {
        let (ck, mut dk, _) = pair([7; 32]);
        dk.prologue = prologue("01KBGR4F01E40R2081040G2081", "evil.example");
        assert!(stream_pair(ck, dk).await.is_err());
    }

    /// Handshakes in memory, then gives the daemon a stream whose raw input the test writes.
    fn raw_daemon() -> (NoiseSession, NoiseStream<DuplexStream>, DuplexStream) {
        let (ck, dk, _) = pair([7; 32]);
        let mut c = NoiseHandshake::initiator(&ck).unwrap();
        let mut d = NoiseHandshake::responder(&dk).unwrap();
        d.read_message(&c.write_message(b"").unwrap()).unwrap();
        c.read_message(&d.write_message(b"").unwrap()).unwrap();
        let (raw, io) = tokio::io::duplex(8 * 1024);
        (
            c.into_session().unwrap(),
            NoiseStream::from_handshake(io, d).unwrap(),
            raw,
        )
    }

    fn sealed(c: &mut NoiseSession, plain: &[u8]) -> Vec<u8> {
        let mut msg = ((plain.len() + TAG_LEN) as u16).to_be_bytes().to_vec();
        c.encrypt(plain, &mut msg).unwrap();
        msg
    }

    #[tokio::test]
    async fn stream_detects_tampering_and_truncation() {
        let (mut c, mut d, mut raw) = raw_daemon();
        let mut msg = sealed(&mut c, b"transfer");
        *msg.last_mut().unwrap() ^= 1;
        raw.write_all(&msg).await.unwrap();
        let err = d.read(&mut [0u8; 64]).await.unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::InvalidData);

        // A stream cut inside a message is an error, not a clean end.
        let (mut c, mut d, mut raw) = raw_daemon();
        let msg = sealed(&mut c, b"partial");
        raw.write_all(&msg[..msg.len() - 3]).await.unwrap();
        drop(raw);
        let err = d.read(&mut [0u8; 64]).await.unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::UnexpectedEof);
    }
}

#[cfg(test)]
mod psk_tests {
    use super::*;

    #[test]
    fn psks_are_domain_separated_and_bound_to_the_id() {
        let s = [7u8; 32];
        let pairing = derive_psk(&s, &PskRef::Pairing("A".into()));
        assert_ne!(pairing, derive_psk(&s, &PskRef::Invite("A".into())));
        assert_ne!(pairing, derive_psk(&s, &PskRef::Device("A".into())));
        assert_ne!(pairing, derive_psk(&s, &PskRef::Pairing("B".into())));
        assert_eq!(pairing, derive_psk(&s, &PskRef::Pairing("A".into())));
    }

    #[test]
    fn sas_is_six_crockford_chars() {
        let a = sas_code(&[1; 32]);
        assert_eq!(a.len(), 6);
        assert!(
            a.bytes()
                .all(|b| b"0123456789ABCDEFGHJKMNPQRSTVWXYZ".contains(&b))
        );
        assert_ne!(a, sas_code(&[2; 32]));
    }

    #[test]
    fn pairing_handshake_with_derived_psk_gives_equal_sas() {
        let (dpriv, dpub) = generate_keypair().unwrap();
        let (cpriv, _) = generate_keypair().unwrap();
        let psk = derive_psk(&[3; 32], &PskRef::Pairing("P".into()));
        let pro = prologue("D", "relay.example");
        let mut i = NoiseHandshake::initiator(&NoiseKeys {
            local_private: cpriv,
            remote_public: Some(dpub),
            psk,
            prologue: pro.clone(),
        })
        .unwrap();
        let mut r = NoiseHandshake::responder(&NoiseKeys {
            local_private: dpriv,
            remote_public: None,
            psk,
            prologue: pro,
        })
        .unwrap();
        let m1 = i.write_message(&[]).unwrap();
        r.read_message(&m1).unwrap();
        let m2 = r.write_message(&[]).unwrap();
        i.read_message(&m2).unwrap();
        assert_eq!(sas_code(&i.handshake_hash()), sas_code(&r.handshake_hash()));
    }
}

#[cfg(test)]
mod message_tests {
    use super::*;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use tokio::sync::mpsc;

    /// An in-memory pipe with a fixed send credit that `consumed` on the other side refills.
    struct ChanPipe {
        rx: mpsc::UnboundedReceiver<Vec<u8>>,
        tx: mpsc::UnboundedSender<Vec<u8>>,
        credit: Arc<AtomicUsize>,
        peer_credit: Arc<AtomicUsize>,
        waker: Arc<futures::task::AtomicWaker>,
        peer_waker: Arc<futures::task::AtomicWaker>,
        rekeyed: Arc<AtomicUsize>,
    }

    impl MessagePipe for ChanPipe {
        fn poll_recv(&mut self, cx: &mut Context<'_>) -> Poll<io::Result<Option<Vec<u8>>>> {
            self.rx.poll_recv(cx).map(Ok)
        }
        fn poll_ready(&mut self, cx: &mut Context<'_>, len: usize) -> Poll<io::Result<()>> {
            self.waker.register(cx.waker());
            if self.credit.load(Ordering::SeqCst) >= len {
                Poll::Ready(Ok(()))
            } else {
                Poll::Pending
            }
        }
        fn send(&mut self, message: Vec<u8>) -> io::Result<()> {
            self.credit.fetch_sub(message.len(), Ordering::SeqCst);
            self.tx
                .send(message)
                .map_err(|_| io::Error::from(io::ErrorKind::BrokenPipe))
        }
        fn poll_flush(&mut self, _cx: &mut Context<'_>) -> Poll<io::Result<()>> {
            Poll::Ready(Ok(()))
        }
        fn poll_close(&mut self, _cx: &mut Context<'_>) -> Poll<io::Result<()>> {
            Poll::Ready(Ok(()))
        }
        fn consumed(&mut self, len: usize) {
            self.peer_credit.fetch_add(len, Ordering::SeqCst);
            self.peer_waker.wake();
        }
        fn rekey(&mut self) {
            self.rekeyed.fetch_add(1, Ordering::SeqCst);
        }
    }

    fn sessions() -> (NoiseSession, NoiseSession, Vec<u8>) {
        let (cpriv, _) = generate_keypair().unwrap();
        let (dpriv, dpub) = generate_keypair().unwrap();
        let psk = derive_psk(&[5; 32], &PskRef::Device("X".into()));
        let pro = prologue("D", "relay.example");
        let mut i = NoiseHandshake::initiator(&NoiseKeys {
            local_private: cpriv,
            remote_public: Some(dpub),
            psk,
            prologue: pro.clone(),
        })
        .unwrap();
        let mut r = NoiseHandshake::responder(&NoiseKeys {
            local_private: dpriv,
            remote_public: None,
            psk,
            prologue: pro,
        })
        .unwrap();
        r.read_message(&i.write_message(&[]).unwrap()).unwrap();
        i.read_message(&r.write_message(&[]).unwrap()).unwrap();
        let h = i.handshake_hash();
        (i.into_session().unwrap(), r.into_session().unwrap(), h)
    }

    fn pipes(credit: usize) -> (ChanPipe, ChanPipe) {
        let (atx, arx) = mpsc::unbounded_channel();
        let (btx, brx) = mpsc::unbounded_channel();
        let (ac, bc) = (
            Arc::new(AtomicUsize::new(credit)),
            Arc::new(AtomicUsize::new(credit)),
        );
        let (aw, bw) = (Arc::default(), Arc::default());
        let a = ChanPipe {
            rx: brx,
            tx: atx,
            credit: ac.clone(),
            peer_credit: bc.clone(),
            waker: Arc::clone(&aw),
            peer_waker: Arc::clone(&bw),
            rekeyed: Arc::default(),
        };
        let b = ChanPipe {
            rx: arx,
            tx: btx,
            credit: bc,
            peer_credit: ac,
            waker: bw,
            peer_waker: aw,
            rekeyed: Arc::default(),
        };
        (a, b)
    }

    #[tokio::test]
    async fn messages_carry_a_large_stream_under_small_credit() {
        let (cs, ds, _) = sessions();
        // Room for about two full messages: the writer must wait for the reader's credit.
        let (a, b) = pipes(2 * MAX_NOISE_MSG);
        let mut c = NoiseMessages::new(a, cs, PeerInfo::Memory);
        let mut d = NoiseMessages::new(b, ds, PeerInfo::Memory);
        let data: Vec<u8> = (0..1_000_000u32).map(|i| (i * 31) as u8).collect();
        let expected = data.clone();
        let writer = tokio::spawn(async move {
            c.write_all(&data).await.unwrap();
            c.flush().await.unwrap();
            c
        });
        let mut got = vec![0u8; expected.len()];
        d.read_exact(&mut got).await.unwrap();
        assert_eq!(got, expected);
        let c = writer.await.unwrap();
        assert!(c.counts().1 >= 16, "{:?}", c.counts());
        // Every message stayed within Noise's limit.
        assert!(1_000_000usize.div_ceil(MAX_NOISE_PLAINTEXT) as u64 <= c.counts().1);
    }

    #[tokio::test]
    async fn silence_past_dead_after_fails_the_read() {
        let (_cs, ds, _) = sessions();
        let (a, b) = pipes(MAX_NOISE_MSG);
        let mut d = NoiseMessages::new(b, ds, PeerInfo::Memory)
            .dead_after(std::time::Duration::from_millis(200));
        let err = d.read(&mut [0u8; 16]).await.unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::TimedOut);
        drop(a);
    }

    #[tokio::test]
    async fn the_message_limit_closes_instead_of_rekeying() {
        let (cs, _ds, _) = sessions();
        let (a, _b) = pipes(MAX_NOISE_MSG);
        let rekeyed = a.rekeyed.clone();
        let mut c = NoiseMessages::new(a, cs, PeerInfo::Memory);
        c.sent = MAX_NOISE_MESSAGES;
        let err = c.write(b"x").await.unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::ConnectionAborted);
        assert_eq!(rekeyed.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn tampered_messages_fail() {
        let (mut cs, ds, _) = sessions();
        let (a, b) = pipes(MAX_NOISE_MSG);
        let mut d = NoiseMessages::new(b, ds, PeerInfo::Memory);
        let mut msg = Vec::new();
        cs.encrypt(b"hello", &mut msg).unwrap();
        msg[0] ^= 1;
        a.tx.send(msg).unwrap();
        let err = d.read(&mut [0u8; 16]).await.unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::InvalidData);
    }
}
