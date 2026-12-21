//! The real `tandem-relay` binary: env configuration, registration, a splice, the drain on
//! SIGTERM, and logs that never contain the registration token or a grant.

mod common;

use std::io::{BufRead, BufReader, Read};
use std::process::{Command, Stdio};
use std::time::Duration;

use common::*;
use data_encoding::HEXLOWER;
use sha2::{Digest, Sha256};
use tandem_proto::relay::{GoawayKind, GrantKind, RelayToClient, RelayToDaemon, SpliceKind};

const BIN: &str = env!("CARGO_BIN_EXE_tandem-relay");

#[test]
fn token_new_prints_a_token_and_its_hash() {
    let out = Command::new(BIN).args(["token", "new"]).output().unwrap();
    assert!(out.status.success());
    let text = String::from_utf8(out.stdout).unwrap();
    let lines: Vec<&str> = text.lines().collect();
    assert_eq!(lines.len(), 2);
    assert!(lines[0].starts_with("trt_") && lines[0].len() > 40);
    assert_eq!(
        lines[1],
        HEXLOWER.encode(&Sha256::digest(lines[0].as_bytes()))
    );
}

#[tokio::test]
async fn binary_serves_splices_and_drains_on_sigterm() {
    let mut child = Command::new(BIN)
        .arg("serve")
        .env("TANDEM_RELAY_LISTEN", "127.0.0.1:0")
        .env(
            "TANDEM_RELAY_TOKEN_HASHES",
            HEXLOWER.encode(&Sha256::digest(TOKEN.as_bytes())),
        )
        .env("TANDEM_RELAY_DRAIN_GRACE_MS", "3000")
        .env("TANDEM_RELAY_LOG", "debug")
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let mut stdout = BufReader::new(child.stdout.take().unwrap());
    let mut line = String::new();
    stdout.read_line(&mut line).unwrap();
    let addr: std::net::SocketAddr = line
        .trim()
        .strip_prefix("listening on ")
        .unwrap()
        .parse()
        .unwrap();

    let key = daemon_key(40);
    let (mut daemon, _) = register(addr, &key).await;
    let the_grant = grant(&key, GrantKind::Device, "DEV", far_future());
    let (ws, answer) = open_client(addr, &daemon_id(&key), &the_grant).await;
    assert_eq!(answer, RelayToClient::Opened);
    let mut c = pump(ws);
    let conn = daemon.frame().await.conn_id;
    c.send_bin(b"ciphertext".to_vec());
    assert_eq!(daemon.frame().await.payload, b"ciphertext");
    daemon.send_frame(SpliceKind::Data, conn, b"back".to_vec());
    assert_eq!(c.bin().await.as_ref(), b"back");

    let health: serde_json::Value = reqwest::get(format!("http://{addr}/healthz"))
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(
        (health["daemons"].as_u64(), health["clients"].as_u64()),
        (Some(1), Some(1))
    );

    assert!(
        Command::new("kill")
            .args(["-TERM", &child.id().to_string()])
            .status()
            .unwrap()
            .success()
    );
    let g: RelayToDaemon = serde_json::from_str(&daemon.text().await).unwrap();
    assert!(
        matches!(
            g,
            RelayToDaemon::Goaway {
                reason: GoawayKind::Draining,
                ..
            }
        ),
        "{g:?}"
    );
    let g: RelayToClient = serde_json::from_str(&c.text().await).unwrap();
    assert!(
        matches!(
            g,
            RelayToClient::Goaway {
                reason: GoawayKind::Draining,
                ..
            }
        ),
        "{g:?}"
    );
    // Both ends leave; the relay exits well before the grace runs out.
    use tokio_tungstenite::tungstenite::Message;
    c.out.send(Message::Close(None)).unwrap();
    daemon.out.send(Message::Close(None)).unwrap();
    let _ = (c.closed().await, daemon.closed().await);
    let started = std::time::Instant::now();
    let status = loop {
        if let Some(s) = child.try_wait().unwrap() {
            break s;
        }
        assert!(
            started.elapsed() < Duration::from_secs(2),
            "relay waited for the full grace"
        );
        tokio::time::sleep(Duration::from_millis(50)).await;
    };
    assert!(status.success());
    let mut logs = String::new();
    child
        .stderr
        .take()
        .unwrap()
        .read_to_string(&mut logs)
        .unwrap();
    let mut out = String::new();
    stdout.read_to_string(&mut out).unwrap();
    logs.push_str(&out);
    assert!(logs.contains("daemon registered"), "{logs}");
    let grant_sig = the_grant.split('.').nth(1).unwrap();
    for secret in [TOKEN, grant_sig] {
        assert!(!logs.contains(secret), "logs leak a secret");
    }
}
