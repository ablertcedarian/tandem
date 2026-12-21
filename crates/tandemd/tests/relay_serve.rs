//! `tandemd serve` (real binary, real Claude driver on the fake CLI, plus the replay harness
//! for approvals) reached through a real relay (`tandem-relay`, in-process on loopback) with
//! Noise_IKpsk2 end to end (`docs/M5-INTERFACES.md` §3):
//! - the daemon registers over its outbound relay link once `relay.enabled`/`relay.url` are set;
//! - a device connects through the relay (grant, Noise with its device psk, Hello/Welcome),
//!   runs a streamed turn and answers an approval;
//! - a [`Session`] over the relay survives a forced cut of every relay socket: the turn it sent
//!   (whose reply the cut swallowed) is re-sent under its `op_id` and runs exactly once;
//! - a silent relay path is declared dead after 25 s (the mux PINGs every 10 s);
//! - a second daemon process with the same key is refused (`duplicate`) and the live one is
//!   alerted;
//! - nothing the relay saw (every byte of every socket, WebSocket-unmasked) contains plaintext.
//!
//! The device is enrolled through the relay track's test stand-in (`TANDEM_RELAY_TEST_DEVICES`)
//! because pairing belongs to the trust track, which has not merged yet.

use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::{Duration, Instant};

use data_encoding::BASE64URL_NOPAD;
use parking_lot::Mutex;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use tandem_client::client::{Session, SessionEvent};
use tandem_client::relay::{RelayConnector, RelayRoute};
use tandem_proto::relay::GrantKind;
use tandem_proto::{
    ApprovalDecision, Event, HarnessKind, HarnessRef, InteractionMode, RelayLinkState, RelayStatus,
    RequestAnswer, Rpc, RpcOk, RunOutcome, RuntimeMode, Selection, ServerMsg, SettingsScope,
    ThreadId, TurnInput,
};
use tandem_wire::PskRef;
use tandemd::client::{Client, ThreadView, apply_and_repair, hello};
use tandemd::relay::DaemonIdentity;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::watch;

const DEADLINE: Duration = Duration::from_secs(60);
const TOKEN: &str = "trt_relay-serve-test";
const DEVICE_ID: &str = "01KDEV1CE0000000000000000A";
// Plaintext markers: none of these may appear in anything the relay saw.
const TITLE: &str = "relay-e2e-title-7f3a";
const PROMPT: &str = "relay-e2e-prompt-b41c please answer";
const PROMPT_AFTER_CUT: &str = "relay-e2e-after-cut-9d2e";
const CLIENT_NAME: &str = "relay-e2e-device-5c77";
/// The prompt the approval fixture was recorded with (the replay harness checks it).
const REPLAY_PROMPT: &str =
    "The header tests in crates/foo fail on CRLF input. Find out why and fix it.";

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

/// The fake Claude/Codex CLIs (as in `serve_drivers.rs`).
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

fn approval_fixture() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../../fixtures/long-tools-approval.json")
}

struct Serve {
    child: Child,
    home: PathBuf,
}

impl Serve {
    /// `drivers`: the real drivers on the fake CLIs; otherwise `--no-drivers`.
    fn start(home: &Path, drivers: bool, devices: Option<&Path>) -> Self {
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_tandemd"));
        cmd.arg("--home").arg(home.join("tandem")).arg("serve");
        if drivers {
            let bin = install_fakes(home);
            cmd.arg("--shim")
                .arg(shim_binary())
                .arg("--no-systemd-scope")
                .env("TANDEM_CLAUDE_BIN", bin.join("claude"))
                .env("TANDEM_CODEX_BIN", bin.join("codex"));
        } else {
            cmd.arg("--no-drivers")
                .env("TANDEM_CLAUDE_BIN", home.join("no-claude"))
                .env("TANDEM_CODEX_BIN", home.join("no-codex"));
        }
        cmd.arg("--fixture")
            .arg(approval_fixture())
            .args(["--replay-speed", "20", "--session-idle-close-secs", "30"])
            .env("HOME", home.join("user"))
            .env("TANDEM_ACCOUNTS_ROOT", home.join("accounts"))
            .env("TANDEM_RELAY_TOKEN", TOKEN)
            .env_remove("CLAUDE_CODE_OAUTH_TOKEN")
            .env_remove("ANTHROPIC_API_KEY")
            .env_remove("CODEX_HOME")
            .env_remove("CLAUDE_CONFIG_DIR")
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::inherit());
        if let Some(d) = devices {
            cmd.env("TANDEM_RELAY_TEST_DEVICES", d);
        }
        Self {
            child: cmd.spawn().expect("spawn tandemd"),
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

    fn identity(&self) -> tandemd::relay::FileIdentity {
        tandemd::relay::FileIdentity::load_or_create(&self.home.join("tandem/keys")).unwrap()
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

// ---- the relay, behind a capturing proxy that can cut or freeze sockets

struct Relay {
    stop: Option<tokio::sync::oneshot::Sender<()>>,
    addr: std::net::SocketAddr,
}

impl Relay {
    async fn start() -> Self {
        Self::start_with(|_| {}).await
    }

    async fn start_with(tune: impl FnOnce(&mut tandem_relay::Config)) -> Self {
        let mut cfg =
            tandem_relay::Config::local(HashSet::from([Sha256::digest(TOKEN.as_bytes()).into()]));
        cfg.timers.duplicate_probe = Duration::from_millis(1500);
        tune(&mut cfg);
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

/// Everything one proxied socket carried, per direction (`up` = toward the relay).
#[derive(Default)]
struct Capture {
    path: String,
    up: Vec<u8>,
    down: Vec<u8>,
}

struct ConnFlags {
    client: bool,
    /// Discard relay → peer bytes.
    freeze_down: AtomicBool,
    /// Discard peer → relay bytes.
    freeze_up: AtomicBool,
}

#[derive(Clone)]
struct Proxy {
    addr: std::net::SocketAddr,
    cut: watch::Sender<u64>,
    captures: Arc<Mutex<Vec<Arc<Mutex<Capture>>>>>,
    conns: Arc<Mutex<Vec<Arc<ConnFlags>>>>,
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
        // The request head names the socket (`/v1/daemon` or `/v1/connect`).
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
        let flags = Arc::new(ConnFlags {
            client: path.starts_with("/v1/connect"),
            freeze_down: AtomicBool::new(false),
            freeze_up: AtomicBool::new(false),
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
                    if flags.freeze_up.load(Ordering::SeqCst) { continue }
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

    /// Closes every proxied socket at once (daemon and clients): a relay cut.
    fn cut_all(&self) {
        self.cut.send_modify(|g| *g += 1);
    }

    /// Stops delivering relay → client bytes on the client sockets open now.
    fn freeze_clients(&self, down: bool, up: bool) {
        for f in self.conns.lock().iter().filter(|f| f.client) {
            f.freeze_down.store(down, Ordering::SeqCst);
            f.freeze_up.store(up, Ordering::SeqCst);
        }
    }

    /// The WebSocket payloads (unmasked) of every socket, with the raw bytes.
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

/// Concatenated payloads of the WebSocket frames in `b` (client frames are masked; RFC 6455
/// §5.2). Stops at a truncated frame (a cut socket).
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

fn b64(b: &[u8]) -> String {
    BASE64URL_NOPAD.encode(b)
}

/// The device's keys, enrolled through the test stand-in file (0600). The enrollment ends
/// two hours from now (a guest-style key), so `relay.grant` must cap its grant there.
struct Device {
    private: [u8; 32],
    secret: [u8; 32],
    file: PathBuf,
    expires_ms: u64,
}

impl Device {
    fn enroll(dir: &Path) -> Self {
        let (private, public) = tandem_wire::noise::generate_keypair().unwrap();
        let secret: [u8; 32] = Sha256::digest(b"relay-serve-device-secret").into();
        let file = dir.join("devices.json");
        let expires_ms = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_millis() as u64
            + 2 * 3600 * 1000;
        std::fs::write(
            &file,
            serde_json::to_vec(&json!({"devices": [{
                "device_id": DEVICE_ID,
                "name": "test phone",
                "secret": b64(&secret),
                "static_pub": b64(&public),
                "expires_ms": expires_ms,
            }]}))
            .unwrap(),
        )
        .unwrap();
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&file, std::fs::Permissions::from_mode(0o600)).unwrap();
        Self {
            private,
            secret,
            file,
            expires_ms,
        }
    }

    fn route(&self, serve: &Serve, relay_url: &str) -> RelayRoute {
        let id = serve.identity();
        let exp = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_secs()
            + 3600;
        RelayRoute {
            relay_url: relay_url.to_owned(),
            daemon_id: id.daemon_id().to_owned(),
            daemon_static: id.x25519_public(),
            grant: tandemd::relay::mint_grant(&id, GrantKind::Device, DEVICE_ID, exp, [7; 16]),
            psk: PskRef::Device(DEVICE_ID.into()),
            secret: self.secret,
            client_private: self.private,
        }
    }
}

async fn set(c: &Client, key: &str, value: Value) {
    c.call(Rpc::SettingsSet {
        scope: SettingsScope::Daemon,
        key: key.into(),
        value,
    })
    .await
    .unwrap();
}

async fn relay_status(c: &Client) -> RelayStatus {
    match c.call(Rpc::RelayStatus).await.unwrap() {
        RpcOk::Relay { status } => status,
        other => panic!("{other:?}"),
    }
}

async fn wait_status(c: &Client, what: &str, cond: impl Fn(&RelayStatus) -> bool) -> RelayStatus {
    let start = Instant::now();
    loop {
        let s = relay_status(c).await;
        if cond(&s) {
            return s;
        }
        assert!(
            start.elapsed() < DEADLINE,
            "timed out waiting for {what}: {s:?}"
        );
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

fn selection(harness: HarnessRef) -> Selection {
    Selection {
        harness,
        account_id: None,
        model: None,
        effort: None,
        mode: RuntimeMode::ApprovalRequired,
        interaction: InteractionMode::Default,
    }
}

async fn create_thread(c: &Client, harness: HarnessRef) -> ThreadId {
    let RpcOk::Thread { thread } = c
        .call(Rpc::ThreadCreate {
            project_id: None,
            title: Some(TITLE.into()),
            selection: Some(selection(harness)),
            worktree: false,
        })
        .await
        .unwrap()
    else {
        panic!()
    };
    thread.thread_id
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

/// Follows `t` until a run completes, approving every request on the way; returns the outcome
/// and how many approvals were answered.
async fn run_to_end(c: &mut Client, t: ThreadId, view: &mut ThreadView) -> (RunOutcome, usize) {
    let deadline = Instant::now() + DEADLINE;
    let mut approvals = 0;
    loop {
        let left = deadline.saturating_duration_since(Instant::now());
        let rx = c
            .next_within(left)
            .await
            .unwrap_or_else(|| panic!("stalled at seq {}: {:?}", view.head_seq.0, view.texts()));
        apply_and_repair(c, t, view, &rx.msg).await.expect("repair");
        if let ServerMsg::Event(env) = &rx.msg {
            match &env.event {
                Event::RequestOpened { request } => {
                    c.call(Rpc::RequestAnswer {
                        thread_id: t,
                        request_id: request.request_id,
                        answer: RequestAnswer::Approval {
                            decision: ApprovalDecision::Accept,
                            feedback: None,
                        },
                    })
                    .await
                    .expect("answer");
                    approvals += 1;
                }
                Event::RunCompleted { outcome, .. } => return (outcome.clone(), approvals),
                _ => {}
            }
        }
    }
}

fn run_starts(view: &ThreadView) -> usize {
    view.events
        .iter()
        .filter(|e| matches!(e.event, Event::RunStarted { .. }))
        .count()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn relay_noise_turn_approval_cut_resend_duplicate_and_no_plaintext() {
    let home = tempfile::tempdir().unwrap();
    let _reaper = ShimReaper(home.path().to_owned());
    let relay = Relay::start().await;
    let proxy = Proxy::start(relay.addr).await;
    let device = Device::enroll(home.path());
    let serve = Serve::start(home.path(), true, Some(&device.file));
    let owner = serve.connect().await;

    // Off until configured; then online.
    assert_eq!(relay_status(&owner).await.state, RelayLinkState::Off);
    set(&owner, "relay.url", json!(proxy.url())).await;
    set(&owner, "relay.enabled", json!(true)).await;
    let online = wait_status(&owner, "online", |s| s.state == RelayLinkState::Online).await;
    assert_eq!(online.daemon_id, serve.identity().daemon_id());
    assert_eq!(online.url.as_deref(), Some(proxy.url().as_str()));

    // A device through the relay: grant, Noise IKpsk2 with its device psk, Hello/Welcome.
    let route = device.route(&serve, &proxy.url());
    let stream = tandem_client::relay::connect(&route)
        .await
        .expect("relay connect");
    let sas = tandem_client::relay::sas_of(stream.as_ref()).unwrap();
    assert_eq!(sas.len(), 6);
    let mut c = Client::connect(stream, hello(CLIENT_NAME, Vec::new()))
        .await
        .expect("welcome over the relay");
    assert_eq!(c.welcome.daemon_id, online.daemon_id);
    let st = wait_status(&owner, "one client", |s| s.clients == 1).await;
    assert_eq!(st.state, RelayLinkState::Online);

    // A streamed turn on the real Claude driver (fake CLI).
    let claude = create_thread(
        &c,
        HarnessRef {
            kind: HarnessKind::Claude,
            agent: None,
        },
    )
    .await;
    c.call(Rpc::Subscribe {
        thread_id: claude,
        from_seq: None,
    })
    .await
    .unwrap();
    c.call(turn(claude, PROMPT)).await.unwrap();
    let mut view = ThreadView::default();
    let (outcome, _) = run_to_end(&mut c, claude, &mut view).await;
    assert_eq!(outcome, RunOutcome::Completed, "{:#?}", view.events);
    assert_eq!(
        view.texts().last().unwrap().1,
        "ok",
        "the fake's answer, streamed"
    );
    assert!(view.texts().iter().any(|(_, t, _)| t.contains(PROMPT)));

    // An approval on the replay harness, answered over the relay.
    let replay = create_thread(
        &c,
        HarnessRef {
            kind: HarnessKind::Acp,
            agent: Some("replay:long-tools-approval".into()),
        },
    )
    .await;
    c.call(Rpc::Subscribe {
        thread_id: replay,
        from_seq: None,
    })
    .await
    .unwrap();
    c.call(turn(replay, REPLAY_PROMPT)).await.unwrap();
    let mut rview = ThreadView::default();
    let (outcome, approvals) = run_to_end(&mut c, replay, &mut rview).await;
    assert_eq!(outcome, RunOutcome::Completed);
    assert!(approvals >= 1, "the fixture asks for approval");
    drop(c);

    // Reconnect across a forced relay cut, with op_id re-send: the daemon runs the turn and
    // answers, the cut swallows the answer, the session re-sends under the same op_id after
    // reconnecting, and the turn runs once.
    let mut session = Session::start(
        Arc::new(RelayConnector {
            route: route.clone(),
        }),
        CLIENT_NAME,
    );
    match session.next_within(DEADLINE).await {
        Some(SessionEvent::Connected { .. }) => {}
        other => panic!("{other:?}"),
    }
    let mut watch_view = ThreadView::default();
    let mut watcher = serve.connect().await;
    watcher
        .call(Rpc::Subscribe {
            thread_id: claude,
            from_seq: None,
        })
        .await
        .unwrap();
    // Drain the watcher's snapshot.
    let starts_before = {
        let deadline = Instant::now() + Duration::from_millis(500);
        while let Some(rx) = watcher
            .next_within(deadline.saturating_duration_since(Instant::now()))
            .await
        {
            apply_and_repair(&watcher, claude, &mut watch_view, &rx.msg)
                .await
                .unwrap();
        }
        run_starts(&watch_view)
    };
    proxy.freeze_clients(true, false);
    let caller = session.caller();
    let sent = tokio::spawn(async move { caller.call(turn(claude, PROMPT_AFTER_CUT)).await });
    // The daemon got it and started the run; its answer is stuck in the frozen socket.
    let deadline = Instant::now() + DEADLINE;
    while run_starts(&watch_view) == starts_before {
        let rx = watcher
            .next_within(deadline.saturating_duration_since(Instant::now()))
            .await
            .expect("the turn never started");
        apply_and_repair(&watcher, claude, &mut watch_view, &rx.msg)
            .await
            .unwrap();
    }
    assert!(!sent.is_finished(), "the reply must not have arrived");
    let accepted_before = proxy.accepted.load(Ordering::SeqCst);
    proxy.cut_all();
    // The session reconnects (the daemon re-registers first) and the re-send is answered.
    let mut reconnected = false;
    let deadline = Instant::now() + DEADLINE;
    while !reconnected {
        match session
            .next_within(deadline.saturating_duration_since(Instant::now()))
            .await
        {
            Some(SessionEvent::Connected { .. }) => reconnected = true,
            Some(_) => {}
            None => panic!("no reconnect"),
        }
    }
    let reply = tokio::time::timeout(DEADLINE, sent).await.unwrap().unwrap();
    assert!(reply.is_ok(), "{reply:?}");
    assert!(proxy.accepted.load(Ordering::SeqCst) >= accepted_before + 2);
    // Let the run finish and check it ran exactly once.
    let deadline = Instant::now() + DEADLINE;
    loop {
        let rx = watcher
            .next_within(deadline.saturating_duration_since(Instant::now()))
            .await
            .expect("run never completed");
        apply_and_repair(&watcher, claude, &mut watch_view, &rx.msg)
            .await
            .unwrap();
        if matches!(&rx.msg, ServerMsg::Event(e) if matches!(e.event, Event::RunCompleted { .. })) {
            break;
        }
    }
    tokio::time::sleep(Duration::from_millis(500)).await;
    while let Some(rx) = watcher.next_within(Duration::from_millis(100)).await {
        apply_and_repair(&watcher, claude, &mut watch_view, &rx.msg)
            .await
            .unwrap();
    }
    assert_eq!(
        run_starts(&watch_view),
        starts_before + 1,
        "the re-send ran twice"
    );
    let prompts = watch_view
        .texts()
        .iter()
        .filter(|(_, t, _)| t.contains(PROMPT_AFTER_CUT))
        .count();
    assert_eq!(prompts, 1, "{:?}", watch_view.texts());
    assert_eq!(
        relay_status(&owner).await.state,
        RelayLinkState::Online,
        "the daemon re-registered"
    );

    // A silent path is dead after 25 s (mux PING every 10 s): freeze the client socket both
    // ways; the session notices on its own and reconnects.
    proxy.freeze_clients(true, true);
    let frozen_at = Instant::now();
    let reason = loop {
        match session.next_within(Duration::from_secs(45)).await {
            Some(SessionEvent::Disconnected { reason }) => break reason,
            Some(_) => {}
            None => panic!("a silent relay path was never declared dead"),
        }
    };
    let waited = frozen_at.elapsed();
    assert!(
        waited >= Duration::from_secs(20) && waited <= Duration::from_secs(40),
        "dead after {waited:?} ({reason})"
    );
    loop {
        match session.next_within(DEADLINE).await {
            Some(SessionEvent::Connected { .. }) => break,
            Some(_) => {}
            None => panic!("no reconnect after the dead path"),
        }
    }
    session.close();

    // A second process with the same key is refused; the live daemon is alerted.
    let home2 = tempfile::tempdir().unwrap();
    let keys2 = home2.path().join("tandem/keys");
    std::fs::create_dir_all(&keys2).unwrap();
    for f in ["daemon.ed25519", "daemon.x25519"] {
        std::fs::copy(serve.home.join("tandem/keys").join(f), keys2.join(f)).unwrap();
    }
    use std::os::unix::fs::PermissionsExt;
    std::fs::set_permissions(&keys2, std::fs::Permissions::from_mode(0o700)).unwrap();
    for f in ["daemon.ed25519", "daemon.x25519"] {
        std::fs::set_permissions(keys2.join(f), std::fs::Permissions::from_mode(0o600)).unwrap();
    }
    let twin = Serve::start(home2.path(), false, None);
    let twin_owner = twin.connect().await;
    set(&twin_owner, "relay.url", json!(proxy.url())).await;
    set(&twin_owner, "relay.enabled", json!(true)).await;
    let refused = wait_status(&twin_owner, "duplicate refusal", |s| {
        s.state == RelayLinkState::Refused
    })
    .await;
    assert_eq!(refused.last_error.as_deref(), Some("duplicate"));
    let alerted = wait_status(&owner, "duplicate alert", |s| {
        s.last_error.as_deref() == Some("duplicate_registration")
    })
    .await;
    assert_eq!(
        alerted.state,
        RelayLinkState::Online,
        "the live daemon keeps the id"
    );
    drop(twin_owner);
    drop(twin);

    // The relay never saw plaintext: no marker in any byte of any socket (payloads unmasked).
    let seen = proxy.seen();
    assert!(seen.iter().any(|(p, _)| p.starts_with("/v1/daemon")));
    assert!(
        seen.iter()
            .filter(|(p, _)| p.starts_with("/v1/connect"))
            .count()
            >= 3
    );
    for (path, bytes) in &seen {
        for marker in [TITLE, PROMPT, PROMPT_AFTER_CUT, CLIENT_NAME, REPLAY_PROMPT] {
            assert!(
                !contains(bytes, marker),
                "{path} carried {marker:?} in the clear"
            );
        }
        assert!(!contains(bytes, "thread.create") && !contains(bytes, "turn.send"));
    }
    // The grant is the only thing the relay reads from a client, and it is not secret.
    assert!(seen.iter().any(|(_, b)| contains(b, &route.grant)));
    drop(owner);
}

/// Added latency of the relay path versus the direct unix socket: RPC round trips of a cheap
/// read (`relay.status`), N each, medians and p95. Run with
/// `cargo test --release -p tandemd --test relay_serve -- --ignored --nocapture`; results in
/// `docs/perf/relay-latency.md`.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "measurement; run explicitly"]
async fn relay_added_latency() {
    let home = tempfile::tempdir().unwrap();
    let relay = Relay::start().await;
    let device = Device::enroll(home.path());
    let serve = Serve::start(home.path(), false, Some(&device.file));
    let owner = serve.connect().await;
    let url = format!("ws://{}", relay.addr);
    set(&owner, "relay.url", json!(url)).await;
    set(&owner, "relay.enabled", json!(true)).await;
    wait_status(&owner, "online", |s| s.state == RelayLinkState::Online).await;
    let stream = tandem_client::relay::connect(&device.route(&serve, &url))
        .await
        .unwrap();
    let remote = Client::connect(stream, hello("bench", Vec::new()))
        .await
        .unwrap();
    let n: usize = std::env::var("RELAY_BENCH_N")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(2000);
    async fn rtts(c: &Client, n: usize) -> Vec<f64> {
        for _ in 0..50 {
            c.call(Rpc::RelayStatus).await.unwrap();
        }
        let mut v = Vec::with_capacity(n);
        for _ in 0..n {
            let t = Instant::now();
            c.call(Rpc::RelayStatus).await.unwrap();
            v.push(t.elapsed().as_secs_f64() * 1e6);
        }
        v.sort_by(f64::total_cmp);
        v
    }
    // Interleave rounds so load on the shared box hits both paths alike.
    let (mut direct, mut relayed) = (Vec::new(), Vec::new());
    for _ in 0..5 {
        direct.extend(rtts(&owner, n / 5).await);
        relayed.extend(rtts(&remote, n / 5).await);
    }
    direct.sort_by(f64::total_cmp);
    relayed.sort_by(f64::total_cmp);
    let q = |v: &[f64], p: f64| v[((v.len() - 1) as f64 * p) as usize];
    println!(
        "relay.status RTT us (n={n}): direct p50 {:.0} p95 {:.0} p99 {:.0} | relay p50 {:.0} p95 {:.0} p99 {:.0} | added p50 {:.0}",
        q(&direct, 0.5),
        q(&direct, 0.95),
        q(&direct, 0.99),
        q(&relayed, 0.5),
        q(&relayed, 0.95),
        q(&relayed, 0.99),
        q(&relayed, 0.5) - q(&direct, 0.5)
    );
}

/// The browser transport's core (`tandem-client-wasm`, here natively over tokio-tungstenite in
/// place of the browser `WebSocket`) against the real daemon through the relay: open, Noise,
/// Hello/Welcome, a call and its reply, all as packed batches.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn browser_core_reaches_the_daemon_through_the_relay() {
    use futures::{SinkExt, StreamExt};
    use tandem_client_wasm::core::{Core, CoreEvent, Psk, Route, WsOut};
    use tokio_tungstenite::tungstenite::Message;
    use tokio_tungstenite::tungstenite::client::IntoClientRequest;

    let home = tempfile::tempdir().unwrap();
    let relay = Relay::start().await;
    let device = Device::enroll(home.path());
    let serve = Serve::start(home.path(), false, Some(&device.file));
    let owner = serve.connect().await;
    // Off by default; a grant is only for an enrolled device on a Noise connection.
    let off = relay_status(&owner).await;
    assert_eq!(off.state, RelayLinkState::Off);
    assert_eq!(off.daemon_id, serve.identity().daemon_id());
    let err = owner.call(Rpc::RelayGrant).await.unwrap_err();
    assert_eq!(
        err.code,
        tandem_proto::ErrorCode::InvalidArgument,
        "{err:?}"
    );
    let url = format!("ws://{}", relay.addr);
    set(&owner, "relay.url", json!(url)).await;
    set(&owner, "relay.enabled", json!(true)).await;
    wait_status(&owner, "online", |s| s.state == RelayLinkState::Online).await;

    let r = device.route(&serve, &url);
    let mut core = Core::new(Route {
        routes: vec![tandem_client_wasm::core::relay_route(&r.relay_url)],
        daemon_id: r.daemon_id.clone(),
        daemon_static: r.daemon_static,
        grant: r.grant.clone(),
        psk: Psk::Device(DEVICE_ID.into()),
        secret: r.secret,
        client_private: r.client_private,
    })
    .unwrap();
    let mut req = core.connect_url().into_client_request().unwrap();
    req.headers_mut().insert(
        "Sec-WebSocket-Protocol",
        tandem_proto::relay::SUBPROTOCOL.parse().unwrap(),
    );
    let (mut ws, _) = tokio_tungstenite::connect_async(req).await.unwrap();
    core.on_ws_open();
    let started = Instant::now();
    let mut sent_hello = false;
    let mut sent_call = false;
    let mut welcome = None;
    let mut reply = None;
    let mut grant_reply = None;
    while reply.is_none() || grant_reply.is_none() {
        assert!(started.elapsed() < DEADLINE, "browser core stalled");
        while let Some(ev) = core.poll_event() {
            match ev {
                CoreEvent::Open => {
                    let h = tandem_proto::codec::encode(&tandem_proto::ClientMsg::Hello(hello(
                        CLIENT_NAME,
                        Vec::new(),
                    )))
                    .unwrap();
                    core.send(h.into()).unwrap();
                    sent_hello = true;
                }
                other => panic!("{other:?}"),
            }
        }
        if let Some(batch) = core.take_batch() {
            for p in tandem_client::link::unpack_batch(&batch).unwrap() {
                match tandem_proto::codec::decode::<ServerMsg>(p).unwrap() {
                    ServerMsg::Welcome(w) => welcome = Some(w),
                    ServerMsg::Ok { id: 7, result } => reply = Some(result),
                    ServerMsg::Ok { id: 8, result } => grant_reply = Some(Ok(result)),
                    ServerMsg::Err { id: 8, error } => grant_reply = Some(Err(error)),
                    _ => {}
                }
            }
        }
        if welcome.is_some() && !sent_call {
            let call = tandem_proto::codec::encode(&tandem_proto::ClientMsg::Call {
                id: 7,
                op_id: None,
                rpc: Rpc::RelayStatus,
            })
            .unwrap();
            core.send(call.into()).unwrap();
            let call = tandem_proto::codec::encode(&tandem_proto::ClientMsg::Call {
                id: 8,
                op_id: None,
                rpc: Rpc::RelayGrant,
            })
            .unwrap();
            core.send(call.into()).unwrap();
            sent_call = true;
        }
        while let Some(out) = core.poll_ws() {
            let m = match out {
                WsOut::Text(t) => Message::Text(t.into()),
                WsOut::Binary(b) => Message::Binary(b.into()),
            };
            ws.send(m).await.unwrap();
        }
        if reply.is_some() && grant_reply.is_some() {
            break;
        }
        match tokio::time::timeout(Duration::from_secs(10), ws.next()).await {
            Ok(Some(Ok(Message::Text(t)))) => core.on_text(t.as_str()),
            Ok(Some(Ok(Message::Binary(b)))) => core.on_binary(&b, 0),
            Ok(Some(Ok(_))) => {}
            other => panic!("relay socket ended: {other:?}"),
        }
    }
    assert!(sent_hello);
    let welcome = welcome.unwrap();
    assert_eq!(welcome.daemon_id, r.daemon_id);
    // The core offered the channel plan and dropped `zstd` (no decoder in the browser build).
    assert_eq!(welcome.caps, [tandem_proto::caps::CHANNELS]);
    let Some(RpcOk::Relay { status }) = reply else {
        panic!("{reply:?}")
    };
    assert_eq!(status.state, RelayLinkState::Online);
    assert_eq!(status.clients, 1);
    assert_eq!(core.sas().map(str::len), Some(6));

    // relay.grant over the relay: a device grant that never outlives the enrollment
    // (M5 §3.2: exp = min(now + 90 days, enrollment expiry)), signed for this daemon.
    let Some(Ok(RpcOk::RelayGrant { grant, expires_ms })) = grant_reply else {
        panic!("{grant_reply:?}")
    };
    let (claims, _) = tandemd::relay::parse_grant(&grant).unwrap();
    assert_eq!(claims.kind, GrantKind::Device);
    assert_eq!(claims.id, DEVICE_ID);
    assert_eq!(claims.d, r.daemon_id);
    assert_eq!(claims.exp, device.expires_ms / 1000);
    assert_eq!(expires_ms, claims.exp * 1000);
}

/// The hourly cycle with the relay's timers shrunk: the relay sends `goaway` every ~2 s, the
/// daemon registers a new socket (make-before-break: the relay replaces the draining one at
/// once, never a `duplicate`), and a device session rides through it with L3 resume.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn hourly_goaway_renews_the_daemon_socket() {
    let home = tempfile::tempdir().unwrap();
    let relay = Relay::start_with(|c| {
        c.timers.goaway_after = Duration::from_millis(2000);
        c.timers.goaway_jitter = Duration::from_millis(100);
        c.timers.reconnect_spread = Duration::from_millis(200);
    })
    .await;
    let proxy = Proxy::start(relay.addr).await;
    let device = Device::enroll(home.path());
    let serve = Serve::start(home.path(), false, Some(&device.file));
    let owner = serve.connect().await;
    set(&owner, "relay.url", json!(proxy.url())).await;
    set(&owner, "relay.enabled", json!(true)).await;
    wait_status(&owner, "online", |s| s.state == RelayLinkState::Online).await;
    let mut session = Session::start(
        Arc::new(RelayConnector {
            route: device.route(&serve, &proxy.url()),
        }),
        CLIENT_NAME,
    );
    let caller = session.caller();
    let calls = tokio::spawn(async move {
        let mut ok = 0;
        let until = Instant::now() + Duration::from_secs(7);
        while Instant::now() < until {
            // A mutation, so a drop mid-call is re-sent rather than failed.
            if caller
                .call(Rpc::SettingsSet {
                    scope: SettingsScope::Daemon,
                    key: "runs.auto_resume".into(),
                    value: json!(false),
                })
                .await
                .is_ok()
            {
                ok += 1;
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        ok
    });
    let mut connects = 0;
    let until = Instant::now() + Duration::from_secs(8);
    while Instant::now() < until {
        if let Some(SessionEvent::Connected { .. }) =
            session.next_within(Duration::from_millis(200)).await
        {
            connects += 1;
        }
    }
    let ok = calls.await.unwrap();
    let daemon_sockets = proxy
        .seen()
        .iter()
        .filter(|(p, _)| p.starts_with("/v1/daemon"))
        .count();
    assert!(
        daemon_sockets >= 3,
        "{daemon_sockets} daemon sockets in 8 s"
    );
    assert!(connects >= 2, "the session resumed {connects} times");
    assert!(ok >= 20, "only {ok} calls went through");
    let st = relay_status(&owner).await;
    assert_eq!(st.state, RelayLinkState::Online);
    assert_ne!(st.last_error.as_deref(), Some("duplicate"));
    assert_ne!(st.last_error.as_deref(), Some("duplicate_registration"));
    session.close();
}

/// The relay case of the approval-during-upload bench (M5 §1.4, same budget as `bench/ssh`:
/// approval reply p95 <= spaced RTT p50 + 50 ms): a device on the native relay transport
/// answers replay-harness approvals while a fresh 50 MB upload runs on the same connection,
/// answer times spread over the upload. Over the relay the splice credit (128 KiB per conn)
/// and the 50 Mbit/s per-daemon budget are what sit ahead of the answer. Run with
/// `cargo test --release -p tandemd --test relay_serve relay_approval_during_upload --
/// --ignored --nocapture` (`RELAY_BENCH_APPROVALS`, default 60: with fewer, p95 is the second-worst sample); results in
/// `docs/perf/relay-latency.md`.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "measurement; run explicitly"]
async fn relay_approval_during_upload() {
    use tandem_client::client::{Client as WireClient, hello as wire_hello};
    const UPLOAD: usize = 50 * 1024 * 1024;
    fn fresh_upload(seed: u64) -> (tandem_proto::UploadRequest, bytes::Bytes) {
        let mut x = seed.wrapping_mul(0x9E37_79B9_7F4A_7C15) | 1;
        let mut v = Vec::with_capacity(UPLOAD);
        while v.len() < UPLOAD {
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            v.extend_from_slice(&x.to_le_bytes());
        }
        v.truncate(UPLOAD);
        let data = bytes::Bytes::from(v);
        let req = tandem_proto::UploadRequest {
            mime: "application/octet-stream".into(),
            size: UPLOAD as u64,
            sha256: tandem_client::hex(&Sha256::digest(&data)),
            thread_id: None,
        };
        (req, data)
    }
    async fn wait_event(
        c: &WireClient,
        tid: ThreadId,
        want: fn(&Event) -> bool,
    ) -> (Event, Instant) {
        loop {
            let r = c.next_within(Duration::from_secs(60)).await.expect("event");
            if let ServerMsg::Event(e) = r.msg
                && e.thread_id == tid
                && want(&e.event)
            {
                return (e.event, r.at);
            }
        }
    }
    let ms = |d: Duration| d.as_secs_f64() * 1000.0;
    let q = |v: &mut Vec<f64>, p: f64| {
        v.sort_by(f64::total_cmp);
        v[((v.len() - 1) as f64 * p).round() as usize]
    };

    let home = tempfile::tempdir().unwrap();
    let relay = Relay::start().await;
    let device = Device::enroll(home.path());
    let serve = Serve::start(home.path(), false, Some(&device.file));
    let owner = serve.connect().await;
    let url = format!("ws://{}", relay.addr);
    set(&owner, "relay.url", json!(url)).await;
    set(&owner, "relay.enabled", json!(true)).await;
    wait_status(&owner, "online", |s| s.state == RelayLinkState::Online).await;
    let stream = tandem_client::relay::connect(&device.route(&serve, &url))
        .await
        .unwrap();
    let c = Arc::new(
        WireClient::connect(
            stream,
            wire_hello("bench", tandem_proto::ClientKind::Phone, Vec::new()),
        )
        .await
        .unwrap(),
    );

    let mut spaced = Vec::new();
    for _ in 0..50 {
        tokio::time::sleep(Duration::from_millis(25)).await;
        let t = Instant::now();
        c.call(Rpc::HarnessList).await.unwrap();
        spaced.push(ms(t.elapsed()));
    }
    let spaced_p50 = q(&mut spaced, 0.5);
    let (req, data) = fresh_upload(0);
    let t = Instant::now();
    c.upload_prehashed(&req, data).await.expect("upload");
    let alone = t.elapsed();
    let spread_ms = (ms(alone) * 1.3).max(200.0);

    let n: u64 = std::env::var("RELAY_BENCH_APPROVALS")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(60);
    let (mut idle, mut loaded, mut resolved) = (Vec::new(), Vec::new(), Vec::new());
    let mut overlapped = 0;
    for i in 0..=n {
        let tid = {
            let RpcOk::Thread { thread } = c
                .call(Rpc::ThreadCreate {
                    project_id: None,
                    title: Some("bench".into()),
                    selection: Some(selection(HarnessRef {
                        kind: HarnessKind::Acp,
                        agent: Some("replay:long-tools-approval".into()),
                    })),
                    worktree: false,
                })
                .await
                .unwrap()
            else {
                panic!()
            };
            thread.thread_id
        };
        c.call(Rpc::Subscribe {
            thread_id: tid,
            from_seq: None,
        })
        .await
        .unwrap();
        c.call(turn(tid, REPLAY_PROMPT)).await.unwrap();
        let (Event::RequestOpened { request }, _) =
            wait_event(&c, tid, |e| matches!(e, Event::RequestOpened { .. })).await
        else {
            unreachable!()
        };
        // Sample 0 is the idle baseline.
        let upload = (i > 0).then(|| {
            let (req, data) = fresh_upload(i);
            let c = c.clone();
            let started = Instant::now();
            let task = tokio::spawn(async move {
                c.upload_prehashed(&req, data).await.expect("upload");
                Instant::now()
            });
            (started, task)
        });
        if let Some((started, _)) = &upload {
            let frac = (i as f64 * 0.618_033_988_75).fract();
            let at = *started + Duration::from_secs_f64(spread_ms * frac / 1000.0);
            tokio::time::sleep_until(at.into()).await;
        }
        let t = Instant::now();
        c.call(Rpc::RequestAnswer {
            thread_id: tid,
            request_id: request.request_id,
            answer: RequestAnswer::Approval {
                decision: ApprovalDecision::Accept,
                feedback: None,
            },
        })
        .await
        .expect("answer");
        let replied = t.elapsed();
        let (_, at) = wait_event(&c, tid, |e| matches!(e, Event::RequestResolved { .. })).await;
        match upload {
            Some((_, u)) => {
                if u.await.unwrap() > t + replied {
                    overlapped += 1;
                }
                loaded.push(ms(replied));
                resolved.push(ms(at.duration_since(t)));
            }
            None => idle.push(ms(replied)),
        }
    }
    let lp95 = q(&mut loaded, 0.95);
    println!(
        "relay: spaced RTT p50 {spaced_p50:.1} ms; idle approval {:.1} ms; 50 MB upload alone {:.0} ms ({:.1} MB/s)",
        idle[0],
        ms(alone),
        UPLOAD as f64 / 1e6 / alone.as_secs_f64()
    );
    println!(
        "relay: approval reply during upload n={} p50 {:.1} p95 {lp95:.1} max {:.1} ms; -> resolved p50 {:.1} p95 {:.1} ms; {overlapped} finished while the upload ran",
        loaded.len(),
        q(&mut loaded, 0.5),
        q(&mut loaded, 1.0),
        q(&mut resolved, 0.5),
        q(&mut resolved, 0.95),
    );
    println!(
        "budget: approval during upload <= RTT + 50 ms -> p95 {lp95:.1} vs {:.1} ({})",
        spaced_p50 + 50.0,
        if lp95 <= spaced_p50 + 50.0 {
            "met"
        } else {
            "MISSED"
        }
    );
}

/// The wasm `RelaySession` in headless Chromium against the real daemon through the relay:
/// relay open, Noise, mux, Hello/Welcome and a call, from the browser. Needs `wasm-bindgen`
/// (0.2.130) and a Chromium; run with
/// `TANDEM_WASM_BINDGEN=<path> TANDEM_CHROME=<path> cargo test -p tandemd --test relay_serve
/// browser_relay_session_in_chromium -- --ignored`.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "needs wasm-bindgen and Chromium; run explicitly"]
async fn browser_relay_session_in_chromium() {
    let bindgen = std::env::var("TANDEM_WASM_BINDGEN").expect("TANDEM_WASM_BINDGEN");
    let chrome = std::env::var("TANDEM_CHROME").expect("TANDEM_CHROME");
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
    let cargo = std::env::var("CARGO").unwrap_or_else(|_| "cargo".into());
    let status = Command::new(&cargo)
        .args([
            "build",
            "-p",
            "tandem-client-wasm",
            "--target",
            "wasm32-unknown-unknown",
            "--release",
        ])
        .current_dir(&root)
        .status()
        .unwrap();
    assert!(status.success(), "wasm build failed");
    let site = tempfile::tempdir().unwrap();
    std::fs::create_dir_all(site.path().join("v/t")).unwrap();
    let target = std::env::var("CARGO_TARGET_DIR")
        .map(PathBuf::from)
        .unwrap_or_else(|_| root.join("target"));
    let status = Command::new(&bindgen)
        .arg("--target")
        .arg("web")
        .arg("--out-dir")
        .arg(site.path().join("v/t/pkg"))
        .arg(target.join("wasm32-unknown-unknown/release/tandem_client_wasm.wasm"))
        .status()
        .unwrap();
    assert!(status.success(), "wasm-bindgen failed");
    let web = root.join("crates/tandem-client-wasm/web-test");
    for f in ["index.html", "test.js"] {
        std::fs::copy(web.join(f), site.path().join("v/t").join(f)).unwrap();
    }

    let home = tempfile::tempdir().unwrap();
    let relay = Relay::start().await;
    let device = Device::enroll(home.path());
    let serve = Serve::start(home.path(), false, Some(&device.file));
    let owner = serve.connect().await;
    let url = format!("ws://{}", relay.addr);
    set(&owner, "relay.url", json!(url)).await;
    set(&owner, "relay.enabled", json!(true)).await;
    wait_status(&owner, "online", |s| s.state == RelayLinkState::Online).await;
    let r = device.route(&serve, &url);
    // The direct listener too, on loopback: the second page run uses only that route.
    set(&owner, "network.direct.bind", json!("127.0.0.1")).await;
    set(&owner, "network.direct.port", json!("0")).await;
    set(&owner, "network.direct.enabled", json!(true)).await;
    let direct_url = {
        let deadline = Instant::now() + DEADLINE;
        loop {
            if let Ok(RpcOk::Network { status }) = owner.call(Rpc::NetworkStatus).await
                && let Some(route) = status
                    .routes
                    .iter()
                    .find(|r| r.kind == tandem_proto::RouteKind::Direct)
            {
                break route.url.clone();
            }
            assert!(Instant::now() < deadline, "direct listener never came up");
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
    };
    let direct_host = direct_url.trim_start_matches("ws://").to_owned();

    // A static file server laid out like the guest CDN (infra/relay/terraform/guest_web.tf):
    // the site lives under /v/<version>/, `/` and `/j` are served as its index.html with the
    // address bar left at `/`, and every response carries the deployed `guest_csp` default
    // (relay host substituted; plain ws:// because this relay is on loopback). The page POSTs
    // its result to /result.
    let csp = {
        let tf = std::fs::read_to_string(root.join("infra/relay/terraform/variables.tf")).unwrap();
        let block = &tf[tf
            .find("variable \"guest_csp\"")
            .expect("guest_csp variable")..];
        let line = block
            .lines()
            .find(|l| l.trim_start().starts_with("default"))
            .unwrap();
        let value = line.split_once('"').unwrap().1.rsplit_once('"').unwrap().0;
        assert!(value.contains("wss://{relay}"), "{value}");
        value
            .replace(
                "wss://{relay}",
                &format!("ws://{{relay}} ws://{direct_host}"),
            )
            .replace("{relay}", &relay.addr.to_string())
    };
    let http = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let http_addr = http.local_addr().unwrap();
    let (result_tx, mut result_rx) = tokio::sync::mpsc::unbounded_channel::<String>();
    let dir = site.path().to_owned();
    tokio::spawn(async move {
        while let Ok((mut sock, _)) = http.accept().await {
            let dir = dir.clone();
            let tx = result_tx.clone();
            let csp = csp.clone();
            tokio::spawn(async move {
                let mut buf = Vec::new();
                let mut chunk = [0u8; 8192];
                let (head, body_start) = loop {
                    let n = sock.read(&mut chunk).await.unwrap_or(0);
                    if n == 0 {
                        return;
                    }
                    buf.extend_from_slice(&chunk[..n]);
                    if let Some(i) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
                        break (String::from_utf8_lossy(&buf[..i]).into_owned(), i + 4);
                    }
                };
                let mut parts = head.split_whitespace();
                let (method, path) = (parts.next().unwrap_or(""), parts.next().unwrap_or("/"));
                if method == "POST" {
                    let len: usize = head
                        .lines()
                        .find_map(|l| {
                            l.to_ascii_lowercase()
                                .strip_prefix("content-length:")
                                .map(|v| v.trim().parse().unwrap_or(0))
                        })
                        .unwrap_or(0);
                    let mut body = buf[body_start..].to_vec();
                    while body.len() < len {
                        let n = sock.read(&mut chunk).await.unwrap_or(0);
                        if n == 0 {
                            break;
                        }
                        body.extend_from_slice(&chunk[..n]);
                    }
                    let _ = tx.send(String::from_utf8_lossy(&body).into_owned());
                    let _ = sock
                        .write_all(b"HTTP/1.1 200 OK\r\ncontent-length: 0\r\n\r\n")
                        .await;
                    return;
                }
                let path = path.split('?').next().unwrap_or("/");
                let rel = if path == "/" || path == "/j" {
                    "v/t/index.html"
                } else {
                    &path[1..]
                };
                let (status, ctype, body) = match std::fs::read(dir.join(rel)) {
                    Ok(b) if !rel.contains("..") => {
                        let ctype = match rel.rsplit('.').next() {
                            Some("html") => "text/html",
                            Some("js") => "text/javascript",
                            Some("wasm") => "application/wasm",
                            _ => "application/octet-stream",
                        };
                        ("200 OK", ctype, b)
                    }
                    _ => ("404 Not Found", "text/plain", Vec::new()),
                };
                let head = format!(
                    "HTTP/1.1 {status}\r\ncontent-type: {ctype}\r\ncontent-security-policy: {csp}\r\ncontent-length: {}\r\nconnection: close\r\n\r\n",
                    body.len()
                );
                let _ = sock.write_all(head.as_bytes()).await;
                let _ = sock.write_all(&body).await;
            });
        }
    });

    let over_relay = json!({
        "relay": r.relay_url,
        "daemonId": r.daemon_id,
        "dk": b64(&r.daemon_static),
        "deviceId": DEVICE_ID,
        "deviceSecret": b64(&r.secret),
        "grant": r.grant,
    })
    .to_string();
    // No relay at all: one direct route (the `direct` prologue, the same device psk).
    let over_direct = json!({
        "routes": [{"kind": "direct", "via": "loopback", "url": direct_url}],
        "daemonId": r.daemon_id,
        "dk": b64(&r.daemon_static),
        "deviceId": DEVICE_ID,
        "deviceSecret": b64(&r.secret),
        "grant": r.grant,
    })
    .to_string();
    let hello_payload = tandem_proto::codec::encode(&tandem_proto::ClientMsg::Hello(hello(
        "chromium guest",
        Vec::new(),
    )))
    .unwrap();
    let call_payload = tandem_proto::codec::encode(&tandem_proto::ClientMsg::Call {
        id: 7,
        op_id: None,
        rpc: Rpc::RelayStatus,
    })
    .unwrap();
    let enc = |s: &str| {
        s.bytes()
            .map(|b| match b {
                b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                    (b as char).to_string()
                }
                _ => format!("%{b:02X}"),
            })
            .collect::<String>()
    };
    for (label, device_json, clients) in [("relay", over_relay, 1u32), ("direct", over_direct, 0)] {
        let page = format!(
            "http://{http_addr}/?key={}&device={}&hello={}&call={}",
            b64(&r.client_private),
            enc(&device_json),
            b64(&hello_payload),
            b64(&call_payload)
        );
        let profile = tempfile::tempdir().unwrap();
        let mut browser = Command::new(&chrome)
            .args([
                "--headless=new",
                "--no-sandbox",
                "--disable-gpu",
                "--no-first-run",
                "--remote-debugging-port=0",
            ])
            .arg(format!("--user-data-dir={}", profile.path().display()))
            .arg(&page)
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .expect("spawn chromium");
        let result = tokio::time::timeout(DEADLINE, result_rx.recv()).await;
        let _ = label;
        let _ = browser.kill();
        let _ = browser.wait();
        let result: Value = serde_json::from_str(&result.expect("no result").unwrap()).unwrap();
        assert_eq!(result["ok"], json!(true), "{result}");
        assert_eq!(result["sas"].as_str().map(str::len), Some(6));
        assert!(
            result["statuses"]
                .as_array()
                .unwrap()
                .contains(&json!("open"))
        );
        let msgs: Vec<ServerMsg> = result["payloads"]
            .as_array()
            .unwrap()
            .iter()
            .map(|p| {
                let raw = data_encoding::BASE64
                    .decode(p.as_str().unwrap().as_bytes())
                    .unwrap();
                tandem_proto::codec::decode(&raw).unwrap()
            })
            .collect();
        assert!(
            msgs.iter()
                .any(|m| matches!(m, ServerMsg::Welcome(w) if w.daemon_id == r.daemon_id))
        );
        assert!(msgs.iter().any(|m| matches!(
        m,
        ServerMsg::Ok { id: 7, result: RpcOk::Relay { status } } if status.clients == clients
    )), "{label}: {msgs:?}");
    }
}
