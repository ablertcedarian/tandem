//! Codex driver against recorded real `codex app-server` sessions.
//!
//! - `replay_recorded_sessions` (CI, offline): every `fixtures/codex/*.ndjson` replays through
//!   a fresh driver; each frame the driver writes must match the recording and the adapter
//!   events (deltas merged per item, since coalescing depends on timing) must equal
//!   `<name>.events.json` (re-bless with `TANDEM_BLESS=1`).
//! - `record_live_sessions` (ignored): re-records against the dev codex
//!   (`~/.local/share/tandem-dev/codex/codex`, override with `TANDEM_CODEX_BIN`) using the dev
//!   CODEX_HOME (`~/.local/share/tandem-dev/codex/home`, override with `TANDEM_CODEX_HOME`).
//!   Run with `TANDEM_RECORD_CODEX=1 cargo test -p tandemd --test codex_fixtures -- --ignored`.
//!   The cheapest model at low effort and tiny prompts: seven turns in all.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use tandem_fixtures::Transcript;
use tandem_proto::{
    ApprovalDecision, Author, AuthorKind, Effort, InteractionMode, PrincipalId, RequestAnswer,
    RuntimeMode, ThreadId,
};
use tandemd::harness::claude::fixture::{
    self as shared, LAST_REQUEST, Recorder, ScriptStep, Scrub,
};
use tandemd::harness::codex::fixture::{self, SessionMeta};
use tandemd::harness::codex::{CodexConfig, CodexHarness, rollback};
use tandemd::harness::{
    AccountHome, AdapterEvent, Harness, KeptTurn, NativeKey, RollbackPlan, SessionCommand, TurnSpec,
};

fn fixtures_dir() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../../fixtures/codex")
}

#[tokio::test]
async fn replay_recorded_sessions() {
    let dir = fixtures_dir();
    let mut names: Vec<PathBuf> = std::fs::read_dir(&dir)
        .expect("fixtures/codex exists")
        .filter_map(|e| e.ok().map(|e| e.path()))
        .filter(|p| p.extension().is_some_and(|x| x == "ndjson"))
        // `*-check.ndjson` hold harness-level calls, not sessions (see below).
        .filter(|p| !p.to_string_lossy().ends_with("-check.ndjson"))
        .collect();
    names.sort();
    assert!(!names.is_empty(), "no Codex fixtures recorded");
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
        let events = fixture::normalize(&out.events);
        let golden = path.with_extension("events.json");
        let actual = serde_json::to_string_pretty(&events).unwrap() + "\n";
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
        check_invariants(&path, &events);
    }
}

/// Properties every recorded session must have, independent of the goldens.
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
    let started = events
        .iter()
        .filter(|e| matches!(e, AdapterEvent::TurnStarted { .. }))
        .count();
    let completed = events
        .iter()
        .filter(|e| matches!(e, AdapterEvent::TurnCompleted { .. }))
        .count();
    assert_eq!(started, completed, "{name}: every turn completes");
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

fn author() -> Author {
    Author {
        principal: PrincipalId::from_parts(1, [0; 10]),
        kind: AuthorKind::Human,
        name: None,
    }
}

fn spec(text: &str) -> TurnSpec {
    TurnSpec {
        text: text.into(),
        attachments: vec![],
        author: author(),
        cap: RuntimeMode::ApprovalRequired,
        interaction: InteractionMode::Default,
        turn_cap: None,
    }
}

fn turn(text: &str) -> SessionCommand {
    SessionCommand::SendTurn(spec(text))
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

fn approval(decision: ApprovalDecision, feedback: Option<&str>) -> SessionCommand {
    SessionCommand::Answer {
        key: NativeKey(LAST_REQUEST.into()),
        answer: RequestAnswer::Approval {
            decision,
            feedback: feedback.map(str::to_owned),
        },
    }
}

fn scenarios() -> Vec<(&'static str, Vec<ScriptStep>)> {
    vec![
        (
            "ok-turn",
            vec![
                now(turn("Reply with the word ok.")),
                at("turn_completed", 1, SessionCommand::Close),
            ],
        ),
        (
            "command-approval",
            vec![
                now(turn(
                    "Run exactly the shell command `touch made-by-codex.txt` (it needs approval), then reply with only the word done.",
                )),
                at(
                    "request_opened",
                    1,
                    approval(ApprovalDecision::Accept, None),
                ),
                at("turn_completed", 1, SessionCommand::Close),
            ],
        ),
        (
            "command-declined",
            vec![
                now(turn(
                    "Run exactly the shell command `touch made-by-codex.txt` (it needs approval), then say in one short sentence whether it worked.",
                )),
                at(
                    "request_opened",
                    1,
                    approval(ApprovalDecision::Decline, Some("Not now, skip it.")),
                ),
                at("turn_completed", 1, SessionCommand::Close),
            ],
        ),
        (
            "interrupt",
            vec![
                now(turn(
                    "Write the numbers from 1 to 400, one per line, with no other text.",
                )),
                at(
                    "text_delta",
                    1,
                    SessionCommand::Interrupt {
                        cancel_queued: true,
                    },
                ),
                at("turn_completed", 1, turn("Reply with the word ok.")),
                at("turn_completed", 2, SessionCommand::Close),
            ],
        ),
        (
            "steer",
            vec![
                now(turn(
                    "Write the numbers from 1 to 300, one per line, with no other text.",
                )),
                at(
                    "text_delta",
                    1,
                    SessionCommand::Steer(spec(
                        "Change of plan: stop counting and end with the single word STEERED.",
                    )),
                ),
                at("turn_completed", 1, SessionCommand::Close),
            ],
        ),
        (
            "rollback",
            vec![
                now(turn(
                    "Remember the word APPLE. Reply with only the word ok.",
                )),
                at(
                    "turn_completed",
                    1,
                    turn("Also remember the word PEAR. Reply with only the word ok."),
                ),
                // Drops the PEAR turn by its id; the next turn waits for the revert.
                at(
                    "turn_completed",
                    2,
                    SessionCommand::Rollback {
                        turns: 1,
                        before_turn_id: Some(format!("{}2", shared::TURN_PLACEHOLDER)),
                    },
                ),
                at(
                    "turn_completed",
                    2,
                    turn(
                        "Which words did I ask you to remember? Reply with the words only, comma separated.",
                    ),
                ),
                at("turn_completed", 3, SessionCommand::Close),
            ],
        ),
    ]
}

fn dev_dir() -> PathBuf {
    let home = std::env::var("HOME").unwrap();
    Path::new(&home).join(".local/share/tandem-dev/codex")
}

#[tokio::test]
#[ignore = "live: spends real Codex turns; set TANDEM_RECORD_CODEX=1"]
async fn record_live_sessions() {
    if std::env::var_os("TANDEM_RECORD_CODEX").is_none() {
        eprintln!("set TANDEM_RECORD_CODEX=1 to record");
        return;
    }
    let only = std::env::var("TANDEM_RECORD_ONLY").ok();
    let out_dir = fixtures_dir();
    std::fs::create_dir_all(&out_dir).unwrap();
    for (name, script) in scenarios() {
        if only
            .as_deref()
            .is_some_and(|o| !o.split(',').any(|x| x == name))
        {
            continue;
        }
        record(name, script, &out_dir).await;
    }
}

async fn record(name: &str, script: Vec<ScriptStep>, out_dir: &Path) {
    let binary = std::env::var_os("TANDEM_CODEX_BIN")
        .map(PathBuf::from)
        .unwrap_or_else(|| dev_dir().join("codex"));
    let codex_home = std::env::var_os("TANDEM_CODEX_HOME")
        .map(PathBuf::from)
        .unwrap_or_else(|| dev_dir().join("home"));
    let work = tempfile::tempdir().unwrap();
    let cwd = work.path().join("repo");
    std::fs::create_dir_all(&cwd).unwrap();
    for f in ["README.md", "main.rs"] {
        std::fs::write(cwd.join(f), "fixture\n").unwrap();
    }
    let cwd = cwd.canonicalize().unwrap();
    let recorder = Arc::new(Recorder::default());
    let mut config = CodexConfig::new(work.path().join("run"));
    config.binary = binary;
    config.tap = Some(recorder.clone());
    let harness = CodexHarness::new(config);
    let version = harness
        .version()
        .await
        .expect("codex installed")
        .to_string();
    let meta = SessionMeta {
        thread: ThreadId::from_parts(1_700_000_000_000, [7; 10]),
        cwd: cwd.clone(),
        model: Some("gpt-5.6-luna".into()),
        effort: Some(Effort::Low),
        mode: RuntimeMode::ApprovalRequired,
        interaction: InteractionMode::Default,
        resume: None,
    };
    let mut handle = harness
        .open_session(meta.spec(AccountHome::Shadow(codex_home.clone())))
        .await
        .unwrap();
    let events = shared::drive(&mut handle, script.clone(), Duration::from_secs(240))
        .await
        .unwrap();
    let session_entries = recorder.entries().len();
    let checks = if name == "rollback" {
        check_live(&harness, &meta, &codex_home, &events).await
    } else {
        Vec::new()
    };
    harness.shutdown().await;
    assert!(
        matches!(events.last(), Some(AdapterEvent::Exited { .. })),
        "{name}: no Exited"
    );
    let home = std::env::var("HOME").unwrap();
    let s = Scrub {
        replace: vec![
            (cwd.display().to_string(), "/work/repo".into()),
            (work.path().display().to_string(), "/work".into()),
            (codex_home.display().to_string(), "/home/user/.codex".into()),
            (home, "/home/user".into()),
        ],
        max_list: 6,
    };
    let mut committed = meta.clone();
    committed.cwd = "/work/repo".into();
    let mut entries = recorder.entries();
    let check_entries = entries.split_off(session_entries.min(entries.len()));
    if !checks.is_empty() {
        let mut t = fixture::transcript(
            "rollback-check",
            &version,
            &committed,
            &[],
            check_entries,
            &s,
        );
        let meta = t.metadata.get_or_insert_with(|| serde_json::json!({}));
        meta["checks"] = serde_json::to_value(&checks).unwrap();
        meta["recorded"] = serde_json::json!(
            "live codex app-server: Harness::check_rollback after the rollback scenario; scrubbed"
        );
        std::fs::write(
            out_dir.join("rollback-check.ndjson"),
            t.to_ndjson().unwrap(),
        )
        .unwrap();
    }
    let t = fixture::transcript(name, &version, &committed, &script, entries, &s);
    let path = out_dir.join(format!("{name}.ndjson"));
    std::fs::write(&path, t.to_ndjson().unwrap()).unwrap();
    let replayed = fixture::replay(&t).await.unwrap();
    assert_eq!(replayed.error, None, "{name}: recording does not replay");
    let events = fixture::normalize(&replayed.events);
    std::fs::write(
        path.with_extension("events.json"),
        serde_json::to_string_pretty(&events).unwrap() + "\n",
    )
    .unwrap();
    eprintln!(
        "{name}: {} entries, {} events",
        t.entries.len(),
        events.len()
    );
}

/// A recorded `check_rollback` call: the plan and whether Codex's turn list accepted it.
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
struct Check {
    plan: RollbackPlan,
    ok: bool,
}

/// After the rollback scenario (APPLE kept, PEAR reverted, then a third turn), checks a correct
/// and a stale plan against the live app-server's turn list.
async fn check_live(
    harness: &CodexHarness,
    meta: &SessionMeta,
    codex_home: &Path,
    events: &[AdapterEvent],
) -> Vec<Check> {
    let ids: Vec<String> = events
        .iter()
        .filter_map(|e| match e {
            AdapterEvent::TurnStarted {
                native_turn_id: Some(id),
            } => Some(id.clone()),
            _ => None,
        })
        .collect();
    assert_eq!(ids.len(), 3, "three turns: {ids:?}");
    let session = events
        .iter()
        .find_map(|e| match e {
            AdapterEvent::SessionStarted {
                native_session_id, ..
            } => Some(native_session_id.clone()),
            _ => None,
        })
        .unwrap();
    let account = meta
        .spec(AccountHome::Shadow(codex_home.to_owned()))
        .account;
    let plan = |drop: &str, keep: &str| RollbackPlan {
        session: session.clone(),
        turns: 1,
        drop_turns: vec![drop.to_owned()],
        keep: KeptTurn::Turn(keep.to_owned()),
    };
    let mut out = Vec::new();
    // Codex holds APPLE then the third turn; PEAR is gone.
    for (p, want) in [
        (plan(&ids[2], &ids[0]), true),
        (plan(&ids[1], &ids[0]), false),
    ] {
        let ok = harness
            .check_rollback(account.clone(), p.clone())
            .await
            .is_ok();
        assert_eq!(ok, want, "live check of {p:?}");
        out.push(Check { plan: p, ok });
    }
    out
}

/// Serves `rollback::check`'s requests from a recorded transcript, in order.
struct Recorded {
    entries: std::sync::Mutex<std::collections::VecDeque<tandem_fixtures::Entry>>,
}

impl rollback::Requester for Recorded {
    fn request<'a>(
        &'a self,
        method: &'a str,
        _params: serde_json::Value,
    ) -> futures::future::BoxFuture<'a, Result<serde_json::Value, String>> {
        use tandem_fixtures::Entry;
        let mut q = self.entries.lock().unwrap();
        let mut id = None;
        while let Some(e) = q.pop_front() {
            match e {
                Entry::ExpectOutbound { frame, .. } if frame["method"] == method => {
                    id = Some(frame["id"].clone());
                    break;
                }
                _ => {}
            }
        }
        let mut reply = Err(format!("no recorded {method}"));
        if let Some(id) = id {
            while let Some(e) = q.pop_front() {
                if let Entry::EmitInbound { frame, .. } = e
                    && frame.get("id") == Some(&id)
                    && frame.get("method").is_none()
                {
                    reply = match frame.get("result") {
                        Some(r) => Ok(r.clone()),
                        None => Err(frame["error"].to_string()),
                    };
                    break;
                }
            }
        }
        Box::pin(async move { reply })
    }
}

/// The pre-revert check against Codex 0.173's recorded `thread/read` + `thread/turns/list`
/// answers (review A2): the plan dropping the newest turn is accepted, the plan naming the
/// already-reverted turn is refused.
#[tokio::test]
async fn rollback_check_replays_against_the_recorded_turn_list() {
    let text = std::fs::read_to_string(fixtures_dir().join("rollback-check.ndjson")).unwrap();
    let t = Transcript::from_ndjson(&text).unwrap();
    let checks: Vec<Check> =
        serde_json::from_value(t.metadata.as_ref().unwrap()["checks"].clone()).unwrap();
    assert_eq!(checks.len(), 2);
    let methods: Vec<String> = t
        .entries
        .iter()
        .filter_map(|e| match e {
            tandem_fixtures::Entry::ExpectOutbound { frame, .. } => {
                frame["method"].as_str().map(str::to_owned)
            }
            _ => None,
        })
        .collect();
    assert!(
        methods.iter().any(|m| m == "thread/turns/list"),
        "{methods:?}"
    );
    let rpc = Recorded {
        entries: std::sync::Mutex::new(t.entries.clone().into()),
    };
    for c in checks {
        let r = rollback::check(&rpc, &c.plan).await;
        assert_eq!(r.is_ok(), c.ok, "{:?}: {r:?}", c.plan);
    }
}
