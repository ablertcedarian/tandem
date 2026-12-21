//! Claude driver against recorded real sessions.
//!
//! - `replay_recorded_sessions` (CI, offline): every `fixtures/claude/*.ndjson` replays through
//!   a fresh driver; each frame the driver writes must match the recording and the adapter
//!   events must equal `<name>.events.json` (re-bless with `TANDEM_BLESS=1`).
//! - `record_live_sessions` (ignored): re-records the fixtures against the installed `claude`
//!   with the devbox's login. Run with
//!   `TANDEM_RECORD_CLAUDE=1 cargo test -p tandemd --test claude_fixtures -- --ignored`.
//!   Uses the cheapest model and tiny prompts (about eight turns in all).

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use serde_json::json;
use tandem_fixtures::Transcript;
use tandem_proto::{
    AccountId, ApprovalDecision, Author, AuthorKind, Effort, InteractionMode, PrincipalId,
    RequestAnswer, RuntimeMode, ThreadId,
};
use tandemd::harness::claude::fixture::{
    self, FIRST_QUESTION, LAST_REQUEST, Recorder, ScriptStep, Scrub, SessionMeta,
};
use tandemd::harness::claude::{ClaudeConfig, ClaudeHarness, Ids, OpenExtras};
use tandemd::harness::{
    AccountEnv, AccountHome, AdapterEvent, NativeKey, SandboxProfile, SessionCommand, SessionSpec,
    TurnSpec,
};

fn fixtures_dir() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../../fixtures/claude")
}

#[tokio::test]
async fn replay_recorded_sessions() {
    let dir = fixtures_dir();
    let mut names: Vec<PathBuf> = std::fs::read_dir(&dir)
        .expect("fixtures/claude exists")
        .filter_map(|e| e.ok().map(|e| e.path()))
        .filter(|p| p.extension().is_some_and(|x| x == "ndjson"))
        .collect();
    names.sort();
    assert!(!names.is_empty(), "no Claude fixtures recorded");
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
    // Every item that starts is settled.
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

fn turn(text: &str) -> SessionCommand {
    SessionCommand::SendTurn(TurnSpec {
        text: text.into(),
        attachments: vec![],
        author: author(),
        cap: RuntimeMode::FullAccess,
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
            "tool-approval",
            vec![
                now(turn(
                    "Use the Bash tool to run exactly `ls > listing.txt` (a single command), then reply with only the word done.",
                )),
                at(
                    "request_opened",
                    1,
                    SessionCommand::Answer {
                        key: NativeKey(LAST_REQUEST.into()),
                        answer: RequestAnswer::Approval {
                            decision: ApprovalDecision::Accept,
                            feedback: None,
                        },
                    },
                ),
                at("turn_completed", 1, SessionCommand::Close),
            ],
        ),
        (
            "tool-denied",
            vec![
                now(turn(
                    "Use the Bash tool to run `touch made-by-claude.txt`, then say in one short sentence whether it worked.",
                )),
                at(
                    "request_opened",
                    1,
                    SessionCommand::Answer {
                        key: NativeKey(LAST_REQUEST.into()),
                        answer: RequestAnswer::Approval {
                            decision: ApprovalDecision::Decline,
                            feedback: Some("Not now.".into()),
                        },
                    },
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
                    3,
                    SessionCommand::Interrupt {
                        cancel_queued: true,
                    },
                ),
                at("turn_completed", 1, turn("Reply with the word ok.")),
                at("turn_completed", 2, SessionCommand::Close),
            ],
        ),
        (
            "ask-user-question",
            vec![
                now(turn(
                    "Use the AskUserQuestion tool to ask me one question: do I prefer tea or coffee (options: Tea, Coffee). Then reply with only my choice.",
                )),
                at(
                    "request_opened",
                    1,
                    SessionCommand::Answer {
                        key: NativeKey(LAST_REQUEST.into()),
                        answer: RequestAnswer::Input {
                            answers: BTreeMap::from([(FIRST_QUESTION.into(), json!("Tea"))]),
                            attachments: BTreeMap::new(),
                        },
                    },
                ),
                at("turn_completed", 1, SessionCommand::Close),
            ],
        ),
        (
            "model-and-mode",
            vec![
                now(SessionCommand::SetModel {
                    model: "sonnet".into(),
                    effort: Some(Effort::Low),
                }),
                at(
                    "model_changed",
                    1,
                    SessionCommand::SetMode {
                        mode: RuntimeMode::AutoAcceptEdits,
                        interaction: InteractionMode::Default,
                    },
                ),
                at("mode_changed", 1, SessionCommand::Close),
            ],
        ),
    ]
}

#[tokio::test]
#[ignore = "live: spends real Claude turns; set TANDEM_RECORD_CLAUDE=1"]
async fn record_live_sessions() {
    if std::env::var_os("TANDEM_RECORD_CLAUDE").is_none() {
        eprintln!("set TANDEM_RECORD_CLAUDE=1 to record");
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
    let work = tempfile::tempdir().unwrap();
    let cwd = work.path().join("project");
    std::fs::create_dir_all(&cwd).unwrap();
    for f in ["README.md", "main.rs", "notes.txt"] {
        std::fs::write(cwd.join(f), "fixture\n").unwrap();
    }
    let cwd = cwd.canonicalize().unwrap();
    let harness = ClaudeHarness::new(ClaudeConfig::new(work.path().join("run")));
    let version = harness.version().await.expect("claude installed");
    let model = "haiku";
    let mode = RuntimeMode::ApprovalRequired;
    let spec = SessionSpec {
        thread_id: ThreadId::new(),
        account: AccountEnv {
            account_id: AccountId::from_parts(1, [0; 10]),
            home: AccountHome::Default,
            env: vec![],
        },
        cwd: cwd.clone(),
        model: Some(model.into()),
        effort: None,
        mode,
        interaction: InteractionMode::Default,
        mcp: vec![],
        sandbox: SandboxProfile::default(),
        resume: None,
        fork_at: None,
    };
    let recorder = Arc::new(Recorder::default());
    let ids = Ids::random();
    let prefix = ids.prefix().to_string();
    let mut handle = harness
        .open_with(
            spec,
            OpenExtras {
                tap: Some(recorder.clone()),
                ids: Some(ids),
                ..OpenExtras::default()
            },
        )
        .await
        .unwrap();
    let events = fixture::drive(&mut handle, script.clone(), Duration::from_secs(240))
        .await
        .unwrap();
    let Some(AdapterEvent::Exited { code, signal }) = events.last().cloned() else {
        panic!("{name}: no Exited");
    };
    recorder.push_exit(jsonl_rpc::ExitInfo { code, signal });
    let session_id = events
        .iter()
        .find_map(|e| match e {
            AdapterEvent::SessionStarted {
                native_session_id, ..
            } => Some(native_session_id.clone()),
            _ => None,
        })
        .unwrap();
    let home = std::env::var("HOME").unwrap();
    let cwd_s = cwd.display().to_string();
    let sanitized = cwd_s.replace(['/', '.', '_'], "-");
    let s = Scrub {
        replace: vec![
            (cwd_s.clone(), "/work/project".into()),
            (sanitized, "-work-project".into()),
            (work.path().display().to_string(), "/work".into()),
            (home, "/home/user".into()),
            (prefix, fixture::FIXED_PREFIX.into()),
        ],
        max_list: 6,
    };
    let meta = SessionMeta {
        session_id,
        model: Some(model.into()),
        mode,
        interaction: InteractionMode::Default,
        fetch_usage: true,
    };
    let t = fixture::transcript(name, &version, &meta, &script, recorder.entries(), &s);
    let path = out_dir.join(format!("{name}.ndjson"));
    std::fs::write(&path, t.to_ndjson().unwrap()).unwrap();
    // The fresh recording must replay cleanly; write its golden events.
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
