//! Daemon pieces the M3 desktop UI drives: attachment uploads (inline and on a bulk channel),
//! attachments reaching the harness as files, palette search, the settings schema,
//! diagnostics, model lists and the context-usage snapshot field.

use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use bytes::Bytes;
use futures::future::BoxFuture;
use tandem_mux::{ChannelOptions, MuxEvent, Priority};
use tandem_proto::{
    AccountInfo, Attachment, BlobRef, ClientMsg, ErrorCode, HarnessKind, HarnessRef,
    InteractionMode, Rpc, RpcOk, RuntimeMode, Selection, ServerMsg, ThreadId, TokenUsage,
    TurnInput, UploadRequest, codec,
};
use tandem_wire::PeerInfo;
use tandem_wire::transport::memory_pair;
use tandemd::Daemon;
use tandemd::actor::task::ActorConfig;
use tandemd::client::{Client, hello};
use tandemd::harness::{
    AdapterEvent, Caps, Harness, HarnessError, SessionCommand, SessionHandle, SessionSpec,
    TurnOutcome, TurnSpec,
};
use tandemd::serve::open_daemon;
use tandemd::transport::TandemPaths;

/// Records every turn it is sent; each turn reports usage and completes at once.
#[derive(Clone, Default)]
struct Recorder {
    turns: Arc<Mutex<Vec<TurnSpec>>>,
}

impl Harness for Recorder {
    fn harness(&self) -> HarnessRef {
        HarnessRef {
            kind: HarnessKind::Acp,
            agent: Some("recorder".into()),
        }
    }

    fn capabilities(&self, _account: &AccountInfo) -> Caps {
        Caps::default()
    }

    fn open(&self, _spec: SessionSpec) -> BoxFuture<'_, Result<SessionHandle, HarnessError>> {
        let turns = self.turns.clone();
        Box::pin(async move {
            let (handle, mut end) = SessionHandle::pair(Caps::default());
            tokio::spawn(async move {
                let _ = end
                    .events
                    .send(AdapterEvent::SessionStarted {
                        native_session_id: "rec".into(),
                        model: None,
                        caps: Caps::default(),
                        models: Vec::new(),
                        commands: Vec::new(),
                    })
                    .await;
                while let Some(cmd) = end.commands.recv().await {
                    let SessionCommand::SendTurn(turn) = cmd else {
                        continue;
                    };
                    // The attachment files must exist by the time the driver sees the turn.
                    for p in &turn.attachments {
                        assert!(p.exists(), "{} was not materialized", p.display());
                    }
                    turns.lock().unwrap().push(turn);
                    for ev in [
                        AdapterEvent::TurnStarted {
                            native_turn_id: None,
                        },
                        AdapterEvent::Usage {
                            usage: TokenUsage {
                                input: 10,
                                output: 5,
                                context_window: Some(1000),
                                context_used: Some(250),
                                ..TokenUsage::default()
                            },
                        },
                        AdapterEvent::TurnCompleted {
                            outcome: TurnOutcome::Completed,
                        },
                    ] {
                        let _ = end.events.send(ev).await;
                    }
                }
            });
            Ok(handle)
        })
    }
}

fn daemon(home: &Path, harnesses: Vec<Arc<dyn Harness>>) -> Daemon {
    let paths = TandemPaths::new(home);
    paths.ensure_dirs().unwrap();
    let d = open_daemon(&paths, harnesses, ActorConfig::default()).unwrap();
    d.set_home(paths);
    d
}

async fn connect(d: &Daemon) -> Client {
    let (ours, theirs) = memory_pair(64 * 1024);
    let d = d.clone();
    tokio::spawn(async move { d.serve(theirs, PeerInfo::Memory).await });
    Client::connect(ours, hello("test", Vec::new()))
        .await
        .unwrap()
}

fn recorder_selection() -> Selection {
    Selection {
        harness: HarnessRef {
            kind: HarnessKind::Acp,
            agent: Some("recorder".into()),
        },
        account_id: None,
        model: None,
        effort: None,
        mode: RuntimeMode::ApprovalRequired,
        interaction: InteractionMode::Default,
    }
}

async fn new_thread(c: &Client, title: &str, selection: Option<Selection>) -> ThreadId {
    match c
        .call(Rpc::ThreadCreate {
            project_id: None,
            title: Some(title.into()),
            selection,
            worktree: false,
        })
        .await
        .unwrap()
    {
        RpcOk::Thread { thread } => thread.thread_id,
        other => panic!("unexpected {other:?}"),
    }
}

/// The blob ref the daemon computes for `bytes`, via a throwaway store.
async fn blob_ref_of(bytes: &[u8]) -> BlobRef {
    let dir = tempfile::tempdir().unwrap();
    let store = tandem_store::Store::open(dir.path().join("x.db"), Default::default()).unwrap();
    store.blob_put(bytes.to_vec()).await.unwrap()
}

/// Raw-link upload: open a bulk channel with `req`, send `chunks`, return the reply.
async fn upload_raw(d: &Daemon, req: &UploadRequest, chunks: &[&[u8]]) -> ServerMsg {
    let (ours, theirs) = memory_pair(64 * 1024);
    let dd = d.clone();
    tokio::spawn(async move { dd.serve(theirs, PeerInfo::Memory).await });
    let mut link = tandemd::link::Link::new(ours, tandem_mux::Side::Client).unwrap();
    // A raw link that does not run zstd: offer no L2 caps.
    let mut h = hello("uploader", Vec::new());
    h.caps.clear();
    let h = ClientMsg::Hello(h);
    link.send(Bytes::from(codec::encode(&h).unwrap())).unwrap();
    let label = Bytes::from(serde_json::to_vec(req).unwrap());
    let channel = link
        .mux
        .open(
            ChannelOptions {
                priority: Priority::Bulk,
                ..ChannelOptions::default()
            },
            label,
        )
        .unwrap();
    for c in chunks {
        link.mux
            .send(channel, Bytes::copy_from_slice(c), false)
            .unwrap();
    }
    loop {
        link.fill().unwrap();
        if link.writer.buffered() > 0 {
            link.writer.flush().await.unwrap();
        }
        let frame = tokio::time::timeout(Duration::from_secs(10), link.frames.recv())
            .await
            .expect("frame in time")
            .expect("link open")
            .unwrap();
        link.mux.handle_frame(frame, link.now_ms()).unwrap();
        while let Some(ev) = link.mux.poll_event() {
            match ev {
                MuxEvent::Message {
                    channel: ch,
                    payload,
                    ..
                } if ch == channel => return codec::decode(&payload).unwrap(),
                MuxEvent::Closed { channel: ch } if ch == channel => {
                    panic!("upload channel closed without a reply")
                }
                _ => {}
            }
        }
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_channel_upload_becomes_an_attachment_file_the_harness_reads() {
    let home = tempfile::tempdir().unwrap();
    let rec = Recorder::default();
    let d = daemon(home.path(), vec![Arc::new(rec.clone())]);
    // Three DATA messages, one of them bigger than a 16 KiB frame.
    let body: Vec<u8> = (0..70_000u32).map(|i| (i % 251) as u8).collect();
    let expected = blob_ref_of(&body).await;
    let req = UploadRequest {
        mime: "application/octet-stream".into(),
        size: body.len() as u64,
        sha256: expected.sha256.clone(),
        thread_id: None,
    };
    let reply = upload_raw(&d, &req, &[&body[..10], &body[10..40_000], &body[40_000..]]).await;
    let ServerMsg::Ok {
        result: RpcOk::Blob { blob },
        ..
    } = reply
    else {
        panic!("unexpected {reply:?}")
    };
    assert_eq!(blob, expected);

    let c = connect(&d).await;
    let t = new_thread(&c, "attach", Some(recorder_selection())).await;
    let input = TurnInput {
        text: "look".into(),
        attachments: vec![Attachment {
            name: "../../etc/data.bin".into(),
            mime: "application/octet-stream".into(),
            blob: blob.clone(),
        }],
    };
    c.call(Rpc::TurnSend {
        thread_id: t,
        input,
    })
    .await
    .unwrap();
    let turn = wait_for_turn(&rec).await;
    assert_eq!(turn.attachments.len(), 1);
    let path: &PathBuf = &turn.attachments[0];
    assert!(
        path.starts_with(home.path().join("state").join("attachments")),
        "{}",
        path.display()
    );
    assert_eq!(
        path.file_name().unwrap().to_str().unwrap(),
        "_.._etc_data.bin",
        "separators are neutralized and leading dots dropped"
    );
    assert_eq!(std::fs::read(path).unwrap(), body);
}

async fn wait_for_turn(rec: &Recorder) -> TurnSpec {
    for _ in 0..200 {
        if let Some(t) = rec.turns.lock().unwrap().first().cloned() {
            return t;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    panic!("no turn reached the harness");
}

#[tokio::test]
async fn an_upload_with_the_wrong_hash_or_size_is_refused() {
    let home = tempfile::tempdir().unwrap();
    let d = daemon(home.path(), Vec::new());
    let other = blob_ref_of(b"something else").await;
    let req = UploadRequest {
        mime: "text/plain".into(),
        size: 5,
        sha256: other.sha256,
        thread_id: None,
    };
    let reply = upload_raw(&d, &req, &[b"hello"]).await;
    assert!(
        matches!(reply, ServerMsg::Err { ref error, .. } if error.code == ErrorCode::InvalidArgument),
        "{reply:?}"
    );
    let req = UploadRequest {
        mime: "text/plain".into(),
        size: 2,
        sha256: blob_ref_of(b"hi").await.sha256,
        thread_id: None,
    };
    let reply = upload_raw(&d, &req, &[b"hi!"]).await;
    assert!(matches!(reply, ServerMsg::Err { .. }), "{reply:?}");
}

#[tokio::test]
async fn inline_blobs_and_missing_attachments() {
    let home = tempfile::tempdir().unwrap();
    let rec = Recorder::default();
    let d = daemon(home.path(), vec![Arc::new(rec.clone())]);
    let c = connect(&d).await;
    let RpcOk::Blob { blob } = c
        .call(Rpc::BlobPut {
            mime: "text/plain".into(),
            data_base64: "aGVsbG8=".into(),
            thread_id: None,
        })
        .await
        .unwrap()
    else {
        panic!()
    };
    assert_eq!(blob, blob_ref_of(b"hello").await);
    let err = c
        .call(Rpc::BlobPut {
            mime: "text/plain".into(),
            data_base64: "@@@".into(),
            thread_id: None,
        })
        .await
        .unwrap_err();
    assert_eq!(err.code, ErrorCode::InvalidArgument);

    let t = new_thread(&c, "missing", Some(recorder_selection())).await;
    let missing = blob_ref_of(b"never uploaded").await;
    let err = c
        .call(Rpc::TurnSend {
            thread_id: t,
            input: TurnInput {
                text: String::new(),
                attachments: vec![Attachment {
                    name: "x.txt".into(),
                    mime: "text/plain".into(),
                    blob: missing,
                }],
            },
        })
        .await
        .unwrap_err();
    assert_eq!(err.code, ErrorCode::NotFound);
    // A prompt that is only an attachment is fine.
    c.call(Rpc::TurnSend {
        thread_id: t,
        input: TurnInput {
            text: String::new(),
            attachments: vec![Attachment {
                name: "hello.txt".into(),
                mime: "text/plain".into(),
                blob,
            }],
        },
    })
    .await
    .unwrap();
    let turn = wait_for_turn(&rec).await;
    assert_eq!(std::fs::read(&turn.attachments[0]).unwrap(), b"hello");
}

#[tokio::test]
async fn search_finds_titles_and_message_text() {
    let home = tempfile::tempdir().unwrap();
    let rec = Recorder::default();
    let d = daemon(home.path(), vec![Arc::new(rec.clone())]);
    let c = connect(&d).await;
    let a = new_thread(&c, "Fix the login redirect", Some(recorder_selection())).await;
    let b = new_thread(&c, "Other work", Some(recorder_selection())).await;
    c.call(Rpc::TurnSend {
        thread_id: b,
        input: TurnInput {
            text: "please check 100%_of the CRLF headers".into(),
            attachments: Vec::new(),
        },
    })
    .await
    .unwrap();
    wait_for_turn(&rec).await;
    let search = |q: &str| {
        let c = &c;
        let q = q.to_owned();
        async move {
            match c
                .call(Rpc::ThreadSearch {
                    query: q,
                    project_id: None,
                    limit: None,
                })
                .await
                .unwrap()
            {
                RpcOk::SearchResults { hits } => hits,
                other => panic!("{other:?}"),
            }
        }
    };
    let hits = search("login").await;
    assert_eq!(hits.len(), 1);
    assert_eq!(hits[0].thread_id, a);
    assert!(hits[0].item_id.is_none());
    let hits = search("crlf").await;
    assert_eq!(hits.len(), 1, "{hits:?}");
    assert_eq!(hits[0].thread_id, b);
    assert!(hits[0].item_id.is_some());
    assert!(hits[0].snippet.contains("CRLF"));
    // LIKE wildcards in the query are literal.
    assert_eq!(search("100%_of").await.len(), 1);
    assert!(search("100%%").await.is_empty());
    assert!(search("   ").await.is_empty());
}

#[tokio::test]
async fn schema_diagnostics_and_snapshot_usage() {
    let home = tempfile::tempdir().unwrap();
    let rec = Recorder::default();
    let d = daemon(home.path(), vec![Arc::new(rec.clone())]);
    let c = connect(&d).await;
    let RpcOk::SettingsSchema { settings } = c.call(Rpc::SettingsSchema).await.unwrap() else {
        panic!()
    };
    let mode = settings.iter().find(|s| s.key == "defaults.mode").unwrap();
    assert!(mode.project);
    assert!(
        matches!(mode.kind, tandem_proto::SettingKind::OneOf { ref choices } if choices.len() == 4)
    );
    let model = settings.iter().find(|s| s.key == "defaults.model").unwrap();
    assert!(model.nullable);

    tracing::warn!("this warning only exists to have a log line");
    let RpcOk::Diagnostics { report } = c.call(Rpc::Diagnostics).await.unwrap() else {
        panic!()
    };
    assert_eq!(report.daemon_version, env!("CARGO_PKG_VERSION"));
    assert!(report.connections >= 1);
    assert!(report.checks.iter().any(|c| c.name == "daemon"));
    assert!(report.counters.contains_key("hub.resyncs"));

    let t = new_thread(&c, "usage", Some(recorder_selection())).await;
    c.call(Rpc::TurnSend {
        thread_id: t,
        input: TurnInput {
            text: "hi".into(),
            attachments: Vec::new(),
        },
    })
    .await
    .unwrap();
    wait_for_turn(&rec).await;
    // Usage arrives with the turn; a fresh subscriber's snapshot carries it.
    let mut seen = None;
    for _ in 0..100 {
        let mut s = connect(&d).await;
        s.call(Rpc::Subscribe {
            thread_id: t,
            from_seq: None,
        })
        .await
        .unwrap();
        while let Some(r) = s.next_within(Duration::from_secs(2)).await {
            if let ServerMsg::Snapshot { snapshot } = r.msg {
                seen = snapshot.usage;
                break;
            }
        }
        if seen.is_some() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    let usage = seen.expect("snapshot usage");
    assert_eq!(usage.context_used, Some(250));
    assert_eq!(usage.context_window, Some(1000));
}

#[tokio::test]
async fn model_list_asks_the_named_harness() {
    let home = tempfile::tempdir().unwrap();
    let fixture = home.path().join("models.json");
    std::fs::write(
        &fixture,
        serde_json::json!({
            "harness": "fake", "protocol": "tandem.adapter.v1", "version": "1",
            "scenario": "models", "metadata": {},
            "entries": [{"type": "emit_inbound", "frame": {
                "type": "session_started", "native_session_id": "m",
                "models": [{"id": "fake-large", "label": "Fake Large", "efforts": ["low", "high"]}]
            }}]
        })
        .to_string(),
    )
    .unwrap();
    let harnesses = tandemd::serve::replay_harnesses(
        std::slice::from_ref(&fixture),
        tandemd::harness::replay::Speed(1.0),
    )
    .unwrap();
    let d = daemon(home.path(), harnesses);
    let c = connect(&d).await;
    let RpcOk::Models { models } = c
        .call(Rpc::ModelList {
            account_id: tandem_proto::AccountId::from_parts(0, [0; 10]),
            harness: Some(tandemd::serve::replay_ref(&fixture)),
        })
        .await
        .unwrap()
    else {
        panic!()
    };
    assert_eq!(models.len(), 1);
    assert_eq!(models[0].id, "fake-large");
    // Without a harness the zero-id alias is account 0 of the first registered harness
    // (M2's accounts), here the only one.
    let RpcOk::Models { models } = c
        .call(Rpc::ModelList {
            account_id: tandem_proto::AccountId::from_parts(0, [0; 10]),
            harness: None,
        })
        .await
        .unwrap()
    else {
        panic!()
    };
    assert_eq!(models[0].id, "fake-large");
}

/// The UI end-to-end fixtures (apps/ui/e2e) load as replay harnesses: every emitted frame
/// decodes as an `AdapterEvent` and every expectation names a command.
#[test]
fn ui_fixtures_load() {
    let dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../fixtures/ui");
    let mut names = Vec::new();
    for entry in std::fs::read_dir(&dir).unwrap() {
        let path = entry.unwrap().path();
        if path.extension().is_some_and(|e| e == "json") {
            tandemd::harness::replay::ReplayHarness::from_file(&path, Default::default())
                .unwrap_or_else(|e| panic!("{}: {e}", path.display()));
            names.push(path.file_stem().unwrap().to_string_lossy().into_owned());
        }
    }
    names.sort();
    assert_eq!(
        names,
        [
            "ui-approvals",
            "ui-direct",
            "ui-queue",
            "ui-short",
            "ui-tour"
        ]
    );
}

/// Review B3: after the first turn the thread's own harness names it; the title is stored and
/// pushed to clients, and a later turn (or a manual rename) is never overwritten.
#[tokio::test]
async fn the_first_turn_names_an_untitled_thread() {
    use tandem_proto::ShellChange;
    use tandemd::harness::fake::FakeHarness;
    let home = tempfile::tempdir().unwrap();
    // The fake answers every turn, the title turn included, with this text.
    let fake = FakeHarness::new(
        Caps::default(),
        vec![FakeHarness::streaming_text(
            "Fix the login redirect",
            2,
            Duration::ZERO,
        )],
    );
    let paths = TandemPaths::new(home.path());
    paths.ensure_dirs().unwrap();
    let cfg = ActorConfig {
        titles_cwd: Some(home.path().join("titles")),
        ..ActorConfig::default()
    };
    let d = open_daemon(&paths, vec![Arc::new(fake)], cfg).unwrap();
    let mut c = connect(&d).await;
    c.call(Rpc::ShellSubscribe).await.unwrap();
    let selection = Selection {
        harness: HarnessRef {
            kind: HarnessKind::Acp,
            agent: Some("fake".into()),
        },
        ..recorder_selection()
    };
    let t = match c
        .call(Rpc::ThreadCreate {
            project_id: None,
            title: None,
            selection: Some(selection),
            worktree: false,
        })
        .await
        .unwrap()
    {
        RpcOk::Thread { thread } => {
            assert_eq!(thread.title, "New thread");
            thread.thread_id
        }
        other => panic!("unexpected {other:?}"),
    };
    c.call(Rpc::TurnSend {
        thread_id: t,
        input: TurnInput {
            text: "the login page redirects in a loop".into(),
            attachments: Vec::new(),
        },
    })
    .await
    .unwrap();
    let pushed = tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            let m = c.next().await.expect("connection open");
            if let ServerMsg::Shell {
                change: ShellChange::ThreadUpsert { thread },
                ..
            } = m.msg
                && thread.thread_id == t
                && thread.title != "New thread"
            {
                return thread.title;
            }
        }
    })
    .await
    .expect("title pushed");
    assert_eq!(pushed, "Fix the login redirect");
    let RpcOk::ThreadPage { threads, .. } = c
        .call(Rpc::ThreadList {
            project_id: None,
            include_archived: false,
            cursor: None,
            limit: None,
        })
        .await
        .unwrap()
    else {
        panic!()
    };
    assert_eq!(threads[0].title, "Fix the login redirect", "stored");
}

/// `threads.recap`: once a thread goes quiet its recap lands on the summary, live and stored,
/// without counting as activity; opening the thread again writes no second one.
#[tokio::test(flavor = "multi_thread")]
async fn a_quiet_thread_gets_a_recap_once() {
    use tandem_proto::ShellChange;
    use tandemd::harness::fake::FakeHarness;
    let home = tempfile::tempdir().unwrap();
    let fake = Arc::new(FakeHarness::new(
        Caps::default(),
        vec![FakeHarness::streaming_text(
            "GOAL: Stop the login loop.\nSTATE: The redirect is fixed.\nNEXT: Review it.",
            2,
            Duration::ZERO,
        )],
    ));
    let paths = TandemPaths::new(home.path());
    paths.ensure_dirs().unwrap();
    let cfg = ActorConfig {
        titles_cwd: Some(home.path().join("titles")),
        recap_delay: Duration::from_millis(50),
        ..ActorConfig::default()
    };
    let d = open_daemon(&paths, vec![fake], cfg).unwrap();
    let mut c = connect(&d).await;
    c.call(Rpc::ShellSubscribe).await.unwrap();
    let selection = Selection {
        harness: HarnessRef {
            kind: HarnessKind::Acp,
            agent: Some("fake".into()),
        },
        ..recorder_selection()
    };
    let RpcOk::Thread { thread } = c
        .call(Rpc::ThreadCreate {
            project_id: None,
            title: Some("Login".into()),
            selection: Some(selection),
            worktree: false,
        })
        .await
        .unwrap()
    else {
        panic!()
    };
    let t = thread.thread_id;
    c.call(Rpc::TurnSend {
        thread_id: t,
        input: TurnInput {
            text: "the login page redirects in a loop".into(),
            attachments: Vec::new(),
        },
    })
    .await
    .unwrap();
    let mut idle_ms = 0;
    let pushed = tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            let m = c.next().await.expect("connection open");
            if let ServerMsg::Shell {
                change: ShellChange::ThreadUpsert { thread },
                ..
            } = m.msg
                && thread.thread_id == t
            {
                if thread.recap.is_some() {
                    return thread;
                }
                idle_ms = thread.updated_ms;
            }
        }
    })
    .await
    .expect("recap pushed");
    let recap = pushed.recap.clone().unwrap();
    assert_eq!(recap.goal, "Stop the login loop.");
    assert_eq!(recap.state, "The redirect is fixed.");
    assert_eq!(recap.next.as_deref(), Some("Review it."));
    assert_eq!(pushed.updated_ms, idle_ms, "a recap is not activity");

    c.call(Rpc::ThreadSelect { thread_id: t }).await.unwrap();
    tokio::time::sleep(Duration::from_millis(400)).await;
    let RpcOk::ThreadPage { threads, .. } = c
        .call(Rpc::ThreadList {
            project_id: None,
            include_archived: false,
            cursor: None,
            limit: None,
        })
        .await
        .unwrap()
    else {
        panic!()
    };
    assert_eq!(threads[0].recap, Some(recap), "stored, and not rewritten");
}
