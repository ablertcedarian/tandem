//! `tandemd serve` end to end WITH the real Claude and Codex drivers, on fake CLIs
//! (`tests/fixtures/serve/fake_{claude,codex}.py`) that record their argv, account home,
//! headless token and resumed session to `calls.jsonl`, and speak enough of each protocol:
//! - Claude: resume after an idle unload, a headless-token account (token on a descriptor),
//!   a SIGKILL mid-turn and a graceful restart both re-attaching the shim-held CLI with no new
//!   launch, then a PTY and the MCP gateway working side by side;
//! - Codex: the session of an account whose models were listed first runs on that account's
//!   login (its own app-server), and resumes its thread after an idle unload;
//! - Claude fork rollback: a revert followed by a restart still forks the kept turn's session,
//!   and the fork's own id is what the next restart resumes.

use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

use serde_json::{Value, json};
use tandem_proto::pty_wire::{self, PtyMessage};
use tandem_proto::{
    AccountId, AccountInfo, AccountKind, Event, HarnessKind, HarnessRef, InteractionMode, ItemKind,
    Rpc, RpcOk, RunOutcome, RuntimeMode, Selection, ServerMsg, SignInMethod, ThreadId, TurnInput,
};
use tandemd::client::{ChannelEvent, Client, ThreadView, apply_and_repair, hello};

const DEADLINE: Duration = Duration::from_secs(60);

fn harness(kind: HarnessKind) -> HarnessRef {
    HarnessRef { kind, agent: None }
}

/// `tandem-shim` from this workspace's target dir, rebuilt every time (a no-op when up to
/// date) so a stale binary from an older checkout is never what the test runs.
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

/// The fake CLIs in `<home>/bin`, with their config.
fn install_fakes(home: &Path) -> PathBuf {
    assert!(
        Command::new("python3")
            .arg("--version")
            .stdout(Stdio::null())
            .status()
            .is_ok_and(|s| s.success()),
        "these tests need python3 for the fake CLIs"
    );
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

fn calls(bin: &Path) -> Vec<Value> {
    std::fs::read_to_string(bin.join("calls.jsonl"))
        .unwrap_or_default()
        .lines()
        .map(|l| serde_json::from_str(l).unwrap())
        .collect()
}

/// Launches of `cli` (one entry per process started for a session or app-server).
fn launches(bin: &Path, cli: &str) -> Vec<Value> {
    calls(bin)
        .into_iter()
        .filter(|c| c["cli"] == cli && c.get("argv").is_some())
        .collect()
}

/// The thread id the fake Codex answers `thread/start` with (from its recording).
fn recorded_codex_thread() -> Value {
    let path = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../fixtures/codex/ok-turn.ndjson");
    let text = std::fs::read_to_string(path).unwrap();
    let mut start_id = None;
    for line in text.lines() {
        let d: Value = serde_json::from_str(line).unwrap();
        let f = &d["frame"];
        if f["method"] == "thread/start" {
            start_id = f.get("id").cloned();
        } else if start_id.is_some()
            && f.get("id") == start_id.as_ref()
            && f.get("result").is_some()
        {
            return f["result"]["thread"]["id"].clone();
        }
    }
    panic!("no thread/start in the recording")
}

fn alive(pid: u64) -> bool {
    Path::new(&format!("/proc/{pid}")).exists()
        && !std::fs::read_to_string(format!("/proc/{pid}/stat"))
            .unwrap_or_default()
            .contains(") Z ")
}

struct Serve {
    child: Child,
    home: PathBuf,
}

impl Serve {
    fn start(home: &Path, idle_close_secs: f64) -> Self {
        Self::start_with(home, idle_close_secs, &home.join("bin/codex"))
    }

    fn start_with(home: &Path, idle_close_secs: f64, codex: &Path) -> Self {
        Self::start_args(home, idle_close_secs, codex, &[])
    }

    fn start_args(home: &Path, idle_close_secs: f64, codex: &Path, extra: &[&str]) -> Self {
        let bin = home.join("bin");
        let child = Command::new(env!("CARGO_BIN_EXE_tandemd"))
            .arg("--home")
            .arg(home.join("tandem"))
            .arg("serve")
            .args(extra)
            .arg("--shim")
            .arg(shim_binary())
            .arg("--no-systemd-scope")
            .args([
                "--session-idle-close-secs",
                &idle_close_secs.to_string(),
                "--unload-after-secs",
                "0.5",
            ])
            .env("HOME", home.join("user"))
            .env("TANDEM_ACCOUNTS_ROOT", home.join("accounts"))
            .env("TANDEM_CLAUDE_BIN", bin.join("claude"))
            .env("TANDEM_CODEX_BIN", codex)
            .env_remove("CLAUDE_CODE_OAUTH_TOKEN")
            .env_remove("ANTHROPIC_API_KEY")
            .env_remove("CODEX_HOME")
            .env_remove("CLAUDE_CONFIG_DIR")
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::inherit())
            .spawn()
            .expect("spawn tandemd");
        Self {
            child,
            home: home.to_owned(),
        }
    }

    async fn connect(&self) -> Client {
        let socket = self.home.join("tandem/run/daemon.sock");
        let start = Instant::now();
        loop {
            match Client::connect_unix(&socket, hello("e2e", Vec::new())).await {
                Ok(c) => return c,
                Err(_) if start.elapsed() < Duration::from_secs(20) => {
                    tokio::time::sleep(Duration::from_millis(20)).await;
                }
                Err(e) => panic!("could not connect: {e}"),
            }
        }
    }

    /// SIGKILL: nothing gets to flush, close sessions or say goodbye.
    fn kill(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }

    /// SIGTERM and wait for the exit.
    fn stop(&mut self) {
        let pid = self.child.id().to_string();
        Command::new("kill").args(["-TERM", &pid]).status().unwrap();
        let start = Instant::now();
        while self.child.try_wait().unwrap().is_none() {
            assert!(
                start.elapsed() < Duration::from_secs(20),
                "tandemd ignored SIGTERM"
            );
            std::thread::sleep(Duration::from_millis(20));
        }
    }
}

impl Drop for Serve {
    fn drop(&mut self) {
        self.kill();
    }
}

/// Kills what the fakes started (CLIs held by shims outlive the daemon by design).
struct Reaper(PathBuf);

impl Drop for Reaper {
    fn drop(&mut self) {
        if std::thread::panicking() {
            eprintln!("fake CLI calls:");
            for c in calls(&self.0) {
                eprintln!("  {c}");
            }
        }
        for c in calls(&self.0) {
            let (Some(pid), ppid) = (c["pid"].as_u64(), c["ppid"].as_u64()) else {
                continue;
            };
            if let Some(ppid) = ppid
                && std::fs::read_to_string(format!("/proc/{ppid}/comm"))
                    .is_ok_and(|n| n.trim() == "tandem-shim")
            {
                let _ = Command::new("kill")
                    .arg(ppid.to_string())
                    .stderr(Stdio::null())
                    .status();
            }
            if alive(pid) {
                let _ = Command::new("kill")
                    .arg(pid.to_string())
                    .stderr(Stdio::null())
                    .status();
            }
        }
    }
}

/// Stops the shims serving sockets under a test home (the real codex logs no pids).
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
            if args.first().is_some_and(|a| a.ends_with("tandem-shim"))
                && args.iter().any(|a| a.starts_with(&home))
            {
                let _ = Command::new("kill")
                    .arg(p.file_name())
                    .stderr(Stdio::null())
                    .status();
            }
        }
    }
}

async fn create_thread(c: &Client, kind: HarnessKind, account: Option<AccountId>) -> ThreadId {
    let RpcOk::Thread { thread } = c
        .call(Rpc::ThreadCreate {
            project_id: None,
            title: Some("e2e".into()),
            selection: Some(Selection {
                harness: harness(kind),
                account_id: account,
                model: None,
                effort: None,
                mode: RuntimeMode::ApprovalRequired,
                interaction: InteractionMode::Default,
            }),
            worktree: false,
        })
        .await
        .unwrap()
    else {
        panic!()
    };
    thread.thread_id
}

fn run_completed(msg: &ServerMsg) -> Option<RunOutcome> {
    match msg {
        ServerMsg::Event(env) => match &env.event {
            Event::RunCompleted { outcome, .. } => Some(outcome.clone()),
            _ => None,
        },
        _ => None,
    }
}

/// Follows `t` on `c` until `stop` holds for the view and the message just applied.
async fn follow(
    c: &mut Client,
    t: ThreadId,
    view: &mut ThreadView,
    mut stop: impl FnMut(&ThreadView, &ServerMsg) -> bool,
) {
    let deadline = Instant::now() + DEADLINE;
    loop {
        let left = deadline.saturating_duration_since(Instant::now());
        let rx = c.next_within(left).await.unwrap_or_else(|| {
            panic!(
                "stalled at seq {}; texts {:?}",
                view.head_seq.0,
                view.texts()
            )
        });
        apply_and_repair(c, t, view, &rx.msg).await.expect("repair");
        if stop(view, &rx.msg) {
            return;
        }
    }
}

/// Subscribes from now (a snapshot, then live events).
async fn subscribe(c: &Client, t: ThreadId) {
    c.call(Rpc::Subscribe {
        thread_id: t,
        from_seq: None,
    })
    .await
    .unwrap();
}

async fn send(c: &Client, t: ThreadId, text: &str) {
    c.call(Rpc::TurnSend {
        thread_id: t,
        input: TurnInput {
            text: text.into(),
            attachments: Vec::new(),
        },
    })
    .await
    .unwrap();
}

/// Follows until the next run completes; returns its outcome.
async fn until_run_completes(c: &mut Client, t: ThreadId, view: &mut ThreadView) -> RunOutcome {
    let mut outcome = None;
    follow(c, t, view, |_, msg| {
        outcome = run_completed(msg);
        outcome.is_some()
    })
    .await;
    outcome.unwrap()
}

/// Runs one turn on a fresh connection; returns the answer. The connection is dropped after,
/// so the thread may go idle and unload.
async fn turn(s: &Serve, t: ThreadId, text: &str) -> String {
    let mut c = s.connect().await;
    let mut view = ThreadView::default();
    subscribe(&c, t).await;
    send(&c, t, text).await;
    let outcome = until_run_completes(&mut c, t, &mut view).await;
    assert_eq!(
        outcome,
        RunOutcome::Completed,
        "turn {text:?}: texts {:?}",
        view.texts()
    );
    c.call(Rpc::Unsubscribe { thread_id: t }).await.unwrap();
    view.texts().last().unwrap().1.clone()
}

async fn wait_for(what: &str, mut cond: impl FnMut() -> bool) {
    let start = Instant::now();
    while !cond() {
        assert!(start.elapsed() < DEADLINE, "timed out waiting for {what}");
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
}

async fn add_account(c: &Client, kind: HarnessKind, label: &str, k: AccountKind) -> AccountInfo {
    let RpcOk::Account { account } = c
        .call(Rpc::AccountAdd {
            harness: harness(kind),
            label: label.into(),
            kind: k,
        })
        .await
        .unwrap()
    else {
        panic!()
    };
    account
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn claude_resumes_uses_token_accounts_and_reattaches_across_restarts() {
    let home = tempfile::tempdir().unwrap();
    let bin = install_fakes(home.path());
    let _reaper = Reaper(bin.clone());
    let mut s = Serve::start(home.path(), 0.3);
    let c = s.connect().await;
    let t = create_thread(&c, HarnessKind::Claude, None).await;

    // 1. A new conversation, then (after the session idles out and the actor unloads) a
    // resume of it by id.
    assert_eq!(turn(&s, t, "hi").await, "ok");
    let first = launches(&bin, "claude");
    assert_eq!(first.len(), 1, "{first:?}");
    assert_eq!(first[0]["resume"], Value::Null);
    let session = first[0]["session"].as_str().unwrap().to_owned();
    let pid = first[0]["pid"].as_u64().unwrap();
    wait_for("the idle session to close", || !alive(pid)).await;
    tokio::time::sleep(Duration::from_millis(1200)).await; // past --unload-after-secs
    assert_eq!(turn(&s, t, "again").await, "ok");
    let l = launches(&bin, "claude");
    assert_eq!(l.len(), 2);
    assert_eq!(l[1]["resume"].as_str(), Some(session.as_str()), "{l:?}");

    // 2. A headless-token account, its models listed first: the session runs in the
    // account's own config dir with the token on a descriptor, never in the environment.
    let tok = add_account(&c, HarnessKind::Claude, "CI", AccountKind::HeadlessToken).await;
    let RpcOk::SignIn { challenge } = c
        .call(Rpc::AccountSignInStart {
            account_id: tok.account_id,
            method: SignInMethod::ApiKey,
        })
        .await
        .unwrap()
    else {
        panic!()
    };
    c.call(Rpc::AccountSignInComplete {
        account_id: tok.account_id,
        flow_id: challenge.flow_id,
        secret: Some("fake-token-for-tests".into()),
    })
    .await
    .unwrap();
    c.call(Rpc::ModelList {
        account_id: tok.account_id,
        harness: Some(harness(HarnessKind::Claude)),
    })
    .await
    .unwrap();
    c.call(Rpc::SelectAccount {
        thread_id: t,
        account_id: tok.account_id,
    })
    .await
    .unwrap();
    assert_eq!(turn(&s, t, "on the token account").await, "ok");
    let l = launches(&bin, "claude");
    assert_eq!(l.len(), 3, "{l:?}");
    let third = &l[2];
    assert_eq!(third["token_fd"], "fake-token-for-tests", "{third}");
    assert_eq!(
        third["token_env"], false,
        "the token is not in the environment"
    );
    let dir = third["config_dir"]
        .as_str()
        .expect("a config dir of its own");
    assert!(
        dir.starts_with(home.path().join("accounts").to_str().unwrap()),
        "{dir}"
    );
    assert_eq!(
        third["resume"],
        Value::Null,
        "another account's conversation is its own"
    );

    // 3. SIGKILL mid-turn: the CLI lives on in its shim; the next daemon re-attaches, replays
    // what it had not committed, and the turn finishes once, with no new launch.
    let mut a = s.connect().await;
    let mut view = ThreadView::default();
    subscribe(&a, t).await;
    send(&a, t, "slow please").await;
    follow(&mut a, t, &mut view, |v, _| {
        v.texts()
            .last()
            .is_some_and(|(_, t, _)| t.contains("first half"))
    })
    .await;
    tokio::time::sleep(Duration::from_millis(300)).await;
    drop(a);
    s.kill();
    let held = l[2]["pid"].as_u64().unwrap();
    assert!(alive(held), "the CLI outlives a killed daemon");
    let mut s = Serve::start(home.path(), 30.0);
    let mut a = s.connect().await;
    let mut view = ThreadView::default();
    subscribe(&a, t).await;
    std::fs::write(bin.join("release"), b"").unwrap();
    let outcome = until_run_completes(&mut a, t, &mut view).await;
    assert_eq!(outcome, RunOutcome::Completed, "{:?}", view.texts());
    assert_eq!(view.texts().last().unwrap().1, "first half, second half");
    assert_eq!(
        launches(&bin, "claude").len(),
        3,
        "re-attached, not relaunched"
    );
    drop(a);

    // 4. A graceful restart while the session is open: the same CLI answers the next turn.
    s.stop();
    assert!(alive(held), "the CLI outlives a stopped daemon");
    let s = Serve::start(home.path(), 30.0);
    assert_eq!(turn(&s, t, "after restart").await, "ok");
    assert_eq!(
        launches(&bin, "claude").len(),
        3,
        "re-attached, not relaunched"
    );
    let answered_by = calls(&bin)
        .into_iter()
        .rfind(|c| c["turn"] == "after restart")
        .unwrap();
    assert_eq!(answered_by["pid"].as_u64(), Some(held));

    // 5. A terminal and the MCP gateway alive together on this daemon.
    let mut p = s.connect().await;
    let RpcOk::Pty { pty } = p
        .call(Rpc::PtyOpen {
            thread_id: None,
            cwd: Some(home.path().display().to_string()),
            cols: 80,
            rows: 24,
        })
        .await
        .unwrap()
    else {
        panic!()
    };
    let channel = match p.next_channel_within(DEADLINE).await.expect("pty channel") {
        ChannelEvent::Opened { channel, .. } => channel,
        other => panic!("{other:?}"),
    };
    let t2 = create_thread(&p, HarnessKind::Claude, None).await;
    let answer = turn(&s, t2, "mcp tools?").await;
    let n: usize = answer
        .strip_prefix("tools=")
        .unwrap_or_else(|| panic!("the gateway answered: {answer}"))
        .parse()
        .unwrap();
    assert!(n > 0, "tandem's own tools are listed");
    p.call(Rpc::PtyInput {
        pty_id: pty.pty_id,
        data: "echo pty-$((6*7))\r".into(),
    })
    .await
    .unwrap();
    let mut raw = Vec::new();
    let deadline = Instant::now() + DEADLINE;
    while !String::from_utf8_lossy(&raw).contains("pty-42") {
        let left = deadline.saturating_duration_since(Instant::now());
        match p.next_channel_within(left).await.expect("pty output") {
            ChannelEvent::Data {
                channel: ch,
                payload,
            } if ch == channel => {
                if let PtyMessage::Output(d) = pty_wire::decode(&payload).unwrap() {
                    raw.extend_from_slice(d);
                }
                p.channel_consumed(ch, payload.len());
            }
            _ => {}
        }
    }
}

/// Runs one turn on a fresh connection and returns its outcome, whatever it is.
async fn turn_outcome(s: &Serve, t: ThreadId, text: &str) -> RunOutcome {
    let mut c = s.connect().await;
    let mut view = ThreadView::default();
    subscribe(&c, t).await;
    send(&c, t, text).await;
    let outcome = until_run_completes(&mut c, t, &mut view).await;
    c.call(Rpc::Unsubscribe { thread_id: t }).await.unwrap();
    outcome
}

/// Waits until the thread's CLI (launch `n`) has exited and its actor unloaded, so the next
/// turn opens a new session.
async fn until_unloaded(bin: &Path, n: usize) {
    let l = launches(bin, "claude");
    let pid = l[n]["pid"].as_u64().unwrap();
    wait_for("the idle session to close", || !alive(pid)).await;
    tokio::time::sleep(Duration::from_millis(1200)).await; // past --unload-after-secs
}

/// A resume that fails without Claude saying the conversation is gone (a crash at startup)
/// keeps the id; "No conversation found" forgets it and the next turn starts a new one.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn claude_forgets_only_a_conversation_it_no_longer_has() {
    let home = tempfile::tempdir().unwrap();
    let bin = install_fakes(home.path());
    let _reaper = Reaper(bin.clone());
    let s = Serve::start(home.path(), 0.3);
    let c = s.connect().await;
    let t = create_thread(&c, HarnessKind::Claude, None).await;
    assert_eq!(turn(&s, t, "hi").await, "ok");
    let session = launches(&bin, "claude")[0]["session"]
        .as_str()
        .unwrap()
        .to_owned();
    until_unloaded(&bin, 0).await;

    std::fs::write(bin.join("crash_once"), b"").unwrap();
    assert!(matches!(
        turn_outcome(&s, t, "crashes").await,
        RunOutcome::Failed { .. }
    ));
    assert_eq!(turn(&s, t, "after the crash").await, "ok");
    let l = launches(&bin, "claude");
    assert_eq!(l.len(), 3, "{l:?}");
    assert_eq!(l[1]["resume"].as_str(), Some(session.as_str()));
    assert_eq!(
        l[2]["resume"].as_str(),
        Some(session.as_str()),
        "a crash keeps the conversation"
    );
    until_unloaded(&bin, 2).await;

    std::fs::write(bin.join("forgotten"), session.as_bytes()).unwrap();
    assert!(matches!(
        turn_outcome(&s, t, "gone").await,
        RunOutcome::Failed { .. }
    ));
    assert_eq!(turn(&s, t, "fresh").await, "ok");
    let l = launches(&bin, "claude");
    assert_eq!(l.len(), 5, "{l:?}");
    assert_eq!(l[3]["resume"].as_str(), Some(session.as_str()));
    assert_eq!(l[4]["resume"], Value::Null, "a new conversation: {l:?}");

    // An API-key account: the key reaches the CLI on a descriptor, never in the environment
    // its tool commands inherit (review A5).
    let key = add_account(&c, HarnessKind::Claude, "Console", AccountKind::ApiKey).await;
    let RpcOk::SignIn { challenge } = c
        .call(Rpc::AccountSignInStart {
            account_id: key.account_id,
            method: SignInMethod::ApiKey,
        })
        .await
        .unwrap()
    else {
        panic!()
    };
    c.call(Rpc::AccountSignInComplete {
        account_id: key.account_id,
        flow_id: challenge.flow_id,
        secret: Some("fake-key-for-tests".into()),
    })
    .await
    .unwrap();
    c.call(Rpc::SelectAccount {
        thread_id: t,
        account_id: key.account_id,
    })
    .await
    .unwrap();
    assert_eq!(turn(&s, t, "on the key account").await, "ok");
    let last = launches(&bin, "claude").pop().unwrap();
    assert_eq!(last["api_key_fd"], "fake-key-for-tests", "{last}");
    assert_eq!(
        last["api_key_env"], false,
        "the key is not in the environment"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn codex_runs_on_the_selected_login_and_resumes_its_thread() {
    let home = tempfile::tempdir().unwrap();
    let bin = install_fakes(home.path());
    let _reaper = Reaper(bin.clone());
    let mut s = Serve::start(home.path(), 0.3);
    let c = s.connect().await;
    let b = add_account(&c, HarnessKind::Codex, "second", AccountKind::Subscription).await;
    let RpcOk::Models { models } = c
        .call(Rpc::ModelList {
            account_id: b.account_id,
            harness: Some(harness(HarnessKind::Codex)),
        })
        .await
        .unwrap()
    else {
        panic!()
    };
    assert!(!models.is_empty());
    let listed_under = calls(&bin)
        .into_iter()
        .rfind(|c| c["method"] == "model/list")
        .unwrap()["codex_home"]
        .clone();
    assert!(
        listed_under
            .as_str()
            .is_some_and(|h| h.starts_with(home.path().join("accounts").to_str().unwrap())),
        "account B's models come from B's home: {listed_under}"
    );

    let t = create_thread(&c, HarnessKind::Codex, Some(b.account_id)).await;
    assert_eq!(turn(&s, t, "hi").await, "ok");
    let on_b = |method: &str| {
        calls(&bin)
            .into_iter()
            .filter(|c| c["method"] == method)
            .collect::<Vec<_>>()
    };
    let started = on_b("thread/start");
    assert_eq!(started.len(), 1, "{started:?}");
    assert_eq!(
        started[0]["codex_home"], listed_under,
        "the session runs on B's login"
    );
    assert_eq!(on_b("turn/start")[0]["codex_home"], listed_under);
    // The default account's app-server (pre-warmed) is another process on another home.
    let homes: std::collections::HashSet<String> = launches(&bin, "codex")
        .iter()
        .map(|l| l["codex_home"].to_string())
        .collect();
    assert!(homes.len() >= 2, "one app-server per login: {homes:?}");

    // After an idle unload the thread resumes its Codex conversation.
    tokio::time::sleep(Duration::from_millis(1500)).await;
    assert_eq!(turn(&s, t, "again").await, "ok");
    let resumed = on_b("thread/resume");
    assert_eq!(resumed.len(), 1, "{:?}", calls(&bin));
    assert_eq!(resumed[0]["params"]["threadId"], recorded_codex_thread());
    assert_eq!(resumed[0]["codex_home"], listed_under);

    // A turn running when the daemon dies: the next daemon re-attaches the app-server and
    // interrupts the turn no session follows any more, instead of letting it edit on
    // unsupervised after the run was settled as interrupted (review A6).
    let a = s.connect().await;
    subscribe(&a, t).await;
    send(&a, t, "slow please").await;
    wait_for("the slow turn to start", || {
        calls(&bin).iter().any(|c| {
            c["method"] == "turn/start" && c["params"]["input"][0]["text"] == "slow please"
        })
    })
    .await;
    tokio::time::sleep(Duration::from_millis(300)).await;
    drop(a);
    // An account whose models were never listed and that no thread uses yet.
    let idle = add_account(&c, HarnessKind::Codex, "third", AccountKind::Subscription).await;
    let servers_before = launches(&bin, "codex");
    s.kill();
    let s = Serve::start(home.path(), 30.0);
    let _c = s.connect().await;
    // Every Codex account is pre-warmed at startup, not only the default one.
    let accounts_dir = home.path().join("accounts").display().to_string();
    wait_for("the idle account's app-server to be pre-warmed", || {
        launches(&bin, "codex").len() > servers_before.len()
    })
    .await;
    let new: Vec<Value> = launches(&bin, "codex").split_off(servers_before.len());
    assert_eq!(
        new.len(),
        1,
        "only the never-started account launches: {new:?}"
    );
    let idle_home = new[0]["codex_home"].as_str().unwrap();
    assert!(
        idle_home.starts_with(&accounts_dir) && new[0]["codex_home"] != listed_under,
        "{idle_home} is account {}'s own home",
        idle.account_id
    );
    wait_for("the orphaned turn to be interrupted", || {
        calls(&bin).iter().any(|c| {
            c["method"] == "turn/interrupt"
                && c["codex_home"] == listed_under
                && c["params"]["threadId"] == recorded_codex_thread()
        })
    })
    .await;
    assert_eq!(
        launches(&bin, "codex").len(),
        servers_before.len() + 1,
        "re-attached to the running app-servers, not relaunched"
    );
    assert_eq!(turn(&s, t, "after the restart").await, "ok");
}

/// The orphaned-turn interrupt against a REAL `codex app-server` (set `TANDEM_REAL_CODEX` to
/// the binary, e.g. the 0.173 test copy). The model provider is a local server that accepts
/// the turn's request and never answers, so the turn stays in progress across a SIGKILL of the
/// daemon; the next daemon must interrupt it, which makes Codex drop the request.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "needs a real codex binary in TANDEM_REAL_CODEX"]
async fn real_codex_orphaned_turn_is_interrupted_after_a_restart() {
    let Some(codex) = std::env::var_os("TANDEM_REAL_CODEX").map(PathBuf::from) else {
        eprintln!("TANDEM_REAL_CODEX is not set");
        return;
    };
    let home = tempfile::tempdir().unwrap();
    let bin = install_fakes(home.path());
    let _reaper = Reaper(bin.clone());
    let _shims = ShimReaper(home.path().to_owned());
    let model = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = model.local_addr().unwrap().port();
    let codex_home = home.path().join("user/.codex");
    std::fs::create_dir_all(&codex_home).unwrap();
    std::fs::write(
        codex_home.join("config.toml"),
        format!(
            "model = \"mock-model\"\nmodel_provider = \"mock\"\n\n[model_providers.mock]\n\
             name = \"mock\"\nbase_url = \"http://127.0.0.1:{port}/v1\"\nwire_api = \"responses\"\n\
             experimental_bearer_token = \"not-a-secret\"\n"
        ),
    )
    .unwrap();
    // Requests to the model: (connection, whether the client has closed it).
    let (seen_tx, mut seen) = tokio::sync::mpsc::unbounded_channel::<&'static str>();
    tokio::spawn(async move {
        loop {
            let Ok((mut conn, _)) = model.accept().await else {
                return;
            };
            let seen_tx = seen_tx.clone();
            tokio::spawn(async move {
                use tokio::io::AsyncReadExt;
                let mut buf = vec![0u8; 65536];
                let mut head = Vec::new();
                loop {
                    match conn.read(&mut buf).await {
                        Ok(0) | Err(_) => {
                            if head.starts_with(b"POST") {
                                let _ = seen_tx.send("closed");
                            }
                            return;
                        }
                        Ok(n) => {
                            let first = head.is_empty();
                            head.extend_from_slice(&buf[..n]);
                            if first && head.starts_with(b"POST") {
                                let _ = seen_tx.send("request");
                            }
                        }
                    }
                }
            });
        }
    });
    let mut s = Serve::start_with(home.path(), 30.0, &codex);
    let c = s.connect().await;
    let t = create_thread(&c, HarnessKind::Codex, None).await;
    subscribe(&c, t).await;
    send(&c, t, "hi").await;
    let first = tokio::time::timeout(DEADLINE, seen.recv()).await.unwrap();
    assert_eq!(first, Some("request"), "the turn reached the model");
    drop(c);
    s.kill();
    let s = Serve::start_with(home.path(), 30.0, &codex);
    let _c = s.connect().await;
    let closed = tokio::time::timeout(DEADLINE, async {
        while let Some(ev) = seen.recv().await {
            if ev == "closed" {
                return true;
            }
        }
        false
    })
    .await
    .expect("the orphaned turn was not interrupted");
    assert!(closed);
}

fn git_repo(dir: &Path) {
    std::fs::create_dir_all(dir).unwrap();
    std::fs::write(dir.join("README"), "fork rollback\n").unwrap();
    for args in [
        &["init", "-q"][..],
        &["add", "README"],
        &["commit", "-q", "-m", "init"],
    ] {
        let ok = Command::new("git")
            .args([
                "-c",
                "user.name=test",
                "-c",
                "user.email=test@example.com",
                "-c",
                "commit.gpgsign=false",
                "-c",
                "init.defaultBranch=main",
            ])
            .args(args)
            .current_dir(dir)
            .status()
            .unwrap();
        assert!(ok.success(), "git {args:?}");
    }
}

/// Waits until no Claude CLI the fakes started is alive (sessions closed, nothing held).
async fn until_no_claude(bin: &Path) {
    let pids: Vec<u64> = launches(bin, "claude")
        .iter()
        .filter_map(|l| l["pid"].as_u64())
        .collect();
    wait_for("every Claude session to close", || {
        pids.iter().all(|p| !alive(*p))
    })
    .await;
}

/// fix-sessions with fix-rollback-handoff: a Claude revert forks the kept turn's session when
/// the next session opens, even across a daemon restart in between (the fork point is stored);
/// the fork runs under a fresh id, which is stored once it ran a turn, so the next restart
/// resumes the fork, never the reverted session.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn claude_fork_rollback_and_its_resume_survive_restarts() {
    let home = tempfile::tempdir().unwrap();
    let bin = install_fakes(home.path());
    let _reaper = Reaper(bin.clone());
    let repo = home.path().join("repo");
    git_repo(&repo);
    let mut s = Serve::start(home.path(), 0.3);
    let c = s.connect().await;
    let RpcOk::Project { project } = c
        .call(Rpc::ProjectCreate {
            path: repo.display().to_string(),
            name: None,
        })
        .await
        .unwrap()
    else {
        panic!()
    };
    let RpcOk::Thread { thread } = c
        .call(Rpc::ThreadCreate {
            project_id: Some(project.project_id),
            title: Some("fork".into()),
            selection: Some(Selection {
                harness: harness(HarnessKind::Claude),
                account_id: None,
                model: None,
                effort: None,
                mode: RuntimeMode::ApprovalRequired,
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
    let checkpoint = |n: u32| {
        let c = &c;
        async move {
            for _ in 0..800 {
                let RpcOk::Checkpoints { checkpoints } =
                    c.call(Rpc::GitCheckpoints { thread_id: t }).await.unwrap()
                else {
                    panic!()
                };
                if checkpoints.iter().any(|cp| cp.ordinal == n) {
                    return;
                }
                tokio::time::sleep(Duration::from_millis(25)).await;
            }
            panic!("checkpoint {n} never appeared");
        }
    };
    assert_eq!(turn(&s, t, "one").await, "ok");
    checkpoint(1).await;
    assert_eq!(turn(&s, t, "two").await, "ok");
    checkpoint(2).await;
    let source = launches(&bin, "claude")[0]["session"]
        .as_str()
        .unwrap()
        .to_owned();
    let transcript = home
        .path()
        .join(format!("user/.claude/projects/fake/{source}.jsonl"));
    let kept: String = std::fs::read_to_string(&transcript)
        .unwrap()
        .lines()
        .map(|l| serde_json::from_str::<Value>(l).unwrap())
        .find(|v| v["type"] == "assistant")
        .map(|v| v["uuid"].as_str().unwrap().to_owned())
        .expect("turn one's assistant message");

    // Revert to after turn one, then restart before the next turn.
    let r = c
        .call(Rpc::GitRevert {
            thread_id: t,
            to_ordinal: 1,
        })
        .await
        .unwrap();
    assert!(matches!(r, RpcOk::Ack { .. }), "{r:?}");
    drop(c);
    until_no_claude(&bin).await;
    s.stop();
    let mut s = Serve::start(home.path(), 0.3);
    assert_eq!(turn(&s, t, "three").await, "ok");
    let l = launches(&bin, "claude");
    let fork = l.last().unwrap();
    assert_eq!(fork["resume"].as_str(), Some(source.as_str()), "{fork}");
    assert_eq!(fork["fork_at"].as_str(), Some(kept.as_str()), "{fork}");
    let forked = fork["session"].as_str().unwrap().to_owned();
    assert_ne!(forked, source, "the fork runs under a new id");
    let argv: Vec<&str> = fork["argv"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(Value::as_str)
        .collect();
    assert!(argv.contains(&"--fork-session"), "{argv:?}");

    // The fork's id is what the thread resumes after the next restart.
    until_no_claude(&bin).await;
    s.stop();
    let s = Serve::start(home.path(), 0.3);
    assert_eq!(turn(&s, t, "four").await, "ok");
    let l = launches(&bin, "claude");
    let last = l.last().unwrap();
    assert_eq!(last["resume"].as_str(), Some(forked.as_str()), "{last}");
    assert_eq!(last["fork_at"], Value::Null, "{last}");
}

/// M5 base over the real binary: `serve` creates the daemon's key files (0600 in a 0700 dir),
/// announces the key-derived `daemon_id` in `Welcome` and keeps it across a restart; the relay
/// RPCs reach the relay track's handler (`Unimplemented` until it lands); `blob.put` takes the
/// thread scope non-owners will need.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn m5_base_identity_relay_route_and_scoped_blobs() {
    use std::os::unix::fs::PermissionsExt;
    let home = tempfile::tempdir().unwrap();
    let bin = install_fakes(home.path());
    let _reaper = Reaper(bin.clone());
    let mut s = Serve::start(home.path(), 0.3);
    let c = s.connect().await;
    let keys = home.path().join("tandem/keys");
    let mode = |p: &Path| std::fs::metadata(p).unwrap().permissions().mode() & 0o777;
    assert_eq!(mode(&keys), 0o700);
    assert_eq!(mode(&keys.join("daemon.ed25519")), 0o600);
    assert_eq!(mode(&keys.join("daemon.x25519")), 0o600);
    let seed: [u8; 32] = std::fs::read(keys.join("daemon.ed25519"))
        .unwrap()
        .try_into()
        .unwrap();
    let public = ed25519_dalek::SigningKey::from_bytes(&seed)
        .verifying_key()
        .to_bytes();
    let daemon_id = tandem_proto::relay::daemon_id_for(&public);
    assert_eq!(c.welcome.daemon_id, daemon_id);

    // The relay RPCs belong to the relay track (tests/relay_serve.rs asserts them); here only
    // that the base route answers.
    let _ = c.call(Rpc::RelayStatus).await;
    let _ = c.call(Rpc::RelayGrant).await;

    let t = create_thread(&c, HarnessKind::Claude, None).await;
    let ok = c
        .call(Rpc::BlobPut {
            mime: "text/plain".into(),
            data_base64: "aGk=".into(),
            thread_id: Some(t),
        })
        .await
        .unwrap();
    assert!(matches!(ok, RpcOk::Blob { .. }), "{ok:?}");

    drop(c);
    s.stop();
    let s = Serve::start(home.path(), 0.3);
    let c = s.connect().await;
    assert_eq!(
        c.welcome.daemon_id, daemon_id,
        "daemon_id must survive a restart"
    );
}

/// M5 wire track: the real binary negotiates the channel plan and zstd with a client that
/// offers them (and nothing with one that does not), and a Claude turn, a secret-class call and
/// replies all work over both. Every other test in this file also runs over the plan + zstd,
/// since `hello()` offers both by default.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn m5_wire_channel_plan_and_zstd_over_real_serve() {
    let home = tempfile::tempdir().unwrap();
    let bin = install_fakes(home.path());
    let _reaper = Reaper(bin.clone());
    let s = Serve::start(home.path(), 30.0);
    let socket = home.path().join("tandem/run/daemon.sock");

    // New client: both caps agreed.
    let mut c = s.connect().await;
    assert_eq!(c.welcome.caps, ["channels.v1", "zstd"]);
    assert!(c.compressed());
    let t = create_thread(&c, HarnessKind::Claude, None).await;
    let mut view = ThreadView::default();
    subscribe(&c, t).await;
    send(&c, t, "hello over channels").await;
    assert_eq!(
        until_run_completes(&mut c, t, &mut view).await,
        RunOutcome::Completed
    );
    // A secret-class call travels on channel 0 and is processed (its result is not secret).
    c.call(Rpc::McpSecretSet {
        name: "wire-test".into(),
        value: Some("v".into()),
    })
    .await
    .unwrap();
    let stats = c.wire_stats();
    assert!(
        stats.read > 0 && stats.compressed_in > 0,
        "the client compressed its calls: {stats:?}"
    );

    // Pre-M5 client on the same daemon: nothing negotiated, the same calls still work.
    let mut legacy_hello = hello("legacy", Vec::new());
    legacy_hello.caps.clear();
    let mut old = Client::connect_unix(&socket, legacy_hello).await.unwrap();
    assert!(old.welcome.caps.is_empty());
    assert!(!old.compressed());
    let mut view = ThreadView::default();
    subscribe(&old, t).await;
    send(&old, t, "hello on channel zero").await;
    assert_eq!(
        until_run_completes(&mut old, t, &mut view).await,
        RunOutcome::Completed
    );
    assert_eq!(old.wire_stats().compressed_in, 0);
    // Only zstd without the plan: nothing (zstd rides on the plan).
    let mut z = hello("zstd-only", Vec::new());
    z.caps = vec!["zstd".into()];
    let zc = Client::connect_unix(&socket, z).await.unwrap();
    assert!(zc.welcome.caps.is_empty());
}

/// The real binary mints verifiable pairing and invite links once `relay.url` is set, keeps
/// device and audit state across a restart, and refuses role-tampered invite creation.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn m5_trust_links_and_audit_through_real_serve() {
    use data_encoding::BASE64URL_NOPAD;
    use ed25519_dalek::Verifier;
    use tandem_proto::relay::{GRANT_CONTEXT, GrantClaims, GrantKind};
    let home = tempfile::tempdir().unwrap();
    let bin = install_fakes(home.path());
    let _reaper = Reaper(bin.clone());
    let mut s = Serve::start(home.path(), 0.3);
    let c = s.connect().await;
    let err = c
        .call(Rpc::PairingStart { name_hint: None })
        .await
        .unwrap_err();
    assert_eq!(
        err.code,
        tandem_proto::ErrorCode::Conflict,
        "needs relay.url: {err:?}"
    );
    c.call(Rpc::SettingsSet {
        scope: tandem_proto::SettingsScope::Daemon,
        key: "relay.url".into(),
        value: json!("wss://relay.example"),
    })
    .await
    .unwrap();
    let seed: [u8; 32] = std::fs::read(home.path().join("tandem/keys/daemon.ed25519"))
        .unwrap()
        .try_into()
        .unwrap();
    let verifying = ed25519_dalek::SigningKey::from_bytes(&seed).verifying_key();
    let check_grant = |g: &str, kind: GrantKind, id: &str| {
        let (head, sig) = g.split_once('.').unwrap();
        let claims: GrantClaims =
            serde_json::from_slice(&BASE64URL_NOPAD.decode(head.as_bytes()).unwrap()).unwrap();
        assert_eq!((claims.kind, claims.id.as_str()), (kind, id));
        assert_eq!(claims.d, c.welcome.daemon_id);
        let sig: [u8; 64] = BASE64URL_NOPAD
            .decode(sig.as_bytes())
            .unwrap()
            .try_into()
            .unwrap();
        let msg = [GRANT_CONTEXT, head.as_bytes()].concat();
        verifying
            .verify(&msg, &ed25519_dalek::Signature::from_bytes(&sig))
            .expect("signed by the daemon key");
    };
    let fragment = |link: &str| -> Value {
        let f = link.split_once('#').unwrap().1;
        serde_json::from_slice(&BASE64URL_NOPAD.decode(f.as_bytes()).unwrap()).unwrap()
    };

    let RpcOk::PairingOffer { offer } =
        c.call(Rpc::PairingStart { name_hint: None }).await.unwrap()
    else {
        panic!("offer")
    };
    let p = fragment(&offer.link);
    assert!(offer.link.starts_with("tandem://pair#"));
    assert_eq!(p["relay"], "wss://relay.example");
    assert_eq!(
        BASE64URL_NOPAD
            .decode(p["s"].as_str().unwrap().as_bytes())
            .unwrap()
            .len(),
        32
    );
    check_grant(
        p["g"].as_str().unwrap(),
        GrantKind::Pairing,
        &offer.pairing_id.to_string(),
    );

    let t = create_thread(&c, HarnessKind::Claude, None).await;
    let RpcOk::Invite { invite } = c
        .call(Rpc::InviteCreate {
            threads: vec![t],
            role: tandem_proto::Role::Commenter,
            max_uses: 3,
            ttl_secs: 3600,
            knock: false,
        })
        .await
        .unwrap()
    else {
        panic!("invite")
    };
    let link = invite.link.clone().unwrap();
    assert!(
        link.starts_with("tandem://join#"),
        "no guest origin set: {link}"
    );
    let i = fragment(&link);
    assert_eq!(i["role"], "commenter");
    check_grant(
        i["g"].as_str().unwrap(),
        GrantKind::Invite,
        &invite.invite_id.to_string(),
    );
    let err = c
        .call(Rpc::InviteCreate {
            threads: vec![t],
            role: tandem_proto::Role::Driver,
            max_uses: 1,
            ttl_secs: 60,
            knock: false,
        })
        .await
        .unwrap_err();
    assert_eq!(err.code, tandem_proto::ErrorCode::InvalidArgument);

    drop(c);
    s.stop();
    let s = Serve::start(home.path(), 0.3);
    let c = s.connect().await;
    let RpcOk::Invites { invites } = c.call(Rpc::InviteList).await.unwrap() else {
        panic!("invites")
    };
    assert_eq!(invites.len(), 1, "invites survive a restart");
    assert!(invites[0].link.is_none(), "the secret is never shown again");
    let RpcOk::Audit { entries, .. } = c
        .call(Rpc::AuditList {
            thread_id: None,
            before: None,
            limit: None,
        })
        .await
        .unwrap()
    else {
        panic!("audit")
    };
    assert!(
        entries
            .iter()
            .any(|e| e.action == tandem_proto::AuditAction::InviteCreated)
    );
    let RpcOk::Devices { devices } = c.call(Rpc::DeviceList).await.unwrap() else {
        panic!("devices")
    };
    assert!(devices.is_empty());
}

/// M6 fork and aside over the Claude driver: `thread.fork` at turn one's reply makes a linked
/// thread holding turn one only, whose first session forks the parent's conversation after
/// that reply; `thread.aside` answers from a throwaway fork of the thread's latest turn that
/// leaves no item in the thread and no transcript behind.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn claude_thread_fork_and_aside_fork_natively() {
    let home = tempfile::tempdir().unwrap();
    let bin = install_fakes(home.path());
    let _reaper = Reaper(bin.clone());
    let s = Serve::start(home.path(), 0.3);
    let c = s.connect().await;
    let RpcOk::Thread { thread } = c
        .call(Rpc::ThreadCreate {
            project_id: None,
            title: Some("parent".into()),
            selection: Some(Selection {
                harness: harness(HarnessKind::Claude),
                account_id: None,
                model: None,
                effort: None,
                mode: RuntimeMode::ApprovalRequired,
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
    assert_eq!(turn(&s, t, "one").await, "ok");
    assert_eq!(turn(&s, t, "two").await, "ok");
    let source = launches(&bin, "claude")[0]["session"]
        .as_str()
        .unwrap()
        .to_owned();
    let transcript = home
        .path()
        .join(format!("user/.claude/projects/fake/{source}.jsonl"));
    let assistants: Vec<String> = std::fs::read_to_string(&transcript)
        .unwrap()
        .lines()
        .map(|l| serde_json::from_str::<Value>(l).unwrap())
        .filter(|v| v["type"] == "assistant")
        .map(|v| v["uuid"].as_str().unwrap().to_owned())
        .collect();
    assert_eq!(assistants.len(), 2, "{assistants:?}");
    let history = |thread_id| {
        let c = &c;
        async move {
            let RpcOk::History { items, .. } = c
                .call(Rpc::ThreadHistory {
                    thread_id,
                    before_ordinal: u64::MAX,
                    limit: 100,
                })
                .await
                .unwrap()
            else {
                panic!()
            };
            items
        }
    };
    let parent_items = history(t).await;
    let reply_one = parent_items
        .iter()
        .find(|i| i.kind == ItemKind::AssistantMessage)
        .unwrap()
        .item_id;

    // Fork at turn one's reply: turn one is copied, turn two is not.
    let RpcOk::Forked {
        thread: fork,
        prompt: None,
    } = c
        .call(Rpc::ThreadFork {
            thread_id: t,
            item_id: Some(reply_one),
        })
        .await
        .unwrap()
    else {
        panic!()
    };
    assert_eq!(fork.parent_thread_id, Some(t));
    assert_eq!(fork.title, "parent (fork)");
    assert_eq!(fork.selection.harness, thread.selection.harness);
    let copied = history(fork.thread_id).await;
    let kinds: Vec<_> = copied.iter().map(|i| (i.ordinal, i.kind)).collect();
    assert_eq!(
        kinds,
        [(0, ItemKind::UserMessage), (1, ItemKind::AssistantMessage)]
    );
    assert_eq!(copied[0].text, "one");
    assert!(copied.iter().all(|i| i.run_id.is_none()));

    // Its first turn forks the parent's conversation after turn one.
    assert_eq!(turn(&s, fork.thread_id, "three").await, "ok");
    let l = launches(&bin, "claude");
    let first = l.last().unwrap();
    assert_eq!(first["resume"].as_str(), Some(source.as_str()), "{first}");
    assert_eq!(
        first["fork_at"].as_str(),
        Some(assistants[0].as_str()),
        "{first}"
    );
    assert_eq!(history(fork.thread_id).await.len(), 4);
    assert_eq!(
        history(t).await.len(),
        parent_items.len(),
        "the parent is untouched"
    );

    // Aside on the parent: a throwaway fork after turn two, nothing written to the thread.
    let r = c
        .call(Rpc::ThreadAside {
            thread_id: t,
            text: "btw?".into(),
        })
        .await
        .unwrap();
    assert_eq!(
        r,
        RpcOk::Aside {
            text: "ok".into(),
            native: true
        }
    );
    let l = launches(&bin, "claude");
    let aside = l.last().unwrap();
    assert_eq!(aside["resume"].as_str(), Some(source.as_str()), "{aside}");
    assert_eq!(
        aside["fork_at"].as_str(),
        Some(assistants[1].as_str()),
        "{aside}"
    );
    let argv: Vec<&str> = aside["argv"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(Value::as_str)
        .collect();
    assert!(argv.contains(&"--no-session-persistence"), "{argv:?}");
    assert!(argv.contains(&"--fork-session"), "{argv:?}");
    assert_eq!(history(t).await.len(), parent_items.len());

    // Forking at turn two's prompt keeps turn one and offers the prompt back.
    let prompt_two = parent_items
        .iter()
        .filter(|i| i.kind == ItemKind::UserMessage)
        .nth(1)
        .unwrap()
        .item_id;
    let r = c
        .call(Rpc::ThreadFork {
            thread_id: t,
            item_id: Some(prompt_two),
        })
        .await
        .unwrap();
    let RpcOk::Forked {
        thread: at_two,
        prompt,
    } = r
    else {
        panic!("{r:?}")
    };
    assert_eq!(prompt.as_deref(), Some("two"));
    assert_eq!(history(at_two.thread_id).await.len(), 2);

    // Forking the whole thread keeps both turns.
    let RpcOk::Forked { thread: whole, .. } = c
        .call(Rpc::ThreadFork {
            thread_id: t,
            item_id: None,
        })
        .await
        .unwrap()
    else {
        panic!()
    };
    assert_eq!(history(whole.thread_id).await.len(), parent_items.len());
}
