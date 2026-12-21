//! M5 end to end across every track: a real relay (`tandem-relay`, in-process on loopback,
//! behind a capturing proxy) and the real `tandemd serve` binary with drivers (Claude on the
//! fake CLI) and the OS sandbox on (landlock, required).
//!
//! - **trust + relay + wire**: the owner pairs a phone from a pairing link (QR secret) and the
//!   SAS it types back; the phone reconnects as an owner device with its device psk. The owner
//!   invites a viewer and a driver (knock, admitted). All three connect over the relay with
//!   Noise_IKpsk2 and negotiate `channels.v1` + `zstd`.
//! - A streamed turn is visible to all; the viewer's projection redacts a planted secret the
//!   owner sees in the clear (length-preserving).
//! - The driver's prompt runs under the non-owner turn cap and taints the thread; the viewer
//!   cannot prompt.
//! - **sandbox**: every Claude launch ran with `no_new_privs` (landlock).
//! - **push**: the phone registers an APNs token; a turn finishing while it is not watching
//!   reaches a mock APNs with a content-free payload (fixed alert + opaque id), which the phone
//!   (and only the phone) resolves back to the thread with `push.resolve`.
//! - **relay**: a forced cut of every relay socket swallows the reply to the driver's turn; its
//!   session reconnects and re-sends under the same `op_id`, and the turn runs exactly once.
//!   Nothing the relay saw (every byte, WebSocket-unmasked) holds plaintext.

use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

use axum::Router;
use axum::extract::State;
use axum::routing::post;
use data_encoding::BASE64URL_NOPAD;
use p256::ecdsa::SigningKey;
use p256::pkcs8::{EncodePrivateKey, LineEnding};
use parking_lot::Mutex;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use tandem_client::client::{Session, SessionEvent};
use tandem_client::relay::{RelayConnector, RelayRoute};
use tandem_proto::{
    ClientKind, DeviceInfo, EnrollState, Enrollment, ErrorCode, Event, HarnessKind, HarnessRef,
    InteractionMode, PrincipalKind, PushEnvironment, PushPhase, PushPlatform, RelayLinkState,
    RelayStatus, Role, Rpc, RpcOk, RuntimeMode, Selection, ServerMsg, SettingsScope, ThreadId,
    TurnCap, TurnInput,
};
use tandem_relay::config::ApnsConfig;
use tandem_wire::PskRef;
use tandemd::client::{Client, ThreadView, apply_and_repair, hello};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::watch;

const DEADLINE: Duration = Duration::from_secs(60);
const TOKEN: &str = "trt_m5-e2e";
const TITLE: &str = "m5-e2e-title-4b1d";
const SECRET: &str = "sk-ant-api03-PLANTEDzq8Xv2Lk9Rt4Wm7Yp1Ns6Bc3Df5Gh0Jk";
const OWNER_PROMPT: &str = "m5-e2e-owner-prompt plant-secret";
const DRIVER_PROMPT: &str = "m5-e2e-driver-prompt-77c2";
const PUSH_PROMPT: &str = "m5-e2e-push-prompt-1a9e";
const CUT_PROMPT: &str = "m5-e2e-after-cut-5f03";
const PHONE: &str = "m5-e2e-phone-name";
const APNS_TOKEN: &str = "abababababababababababababababababababababababababababababababab";

// ---- the daemon

fn shim_binary() -> PathBuf {
    static BUILT: std::sync::Once = std::sync::Once::new();
    BUILT.call_once(|| {
        let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
        let cargo = std::env::var("CARGO").unwrap_or_else(|_| "cargo".into());
        let status = Command::new(cargo)
            .args(["build", "-p", "tandem-shim", "--bin", "tandem-shim"])
            .current_dir(&root)
            .status()
            .expect("running cargo build -p tandem-shim");
        assert!(status.success(), "cargo build -p tandem-shim failed");
    });
    let next_to = Path::new(env!("CARGO_BIN_EXE_tandemd")).with_file_name("tandem-shim");
    assert!(next_to.is_file(), "no tandem-shim at {}", next_to.display());
    next_to
}

fn install_fakes(home: &Path) -> PathBuf {
    let bin = home.join("bin");
    std::fs::create_dir_all(&bin).unwrap();
    let here = Path::new(env!("CARGO_MANIFEST_DIR"));
    for (src, dst) in [("fake_claude.py", "claude"), ("fake_codex.py", "codex")] {
        let to = bin.join(dst);
        std::fs::copy(here.join("tests/fixtures/serve").join(src), &to).unwrap();
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&to, std::fs::Permissions::from_mode(0o755)).unwrap();
    }
    let fixtures = here.join("../../fixtures");
    std::fs::write(
        bin.join("fake.json"),
        serde_json::to_vec(&json!({
            "claude_fixture": fixtures.join("claude/ok-turn.ndjson"),
            "codex_fixture": fixtures.join("codex/ok-turn.ndjson"),
        }))
        .unwrap(),
    )
    .unwrap();
    bin
}

struct Serve {
    child: Child,
    home: PathBuf,
}

impl Serve {
    fn start(home: &Path) -> Self {
        let bin = install_fakes(home);
        let child = Command::new(env!("CARGO_BIN_EXE_tandemd"))
            .arg("--home")
            .arg(home.join("tandem"))
            .arg("serve")
            .arg("--shim")
            .arg(shim_binary())
            .arg("--no-systemd-scope")
            .args(["--session-idle-close-secs", "30"])
            .env("TANDEM_CLAUDE_BIN", bin.join("claude"))
            .env("TANDEM_CODEX_BIN", bin.join("codex"))
            .env("HOME", home.join("user"))
            .env("TANDEM_ACCOUNTS_ROOT", home.join("accounts"))
            .env("TANDEM_RELAY_TOKEN", TOKEN)
            .env_remove("CLAUDE_CODE_OAUTH_TOKEN")
            .env_remove("ANTHROPIC_API_KEY")
            .env_remove("CODEX_HOME")
            .env_remove("CLAUDE_CONFIG_DIR")
            .env_remove("TANDEM_RELAY_TEST_DEVICES")
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::inherit())
            .spawn()
            .expect("spawn tandemd");
        Self {
            child,
            home: home.to_owned(),
        }
    }

    async fn connect(&self) -> Client {
        let socket = self.home.join("tandem/run/daemon.sock");
        let start = Instant::now();
        loop {
            match Client::connect_unix(&socket, hello("owner", Vec::new())).await {
                Ok(c) => return c,
                Err(_) if start.elapsed() < Duration::from_secs(20) => {
                    tokio::time::sleep(Duration::from_millis(20)).await;
                }
                Err(e) => panic!("could not connect: {e}"),
            }
        }
    }
}

impl Drop for Serve {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

/// Kills what the fake CLIs left (shim-held CLIs outlive the daemon by design).
struct ShimReaper(PathBuf);

impl Drop for ShimReaper {
    fn drop(&mut self) {
        let Ok(procs) = std::fs::read_dir("/proc") else {
            return;
        };
        let home = self.0.display().to_string();
        for p in procs.flatten() {
            let Ok(cmd) = std::fs::read(p.path().join("cmdline")) else {
                continue;
            };
            let args: Vec<String> = cmd
                .split(|b| *b == 0)
                .map(|a| String::from_utf8_lossy(a).into_owned())
                .collect();
            if args.iter().any(|a| a.starts_with(&home))
                && args
                    .first()
                    .is_some_and(|a| a.ends_with("tandem-shim") || a.contains("python"))
            {
                let _ = Command::new("kill")
                    .arg(p.file_name())
                    .stderr(Stdio::null())
                    .status();
            }
        }
    }
}

// ---- mock APNs (HTTP/2 cleartext, like the relay's own push tests)

/// One APNs request: path, JSON body, headers.
type ApnsRequest = (String, Value, Vec<(String, String)>);

#[derive(Clone, Default)]
struct Apns {
    seen: Arc<Mutex<Vec<ApnsRequest>>>,
}

async fn apns_record(State(m): State<Apns>, req: axum::extract::Request) -> &'static str {
    let path = req.uri().path().to_owned();
    let headers = req
        .headers()
        .iter()
        .map(|(k, v)| (k.to_string(), v.to_str().unwrap_or_default().to_owned()))
        .collect();
    let body = axum::body::to_bytes(req.into_body(), 1 << 20)
        .await
        .unwrap();
    m.seen.lock().push((
        path,
        serde_json::from_slice(&body).unwrap_or_default(),
        headers,
    ));
    "{}"
}

async fn start_apns() -> (Apns, String) {
    let mock = Apns::default();
    let router = Router::new()
        .route("/3/device/{*rest}", post(apns_record))
        .with_state(mock.clone());
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
    (mock, format!("http://{addr}"))
}

// ---- the relay behind a capturing proxy that can cut or freeze sockets

struct Relay {
    stop: Option<tokio::sync::oneshot::Sender<()>>,
    addr: std::net::SocketAddr,
}

impl Relay {
    async fn start(apns_url: &str) -> Self {
        let mut cfg =
            tandem_relay::Config::local(HashSet::from([Sha256::digest(TOKEN.as_bytes()).into()]));
        let key = SigningKey::from_bytes(&[7u8; 32].into()).unwrap();
        cfg.push.apns = Some(ApnsConfig {
            key_pem: key.to_pkcs8_pem(LineEnding::LF).unwrap().to_string(),
            key_id: "KEYID12345".into(),
            team_id: "TEAMID1234".into(),
            topics: vec!["dev.tandem.app".into()],
            production_url: apns_url.to_owned(),
            sandbox_url: apns_url.to_owned(),
        });
        let relay = tandem_relay::Relay::new(cfg).unwrap();
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let (stop, rx) = tokio::sync::oneshot::channel::<()>();
        tokio::spawn(async move {
            let _ = tandem_relay::serve(listener, relay, async {
                let _ = rx.await;
            })
            .await;
        });
        Self {
            stop: Some(stop),
            addr,
        }
    }
}

impl Drop for Relay {
    fn drop(&mut self) {
        if let Some(s) = self.stop.take() {
            let _ = s.send(());
        }
    }
}

#[derive(Default)]
struct Capture {
    path: String,
    up: Vec<u8>,
    down: Vec<u8>,
}

struct Flags {
    client: bool,
    freeze_down: std::sync::atomic::AtomicBool,
}

#[derive(Clone)]
struct Proxy {
    addr: std::net::SocketAddr,
    cut: watch::Sender<u64>,
    captures: Arc<Mutex<Vec<Arc<Mutex<Capture>>>>>,
    conns: Arc<Mutex<Vec<Arc<Flags>>>>,
    accepted: Arc<AtomicU64>,
}

impl Proxy {
    async fn start(relay: std::net::SocketAddr) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let p = Self {
            addr: listener.local_addr().unwrap(),
            cut: watch::Sender::new(0),
            captures: Arc::default(),
            conns: Arc::default(),
            accepted: Arc::default(),
        };
        let me = p.clone();
        tokio::spawn(async move {
            while let Ok((sock, _)) = listener.accept().await {
                me.accepted.fetch_add(1, Ordering::SeqCst);
                tokio::spawn(me.clone().pump(sock, relay));
            }
        });
        p
    }

    fn url(&self) -> String {
        format!("ws://{}", self.addr)
    }

    async fn pump(self, mut down: TcpStream, relay: std::net::SocketAddr) {
        let Ok(mut up) = TcpStream::connect(relay).await else {
            return;
        };
        let _ = (down.set_nodelay(true), up.set_nodelay(true));
        let cap = Arc::new(Mutex::new(Capture::default()));
        self.captures.lock().push(cap.clone());
        let mut head = Vec::new();
        let mut byte = [0u8; 1];
        while !head.ends_with(b"\r\n\r\n") {
            if down.read_exact(&mut byte).await.is_err() {
                return;
            }
            head.push(byte[0]);
        }
        let path = String::from_utf8_lossy(&head)
            .split_whitespace()
            .nth(1)
            .unwrap_or_default()
            .to_owned();
        let flags = Arc::new(Flags {
            client: path.starts_with("/v1/connect"),
            freeze_down: Default::default(),
        });
        self.conns.lock().push(flags.clone());
        {
            let mut c = cap.lock();
            c.path = path;
            c.up.extend_from_slice(&head);
        }
        if up.write_all(&head).await.is_err() {
            return;
        }
        let mut cut = self.cut.subscribe();
        let (mut dr, mut dw) = down.split();
        let (mut ur, mut uw) = up.split();
        let mut a = vec![0u8; 64 * 1024];
        let mut b = vec![0u8; 64 * 1024];
        loop {
            tokio::select! {
                n = dr.read(&mut a) => {
                    let Ok(n) = n else { break };
                    if n == 0 { break }
                    cap.lock().up.extend_from_slice(&a[..n]);
                    if uw.write_all(&a[..n]).await.is_err() { break }
                }
                n = ur.read(&mut b) => {
                    let Ok(n) = n else { break };
                    if n == 0 { break }
                    cap.lock().down.extend_from_slice(&b[..n]);
                    if flags.freeze_down.load(Ordering::SeqCst) { continue }
                    if dw.write_all(&b[..n]).await.is_err() { break }
                }
                _ = cut.changed() => break,
            }
        }
    }

    fn cut_all(&self) {
        self.cut.send_modify(|g| *g += 1);
    }

    fn freeze_clients(&self) {
        for f in self.conns.lock().iter().filter(|f| f.client) {
            f.freeze_down.store(true, Ordering::SeqCst);
        }
    }

    fn seen(&self) -> Vec<(String, Vec<u8>)> {
        let mut out = Vec::new();
        for c in self.captures.lock().iter() {
            let c = c.lock();
            let mut all = ws_payloads(skip_head(&c.up));
            all.extend(ws_payloads(skip_head(&c.down)));
            all.extend_from_slice(&c.up);
            all.extend_from_slice(&c.down);
            out.push((c.path.clone(), all));
        }
        out
    }
}

fn skip_head(b: &[u8]) -> &[u8] {
    match b.windows(4).position(|w| w == b"\r\n\r\n") {
        Some(i) => &b[i + 4..],
        None => &[],
    }
}

/// Concatenated payloads of the WebSocket frames in `b` (client frames unmasked).
fn ws_payloads(mut b: &[u8]) -> Vec<u8> {
    let mut out = Vec::new();
    while b.len() >= 2 {
        let masked = b[1] & 0x80 != 0;
        let mut len = u64::from(b[1] & 0x7f);
        let mut at = 2;
        if len == 126 {
            if b.len() < 4 {
                break;
            }
            len = u64::from(u16::from_be_bytes([b[2], b[3]]));
            at = 4;
        } else if len == 127 {
            if b.len() < 10 {
                break;
            }
            len = u64::from_be_bytes(b[2..10].try_into().unwrap());
            at = 10;
        }
        let key = if masked {
            if b.len() < at + 4 {
                break;
            }
            let k = [b[at], b[at + 1], b[at + 2], b[at + 3]];
            at += 4;
            Some(k)
        } else {
            None
        };
        let end = at + len as usize;
        if b.len() < end {
            break;
        }
        out.extend(
            b[at..end]
                .iter()
                .enumerate()
                .map(|(i, x)| key.map_or(*x, |k| x ^ k[i % 4])),
        );
        b = &b[end..];
    }
    out
}

fn contains(hay: &[u8], needle: &str) -> bool {
    hay.windows(needle.len()).any(|w| w == needle.as_bytes())
}

// ---- helpers

async fn set(c: &Client, key: &str, value: Value) {
    c.call(Rpc::SettingsSet {
        scope: SettingsScope::Daemon,
        key: key.into(),
        value,
    })
    .await
    .unwrap();
}

async fn wait_status(c: &Client, cond: impl Fn(&RelayStatus) -> bool) -> RelayStatus {
    let start = Instant::now();
    loop {
        let RpcOk::Relay { status } = c.call(Rpc::RelayStatus).await.unwrap() else {
            panic!()
        };
        if cond(&status) {
            return status;
        }
        assert!(start.elapsed() < DEADLINE, "relay status: {status:?}");
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

fn device_info(name: &str, kind: ClientKind) -> DeviceInfo {
    DeviceInfo {
        name: name.into(),
        kind,
        platform: "ios".into(),
    }
}

fn turn(t: ThreadId, text: &str) -> Rpc {
    Rpc::TurnSend {
        thread_id: t,
        input: TurnInput {
            text: text.into(),
            attachments: Vec::new(),
        },
    }
}

async fn enrolled(c: &mut Client) -> Enrollment {
    loop {
        let m = c.next_within(DEADLINE).await.expect("enrollment arrives");
        if let ServerMsg::Enrolled(e) = m.msg {
            return e;
        }
    }
}

/// The route an enrolled device reconnects with: the link's relay and pinned key, the
/// enrollment's grant and device psk, the same static key.
fn device_route(link_route: &RelayRoute, e: &Enrollment, private: [u8; 32]) -> RelayRoute {
    RelayRoute {
        relay_url: link_route.relay_url.clone(),
        daemon_id: link_route.daemon_id.clone(),
        daemon_static: link_route.daemon_static,
        grant: e.grant.clone(),
        psk: PskRef::Device(e.device_id.to_string()),
        secret: BASE64URL_NOPAD
            .decode(e.device_secret.as_bytes())
            .unwrap()
            .try_into()
            .unwrap(),
        client_private: private,
    }
}

async fn over_relay(route: &RelayRoute, name: &str) -> Client {
    let stream = tandem_client::relay::connect(route)
        .await
        .expect("relay connect");
    Client::connect(stream, hello(name, Vec::new()))
        .await
        .expect("welcome over the relay")
}

/// Applies `c`'s stream to `view` until `done` holds for an event of thread `t`.
async fn follow(c: &mut Client, t: ThreadId, view: &mut ThreadView, done: impl Fn(&Event) -> bool) {
    let deadline = Instant::now() + DEADLINE;
    loop {
        let rx = c
            .next_within(deadline.saturating_duration_since(Instant::now()))
            .await
            .unwrap_or_else(|| panic!("stalled: {:?}", view.texts()));
        apply_and_repair(c, t, view, &rx.msg).await.expect("repair");
        if let ServerMsg::Event(env) = &rx.msg
            && env.thread_id == t
            && done(&env.event)
        {
            return;
        }
    }
}

fn completed(e: &Event) -> bool {
    matches!(e, Event::RunCompleted { .. })
}

fn last_text(view: &ThreadView) -> String {
    view.texts()
        .last()
        .map(|(_, t, _)| t.clone())
        .unwrap_or_default()
}

/// Joins a `role` invite of `t` through the relay (knock, admitted by the owner) and
/// reconnects with the enrollment. Returns the client, its route and its enrollment.
async fn join(
    phone: &Client,
    owner: &mut Client,
    t: ThreadId,
    role: Role,
    name: &str,
) -> (Client, RelayRoute, Enrollment) {
    let RpcOk::Invite { invite } = phone
        .call(Rpc::InviteCreate {
            threads: vec![t],
            role,
            max_uses: 1,
            ttl_secs: 3600,
            knock: true,
        })
        .await
        .unwrap()
    else {
        panic!("invite")
    };
    let link = invite.link.expect("the link comes once, on creation");
    let (private, _) = tandem_wire::noise::generate_keypair().unwrap();
    let route = tandem_client::relay::route_from_link(&link, private).unwrap();
    assert_eq!(route.psk, PskRef::Invite(invite.invite_id.to_string()));
    let mut pending = over_relay(&route, name).await;
    assert_eq!(pending.welcome.principal.kind, PrincipalKind::Pending);
    assert!(
        pending.welcome.caps.is_empty(),
        "pending stays on channel 0"
    );
    let r = pending
        .call(Rpc::InviteKnock {
            invite_id: invite.invite_id,
            name: name.into(),
            device: device_info(name, ClientKind::Desktop),
            requested_role: None,
        })
        .await
        .unwrap();
    assert!(matches!(
        r,
        RpcOk::Enroll {
            state: EnrollState::AwaitingOwner
        }
    ));
    let knock = loop {
        let m = owner.next_within(DEADLINE).await.expect("knock");
        if let ServerMsg::Knock(k) = m.msg {
            break k;
        }
    };
    assert_eq!(knock.name, name);
    phone
        .call(Rpc::InviteAdmit {
            invite_id: knock.invite_id,
            principal_id: knock.principal_id,
            admit: true,
            persistent: false,
        })
        .await
        .unwrap();
    let e = enrolled(&mut pending).await;
    assert_eq!(e.principal.kind, PrincipalKind::Guest);
    let droute = device_route(&route, &e, private);
    let c = over_relay(&droute, name).await;
    assert_eq!(c.welcome.principal.kind, PrincipalKind::Guest);
    (c, droute, e)
}

fn assert_plan_and_zstd(c: &Client, who: &str) {
    assert_eq!(
        c.welcome.caps,
        [tandem_proto::caps::CHANNELS, tandem_proto::caps::ZSTD],
        "{who}"
    );
    assert!(c.compressed(), "{who} negotiated zstd");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn m5_relay_trust_sandbox_push_wire_end_to_end() {
    let dir = tempfile::tempdir().unwrap();
    let home = std::fs::canonicalize(dir.path()).unwrap();
    let _reaper = ShimReaper(home.clone());
    let (apns, apns_url) = start_apns().await;
    let relay = Relay::start(&apns_url).await;
    let proxy = Proxy::start(relay.addr).await;
    let serve = Serve::start(&home);
    let mut owner = serve.connect().await;
    set(&owner, "sandbox.mode", json!("landlock")).await;
    set(&owner, "sandbox.required", json!(true)).await;
    set(&owner, "relay.url", json!(proxy.url())).await;
    set(&owner, "relay.enabled", json!(true)).await;
    wait_status(&owner, |s| s.state == RelayLinkState::Online).await;

    // ---- pairing: QR secret + SAS
    let RpcOk::PairingOffer { offer } = owner
        .call(Rpc::PairingStart {
            name_hint: Some(PHONE.into()),
        })
        .await
        .unwrap()
    else {
        panic!("offer")
    };
    let (phone_key, _) = tandem_wire::noise::generate_keypair().unwrap();
    let link_route = tandem_client::relay::route_from_link(&offer.link, phone_key).unwrap();
    assert_eq!(link_route.relay_url, proxy.url());
    let stream = tandem_client::relay::connect(&link_route).await.unwrap();
    let sas = tandem_client::relay::sas_of(stream.as_ref()).unwrap();
    let mut pending = Client::connect(stream, hello(PHONE, Vec::new()))
        .await
        .unwrap();
    assert_eq!(pending.welcome.principal.kind, PrincipalKind::Pending);
    let r = pending
        .call(Rpc::PairingClaim {
            pairing_id: offer.pairing_id,
            device: device_info(PHONE, ClientKind::Phone),
        })
        .await
        .unwrap();
    assert!(matches!(
        r,
        RpcOk::Enroll {
            state: EnrollState::AwaitingConfirmation
        }
    ));
    // The owner types the code the phone shows.
    owner
        .call(Rpc::PairingConfirm {
            pairing_id: offer.pairing_id,
            sas,
        })
        .await
        .unwrap();
    let phone_enrollment = enrolled(&mut pending).await;
    assert_eq!(phone_enrollment.principal.kind, PrincipalKind::OwnerDevice);
    drop(pending);
    let phone_route = device_route(&link_route, &phone_enrollment, phone_key);
    let mut phone = over_relay(&phone_route, PHONE).await;
    assert_eq!(phone.welcome.principal.kind, PrincipalKind::OwnerDevice);
    assert_plan_and_zstd(&phone, "phone");
    // relay.grant refreshes the phone's route grant (owner devices too: every grant ends
    // within DEVICE_GRANT_TTL_SECS; the UI calls this within 30 days of expiry).
    let RpcOk::RelayGrant { grant, .. } = phone.call(Rpc::RelayGrant).await.unwrap() else {
        panic!()
    };
    assert!(grant.contains('.'));

    // ---- a thread, a viewer and a driver
    let RpcOk::Thread { thread } = phone
        .call(Rpc::ThreadCreate {
            project_id: None,
            title: Some(TITLE.into()),
            selection: Some(Selection {
                harness: HarnessRef {
                    kind: HarnessKind::Claude,
                    agent: None,
                },
                account_id: None,
                model: None,
                effort: None,
                mode: RuntimeMode::FullAccess,
                interaction: InteractionMode::Default,
            }),
            worktree: false,
        })
        .await
        .unwrap()
    else {
        panic!()
    };
    let t = thread.thread_id;
    let (mut viewer, _, _) = join(&phone, &mut owner, t, Role::Viewer, "m5-viewer").await;
    let (mut driver, driver_route, _) =
        join(&phone, &mut owner, t, Role::Driver, "m5-driver").await;
    assert_plan_and_zstd(&viewer, "viewer");
    assert_plan_and_zstd(&driver, "driver");

    for c in [&phone, &viewer, &driver, &owner] {
        c.call(Rpc::Subscribe {
            thread_id: t,
            from_seq: None,
        })
        .await
        .unwrap();
    }

    // ---- a streamed turn, visible to all; the viewer's copy is redacted
    phone.call(turn(t, OWNER_PROMPT)).await.unwrap();
    let (mut pv, mut vv, mut dv, mut ov) = Default::default();
    follow(&mut phone, t, &mut pv, completed).await;
    follow(&mut viewer, t, &mut vv, completed).await;
    follow(&mut driver, t, &mut dv, completed).await;
    follow(&mut owner, t, &mut ov, completed).await;
    let clear = last_text(&pv);
    assert!(clear.contains(SECRET), "the owner sees the answer: {clear}");
    assert_eq!(last_text(&ov), clear);
    let redacted = last_text(&vv);
    assert!(
        redacted.starts_with("the deploy key is ") && redacted.ends_with(" and nothing else"),
        "the viewer saw the streamed answer: {redacted}"
    );
    assert!(!redacted.contains(SECRET), "redacted for the viewer");
    assert_eq!(redacted.len(), clear.len(), "length-preserving redaction");
    assert!(
        !last_text(&dv).contains(SECRET),
        "redacted for the driver too"
    );
    for c in [&viewer, &driver] {
        assert!(
            c.wire_stats().compressed_in > 0,
            "events arrived compressed"
        );
    }

    // ---- sandbox: the Claude launch ran confined (landlock sets no_new_privs)
    let calls = std::fs::read_to_string(home.join("bin/calls.jsonl")).unwrap();
    let launches: Vec<Value> = calls
        .lines()
        .filter_map(|l| serde_json::from_str::<Value>(l).ok())
        .filter(|v| v["cli"] == "claude" && v.get("argv").is_some())
        .collect();
    assert!(!launches.is_empty());
    for l in &launches {
        assert_eq!(l["no_new_privs"], "1", "unsandboxed launch: {l}");
    }

    // ---- the viewer cannot prompt; the driver's prompt runs capped and taints
    let err = viewer.call(turn(t, "viewer prompt")).await.unwrap_err();
    assert_eq!(err.code, ErrorCode::Forbidden);
    driver.call(turn(t, DRIVER_PROMPT)).await.unwrap();
    follow(&mut owner, t, &mut ov, completed).await;
    let caps: Vec<Option<TurnCap>> = ov
        .events
        .iter()
        .filter_map(|e| match &e.event {
            Event::RunStarted { cap, .. } => Some(*cap),
            _ => None,
        })
        .collect();
    assert_eq!(caps.first(), Some(&None), "the owner's turn is uncapped");
    assert_eq!(
        caps.last(),
        Some(&Some(TurnCap::NON_OWNER_DEFAULT)),
        "the driver's turn runs under the non-owner cap"
    );
    assert!(
        ov.events.iter().any(|e| matches!(
            &e.event,
            Event::ThreadTainted {
                tainted: true,
                cap: Some(_)
            }
        )),
        "the driver's input taints the thread"
    );
    assert!(
        ov.texts().iter().any(|(_, t, _)| t.contains(DRIVER_PROMPT)),
        "the driver's prompt ran"
    );

    // ---- push: the phone registers, stops watching, and a finished turn reaches APNs
    phone
        .call(Rpc::PushRegister {
            platform: PushPlatform::Apns,
            token: APNS_TOKEN.into(),
            environment: PushEnvironment::Sandbox,
            app_id: "dev.tandem.app".into(),
        })
        .await
        .unwrap();
    phone.call(Rpc::Unsubscribe { thread_id: t }).await.unwrap();
    let before = apns.seen.lock().len();
    driver.call(turn(t, PUSH_PROMPT)).await.unwrap();
    follow(&mut owner, t, &mut ov, completed).await;
    let deadline = Instant::now() + DEADLINE;
    let (path, body, headers) = loop {
        if let Some(s) = apns.seen.lock().get(before..).and_then(|s| {
            s.iter()
                .find(|(_, b, _)| b["aps"]["alert"]["body"] == "Turn finished")
                .cloned()
        }) {
            break s;
        }
        assert!(Instant::now() < deadline, "no push: {:?}", apns.seen.lock());
        tokio::time::sleep(Duration::from_millis(50)).await;
    };
    assert_eq!(path, format!("/3/device/{APNS_TOKEN}"));
    let opaque = body["o"].as_str().expect("opaque id").to_owned();
    assert_eq!(
        body,
        json!({"aps": {"alert": {"title": "tandem", "body": "Turn finished"}, "sound": "default"}, "o": opaque}),
        "content-free: a fixed alert and the opaque id, nothing else"
    );
    let all = format!("{body} {headers:?}");
    for leak in [&t.to_string(), TITLE, PUSH_PROMPT, DRIVER_PROMPT, PHONE] {
        assert!(!all.contains(leak), "the push carried {leak:?}");
    }
    // The tap resolves over E2E, for the phone only.
    let RpcOk::PushTarget { thread_id, phase } = phone
        .call(Rpc::PushResolve {
            opaque: opaque.clone(),
        })
        .await
        .unwrap()
    else {
        panic!()
    };
    assert_eq!((thread_id, phase), (t, PushPhase::Completed));
    let err = viewer.call(Rpc::PushResolve { opaque }).await.unwrap_err();
    assert_eq!(err.code, ErrorCode::NotFound);
    let RpcOk::Devices { devices } = phone.call(Rpc::DeviceList).await.unwrap() else {
        panic!()
    };
    assert!(
        devices.iter().any(
            |d| d.device_id == phone_enrollment.device_id && d.push == Some(PushPlatform::Apns)
        )
    );

    // ---- forced relay cut: the driver's re-send under its op_id runs exactly once
    drop((phone, viewer, driver));
    let mut session = Session::start(
        Arc::new(RelayConnector {
            route: driver_route.clone(),
        }),
        "m5-driver-session",
    );
    match session.next_within(DEADLINE).await {
        Some(SessionEvent::Connected { welcome, .. }) => {
            assert_eq!(welcome.principal.kind, PrincipalKind::Guest);
            assert_eq!(
                welcome.caps,
                [tandem_proto::caps::CHANNELS, tandem_proto::caps::ZSTD]
            );
        }
        other => panic!("{other:?}"),
    }
    let runs = |v: &ThreadView| {
        v.events
            .iter()
            .filter(|e| matches!(e.event, Event::RunStarted { .. }))
            .count()
    };
    let starts_before = runs(&ov);
    proxy.freeze_clients();
    let caller = session.caller();
    let sent = tokio::spawn(async move { caller.call(turn(t, CUT_PROMPT)).await });
    follow(&mut owner, t, &mut ov, |e| {
        matches!(e, Event::RunStarted { .. })
    })
    .await;
    assert!(
        !sent.is_finished(),
        "the reply is stuck in the frozen socket"
    );
    let accepted = proxy.accepted.load(Ordering::SeqCst);
    proxy.cut_all();
    let deadline = Instant::now() + DEADLINE;
    loop {
        match session
            .next_within(deadline.saturating_duration_since(Instant::now()))
            .await
        {
            Some(SessionEvent::Connected { .. }) => break,
            Some(_) => {}
            None => panic!("no reconnect after the cut"),
        }
    }
    let reply = tokio::time::timeout(DEADLINE, sent).await.unwrap().unwrap();
    assert!(reply.is_ok(), "{reply:?}");
    assert!(proxy.accepted.load(Ordering::SeqCst) >= accepted + 2);
    follow(&mut owner, t, &mut ov, completed).await;
    tokio::time::sleep(Duration::from_millis(500)).await;
    while let Some(rx) = owner.next_within(Duration::from_millis(100)).await {
        apply_and_repair(&owner, t, &mut ov, &rx.msg).await.unwrap();
    }
    assert_eq!(runs(&ov), starts_before + 1, "the re-send ran twice");
    assert_eq!(
        ov.texts()
            .iter()
            .filter(|(_, x, _)| x.contains(CUT_PROMPT))
            .count(),
        1
    );
    session.close();

    // ---- the relay saw ciphertext only
    let seen = proxy.seen();
    assert!(seen.iter().any(|(p, _)| p.starts_with("/v1/daemon")));
    assert!(
        seen.iter()
            .filter(|(p, _)| p.starts_with("/v1/connect"))
            .count()
            >= 6
    );
    for (path, bytes) in &seen {
        for marker in [
            TITLE,
            SECRET,
            OWNER_PROMPT,
            DRIVER_PROMPT,
            PUSH_PROMPT,
            CUT_PROMPT,
            PHONE,
            "m5-viewer",
            "m5-driver",
            "the deploy key",
        ] {
            assert!(
                !contains(bytes, marker),
                "{path} carried {marker:?} in the clear"
            );
        }
        assert!(!contains(bytes, "turn.send") && !contains(bytes, "invite.knock"));
    }
}
