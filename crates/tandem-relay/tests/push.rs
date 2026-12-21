//! Content-free push through the relay against local APNs (HTTP/2, h2c) and FCM/metadata
//! mocks: the JWT is a valid ES256 token for the configured key, the payload carries only the
//! fixed alert and the opaque id, results and rate limits reach the daemon as `push_result`.

mod common;

use std::sync::Arc;

use axum::Router;
use axum::extract::{Path, State};
use axum::http::{HeaderMap, StatusCode};
use axum::routing::{get, post};
use common::*;
use data_encoding::BASE64URL_NOPAD;
use p256::ecdsa::signature::Verifier;
use p256::ecdsa::{Signature, SigningKey, VerifyingKey};
use p256::pkcs8::{EncodePrivateKey, LineEnding};
use parking_lot::Mutex;
use tandem_proto::enums::{PushEnvironment, PushPhase, PushPlatform};
use tandem_proto::relay::{DaemonCtl, PushError, PushPriority, PushRequest, RelayToDaemon};
use tandem_relay::config::{ApnsConfig, FcmConfig};

#[derive(Debug, Clone)]
struct Seen {
    path: String,
    headers: HeaderMap,
    body: serde_json::Value,
    http2: bool,
}

#[derive(Clone, Default)]
struct Mock {
    seen: Arc<Mutex<Vec<Seen>>>,
    /// Status + body for the next requests (default 200 {}).
    replies: Arc<Mutex<Vec<(u16, serde_json::Value)>>>,
}

async fn record(
    State(m): State<Mock>,
    Path(rest): Path<String>,
    req: axum::extract::Request,
) -> (StatusCode, String) {
    let http2 = req.version() == axum::http::Version::HTTP_2;
    let headers = req.headers().clone();
    let body = axum::body::to_bytes(req.into_body(), 1 << 20)
        .await
        .unwrap();
    m.seen.lock().push(Seen {
        path: rest,
        headers,
        body: serde_json::from_slice(&body).unwrap_or_default(),
        http2,
    });
    let (status, body) = {
        let mut r = m.replies.lock();
        if r.is_empty() {
            (200, serde_json::json!({}))
        } else {
            r.remove(0)
        }
    };
    (StatusCode::from_u16(status).unwrap(), body.to_string())
}

async fn start_mock(router: Router) -> String {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
    format!("http://{addr}")
}

fn p8() -> (String, VerifyingKey) {
    let key = SigningKey::from_bytes(&[7u8; 32].into()).unwrap();
    let pem = key.to_pkcs8_pem(LineEnding::LF).unwrap().to_string();
    (pem, *key.verifying_key())
}

fn push(id: u64, platform: PushPlatform, token: &str) -> PushRequest {
    PushRequest {
        id,
        platform,
        token: token.into(),
        environment: PushEnvironment::Sandbox,
        app_id: "dev.tandem.app".into(),
        phase: PushPhase::WaitingForApproval,
        opaque: format!("op{id}"),
        collapse_id: "c0ll4pse".into(),
        priority: PushPriority::High,
    }
}

async fn push_result(daemon: &mut Peer, req: PushRequest) -> (bool, Option<PushError>) {
    let id = req.id;
    daemon.send_text(serde_json::to_string(&DaemonCtl::Push(req)).unwrap());
    loop {
        let m: RelayToDaemon = serde_json::from_str(&daemon.text().await).unwrap();
        if let RelayToDaemon::PushResult { id: got, ok, error } = m {
            assert_eq!(got, id);
            return (ok, error);
        }
    }
}

#[tokio::test]
async fn apns_token_auth_and_content_free_payload() {
    let mock = Mock::default();
    let base = start_mock(
        Router::new()
            .route("/3/device/{*rest}", post(record))
            .with_state(mock.clone()),
    )
    .await;
    let (pem, verifying) = p8();
    let mut config = fast_config();
    config.limits.push_per_token_per_min = 3;
    config.push.apns = Some(ApnsConfig {
        key_pem: pem,
        key_id: "KEYID12345".into(),
        team_id: "TEAMID1234".into(),
        topics: vec!["dev.tandem.app".into()],
        production_url: base.clone(),
        sandbox_url: base,
    });
    let server = Server::start(config).await;
    let key = daemon_key(30);
    let (ws, verdict, _) = register_with(server.addr, &key, TOKEN, None).await;
    assert!(matches!(verdict, RelayToDaemon::Ready { push: true, .. }));
    let mut daemon = pump(ws);
    let token = "ab".repeat(32);

    assert_eq!(
        push_result(&mut daemon, push(1, PushPlatform::Apns, &token)).await,
        (true, None)
    );
    let seen = mock.seen.lock()[0].clone();
    assert!(seen.http2, "APNs is HTTP/2");
    assert_eq!(seen.path, token);
    assert_eq!(seen.headers["apns-topic"], "dev.tandem.app");
    assert_eq!(seen.headers["apns-push-type"], "alert");
    assert_eq!(seen.headers["apns-priority"], "10");
    assert_eq!(seen.headers["apns-collapse-id"], "c0ll4pse");
    assert_eq!(
        seen.body,
        serde_json::json!({"aps": {"alert": {"title": "tandem", "body": "Approval needed"}, "sound": "default"}, "o": "op1"})
    );
    // bearer <ES256 JWT> signed by the configured key, kid/iss as configured.
    let jwt = seen.headers["authorization"]
        .to_str()
        .unwrap()
        .strip_prefix("bearer ")
        .or_else(|| {
            seen.headers["authorization"]
                .to_str()
                .unwrap()
                .strip_prefix("Bearer ")
        })
        .unwrap()
        .to_owned();
    let parts: Vec<&str> = jwt.split('.').collect();
    assert_eq!(parts.len(), 3);
    let header: serde_json::Value =
        serde_json::from_slice(&BASE64URL_NOPAD.decode(parts[0].as_bytes()).unwrap()).unwrap();
    let claims: serde_json::Value =
        serde_json::from_slice(&BASE64URL_NOPAD.decode(parts[1].as_bytes()).unwrap()).unwrap();
    assert_eq!(
        header,
        serde_json::json!({"alg": "ES256", "kid": "KEYID12345"})
    );
    assert_eq!(claims["iss"], "TEAMID1234");
    assert!(claims["iat"].as_u64().unwrap() > 1_700_000_000);
    let sig = Signature::from_slice(&BASE64URL_NOPAD.decode(parts[2].as_bytes()).unwrap()).unwrap();
    verifying
        .verify(format!("{}.{}", parts[0], parts[1]).as_bytes(), &sig)
        .unwrap();

    // Dead token → unregistered (the daemon forgets it); the provider token is reused.
    mock.replies
        .lock()
        .push((410, serde_json::json!({"reason": "Unregistered"})));
    assert_eq!(
        push_result(&mut daemon, push(2, PushPlatform::Apns, &token)).await,
        (false, Some(PushError::Unregistered))
    );
    {
        let seen = mock.seen.lock();
        assert_eq!(
            seen[1].headers["authorization"],
            seen[0].headers["authorization"]
        );
    }

    // Per-device-token limit (3/min): the fourth push to the same token is refused locally.
    assert_eq!(
        push_result(&mut daemon, push(3, PushPlatform::Apns, &token)).await,
        (true, None)
    );
    assert_eq!(
        push_result(&mut daemon, push(4, PushPlatform::Apns, &token)).await,
        (false, Some(PushError::RateLimited))
    );
    assert_eq!(mock.seen.lock().len(), 3);
    // Another token is fine; a topic outside the allowlist and content-bearing fields are not.
    assert_eq!(
        push_result(&mut daemon, push(5, PushPlatform::Apns, &"cd".repeat(32))).await,
        (true, None)
    );
    let mut other = push(6, PushPlatform::Apns, &"ef".repeat(32));
    other.app_id = "com.someone.else".into();
    assert_eq!(
        push_result(&mut daemon, other).await,
        (false, Some(PushError::BadRequest))
    );
    let mut wordy = push(7, PushPlatform::Apns, &"ef".repeat(32));
    wordy.opaque = "Fix the login bug".into();
    assert_eq!(
        push_result(&mut daemon, wordy).await,
        (false, Some(PushError::BadRequest))
    );
    // FCM is not configured on this relay.
    assert_eq!(
        push_result(&mut daemon, push(8, PushPlatform::Fcm, "tok")).await,
        (false, Some(PushError::NotConfigured))
    );
}

#[tokio::test]
async fn per_daemon_push_limit() {
    let mock = Mock::default();
    let base = start_mock(
        Router::new()
            .route("/3/device/{*rest}", post(record))
            .with_state(mock.clone()),
    )
    .await;
    let (pem, _) = p8();
    let mut config = fast_config();
    config.limits.push_per_daemon_per_min = 2;
    config.push.apns = Some(ApnsConfig {
        key_pem: pem,
        key_id: "K".into(),
        team_id: "T".into(),
        topics: vec![],
        production_url: base.clone(),
        sandbox_url: base,
    });
    let server = Server::start(config).await;
    let (mut a, _) = register(server.addr, &daemon_key(31)).await;
    let (mut b, _) = register(server.addr, &daemon_key(32)).await;
    assert!(
        push_result(&mut a, push(1, PushPlatform::Apns, &"01".repeat(32)))
            .await
            .0
    );
    assert!(
        push_result(&mut a, push(2, PushPlatform::Apns, &"02".repeat(32)))
            .await
            .0
    );
    assert_eq!(
        push_result(&mut a, push(3, PushPlatform::Apns, &"03".repeat(32))).await,
        (false, Some(PushError::RateLimited))
    );
    assert!(
        push_result(&mut b, push(1, PushPlatform::Apns, &"04".repeat(32)))
            .await
            .0,
        "limits are per daemon"
    );
}

#[tokio::test]
async fn fcm_http_v1_with_metadata_token() {
    let mock = Mock::default();
    let token_hits = Arc::new(Mutex::new(0u32));
    let hits = token_hits.clone();
    let router = Router::new()
        .route("/v1/projects/{*rest}", post(record))
        .with_state(mock.clone())
        .route(
            "/token",
            get(move |h: HeaderMap| {
                let hits = hits.clone();
                async move {
                    assert_eq!(h["metadata-flavor"], "Google");
                    *hits.lock() += 1;
                    r#"{"access_token":"ya29.test","expires_in":3599,"token_type":"Bearer"}"#
                }
            }),
        );
    let base = start_mock(router).await;
    let mut config = fast_config();
    config.push.fcm = Some(FcmConfig {
        project_id: "fb-proj".into(),
        send_url: base.clone(),
        token_url: format!("{base}/token"),
        app_ids: vec![],
    });
    let server = Server::start(config).await;
    let (mut daemon, _) = register(server.addr, &daemon_key(33)).await;

    assert_eq!(
        push_result(&mut daemon, push(1, PushPlatform::Fcm, "fcm:tok_1")).await,
        (true, None)
    );
    let seen = mock.seen.lock()[0].clone();
    assert_eq!(seen.path, "fb-proj/messages:send");
    assert_eq!(seen.headers["authorization"], "Bearer ya29.test");
    assert_eq!(
        seen.body,
        serde_json::json!({"message": {
            "token": "fcm:tok_1",
            "notification": {"title": "tandem", "body": "Approval needed"},
            "data": {"o": "op1"},
            "android": {"collapse_key": "c0ll4pse", "priority": "HIGH", "restricted_package_name": "dev.tandem.app"}
        }})
    );
    mock.replies.lock().push((404, serde_json::json!({"error": {"status": "NOT_FOUND", "details": [{"errorCode": "UNREGISTERED"}]}})));
    assert_eq!(
        push_result(&mut daemon, push(2, PushPlatform::Fcm, "fcm:tok_1")).await,
        (false, Some(PushError::Unregistered))
    );
    assert_eq!(*token_hits.lock(), 1, "access token cached");
}
