//! `tandem-dev-peer`: joins a daemon with a pairing or invite link over the routes the link
//! names (the daemon's direct listener, or the relay), exactly as the desktop and phone apps
//! do (`tandem_client::routes`), then bridges a loopback dev WebSocket to the enrolled device
//! so a browser UI can run as that second principal. Dev and test tool (UI tests use it with
//! `serve --dev-ws`, which binds the direct listener on loopback): the enrollment lives in
//! memory and dies with the process.
//!
//! Flow: connect with the link's psk (as `Pending`) → `pairing.claim` (prints the SAS the
//! owner types) or `invite.knock` (waits for the owner's admit) → `Enrolled` → listen on a
//! loopback dev WebSocket; every client of it gets its own Noise session with the device psk
//! over the best route. Progress goes to stdout as one JSON object per line.
//!
//! Usage: `tandem-dev-peer --link <link> [--name <name>] [--role <role>] [--wait-secs <n>]`

use std::time::Duration;

use data_encoding::BASE64URL_NOPAD;
use serde_json::json;
use tandem_client::client::Client;
use tandem_client::routes::{Race, Target, connect_best, target_from_link};
use tandem_proto::{ClientKind, DeviceInfo, Hello, PROTO_VERSION, Role, Rpc, RpcOk, ServerMsg};
use tandem_wire::{DevWsListener, PskRef};

struct Args {
    link: String,
    name: String,
    role: Option<String>,
    wait_secs: u64,
}

fn args() -> Result<Args, String> {
    let mut a = Args {
        link: String::new(),
        name: "dev peer".into(),
        role: None,
        wait_secs: 120,
    };
    let mut it = std::env::args().skip(1);
    while let Some(flag) = it.next() {
        let mut value = || it.next().ok_or_else(|| format!("{flag} needs a value"));
        match flag.as_str() {
            "--link" => a.link = value()?,
            "--name" => a.name = value()?,
            "--role" => a.role = Some(value()?),
            "--wait-secs" => a.wait_secs = value()?.parse().map_err(|_| "bad --wait-secs")?,
            // Accepted for older callers; routes now come from the link.
            "--dev-ws-json" => {
                value()?;
            }
            other => return Err(format!("unknown argument {other}")),
        }
    }
    if a.link.is_empty() {
        return Err("--link is required".into());
    }
    Ok(a)
}

fn say(v: serde_json::Value) {
    println!("{v}");
}

fn device(name: &str) -> DeviceInfo {
    DeviceInfo {
        name: name.into(),
        kind: ClientKind::Web,
        platform: "web".into(),
    }
}

fn hello(name: &str) -> Hello {
    Hello {
        proto_min: PROTO_VERSION,
        proto_max: PROTO_VERSION,
        client_version: env!("CARGO_PKG_VERSION").into(),
        caps: Vec::new(),
        device: device(name),
        resume: Vec::new(),
    }
}

fn fail(why: impl std::fmt::Display) -> ! {
    say(json!({"event": "error", "why": why.to_string()}));
    eprintln!("tandem-dev-peer: {why}");
    std::process::exit(2);
}

#[tokio::main]
async fn main() {
    let args = args().unwrap_or_else(|e| fail(e));
    let (private, _) = tandem_wire::noise::generate_keypair().unwrap_or_else(|e| fail(e));
    let target = target_from_link(&args.link, private).unwrap_or_else(|e| fail(e));
    let (stream, route) = connect_best(&target, &target.routes, Race::default())
        .await
        .unwrap_or_else(|e| fail(e));
    let sas = tandem_client::relay::sas_of(stream.as_ref()).unwrap_or_default();
    let c = Client::connect(stream, hello(&args.name))
        .await
        .unwrap_or_else(|e| fail(e));
    say(json!({"event": "pending", "principal": c.welcome.principal, "route": route.url}));
    let requested_role = args
        .role
        .as_deref()
        .map(|r| serde_json::from_value::<Role>(json!(r)).unwrap_or_else(|e| fail(e)));
    let state = match &target.psk {
        PskRef::Pairing(id) => {
            c.call(Rpc::PairingClaim {
                pairing_id: id.parse().unwrap_or_else(|_| fail("bad pairing id")),
                device: device(&args.name),
            })
            .await
        }
        PskRef::Invite(id) => {
            c.call(Rpc::InviteKnock {
                invite_id: id.parse().unwrap_or_else(|_| fail("bad invite id")),
                name: args.name.clone(),
                device: device(&args.name),
                requested_role,
            })
            .await
        }
        PskRef::Device(_) => fail("links name pairings or invites"),
    }
    .unwrap_or_else(|e| fail(format!("{:?}: {}", e.code, e.message)));
    let RpcOk::Enroll { state } = state else {
        fail(format!("unexpected reply {state:?}"));
    };
    say(json!({"event": "claimed", "state": state, "sas": sas}));
    let deadline = tokio::time::Instant::now() + Duration::from_secs(args.wait_secs);
    let enrollment = loop {
        let left = deadline.saturating_duration_since(tokio::time::Instant::now());
        let Some(m) = c.next_within(left).await else {
            say(json!({"event": "refused", "why": "no answer from the owner"}));
            std::process::exit(3);
        };
        match m.msg {
            ServerMsg::Enrolled(e) => break e,
            ServerMsg::Goaway(g) => {
                say(json!({"event": "refused", "why": g.message}));
                std::process::exit(3);
            }
            _ => {}
        }
    };
    let routes = if c.welcome.routes.is_empty() {
        target.routes.clone()
    } else {
        tandem_client::routes::clean_routes(&c.welcome.routes)
    };
    drop(c);
    say(json!({
        "event": "enrolled",
        "principal": enrollment.principal,
        "roles": enrollment.roles,
        "device_id": enrollment.device_id,
    }));
    let device_secret: [u8; 32] = BASE64URL_NOPAD
        .decode(enrollment.device_secret.as_bytes())
        .ok()
        .and_then(|v| v.try_into().ok())
        .unwrap_or_else(|| fail("device secret is not 32 bytes"));
    let device = Target {
        grant: enrollment.grant.clone(),
        psk: PskRef::Device(enrollment.device_id.to_string()),
        secret: device_secret,
        routes,
        ..target
    };
    let bridge_token = tandem_client::random_token().unwrap_or_else(|e| fail(e));
    let listener = DevWsListener::bind(([127, 0, 0, 1], 0).into(), bridge_token.clone())
        .await
        .unwrap_or_else(|e| fail(e));
    say(json!({
        "event": "listening",
        "url": format!("ws://{}", listener.addr),
        "token": bridge_token,
    }));
    loop {
        let mut browser = match listener.accept().await {
            Ok(b) => b,
            Err(e) => fail(e),
        };
        let device = device.clone();
        tokio::spawn(async move {
            match connect_best(&device, &device.routes, Race::default()).await {
                Ok((mut daemon, _)) => {
                    let _ = tokio::io::copy_bidirectional(&mut browser, &mut daemon).await;
                }
                Err(e) => eprintln!("tandem-dev-peer: device connect failed: {e}"),
            }
        });
    }
}
