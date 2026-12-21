//! One client spliced through the relay (`docs/M5-INTERFACES.md` §3.1, §3.4): the relay's
//! `OPEN` names the psk (grant claims), the daemon loads it from the
//! [`crate::trust::TrustDirectory`] **before** reading Noise message 1, runs the IKpsk2
//! responder, and serves the finished session like any other connection
//! ([`Daemon::serve`] with [`PeerInfo::Noise`]).
//!
//! Flow control per conn: `DATA` toward the relay spends credit that starts at
//! [`SPLICE_WINDOW`] and comes back in `WINDOW` frames once the relay wrote the bytes to the
//! client, so the [`MessagePipe`] reports "ready" only while there is credit (at most 128 KiB
//! of this conn's bytes sit in the relay; the rest waits in the daemon's own scheduler). Toward
//! the daemon, credit is returned as the Noise reader consumes each message; a relay that
//! sends past it is a protocol error for that conn only.

use std::collections::HashMap;
use std::io;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::task::{Context, Poll};
use std::time::Duration;

use futures::task::AtomicWaker;
use parking_lot::Mutex;
use tandem_mux::mux::DEAD_AFTER_RELAY_MS;
use tandem_proto::relay::{OpenInfo, SPLICE_WINDOW, SpliceClose, SpliceFrame, SpliceKind};
use tandem_wire::noise::{MessagePipe, PskRef};
use tokio::sync::mpsc;

use super::DaemonIdentity;
use crate::daemon::Daemon;

/// Time a spliced client has to send Noise message 1 after `OPEN`.
const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(10);

/// What the socket writer sends.
#[derive(Debug)]
pub enum Out {
    Frame(SpliceFrame),
    Text(String),
    Ping,
    Close,
}

static SOCKET_IDS: AtomicU64 = AtomicU64::new(1);

/// Conn ids are per socket; old and new sockets coexist during the hourly hand-over.
pub fn next_socket_id() -> u64 {
    SOCKET_IDS.fetch_add(1, Ordering::Relaxed)
}

pub fn send_close(out: &mpsc::UnboundedSender<Out>, conn_id: u32, code: SpliceClose, why: &str) {
    let mut payload = (code as u16).to_be_bytes().to_vec();
    payload.extend_from_slice(&why.as_bytes()[..why.len().min(120)]);
    let _ = out.send(Out::Frame(SpliceFrame {
        kind: SpliceKind::Close,
        conn_id,
        payload,
    }));
}

/// Credit and liveness shared by a conn's pipe and the socket reader.
#[derive(Debug)]
pub struct Entry {
    /// `DATA` payloads from the relay, in order.
    to_conn: Mutex<Option<mpsc::UnboundedSender<Vec<u8>>>>,
    rx: Mutex<Option<mpsc::UnboundedReceiver<Vec<u8>>>>,
    /// Bytes we may still send toward the relay (the writer waits on `waker`).
    tx_credit: AtomicU32,
    /// Bytes the relay sent that the conn has not consumed yet (≤ [`SPLICE_WINDOW`]).
    rx_outstanding: AtomicU32,
    waker: AtomicWaker,
    /// The relay closed the conn (or its socket died): stop sending.
    closed: AtomicBool,
}

type ConnMap = HashMap<(u64, u32), Arc<Entry>>;

/// Every live conn of the link, keyed by `(socket, conn_id)`.
#[derive(Debug, Clone, Default)]
pub struct Conns {
    map: Arc<Mutex<ConnMap>>,
}

impl Conns {
    pub fn len(&self) -> usize {
        self.map.lock().len()
    }

    pub fn is_empty(&self) -> bool {
        self.map.lock().is_empty()
    }

    pub fn insert(
        &self,
        socket: u64,
        conn_id: u32,
        _out: mpsc::UnboundedSender<Out>,
    ) -> Arc<Entry> {
        let (to_conn, rx) = mpsc::unbounded_channel();
        let entry = Arc::new(Entry {
            to_conn: Mutex::new(Some(to_conn)),
            rx: Mutex::new(Some(rx)),
            tx_credit: AtomicU32::new(SPLICE_WINDOW),
            rx_outstanding: AtomicU32::new(0),
            waker: AtomicWaker::new(),
            closed: AtomicBool::new(false),
        });
        if let Some(old) = self.map.lock().insert((socket, conn_id), entry.clone()) {
            old.close();
        }
        entry
    }

    /// A `DATA` frame: hand it to the conn, enforcing the credit we granted.
    pub fn data(&self, socket: u64, conn_id: u32, payload: Vec<u8>) -> Result<(), &'static str> {
        let Some(entry) = self.map.lock().get(&(socket, conn_id)).cloned() else {
            // Raced our own CLOSE: drop it.
            return Ok(());
        };
        let len = u32::try_from(payload.len()).map_err(|_| "oversized data")?;
        let before = entry.rx_outstanding.fetch_add(len, Ordering::SeqCst);
        if before.saturating_add(len) > SPLICE_WINDOW {
            entry.close();
            return Err("credit");
        }
        if let Some(tx) = entry.to_conn.lock().as_ref() {
            let _ = tx.send(payload);
        }
        Ok(())
    }

    pub fn window(&self, socket: u64, conn_id: u32, n: u32) {
        if let Some(entry) = self.map.lock().get(&(socket, conn_id)) {
            entry.tx_credit.fetch_add(n, Ordering::SeqCst);
            entry.waker.wake();
        }
    }

    pub fn closed_by_relay(&self, socket: u64, conn_id: u32) {
        if let Some(entry) = self.map.lock().remove(&(socket, conn_id)) {
            entry.close();
        }
    }

    pub fn remove(&self, socket: u64, conn_id: u32) {
        if let Some(entry) = self.map.lock().remove(&(socket, conn_id)) {
            entry.close();
        }
    }
}

impl Entry {
    fn close(&self) {
        self.closed.store(true, Ordering::SeqCst);
        // Dropping the sender ends the conn's reads once queued messages are read; the
        // writer wakes and sees `closed`.
        self.to_conn.lock().take();
        self.rx.lock().take();
        self.waker.wake();
    }
}

/// The [`MessagePipe`] of one conn: `DATA` in from the socket reader, `DATA`/`WINDOW`/`CLOSE`
/// out through the socket writer.
pub struct SplicePipe {
    conn_id: u32,
    socket: u64,
    rx: mpsc::UnboundedReceiver<Vec<u8>>,
    entry: Arc<Entry>,
    out: mpsc::UnboundedSender<Out>,
    conns: Conns,
    close_sent: bool,
}

impl std::fmt::Debug for SplicePipe {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SplicePipe")
            .field("conn_id", &self.conn_id)
            .finish_non_exhaustive()
    }
}

impl SplicePipe {
    fn send_close(&mut self, code: SpliceClose, why: &str) {
        if !self.close_sent && !self.entry.closed.load(Ordering::SeqCst) {
            send_close(&self.out, self.conn_id, code, why);
        }
        self.close_sent = true;
        self.conns.remove(self.socket, self.conn_id);
    }
}

impl Drop for SplicePipe {
    fn drop(&mut self) {
        self.send_close(SpliceClose::Normal, "");
    }
}

impl MessagePipe for SplicePipe {
    fn poll_recv(&mut self, cx: &mut Context<'_>) -> Poll<io::Result<Option<Vec<u8>>>> {
        self.rx.poll_recv(cx).map(Ok)
    }

    fn poll_ready(&mut self, cx: &mut Context<'_>, len: usize) -> Poll<io::Result<()>> {
        let need = u32::try_from(len).unwrap_or(u32::MAX);
        for _ in 0..2 {
            if self.entry.closed.load(Ordering::SeqCst) || self.close_sent {
                return Poll::Ready(Err(io::ErrorKind::BrokenPipe.into()));
            }
            if self.entry.tx_credit.load(Ordering::SeqCst) >= need {
                return Poll::Ready(Ok(()));
            }
            self.entry.waker.register(cx.waker());
        }
        Poll::Pending
    }

    fn send(&mut self, message: Vec<u8>) -> io::Result<()> {
        let len = u32::try_from(message.len()).map_err(|_| io::Error::other("oversized"))?;
        self.entry.tx_credit.fetch_sub(len, Ordering::SeqCst);
        self.out
            .send(Out::Frame(SpliceFrame {
                kind: SpliceKind::Data,
                conn_id: self.conn_id,
                payload: message,
            }))
            .map_err(|_| io::ErrorKind::BrokenPipe.into())
    }

    fn poll_flush(&mut self, _cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Poll::Ready(Ok(()))
    }

    fn poll_close(&mut self, _cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        self.send_close(SpliceClose::Normal, "");
        Poll::Ready(Ok(()))
    }

    fn consumed(&mut self, len: usize) {
        let len = u32::try_from(len).unwrap_or(u32::MAX);
        self.entry.rx_outstanding.fetch_sub(
            len.min(self.entry.rx_outstanding.load(Ordering::SeqCst)),
            Ordering::SeqCst,
        );
        let _ = self.out.send(Out::Frame(SpliceFrame {
            kind: SpliceKind::Window,
            conn_id: self.conn_id,
            payload: len.to_be_bytes().to_vec(),
        }));
    }

    fn rekey(&mut self) {
        self.send_close(SpliceClose::Rekey, "rekey");
    }
}

/// The psk a relay `OPEN` names.
pub fn psk_ref(info: &OpenInfo) -> PskRef {
    super::grant_psk_ref(&info.claims)
}

/// One spliced client, from `OPEN` to close.
pub struct Conn {
    pub daemon: Daemon,
    pub identity: Arc<dyn DaemonIdentity>,
    pub host: String,
    pub conn_id: u32,
    pub socket_id: u64,
    pub info: OpenInfo,
    pub entry: Arc<Entry>,
    pub out: mpsc::UnboundedSender<Out>,
    pub conns: Conns,
    pub mine: Arc<Mutex<HashMap<u32, ()>>>,
}

impl std::fmt::Debug for Conn {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Conn")
            .field("conn_id", &self.conn_id)
            .finish_non_exhaustive()
    }
}

impl Conn {
    pub async fn run(self) {
        let Some(rx) = self.entry.rx.lock().take() else {
            return;
        };
        let mut pipe = SplicePipe {
            conn_id: self.conn_id,
            socket: self.socket_id,
            rx,
            entry: self.entry.clone(),
            out: self.out.clone(),
            conns: self.conns.clone(),
            close_sent: false,
        };
        let finish = |pipe: &mut SplicePipe, why: &str| {
            pipe.send_close(SpliceClose::Handshake, why);
        };
        if self.info.claims.d != self.identity.daemon_id() {
            finish(&mut pipe, "wrong daemon");
            self.mine.lock().remove(&self.conn_id);
            return;
        }
        let psk_ref = psk_ref(&self.info);
        // IKpsk2 needs the psk in the handshake state before message 2: load it first.
        let Some(psk) = self.daemon.trust().psk_for(&psk_ref) else {
            tracing::info!(kind = ?self.info.claims.kind, "relay client refused: no psk for its grant");
            finish(&mut pipe, "unknown");
            self.mine.lock().remove(&self.conn_id);
            return;
        };
        let accepted = crate::noise_accept::respond(
            &*self.identity,
            pipe,
            psk_ref,
            Some(psk),
            &self.host,
            &self.host,
            HANDSHAKE_TIMEOUT,
            Duration::from_millis(DEAD_AFTER_RELAY_MS),
        )
        .await;
        let (stream, peer) = match accepted {
            Ok(ok) => ok,
            Err((mut pipe, why)) => {
                tracing::info!(
                    why = why.as_str(),
                    "relay client failed the Noise handshake"
                );
                finish(&mut pipe, why.as_str());
                self.mine.lock().remove(&self.conn_id);
                return;
            }
        };
        self.daemon.serve(stream, peer).await;
        self.mine.lock().remove(&self.conn_id);
    }
}
