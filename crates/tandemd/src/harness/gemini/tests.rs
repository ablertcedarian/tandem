//! The Gemini harness: a thread on `agy acp` (in-memory agent), and the auth/model probe
//! against a scripted `agy`.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use jsonl_rpc::process::{ExitInfo, ExitWatch, ProcessControl};
use jsonl_rpc::{ChildIo, Signal, StderrTail};
use parking_lot::Mutex;
use serde_json::{Value, json};
use tandem_proto::{
    AccountInfo, AccountKind, AuthState, Author, AuthorKind, InteractionMode, PrincipalId,
    RuntimeMode, ThreadId,
};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader, DuplexStream};
use tokio::sync::{mpsc, watch};

use super::*;
use crate::harness::acp::quirks;
use crate::harness::acp::session::SessionOptions;
use crate::harness::{
    AccountEnv, AccountHome, AdapterEvent, SandboxProfile, SessionCommand, SessionSpec,
    TurnOutcome, TurnSpec,
};
use crate::pty::PtyManager;

#[derive(Debug, Default)]
struct Ctl;

impl ProcessControl for Ctl {
    fn signal(&self, _sig: Signal) -> std::io::Result<bool> {
        Ok(true)
    }
    fn close_stdin(&self) {}
    fn pid(&self) -> Option<u32> {
        None
    }
}

/// The agent's end of an in-memory `agy acp`.
struct Agent {
    lines: mpsc::UnboundedReceiver<Value>,
    out: DuplexStream,
    _exit: watch::Sender<Option<ExitInfo>>,
}

impl Agent {
    async fn expect(&mut self, method: &str) -> Value {
        let v = tokio::time::timeout(Duration::from_secs(5), self.lines.recv())
            .await
            .expect("driver wrote nothing for 5 s")
            .expect("driver closed stdin");
        assert_eq!(v["method"], json!(method), "unexpected message {v}");
        v
    }

    async fn send(&mut self, mut v: Value) {
        v["jsonrpc"] = json!("2.0");
        let mut b = serde_json::to_vec(&v).unwrap();
        b.push(b'\n');
        self.out.write_all(&b).await.unwrap();
    }

    async fn reply(&mut self, req: &Value, result: Value) {
        self.send(json!({"id": req["id"], "result": result})).await;
    }

    async fn chunk(&mut self, text: &str) {
        self.send(
            json!({"method": "session/update", "params": {"sessionId": "g1",
            "update": {"sessionUpdate": "agent_message_chunk",
                       "content": {"type": "text", "text": text}}}}),
        )
        .await;
    }
}

fn agent_io() -> (ChildIo, Agent) {
    let (driver_out, out) = tokio::io::duplex(1 << 20);
    let (input, driver_in) = tokio::io::duplex(1 << 20);
    let (exit_tx, exit) = ExitWatch::channel();
    let (tx, lines) = mpsc::unbounded_channel();
    tokio::spawn(async move {
        let mut r = BufReader::new(input).lines();
        while let Ok(Some(line)) = r.next_line().await {
            if let Ok(v) = serde_json::from_str::<Value>(&line) {
                let _ = tx.send(v);
            }
        }
    });
    (
        ChildIo {
            stdout: Box::pin(driver_out),
            stdin: Box::pin(driver_in),
            stderr: StderrTail::default(),
            exit,
            control: Arc::new(Ctl),
            stdout_offset: 0,
        },
        Agent {
            lines,
            out,
            _exit: exit_tx,
        },
    )
}

fn account() -> AccountInfo {
    AccountInfo {
        account_id: crate::accounts::default_account_id(&harness_ref()),
        harness: harness_ref(),
        label: "default".into(),
        kind: AccountKind::Subscription,
        auth: AuthState::Unknown,
        identity: None,
        is_default: true,
    }
}

fn spec(cwd: &Path, model: Option<&str>) -> SessionSpec {
    SessionSpec {
        thread_id: ThreadId::from_parts(7, [0; 10]),
        account: AccountEnv {
            account_id: account().account_id,
            home: AccountHome::Default,
            env: vec![],
        },
        cwd: cwd.to_path_buf(),
        model: model.map(str::to_owned),
        effort: None,
        mode: RuntimeMode::ApprovalRequired,
        interaction: InteractionMode::Default,
        mcp: vec![],
        sandbox: SandboxProfile::default(),
        resume: None,
        fork_at: None,
    }
}

/// What `agy acp` answers `session/new` with on a Pro subscription (shape per the ACP
/// `configOptions` spec; display names from Antigravity's docs).
fn catalog() -> Value {
    json!({"sessionId": "g1",
        "modes": {"currentModeId": "default", "availableModes": [
            {"id": "default", "name": "Default"}, {"id": "accept-edits", "name": "Accept edits"},
            {"id": "auto", "name": "Auto"}, {"id": "plan", "name": "Plan"}]},
        "configOptions": [
            {"id": "model", "category": "model", "type": "select", "currentValue": "gemini-4-carbon",
             "options": [{"value": "gemini-4-neon", "name": "Gemini 4 Neon"},
                         {"value": "gemini-4-carbon", "name": "Gemini 4 Carbon"}]},
            {"id": "thought_level", "name": "Thinking Level", "category": "thought_level", "type": "select",
             "currentValue": "high",
             "options": [{"value": "low", "name": "Low"}, {"value": "medium", "name": "Medium"},
                         {"value": "high", "name": "High"}, {"value": "xhigh", "name": "Extra"}]}]})
}

fn harness_with(io: ChildIo) -> GeminiHarness {
    let slot = Arc::new(Mutex::new(Some(io)));
    let run = std::env::temp_dir().join("tandem-gemini-test");
    let mut config = GeminiConfig::new("agy".into(), Arc::new(PtyManager::default()), run);
    config.acp.session = SessionOptions {
        commands_wait: Duration::from_millis(50),
        ..SessionOptions::default()
    };
    config.acp.io_factory = Some(Arc::new(move |child| {
        assert_eq!(child.program, "agy");
        assert_eq!(child.args, vec![std::ffi::OsString::from("acp")]);
        slot.lock()
            .take()
            .ok_or_else(|| std::io::Error::other("once"))
    }));
    GeminiHarness::new(config)
}

async fn next(h: &mut SessionHandle) -> AdapterEvent {
    loop {
        let e = tokio::time::timeout(Duration::from_secs(5), h.next_event())
            .await
            .expect("no adapter event for 5 s")
            .expect("session ended");
        if !matches!(e, AdapterEvent::Notice { .. }) {
            return e;
        }
    }
}

/// Done for the harness: a thread on Gemini runs `agy acp`, selects Gemini 4 Neon from the
/// subscription's catalog, sends the prompt and streams the reply.
#[tokio::test]
async fn a_gemini_thread_picks_neon_and_streams_a_reply() {
    let work = tempfile::tempdir().unwrap();
    let (io, mut agent) = agent_io();
    let harness = harness_with(io);
    assert_eq!(
        harness.harness(),
        HarnessRef {
            kind: HarnessKind::Gemini,
            agent: None
        }
    );
    let mut thread = spec(work.path(), Some("gemini-4-neon"));
    thread.effort = Some(tandem_proto::Effort::Max);
    let mut h = harness.open(thread).await.unwrap();

    let init = agent.expect("initialize").await;
    assert_eq!(init["params"]["protocolVersion"], json!(1));
    agent
        .reply(
            &init,
            json!({"protocolVersion": 1,
                "agentInfo": {"name": "Antigravity ACP Server", "version": "1.3.0"},
                "agentCapabilities": {"loadSession": true},
                "authMethods": [{"id": "oauth-personal", "name": "Log in with Google"}]}),
        )
        .await;
    let new = agent.expect("session/new").await;
    assert_eq!(new["params"]["cwd"], json!(work.path()));
    agent.reply(&new, catalog()).await;
    // The thread asked for Neon; the account's default is Carbon.
    let set = agent.expect("session/set_config_option").await;
    assert_eq!(
        set["params"],
        json!({"sessionId": "g1", "configId": "model", "value": "gemini-4-neon"})
    );
    agent.reply(&set, json!({})).await;
    // Max is above agy's top level, so it gets "xhigh" ("Extra").
    let set = agent.expect("session/set_config_option").await;
    assert_eq!(
        set["params"],
        json!({"sessionId": "g1", "configId": "thought_level", "value": "xhigh"})
    );
    agent.reply(&set, json!({})).await;

    let mut started = None;
    while started.is_none() {
        if let AdapterEvent::SessionStarted {
            native_session_id,
            model,
            models,
            caps,
            ..
        } = next(&mut h).await
        {
            started = Some((native_session_id, model, models, caps));
        }
    }
    let (sid, model, models, caps) = started.unwrap();
    assert_eq!(sid, "g1");
    assert_eq!(model.as_deref(), Some("gemini-4-neon"));
    assert_eq!(models[0].label, "Gemini 4 Neon");
    assert!(caps.plan_mode, "agy advertises a plan mode");
    assert!(caps.effort, "agy advertises a thinking level");
    {
        use tandem_proto::Effort::*;
        assert_eq!(models[0].efforts, [Low, Medium, High, Xhigh]);
    }
    // A model change that carries an effort sets both.
    h.set_model("gemini-4-carbon".into(), Some(tandem_proto::Effort::Low))
        .await
        .unwrap();
    let set = agent.expect("session/set_config_option").await;
    assert_eq!(set["params"]["value"], json!("gemini-4-carbon"));
    agent.reply(&set, json!({})).await;
    let set = agent.expect("session/set_config_option").await;
    assert_eq!(
        set["params"],
        json!({"sessionId": "g1", "configId": "thought_level", "value": "low"})
    );
    agent.reply(&set, json!({})).await;

    h.send_turn(TurnSpec {
        text: "say hi".into(),
        attachments: vec![],
        author: Author {
            principal: PrincipalId::from_parts(1, [0; 10]),
            kind: AuthorKind::Human,
            name: None,
        },
        cap: RuntimeMode::ApprovalRequired,
        interaction: InteractionMode::Default,
        turn_cap: None,
    })
    .await
    .unwrap();
    let prompt = loop {
        let v = tokio::time::timeout(Duration::from_secs(5), agent.lines.recv())
            .await
            .unwrap()
            .unwrap();
        if v["method"] == "session/prompt" {
            break v;
        }
    };
    assert_eq!(
        prompt["params"]["prompt"],
        json!([{"type": "text", "text": "say hi"}])
    );
    agent.chunk("Hi ").await;
    agent.chunk("from Neon").await;
    agent
        .reply(&prompt, json!({"stopReason": "end_turn"}))
        .await;

    let mut text = String::new();
    loop {
        match next(&mut h).await {
            AdapterEvent::TextDelta { text: t, .. } => text.push_str(&t),
            AdapterEvent::TurnCompleted { outcome } => {
                assert_eq!(outcome, TurnOutcome::Completed);
                break;
            }
            _ => {}
        }
    }
    assert_eq!(text, "Hi from Neon");
    h.send_command(SessionCommand::Close).await.unwrap();
}

/// What agy answers since it lists one model per thinking level.
fn variant_catalog() -> Value {
    json!({"sessionId": "g1",
        "configOptions": [
            {"id": "model", "category": "model", "type": "select",
             "currentValue": "gemini-4-neon-high",
             "options": [{"value": "gemini-4-neon-low", "name": "Gemini Neon (Low)"},
                         {"value": "gemini-4-neon-high", "name": "Gemini Neon (High)"},
                         {"value": "gemini-4-carbon", "name": "Gemini Carbon"}]}],
        "models": {"currentModelId": "gemini-4-neon-high", "availableModels": []}})
}

/// Opens a thread that asks for `model` against [`variant_catalog`]; returns what the driver
/// asked the agent to set, the session's model and the warnings it raised.
async fn open_with_saved_model(model: &str) -> (Option<Value>, Option<String>, Vec<String>) {
    let work = tempfile::tempdir().unwrap();
    let (io, mut agent) = agent_io();
    let harness = harness_with(io);
    let mut h = harness.open(spec(work.path(), Some(model))).await.unwrap();
    let init = agent.expect("initialize").await;
    agent
        .reply(
            &init,
            json!({"protocolVersion": 1, "agentCapabilities": {"loadSession": true}}),
        )
        .await;
    let new = agent.expect("session/new").await;
    agent.reply(&new, variant_catalog()).await;
    let mut notices = Vec::new();
    let mut set = None;
    let started = loop {
        tokio::select! {
            v = agent.lines.recv() => {
                let v = v.expect("driver closed stdin");
                if v["method"] == "session/set_config_option" {
                    agent.reply(&v, json!({})).await;
                    set = Some(v["params"]["value"].clone());
                } else if v.get("id").is_some() && v.get("method").is_some() {
                    agent.reply(&v, json!({})).await;
                }
            }
            e = h.next_event() => match e.expect("session ended") {
                AdapterEvent::Notice { message, .. } => notices.push(message),
                AdapterEvent::SessionStarted { model, .. } => break model,
                _ => {}
            },
        }
    };
    h.send_command(SessionCommand::Close).await.unwrap();
    (set, started, notices)
}

/// A default saved as "Gemini Neon" (an id in an older agy catalog) used to be sent as is and
/// refused on every launch: "model change failed: Unknown model ID: Gemini Neon".
#[tokio::test]
async fn a_saved_model_name_resolves_against_the_catalog() {
    // The agent is already on a variant of that name: nothing to set, nothing to warn about.
    let (set, model, notices) = open_with_saved_model("Gemini Neon").await;
    assert_eq!(set, None);
    assert_eq!(model.as_deref(), Some("gemini-4-neon-high"));
    assert!(notices.is_empty(), "{notices:?}");
    // A label picks its id.
    let (set, model, notices) = open_with_saved_model("gemini carbon").await;
    assert_eq!(set, Some(json!("gemini-4-carbon")));
    assert_eq!(model.as_deref(), Some("gemini-4-carbon"));
    assert!(notices.is_empty(), "{notices:?}");
    // A model the agent does not offer is never asked for.
    let (set, model, notices) = open_with_saved_model("Gemini Argon").await;
    assert_eq!(set, None);
    assert_eq!(model.as_deref(), Some("gemini-4-neon-high"));
    assert_eq!(
        notices,
        ["this agent does not offer the model \"Gemini Argon\"; staying on Gemini Neon (High)"]
    );
}

#[test]
fn model_names_resolve_to_catalog_ids() {
    use crate::harness::acp::session::{resolve_model, session_models};
    let models = session_models(&variant_catalog()).models;
    let r = |want, current| resolve_model(want, &models, current);
    assert_eq!(
        r("gemini-4-neon-low", None).as_deref(),
        Some("gemini-4-neon-low")
    );
    assert_eq!(r("Gemini Carbon", None).as_deref(), Some("gemini-4-carbon"));
    assert_eq!(
        r("Gemini Neon", Some("gemini-4-neon-low")).as_deref(),
        Some("gemini-4-neon-low")
    );
    // Two variants and the agent is on neither: no guess.
    assert_eq!(r("Gemini Neon", Some("gemini-4-carbon")), None);
    assert_eq!(r("Gemini", None), None);
    assert_eq!(r("Gemini Néon", None), None);
}

#[test]
fn efforts_map_to_thinking_levels() {
    use crate::harness::acp::session::{efforts_of, thought_level};
    use tandem_proto::Effort::*;
    let agy: Vec<String> = ["low", "medium", "high", "xhigh"]
        .map(String::from)
        .to_vec();
    let t = |e| thought_level(e, &agy);
    assert_eq!(t(Minimal).as_deref(), Some("low"));
    assert_eq!(t(Low).as_deref(), Some("low"));
    assert_eq!(t(Medium).as_deref(), Some("medium"));
    assert_eq!(t(High).as_deref(), Some("high"));
    assert_eq!(t(Xhigh).as_deref(), Some("xhigh"));
    assert_eq!(t(Max).as_deref(), Some("xhigh"));
    assert_eq!(efforts_of(&agy), [Low, Medium, High, Xhigh]);
    // An agent with only two levels: the nearest lower one, never a higher one.
    let two: Vec<String> = ["Low", "High"].map(String::from).to_vec();
    assert_eq!(thought_level(Medium, &two).as_deref(), Some("Low"));
    assert_eq!(thought_level(Max, &two).as_deref(), Some("High"));
    assert_eq!(thought_level(Minimal, &["high".to_string()]), None);
    assert_eq!(efforts_of(&["extra".to_string()]), [Xhigh]);
}

#[test]
fn gemini_offers_effort_before_a_session() {
    assert!(gemini_caps().effort);
    assert!(gemini_caps().names().contains(&"effort"));
}

#[test]
fn antigravity_modes_map_to_tandem_modes() {
    let q = quirks::lookup(AGENT_ID);
    assert_eq!(q.ids, ["antigravity"]);
    assert_eq!(q.home_env, None, "agy has no config-dir variable");
    let avail: Vec<String> = ["", "accept-edits", "auto", "plan"]
        .map(String::from)
        .to_vec();
    let m = |mode, i| quirks::mode_id(q, mode, i, &avail);
    assert_eq!(
        m(RuntimeMode::ApprovalRequired, InteractionMode::Default).as_deref(),
        Some("")
    );
    assert_eq!(
        m(RuntimeMode::AutoAcceptEdits, InteractionMode::Default).as_deref(),
        Some("accept-edits")
    );
    assert_eq!(
        m(RuntimeMode::FullAccess, InteractionMode::Default).as_deref(),
        Some("auto")
    );
    assert_eq!(
        m(RuntimeMode::ApprovalRequired, InteractionMode::Plan).as_deref(),
        Some("plan")
    );
    // `agentInfo.name` finds the same entry.
    assert_eq!(
        quirks::lookup("Antigravity ACP Server").ids,
        ["antigravity"]
    );
}

// ---- probe against a scripted `agy` ---------------------------------------------------------

/// An `agy` that answers `acp` like the real one (one JSON line per request), counts its
/// runs in `<dir>/runs`, and logs `conversations ...` calls in `<dir>/forgot`.
fn fake_agy(dir: &Path, session_new: &str) -> PathBuf {
    use std::os::unix::fs::PermissionsExt;
    let bin = dir.join("agy");
    let runs = dir.join("runs");
    std::fs::write(
        &bin,
        format!(
            "#!/bin/sh\n\
             if [ \"$1\" = conversations ]; then echo \"$*\" >> '{forgot}'; exit 0; fi\n\
             [ \"$1\" = acp ] || exit 2\n\
             echo run >> '{runs}'\n\
             read -r line\n\
             echo '{{\"jsonrpc\":\"2.0\",\"method\":\"session/update\",\"params\":{{}}}}'\n\
             echo '{{\"jsonrpc\":\"2.0\",\"id\":1,\"result\":{{\"protocolVersion\":1,\"agentInfo\":{{\"name\":\"Antigravity ACP Server\"}}}}}}'\n\
             read -r line\n\
             echo '{session_new}'\n\
             read -r line\n",
            runs = runs.display(),
            forgot = dir.join("forgot").display()
        ),
    )
    .unwrap();
    std::fs::set_permissions(&bin, std::fs::Permissions::from_mode(0o755)).unwrap();
    bin
}

fn probing(dir: &Path, bin: PathBuf) -> GeminiHarness {
    let mut config = GeminiConfig::new(bin, Arc::new(PtyManager::default()), dir.join("run"));
    config.probe_timeout = Duration::from_secs(10);
    GeminiHarness::new(config)
}

fn runs(dir: &Path) -> usize {
    std::fs::read_to_string(dir.join("runs"))
        .map(|s| s.lines().count())
        .unwrap_or(0)
}

#[tokio::test]
async fn the_probe_reads_a_signed_in_catalog_once() {
    let dir = tempfile::tempdir().unwrap();
    let bin = fake_agy(
        dir.path(),
        r#"{"jsonrpc":"2.0","id":2,"result":{"sessionId":"p1","models":{"currentModelId":"gemini-4-neon","availableModels":[{"modelId":"gemini-4-neon","name":"Gemini 4 Neon"}]}}}"#,
    );
    let h = probing(dir.path(), bin);
    let status = h.auth_status(&account()).await.unwrap();
    assert_eq!(status.state, AuthState::SignedIn);
    let models = h.models(&account()).await.unwrap();
    assert_eq!(models[0].id, "gemini-4-neon");
    assert_eq!(models[0].label, "Gemini 4 Neon");
    assert_eq!(runs(dir.path()), 1, "model.list reuses the probe's catalog");
    // agy saves every session; the probe deletes its own.
    assert_eq!(
        std::fs::read_to_string(dir.path().join("forgot")).unwrap(),
        "conversations clean --yes p1\n"
    );
}

#[tokio::test]
async fn probes_asked_for_together_start_one_agy() {
    // Two agy refreshing one expired token at once corrupt agy's token file.
    let dir = tempfile::tempdir().unwrap();
    let bin = fake_agy(
        dir.path(),
        r#"{"jsonrpc":"2.0","id":2,"result":{"sessionId":"p1","models":{"currentModelId":"g","availableModels":[{"modelId":"g","name":"G"}]}}}"#,
    );
    let h = probing(dir.path(), bin);
    let acct = account();
    let (a, b, c) = tokio::join!(h.auth_status(&acct), h.auth_status(&acct), h.probe(&acct));
    assert_eq!(a.unwrap().state, AuthState::SignedIn);
    assert_eq!(b.unwrap().state, AuthState::SignedIn);
    assert_eq!(c.unwrap().status.state, AuthState::SignedIn);
    assert_eq!(runs(dir.path()), 1);
}

#[tokio::test]
async fn probes_from_different_callers_never_overlap() {
    use std::os::unix::fs::PermissionsExt;
    // The accounts service calls `probe::run` itself, past the harness's own lock.
    let dir = tempfile::tempdir().unwrap();
    let bin = dir.path().join("agy");
    let at = dir.path().display();
    std::fs::write(
        &bin,
        format!(
            "#!/bin/sh\n\
             [ \"$1\" = acp ] || exit 0\n\
             mkdir '{at}/busy' || echo overlap >> '{at}/overlaps'\n\
             echo run >> '{at}/runs'\n\
             read -r line\n\
             echo '{{\"jsonrpc\":\"2.0\",\"id\":1,\"result\":{{}}}}'\n\
             read -r line\n\
             sleep 0.3\n\
             echo '{{\"jsonrpc\":\"2.0\",\"id\":2,\"result\":{{\"sessionId\":\"p1\"}}}}'\n\
             read -r line\n\
             rmdir '{at}/busy'\n"
        ),
    )
    .unwrap();
    std::fs::set_permissions(&bin, std::fs::Permissions::from_mode(0o755)).unwrap();
    let env = [("PATH".to_owned(), "/usr/bin:/bin".to_owned())];
    let args = ["acp".to_owned()];
    let cwd = dir.path().join("probe");
    let one = || probe::run(&bin, &args, &env, &cwd, Duration::from_secs(10));
    let (a, b) = tokio::join!(one(), one());
    assert_eq!(a.unwrap().status.state, AuthState::SignedIn);
    assert_eq!(b.unwrap().status.state, AuthState::SignedIn);
    assert_eq!(runs(dir.path()), 2);
    assert!(!dir.path().join("overlaps").exists());
}

#[tokio::test]
async fn the_probe_reports_signed_out_and_offers_no_models() {
    let dir = tempfile::tempdir().unwrap();
    let bin = fake_agy(
        dir.path(),
        r#"{"jsonrpc":"2.0","id":2,"error":{"code":-32000,"message":"Authentication required"}}"#,
    );
    let h = probing(dir.path(), bin);
    assert_eq!(
        h.auth_status(&account()).await.unwrap().state,
        AuthState::SignedOut
    );
    assert!(h.models(&account()).await.unwrap().is_empty());
    assert_eq!(runs(dir.path()), 2, "nothing cached while signed out");
    assert!(
        !dir.path().join("forgot").exists(),
        "no session, nothing to delete"
    );
}

#[tokio::test]
async fn a_signed_in_probe_without_models_keeps_the_last_catalog_and_is_not_reused() {
    // agy that timed out reaching Google still opens a session, with no model option.
    let dir = tempfile::tempdir().unwrap();
    let bin = fake_agy(
        dir.path(),
        r#"{"jsonrpc":"2.0","id":2,"result":{"sessionId":"p1"}}"#,
    );
    let h = probing(dir.path(), bin);
    let acct = account();
    assert!(
        h.models(&acct).await.unwrap().is_empty(),
        "nothing known yet"
    );

    let expired = Instant::now().checked_sub(CATALOG_TTL).unwrap();
    let known = ModelInfo {
        id: "gemini-4-neon".into(),
        label: "Gemini 4 Neon".into(),
        efforts: vec![],
        default_effort: None,
        images: false,
    };
    h.catalog
        .lock()
        .insert(acct.account_id, (expired, vec![known]));
    let models = h.models(&acct).await.unwrap();
    assert_eq!(models.len(), 1);
    assert_eq!(models[0].id, "gemini-4-neon");
    assert_eq!(runs(dir.path()), 2, "the empty answer is not reused");

    // Signed out, the old account's models are not offered.
    fake_agy(
        dir.path(),
        r#"{"jsonrpc":"2.0","id":2,"error":{"code":-32000,"message":"Authentication required"}}"#,
    );
    assert!(h.models(&acct).await.unwrap().is_empty());
    assert!(h.last_known(acct.account_id).is_none());
}

#[tokio::test]
async fn a_missing_agy_is_unavailable_not_signed_out() {
    let dir = tempfile::tempdir().unwrap();
    let h = probing(dir.path(), dir.path().join("no-such-agy"));
    let e = h.auth_status(&account()).await.unwrap_err();
    assert!(matches!(e, HarnessError::Unavailable(_)), "{e:?}");
}

/// Against the real `agy` on a signed-in Mac (`TANDEM_LIVE_AGY=/path/to/agy cargo test -p
/// tandemd --lib live_agy -- --ignored`): probe, open a thread on Gemini 4 Neon, stream a reply.
#[tokio::test]
#[ignore = "needs a signed-in agy; set TANDEM_LIVE_AGY"]
async fn live_agy_neon_round_trip() {
    let Some(bin) = std::env::var_os("TANDEM_LIVE_AGY").map(PathBuf::from) else {
        return;
    };
    let dir = tempfile::tempdir().unwrap();
    let work = dir.path().join("work");
    std::fs::create_dir_all(&work).unwrap();
    let h = GeminiHarness::new(GeminiConfig::new(
        bin,
        Arc::new(PtyManager::default()),
        dir.path().join("run"),
    ));
    assert!(h.installed());
    let probe = h.probe(&account()).await.unwrap();
    assert_eq!(probe.status.state, AuthState::SignedIn);
    assert!(
        probe.models.iter().any(|m| m.id == "gemini-4-neon"),
        "{:?}",
        probe.models
    );
    assert!(probe.models[0].efforts.contains(&tandem_proto::Effort::Low));
    let mut thread = spec(&work, Some("gemini-4-neon"));
    thread.effort = Some(tandem_proto::Effort::Low);
    let mut s = h.open(thread).await.unwrap();
    let mut model = None;
    let mut sid = String::new();
    while model.is_none() {
        let e = tokio::time::timeout(Duration::from_secs(60), s.next_event())
            .await
            .expect("no event for 60 s")
            .expect("session ended");
        match e {
            AdapterEvent::SessionStarted {
                model: m,
                caps,
                native_session_id,
                ..
            } => {
                assert!(caps.effort);
                sid = native_session_id;
                model = Some(m);
            }
            AdapterEvent::Notice { message, .. } => {
                assert!(!message.contains("refused"), "{message}")
            }
            AdapterEvent::Error { message, .. } => panic!("{message}"),
            _ => {}
        }
    }
    assert_eq!(model.unwrap().as_deref(), Some("gemini-4-neon"));
    s.send_turn(TurnSpec {
        text: "Reply with exactly the word pong and nothing else. Do not use tools.".into(),
        attachments: vec![],
        author: Author {
            principal: PrincipalId::from_parts(1, [0; 10]),
            kind: AuthorKind::Human,
            name: None,
        },
        cap: RuntimeMode::ApprovalRequired,
        interaction: InteractionMode::Default,
        turn_cap: None,
    })
    .await
    .unwrap();
    let mut text = String::new();
    let mut deltas = 0;
    loop {
        let e = tokio::time::timeout(Duration::from_secs(120), s.next_event())
            .await
            .expect("no event for 120 s")
            .expect("session ended");
        match e {
            AdapterEvent::TextDelta { text: t, key } if key.0.starts_with("msg") => {
                deltas += 1;
                text.push_str(&t);
            }
            AdapterEvent::TurnCompleted { outcome } => {
                assert_eq!(outcome, TurnOutcome::Completed);
                break;
            }
            AdapterEvent::Error { message, .. } => panic!("{message}"),
            _ => {}
        }
    }
    eprintln!("neon replied {text:?} in {deltas} deltas");
    assert!(text.to_lowercase().contains("pong"), "{text:?}");
    s.send_command(SessionCommand::Close).await.unwrap();
    while s.next_event().await.is_some() {}
    // Leave no test conversation in agy's history.
    let bin = std::env::var_os("TANDEM_LIVE_AGY").unwrap();
    let _ = tokio::process::Command::new(bin)
        .args(["conversations", "clean", "--yes", &sid])
        .output()
        .await;
}
