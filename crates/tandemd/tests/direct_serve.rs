//! Direct connections (M5 §15) through the real `tandemd serve` (real Claude driver on the fake
//! CLI): the listener is off until `network.direct.enabled`, binds only what
//! `network.direct.bind` names (here 127.0.0.1 / 127.0.0.2, the loopback stand-ins for a
//! Tailscale or LAN interface), and speaks the relay's client protocol with the same Noise
//! responder and trust rules:
//! - a phone pairs from the QR link (direct route in the fragment) with the SAS, then
//!   reconnects with its device psk; `Welcome.routes` advertises the daemon's routes;
//! - a wrong secret is refused without consuming the pairing or the invite, and a spent
//!   pairing fails exactly like a wrong secret (nothing leaks before Noise completes);
//! - an invited viewer and driver join by knock over direct; the driver's turn runs, the
//!   viewer cannot prompt;
//! - a dead first route falls back to the second; routes learned from a `Welcome` let a
//!   device follow the daemon to an address its link never named;
//! - the browser core (`tandem-client-wasm`) reaches the daemon over a direct route with its
//!   device psk and the `direct` prologue, and `relay.grant` works with no relay at all;
//! - pre-auth limits: per-source-group handshake rate, concurrent pre-auth sockets (every
//!   loopback source in one group), open timeout, WebSocket message cap; a grant without the
//!   psk holds its pre-auth slot until it proves the psk, so half-open Noise sessions stay
//!   inside the caps.

use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

use data_encoding::BASE64URL_NOPAD;
use futures::{SinkExt, StreamExt};
use serde_json::{Value, json};
use tandem_client::relay::RelayError;
use tandem_client::routes::{Race, RouteConnector, Target, connect_best, target_from_link};
use tandem_proto::{
    ClientKind, DeviceInfo, EnrollState, Enrollment, ErrorCode, Event, HarnessKind, HarnessRef,
    InteractionMode, NetworkStatus, PrincipalKind, Role, RouteHint, RouteKind, RouteVia, Rpc,
    RpcOk, RuntimeMode, Selection, ServerMsg, SettingsScope, ThreadId, TurnInput,
};
use tandem_wire::PskRef;
use tandemd::client::{Client, ThreadView, apply_and_repair, hello};
use tokio::io::{AsyncReadExt, AsyncWriteExt};

const DEADLINE: Duration = Duration::from_secs(60);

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
        // A stand-in `tailscale status --json` (the real CLI is never asked in tests).
        cmd.env("TANDEM_TAILSCALE_BIN", fake_tailscale(home));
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
}

/// A `tailscale` that answers `status --json` for a node named `fake-box` whose Tailscale
/// address this machine does not have (so nothing binds to it).
fn fake_tailscale(home: &Path) -> PathBuf {
    use std::os::unix::fs::PermissionsExt;
    let p = home.join("fake-tailscale");
    std::fs::write(
        &p,
        "#!/bin/sh\necho '{\"BackendState\":\"Running\",\"Self\":{\"DNSName\":\"fake-box.tail1234.ts.net.\",\"TailscaleIPs\":[\"100.100.100.100\"]}}'\n",
    )
    .unwrap();
    std::fs::set_permissions(&p, std::fs::Permissions::from_mode(0o755)).unwrap();
    p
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

async fn network(c: &Client) -> NetworkStatus {
    let RpcOk::Network { status } = c.call(Rpc::NetworkStatus).await.unwrap() else {
        panic!("network.status")
    };
    status
}

async fn wait_network(c: &Client, cond: impl Fn(&NetworkStatus) -> bool) -> NetworkStatus {
    let start = Instant::now();
    loop {
        let s = network(c).await;
        if cond(&s) {
            return s;
        }
        assert!(start.elapsed() < DEADLINE, "network status: {s:?}");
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

/// An enrolled device's target: the link's daemon and key, the enrollment's grant and psk.
fn device_target(link: &Target, e: &Enrollment, routes: &[RouteHint]) -> Target {
    Target {
        grant: e.grant.clone(),
        psk: PskRef::Device(e.device_id.to_string()),
        secret: BASE64URL_NOPAD
            .decode(e.device_secret.as_bytes())
            .unwrap()
            .try_into()
            .unwrap(),
        routes: routes.to_vec(),
        ..link.clone()
    }
}

async fn direct(t: &Target, name: &str) -> Result<(Client, RouteHint, String), RelayError> {
    let (stream, route) = connect_best(t, &t.routes, Race::default()).await?;
    let sas = tandem_client::relay::sas_of(stream.as_ref()).unwrap();
    let c = Client::connect(stream, hello(name, Vec::new()))
        .await
        .expect("welcome over direct");
    Ok((c, route, sas))
}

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

/// Joins a `role` invite of `t` over direct (knock, admitted by `admin`), then reconnects
/// with the enrollment.
async fn join(admin: &Client, owner: &mut Client, t: ThreadId, role: Role, name: &str) -> Client {
    let RpcOk::Invite { invite } = admin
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
    let target = target_from_link(&link, private).unwrap();
    assert!(
        target.routes.iter().all(|r| r.kind == RouteKind::Direct),
        "no relay configured: direct routes only: {:?}",
        target.routes
    );
    // A wrong secret first: refused, and the invite keeps its use.
    let wrong = Target {
        secret: [7; 32],
        ..target.clone()
    };
    assert!(matches!(
        direct(&wrong, name).await,
        Err(RelayError::Handshake(_))
    ));
    let RpcOk::Invites { invites } = admin.call(Rpc::InviteList).await.unwrap() else {
        panic!()
    };
    let rec = invites
        .iter()
        .find(|i| i.invite_id == invite.invite_id)
        .unwrap();
    assert_eq!(rec.uses, 0, "a wrong secret must not use the invite up");

    let (mut pending, _, _) = direct(&target, name).await.unwrap();
    assert_eq!(pending.welcome.principal.kind, PrincipalKind::Pending);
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
    admin
        .call(Rpc::InviteAdmit {
            invite_id: knock.invite_id,
            principal_id: knock.principal_id,
            admit: true,
            persistent: false,
        })
        .await
        .unwrap();
    let e = enrolled(&mut pending).await;
    drop(pending);
    let dt = device_target(&target, &e, &target.routes);
    let (c, _, _) = direct(&dt, name).await.unwrap();
    assert_eq!(c.welcome.principal.kind, PrincipalKind::Guest);
    c
}

fn free_port() -> u16 {
    std::net::TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap()
        .port()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn direct_pairing_invites_fallback_and_route_updates_through_real_serve() {
    let dir = tempfile::tempdir().unwrap();
    let home = std::fs::canonicalize(dir.path()).unwrap();
    let _reaper = ShimReaper(home.clone());
    let serve = Serve::start(&home, true, None);
    let mut owner = serve.connect().await;

    // Off by default: no listener, and no route to put in a link. Settings still see what
    // there is to choose from: Tailscale's name and addresses (read-only `tailscale status`).
    let st = network(&owner).await;
    assert!(
        !st.enabled && st.listening.is_empty() && st.routes.is_empty(),
        "{st:?}"
    );
    let ts = st.tailscale.clone().expect("tailscale status read");
    assert_eq!(ts.dns_name.as_deref(), Some("fake-box.tail1234.ts.net"));
    assert!(
        st.detected
            .iter()
            .any(|d| d.ip == "100.100.100.100" && d.via == RouteVia::Tailscale && !d.bound),
        "{st:?}"
    );
    assert!(
        st.detected.iter().all(|d| d.via != RouteVia::Loopback),
        "loopback is offered only once bound: {st:?}"
    );
    let err = owner
        .call(Rpc::PairingStart { name_hint: None })
        .await
        .unwrap_err();
    assert_eq!(err.code, ErrorCode::Conflict);
    assert!(err.message.contains("network.direct.enabled"), "{err:?}");
    // The bind grammar is checked at settings.set.
    let bad = owner
        .call(Rpc::SettingsSet {
            scope: SettingsScope::Daemon,
            key: "network.direct.bind".into(),
            value: json!("everywhere"),
        })
        .await
        .unwrap_err();
    assert_eq!(bad.code, ErrorCode::InvalidArgument, "{bad:?}");

    set(&owner, "network.direct.bind", json!("127.0.0.1")).await;
    set(&owner, "network.direct.port", json!("0")).await;
    set(&owner, "network.direct.enabled", json!(true)).await;
    let st = wait_network(&owner, |s| s.enabled && !s.routes.is_empty()).await;
    assert_eq!(st.listening.len(), 1, "{st:?}");
    assert!(
        st.listening[0].starts_with("127.0.0.1:"),
        "only what bind names: {st:?}"
    );
    let first = st.routes[0].clone();
    assert_eq!(
        (first.kind, first.via),
        (RouteKind::Direct, RouteVia::Loopback)
    );
    assert_eq!(first.url, format!("ws://{}", st.listening[0]));

    // ---- pairing: QR secret + SAS over direct
    let RpcOk::PairingOffer { offer } = owner
        .call(Rpc::PairingStart {
            name_hint: Some("direct phone".into()),
        })
        .await
        .unwrap()
    else {
        panic!("offer")
    };
    let (phone_key, _) = tandem_wire::noise::generate_keypair().unwrap();
    let link = target_from_link(&offer.link, phone_key).unwrap();
    assert_eq!(
        link.routes,
        vec![first.clone()],
        "the route is in the fragment"
    );
    let wrong = Target {
        secret: [9; 32],
        ..link.clone()
    };
    let wrong_err = direct(&wrong, "mallory").await.unwrap_err();
    assert!(
        matches!(wrong_err, RelayError::Handshake(_)),
        "{wrong_err:?}"
    );
    let (mut pending, route, sas) = direct(&link, "direct phone").await.unwrap();
    assert_eq!(route, first);
    assert_eq!(pending.welcome.principal.kind, PrincipalKind::Pending);
    assert_eq!(pending.welcome.routes, vec![first.clone()]);
    let r = pending
        .call(Rpc::PairingClaim {
            pairing_id: offer.pairing_id,
            device: device_info("direct phone", ClientKind::Phone),
        })
        .await
        .unwrap();
    assert!(matches!(
        r,
        RpcOk::Enroll {
            state: EnrollState::AwaitingConfirmation
        }
    ));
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
    // The spent pairing (right secret, record gone) fails exactly like a wrong secret.
    let spent = direct(&link, "replay").await.unwrap_err();
    assert!(matches!(spent, RelayError::Handshake(_)), "{spent:?}");

    let phone_target = device_target(&link, &phone_enrollment, &link.routes);
    let (mut phone, _, _) = direct(&phone_target, "direct phone").await.unwrap();
    assert_eq!(phone.welcome.principal.kind, PrincipalKind::OwnerDevice);
    assert_eq!(
        phone.welcome.caps,
        [tandem_proto::caps::CHANNELS, tandem_proto::caps::ZSTD],
        "channel plan and zstd over direct"
    );
    browser_core_over_direct(&phone_target, &phone_enrollment).await;

    // ---- a thread, an invited viewer and driver, a real turn
    let RpcOk::Thread { thread } = phone
        .call(Rpc::ThreadCreate {
            project_id: None,
            title: Some("direct".into()),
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
    let mut viewer = join(&phone, &mut owner, t, Role::Viewer, "direct-viewer").await;
    let mut driver = join(&phone, &mut owner, t, Role::Driver, "direct-driver").await;
    for c in [&phone, &viewer, &driver] {
        c.call(Rpc::Subscribe {
            thread_id: t,
            from_seq: None,
        })
        .await
        .unwrap();
    }
    let err = viewer.call(turn(t, "viewer prompt")).await.unwrap_err();
    assert_eq!(err.code, ErrorCode::Forbidden);
    driver
        .call(turn(t, "driver prompt over direct"))
        .await
        .unwrap();
    let (mut pv, mut vv, mut dv) = Default::default();
    follow(&mut driver, t, &mut dv, completed).await;
    follow(&mut viewer, t, &mut vv, completed).await;
    follow(&mut phone, t, &mut pv, completed).await;
    assert!(
        pv.texts()
            .iter()
            .any(|(_, x, _)| x.contains("driver prompt over direct")),
        "the driver's prompt ran: {:?}",
        pv.texts()
    );
    let st = network(&owner).await;
    assert!(
        st.clients >= 3,
        "phone, viewer and driver are direct clients: {st:?}"
    );

    // ---- fallback: a dead first route, then the live one
    let dead = RouteHint {
        kind: RouteKind::Direct,
        via: RouteVia::Loopback,
        url: format!("ws://127.0.0.1:{}", free_port()),
    };
    let fallback = Target {
        routes: vec![dead.clone(), first.clone()],
        ..phone_target.clone()
    };
    let started = Instant::now();
    let (c, route, _) = direct(&fallback, "fallback").await.unwrap();
    assert_eq!(route, first, "fell back to the second route");
    assert!(
        started.elapsed() < Duration::from_secs(5),
        "a dead route fails fast"
    );
    assert_eq!(c.welcome.principal.kind, PrincipalKind::OwnerDevice);
    drop(c);

    // ---- routes follow the daemon: learned from a Welcome, used after the old one dies
    let connector = RouteConnector::new(phone_target.clone());
    let (s, r) = connector.connect_once().await.unwrap();
    assert_eq!(r, first);
    drop(s);
    set(&owner, "network.direct.bind", json!("127.0.0.1, 127.0.0.2")).await;
    let st = wait_network(&owner, |s| s.listening.len() == 2).await;
    let second = st
        .routes
        .iter()
        .find(|r| r.url.starts_with("ws://127.0.0.2:"))
        .cloned()
        .expect("a route for the new address");
    let (s, _) = connector.connect_once().await.unwrap();
    let c = Client::connect(s, hello("phone again", Vec::new()))
        .await
        .unwrap();
    assert!(c.welcome.routes.contains(&second), "{:?}", c.welcome.routes);
    assert!(
        connector.set_routes(&c.welcome.routes),
        "Welcome routes replace the stored ones"
    );
    drop(c);
    set(&owner, "network.direct.bind", json!("127.0.0.2")).await;
    wait_network(&owner, |s| {
        s.listening.len() == 1 && s.listening[0].starts_with("127.0.0.2:")
    })
    .await;
    let (s, r) = connector.connect_once().await.unwrap();
    assert_eq!(
        r, second,
        "the device followed the daemon to the address only Welcome named"
    );
    let c = Client::connect(s, hello("phone moved", Vec::new()))
        .await
        .unwrap();
    assert_eq!(c.welcome.principal.kind, PrincipalKind::OwnerDevice);
    assert_eq!(connector.book().last_good, Some(second.clone()));
    let st = network(&owner).await;
    assert!(
        st.detected
            .iter()
            .any(|d| d.ip == "127.0.0.2" && d.bound && d.via == RouteVia::Loopback),
        "a bound address is listed as bound: {st:?}"
    );

    // ---- turning an address off closes the sessions it carried (the route is gone now)
    set(&owner, "network.direct.bind", json!("127.0.0.1")).await;
    wait_network(&owner, |s| {
        s.listening.len() == 1 && s.listening[0].starts_with("127.0.0.1:")
    })
    .await;
    let start = Instant::now();
    loop {
        let r = tokio::time::timeout(Duration::from_secs(2), c.call(Rpc::NetworkStatus)).await;
        if matches!(r, Ok(Err(_)) | Err(_)) {
            break;
        }
        assert!(
            start.elapsed() < Duration::from_secs(15),
            "a session on a turned-off address stayed open"
        );
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    drop(c);
    // The new address is a new route; the device learns it as before and connects.
    let st = network(&owner).await;
    connector.set_routes(&st.routes);
    let (s, r) = connector.connect_once().await.unwrap();
    assert!(r.url.starts_with("ws://127.0.0.1:"), "{r:?}");
    drop(s);

    // ---- off again: the listener goes away
    set(&owner, "network.direct.enabled", json!(false)).await;
    let st = wait_network(&owner, |s| !s.enabled).await;
    assert!(st.listening.is_empty());
}

/// Reads what the daemon answers to a bare HTTP request: `None` when it closed the socket
/// without a byte (a pre-auth limit).
/// The WASM transport's core (what a browser `RelaySession` drives) over the direct route:
/// `open`, Noise IKpsk2 with the device psk under the `direct` prologue, `Hello`, then
/// `network.status` and `relay.grant` (signed by the daemon itself; no relay is configured).
async fn browser_core_over_direct(t: &Target, e: &Enrollment) {
    use tandem_client_wasm::core::{Core, CoreEvent, Psk, Route, WsOut};
    use tokio_tungstenite::tungstenite::Message;
    use tokio_tungstenite::tungstenite::client::IntoClientRequest;

    let via = t.routes[0].clone();
    let route = Route {
        routes: t.routes.clone(),
        daemon_id: t.daemon_id.clone(),
        daemon_static: t.daemon_static,
        grant: e.grant.clone(),
        psk: Psk::Device(e.device_id.to_string()),
        secret: t.secret,
        client_private: t.client_private,
    };
    // An https page may still open a ws:// route when it is loopback (as here).
    assert_eq!(
        tandem_client_wasm::core::browser_routes(&route.routes, true),
        route.routes
    );
    let mut core = Core::over(route, via.clone()).unwrap();
    assert_eq!(core.via(), &via);
    let mut req = core.connect_url().into_client_request().unwrap();
    req.headers_mut().insert(
        "Sec-WebSocket-Protocol",
        tandem_proto::relay::SUBPROTOCOL.parse().unwrap(),
    );
    let (mut ws, _) = tokio_tungstenite::connect_async(req).await.unwrap();
    core.on_ws_open();
    let started = Instant::now();
    let (mut welcome, mut status, mut grant) = (None, None, None);
    let mut sent_call = false;
    loop {
        assert!(started.elapsed() < DEADLINE, "browser core stalled");
        while let Some(ev) = core.poll_event() {
            match ev {
                CoreEvent::Open => {
                    let h = tandem_proto::codec::encode(&tandem_proto::ClientMsg::Hello(hello(
                        "browser",
                        Vec::new(),
                    )))
                    .unwrap();
                    core.send(h.into()).unwrap();
                }
                other => panic!("{other:?}"),
            }
        }
        if let Some(batch) = core.take_batch() {
            for p in tandem_client::link::unpack_batch(&batch).unwrap() {
                match tandem_proto::codec::decode::<ServerMsg>(p).unwrap() {
                    ServerMsg::Welcome(w) => welcome = Some(w),
                    ServerMsg::Ok { id: 7, result } => status = Some(result),
                    ServerMsg::Ok { id: 8, result } => grant = Some(Ok(result)),
                    ServerMsg::Err { id: 8, error } => grant = Some(Err(error)),
                    _ => {}
                }
            }
        }
        if welcome.is_some() && !sent_call {
            for (id, rpc) in [(7, Rpc::NetworkStatus), (8, Rpc::RelayGrant)] {
                let call = tandem_proto::codec::encode(&tandem_proto::ClientMsg::Call {
                    id,
                    op_id: None,
                    rpc,
                })
                .unwrap();
                core.send(call.into()).unwrap();
            }
            sent_call = true;
        }
        while let Some(out) = core.poll_ws() {
            let m = match out {
                WsOut::Text(t) => Message::Text(t.into()),
                WsOut::Binary(b) => Message::Binary(b.into()),
            };
            ws.send(m).await.unwrap();
        }
        if status.is_some() && grant.is_some() {
            break;
        }
        match tokio::time::timeout(Duration::from_secs(10), ws.next()).await {
            Ok(Some(Ok(Message::Text(t)))) => core.on_text(t.as_str()),
            Ok(Some(Ok(Message::Binary(b)))) => core.on_binary(&b, 0),
            Ok(Some(Ok(_))) => {}
            other => panic!("direct socket ended: {other:?}"),
        }
    }
    let welcome = welcome.unwrap();
    assert_eq!(welcome.principal.kind, PrincipalKind::OwnerDevice);
    assert_eq!(welcome.routes, t.routes, "Welcome advertises the routes");
    assert_eq!(core.sas().map(str::len), Some(6));
    let Some(RpcOk::Network { status }) = status else {
        panic!("{status:?}")
    };
    assert!(status.enabled && status.clients >= 1, "{status:?}");
    let Some(Ok(RpcOk::RelayGrant { grant, .. })) = grant else {
        panic!("relay.grant with no relay: {grant:?}")
    };
    let (claims, _) = tandemd::relay::parse_grant(&grant).unwrap();
    assert_eq!(claims.id, e.device_id.to_string());
    assert_eq!(claims.d, t.daemon_id);
}

async fn probe(port: u16) -> Option<String> {
    let mut s = tokio::net::TcpStream::connect(("127.0.0.1", port))
        .await
        .ok()?;
    let _ = s
        .write_all(
            b"GET /nope HTTP/1.1\r\nHost: x\r\nUpgrade: websocket\r\nConnection: Upgrade\r\n\
              Sec-WebSocket-Key: dGhlIHNhbXBsZSBub25jZQ==\r\nSec-WebSocket-Version: 13\r\n\
              Sec-WebSocket-Protocol: tandem-relay.v1\r\n\r\n",
        )
        .await;
    let mut buf = vec![0u8; 256];
    match tokio::time::timeout(Duration::from_secs(5), s.read(&mut buf)).await {
        Ok(Ok(n)) if n > 0 => Some(String::from_utf8_lossy(&buf[..n]).into_owned()),
        _ => None,
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn direct_pre_auth_limits() {
    let dir = tempfile::tempdir().unwrap();
    let home = std::fs::canonicalize(dir.path()).unwrap();
    let serve = Serve::start(&home, false, None);
    let owner = serve.connect().await;
    set(&owner, "network.direct.bind", json!("127.0.0.1")).await;
    set(&owner, "network.direct.port", json!("0")).await;
    set(&owner, "network.direct.enabled", json!(true)).await;
    let st = wait_network(&owner, |s| !s.listening.is_empty()).await;
    let port: u16 = st.listening[0].rsplit(':').next().unwrap().parse().unwrap();

    // A wrong path or daemon id: a bare 404, nothing about the daemon.
    let answer = probe(port).await.expect("an answer");
    assert!(answer.starts_with("HTTP/1.1 404"), "{answer}");
    assert!(!answer.contains("tandem"), "{answer}");

    // Concurrent pre-auth sockets per source group: every loopback source is one group, so
    // eight silent sockets from 127.0.0.2..9 fill it and 127.0.0.1's probe is closed at once.
    let mut held = Vec::new();
    for i in 2..10u8 {
        let s = tokio::net::TcpSocket::new_v4().unwrap();
        s.bind(([127, 0, 0, i], 0).into()).unwrap();
        held.push(s.connect(([127, 0, 0, 1], port).into()).await.unwrap());
    }
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert_eq!(probe(port).await, None, "pre-auth slots are full");
    // The open deadline (3 s) closes a silent socket.
    let started = Instant::now();
    let mut buf = [0u8; 16];
    let n = tokio::time::timeout(Duration::from_secs(15), held[0].read(&mut buf))
        .await
        .expect("the daemon closes a silent socket")
        .unwrap_or(0);
    assert_eq!(n, 0);
    assert!(
        started.elapsed() >= Duration::from_secs(2) && started.elapsed() < Duration::from_secs(8),
        "{:?}",
        started.elapsed()
    );
    drop(held);
    tokio::time::sleep(Duration::from_millis(300)).await;

    // Message cap: an `open` larger than 80 KiB ends the socket.
    let url = format!(
        "ws://127.0.0.1:{port}/v1/connect?d={}",
        owner.welcome.daemon_id
    );
    let mut req = tokio_tungstenite::tungstenite::client::IntoClientRequest::into_client_request(
        url.as_str(),
    )
    .unwrap();
    req.headers_mut()
        .insert("Sec-WebSocket-Protocol", "tandem-relay.v1".parse().unwrap());
    let (mut ws, _) = tokio_tungstenite::connect_async(req).await.unwrap();
    let huge = format!(
        r#"{{"t":"open","grant":"{}","version":"x"}}"#,
        "a".repeat(100 * 1024)
    );
    let _ = ws
        .send(tokio_tungstenite::tungstenite::Message::Text(huge.into()))
        .await;
    let next = tokio::time::timeout(Duration::from_secs(5), ws.next())
        .await
        .unwrap();
    assert!(
        !matches!(
            next,
            Some(Ok(tokio_tungstenite::tungstenite::Message::Text(_)))
        ),
        "an oversized message gets no answer: {next:?}"
    );
    drop(ws);
    tokio::time::sleep(Duration::from_millis(300)).await;

    // Per-address handshake rate: after the burst, sockets close without a byte.
    let mut refused = 0;
    let mut answered = 0;
    for _ in 0..40 {
        match probe(port).await {
            Some(_) => answered += 1,
            None => refused += 1,
        }
        if refused >= 3 {
            break;
        }
    }
    assert!(refused >= 3, "the rate limit refuses: {answered} answered");
    assert!(answered <= 24, "burst of 20 (plus refill): {answered}");
    tokio::time::sleep(Duration::from_millis(2500)).await;
    assert!(probe(port).await.is_some(), "the bucket refills");
}

/// Opens `open` + Noise message 1 with `t`'s grant and the wrong psk from `src`, and holds the
/// socket after message 2 until the daemon closes it; `on_m2` runs when message 2 arrives.
/// `true` when message 2 arrived.
async fn half_open(t: &Target, port: u16, src: std::net::IpAddr, on_m2: impl FnOnce()) -> bool {
    let s = tokio::net::TcpSocket::new_v4().unwrap();
    if s.bind((src, 0).into()).is_err() {
        return false;
    }
    let Ok(tcp) = s.connect(([127, 0, 0, 1], port).into()).await else {
        return false;
    };
    let url = format!("ws://127.0.0.1:{port}/v1/connect?d={}", t.daemon_id);
    let mut req = tokio_tungstenite::tungstenite::client::IntoClientRequest::into_client_request(
        url.as_str(),
    )
    .unwrap();
    req.headers_mut()
        .insert("Sec-WebSocket-Protocol", "tandem-relay.v1".parse().unwrap());
    let Ok((mut ws, _)) = tokio_tungstenite::client_async(req, tcp).await else {
        return false;
    };
    use tokio_tungstenite::tungstenite::Message;
    let open = json!({"t": "open", "grant": t.grant, "version": "0"}).to_string();
    if ws.send(Message::Text(open.into())).await.is_err() {
        return false;
    }
    match ws.next().await {
        Some(Ok(Message::Text(m))) if m.contains("opened") => {}
        _ => return false,
    }
    let (me, _) = tandem_wire::noise::generate_keypair().unwrap();
    let keys = tandem_wire::noise::NoiseKeys {
        local_private: me,
        remote_public: Some(t.daemon_static),
        psk: [7; 32],
        prologue: tandem_wire::noise::prologue(&t.daemon_id, "direct"),
    };
    let mut hs = tandem_wire::noise::NoiseHandshake::initiator(&keys).unwrap();
    let m1 = hs.write_message(&[]).unwrap();
    if ws.send(Message::Binary(m1.into())).await.is_err() {
        return false;
    }
    if !matches!(ws.next().await, Some(Ok(Message::Binary(_)))) {
        return false;
    }
    on_m2();
    // Hold it, never proving anything, until the daemon gives up on it.
    while let Some(Ok(_)) = ws.next().await {}
    true
}

/// A signature-valid grant without the psk buys no more than any unauthenticated socket:
/// IKpsk2 proves the psk only with the first transport message, so the socket keeps its
/// pre-auth slot until then, and every loopback source shares one group's allowance.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn half_open_noise_sessions_stay_inside_pre_auth_limits() {
    let dir = tempfile::tempdir().unwrap();
    let home = std::fs::canonicalize(dir.path()).unwrap();
    let serve = Serve::start(&home, false, None);
    let owner = serve.connect().await;
    set(&owner, "network.direct.bind", json!("127.0.0.1")).await;
    set(&owner, "network.direct.port", json!("0")).await;
    set(&owner, "network.direct.enabled", json!(true)).await;
    let st = wait_network(&owner, |s| !s.listening.is_empty()).await;
    let port: u16 = st.listening[0].rsplit(':').next().unwrap().parse().unwrap();
    let RpcOk::PairingOffer { offer } = owner
        .call(Rpc::PairingStart { name_hint: None })
        .await
        .unwrap()
    else {
        panic!("offer")
    };
    let (key, _) = tandem_wire::noise::generate_keypair().unwrap();
    let link = target_from_link(&offer.link, key).unwrap();

    let alive = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let peak = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let mut tasks = Vec::new();
    for i in 0..24u8 {
        let (link, alive, peak) = (link.clone(), alive.clone(), peak.clone());
        // A fresh loopback source per socket: they still count as one group.
        let src = std::net::IpAddr::from([127, 0, 1, i + 1]);
        tasks.push(tokio::spawn(async move {
            let counted = {
                let (alive, peak) = (alive.clone(), peak.clone());
                move || {
                    let now = alive.fetch_add(1, std::sync::atomic::Ordering::SeqCst) + 1;
                    peak.fetch_max(now, std::sync::atomic::Ordering::SeqCst);
                }
            };
            if half_open(&link, port, src, counted).await {
                alive.fetch_sub(1, std::sync::atomic::Ordering::SeqCst);
            }
        }));
    }
    for t in tasks {
        let _ = tokio::time::timeout(Duration::from_secs(20), t).await;
    }
    let peak = peak.load(std::sync::atomic::Ordering::SeqCst);
    assert!(peak >= 1, "the handshake runs at all");
    assert!(
        peak <= 8,
        "at most one group's pre-auth allowance was held after message 2: {peak}"
    );
    assert_eq!(
        alive.load(std::sync::atomic::Ordering::SeqCst),
        0,
        "the daemon closed every unproven session"
    );
    // The slots are free again (no proof within the deadline): a real client pairs normally.
    tokio::time::sleep(Duration::from_secs(2)).await;
    let (_phone, _route, _sas) = direct(&link, "late phone").await.expect("pairs");
}
