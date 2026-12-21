//! Test peers for the relay: an in-process server, a daemon that registers with an Ed25519 key
//! and a client that presents a grant. Each peer is "pumped" (a task reads its socket, which
//! also answers WebSocket pings) unless a test wants a half-open peer.

#![allow(dead_code)]

use std::collections::HashSet;
use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;

use bytes::Bytes;
use data_encoding::BASE64URL_NOPAD;
use ed25519_dalek::{Signer, SigningKey};
use futures::{SinkExt, StreamExt};
use sha2::{Digest, Sha256};
use tandem_proto::relay::{
    ClientCtl, DaemonCtl, GRANT_CONTEXT, GrantClaims, GrantKind, RelayToClient, RelayToDaemon,
    SUBPROTOCOL, SpliceFrame, SpliceKind, register_message,
};
use tandem_relay::{Config, Relay};
use tokio::net::TcpStream;
use tokio::sync::{mpsc, oneshot};
use tokio_tungstenite::tungstenite::Message;
use tokio_tungstenite::tungstenite::client::IntoClientRequest;
use tokio_tungstenite::{MaybeTlsStream, WebSocketStream};

pub type Ws = WebSocketStream<MaybeTlsStream<TcpStream>>;

pub const TOKEN: &str = "trt_test-token";
pub const WAIT: Duration = Duration::from_secs(5);

pub fn token_hashes() -> HashSet<[u8; 32]> {
    HashSet::from([Sha256::digest(TOKEN.as_bytes()).into()])
}

/// Test config: production protocol, shrunk timers.
pub fn fast_config() -> Config {
    let mut c = Config::local(token_hashes());
    c.timers.daemon_ping = Duration::from_millis(200);
    c.timers.daemon_dead_after = Duration::from_millis(1500);
    c.timers.duplicate_probe = Duration::from_millis(400);
    c.timers.stall_after = Duration::from_millis(1500);
    c.timers.open_timeout = Duration::from_secs(2);
    c.timers.oauth_timeout = Duration::from_secs(2);
    c.timers.drain_grace = Duration::from_secs(1);
    c
}

pub struct Server {
    pub addr: SocketAddr,
    pub relay: Arc<Relay>,
    stop: Option<oneshot::Sender<()>>,
}

impl Server {
    pub async fn start(config: Config) -> Self {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let relay = Relay::new(config).unwrap();
        let (stop, rx) = oneshot::channel::<()>();
        let r = relay.clone();
        tokio::spawn(async move {
            let _ = tandem_relay::serve(listener, r, async {
                let _ = rx.await;
            })
            .await;
        });
        Self {
            addr,
            relay,
            stop: Some(stop),
        }
    }

    pub fn host(&self) -> String {
        self.addr.to_string()
    }

    pub fn drain(&mut self) {
        if let Some(s) = self.stop.take() {
            let _ = s.send(());
        }
    }
}

pub async fn connect(addr: SocketAddr, path: &str) -> Ws {
    let mut req = format!("ws://{addr}{path}").into_client_request().unwrap();
    req.headers_mut()
        .insert("Sec-WebSocket-Protocol", SUBPROTOCOL.parse().unwrap());
    let (ws, resp) = tokio_tungstenite::connect_async(req).await.unwrap();
    assert_eq!(
        resp.headers().get("sec-websocket-protocol").unwrap(),
        SUBPROTOCOL
    );
    ws
}

pub async fn next_text(ws: &mut Ws) -> String {
    loop {
        match tokio::time::timeout(WAIT, ws.next())
            .await
            .expect("timed out")
            .expect("closed")
            .unwrap()
        {
            Message::Text(t) => return t.as_str().to_owned(),
            Message::Ping(_) | Message::Pong(_) => {}
            other => panic!("expected text, got {other:?}"),
        }
    }
}

pub fn daemon_key(seed: u8) -> SigningKey {
    SigningKey::from_bytes(&[seed; 32])
}

pub fn daemon_id(key: &SigningKey) -> String {
    tandem_proto::relay::daemon_id_for(&key.verifying_key().to_bytes())
}

/// Opens `/v1/daemon`, answers the challenge, returns the socket and the relay's verdict.
pub async fn register_with(
    addr: SocketAddr,
    key: &SigningKey,
    token: &str,
    sign_host: Option<&str>,
) -> (Ws, RelayToDaemon, String) {
    let mut ws = connect(addr, "/v1/daemon").await;
    let RelayToDaemon::Challenge {
        nonce, relay_host, ..
    } = serde_json::from_str(&next_text(&mut ws).await).unwrap()
    else {
        panic!("no challenge");
    };
    let nonce = BASE64URL_NOPAD.decode(nonce.as_bytes()).unwrap();
    assert_eq!(nonce.len(), 32);
    let host = sign_host.unwrap_or(&relay_host);
    let sig = key.sign(&register_message(host, &nonce));
    let reg = DaemonCtl::Register {
        daemon_pub: BASE64URL_NOPAD.encode(&key.verifying_key().to_bytes()),
        sig: BASE64URL_NOPAD.encode(&sig.to_bytes()),
        registration_token: token.into(),
        version: "0.0.1".into(),
    };
    ws.send(Message::Text(serde_json::to_string(&reg).unwrap().into()))
        .await
        .unwrap();
    let verdict = serde_json::from_str(&next_text(&mut ws).await).unwrap();
    (ws, verdict, relay_host)
}

pub async fn register(addr: SocketAddr, key: &SigningKey) -> (Peer, String) {
    let (ws, verdict, host) = register_with(addr, key, TOKEN, None).await;
    assert!(
        matches!(verdict, RelayToDaemon::Ready { .. }),
        "{verdict:?}"
    );
    (pump(ws), host)
}

pub fn grant(key: &SigningKey, kind: GrantKind, id: &str, exp: u64) -> String {
    let claims = GrantClaims {
        v: 1,
        d: daemon_id(key),
        kind,
        id: id.into(),
        exp,
        n: BASE64URL_NOPAD.encode(&[3u8; 16]),
    };
    let head = BASE64URL_NOPAD.encode(&serde_json::to_vec(&claims).unwrap());
    let mut signed = GRANT_CONTEXT.to_vec();
    signed.extend_from_slice(head.as_bytes());
    format!(
        "{head}.{}",
        BASE64URL_NOPAD.encode(&key.sign(&signed).to_bytes())
    )
}

pub fn far_future() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs()
        + 3600
}

/// Opens `/v1/connect` and sends `open`; returns the socket and the relay's answer.
pub async fn open_client(addr: SocketAddr, daemon_id: &str, grant: &str) -> (Ws, RelayToClient) {
    let mut ws = connect(addr, &format!("/v1/connect?d={daemon_id}")).await;
    let open = ClientCtl::Open {
        grant: grant.into(),
        version: "0.0.1".into(),
    };
    ws.send(Message::Text(serde_json::to_string(&open).unwrap().into()))
        .await
        .unwrap();
    let answer = serde_json::from_str(&next_text(&mut ws).await).unwrap();
    (ws, answer)
}

pub async fn client(addr: SocketAddr, key: &SigningKey, id: &str) -> Peer {
    let (ws, answer) = open_client(
        addr,
        &daemon_id(key),
        &grant(key, GrantKind::Device, id, far_future()),
    )
    .await;
    assert_eq!(answer, RelayToClient::Opened);
    pump(ws)
}

/// A socket driven by a task: reading it keeps pongs flowing.
pub struct Peer {
    pub out: mpsc::UnboundedSender<Message>,
    pub text: mpsc::UnboundedReceiver<String>,
    pub bin: mpsc::UnboundedReceiver<Bytes>,
    pub closed: oneshot::Receiver<Option<(u16, String)>>,
}

pub fn pump(ws: Ws) -> Peer {
    let (mut sink, mut stream) = ws.split();
    let (out, mut out_rx) = mpsc::unbounded_channel::<Message>();
    let (text_tx, text) = mpsc::unbounded_channel();
    let (bin_tx, bin) = mpsc::unbounded_channel();
    let (closed_tx, closed) = oneshot::channel();
    tokio::spawn(async move {
        while let Some(m) = out_rx.recv().await {
            if sink.send(m).await.is_err() {
                break;
            }
        }
    });
    tokio::spawn(async move {
        let mut close = None;
        while let Some(Ok(m)) = stream.next().await {
            match m {
                Message::Text(t) => {
                    let _ = text_tx.send(t.as_str().to_owned());
                }
                Message::Binary(b) => {
                    let _ = bin_tx.send(b);
                }
                Message::Close(f) => {
                    close = f.map(|f| (u16::from(f.code), f.reason.as_str().to_owned()));
                    break;
                }
                _ => {}
            }
        }
        let _ = closed_tx.send(close);
    });
    Peer {
        out,
        text,
        bin,
        closed,
    }
}

impl Peer {
    pub async fn text(&mut self) -> String {
        tokio::time::timeout(WAIT, self.text.recv())
            .await
            .expect("timed out waiting for text")
            .expect("socket closed")
    }

    pub async fn bin(&mut self) -> Bytes {
        tokio::time::timeout(WAIT, self.bin.recv())
            .await
            .expect("timed out waiting for binary")
            .expect("socket closed")
    }

    pub async fn frame(&mut self) -> SpliceFrame {
        SpliceFrame::decode(&self.bin().await).unwrap()
    }

    /// The next frame that is not a `WINDOW`.
    pub async fn frame_skip_window(&mut self) -> SpliceFrame {
        loop {
            let f = self.frame().await;
            if f.kind != SpliceKind::Window {
                return f;
            }
        }
    }

    pub fn send_bin(&self, b: Vec<u8>) {
        self.out.send(Message::Binary(b.into())).unwrap();
    }

    pub fn send_text(&self, t: String) {
        self.out.send(Message::Text(t.into())).unwrap();
    }

    pub fn send_frame(&self, kind: SpliceKind, conn_id: u32, payload: Vec<u8>) {
        self.send_bin(
            SpliceFrame {
                kind,
                conn_id,
                payload,
            }
            .encode()
            .unwrap(),
        );
    }

    pub async fn closed(self) -> Option<(u16, String)> {
        tokio::time::timeout(WAIT, self.closed)
            .await
            .expect("timed out waiting for close")
            .unwrap_or(None)
    }

    /// Nothing arrives within `d`.
    pub async fn quiet_bin(&mut self, d: Duration) -> bool {
        tokio::time::timeout(d, self.bin.recv()).await.is_err()
    }
}
