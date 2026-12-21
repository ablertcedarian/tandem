//! ACP driver against recorded real agent sessions.
//!
//! - `replay_recorded_sessions` (CI, offline): every `fixtures/acp/*.ndjson` replays through a
//!   fresh driver; each frame the driver writes must match the recording and the adapter
//!   events must equal `<name>.events.json` (re-bless with `TANDEM_BLESS=1`).
//! - `record_live_sessions` (ignored): re-records against the ACP TypeScript SDK's example
//!   agents, which need no account or network: `src/examples/agent.ts` (v1) and
//!   `src/examples/dual-version-agent.ts` (v2). Build them once (see `fixtures/README.md`),
//!   then run `TANDEM_RECORD_ACP=1 TANDEM_ACP_EXAMPLES=<dir with agent.js>
//!   cargo test -p tandemd --test acp_fixtures -- --ignored`.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use tandem_fixtures::Transcript;
use tandem_proto::{
    ApprovalDecision, Author, AuthorKind, InteractionMode, PrincipalId, RequestAnswer, RuntimeMode,
    ThreadId,
};
use tandemd::harness::acp::fixture::{self, SessionMeta};
use tandemd::harness::acp::{AcpConfig, AcpHarness, AgentSpec};
use tandemd::harness::claude::fixture::{
    self as shared, LAST_REQUEST, Recorder, ScriptStep, Scrub,
};
use tandemd::harness::{AdapterEvent, NativeKey, SessionCommand, TurnSpec};
use tandemd::pty::PtyManager;

fn fixtures_dir() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../../fixtures/acp")
}

#[tokio::test]
async fn replay_recorded_sessions() {
    let dir = fixtures_dir();
    let mut names: Vec<PathBuf> = std::fs::read_dir(&dir)
        .expect("fixtures/acp exists")
        .filter_map(|e| e.ok().map(|e| e.path()))
        .filter(|p| p.extension().is_some_and(|x| x == "ndjson"))
        .collect();
    names.sort();
    assert!(!names.is_empty(), "no ACP fixtures recorded");
    let bless = std::env::var_os("TANDEM_BLESS").is_some();
    for path in names {
        let text = std::fs::read_to_string(&path).unwrap();
        let t = Transcript::from_ndjson(&text).unwrap();
        let out = fixture::replay(&t).await.unwrap();
        assert_eq!(
            out.error,
            None,
            "{}: driver diverged from the recording",
            path.display()
        );
        let golden = path.with_extension("events.json");
        let actual = serde_json::to_string_pretty(&out.events).unwrap() + "\n";
        if bless || !golden.exists() {
            std::fs::write(&golden, &actual).unwrap();
        } else {
            let expected = std::fs::read_to_string(&golden).unwrap();
            assert_eq!(
                actual,
                expected,
                "{}: adapter events changed",
                path.display()
            );
        }
        check_invariants(&path, &out.events);
    }
}

fn check_invariants(path: &Path, events: &[AdapterEvent]) {
    let name = path.display();
    assert!(
        matches!(events.first(), Some(AdapterEvent::SessionStarted { .. })),
        "{name}: first event is SessionStarted"
    );
    assert!(
        matches!(events.last(), Some(AdapterEvent::Exited { .. })),
        "{name}: last event is Exited"
    );
    let count = |f: fn(&AdapterEvent) -> bool| events.iter().filter(|e| f(e)).count();
    assert_eq!(
        count(|e| matches!(e, AdapterEvent::TurnStarted { .. })),
        count(|e| matches!(e, AdapterEvent::TurnCompleted { .. })),
        "{name}: every turn completes"
    );
    let mut open = std::collections::BTreeSet::new();
    for e in events {
        match e {
            AdapterEvent::ItemStarted { key, .. } => {
                open.insert(key.clone());
            }
            AdapterEvent::ItemCompleted { key, .. } => {
                open.remove(key);
            }
            _ => {}
        }
    }
    assert!(open.is_empty(), "{name}: items left open: {open:?}");
}

fn turn(text: &str) -> SessionCommand {
    SessionCommand::SendTurn(TurnSpec {
        text: text.into(),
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
}

fn at(wait_for: &str, nth: usize, command: SessionCommand) -> ScriptStep {
    ScriptStep {
        wait_for: Some(wait_for.into()),
        nth,
        command,
    }
}

fn now(command: SessionCommand) -> ScriptStep {
    ScriptStep {
        wait_for: None,
        nth: 1,
        command,
    }
}

fn accept() -> SessionCommand {
    SessionCommand::Answer {
        key: NativeKey(LAST_REQUEST.into()),
        answer: RequestAnswer::Approval {
            decision: ApprovalDecision::Accept,
            feedback: None,
        },
    }
}

/// (scenario, agent id, script file, script)
fn scenarios() -> Vec<(&'static str, &'static str, &'static str, Vec<ScriptStep>)> {
    vec![
        (
            "v1-permission",
            "example-agent",
            "agent.js",
            vec![
                now(turn("Update the config, please.")),
                at("request_opened", 1, accept()),
                at("turn_completed", 1, SessionCommand::Close),
            ],
        ),
        (
            "v1-cancel",
            "example-agent",
            "agent.js",
            vec![
                now(turn("Update the config, please.")),
                at(
                    "request_opened",
                    1,
                    SessionCommand::Interrupt {
                        cancel_queued: true,
                    },
                ),
                at("turn_completed", 1, SessionCommand::Close),
            ],
        ),
        (
            "v2-permission",
            "dual-version-example",
            "dual-version-agent.js",
            vec![
                now(turn("Hello.")),
                at("request_opened", 1, accept()),
                at("turn_completed", 1, SessionCommand::Close),
            ],
        ),
    ]
}

#[tokio::test]
#[ignore = "live: runs the ACP SDK example agents; set TANDEM_RECORD_ACP=1 and TANDEM_ACP_EXAMPLES"]
async fn record_live_sessions() {
    if std::env::var_os("TANDEM_RECORD_ACP").is_none() {
        eprintln!("set TANDEM_RECORD_ACP=1 to record");
        return;
    }
    let examples = PathBuf::from(
        std::env::var_os("TANDEM_ACP_EXAMPLES").expect("TANDEM_ACP_EXAMPLES=<dir with agent.js>"),
    );
    let only = std::env::var("TANDEM_RECORD_ONLY").ok();
    let out_dir = fixtures_dir();
    std::fs::create_dir_all(&out_dir).unwrap();
    for (name, agent, script_file, script) in scenarios() {
        if only
            .as_deref()
            .is_some_and(|o| !o.split(',').any(|x| x == name))
        {
            continue;
        }
        record(name, agent, &examples.join(script_file), script, &out_dir).await;
    }
}

async fn record(name: &str, agent: &str, js: &Path, script: Vec<ScriptStep>, out_dir: &Path) {
    let node = which("node").expect("node on PATH");
    let work = tempfile::tempdir().unwrap();
    let cwd = work.path().canonicalize().unwrap();
    let recorder = Arc::new(Recorder::default());
    let mut config = AcpConfig::new(
        AgentSpec {
            id: agent.into(),
            command: node,
            args: vec![js.display().to_string()],
            env: vec![],
        },
        Arc::new(PtyManager::default()),
    );
    config.tap = Some(recorder.clone());
    let harness = AcpHarness::new(config);
    let meta = SessionMeta {
        thread: ThreadId::from_parts(1_700_000_000_000, [9; 10]),
        agent: agent.into(),
        model: None,
        mode: RuntimeMode::ApprovalRequired,
        interaction: InteractionMode::Default,
    };
    let mut handle = harness.open_session(meta.spec(cwd.clone())).await.unwrap();
    let events = shared::drive(&mut handle, script.clone(), Duration::from_secs(60))
        .await
        .unwrap();
    assert!(
        matches!(events.last(), Some(AdapterEvent::Exited { .. })),
        "{name}: no Exited"
    );
    let home = std::env::var("HOME").unwrap();
    let s = Scrub {
        replace: vec![
            (cwd.display().to_string(), "/work/repo".into()),
            (home, "/home/user".into()),
        ],
        max_list: 6,
    };
    let t = fixture::transcript(
        name,
        "typescript-sdk examples",
        &meta,
        &script,
        recorder.entries(),
        &s,
    );
    let path = out_dir.join(format!("{name}.ndjson"));
    std::fs::write(&path, t.to_ndjson().unwrap()).unwrap();
    let replayed = fixture::replay(&t).await.unwrap();
    assert_eq!(replayed.error, None, "{name}: recording does not replay");
    std::fs::write(
        path.with_extension("events.json"),
        serde_json::to_string_pretty(&replayed.events).unwrap() + "\n",
    )
    .unwrap();
    eprintln!(
        "{name}: {} entries, {} events",
        t.entries.len(),
        replayed.events.len()
    );
}

fn which(bin: &str) -> Option<PathBuf> {
    std::env::var_os("PATH").and_then(|paths| {
        std::env::split_paths(&paths)
            .map(|d| d.join(bin))
            .find(|p| p.is_file())
    })
}
