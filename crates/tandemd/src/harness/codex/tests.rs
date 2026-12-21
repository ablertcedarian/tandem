//! Codex driver behaviour against a scripted fake app-server, one test per R3 §5 pitfall
//! (numbers in test names) plus the rest of the turn lifecycle.

use std::sync::Arc;
use std::time::Duration;

use jsonl_rpc::process::{ExitInfo, ExitWatch, ProcessControl};
use jsonl_rpc::{ChildIo, Signal, StderrTail};
use parking_lot::Mutex;
use serde_json::{Value, json};
use tandem_proto::{
    ApprovalDecision, Author, AuthorKind, ElicitationAction, InteractionMode, ItemKind, ItemStatus,
    PrincipalId, RequestAnswer, RequestKind, RuntimeMode, ThreadId,
};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader, DuplexStream};
use tokio::sync::{mpsc, watch};

use super::server::{AppServer, ServerOptions};
use super::session::{self, SessionInit, SessionOptions, response_for};
use super::{codex_caps, parse_account};
use crate::harness::{
    AdapterEvent, NativeKey, SessionCommand, SessionHandle, TurnOutcome, TurnSpec,
};

#[derive(Debug, Default)]
struct Ctl {
    signals: Mutex<Vec<Signal>>,
}

impl ProcessControl for Ctl {
    fn signal(&self, sig: Signal) -> std::io::Result<bool> {
        self.signals.lock().push(sig);
        Ok(true)
    }
    fn close_stdin(&self) {}
    fn pid(&self) -> Option<u32> {
        None
    }
}

/// The server side of a fake app-server.
struct Fake {
    lines: mpsc::UnboundedReceiver<Value>,
    out: DuplexStream,
    exit: watch::Sender<Option<ExitInfo>>,
    ctl: Arc<Ctl>,
}

fn fake() -> (ChildIo, Fake) {
    let (driver_out, out) = tokio::io::duplex(1 << 20);
    let (input, driver_in) = tokio::io::duplex(1 << 20);
    let (exit_tx, exit) = ExitWatch::channel();
    let ctl = Arc::new(Ctl::default());
    let (tx, lines) = mpsc::unbounded_channel();
    tokio::spawn(async move {
        let mut r = BufReader::new(input);
        let mut line = String::new();
        loop {
            line.clear();
            match r.read_line(&mut line).await {
                Ok(0) | Err(_) => break,
                Ok(_) => {
                    if let Ok(v) = serde_json::from_str::<Value>(line.trim_end()) {
                        let _ = tx.send(v);
                    }
                }
            }
        }
    });
    (
        ChildIo {
            stdout: Box::pin(driver_out),
            stdin: Box::pin(driver_in),
            stderr: StderrTail::default(),
            exit,
            control: ctl.clone(),
            stdout_offset: 0,
        },
        Fake {
            lines,
            out,
            exit: exit_tx,
            ctl,
        },
    )
}

impl Fake {
    async fn recv(&mut self) -> Value {
        tokio::time::timeout(Duration::from_secs(5), self.lines.recv())
            .await
            .expect("driver wrote nothing for 5 s")
            .expect("driver closed stdin")
    }

    /// The next message must be `method`.
    async fn expect(&mut self, method: &str) -> Value {
        let v = self.recv().await;
        assert_eq!(v["method"], json!(method), "unexpected message {v}");
        v
    }

    /// Nothing arrives for `ms`.
    async fn quiet(&mut self, ms: u64) {
        if let Ok(Some(v)) =
            tokio::time::timeout(Duration::from_millis(ms), self.lines.recv()).await
        {
            panic!("unexpected message {v}");
        }
    }

    async fn send(&mut self, v: Value) {
        let mut b = serde_json::to_vec(&v).unwrap();
        b.push(b'\n');
        self.out.write_all(&b).await.unwrap();
    }

    async fn reply(&mut self, req: &Value, result: Value) {
        self.send(json!({"id": req["id"], "result": result})).await;
    }

    async fn reply_err(&mut self, req: &Value, code: i64, message: &str) {
        self.send(json!({"id": req["id"], "error": {"code": code, "message": message}}))
            .await;
    }

    async fn note(&mut self, method: &str, params: Value) {
        self.send(json!({"method": method, "params": params})).await;
    }

    async fn initialize(&mut self) {
        let init = self.expect("initialize").await;
        self.reply(
            &init,
            json!({"userAgent": "codex_cli_rs/0.173.0 (Ubuntu 24.4.0; x86_64) xterm",
                "codexHome": "/h", "platformFamily": "unix", "platformOs": "linux"}),
        )
        .await;
        self.expect("initialized").await;
    }
}

fn opts() -> ServerOptions {
    ServerOptions {
        init_timeout: Duration::from_secs(5),
        request_timeout: Duration::from_secs(5),
        discovery_timeout: Duration::from_millis(200),
        grace: jsonl_rpc::Grace {
            after_eof: Duration::from_millis(100),
            after_term: Duration::from_millis(100),
        },
        discover: false,
        ..ServerOptions::default()
    }
}

async fn server() -> (Arc<AppServer>, Fake) {
    let (io, mut f) = fake();
    let start = tokio::spawn(AppServer::start(io, opts(), None));
    f.initialize().await;
    (start.await.unwrap().unwrap(), f)
}

fn author() -> Author {
    Author {
        principal: PrincipalId::from_parts(1, [0; 10]),
        kind: AuthorKind::Human,
        name: None,
    }
}

fn turn(text: &str, cap: RuntimeMode) -> TurnSpec {
    TurnSpec {
        text: text.into(),
        attachments: vec![],
        author: author(),
        cap,
        interaction: InteractionMode::Default,
        turn_cap: None,
    }
}

fn init(resume: Option<&str>) -> SessionInit {
    SessionInit {
        thread: ThreadId::from_parts(7, [0; 10]),
        cwd: "/work".into(),
        model: Some("gpt-test".into()),
        effort: None,
        mode: RuntimeMode::ApprovalRequired,
        interaction: InteractionMode::Default,
        config: json!({"mcp_optional_startup_grace_ms": 10000}),
        resume: resume.map(str::to_owned),
        caps: codex_caps(),
        ephemeral: false,
    }
}

fn sopts() -> SessionOptions {
    SessionOptions {
        interrupt_timeout: Duration::from_secs(2),
        force_after: Duration::from_millis(300),
        closing_wait: Duration::from_millis(300),
        ..SessionOptions::default()
    }
}

struct S {
    h: SessionHandle,
    f: Fake,
    server: Arc<AppServer>,
}

impl S {
    async fn ev(&mut self) -> AdapterEvent {
        tokio::time::timeout(Duration::from_secs(5), self.h.next_event())
            .await
            .expect("no adapter event for 5 s")
            .expect("session ended")
    }

    /// Next event that is not a notice or rate-limit update.
    async fn next(&mut self) -> AdapterEvent {
        loop {
            match self.ev().await {
                AdapterEvent::Notice { .. } | AdapterEvent::RateLimits { .. } => continue,
                e => return e,
            }
        }
    }

    async fn no_event(&mut self, ms: u64) {
        if let Ok(Some(e)) =
            tokio::time::timeout(Duration::from_millis(ms), self.h.next_event()).await
        {
            panic!("unexpected event {e:?}");
        }
    }

    async fn cmd(&self, c: SessionCommand) {
        self.h.send_command(c).await.unwrap();
    }

    /// Sends a turn and answers turn/start with turn `id` (in progress). Returns the request.
    async fn start_turn(&mut self, id: &str, cap: RuntimeMode) -> Value {
        self.cmd(SessionCommand::SendTurn(turn("hi", cap))).await;
        let req = self.f.expect("turn/start").await;
        self.f
            .reply(
                &req,
                json!({"turn": {"id": id, "status": "inProgress", "items": []}}),
            )
            .await;
        assert_eq!(
            self.next().await,
            AdapterEvent::TurnStarted {
                native_turn_id: Some(id.into())
            }
        );
        req
    }

    async fn complete(&mut self, id: &str, status: &str) {
        self.f
            .note(
                "turn/completed",
                json!({"threadId": "th1", "turn": {"id": id, "status": status, "items": []}}),
            )
            .await;
    }
}

/// A started session on thread `th1`.
async fn session() -> S {
    session_with(init(None), sopts()).await
}

async fn session_with(i: SessionInit, so: SessionOptions) -> S {
    let (server, mut f) = server().await;
    let caps = codex_caps();
    let (h, end) = SessionHandle::pair(caps);
    let resume = i.resume.clone();
    tokio::spawn(session::run(server.clone(), end, i, so));
    let skills = f.expect("skills/list").await;
    f.reply(&skills, json!({"data": [{"cwd": "/work", "errors": [], "skills": [
        {"name": "review", "description": "Review code", "enabled": true, "path": "/s/review/SKILL.md", "scope": "user"},
        {"name": "off", "description": "x", "enabled": false, "path": "/s/off", "scope": "user"}
    ]}]}))
    .await;
    let method = if resume.is_some() {
        "thread/resume"
    } else {
        "thread/start"
    };
    let start = f.expect(method).await;
    f.reply(
        &start,
        json!({"thread": {"id": "th1"}, "model": "gpt-test", "reasoningEffort": null}),
    )
    .await;
    let mut s = S { h, f, server };
    match s.next().await {
        AdapterEvent::SessionStarted {
            native_session_id,
            commands,
            ..
        } => {
            assert_eq!(native_session_id, "th1");
            assert_eq!(commands.len(), 1, "disabled skills are hidden");
            assert_eq!(commands[0].name, "review");
        }
        e => panic!("expected SessionStarted, got {e:?}"),
    }
    s
}

// ---- server -------------------------------------------------------------------------------

/// #1 and #8: initialize opts into the experimental API and out of turn/diff/updated.
#[tokio::test]
async fn p8_initialize_params() {
    let (io, mut f) = fake();
    let start = tokio::spawn(AppServer::start(io, opts(), None));
    let init = f.expect("initialize").await;
    assert_eq!(
        init["params"]["capabilities"]["experimentalApi"],
        json!(true)
    );
    assert_eq!(
        init["params"]["capabilities"]["optOutNotificationMethods"],
        json!(["turn/diff/updated"])
    );
    assert!(
        init.get("jsonrpc").is_none(),
        "Codex dialect has no jsonrpc member"
    );
    f.reply(&init, json!({"userAgent": "x/0.173.1 (y)"})).await;
    f.expect("initialized").await;
    let s = start.await.unwrap().unwrap();
    assert_eq!(s.version, codex_proto::Version(0, 173, 1));
}

/// #1: "Already initialized" is success (re-attach, interrupted init); no second
/// `initialized` is sent.
#[tokio::test]
async fn p1_already_initialized_counts_as_success() {
    let (io, mut f) = fake();
    let start = tokio::spawn(AppServer::start(
        io,
        opts(),
        Some(codex_proto::Version(0, 173, 0)),
    ));
    let init = f.expect("initialize").await;
    f.reply_err(&init, -32600, "Already initialized").await;
    let s = start.await.unwrap().unwrap();
    assert_eq!(s.version, codex_proto::Version(0, 173, 0));
    f.quiet(150).await;

    // Without a known version it cannot gate, so it refuses.
    let (io, mut f) = fake();
    let start = tokio::spawn(AppServer::start(io, opts(), None));
    let init = f.expect("initialize").await;
    f.reply_err(&init, -32600, "Already initialized").await;
    let _ = f.exit.send(Some(ExitInfo::default()));
    assert!(start.await.unwrap().is_err());
}

#[tokio::test]
async fn version_floor_refuses_old_codex() {
    let (io, mut f) = fake();
    let start = tokio::spawn(AppServer::start(io, opts(), None));
    let init = f.expect("initialize").await;
    f.reply(&init, json!({"userAgent": "codex_cli_rs/0.166.0 (Ubuntu)"}))
        .await;
    let _ = f.exit.send(Some(ExitInfo::default()));
    let err = start.await.unwrap().unwrap_err().to_string();
    assert!(err.contains("0.166.0") && err.contains("0.171.0"), "{err}");
}

/// A hung initialize retires the process instead of leaving every thread waiting.
#[tokio::test]
async fn hung_initialize_retires_the_process() {
    let (io, mut f) = fake();
    let o = ServerOptions {
        init_timeout: Duration::from_millis(150),
        ..opts()
    };
    let start = tokio::spawn(AppServer::start(io, o, None));
    f.expect("initialize").await;
    let err = start.await.unwrap().unwrap_err().to_string();
    assert!(err.contains("timed out"), "{err}");
    let sigs = f.ctl.signals.lock().clone();
    assert!(sigs.contains(&Signal::Terminate), "{sigs:?}");
}

/// #15: discovery calls have deadlines and degrade to "unknown".
#[tokio::test]
async fn p15_discovery_times_out_gracefully() {
    let (io, mut f) = fake();
    let o = ServerOptions {
        discover: true,
        ..opts()
    };
    let start = tokio::spawn(AppServer::start(io, o, None));
    f.initialize().await;
    f.expect("model/list").await;
    f.expect("account/rateLimits/read").await;
    let t0 = std::time::Instant::now();
    let s = start.await.unwrap().unwrap();
    assert!(t0.elapsed() < Duration::from_secs(2));
    assert!(s.models().is_empty());
    assert!(s.rate_limits().windows().is_empty());
}

/// #14: shutdown takes down the whole process group, not just the leader.
#[tokio::test]
async fn p14_shutdown_kills_the_process_group() {
    let dir = tempfile::tempdir().unwrap();
    let pidfile = dir.path().join("pid");
    let script = format!(
        "sleep 300 & echo $! > {p}; read line; \
         printf '%s\\n' '{{\"id\":1,\"result\":{{\"userAgent\":\"codex_cli_rs/0.173.0 (t)\"}}}}'; \
         cat > /dev/null",
        p = pidfile.display()
    );
    let spec = jsonl_rpc::ChildSpec::new("/bin/sh")
        .arg("-c")
        .arg(script)
        .env("PATH", "/usr/bin:/bin");
    let child = jsonl_rpc::spawn(&spec).unwrap();
    let server = AppServer::start(child.io, opts(), None).await.unwrap();
    let pid: u32 = std::fs::read_to_string(&pidfile)
        .unwrap()
        .trim()
        .parse()
        .unwrap();
    assert!(jsonl_rpc::process::pid_alive(pid));
    server.shutdown().await;
    tokio::time::sleep(Duration::from_millis(300)).await;
    let alive = std::fs::read_to_string(format!("/proc/{pid}/stat"))
        .map(|s| !s.contains(") Z "))
        .unwrap_or(false);
    assert!(!alive, "grandchild {pid} survived the app-server");
}

// ---- turns --------------------------------------------------------------------------------

/// #2: turn/started and turn/completed may beat the turn/start reply; both orders reconcile
/// into exactly one TurnStarted and one TurnCompleted.
#[tokio::test]
async fn p2_turn_events_before_the_turn_start_reply() {
    let mut s = session().await;
    s.cmd(SessionCommand::SendTurn(turn(
        "hi",
        RuntimeMode::ApprovalRequired,
    )))
    .await;
    let req = s.f.expect("turn/start").await;
    s.f.note(
        "turn/started",
        json!({"threadId": "th1", "turn": {"id": "u1", "status": "inProgress", "items": []}}),
    )
    .await;
    s.f.note(
        "item/started",
        json!({"threadId": "th1", "turnId": "u1",
        "item": {"type": "agentMessage", "id": "m1", "text": ""}}),
    )
    .await;
    s.f.note(
        "item/agentMessage/delta",
        json!({"threadId": "th1", "turnId": "u1", "itemId": "m1", "delta": "ok"}),
    )
    .await;
    s.f.note(
        "item/completed",
        json!({"threadId": "th1", "turnId": "u1",
        "item": {"type": "agentMessage", "id": "m1", "text": "ok", "phase": "final_answer"}}),
    )
    .await;
    s.complete("u1", "completed").await;
    s.f.reply(
        &req,
        json!({"turn": {"id": "u1", "status": "inProgress", "items": []}}),
    )
    .await;
    assert_eq!(
        s.next().await,
        AdapterEvent::TurnStarted {
            native_turn_id: Some("u1".into())
        }
    );
    assert!(matches!(
        s.next().await,
        AdapterEvent::ItemStarted {
            kind: ItemKind::AssistantMessage,
            ..
        }
    ));
    assert!(matches!(s.next().await, AdapterEvent::TextDelta { .. }));
    match s.next().await {
        AdapterEvent::ItemCompleted {
            status, final_text, ..
        } => {
            assert_eq!(status, ItemStatus::Completed);
            assert_eq!(final_text.as_deref(), Some("ok"));
        }
        e => panic!("{e:?}"),
    }
    assert_eq!(
        s.next().await,
        AdapterEvent::TurnCompleted {
            outcome: TurnOutcome::Completed
        }
    );
    s.no_event(150).await;

    // The reply first, then the notifications: still one of each.
    s.start_turn("u2", RuntimeMode::ApprovalRequired).await;
    s.f.note(
        "turn/started",
        json!({"threadId": "th1", "turn": {"id": "u2", "status": "inProgress", "items": []}}),
    )
    .await;
    s.complete("u2", "completed").await;
    assert_eq!(
        s.next().await,
        AdapterEvent::TurnCompleted {
            outcome: TurnOutcome::Completed
        }
    );
    s.no_event(150).await;
}

/// #3: error{willRetry:true} is reported but neither ends the turn nor triggers an interrupt.
#[tokio::test]
async fn p3_will_retry_errors_are_not_terminal() {
    let mut s = session().await;
    s.start_turn("u1", RuntimeMode::ApprovalRequired).await;
    s.f.note(
        "error",
        json!({"threadId": "th1", "turnId": "u1", "willRetry": true,
        "error": {"message": "Reconnecting... 1/5", "codexErrorInfo": "serverOverloaded"}}),
    )
    .await;
    assert_eq!(
        s.next().await,
        AdapterEvent::Error {
            message: "Reconnecting... 1/5".into(),
            will_retry: true
        }
    );
    s.no_event(150).await;
    s.f.quiet(150).await;
    s.complete("u1", "completed").await;
    assert_eq!(
        s.next().await,
        AdapterEvent::TurnCompleted {
            outcome: TurnOutcome::Completed
        }
    );
}

/// #4: resuming an archived thread unarchives and retries; resuming a closing thread waits for
/// thread/closed and retries. #7: resume always excludes turns.
#[tokio::test]
async fn p4_p7_resume_retries_archived_and_closing_threads() {
    let (server, mut f) = server().await;
    let (mut h, end) = SessionHandle::pair(codex_caps());
    tokio::spawn(session::run(
        server.clone(),
        end,
        init(Some("th1")),
        sopts(),
    ));
    let skills = f.expect("skills/list").await;
    f.reply(&skills, json!({"data": []})).await;
    let r1 = f.expect("thread/resume").await;
    assert_eq!(r1["params"]["threadId"], json!("th1"));
    assert_eq!(r1["params"]["excludeTurns"], json!(true));
    f.reply_err(&r1, -32600, "session th1 is archived").await;
    let un = f.expect("thread/unarchive").await;
    assert_eq!(un["params"]["threadId"], json!("th1"));
    f.reply(&un, json!({})).await;
    let r2 = f.expect("thread/resume").await;
    f.reply_err(&r2, -32600, "thread th1 is closing").await;
    // Waits for thread/closed before retrying.
    f.quiet(100).await;
    f.note("thread/closed", json!({"threadId": "th1"})).await;
    let r3 = f.expect("thread/resume").await;
    assert_eq!(r3["params"]["excludeTurns"], json!(true));
    f.reply(&r3, json!({"thread": {"id": "th1"}, "model": "gpt-test"}))
        .await;
    let ev = tokio::time::timeout(Duration::from_secs(5), h.next_event())
        .await
        .unwrap()
        .unwrap();
    assert!(matches!(ev, AdapterEvent::SessionStarted { .. }), "{ev:?}");
}

#[tokio::test]
async fn closing_thread_resume_retries_after_the_wait_even_without_thread_closed() {
    let (server, mut f) = server().await;
    let (_h, end) = SessionHandle::pair(codex_caps());
    tokio::spawn(session::run(
        server.clone(),
        end,
        init(Some("th1")),
        sopts(),
    ));
    let skills = f.expect("skills/list").await;
    f.reply(&skills, json!({"data": []})).await;
    let r1 = f.expect("thread/resume").await;
    f.reply_err(&r1, -32600, "thread th1 is closing").await;
    // closing_wait is 300 ms in these tests.
    f.expect("thread/resume").await;
}

/// A thread Codex has no rollout for is reported as such (the actor forgets its id); any other
/// resume failure only ends the open.
#[tokio::test]
async fn a_missing_rollout_reports_resume_not_found_and_other_failures_do_not() {
    for (message, missing) in [
        ("no rollout found for thread id th1", true),
        ("app-server is shutting down", false),
    ] {
        let (server, mut f) = server().await;
        let (mut h, end) = SessionHandle::pair(codex_caps());
        tokio::spawn(session::run(
            server.clone(),
            end,
            init(Some("th1")),
            sopts(),
        ));
        let skills = f.expect("skills/list").await;
        f.reply(&skills, json!({"data": []})).await;
        let r1 = f.expect("thread/resume").await;
        f.reply_err(&r1, -32600, message).await;
        let mut events = Vec::new();
        loop {
            let ev = tokio::time::timeout(Duration::from_secs(5), h.next_event())
                .await
                .unwrap()
                .unwrap();
            let last = matches!(ev, AdapterEvent::Exited { .. });
            events.push(ev);
            if last {
                break;
            }
        }
        assert_eq!(
            events.contains(&AdapterEvent::ResumeNotFound {
                native_session_id: "th1".into()
            }),
            missing,
            "{message}: {events:?}"
        );
    }
}

/// #5 and #6: every turn/start carries explicit summary and effort, and the turn cap's policy
/// (full access is granular, never `never`).
#[tokio::test]
async fn p5_p6_turn_start_is_explicit_and_capped() {
    let mut s = session().await;
    let req = s.start_turn("u1", RuntimeMode::FullAccess).await;
    let p = &req["params"];
    assert_eq!(p["threadId"], json!("th1"));
    assert_eq!(p["summary"], json!("auto"));
    assert_eq!(p["effort"], json!("medium"), "explicit even when unset");
    assert_eq!(p["model"], json!("gpt-test"));
    assert_eq!(
        p["approvalPolicy"]["granular"]["mcp_elicitations"],
        json!(true)
    );
    assert_eq!(p["sandboxPolicy"], json!({"type": "dangerFullAccess"}));
    assert_eq!(p["input"], json!([{"type": "text", "text": "hi"}]));
    assert_eq!(p["collaborationMode"]["mode"], json!("default"));
    s.complete("u1", "completed").await;
    s.next().await;

    // A capped non-owner turn in plan mode, with an effort selected.
    s.cmd(SessionCommand::SetModel {
        model: "gpt-other".into(),
        effort: Some(tandem_proto::Effort::High),
    })
    .await;
    assert!(matches!(s.next().await, AdapterEvent::ModelChanged { .. }));
    let mut t = turn("/review the diff", RuntimeMode::ApprovalRequired);
    t.interaction = InteractionMode::Plan;
    s.cmd(SessionCommand::SendTurn(t)).await;
    let req = s.f.expect("turn/start").await;
    let p = &req["params"];
    assert_eq!(p["approvalPolicy"], json!("untrusted"));
    assert_eq!(p["sandboxPolicy"], json!({"type": "readOnly"}));
    assert_eq!(p["effort"], json!("high"));
    assert_eq!(p["model"], json!("gpt-other"));
    assert_eq!(
        p["collaborationMode"],
        json!({"mode": "plan", "settings": {"model": "gpt-other", "reasoning_effort": "high"}})
    );
    // `/review` names a skill: it is attached as a skill input.
    assert_eq!(
        p["input"][1],
        json!({"type": "skill", "name": "review", "path": "/s/review/SKILL.md"})
    );
}

/// #9: deltas reach the actor as appends, never as the accumulated text.
#[tokio::test]
async fn p9_deltas_are_appends() {
    let mut s = session().await;
    s.start_turn("u1", RuntimeMode::ApprovalRequired).await;
    s.f.note(
        "item/started",
        json!({"threadId": "th1", "turnId": "u1",
        "item": {"type": "reasoning", "id": "r1", "summary": [], "content": []}}),
    )
    .await;
    for d in ["Think", "ing"] {
        s.f.note(
            "item/reasoning/summaryTextDelta",
            json!({"threadId": "th1", "turnId": "u1",
            "itemId": "r1", "delta": d, "summaryIndex": 0}),
        )
        .await;
    }
    s.f.note(
        "item/reasoning/summaryPartAdded",
        json!({"threadId": "th1", "turnId": "u1",
        "itemId": "r1", "summaryIndex": 1}),
    )
    .await;
    s.f.note(
        "item/reasoning/summaryTextDelta",
        json!({"threadId": "th1", "turnId": "u1",
        "itemId": "r1", "delta": "More", "summaryIndex": 1}),
    )
    .await;
    assert!(matches!(
        s.next().await,
        AdapterEvent::ItemStarted {
            kind: ItemKind::Reasoning,
            ..
        }
    ));
    let mut text = String::new();
    loop {
        match s.next().await {
            AdapterEvent::TextDelta { key, text: t } => {
                assert_eq!(key, NativeKey("r1".into()));
                assert!(
                    !t.contains("Thinking") || text.is_empty(),
                    "re-snapshot: {t:?}"
                );
                text.push_str(&t);
                if text.ends_with("More") {
                    break;
                }
            }
            e => panic!("{e:?}"),
        }
    }
    assert_eq!(text, "Thinking\n\nMore");
}

/// #10: every server request is answered — on answer, on withdrawal, at turn end and for
/// threads nobody owns.
#[tokio::test]
async fn p10_every_server_request_is_answered() {
    let mut s = session().await;
    s.start_turn("u1", RuntimeMode::ApprovalRequired).await;
    s.f.send(json!({"id": 50, "method": "item/commandExecution/requestApproval", "params": {
        "threadId": "th1", "turnId": "u1", "itemId": "c1", "startedAtMs": 1,
        "command": "touch x", "reason": "needs write",
        "proposedExecpolicyAmendment": ["touch"],
        "availableDecisions": ["accept", "acceptForSession",
            {"acceptWithExecpolicyAmendment": {"execpolicy_amendment": ["touch"]}}, "decline", "cancel"]
    }}))
    .await;
    let key = match s.next().await {
        AdapterEvent::RequestOpened {
            key,
            kind,
            options,
            item,
            detail,
            ..
        } => {
            assert_eq!(kind, RequestKind::Command);
            assert_eq!(item, Some(NativeKey("c1".into())));
            assert_eq!(detail.as_deref(), Some("touch x\nneeds write"));
            assert_eq!(options.len(), 5);
            assert_eq!(options[2].decision, ApprovalDecision::AcceptAlways);
            key
        }
        e => panic!("{e:?}"),
    };
    s.cmd(SessionCommand::Answer {
        key,
        answer: RequestAnswer::Approval {
            decision: ApprovalDecision::AcceptAlways,
            feedback: None,
        },
    })
    .await;
    let r = s.f.recv().await;
    assert_eq!(r["id"], json!(50));
    assert_eq!(
        r["result"],
        json!({"decision": {"acceptWithExecpolicyAmendment": {"execpolicy_amendment": ["touch"]}}})
    );

    // Withdrawn by Codex: the card goes away and Codex still gets an answer.
    s.f.send(
        json!({"id": 51, "method": "item/fileChange/requestApproval", "params": {
        "threadId": "th1", "turnId": "u1", "itemId": "f1", "startedAtMs": 1}}),
    )
    .await;
    let key = match s.next().await {
        AdapterEvent::RequestOpened { key, kind, .. } => {
            assert_eq!(kind, RequestKind::FileChange);
            key
        }
        e => panic!("{e:?}"),
    };
    s.f.note(
        "serverRequest/resolved",
        json!({"threadId": "th1", "requestId": 51}),
    )
    .await;
    assert_eq!(
        s.next().await,
        AdapterEvent::RequestWithdrawn { key: key.clone() }
    );
    let r = s.f.recv().await;
    assert_eq!(
        (r["id"].clone(), r["result"].clone()),
        (json!(51), json!({"decision": "cancel"}))
    );
    // A late answer is harmless.
    s.cmd(SessionCommand::Answer {
        key,
        answer: RequestAnswer::Approval {
            decision: ApprovalDecision::Accept,
            feedback: None,
        },
    })
    .await;

    // Open at turn end: withdrawn and refused.
    s.f.send(
        json!({"id": 52, "method": "item/permissions/requestApproval", "params": {
        "threadId": "th1", "turnId": "u1", "itemId": "p1", "startedAtMs": 1, "cwd": "/work",
        "permissions": {"network": {"enabled": true}}}}),
    )
    .await;
    assert!(matches!(
        s.next().await,
        AdapterEvent::RequestOpened {
            kind: RequestKind::Permission,
            ..
        }
    ));
    s.complete("u1", "completed").await;
    assert!(matches!(
        s.next().await,
        AdapterEvent::RequestWithdrawn { .. }
    ));
    assert!(matches!(s.next().await, AdapterEvent::TurnCompleted { .. }));
    let r = s.f.recv().await;
    assert_eq!(r["id"], json!(52));
    assert_eq!(r["result"], json!({"permissions": {}, "scope": "turn"}));

    // A request for a thread no session owns is refused at once.
    s.f.send(
        json!({"id": 53, "method": "item/commandExecution/requestApproval", "params": {
        "threadId": "nobody", "turnId": "x", "itemId": "c", "startedAtMs": 1}}),
    )
    .await;
    let r = s.f.recv().await;
    assert_eq!(
        (r["id"].clone(), r["result"].clone()),
        (json!(53), json!({"decision": "cancel"}))
    );
    // And an unknown method gets method-not-found, never silence.
    s.f.send(json!({"id": 54, "method": "attestation/generate", "params": {}}))
        .await;
    let r = s.f.recv().await;
    assert_eq!(r["id"], json!(54));
    assert_eq!(r["error"]["code"], json!(-32601));
}

/// #11: a pending approval never blocks the reader: notifications keep flowing.
/// Approvals waiting on a person do not count toward the conn's flood cap: 40 open at once
/// (more than the 32-request cap) all reach the user instead of drawing -32001.
#[tokio::test]
async fn many_pending_approvals_all_reach_the_user() {
    let mut s = session().await;
    s.start_turn("u1", RuntimeMode::ApprovalRequired).await;
    for i in 0..40 {
        s.f.send(
            json!({"id": 500 + i, "method": "item/commandExecution/requestApproval", "params": {
                "threadId": "th1", "turnId": "u1", "itemId": format!("c{i}"), "startedAtMs": 1,
                "command": "true"
            }}),
        )
        .await;
    }
    let mut opened = 0;
    while opened < 40 {
        match s.next().await {
            AdapterEvent::RequestOpened { .. } => opened += 1,
            AdapterEvent::ItemStarted { .. } | AdapterEvent::ItemUpdated { .. } => {}
            e => panic!("{e:?}"),
        }
    }
    // Nothing was answered behind the user's back.
    s.f.quiet(200).await;
}

#[tokio::test]
async fn p11_pending_requests_do_not_block_notifications() {
    let mut s = session().await;
    s.start_turn("u1", RuntimeMode::ApprovalRequired).await;
    s.f.send(json!({"id": 9, "method": "item/tool/requestUserInput", "params": {
        "threadId": "th1", "turnId": "u1", "itemId": "q1", "isBlocking": true,
        "questions": [{"id": "drink", "header": "Drink", "question": "Tea or coffee?",
            "options": [{"label": "Tea", "description": "hot"}, {"label": "Coffee", "description": ""}]}]}}))
    .await;
    s.f.note(
        "item/agentMessage/delta",
        json!({"threadId": "th1", "turnId": "u1",
        "itemId": "m1", "delta": "still streaming"}),
    )
    .await;
    // The request (unanswered) and the stream both arrive; their relative order is not fixed.
    let mut key = None;
    let mut streamed = false;
    for _ in 0..3 {
        match s.next().await {
            AdapterEvent::RequestOpened {
                key: k, questions, ..
            } => {
                assert_eq!(questions[0].id, "drink");
                assert_eq!(questions[0].options.len(), 2);
                assert_eq!(questions[0].options[1].description, None);
                key = Some(k);
            }
            AdapterEvent::ItemStarted { .. } => {}
            AdapterEvent::TextDelta { text, .. } => {
                assert_eq!(text, "still streaming");
                streamed = true;
            }
            e => panic!("{e:?}"),
        }
    }
    assert!(
        streamed,
        "notifications flowed while the request was pending"
    );
    let key = key.expect("request opened");
    let mut answers = std::collections::BTreeMap::new();
    answers.insert("drink".to_string(), json!("Tea"));
    s.cmd(SessionCommand::Answer {
        key,
        answer: RequestAnswer::Input {
            answers,
            attachments: Default::default(),
        },
    })
    .await;
    let r = s.f.recv().await;
    assert_eq!(
        r["result"],
        json!({"answers": {"drink": {"answers": ["Tea"]}}})
    );
}

/// #13: URL-mode elicitations are cancelled, never declined.
#[test]
fn p13_url_elicitation_decline_becomes_cancel() {
    let url = json!({"threadId": "t", "serverName": "s", "mode": "url", "url": "https://x", "message": "m", "elicitationId": "e"});
    let form = json!({"threadId": "t", "serverName": "s", "mode": "form", "message": "m", "requestedSchema": {}});
    let decline = RequestAnswer::Elicitation {
        action: ElicitationAction::Decline,
        content: None,
    };
    let m = "mcpServer/elicitation/request";
    assert_eq!(response_for(m, &url, &decline), json!({"action": "cancel"}));
    assert_eq!(
        response_for(m, &form, &decline),
        json!({"action": "decline"})
    );
    let accept = RequestAnswer::Elicitation {
        action: ElicitationAction::Accept,
        content: Some(json!({"name": "x"})),
    };
    assert_eq!(
        response_for(m, &form, &accept),
        json!({"action": "accept", "content": {"name": "x"}})
    );
    // An answer of the wrong shape approves nothing.
    assert_eq!(
        response_for("item/commandExecution/requestApproval", &json!({}), &accept),
        json!({"decision": "cancel"})
    );
}

#[tokio::test]
async fn url_elicitation_flow_answers_cancel_on_decline() {
    let mut s = session().await;
    s.start_turn("u1", RuntimeMode::ApprovalRequired).await;
    s.f.send(
        json!({"id": 3, "method": "mcpServer/elicitation/request", "params": {
        "threadId": "th1", "serverName": "browser", "mode": "url", "url": "https://login",
        "message": "Sign in", "elicitationId": "e1"}}),
    )
    .await;
    let key = match s.next().await {
        AdapterEvent::RequestOpened {
            key, kind, detail, ..
        } => {
            assert_eq!(kind, RequestKind::McpElicitation);
            assert!(detail.unwrap().contains("https://login"));
            key
        }
        e => panic!("{e:?}"),
    };
    s.cmd(SessionCommand::Answer {
        key,
        answer: RequestAnswer::Elicitation {
            action: ElicitationAction::Decline,
            content: None,
        },
    })
    .await;
    assert_eq!(s.f.recv().await["result"], json!({"action": "cancel"}));
}

#[tokio::test]
async fn full_access_auto_accepts_commands_but_asks_for_network() {
    let mut s = session().await;
    s.start_turn("u1", RuntimeMode::FullAccess).await;
    s.f.send(json!({"id": 4, "method": "item/commandExecution/requestApproval", "params": {
        "threadId": "th1", "turnId": "u1", "itemId": "c1", "startedAtMs": 1, "command": "rm -rf build"}}))
    .await;
    assert_eq!(s.f.recv().await["result"], json!({"decision": "accept"}));
    s.f.send(
        json!({"id": 5, "method": "item/commandExecution/requestApproval", "params": {
        "threadId": "th1", "turnId": "u1", "itemId": "c2", "startedAtMs": 1, "command": "curl x",
        "networkApprovalContext": {"host": "example.com"}}}),
    )
    .await;
    match s.next().await {
        AdapterEvent::RequestOpened {
            title,
            full_access_override,
            ..
        } => {
            assert_eq!(title, "Allow network access");
            assert_eq!(
                full_access_override,
                Some(tandem_proto::FullAccessOverride::ProviderCheck)
            );
        }
        e => panic!("{e:?}"),
    }
}

#[tokio::test]
async fn decline_feedback_follows_as_a_steer_after_the_item_settles() {
    let mut s = session().await;
    s.start_turn("u1", RuntimeMode::ApprovalRequired).await;
    s.f.note(
        "item/started",
        json!({"threadId": "th1", "turnId": "u1", "item": {
        "type": "commandExecution", "id": "c1", "command": "touch x", "cwd": "/work",
        "commandActions": [], "status": "inProgress"}}),
    )
    .await;
    assert!(matches!(
        s.next().await,
        AdapterEvent::ItemStarted {
            kind: ItemKind::Command,
            ..
        }
    ));
    s.f.send(json!({"id": 8, "method": "item/commandExecution/requestApproval", "params": {
        "threadId": "th1", "turnId": "u1", "itemId": "c1", "startedAtMs": 1, "command": "touch x"}}))
    .await;
    let AdapterEvent::RequestOpened { key, .. } = s.next().await else {
        panic!()
    };
    s.cmd(SessionCommand::Answer {
        key,
        answer: RequestAnswer::Approval {
            decision: ApprovalDecision::Decline,
            feedback: Some("use a temp dir".into()),
        },
    })
    .await;
    assert_eq!(s.f.recv().await["result"], json!({"decision": "decline"}));
    s.f.quiet(100).await;
    s.f.note(
        "item/completed",
        json!({"threadId": "th1", "turnId": "u1", "item": {
        "type": "commandExecution", "id": "c1", "command": "touch x", "cwd": "/work",
        "commandActions": [], "status": "declined"}}),
    )
    .await;
    let steer = s.f.expect("turn/steer").await;
    assert_eq!(steer["params"]["expectedTurnId"], json!("u1"));
    assert!(
        steer["params"]["input"][0]["text"]
            .as_str()
            .unwrap()
            .contains("use a temp dir")
    );
    match s.next().await {
        AdapterEvent::ItemCompleted { status, .. } => assert_eq!(status, ItemStatus::Declined),
        e => panic!("{e:?}"),
    }
}

// ---- steer and interrupt --------------------------------------------------------------------

#[tokio::test]
async fn steer_uses_expected_turn_id_and_waits_for_it() {
    let mut s = session().await;
    s.cmd(SessionCommand::SendTurn(turn(
        "go",
        RuntimeMode::ApprovalRequired,
    )))
    .await;
    let req = s.f.expect("turn/start").await;
    // Steer before the turn id is known: held.
    s.cmd(SessionCommand::Steer(turn(
        "also this",
        RuntimeMode::ApprovalRequired,
    )))
    .await;
    s.f.quiet(100).await;
    s.f.reply(
        &req,
        json!({"turn": {"id": "u1", "status": "inProgress", "items": []}}),
    )
    .await;
    let steer = s.f.expect("turn/steer").await;
    assert_eq!(steer["params"]["expectedTurnId"], json!("u1"));
    assert_eq!(steer["params"]["input"][0]["text"], json!("also this"));
    s.f.reply(&steer, json!({"turnId": "u1"})).await;

    // A refused steer (turn already over) runs as the next turn.
    s.cmd(SessionCommand::Steer(turn(
        "late",
        RuntimeMode::ApprovalRequired,
    )))
    .await;
    let steer = s.f.expect("turn/steer").await;
    s.complete("u1", "completed").await;
    s.f.reply_err(&steer, -32600, "no active turn").await;
    let next = s.f.expect("turn/start").await;
    assert_eq!(next["params"]["input"][0]["text"], json!("late"));
}

#[tokio::test]
async fn rollback_reverts_before_the_oldest_dropped_turn() {
    let mut s = session().await;
    s.cmd(SessionCommand::Rollback {
        turns: 2,
        before_turn_id: None,
    })
    .await;
    let list = s.f.expect("thread/turns/list").await;
    assert_eq!(
        list["params"],
        json!({"threadId": "th1", "limit": 2, "sortDirection": "desc", "itemsView": "notLoaded"})
    );
    s.f.reply(
        &list,
        json!({"data": [{"id": "t3", "items": []}, {"id": "t2", "items": []}], "nextCursor": null}),
    )
    .await;
    let revert = s.f.expect("thread/revert").await;
    assert_eq!(
        revert["params"],
        json!({"threadId": "th1", "beforeTurnId": "t2"})
    );
    s.f.reply(&revert, json!({})).await;
    s.no_event(200).await;
}

#[tokio::test]
async fn rollback_by_turn_id_reverts_without_counting() {
    let mut s = session().await;
    s.cmd(SessionCommand::Rollback {
        turns: 2,
        before_turn_id: Some("t2".into()),
    })
    .await;
    let revert = s.f.expect("thread/revert").await;
    assert_eq!(
        revert["params"],
        json!({"threadId": "th1", "beforeTurnId": "t2"})
    );
    s.f.reply(&revert, json!({"thread": {"id": "th1"}})).await;
    s.no_event(200).await;
}

#[tokio::test]
async fn rollback_of_an_unloaded_thread_resumes_it_first() {
    let mut s = session().await;
    // Codex unloaded the idle thread.
    s.f.note("thread/closed", json!({"threadId": "th1"})).await;
    s.f.quiet(100).await;
    s.cmd(SessionCommand::Rollback {
        turns: 1,
        before_turn_id: Some("t9".into()),
    })
    .await;
    let resume = s.f.expect("thread/resume").await;
    assert_eq!(resume["params"]["threadId"], json!("th1"));
    s.f.reply(
        &resume,
        json!({"thread": {"id": "th1"}, "model": "gpt-5.5"}),
    )
    .await;
    let revert = s.f.expect("thread/revert").await;
    assert_eq!(revert["params"]["beforeTurnId"], json!("t9"));
    s.f.reply(&revert, json!({"thread": {"id": "th1"}})).await;
}

#[tokio::test]
async fn a_turn_completed_before_its_reply_still_reports_its_id() {
    let mut s = session().await;
    s.cmd(SessionCommand::SendTurn(turn(
        "hi",
        RuntimeMode::ApprovalRequired,
    )))
    .await;
    let req = s.f.expect("turn/start").await;
    // Codex started the turn and finished it before its reply reached us.
    s.complete("u7", "completed").await;
    s.f.reply(
        &req,
        json!({"turn": {"id": "u7", "status": "completed", "items": []}}),
    )
    .await;
    assert_eq!(
        s.next().await,
        AdapterEvent::TurnStarted {
            native_turn_id: Some("u7".into())
        }
    );
}

#[tokio::test]
async fn queued_turns_wait_for_an_in_flight_rollback() {
    let mut s = session().await;
    s.cmd(SessionCommand::Rollback {
        turns: 1,
        before_turn_id: None,
    })
    .await;
    let list = s.f.expect("thread/turns/list").await;
    s.cmd(SessionCommand::SendTurn(turn(
        "after",
        RuntimeMode::ApprovalRequired,
    )))
    .await;
    s.f.reply(
        &list,
        json!({"data": [{"id": "t1", "items": []}], "nextCursor": null}),
    )
    .await;
    let revert = s.f.expect("thread/revert").await;
    assert_eq!(revert["params"]["beforeTurnId"], json!("t1"));
    s.f.reply(&revert, json!({})).await;
    let start = s.f.expect("turn/start").await;
    assert_eq!(start["params"]["input"][0]["text"], json!("after"));
}

#[tokio::test]
async fn rollback_past_the_first_turn_warns_and_reverts_nothing() {
    let mut s = session().await;
    s.cmd(SessionCommand::Rollback {
        turns: 3,
        before_turn_id: None,
    })
    .await;
    let list = s.f.expect("thread/turns/list").await;
    s.f.reply(
        &list,
        json!({"data": [{"id": "t1", "items": []}], "nextCursor": null}),
    )
    .await;
    match s.ev().await {
        AdapterEvent::Notice { message, .. } => {
            assert!(message.contains("not rolled back"), "{message}")
        }
        e => panic!("expected a notice, got {e:?}"),
    }
}

#[tokio::test]
async fn interrupt_targets_the_native_turn() {
    let mut s = session().await;
    s.start_turn("u1", RuntimeMode::ApprovalRequired).await;
    s.cmd(SessionCommand::Interrupt {
        cancel_queued: true,
    })
    .await;
    let int = s.f.expect("turn/interrupt").await;
    assert_eq!(int["params"], json!({"threadId": "th1", "turnId": "u1"}));
    s.f.reply(&int, json!({})).await;
    s.complete("u1", "interrupted").await;
    assert_eq!(
        s.next().await,
        AdapterEvent::TurnCompleted {
            outcome: TurnOutcome::Interrupted
        }
    );
    tokio::time::sleep(Duration::from_millis(400)).await;
    assert!(
        !s.server.is_retired(),
        "a completed interrupt keeps the server"
    );
}

#[tokio::test]
async fn interrupt_before_the_turn_id_is_sent_once_it_arrives() {
    let mut s = session().await;
    s.cmd(SessionCommand::SendTurn(turn(
        "go",
        RuntimeMode::ApprovalRequired,
    )))
    .await;
    let req = s.f.expect("turn/start").await;
    s.cmd(SessionCommand::Interrupt {
        cancel_queued: false,
    })
    .await;
    s.f.quiet(100).await;
    s.f.reply(
        &req,
        json!({"turn": {"id": "u9", "status": "inProgress", "items": []}}),
    )
    .await;
    let int = s.f.expect("turn/interrupt").await;
    assert_eq!(int["params"]["turnId"], json!("u9"));
}

/// R3 §2.7: an interrupt whose turn never completes retires the app-server.
#[tokio::test]
async fn stuck_interrupt_retires_the_server() {
    let mut s = session().await;
    s.start_turn("u1", RuntimeMode::ApprovalRequired).await;
    s.cmd(SessionCommand::Interrupt {
        cancel_queued: false,
    })
    .await;
    let int = s.f.expect("turn/interrupt").await;
    s.f.reply(&int, json!({})).await;
    match s.next().await {
        AdapterEvent::Error { message, .. } => assert!(message.contains("restarting")),
        e => panic!("{e:?}"),
    }
    assert_eq!(
        s.next().await,
        AdapterEvent::TurnCompleted {
            outcome: TurnOutcome::Interrupted
        }
    );
    assert!(s.server.is_retired());
    assert!(s.f.ctl.signals.lock().contains(&Signal::Kill));
}

/// A force timer armed by an earlier turn's interrupt must not retire the server
/// when it fires during a later turn that was interrupted more recently.
#[tokio::test]
async fn stale_force_timer_does_not_retire_the_server() {
    let so = SessionOptions {
        force_after: Duration::from_millis(600),
        ..sopts()
    };
    let mut s = session_with(init(None), so).await;
    s.start_turn("u1", RuntimeMode::ApprovalRequired).await;
    s.cmd(SessionCommand::Interrupt {
        cancel_queued: false,
    })
    .await;
    let int = s.f.expect("turn/interrupt").await;
    s.f.reply(&int, json!({})).await;
    s.complete("u1", "interrupted").await;
    assert_eq!(
        s.next().await,
        AdapterEvent::TurnCompleted {
            outcome: TurnOutcome::Interrupted
        }
    );
    // Second turn, interrupted shortly before turn 1's force deadline.
    s.start_turn("u2", RuntimeMode::ApprovalRequired).await;
    tokio::time::sleep(Duration::from_millis(350)).await;
    s.cmd(SessionCommand::Interrupt {
        cancel_queued: false,
    })
    .await;
    let int = s.f.expect("turn/interrupt").await;
    s.f.reply(&int, json!({})).await;
    // Turn 1's timer fires about 250 ms from now; turn 2's about 600 ms from now.
    s.no_event(400).await;
    assert!(
        !s.server.is_retired(),
        "turn 1's stale timer retired the server"
    );
    // Turn 2's own timer still retires a genuinely stuck interrupt.
    match s.next().await {
        AdapterEvent::Error { message, .. } => assert!(message.contains("restarting")),
        e => panic!("{e:?}"),
    }
    assert!(s.server.is_retired());
}

#[tokio::test]
async fn queued_turns_run_in_order_and_interrupt_can_drop_them() {
    let mut s = session().await;
    s.start_turn("u1", RuntimeMode::ApprovalRequired).await;
    s.cmd(SessionCommand::SendTurn(turn(
        "second",
        RuntimeMode::ApprovalRequired,
    )))
    .await;
    s.f.quiet(100).await;
    s.complete("u1", "completed").await;
    let req = s.f.expect("turn/start").await;
    assert_eq!(req["params"]["input"][0]["text"], json!("second"));
    s.f.reply(
        &req,
        json!({"turn": {"id": "u2", "status": "inProgress", "items": []}}),
    )
    .await;
    s.cmd(SessionCommand::SendTurn(turn(
        "third",
        RuntimeMode::ApprovalRequired,
    )))
    .await;
    s.cmd(SessionCommand::Interrupt {
        cancel_queued: true,
    })
    .await;
    s.f.expect("turn/interrupt").await;
    s.complete("u2", "interrupted").await;
    s.f.quiet(150).await;
}

// ---- items, usage, sub-agents, exits ----------------------------------------------------------

#[tokio::test]
async fn items_map_to_kinds_with_metadata() {
    let mut s = session().await;
    s.start_turn("u1", RuntimeMode::ApprovalRequired).await;
    s.f.note(
        "item/started",
        json!({"threadId": "th1", "turnId": "u1", "item": {
        "type": "userMessage", "id": "u", "content": []}}),
    )
    .await;
    s.f.note(
        "item/started",
        json!({"threadId": "th1", "turnId": "u1", "item": {
        "type": "commandExecution", "id": "c1", "command": "ls", "cwd": "/work",
        "commandActions": [], "status": "inProgress"}}),
    )
    .await;
    s.f.note(
        "item/commandExecution/outputDelta",
        json!({"threadId": "th1", "turnId": "u1",
        "itemId": "c1", "delta": "a\n"}),
    )
    .await;
    s.f.note(
        "item/completed",
        json!({"threadId": "th1", "turnId": "u1", "item": {
        "type": "commandExecution", "id": "c1", "command": "ls", "cwd": "/work",
        "commandActions": [], "status": "failed", "exitCode": 2, "aggregatedOutput": "a\n"}}),
    )
    .await;
    s.f.note("item/started", json!({"threadId": "th1", "turnId": "u1", "item": {
        "type": "mcpToolCall", "id": "t1", "server": "linear", "tool": "list", "arguments": {"q": 1},
        "status": "inProgress"}}))
    .await;
    s.f.note("item/completed", json!({"threadId": "th1", "turnId": "u1", "item": {
        "type": "mcpToolCall", "id": "t1", "server": "linear", "tool": "list", "arguments": {"q": 1},
        "status": "completed", "result": {"content": [{"type": "text", "text": "3 issues"}]}}}))
    .await;
    s.f.note(
        "item/started",
        json!({"threadId": "th1", "turnId": "u1", "item": {
        "type": "teleport", "id": "z1"}}),
    )
    .await;
    s.f.note(
        "turn/plan/updated",
        json!({"threadId": "th1", "turnId": "u1", "plan": [
        {"step": "read", "status": "completed"}, {"step": "write", "status": "inProgress"}]}),
    )
    .await;
    match s.next().await {
        AdapterEvent::ItemStarted {
            key, kind, meta, ..
        } => {
            assert_eq!(key, NativeKey("c1".into()));
            assert_eq!(kind, ItemKind::Command);
            assert_eq!(meta.title.as_deref(), Some("ls"));
        }
        e => panic!("user messages are not items: {e:?}"),
    }
    assert!(matches!(s.next().await, AdapterEvent::TextDelta { .. }));
    match s.next().await {
        AdapterEvent::ItemUpdated { meta, .. } => assert_eq!(meta.exit_code, Some(2)),
        e => panic!("{e:?}"),
    }
    match s.next().await {
        AdapterEvent::ItemCompleted {
            status, final_text, ..
        } => {
            assert_eq!(status, ItemStatus::Failed);
            assert_eq!(final_text.as_deref(), Some("a\n"));
        }
        e => panic!("{e:?}"),
    }
    match s.next().await {
        AdapterEvent::ItemStarted { kind, meta, .. } => {
            assert_eq!(kind, ItemKind::McpToolCall);
            assert_eq!(meta.mcp_server.as_deref(), Some("linear"));
            assert_eq!(meta.input, Some(json!({"q": 1})));
        }
        e => panic!("{e:?}"),
    }
    match s.next().await {
        AdapterEvent::ItemCompleted { final_text, .. } => {
            assert_eq!(final_text.as_deref(), Some("3 issues"))
        }
        e => panic!("{e:?}"),
    }
    // Unknown item types still show, as tool calls, with the raw JSON kept.
    match s.next().await {
        AdapterEvent::ItemStarted {
            kind, meta, raw, ..
        } => {
            assert_eq!(kind, ItemKind::ToolCall);
            assert_eq!(meta.tool_name.as_deref(), Some("teleport"));
            assert!(raw.is_some());
        }
        e => panic!("{e:?}"),
    }
    match s.next().await {
        AdapterEvent::ItemStarted { kind, key, .. } => {
            assert_eq!(kind, ItemKind::Plan);
            assert_eq!(key, NativeKey("plan:u1".into()));
        }
        e => panic!("{e:?}"),
    }
    match s.next().await {
        AdapterEvent::ItemUpdated { meta, .. } => {
            assert_eq!(meta.title.as_deref(), Some("[x] read\n[~] write"))
        }
        e => panic!("{e:?}"),
    }
    // Turn end settles the open unknown item and the plan.
    s.complete("u1", "completed").await;
    let mut settled = Vec::new();
    loop {
        match s.next().await {
            AdapterEvent::ItemCompleted { key, .. } => settled.push(key.0),
            AdapterEvent::TurnCompleted { .. } => break,
            e => panic!("{e:?}"),
        }
    }
    assert_eq!(settled, ["z1", "plan:u1"]);
}

#[tokio::test]
async fn sub_agent_threads_route_to_their_parent_item() {
    let mut s = session().await;
    s.start_turn("u1", RuntimeMode::ApprovalRequired).await;
    s.f.note(
        "item/started",
        json!({"threadId": "th1", "turnId": "u1", "item": {
        "type": "collabAgentToolCall", "id": "spawn1", "tool": "spawnAgent", "status": "inProgress",
        "senderThreadId": "th1", "receiverThreadIds": [], "agentsStates": {}, "prompt": "look"}}),
    )
    .await;
    s.f.note(
        "thread/started",
        json!({"thread": {"id": "child1", "parentThreadId": "th1"}}),
    )
    .await;
    s.f.note(
        "item/completed",
        json!({"threadId": "th1", "turnId": "u1", "item": {
        "type": "collabAgentToolCall", "id": "spawn1", "tool": "spawnAgent", "status": "completed",
        "senderThreadId": "th1", "receiverThreadIds": ["child1"], "agentsStates": {}}}),
    )
    .await;
    s.f.note(
        "turn/started",
        json!({"threadId": "child1", "turn": {"id": "cu1", "status": "inProgress", "items": []}}),
    )
    .await;
    s.f.note(
        "item/started",
        json!({"threadId": "child1", "turnId": "cu1", "item": {
        "type": "agentMessage", "id": "m1", "text": ""}}),
    )
    .await;
    s.f.note(
        "item/agentMessage/delta",
        json!({"threadId": "child1", "turnId": "cu1", "itemId": "m1", "delta": "child says"}),
    )
    .await;
    s.f.note(
        "turn/completed",
        json!({"threadId": "child1", "turn": {"id": "cu1", "status": "completed", "items": []}}),
    )
    .await;
    assert!(matches!(
        s.next().await,
        AdapterEvent::ItemStarted {
            kind: ItemKind::Subagent,
            ..
        }
    ));
    assert!(matches!(s.next().await, AdapterEvent::ItemCompleted { .. }));
    match s.next().await {
        AdapterEvent::ItemStarted { key, parent, .. } => {
            assert_eq!(key, NativeKey("child1/m1".into()));
            assert_eq!(parent, Some(NativeKey("spawn1".into())));
        }
        e => panic!("{e:?}"),
    }
    assert!(matches!(s.next().await, AdapterEvent::TextDelta { .. }));
    // The child's turn does not end the parent's.
    s.no_event(150).await;
}

#[tokio::test]
async fn usage_rate_limits_and_quota_failures() {
    let mut s = session().await;
    s.start_turn("u1", RuntimeMode::ApprovalRequired).await;
    s.f.note("thread/tokenUsage/updated", json!({"threadId": "th1", "turnId": "u1", "tokenUsage": {
        "total": {"inputTokens": 10, "cachedInputTokens": 4, "outputTokens": 2, "reasoningOutputTokens": 1, "totalTokens": 12},
        "last": {"inputTokens": 10, "cachedInputTokens": 4, "outputTokens": 2, "reasoningOutputTokens": 1, "totalTokens": 12},
        "modelContextWindow": 1000}}))
    .await;
    match s.next().await {
        AdapterEvent::Usage { usage } => {
            assert_eq!((usage.input, usage.context_used), (10, Some(12)))
        }
        e => panic!("{e:?}"),
    }
    s.f.note(
        "account/rateLimits/updated",
        json!({"rateLimits": {"limitId": "codex",
        "primary": {"usedPercent": 100, "windowDurationMins": 300, "resetsAt": 1_900_000_000}}}),
    )
    .await;
    match s.ev().await {
        AdapterEvent::RateLimits { windows } => {
            assert_eq!(windows[0].label, "5h");
            assert_eq!(windows[0].used_percent, 100);
        }
        e => panic!("{e:?}"),
    }
    s.f.note("turn/completed", json!({"threadId": "th1", "turn": {"id": "u1", "status": "failed",
        "items": [], "error": {"message": "You've hit your usage limit", "codexErrorInfo": "usageLimitExceeded"}}}))
    .await;
    assert_eq!(
        s.next().await,
        AdapterEvent::TurnCompleted {
            outcome: TurnOutcome::UsageLimit {
                reset_ms: Some(1_900_000_000_000)
            }
        }
    );
}

#[tokio::test]
async fn server_exit_fails_the_open_turn_and_ends_the_session() {
    let mut s = session().await;
    s.start_turn("u1", RuntimeMode::ApprovalRequired).await;
    let _ = s.f.exit.send(Some(ExitInfo {
        code: Some(3),
        signal: None,
    }));
    drop(std::mem::replace(&mut s.f.out, tokio::io::duplex(8).0));
    match s.next().await {
        AdapterEvent::TurnCompleted {
            outcome: TurnOutcome::Failed { message },
        } => assert!(message.contains("exit code 3")),
        e => panic!("{e:?}"),
    }
    assert!(matches!(s.next().await, AdapterEvent::Error { .. }));
    assert_eq!(
        s.next().await,
        AdapterEvent::Exited {
            code: Some(3),
            signal: None
        }
    );
}

#[tokio::test]
async fn close_unsubscribes_and_exits() {
    let mut s = session().await;
    s.cmd(SessionCommand::Close).await;
    let un = s.f.expect("thread/unsubscribe").await;
    assert_eq!(un["params"], json!({"threadId": "th1"}));
    s.f.reply(&un, json!({"status": "unsubscribed"})).await;
    assert_eq!(
        s.next().await,
        AdapterEvent::Exited {
            code: Some(0),
            signal: None
        }
    );
    assert_eq!(s.server.session_count(), 0);
}

#[tokio::test]
async fn turn_start_errors_complete_the_turn() {
    let mut s = session().await;
    s.cmd(SessionCommand::SendTurn(turn(
        "hi",
        RuntimeMode::ApprovalRequired,
    )))
    .await;
    let req = s.f.expect("turn/start").await;
    s.f.reply_err(&req, -32603, "model not found").await;
    // Codex refused the turn, so its thread holds none: no TurnStarted (a revert would
    // otherwise count a turn that does not exist).
    match s.next().await {
        AdapterEvent::TurnCompleted {
            outcome: TurnOutcome::Failed { message },
        } => assert!(message.contains("model not found")),
        e => panic!("{e:?}"),
    }
}

#[test]
fn account_parsing() {
    let s = parse_account(
        &json!({"account": {"type": "chatgpt", "email": "a@b.c", "planType": "plus"}, "requiresOpenaiAuth": true}),
    );
    assert_eq!(s.state, tandem_proto::AuthState::SignedIn);
    assert_eq!(s.identity.as_deref(), Some("a@b.c"));
    let s = parse_account(&json!({"account": {"type": "apiKey"}, "requiresOpenaiAuth": true}));
    assert_eq!(s.identity.as_deref(), Some("apiKey"));
    let s = parse_account(&json!({"account": null, "requiresOpenaiAuth": true}));
    assert_eq!(s.state, tandem_proto::AuthState::SignedOut);
}

/// Title sessions start ephemeral threads, which Codex never writes to disk.
#[tokio::test]
async fn ephemeral_sessions_start_ephemeral_threads() {
    let (srv, mut f) = server().await;
    let (h, end) = SessionHandle::pair(codex_caps());
    let i = SessionInit {
        ephemeral: true,
        ..init(None)
    };
    tokio::spawn(session::run(srv, end, i, sopts()));
    let _skills = f.expect("skills/list").await;
    let start = f.expect("thread/start").await;
    assert_eq!(start["params"]["ephemeral"], json!(true));
    drop(h);
    // A normal session leaves the field out.
    let (srv, mut f) = server().await;
    let (_h, end) = SessionHandle::pair(codex_caps());
    tokio::spawn(session::run(srv, end, init(None), sopts()));
    let _skills = f.expect("skills/list").await;
    let start = f.expect("thread/start").await;
    assert!(start["params"].get("ephemeral").is_none());
}

mod harness_level {
    use std::path::{Path, PathBuf};
    use std::sync::Arc;
    use std::time::Duration;

    use tandem_proto::{AccountId, AccountInfo, HarnessKind, HarnessRef};

    use crate::harness::claude::Launcher;
    use crate::harness::codex::{CodexConfig, CodexHarness, ServerKey};
    use crate::harness::orphan::tests::shim_binary;
    use crate::harness::{AccountEnv, AccountHome, HarnessError};

    fn account(n: u8) -> AccountInfo {
        AccountInfo {
            account_id: AccountId::from_parts(1, [n; 10]),
            ..crate::actor::task::default_account(&HarnessRef {
                kind: HarnessKind::Codex,
                agent: None,
            })
        }
    }

    async fn sleeping_shim(socket: &Path) {
        let child = jsonl_rpc::ChildSpec {
            program: "sleep".into(),
            args: vec!["300".into()],
            env: vec![],
            cwd: None,
            parent_death_signal: None,
            fd_files: Vec::new(),
        };
        let mut launch = tandem_shim::ShimLaunch::new(shim_binary(), socket, child);
        launch.systemd_scope = false;
        launch.start().await.unwrap();
    }

    async fn live(socket: &Path) -> bool {
        tokio::net::UnixStream::connect(socket).await.is_ok()
    }

    fn fake_codex(dir: &Path, version: &str, mtime_secs: u64) -> PathBuf {
        use std::os::unix::fs::PermissionsExt;
        let bin = dir.join("codex");
        std::fs::write(&bin, format!("#!/bin/sh\necho 'codex-cli {version}'\n")).unwrap();
        std::fs::set_permissions(&bin, std::fs::Permissions::from_mode(0o755)).unwrap();
        let t = std::time::UNIX_EPOCH + Duration::from_secs(mtime_secs);
        std::fs::File::options()
            .write(true)
            .open(&bin)
            .unwrap()
            .set_modified(t)
            .unwrap();
        bin
    }

    /// An upgraded binary (new mtime) is re-read; the same binary is not run again.
    #[tokio::test]
    async fn the_version_follows_the_installed_binary() {
        let dir = tempfile::tempdir().unwrap();
        let mut config = CodexConfig::new(dir.path().join("run"));
        config.binary = fake_codex(dir.path(), "0.173.0", 1_000);
        let h = CodexHarness::new(config);
        assert_eq!(h.version().await.unwrap().to_string(), "0.173.0");
        // Same mtime: the cached answer, even if the file's text changed.
        fake_codex(dir.path(), "0.174.0", 1_000);
        assert_eq!(h.version().await.unwrap().to_string(), "0.173.0");
        fake_codex(dir.path(), "0.180.0", 2_000);
        assert_eq!(h.version().await.unwrap().to_string(), "0.180.0");
        // A downgrade below the floor is refused once seen.
        fake_codex(dir.path(), "0.100.0", 3_000);
        assert!(h.version().await.is_err());
    }

    /// Shims of a previous daemon: the resolved login's is kept (even with no pre-warm), an
    /// account whose login did not resolve keeps its own, and one no account matches is retired.
    #[tokio::test]
    async fn the_stale_shim_sweep_keeps_every_current_login() {
        let dir = tempfile::tempdir().unwrap();
        let run = dir.path().join("run");
        let shims = run.join("shims");
        std::fs::create_dir_all(&shims).unwrap();
        let (a, b, gone) = (account(1), account(2), account(3));
        let a_id = a.account_id;
        let mut config = CodexConfig::new(&run);
        config.launcher = Launcher::Shim {
            binary: shim_binary(),
            systemd_scope: false,
            orphan_timeout: Duration::from_secs(60),
        };
        config.accounts = Arc::new(move |info: &AccountInfo| {
            let id = info.account_id;
            Box::pin(async move {
                if id == a_id {
                    Ok(AccountEnv {
                        account_id: id,
                        home: AccountHome::Shadow("/a".into()),
                        env: vec![],
                    })
                } else {
                    Err(HarnessError::Unavailable("lease refused".into()))
                }
            })
        });
        let h = CodexHarness::new(config);
        let a_socket = ServerKey {
            account: a.account_id,
            home: AccountHome::Shadow("/a".into()),
            env: vec![],
        }
        .socket(&shims);
        let b_socket: PathBuf = shims.join(format!("codex-{}-0000abcd.sock", b.account_id));
        let gone_socket: PathBuf = shims.join(format!("codex-{}-0000abcd.sock", gone.account_id));
        for s in [&a_socket, &b_socket, &gone_socket] {
            sleeping_shim(s).await;
        }
        h.retire_stale_shims(&[a, b]).await;
        assert!(!live(&gone_socket).await, "no account matches it");
        assert!(live(&a_socket).await, "the resolved login's server stays");
        assert!(
            live(&b_socket).await,
            "an unresolved account's server stays"
        );
        for s in [&a_socket, &b_socket] {
            crate::harness::orphan::free_shim_socket(s, false)
                .await
                .unwrap();
        }
    }
}

// ---- M5 turn caps -------------------------------------------------------------------------

impl S {
    /// Like `start_turn`, for a turn capped by `cap` (a non-owner's or a tainted turn).
    async fn start_capped(&mut self, id: &str, mode: RuntimeMode, cap: tandem_proto::TurnCap) {
        let mut t = turn("hi", mode);
        t.turn_cap = Some(cap);
        self.cmd(SessionCommand::SendTurn(t)).await;
        let req = self.f.expect("turn/start").await;
        assert_eq!(req["params"]["approvalPolicy"], json!("untrusted"));
        self.f
            .reply(
                &req,
                json!({"turn": {"id": id, "status": "inProgress", "items": []}}),
            )
            .await;
        assert_eq!(
            self.next().await,
            AdapterEvent::TurnStarted {
                native_turn_id: Some(id.into())
            }
        );
    }

    async fn file_change(&mut self, item: &str, path: &str, move_path: Option<&str>) {
        let kind = match move_path {
            Some(m) => json!({"type": "update", "move_path": m}),
            None => json!({"type": "add"}),
        };
        self.f
            .note(
                "item/started",
                json!({"threadId": "th1", "turnId": "u1", "item": {
                "type": "fileChange", "id": item, "status": "inProgress",
                "changes": [{"path": path, "kind": kind, "diff": "+x"}]}}),
            )
            .await;
        assert!(matches!(
            self.next().await,
            AdapterEvent::ItemStarted {
                kind: ItemKind::FileChange,
                ..
            }
        ));
    }
}

/// A capped turn's patch is judged by the paths of its fileChange item: inside the worktree
/// it is auto-accepted (edits), outside (or a move out, or unknown paths) it is asked.
#[tokio::test]
async fn capped_codex_patches_outside_the_worktree_are_not_auto_accepted() {
    let mut s = session().await;
    s.start_capped(
        "u1",
        RuntimeMode::FullAccess,
        tandem_proto::TurnCap::NON_OWNER_DEFAULT,
    )
    .await;
    // Inside: accepted without a card.
    s.file_change("f1", "/work/src/a.rs", None).await;
    s.f.send(
        json!({"id": 60, "method": "item/fileChange/requestApproval", "params": {
        "threadId": "th1", "turnId": "u1", "itemId": "f1", "startedAtMs": 1}}),
    )
    .await;
    let r = s.f.recv().await;
    assert_eq!(
        (r["id"].clone(), r["result"].clone()),
        (json!(60), json!({"decision": "accept"}))
    );
    // Outside (~/.bashrc-style target): asked, not accepted.
    for (id, item, path, moved) in [
        (61, "f2", "/tmp/x", None),
        (62, "f3", "/work/a.rs", Some("/home/u/.bashrc")),
    ] {
        s.file_change(item, path, moved).await;
        s.f.send(
            json!({"id": id, "method": "item/fileChange/requestApproval", "params": {
            "threadId": "th1", "turnId": "u1", "itemId": item, "startedAtMs": 1}}),
        )
        .await;
        match s.next().await {
            AdapterEvent::RequestOpened { kind, .. } => assert_eq!(kind, RequestKind::FileChange),
            e => panic!("patch to {path} {moved:?} was not asked: {e:?}"),
        }
    }
    // No item known for the patch: asked too.
    s.f.send(
        json!({"id": 63, "method": "item/fileChange/requestApproval", "params": {
        "threadId": "th1", "turnId": "u1", "itemId": "nope", "startedAtMs": 1}}),
    )
    .await;
    assert!(matches!(
        s.next().await,
        AdapterEvent::RequestOpened {
            kind: RequestKind::FileChange,
            ..
        }
    ));
}

/// Deny caps decline at once (with a notice); ask caps open a card even at full access;
/// allow caps accept.
#[tokio::test]
async fn capped_codex_exec_and_network_follow_the_cap() {
    use tandem_proto::{CapLevel, TurnCap};
    let mut s = session().await;
    let cap = TurnCap {
        mode: RuntimeMode::FullAccess,
        exec: CapLevel::Deny,
        network: CapLevel::Ask,
        writes_outside_worktree: CapLevel::Deny,
    };
    s.start_capped("u1", RuntimeMode::FullAccess, cap).await;
    s.f.send(json!({"id": 70, "method": "item/commandExecution/requestApproval", "params": {
        "threadId": "th1", "turnId": "u1", "itemId": "c1", "startedAtMs": 1, "command": "rm -rf ~"}}))
    .await;
    let r = s.f.recv().await;
    assert_eq!(
        (r["id"].clone(), r["result"].clone()),
        (json!(70), json!({"decision": "decline"}))
    );
    match s.ev().await {
        AdapterEvent::Notice { message, .. } => {
            assert!(
                message.starts_with(crate::trust::cap::DENIED_NOTICE),
                "{message}"
            )
        }
        e => panic!("{e:?}"),
    }
    s.f.send(
        json!({"id": 71, "method": "item/commandExecution/requestApproval", "params": {
        "threadId": "th1", "turnId": "u1", "itemId": "c2", "startedAtMs": 1, "command": "curl x",
        "networkApprovalContext": {"host": "example.com"}}}),
    )
    .await;
    assert!(matches!(
        s.next().await,
        AdapterEvent::RequestOpened {
            kind: RequestKind::Command,
            ..
        }
    ));
    // Outside write under deny: declined.
    s.file_change("f1", "/etc/passwd", None).await;
    s.f.send(
        json!({"id": 72, "method": "item/fileChange/requestApproval", "params": {
        "threadId": "th1", "turnId": "u1", "itemId": "f1", "startedAtMs": 1}}),
    )
    .await;
    let r = s.f.recv().await;
    assert_eq!(
        (r["id"].clone(), r["result"].clone()),
        (json!(72), json!({"decision": "decline"}))
    );
}
