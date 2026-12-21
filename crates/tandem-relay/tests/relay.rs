//! Relay protocol v1 against an in-process relay (`docs/M5-INTERFACES.md` §3).

mod common;

use std::time::Duration;

use common::*;
use futures::StreamExt;
use tandem_proto::relay::{
    AlertKind, ConnectRefusal, DaemonCtl, GoawayKind, GrantKind, OpenInfo, RegisterRefusal,
    RelayToClient, RelayToDaemon, SPLICE_WINDOW, SpliceClose, SpliceKind,
};
use tandem_wire::noise::{NoiseHandshake, NoiseKeys, PskRef, derive_psk, prologue, sas_code};

#[tokio::test]
async fn registers_with_signature_and_token_and_refuses_the_rest() {
    let server = Server::start(fast_config()).await;
    let key = daemon_key(1);

    let (_ws, verdict, host) = register_with(server.addr, &key, TOKEN, None).await;
    assert_eq!(host, server.host(), "relay_host is the canonical Host");
    let RelayToDaemon::Ready {
        daemon_id: id,
        max_conns,
        push,
        oauth_redirect,
    } = verdict
    else {
        panic!("{verdict:?}")
    };
    assert_eq!(id, daemon_id(&key));
    assert_eq!(max_conns, 64);
    assert!(!push);
    assert_eq!(
        oauth_redirect,
        format!("https://{}/v1/oauth/cb/{id}", server.host())
    );

    let (_, v, _) = register_with(server.addr, &daemon_key(2), "wrong", None).await;
    assert_eq!(
        v,
        RelayToDaemon::Refused {
            reason: RegisterRefusal::BadToken,
            message: None
        }
    );
    // A signature bound to another relay host does not register here.
    let (_, v, _) = register_with(server.addr, &daemon_key(3), TOKEN, Some("evil.example")).await;
    assert_eq!(
        v,
        RelayToDaemon::Refused {
            reason: RegisterRefusal::BadSignature,
            message: None
        }
    );
    assert_eq!(server.relay.daemon_count(), 1);
}

#[tokio::test]
async fn live_duplicate_is_refused_and_the_owner_alerted() {
    let server = Server::start(fast_config()).await;
    let key = daemon_key(4);
    let (mut first, _) = register(server.addr, &key).await;

    let (ws, verdict, _) = register_with(server.addr, &key, TOKEN, None).await;
    assert_eq!(
        verdict,
        RelayToDaemon::Refused {
            reason: RegisterRefusal::Duplicate,
            message: None
        }
    );
    drop(ws);
    let alert: RelayToDaemon = serde_json::from_str(&first.text().await).unwrap();
    assert!(
        matches!(
            alert,
            RelayToDaemon::Alert {
                kind: AlertKind::DuplicateRegistration,
                ..
            }
        ),
        "{alert:?}"
    );
    // The first socket keeps working.
    let c = client(server.addr, &key, "DEV1").await;
    assert_eq!(first.frame().await.kind, SpliceKind::Open);
    drop(c);
}

#[tokio::test]
async fn half_open_duplicate_is_replaced_silently() {
    let server = Server::start(fast_config()).await;
    let key = daemon_key(5);
    // Registered, then never read again: it cannot answer the probe (a crashed or sleeping
    // daemon whose TCP connection is still open).
    let (stale, verdict, _) = register_with(server.addr, &key, TOKEN, None).await;
    assert!(matches!(verdict, RelayToDaemon::Ready { .. }));
    let started = std::time::Instant::now();
    let (_fresh, verdict, _) = register_with(server.addr, &key, TOKEN, None).await;
    assert!(
        matches!(verdict, RelayToDaemon::Ready { .. }),
        "{verdict:?}"
    );
    assert!(
        started.elapsed() >= Duration::from_millis(350),
        "waited for the probe"
    );
    // No alert was queued for the stale socket: everything it was sent is the challenge,
    // ready, pings and the close.
    let mut stale = stale;
    while let Some(Ok(m)) = stale.next().await {
        if let tokio_tungstenite::tungstenite::Message::Text(t) = m {
            assert!(!t.contains("alert"), "{t}");
        }
    }
}

/// The full path: grant check, OPEN with the claims, and a real Noise IKpsk2 handshake and
/// transport messages spliced through the relay, which only ever sees ciphertext.
#[tokio::test]
async fn splices_a_noise_session_end_to_end() {
    let server = Server::start(fast_config()).await;
    let key = daemon_key(6);
    let (mut daemon, host) = register(server.addr, &key).await;
    let id = daemon_id(&key);

    let (d_priv, d_pub) = tandem_wire::noise::generate_keypair().unwrap();
    let (c_priv, c_pub) = tandem_wire::noise::generate_keypair().unwrap();
    let secret = [9u8; 32];
    let psk = derive_psk(&secret, &PskRef::Pairing("PAIR1".into()));
    let pro = prologue(&id, &host);

    let (ws, answer) = open_client(
        server.addr,
        &id,
        &grant(&key, GrantKind::Pairing, "PAIR1", far_future()),
    )
    .await;
    assert_eq!(answer, RelayToClient::Opened);
    let mut client = pump(ws);

    let open = daemon.frame().await;
    assert_eq!(open.kind, SpliceKind::Open);
    let info: OpenInfo = serde_json::from_slice(&open.payload).unwrap();
    assert_eq!(info.claims.kind, GrantKind::Pairing);
    assert_eq!(info.claims.id, "PAIR1");
    let conn = open.conn_id;

    let mut initiator = NoiseHandshake::initiator(&NoiseKeys {
        local_private: c_priv,
        remote_public: Some(d_pub),
        psk,
        prologue: pro.clone(),
    })
    .unwrap();
    let mut responder = NoiseHandshake::responder(&NoiseKeys {
        local_private: d_priv,
        remote_public: None,
        psk,
        prologue: pro,
    })
    .unwrap();

    let m1 = initiator.write_message(&[]).unwrap();
    client.send_bin(m1.clone());
    let f = daemon.frame().await;
    assert_eq!(
        (f.kind, f.conn_id, &f.payload),
        (SpliceKind::Data, conn, &m1)
    );
    responder.read_message(&f.payload).unwrap();
    assert_eq!(responder.remote_static(), Some(c_pub));
    let m2 = responder.write_message(&[]).unwrap();
    daemon.send_frame(SpliceKind::Data, conn, m2.clone());
    assert_eq!(client.bin().await.as_ref(), m2.as_slice());
    initiator.read_message(&m2).unwrap();
    assert_eq!(
        sas_code(&initiator.handshake_hash()),
        sas_code(&responder.handshake_hash())
    );

    let mut c = initiator.into_session().unwrap();
    let mut d = responder.into_session().unwrap();
    let mut wire = Vec::new();
    c.encrypt(b"Hello on channel 0", &mut wire).unwrap();
    assert!(!wire.windows(5).any(|w| w == b"Hello"));
    client.send_bin(wire.clone());
    // (the relay also returned credit for m2 once it reached the client)
    let f = daemon.frame_skip_window().await;
    assert_eq!(f.kind, SpliceKind::Data);
    let mut plain = Vec::new();
    d.decrypt(&f.payload, &mut plain).unwrap();
    assert_eq!(plain, b"Hello on channel 0");

    let mut wire = Vec::new();
    d.encrypt(b"Welcome", &mut wire).unwrap();
    daemon.send_frame(SpliceKind::Data, conn, wire);
    let got = client.bin().await;
    let mut plain = Vec::new();
    c.decrypt(&got, &mut plain).unwrap();
    assert_eq!(plain, b"Welcome");

    // The daemon closes the conn: the client sees 4000 + code with the reason.
    let mut p = (SpliceClose::Handshake as u16).to_be_bytes().to_vec();
    p.extend_from_slice(b"no psk");
    daemon.send_frame(SpliceKind::Close, conn, p);
    assert_eq!(client.closed().await, Some((4002, "no psk".into())));
}

#[tokio::test]
async fn connect_refusals() {
    let mut config = fast_config();
    config.max_conns = 1;
    let server = Server::start(config).await;
    let key = daemon_key(7);
    let id = daemon_id(&key);

    let (_, a) = open_client(
        server.addr,
        &id,
        &grant(&key, GrantKind::Device, "D", far_future()),
    )
    .await;
    assert_eq!(
        a,
        RelayToClient::Refused {
            reason: ConnectRefusal::Offline
        }
    );

    let (mut daemon, _) = register(server.addr, &key).await;
    let (_, a) = open_client(
        server.addr,
        &id,
        &grant(&daemon_key(8), GrantKind::Device, "D", far_future()),
    )
    .await;
    assert_eq!(
        a,
        RelayToClient::Refused {
            reason: ConnectRefusal::BadGrant
        },
        "signed by another key"
    );
    let (_, a) = open_client(server.addr, &id, &grant(&key, GrantKind::Device, "D", 1000)).await;
    assert_eq!(
        a,
        RelayToClient::Refused {
            reason: ConnectRefusal::Expired
        }
    );
    let (_, a) = open_client(server.addr, &id, "not.a-grant").await;
    assert_eq!(
        a,
        RelayToClient::Refused {
            reason: ConnectRefusal::BadGrant
        }
    );

    let _first = client(server.addr, &key, "D1").await;
    assert_eq!(daemon.frame().await.kind, SpliceKind::Open);
    let (_, a) = open_client(
        server.addr,
        &id,
        &grant(&key, GrantKind::Device, "D2", far_future()),
    )
    .await;
    assert_eq!(
        a,
        RelayToClient::Refused {
            reason: ConnectRefusal::Busy
        }
    );
}

#[tokio::test]
async fn grant_rate_limit() {
    let mut config = fast_config();
    config.limits.connect_per_grant_per_min = 2;
    let server = Server::start(config).await;
    let key = daemon_key(9);
    let (_daemon, _) = register(server.addr, &key).await;
    let g = grant(&key, GrantKind::Invite, "INV", far_future());
    for _ in 0..2 {
        let (_, a) = open_client(server.addr, &daemon_id(&key), &g).await;
        assert_eq!(a, RelayToClient::Opened);
    }
    let (_, a) = open_client(server.addr, &daemon_id(&key), &g).await;
    assert_eq!(
        a,
        RelayToClient::Refused {
            reason: ConnectRefusal::RateLimited
        }
    );
}

/// One grant subject cannot take every splice slot, and a quarter of the slots stay free for
/// enrolled devices however many guests and links are connected.
#[tokio::test]
async fn per_grant_cap_and_device_reserve() {
    let mut config = fast_config();
    config.max_conns = 8;
    config.max_conns_per_grant = 2;
    config.limits.connect_per_grant_per_min = 100;
    let server = Server::start(config).await;
    let key = daemon_key(11);
    let id = daemon_id(&key);
    let (_daemon, _) = register(server.addr, &key).await;
    let busy = RelayToClient::Refused {
        reason: ConnectRefusal::Busy,
    };

    let mut keep = Vec::new();
    let g = grant(&key, GrantKind::Invite, "INV0", far_future());
    for _ in 0..2 {
        let (ws, a) = open_client(server.addr, &id, &g).await;
        assert_eq!(a, RelayToClient::Opened);
        keep.push(ws);
    }
    // A fresh grant for the same invite is the same subject.
    let g2 = grant(&key, GrantKind::Invite, "INV0", far_future());
    assert_eq!(open_client(server.addr, &id, &g2).await.1, busy);

    // Other invites fill the non-device share (6 of 8).
    for i in 1..3 {
        let g = grant(&key, GrantKind::Invite, &format!("INV{i}"), far_future());
        for _ in 0..2 {
            let (ws, a) = open_client(server.addr, &id, &g).await;
            assert_eq!(a, RelayToClient::Opened);
            keep.push(ws);
        }
    }
    let g = grant(&key, GrantKind::Pairing, "P", far_future());
    assert_eq!(
        open_client(server.addr, &id, &g).await.1,
        busy,
        "guest share full"
    );

    // Devices still get the reserved slots.
    for d in ["D1", "D2"] {
        let g = grant(&key, GrantKind::Device, d, far_future());
        let (ws, a) = open_client(server.addr, &id, &g).await;
        assert_eq!(a, RelayToClient::Opened);
        keep.push(ws);
    }
    let g = grant(&key, GrantKind::Device, "D3", far_future());
    assert_eq!(open_client(server.addr, &id, &g).await.1, busy, "max_conns");
}

/// Client→daemon: the relay forwards at most the credit the daemon granted for that conn and
/// stops reading that client; other clients on the same daemon socket keep flowing.
#[tokio::test]
async fn a_slow_daemon_reader_backpressures_only_its_own_client() {
    let mut config = fast_config();
    config.timers.stall_after = Duration::from_secs(10);
    let server = Server::start(config).await;
    let key = daemon_key(10);
    let (mut daemon, _) = register(server.addr, &key).await;

    let slow = client(server.addr, &key, "SLOW").await;
    let slow_id = daemon.frame().await.conn_id;
    let fast = client(server.addr, &key, "FAST").await;
    let fast_id = daemon.frame().await.conn_id;

    for i in 0..3u8 {
        slow.send_bin(vec![i; 60_000]);
    }
    let mut got = Vec::new();
    for _ in 0..2 {
        let f = daemon.frame().await;
        assert_eq!((f.kind, f.conn_id), (SpliceKind::Data, slow_id));
        got.push(f.payload.len());
    }
    assert_eq!(got, [60_000, 60_000]);
    assert!(
        daemon.quiet_bin(Duration::from_millis(300)).await,
        "third message waits for credit"
    );

    // The other client is not affected.
    fast.send_bin(vec![7; 1000]);
    let f = daemon.frame().await;
    assert_eq!((f.conn_id, f.payload.len()), (fast_id, 1000));

    daemon.send_frame(
        SpliceKind::Window,
        slow_id,
        60_000u32.to_be_bytes().to_vec(),
    );
    let f = daemon.frame().await;
    assert_eq!(
        (f.conn_id, f.payload[0], f.payload.len()),
        (slow_id, 2, 60_000)
    );
}

/// Daemon→client: the relay returns credit as it writes to the client, so a daemon that
/// respects the window can stream any amount.
#[tokio::test]
async fn daemon_credit_comes_back_as_the_client_reads() {
    let server = Server::start(fast_config()).await;
    let key = daemon_key(11);
    let (mut daemon, _) = register(server.addr, &key).await;
    let mut c = client(server.addr, &key, "C").await;
    let conn = daemon.frame().await.conn_id;

    let total = 1_000_000usize;
    let mut credit = SPLICE_WINDOW as usize;
    let mut sent = 0usize;
    let mut received = 0usize;
    while received < total {
        while sent < total && credit >= 60_000 {
            daemon.send_frame(SpliceKind::Data, conn, vec![1; 60_000.min(total - sent)]);
            credit -= 60_000.min(total - sent);
            sent += 60_000.min(total - sent);
        }
        tokio::select! {
            b = c.bin() => received += b.len(),
            f = daemon.frame() => {
                assert_eq!((f.kind, f.conn_id), (SpliceKind::Window, conn));
                credit += u32::from_be_bytes(f.payload.try_into().unwrap()) as usize;
            }
        }
    }
    assert_eq!(received, total);
}

#[tokio::test]
async fn data_past_the_credit_or_for_unknown_conns_is_flow_control() {
    let server = Server::start(fast_config()).await;
    let key = daemon_key(12);
    let (mut daemon, _) = register(server.addr, &key).await;
    daemon.send_frame(SpliceKind::Data, 999, vec![1]);
    let f = daemon.frame().await;
    assert_eq!((f.kind, f.conn_id), (SpliceKind::Close, 999));
    assert_eq!(
        u16::from_be_bytes([f.payload[0], f.payload[1]]),
        SpliceClose::FlowControl as u16
    );
}

#[tokio::test]
async fn a_conn_stuck_at_zero_credit_is_closed_stalled() {
    let mut config = fast_config();
    config.timers.stall_after = Duration::from_millis(500);
    let server = Server::start(config).await;
    let key = daemon_key(13);
    let (mut daemon, _) = register(server.addr, &key).await;
    let c = client(server.addr, &key, "C").await;
    let conn = daemon.frame().await.conn_id;
    c.send_bin(vec![0; 65_535]);
    c.send_bin(vec![0; 65_535]);
    c.send_bin(vec![0; 10]);
    for _ in 0..2 {
        assert_eq!(daemon.frame().await.kind, SpliceKind::Data);
    }
    let f = daemon.frame().await;
    assert_eq!((f.kind, f.conn_id), (SpliceKind::Close, conn));
    assert_eq!(
        u16::from_be_bytes([f.payload[0], f.payload[1]]),
        SpliceClose::Stalled as u16
    );
    assert_eq!(c.closed().await.map(|c| c.0), Some(4006));
}

/// Cloud Run cuts WebSockets at 60 min. Timers shrunk: goaway at ~300 ms, cut at 1.5 s. The
/// daemon registers again on goaway (make-before-break), the client reconnects and is spliced
/// to the new socket.
#[tokio::test]
async fn hourly_cycle_reconnects_make_before_break() {
    let mut config = fast_config();
    config.timers.goaway_after = Duration::from_millis(300);
    config.timers.goaway_jitter = Duration::from_millis(50);
    config.timers.reconnect_spread = Duration::from_millis(100);
    config.timers.socket_cut = Some(Duration::from_millis(1500));
    let server = Server::start(config).await;
    let key = daemon_key(14);
    let (mut old, _) = register(server.addr, &key).await;
    let mut c = client(server.addr, &key, "C").await;
    assert_eq!(old.frame().await.kind, SpliceKind::Open);

    let g: RelayToDaemon = serde_json::from_str(&old.text().await).unwrap();
    let RelayToDaemon::Goaway {
        reason: GoawayKind::Hourly,
        reconnect_in_ms,
    } = g
    else {
        panic!("{g:?}")
    };
    assert!(reconnect_in_ms <= 100);
    let cg: RelayToClient = serde_json::from_str(&c.text().await).unwrap();
    assert!(
        matches!(
            cg,
            RelayToClient::Goaway {
                reason: GoawayKind::Hourly,
                ..
            }
        ),
        "{cg:?}"
    );

    // Make-before-break: the draining socket is replaced at once (no probe wait).
    let started = std::time::Instant::now();
    let (mut new, _) = register(server.addr, &key).await;
    assert!(started.elapsed() < Duration::from_millis(350));
    assert!(old.closed().await.is_some());
    // The client spliced on the old socket is told to resume elsewhere.
    assert_eq!(c.closed().await.map(|c| c.0), Some(4005));

    let c2 = client(server.addr, &key, "C").await;
    let f = new.frame().await;
    assert_eq!(f.kind, SpliceKind::Open);
    c2.send_bin(b"resume".to_vec());
    assert_eq!(new.frame().await.payload, b"resume");

    // If nobody reconnects, the cut closes the socket anyway.
    let mut seen_goaway = false;
    let closed = loop {
        tokio::select! {
            t = new.text.recv() => match t {
                Some(t) => seen_goaway |= t.contains("goaway"),
                None => break true,
            },
            _ = tokio::time::sleep(WAIT) => break false,
        }
    };
    assert!(closed && seen_goaway);
}

#[tokio::test]
async fn oauth_redirect_is_forwarded_to_the_daemon() {
    let server = Server::start(fast_config()).await;
    let key = daemon_key(15);
    let (mut daemon, _) = register(server.addr, &key).await;
    let id = daemon_id(&key);
    let url = format!("http://{}/v1/oauth/cb/{id}?code=abc&state=xyz", server.addr);

    let req = tokio::spawn(async move { reqwest::get(url).await.unwrap() });
    let cb: RelayToDaemon = serde_json::from_str(&daemon.text().await).unwrap();
    let RelayToDaemon::OauthCallback { id: cb_id, query } = cb else {
        panic!("{cb:?}")
    };
    assert_eq!(query, "code=abc&state=xyz");
    daemon.send_text(
        serde_json::to_string(&DaemonCtl::OauthCallbackResult {
            id: cb_id,
            ok: true,
            message: Some("Signed in to <GitHub>".into()),
        })
        .unwrap(),
    );
    let resp = req.await.unwrap();
    assert_eq!(resp.status(), 200);
    assert_eq!(resp.headers()["cache-control"], "no-store");
    assert!(
        resp.headers()["content-security-policy"]
            .to_str()
            .unwrap()
            .starts_with("default-src 'none'")
    );
    let body = resp.text().await.unwrap();
    assert!(body.contains("Signed in to &lt;GitHub&gt;"), "{body}");

    // form_post
    let client = reqwest::Client::new();
    let url = format!("http://{}/v1/oauth/cb/{id}", server.addr);
    let req = tokio::spawn(async move {
        client
            .post(url)
            .header("content-type", "application/x-www-form-urlencoded")
            .body("code=1&state=2")
            .send()
            .await
            .unwrap()
    });
    let RelayToDaemon::OauthCallback { id: cb_id, query } =
        serde_json::from_str(&daemon.text().await).unwrap()
    else {
        panic!()
    };
    assert_eq!(query, "code=1&state=2");
    daemon.send_text(
        serde_json::to_string(&DaemonCtl::OauthCallbackResult {
            id: cb_id,
            ok: false,
            message: None,
        })
        .unwrap(),
    );
    assert_eq!(req.await.unwrap().status(), 400);

    // Daemon silent: timeout page. Offline daemon: not found.
    let r = reqwest::get(format!(
        "http://{}/v1/oauth/cb/{id}?state=late",
        server.addr
    ))
    .await
    .unwrap();
    assert_eq!(r.status(), 504);
    let r = reqwest::get(format!("http://{}/v1/oauth/cb/NOPE?code=1", server.addr))
        .await
        .unwrap();
    assert_eq!(r.status(), 404);
}

#[tokio::test]
async fn health_and_drain() {
    let mut server = Server::start(fast_config()).await;
    let key = daemon_key(16);
    let (mut daemon, _) = register(server.addr, &key).await;
    let mut c = client(server.addr, &key, "C").await;
    let _ = daemon.frame().await;

    let alias = reqwest::get(format!("http://{}/health", server.addr))
        .await
        .unwrap();
    assert!(
        alias.status().is_success(),
        "/health (Cloud Run reserves /healthz)"
    );
    let h: serde_json::Value = reqwest::get(format!("http://{}/healthz", server.addr))
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(h["ok"], true);
    assert_eq!(h["daemons"], 1);
    assert_eq!(h["clients"], 1);

    server.drain();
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
}

#[tokio::test]
async fn sockets_without_the_subprotocol_are_refused() {
    let server = Server::start(fast_config()).await;
    let r = tokio_tungstenite::connect_async(format!("ws://{}/v1/daemon", server.addr)).await;
    assert!(r.is_err());
}

/// Adding a token to the Secret Manager volume takes effect without a restart.
#[tokio::test]
async fn token_file_is_reloaded() {
    let dir = std::env::temp_dir().join(format!("tandem-relay-tokens-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.join("hashes");
    std::fs::write(&path, "# placeholder\n").unwrap();
    let mut config = fast_config();
    config.token_hashes_file = Some(path.clone());
    config.timers.token_reload = std::time::Duration::from_millis(100);
    let server = Server::start(config).await;
    let new_token = "trt_added-later";
    let (_, v, _) = register_with(server.addr, &daemon_key(20), new_token, None).await;
    assert_eq!(
        v,
        RelayToDaemon::Refused {
            reason: RegisterRefusal::BadToken,
            message: None
        }
    );
    use sha2::Digest;
    let hash = data_encoding::HEXLOWER.encode(&sha2::Sha256::digest(new_token.as_bytes()));
    std::fs::write(&path, format!("# placeholder\n{hash} # added\n")).unwrap();
    tokio::time::sleep(std::time::Duration::from_millis(400)).await;
    let (_, v, _) = register_with(server.addr, &daemon_key(20), new_token, None).await;
    assert!(matches!(v, RelayToDaemon::Ready { .. }), "{v:?}");
    // The configured token keeps working.
    let (_, v, _) = register_with(server.addr, &daemon_key(21), TOKEN, None).await;
    assert!(matches!(v, RelayToDaemon::Ready { .. }), "{v:?}");
    let _ = std::fs::remove_dir_all(dir);
}
