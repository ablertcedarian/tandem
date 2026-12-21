//! `bench/ssh` (SPEC §13): loopback sshd + ControlMaster.
//!
//! - first attach on a fresh host (host-key dialog, passphrase, probe, signed upload, attach)
//! - cold attach with a live ControlMaster (app restart: new environment, master and daemon up)
//! - reattach on the same environment (cached bootstrap)
//! - cold attach without a master (full ssh handshake + passphrase each time)
//! - RTT-normalized call latency, and **approval latency while a 50 MB upload runs** on the same
//!   connection (real `request.answer` against the `ui-approvals` replay fixture)
//!
//! Run: `TANDEM_TEST_TANDEMD=target/dist/tandemd-x86_64-unknown-linux-musl cargo bench -p
//! tandem-client --bench ssh` (falls back to the workspace's own `tandemd`). Results are printed
//! as a table; `bench/ssh/README.md` records a run.

#[path = "../tests/support/mod.rs"]
mod support;

use std::sync::Arc;
use std::time::{Duration, Instant};

use bytes::Bytes;
use sha2::Digest;
use support::*;
use tandem_client::client::{Client, hello};
use tandem_client::env::{Progress, SshEnvConfig, SshEnvironment};
use tandem_proto::{
    ApprovalDecision, ClientKind, Event, HarnessKind, HarnessRef, InteractionMode, RequestAnswer,
    RequestKind, Rpc, RpcOk, RuntimeMode, Selection, ServerMsg, ThreadId, TurnInput, UploadRequest,
};
use tokio::sync::mpsc;

const UPLOAD: usize = 50 * 1024 * 1024;

fn env_for(
    sshd: &Sshd,
    askpass: Arc<tandem_client::askpass::AskpassServer>,
    arts: &(tandem_client::bootstrap::Artifacts, String),
) -> SshEnvironment {
    let mut cfg = SshEnvConfig::new(ALIAS, sshd.ssh_options(), arts.0.clone());
    cfg.public_key = arts.1.clone();
    cfg.remote_home = Some(sshd.remote_home());
    SshEnvironment::new(cfg, askpass)
}

async fn attach(env: &SshEnvironment) -> (Client, Duration, Vec<Progress>) {
    let t = Instant::now();
    let (tx, mut rx) = mpsc::unbounded_channel();
    let stream = env.attach(Some(tx)).await.expect("attach");
    let c = Client::connect(stream, hello("bench", ClientKind::Desktop, Vec::new()))
        .await
        .expect("welcome");
    let took = t.elapsed();
    let mut steps = Vec::new();
    while let Ok(p) = rx.try_recv() {
        steps.push(p);
    }
    (c, took, steps)
}

struct Stats(Vec<f64>);

impl Stats {
    fn pct(&self, p: f64) -> f64 {
        let mut v = self.0.clone();
        v.sort_by(|a, b| a.partial_cmp(b).unwrap());
        let i = ((v.len() as f64 - 1.0) * p).round() as usize;
        v[i]
    }
    fn row(&self, name: &str) {
        println!(
            "| {name:<52} | {:>4} | {:>8.1} | {:>8.1} | {:>8.1} |",
            self.0.len(),
            self.pct(0.5),
            self.pct(0.95),
            self.pct(1.0)
        );
    }
}

fn ms(d: Duration) -> f64 {
    d.as_secs_f64() * 1000.0
}

fn selection() -> Selection {
    Selection {
        harness: HarnessRef {
            kind: HarnessKind::Acp,
            agent: Some("replay:ui-approvals".into()),
        },
        account_id: None,
        model: None,
        effort: None,
        mode: RuntimeMode::ApprovalRequired,
        interaction: InteractionMode::Default,
    }
}

async fn wait_request(c: &Client, tid: ThreadId) -> tandem_proto::OpenRequest {
    loop {
        let r = c
            .next_within(Duration::from_secs(30))
            .await
            .expect("request.opened");
        if let ServerMsg::Event(e) = r.msg
            && e.thread_id == tid
            && let Event::RequestOpened { request } = e.event
        {
            return request;
        }
    }
}

async fn wait_resolved(c: &Client, tid: ThreadId) -> Instant {
    loop {
        let r = c
            .next_within(Duration::from_secs(30))
            .await
            .expect("request.resolved");
        if let ServerMsg::Event(e) = &r.msg
            && e.thread_id == tid
            && matches!(e.event, Event::RequestResolved { .. })
        {
            return r.at;
        }
    }
}

fn answer_for(kind: &RequestKind, n: usize) -> RequestAnswer {
    // The ui-approvals fixture expects exactly these, in this order.
    let approval = |decision, feedback: Option<&str>| RequestAnswer::Approval {
        decision,
        feedback: feedback.map(String::from),
    };
    match (n, kind) {
        (0, _) => approval(ApprovalDecision::Accept, None),
        (1, _) => approval(ApprovalDecision::Decline, Some("Keep the old name")),
        (2, _) => approval(ApprovalDecision::AcceptForSession, None),
        (3, _) => approval(ApprovalDecision::Decline, None),
        (4, _) => RequestAnswer::Input {
            answers: serde_json::from_value(serde_json::json!({
                "db": "Postgres", "targets": ["linux", "macos"], "note": "run them nightly"
            }))
            .unwrap(),
            attachments: Default::default(),
        },
        _ => RequestAnswer::Elicitation {
            action: tandem_proto::ElicitationAction::Accept,
            content: Some(serde_json::json!({"env": "staging"})),
        },
    }
}

#[tokio::main(flavor = "multi_thread", worker_threads = 4)]
async fn main() {
    if std::env::args().any(|a| a == "--list") {
        return;
    }
    let Some(sshd) = Sshd::start() else {
        eprintln!("SKIP: no sshd");
        return;
    };
    let (askpass, prompts) = start_askpass(sshd.path());
    let _user = scripted_user(prompts, Some(sshd.host_fingerprint.clone()));
    let arts = signed_artifacts(&sshd.path().join("artifacts"));
    let bin_len = std::fs::metadata(tandemd_binary()).unwrap().len();
    println!(
        "tandemd under test: {} ({:.1} MB)",
        tandemd_binary().display(),
        bin_len as f64 / 1e6
    );

    // 1. First attach: everything from scratch.
    let env = env_for(&sshd, askpass.clone(), &arts);
    let (c, first, steps) = attach(&env).await;
    drop(c);
    println!(
        "\nfirst attach (host key + passphrase answered by script, upload, daemon start): {:.0} ms",
        ms(first)
    );
    for s in &steps {
        println!("  {s:?}");
    }
    // The daemon `attach` started has no fixtures; restart it with the approvals fixture so the
    // approval scenario can run (attach connects to whatever daemon owns the socket).
    let _ = std::process::Command::new("pkill")
        .args(["-f", "--"])
        .arg(format!("--home {} serve", sshd.remote_home()))
        .status();
    std::thread::sleep(Duration::from_millis(300));
    let _daemon = start_daemon(&sshd.remote_home(), &["fixtures/ui/ui-approvals.json"]);

    println!("\n| scenario | n | p50 ms | p95 ms | max ms |\n|---|---|---|---|---|");
    // 2. Cold attach with a live master: a new environment each time (app restart).
    let mut cold = Vec::new();
    for _ in 0..20 {
        let e = env_for(&sshd, askpass.clone(), &arts);
        let (c, took, _) = attach(&e).await;
        cold.push(ms(took));
        drop(c);
    }
    let cold = Stats(cold);
    cold.row("cold attach, live ControlMaster (to Welcome)");

    // 3. Reattach on the same environment.
    let mut re = Vec::new();
    for _ in 0..20 {
        let (c, took, _) = attach(&env).await;
        re.push(ms(took));
        drop(c);
    }
    Stats(re).row("reattach, same environment (to Welcome)");

    // 4. No master: full ssh handshake + passphrase through askpass each time.
    let mut nomaster = Vec::new();
    for _ in 0..8 {
        env.shutdown().await;
        let e = env_for(&sshd, askpass.clone(), &arts);
        let (c, took, _) = attach(&e).await;
        nomaster.push(ms(took));
        drop(c);
        e.shutdown().await;
    }
    Stats(nomaster).row("cold attach, no master (ssh handshake + askpass)");

    // 5. RTT and approvals during a 50 MB upload.
    let (c, _, _) = attach(&env).await;
    let c = Arc::new(c);
    let mut rtt = Vec::new();
    for _ in 0..50 {
        let t = Instant::now();
        c.call(Rpc::HarnessList).await.unwrap();
        rtt.push(ms(t.elapsed()));
    }
    let rtt = Stats(rtt);
    rtt.row("RPC round trip (harness.list), back to back");
    // Back-to-back calls land inside the previous reply's 16 ms frame window, so each reply
    // waits for the next frame (link::FRAME_INTERVAL). Spaced calls show the wire round trip.
    let mut spaced = Vec::new();
    for _ in 0..50 {
        tokio::time::sleep(Duration::from_millis(25)).await;
        let t = Instant::now();
        c.call(Rpc::HarnessList).await.unwrap();
        spaced.push(ms(t.elapsed()));
    }
    let spaced = Stats(spaced);
    spaced.row("RPC round trip (harness.list), spaced 25 ms");

    let data = Bytes::from(
        (0..UPLOAD)
            .map(|i| (i as u32).wrapping_mul(2_654_435_761).to_le_bytes()[0])
            .collect::<Vec<u8>>(),
    );
    let req = UploadRequest {
        mime: "application/octet-stream".into(),
        size: UPLOAD as u64,
        sha256: tandem_client::hex(&sha2::Sha256::digest(&data)),
        thread_id: None,
    };
    // Upload alone, for throughput.
    let t = Instant::now();
    c.upload_prehashed(&req, data.clone())
        .await
        .expect("upload");
    let alone = t.elapsed();

    let mut base_reply = Vec::new();
    let mut base_resolved = Vec::new();
    let mut load_reply = Vec::new();
    let mut load_resolved = Vec::new();
    let mut overlapped = 0usize;
    let mut after_upload = 0usize;
    // Answer times spread from the upload's start to 30% past its end (alone), so samples
    // land in streaming, in the daemon's hash + compress + single-writer blob commit, and
    // after it; every loaded upload sends fresh random bytes (no dedup, no warm pages).
    let spread_ms = (ms(alone) * 1.3).max(200.0);
    let mut sample = 0u64;
    for round in 0..5u64 {
        let RpcOk::Thread { thread } = c
            .call(Rpc::ThreadCreate {
                project_id: None,
                title: Some("bench".into()),
                selection: Some(selection()),
                worktree: false,
            })
            .await
            .unwrap()
        else {
            panic!()
        };
        let tid = thread.thread_id;
        c.call(Rpc::Subscribe {
            thread_id: tid,
            from_seq: None,
        })
        .await
        .unwrap();
        c.call(Rpc::TurnSend {
            thread_id: tid,
            input: TurnInput {
                text: "go".into(),
                attachments: Vec::new(),
            },
        })
        .await
        .unwrap();
        for n in 0..6 {
            let request = wait_request(&c, tid).await;
            let loaded = n >= 1;
            let upload = loaded.then(|| {
                let (req, data) = fresh_upload(round * 8 + n as u64);
                let c = c.clone();
                let started = Instant::now();
                let task = tokio::spawn(async move {
                    c.upload_prehashed(&req, data).await.expect("upload");
                    Instant::now()
                });
                (started, task)
            });
            if let Some((started, _)) = &upload {
                // Golden-ratio steps cover [0, spread) evenly across the 25 samples.
                let frac = (sample as f64 * 0.618_033_988_75).fract();
                sample += 1;
                let at = *started + Duration::from_secs_f64(spread_ms * frac / 1000.0);
                tokio::time::sleep_until(at.into()).await;
            }
            let t = Instant::now();
            c.call(Rpc::RequestAnswer {
                thread_id: tid,
                request_id: request.request_id,
                answer: answer_for(&request.kind, n),
            })
            .await
            .expect("answer");
            let replied = t.elapsed();
            let resolved = wait_resolved(&c, tid).await.duration_since(t);
            if let Some((_, u)) = upload {
                let done = u.await.unwrap();
                if done > t + replied {
                    overlapped += 1;
                } else if done < t {
                    after_upload += 1;
                }
                load_reply.push(ms(replied));
                load_resolved.push(ms(resolved));
            } else if n == 0 {
                base_reply.push(ms(replied));
                base_resolved.push(ms(resolved));
            }
        }
    }
    Stats(base_reply).row("approval reply, idle connection");
    Stats(base_resolved).row("approval -> request.resolved event, idle");
    let lr = Stats(load_reply);
    lr.row("approval reply, during 50 MB upload");
    Stats(load_resolved).row("approval -> request.resolved, during 50 MB upload");
    println!(
        "\n50 MB upload alone: {:.0} ms ({:.0} MB/s); of {} loaded answers sent 0..{spread_ms:.0} ms after their upload started, {overlapped} finished while it was still running (streaming or blob commit) and {after_upload} were sent after it completed",
        ms(alone),
        UPLOAD as f64 / 1e6 / alone.as_secs_f64(),
        lr.0.len()
    );
    println!(
        "budget: approval during upload <= RTT + 50 ms -> p95 {:.1} ms vs spaced RTT p50 {:.1} ms + 50 ({})",
        lr.pct(0.95),
        spaced.pct(0.5),
        if lr.pct(0.95) <= spaced.pct(0.5) + 50.0 {
            "met"
        } else {
            "MISSED"
        }
    );
    let cold_budget = 1500.0 + 3.0 * spaced.pct(0.5);
    println!(
        "budget: cold attach with live master <= 1.5 s + 3 RTT -> p95 {:.1} ms vs {cold_budget:.1} ms ({})",
        cold.pct(0.95),
        if cold.pct(0.95) <= cold_budget {
            "met"
        } else {
            "MISSED"
        }
    );
    drop(c);
    env.shutdown().await;
}

/// 50 MB of fresh pseudo-random bytes (xorshift seeded per sample) and its upload request.
fn fresh_upload(seed: u64) -> (UploadRequest, Bytes) {
    let mut x = seed.wrapping_mul(0x9E37_79B9_7F4A_7C15) | 1;
    let mut v = Vec::with_capacity(UPLOAD);
    while v.len() < UPLOAD {
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        v.extend_from_slice(&x.to_le_bytes());
    }
    v.truncate(UPLOAD);
    let data = Bytes::from(v);
    let req = UploadRequest {
        mime: "application/octet-stream".into(),
        size: UPLOAD as u64,
        sha256: tandem_client::hex(&sha2::Sha256::digest(&data)),
        thread_id: None,
    };
    (req, data)
}
