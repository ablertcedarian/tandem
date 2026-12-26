//! Accounts end to end through an in-process daemon (SPEC §6): shadow homes against a fake
//! default home, sign-in flows run by the daemon with fake `claude`/`codex` CLIs and answered
//! by another client, identity checks, usage meters fed by adapter events, and the two
//! usage-limit actions. Everything lives in a temp dir; the real homes are never touched.

use std::collections::VecDeque;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use futures::future::BoxFuture;
use tandem_proto::{
    AccountId, AccountInfo, AccountKind, AuthState, ErrorCode, HarnessKind, HarnessRef,
    InteractionMode, ItemKind, Rpc, RpcError, RpcOk, RunOutcome, RuntimeMode, Selection, ServerMsg,
    ShellChange, SignInMethod, SignInState, ThreadId, TurnInput, UsageLimitAction, UsageWindow,
};
use tandem_wire::PeerInfo;
use tandem_wire::transport::memory_pair;
use tandemd::Daemon;
use tandemd::accounts::{AccountsConfig, default_account_id, handoff};
use tandemd::actor::task::ActorConfig;
use tandemd::client::{Client, hello};
use tandemd::harness::fake::{FakeHarness, FakeTurn};
use tandemd::harness::{
    AccountHome, AdapterEvent, Caps, Harness, HarnessError, SessionCommand, SessionHandle,
    SessionSpec, TurnOutcome,
};
use tandemd::serve::open_daemon_with;
use tandemd::transport::TandemPaths;

fn claude() -> HarnessRef {
    HarnessRef {
        kind: HarnessKind::Claude,
        agent: None,
    }
}

fn codex() -> HarnessRef {
    HarnessRef {
        kind: HarnessKind::Codex,
        agent: None,
    }
}

fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_millis() as u64
}

/// Registers as Claude, records every `SessionSpec`, and plays one script per opened session.
struct Recorder {
    specs: Arc<Mutex<Vec<SessionSpec>>>,
    scripts: Mutex<VecDeque<Vec<FakeTurn>>>,
    commands: Arc<Mutex<Vec<SessionCommand>>>,
}

impl Harness for Recorder {
    fn harness(&self) -> HarnessRef {
        claude()
    }

    fn capabilities(&self, _account: &AccountInfo) -> Caps {
        Caps::default()
    }

    fn open(&self, spec: SessionSpec) -> BoxFuture<'_, Result<SessionHandle, HarnessError>> {
        self.specs.lock().unwrap().push(spec.clone());
        let turns = self.scripts.lock().unwrap().pop_front().unwrap_or_default();
        let fake = FakeHarness::new(Caps::default(), turns).with_log(self.commands.clone());
        Box::pin(async move { fake.open(spec).await })
    }
}

struct Setup {
    dir: tempfile::TempDir,
    cfg: AccountsConfig,
    daemon: Daemon,
    specs: Arc<Mutex<Vec<SessionSpec>>>,
    commands: Arc<Mutex<Vec<SessionCommand>>>,
}

fn fixture(name: &str) -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests/fixtures/accounts")
        .join(name)
}

fn setup(scripts: Vec<Vec<FakeTurn>>) -> Setup {
    setup_with(scripts, |_| {})
}

fn setup_with(scripts: Vec<Vec<FakeTurn>>, tweak: impl FnOnce(&mut AccountsConfig)) -> Setup {
    use std::os::unix::fs::PermissionsExt;
    let dir = tempfile::tempdir().unwrap();
    let bin = dir.path().join("bin");
    std::fs::create_dir_all(&bin).unwrap();
    for (src, dst) in [("fake-claude", "claude"), ("fake-codex", "codex")] {
        let to = bin.join(dst);
        std::fs::copy(fixture(src), &to).unwrap();
        std::fs::set_permissions(&to, std::fs::Permissions::from_mode(0o755)).unwrap();
    }
    let mut cfg = AccountsConfig::sandboxed(dir.path(), bin.join("claude"), bin.join("codex"));
    tweak(&mut cfg);
    // A fake default home with shared config and a private credential file.
    std::fs::create_dir_all(cfg.claude_shared.join("skills/hello")).unwrap();
    std::fs::write(cfg.claude_shared.join("skills/hello/SKILL.md"), "hi").unwrap();
    std::fs::write(cfg.claude_shared.join("settings.json"), "{}").unwrap();
    std::fs::write(cfg.claude_shared.join(".credentials.json"), "{}").unwrap();
    std::fs::create_dir_all(&cfg.codex_shared).unwrap();
    std::fs::write(cfg.codex_shared.join("config.toml"), "model = \"o3\"\n").unwrap();

    let specs: Arc<Mutex<Vec<SessionSpec>>> = Arc::default();
    let commands: Arc<Mutex<Vec<SessionCommand>>> = Arc::default();
    let recorder: Arc<dyn Harness> = Arc::new(Recorder {
        specs: specs.clone(),
        scripts: Mutex::new(scripts.into()),
        commands: commands.clone(),
    });
    let paths = TandemPaths::new(dir.path().join("tandem"));
    paths.ensure_dirs().unwrap();
    let daemon =
        open_daemon_with(&paths, vec![recorder], ActorConfig::default(), cfg.clone()).unwrap();
    Setup {
        dir,
        cfg,
        daemon,
        specs,
        commands,
    }
}

async fn connect(d: &Daemon) -> Client {
    let (ours, theirs) = memory_pair(64 * 1024);
    let d = d.clone();
    tokio::spawn(async move { d.serve(theirs, PeerInfo::Memory).await });
    Client::connect(ours, hello("test", Vec::new()))
        .await
        .unwrap()
}

async fn add(c: &Client, harness: HarnessRef, label: &str, kind: AccountKind) -> AccountInfo {
    match c
        .call(Rpc::AccountAdd {
            harness,
            label: label.into(),
            kind,
        })
        .await
        .unwrap()
    {
        RpcOk::Account { account } => account,
        other => panic!("unexpected {other:?}"),
    }
}

async fn start(
    c: &Client,
    account_id: AccountId,
    method: SignInMethod,
) -> tandem_proto::SignInChallenge {
    match c
        .call(Rpc::AccountSignInStart { account_id, method })
        .await
        .unwrap()
    {
        RpcOk::SignIn { challenge } => challenge,
        other => panic!("unexpected {other:?}"),
    }
}

async fn complete(
    c: &Client,
    account_id: AccountId,
    flow_id: &str,
    secret: Option<&str>,
) -> Result<AccountInfo, RpcError> {
    c.call(Rpc::AccountSignInComplete {
        account_id,
        flow_id: flow_id.into(),
        secret: secret.map(str::to_owned),
    })
    .await
    .map(|ok| match ok {
        RpcOk::Account { account } => account,
        other => panic!("unexpected {other:?}"),
    })
}

/// The next shell change matching `pred`, skipping others.
async fn shell_change(c: &mut Client, pred: impl Fn(&ShellChange) -> bool) -> ShellChange {
    tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            let r = c.next().await.expect("connection open");
            if let ServerMsg::Shell { change, .. } = r.msg
                && pred(&change)
            {
                return change;
            }
        }
    })
    .await
    .expect("shell change arrived")
}

async fn list(c: &Client) -> Vec<AccountInfo> {
    match c.call(Rpc::AccountList).await.unwrap() {
        RpcOk::Accounts { accounts } => accounts,
        other => panic!("unexpected {other:?}"),
    }
}

#[tokio::test]
async fn claude_account_shadow_home_and_sign_in_answered_by_another_client() {
    let s = setup(Vec::new());
    let mut watcher = connect(&s.daemon).await;
    watcher.call(Rpc::ShellSubscribe).await.unwrap();
    let other = connect(&s.daemon).await;

    let before = list(&other).await;
    assert!(
        before.iter().any(|a| a.is_default
            && a.harness == claude()
            && a.account_id == default_account_id(&claude())),
        "account 0 for Claude is listed: {before:?}"
    );

    let work = add(&other, claude(), "Work", AccountKind::Subscription).await;
    assert_eq!(work.auth, AuthState::SignedOut);
    assert!(matches!(
        shell_change(&mut watcher, |c| matches!(c, ShellChange::AccountUpsert { .. })).await,
        ShellChange::AccountUpsert { account } if account.account_id == work.account_id
    ));

    // Default-private shadow home, linked into the fake default home.
    let home = s
        .cfg
        .shadow_home(HarnessKind::Claude, work.account_id)
        .unwrap();
    assert!(home.starts_with(s.dir.path()));
    assert_eq!(
        std::fs::read_link(home.join("skills")).unwrap(),
        s.cfg.claude_shared.join("skills")
    );
    assert_eq!(
        std::fs::read_link(home.join("settings.json")).unwrap(),
        s.cfg.claude_shared.join("settings.json")
    );
    assert!(std::fs::symlink_metadata(home.join(".credentials.json")).is_err());

    // A sign-in started by one client...
    let ch = start(&other, work.account_id, SignInMethod::Browser).await;
    assert!(ch.paste_back);
    assert!(
        ch.url
            .as_deref()
            .unwrap()
            .starts_with("https://claude.ai/oauth/authorize?fake-")
    );
    // ...is visible to every client, and asking again returns the same flow.
    match shell_change(&mut watcher, |c| matches!(c, ShellChange::SignIn { .. })).await {
        ShellChange::SignIn {
            account_id,
            challenge,
            state,
        } => {
            assert_eq!(account_id, work.account_id);
            assert_eq!(challenge, ch);
            assert_eq!(state, SignInState::Pending);
        }
        _ => unreachable!(),
    }
    assert_eq!(
        start(&watcher, work.account_id, SignInMethod::Browser).await,
        ch
    );

    // The watching client answers with the pasted code.
    let done = complete(
        &watcher,
        work.account_id,
        &ch.flow_id,
        Some("ok:alice@example.com"),
    )
    .await
    .unwrap();
    assert_eq!(done.auth, AuthState::SignedIn);
    assert_eq!(done.identity.as_deref(), Some("alice@example.com"));
    // The CLI ran against the shadow home, not the shared one.
    assert!(home.join("fake-status.json").exists());
    assert!(!s.cfg.claude_shared.join("fake-status.json").exists());
    assert!(matches!(
        shell_change(&mut watcher, |c| matches!(
            c,
            ShellChange::SignIn { state: SignInState::Completed { .. }, .. }
        ))
        .await,
        ShellChange::SignIn { state: SignInState::Completed { identity }, .. }
            if identity.as_deref() == Some("alice@example.com")
    ));
    // A late second answer gets the settled result.
    assert_eq!(
        complete(
            &other,
            work.account_id,
            &ch.flow_id,
            Some("ok:x@example.com")
        )
        .await
        .unwrap()
        .identity
        .as_deref(),
        Some("alice@example.com")
    );

    // The same login on a second account is refused by the identity check.
    let dup = add(&other, claude(), "Work again", AccountKind::Subscription).await;
    let ch2 = start(&other, dup.account_id, SignInMethod::Browser).await;
    let e = complete(
        &other,
        dup.account_id,
        &ch2.flow_id,
        Some("ok:alice@example.com"),
    )
    .await
    .unwrap_err();
    assert_eq!(e.code, ErrorCode::Conflict);
    assert!(
        e.message.contains("already used by account \"Work\""),
        "{e:?}"
    );
    let dup_now = list(&other)
        .await
        .into_iter()
        .find(|a| a.account_id == dup.account_id)
        .unwrap();
    assert_eq!(dup_now.identity, None);
    assert_ne!(dup_now.auth, AuthState::SignedIn);

    // Account 0's login is known only after a probe; the identity check probes it before
    // deciding, so logging a new account into the default subscription is refused too.
    std::fs::write(
        s.cfg.claude_shared.join("fake-status.json"),
        r#"{"loggedIn":true,"authMethod":"claude.ai","email":"dora@example.com"}"#,
    )
    .unwrap();
    let ch_def = start(&other, dup.account_id, SignInMethod::Browser).await;
    let e = complete(
        &other,
        dup.account_id,
        &ch_def.flow_id,
        Some("ok:dora@example.com"),
    )
    .await
    .unwrap_err();
    assert!(e.message.contains("already used by account"), "{e:?}");
    std::fs::remove_file(s.cfg.claude_shared.join("fake-status.json")).unwrap();

    // A wrong code fails the flow with the CLI's message.
    let ch3 = start(&other, dup.account_id, SignInMethod::Browser).await;
    assert_ne!(ch3.flow_id, ch2.flow_id);
    let e = complete(&other, dup.account_id, &ch3.flow_id, Some("nope"))
        .await
        .unwrap_err();
    assert!(e.message.contains("invalid code"), "{e:?}");

    // Device code does not apply to Claude.
    let e = other
        .call(Rpc::AccountSignInStart {
            account_id: dup.account_id,
            method: SignInMethod::DeviceCode,
        })
        .await
        .unwrap_err();
    assert_eq!(e.code, ErrorCode::Unsupported);

    // Accounts survive a restart of the account manager (persisted in the store).
    let paths = TandemPaths::new(s.dir.path().join("tandem"));
    drop(watcher);
    drop(other);
    let reopened = open_daemon_with(&paths, Vec::new(), ActorConfig::default(), s.cfg.clone());
    // The first daemon still holds the store; only check the rows it committed.
    drop(reopened);
    let rows = s.daemon.store().accounts().await.unwrap();
    let w = rows
        .iter()
        .find(|r| r.info.account_id == work.account_id)
        .unwrap();
    assert_eq!(w.info.identity.as_deref(), Some("alice@example.com"));
    assert_eq!(w.home.as_deref(), Some(home.to_str().unwrap()));
}

/// Production refuses extra ACP accounts: they would share account 0's login unnoticed.
#[tokio::test]
async fn extra_acp_accounts_are_refused_in_production() {
    let s = setup_with(Vec::new(), |c| c.extra_acp_accounts = false);
    let c = connect(&s.daemon).await;
    let e = c
        .call(Rpc::AccountAdd {
            harness: HarnessRef {
                kind: HarnessKind::Acp,
                agent: Some("gemini".into()),
            },
            label: "Second".into(),
            kind: AccountKind::Subscription,
        })
        .await
        .unwrap_err();
    assert_eq!(e.code, ErrorCode::Unimplemented);
}

#[tokio::test]
async fn codex_device_code_and_api_keys() {
    let s = setup(Vec::new());
    let c = connect(&s.daemon).await;

    let personal = add(&c, codex(), "Personal", AccountKind::Subscription).await;
    let home = s
        .cfg
        .shadow_home(HarnessKind::Codex, personal.account_id)
        .unwrap();
    let cfg = std::fs::read_to_string(home.join("config.toml")).unwrap();
    assert!(cfg.contains("cli_auth_credentials_store = \"file\""));
    assert!(cfg.contains("mcp_oauth_credentials_store = \"file\""));
    assert!(cfg.contains("model = \"o3\""));
    assert_eq!(
        std::fs::read_link(home.join("sessions")).unwrap(),
        s.cfg.codex_shared.join("sessions")
    );

    let ch = start(&c, personal.account_id, SignInMethod::DeviceCode).await;
    assert_eq!(
        ch.url.as_deref(),
        Some("https://auth.openai.com/codex/device")
    );
    assert_eq!(ch.user_code.as_deref(), Some("ABCD-EFGH2"));
    assert!(!ch.paste_back);
    let fifteen = 15 * 60 * 1000;
    assert!(ch.expires_ms > now_ms() + fifteen - 60_000 && ch.expires_ms <= now_ms() + fifteen);

    // "I entered the code" before the provider approved it: still waiting.
    let early = complete(&c, personal.account_id, &ch.flow_id, None);
    let approve = async {
        tokio::time::sleep(Duration::from_millis(300)).await;
        std::fs::write(
            home.join("approve"),
            r#"{"type":"chatgpt","email":"carol@example.com","planType":"pro"}"#,
        )
        .unwrap();
    };
    let (done, ()) = tokio::join!(early, approve);
    let done = done.unwrap();
    assert_eq!(done.auth, AuthState::SignedIn);
    assert_eq!(done.identity.as_deref(), Some("carol@example.com"));
    assert!(!s.cfg.codex_shared.join("fake-account.json").exists());

    // Codex API key: `codex login --with-api-key` in the account's home.
    let api = add(&c, codex(), "API", AccountKind::ApiKey).await;
    let ch = start(&c, api.account_id, SignInMethod::ApiKey).await;
    assert!(ch.paste_back && ch.url.is_none());
    let done = complete(&c, api.account_id, &ch.flow_id, Some("sk-codex"))
        .await
        .unwrap();
    assert_eq!(done.identity.as_deref(), Some("API key"));
    // A second Codex key account: every key reads "API key", which is not a shared login.
    let api2 = add(&c, codex(), "API 2", AccountKind::ApiKey).await;
    let ch = start(&c, api2.account_id, SignInMethod::ApiKey).await;
    let done = complete(&c, api2.account_id, &ch.flow_id, Some("sk-codex-2"))
        .await
        .unwrap();
    assert_eq!(done.auth, AuthState::SignedIn);

    // Claude API key and headless token: stored 0600 and handed over by file reference.
    let key = add(&c, claude(), "Console", AccountKind::ApiKey).await;
    let ch = start(&c, key.account_id, SignInMethod::ApiKey).await;
    let done = complete(&c, key.account_id, &ch.flow_id, Some("sk-test\n"))
        .await
        .unwrap();
    assert_eq!(done.identity.as_deref(), Some("api_key login"));
    // Two Claude key accounts (method-only identities) are both accepted.
    let key2 = add(&c, claude(), "Console 2", AccountKind::ApiKey).await;
    let ch = start(&c, key2.account_id, SignInMethod::ApiKey).await;
    let done = complete(&c, key2.account_id, &ch.flow_id, Some("sk-other"))
        .await
        .unwrap();
    assert_eq!(done.auth, AuthState::SignedIn);
    let tok = add(&c, claude(), "CI", AccountKind::HeadlessToken).await;
    let ch = start(&c, tok.account_id, SignInMethod::ApiKey).await;
    let done = complete(&c, tok.account_id, &ch.flow_id, Some("oat-1"))
        .await
        .unwrap();
    assert_eq!(done.identity.as_deref(), Some("oauth_token login"));
    // The stored key and token reached the CLI (trimmed): lengths 7, 8 and 5.
    let log = std::fs::read_to_string(s.dir.path().join("bin/auth.log")).unwrap();
    for want in ["key-len7", "key-len8", "tok-len5"] {
        assert!(log.lines().any(|l| l == want), "{want} in {log}");
    }
    let secrets: Vec<_> = std::fs::read_dir(s.cfg.secrets_dir())
        .unwrap()
        .map(|e| e.unwrap().path())
        .collect();
    assert_eq!(secrets.len(), 3);
    for f in &secrets {
        use std::os::unix::fs::PermissionsExt;
        assert_eq!(
            std::fs::metadata(f).unwrap().permissions().mode() & 0o777,
            0o600
        );
    }
    // Secrets never appear in what clients see.
    let listed = format!("{:?}", list(&c).await);
    assert!(!listed.contains("sk-test") && !listed.contains("oat-1"));

    // Removing an account deletes its home and secret, never the shared home.
    c.call(Rpc::AccountRemove {
        account_id: personal.account_id,
    })
    .await
    .unwrap();
    assert!(!home.exists());
    assert!(s.cfg.codex_shared.join("config.toml").exists());
    c.call(Rpc::AccountRemove {
        account_id: key.account_id,
    })
    .await
    .unwrap();
    assert_eq!(std::fs::read_dir(s.cfg.secrets_dir()).unwrap().count(), 2);
    let e = c
        .call(Rpc::AccountRemove {
            account_id: default_account_id(&codex()),
        })
        .await
        .unwrap_err();
    assert_eq!(e.code, ErrorCode::Conflict);
    // A re-sent remove answers from its receipt.
    let op = tandem_proto::OpId::new();
    let rm = Rpc::AccountRemove {
        account_id: api.account_id,
    };
    c.call_with(Some(op), rm.clone()).await.unwrap();
    c.call_with(Some(op), rm).await.unwrap();
}

fn limited_turn(reset_ms: u64) -> FakeTurn {
    FakeTurn {
        events: vec![
            (
                Duration::ZERO,
                AdapterEvent::TurnStarted {
                    native_turn_id: None,
                },
            ),
            (
                Duration::ZERO,
                AdapterEvent::RateLimits {
                    windows: vec![UsageWindow {
                        label: "5h".into(),
                        used_percent: 100,
                        reset_ms: Some(reset_ms),
                    }],
                },
            ),
            (
                Duration::ZERO,
                AdapterEvent::TurnCompleted {
                    outcome: TurnOutcome::UsageLimit {
                        reset_ms: Some(reset_ms),
                    },
                },
            ),
        ],
    }
}

async fn items(c: &Client, thread_id: ThreadId) -> Vec<tandem_proto::ItemSnapshot> {
    match c
        .call(Rpc::ThreadHistory {
            thread_id,
            before_ordinal: u32::MAX as u64,
            limit: 100,
        })
        .await
        .unwrap()
    {
        RpcOk::History { items, .. } => items,
        other => panic!("unexpected {other:?}"),
    }
}

async fn wait_items(
    c: &Client,
    thread_id: ThreadId,
    pred: impl Fn(&[tandem_proto::ItemSnapshot]) -> bool,
) -> Vec<tandem_proto::ItemSnapshot> {
    for _ in 0..200 {
        let it = items(c, thread_id).await;
        if pred(&it) {
            return it;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    panic!(
        "thread never reached the expected state: {:?}",
        items(c, thread_id).await
    );
}

#[tokio::test]
async fn usage_meters_resume_at_reset_and_continue_on_another_account() {
    let reset = now_ms() + 1_500;
    let s = setup(vec![
        vec![
            limited_turn(reset),
            FakeHarness::streaming_text("resumed fine", 1, Duration::from_millis(1)),
        ],
        vec![FakeHarness::streaming_text(
            "hello from B",
            1,
            Duration::from_millis(1),
        )],
    ]);
    let mut c = connect(&s.daemon).await;
    c.call(Rpc::ShellSubscribe).await.unwrap();
    let a0 = default_account_id(&claude());
    // The banner's actions by hand: no automatic switch.
    auto_switch(&c, false).await;

    // Account B, signed in through the fake CLI.
    let b = add(&c, claude(), "B", AccountKind::Subscription).await;
    let ch = start(&c, b.account_id, SignInMethod::Browser).await;
    complete(&c, b.account_id, &ch.flow_id, Some("ok:bob@example.com"))
        .await
        .unwrap();

    let thread_id = match c
        .call(Rpc::ThreadCreate {
            project_id: None,
            title: Some("limits".into()),
            selection: Some(Selection {
                harness: claude(),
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
    {
        RpcOk::Thread { thread } => thread.thread_id,
        other => panic!("unexpected {other:?}"),
    };
    let send = |text: &str| Rpc::TurnSend {
        thread_id,
        input: TurnInput {
            text: text.into(),
            attachments: Vec::new(),
        },
    };
    c.call(send("please do the thing")).await.unwrap();

    // The meter follows the adapter events and is pushed on the shell stream.
    let pushed = shell_change(&mut c, |ch| {
        matches!(ch, ShellChange::Usage { usage } if usage.windows.iter().any(|w| w.label == "limit"))
    })
    .await;
    let ShellChange::Usage { usage } = pushed else {
        unreachable!()
    };
    assert_eq!(usage.account_id, a0);
    let five = usage.windows.iter().find(|w| w.label == "5h").unwrap();
    assert_eq!((five.used_percent, five.reset_ms), (100, Some(reset)));
    match c.call(Rpc::AccountUsage { account_id: a0 }).await.unwrap() {
        RpcOk::Usage { usage: u } => assert_eq!(u.windows, usage.windows),
        other => panic!("unexpected {other:?}"),
    }

    // Account 0's session spawned with no env overrides.
    {
        let specs = s.specs.lock().unwrap();
        assert_eq!(specs.len(), 1);
        assert_eq!(specs[0].account.account_id, a0);
        assert_eq!(specs[0].account.home, AccountHome::Default);
        assert!(specs[0].account.env.is_empty());
    }

    // Arm "resume at reset", withdraw it, arm again; it fires once after the reset.
    let act = |action| Rpc::TurnUsageLimit { thread_id, action };
    let e = c
        .call(act(UsageLimitAction::CancelResume))
        .await
        .unwrap_err();
    assert_eq!(e.code, ErrorCode::NotFound);
    c.call(act(UsageLimitAction::ResumeAtReset)).await.unwrap();
    assert_eq!(s.daemon.accounts().armed_resume(thread_id), Some(reset));
    c.call(act(UsageLimitAction::CancelResume)).await.unwrap();
    assert_eq!(s.daemon.accounts().armed_resume(thread_id), None);
    c.call(act(UsageLimitAction::ResumeAtReset)).await.unwrap();
    let it = wait_items(&c, thread_id, |it| {
        it.iter()
            .any(|i| i.kind == ItemKind::AssistantMessage && i.text == "resumed fine")
    })
    .await;
    assert!(now_ms() >= reset, "resumed before the reset");
    let continues: Vec<_> = it
        .iter()
        .filter(|i| i.kind == ItemKind::UserMessage && i.text == handoff::CONTINUE)
        .collect();
    assert_eq!(continues.len(), 1);

    // Continue on B: refused for the account it already runs on, then a portable handoff.
    let e = c
        .call(act(UsageLimitAction::ContinueOnAccount { account_id: a0 }))
        .await
        .unwrap_err();
    assert_eq!(e.code, ErrorCode::InvalidArgument);
    c.call(act(UsageLimitAction::ContinueOnAccount {
        account_id: b.account_id,
    }))
    .await
    .unwrap();
    let it = wait_items(&c, thread_id, |it| {
        it.iter()
            .any(|i| i.kind == ItemKind::AssistantMessage && i.text == "hello from B")
    })
    .await;
    // Review B4: the transcript shows the request; the new session's first prompt carries the
    // portable handoff (harness::handoff) ahead of it.
    let continues = it
        .iter()
        .filter(|i| i.kind == ItemKind::UserMessage && i.text == handoff::CONTINUE)
        .count();
    assert_eq!(continues, 2);
    let sent: Vec<String> = s
        .commands
        .lock()
        .unwrap()
        .iter()
        .filter_map(|c| match c {
            SessionCommand::SendTurn(t) => Some(t.text.clone()),
            _ => None,
        })
        .collect();
    let handoff_msg = sent.last().unwrap();
    assert!(handoff_msg.starts_with("<tandem-handoff>"), "{handoff_msg}");
    assert!(handoff_msg.contains("Portable handoff"), "{handoff_msg}");
    assert!(handoff_msg.contains("thread_read"), "{handoff_msg}");
    assert!(handoff_msg.contains("please do the thing"), "{handoff_msg}");
    assert!(handoff_msg.contains("resumed fine"), "{handoff_msg}");
    assert!(handoff_msg.ends_with(handoff::CONTINUE), "{handoff_msg}");
    assert!(
        sent[..sent.len() - 1]
            .iter()
            .all(|t| !t.contains("<tandem-handoff>")),
        "only the switch hands off: {sent:?}"
    );

    // B's session spawned in B's shadow home, fresh (no native resume across accounts).
    let specs = s.specs.lock().unwrap().clone();
    assert_eq!(specs.len(), 2);
    let home_b = s
        .cfg
        .shadow_home(HarnessKind::Claude, b.account_id)
        .unwrap();
    assert_eq!(specs[1].account.account_id, b.account_id);
    assert_eq!(specs[1].account.home, AccountHome::Shadow(home_b.clone()));
    assert_eq!(
        specs[1].account.env,
        vec![(
            "CLAUDE_CONFIG_DIR".to_owned(),
            home_b.to_string_lossy().into_owned()
        )]
    );
    assert_eq!(specs[1].resume, None);
    let rows = s
        .daemon
        .store()
        .history(thread_id, u32::MAX as u64, 100)
        .await
        .unwrap();
    assert!(!rows.1);
    let summary = s
        .daemon
        .store()
        .snapshot(thread_id, Default::default())
        .await
        .unwrap()
        .unwrap()
        .thread;
    assert_eq!(summary.selection.account_id, Some(b.account_id));
    let _ = RunOutcome::Completed;
}

async fn auto_switch(c: &Client, on: bool) {
    c.call(Rpc::SettingsSet {
        scope: tandem_proto::SettingsScope::Daemon,
        key: "accounts.auto_switch".into(),
        value: serde_json::json!(on),
    })
    .await
    .unwrap();
}

/// `accounts.auto_switch` (on by default): a run that ends at a usage limit continues on the
/// next signed-in account by itself, with the history handed over; a new prompt on a thread
/// still selected on the limited account goes straight to the next one.
#[tokio::test]
async fn auto_switch_continues_on_the_next_account() {
    let reset = now_ms() + 3_600_000;
    let s = setup(vec![
        vec![limited_turn(reset)],
        vec![FakeHarness::streaming_text(
            "continued on B",
            1,
            Duration::from_millis(1),
        )],
        vec![FakeHarness::streaming_text(
            "second thread on B",
            1,
            Duration::from_millis(1),
        )],
    ]);
    let c = connect(&s.daemon).await;
    let b = add(&c, claude(), "B", AccountKind::Subscription).await;
    let ch = start(&c, b.account_id, SignInMethod::Browser).await;
    complete(&c, b.account_id, &ch.flow_id, Some("ok:bob@example.com"))
        .await
        .unwrap();
    let create = |title: &str| Rpc::ThreadCreate {
        project_id: None,
        title: Some(title.into()),
        selection: Some(Selection {
            harness: claude(),
            account_id: None,
            model: None,
            effort: None,
            mode: RuntimeMode::ApprovalRequired,
            interaction: InteractionMode::Default,
        }),
        worktree: false,
    };
    let id = |ok: RpcOk| match ok {
        RpcOk::Thread { thread } => thread.thread_id,
        other => panic!("unexpected {other:?}"),
    };
    let send = |thread_id: ThreadId, text: &str| Rpc::TurnSend {
        thread_id,
        input: TurnInput {
            text: text.into(),
            attachments: Vec::new(),
        },
    };
    let account_of = |t: ThreadId| {
        let store = s.daemon.store().clone();
        async move {
            store
                .snapshot(t, Default::default())
                .await
                .unwrap()
                .unwrap()
                .thread
                .selection
                .account_id
        }
    };

    // Account 0 runs out: the thread moves to B and carries on there with nobody asking.
    let first = id(c.call(create("first")).await.unwrap());
    c.call(send(first, "please do the thing")).await.unwrap();
    let it = wait_items(&c, first, |it| {
        it.iter()
            .any(|i| i.kind == ItemKind::AssistantMessage && i.text == "continued on B")
    })
    .await;
    assert_eq!(account_of(first).await, Some(b.account_id));
    assert!(
        it.iter()
            .any(|i| i.kind == ItemKind::UserMessage && i.text == handoff::CONTINUE)
    );
    let sent: Vec<String> = s
        .commands
        .lock()
        .unwrap()
        .iter()
        .filter_map(|c| match c {
            SessionCommand::SendTurn(t) => Some(t.text.clone()),
            _ => None,
        })
        .collect();
    let handoff_msg = sent.last().unwrap();
    assert!(handoff_msg.contains("please do the thing"), "{handoff_msg}");

    // A thread still on account 0 switches before its prompt goes out: no failed turn first.
    let second = id(c.call(create("second")).await.unwrap());
    c.call(send(second, "another task")).await.unwrap();
    wait_items(&c, second, |it| {
        it.iter()
            .any(|i| i.kind == ItemKind::AssistantMessage && i.text == "second thread on B")
    })
    .await;
    assert_eq!(account_of(second).await, Some(b.account_id));
    // Account 0 opened one session only (the limited turn); B served both threads.
    let specs = s.specs.lock().unwrap().clone();
    let a0 = default_account_id(&claude());
    assert_eq!(
        specs
            .iter()
            .filter(|sp| sp.account.account_id == a0)
            .count(),
        1
    );
}

/// `accounts.own_login_last`: threads that name no account start on the added one, both when
/// created and when an existing thread switches to that harness; an explicit choice stands.
#[tokio::test]
async fn own_login_last_starts_threads_on_added_accounts() {
    let s = setup(vec![]);
    let c = connect(&s.daemon).await;
    let b = add(&c, claude(), "B", AccountKind::Subscription).await;
    let ch = start(&c, b.account_id, SignInMethod::Browser).await;
    complete(&c, b.account_id, &ch.flow_id, Some("ok:bob@example.com"))
        .await
        .unwrap();
    let create = |harness: HarnessRef, account_id| Rpc::ThreadCreate {
        project_id: None,
        title: Some("t".into()),
        selection: Some(Selection {
            harness,
            account_id,
            model: None,
            effort: None,
            mode: RuntimeMode::ApprovalRequired,
            interaction: InteractionMode::Default,
        }),
        worktree: false,
    };
    let made = |ok: RpcOk| match ok {
        RpcOk::Thread { thread } => thread,
        other => panic!("unexpected {other:?}"),
    };
    // Off by default.
    let t = made(c.call(create(claude(), None)).await.unwrap());
    assert_eq!(t.selection.account_id, None);
    c.call(Rpc::SettingsSet {
        scope: tandem_proto::SettingsScope::Daemon,
        key: "accounts.own_login_last".into(),
        value: serde_json::json!(true),
    })
    .await
    .unwrap();
    let t = made(c.call(create(claude(), None)).await.unwrap());
    assert_eq!(t.selection.account_id, Some(b.account_id));
    let own = default_account_id(&claude());
    let t = made(c.call(create(claude(), Some(own))).await.unwrap());
    assert_eq!(t.selection.account_id, Some(own));
    // A codex thread (no added codex account) switched to claude lands on B.
    let codex = HarnessRef {
        kind: HarnessKind::Codex,
        agent: None,
    };
    let t = made(c.call(create(codex, None)).await.unwrap());
    assert_eq!(t.selection.account_id, None);
    c.call(Rpc::SelectHarness {
        thread_id: t.thread_id,
        harness: claude(),
    })
    .await
    .unwrap();
    let sel = s
        .daemon
        .store()
        .snapshot(t.thread_id, Default::default())
        .await
        .unwrap()
        .unwrap()
        .thread
        .selection;
    assert_eq!(sel.harness, claude());
    assert_eq!(sel.account_id, Some(b.account_id));
}
