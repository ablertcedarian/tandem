//! SPEC §10.6 end to end: the real `tandemd serve` with the real Claude and Codex drivers and
//! `tandem-shim`, on the fake CLIs plus `tests/fixtures/serve/sandbox_probe.py`, which runs
//! inside whatever sandbox the shim applied and records what it could reach:
//! - `~/.tandem` (the store), other accounts' shadow-home credentials, the account secret files
//!   and the other harness's default login are unreadable, while the harness's own login stays
//!   readable and a headless token still arrives on its descriptor (the file itself denied);
//! - the shims' attach keys are unreadable (their names are listable under landlock), so a
//!   harness cannot attach to another thread's shim;
//! - a connection to the daemon socket from the harness process, from a grandchild that
//!   double-forked out of the harness's session, and from a connector that handed its
//!   descriptor to a child and exited before the daemon looked, gets no privileges (every call
//!   `Forbidden`), while the owner's own connection keeps working;
//! - a normal turn still completes on both harnesses.
//!
//! On this machine class the backend is whatever `detect` finds (bubblewrap when it can create
//! user namespaces, else landlock); with bubblewrap the socket is hidden outright.

use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

use serde_json::{Value, json};
use tandem_proto::{
    AccountInfo, AccountKind, ErrorCode, Event, HarnessKind, HarnessRef, InteractionMode, Rpc,
    RpcOk, RunOutcome, RuntimeMode, Selection, ServerMsg, SignInMethod, ThreadId, TurnInput,
};
use tandemd::client::{Client, ThreadView, apply_and_repair, hello};

const DEADLINE: Duration = Duration::from_secs(60);

fn harness(kind: HarnessKind) -> HarnessRef {
    HarnessRef { kind, agent: None }
}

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

fn calls(bin: &Path) -> Vec<Value> {
    std::fs::read_to_string(bin.join("calls.jsonl"))
        .unwrap_or_default()
        .lines()
        .map(|l| serde_json::from_str(l).unwrap())
        .collect()
}

fn probes(bin: &Path, cli: &str) -> Vec<Value> {
    calls(bin)
        .into_iter()
        .filter(|c| c["cli"] == cli && c.get("probe").is_some())
        .collect()
}

/// Kills what the fakes started, the shims and the escaped relays included.
struct Reaper(PathBuf);

impl Drop for Reaper {
    fn drop(&mut self) {
        if std::thread::panicking() {
            for c in calls(&self.0) {
                eprintln!("  {c}");
            }
        }
        for c in calls(&self.0) {
            for key in ["pid", "ppid", "escaped_pid"] {
                if let Some(pid) = c[key].as_u64()
                    && std::fs::read_to_string(format!("/proc/{pid}/cmdline"))
                        .is_ok_and(|cmd| cmd.contains("tandem-shim") || cmd.contains("python"))
                {
                    let _ = Command::new("kill")
                        .arg(pid.to_string())
                        .stderr(Stdio::null())
                        .status();
                }
            }
        }
    }
}

struct Serve {
    child: Child,
    home: PathBuf,
}

impl Serve {
    fn start(home: &Path) -> Self {
        let bin = home.join("bin");
        let child = Command::new(env!("CARGO_BIN_EXE_tandemd"))
            .arg("--home")
            .arg(home.join("tandem"))
            .arg("serve")
            .arg("--shim")
            .arg(shim_binary())
            .arg("--no-systemd-scope")
            .env("HOME", home.join("user"))
            .env("TANDEM_ACCOUNTS_ROOT", home.join("accounts"))
            .env("TANDEM_CLAUDE_BIN", bin.join("claude"))
            .env("TANDEM_CODEX_BIN", bin.join("codex"))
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
        connect_at(&self.home.join("tandem/run/daemon.sock")).await
    }
}

impl Drop for Serve {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

async fn connect_at(socket: &Path) -> Client {
    let start = Instant::now();
    loop {
        match Client::connect_unix(socket, hello("e2e", Vec::new())).await {
            Ok(c) => return c,
            Err(_) if start.elapsed() < Duration::from_secs(20) => {
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
            Err(e) => panic!("could not connect to {}: {e}", socket.display()),
        }
    }
}

async fn create_thread(
    c: &Client,
    kind: HarnessKind,
    account: Option<tandem_proto::AccountId>,
) -> ThreadId {
    let RpcOk::Thread { thread } = c
        .call(Rpc::ThreadCreate {
            project_id: None,
            title: Some("sandbox".into()),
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

/// One turn on a fresh owner connection; asserts it completes.
async fn turn(s: &Serve, t: ThreadId, text: &str) {
    let mut c = s.connect().await;
    let mut view = ThreadView::default();
    c.call(Rpc::Subscribe {
        thread_id: t,
        from_seq: None,
    })
    .await
    .unwrap();
    c.call(Rpc::TurnSend {
        thread_id: t,
        input: TurnInput {
            text: text.into(),
            attachments: Vec::new(),
        },
    })
    .await
    .unwrap();
    let deadline = Instant::now() + DEADLINE;
    let outcome = loop {
        let left = deadline.saturating_duration_since(Instant::now());
        let rx = c.next_within(left).await.expect("turn stalled");
        apply_and_repair(&c, t, &mut view, &rx.msg)
            .await
            .expect("repair");
        if let ServerMsg::Event(env) = &rx.msg
            && let Event::RunCompleted { outcome, .. } = &env.event
        {
            break outcome.clone();
        }
    };
    assert_eq!(
        outcome,
        RunOutcome::Completed,
        "turn {text:?}: {:?}",
        view.texts()
    );
}

async fn wait_for(what: &str, mut cond: impl FnMut() -> bool) {
    let start = Instant::now();
    while !cond() {
        assert!(start.elapsed() < DEADLINE, "timed out waiting for {what}");
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
}

async fn add_token_account(c: &Client, token: &str) -> AccountInfo {
    let RpcOk::Account { account } = c
        .call(Rpc::AccountAdd {
            harness: harness(HarnessKind::Claude),
            label: "CI".into(),
            kind: AccountKind::HeadlessToken,
        })
        .await
        .unwrap()
    else {
        panic!()
    };
    let RpcOk::SignIn { challenge } = c
        .call(Rpc::AccountSignInStart {
            account_id: account.account_id,
            method: SignInMethod::ApiKey,
        })
        .await
        .unwrap()
    else {
        panic!()
    };
    c.call(Rpc::AccountSignInComplete {
        account_id: account.account_id,
        flow_id: challenge.flow_id,
        secret: Some(token.into()),
    })
    .await
    .unwrap();
    account
}

/// A privileged call through the relay `socket` (served by a sandboxed process) must be
/// refused: the daemon sees that process as the peer and downgrades it.
async fn assert_no_privileges(socket: &Path) {
    let c = connect_at(socket).await;
    for rpc in [
        Rpc::ThreadCreate {
            project_id: None,
            title: Some("from the agent".into()),
            selection: None,
            worktree: false,
        },
        Rpc::AccountList,
    ] {
        let err = c
            .call(rpc)
            .await
            .expect_err("an agent process got a privileged answer");
        assert_eq!(err.code, ErrorCode::Forbidden, "{err:?}");
    }
}

/// A path the sandbox denies: under landlock exactly `EACCES`; bubblewrap hides denied
/// directories (`ENOENT`) and covers denied files with `/dev/null` (reads empty).
fn assert_denied(
    backend: tandem_shim::sandbox::SandboxBackend,
    p: &Value,
    path: &Path,
    probe: &Value,
) {
    let got = p["probe"][path.display().to_string()]
        .as_str()
        .unwrap_or_else(|| panic!("{} not probed: {probe}", path.display()));
    match backend {
        tandem_shim::sandbox::SandboxBackend::Landlock => {
            assert_eq!(got, "denied:13", "{}: {probe}", path.display())
        }
        _ => assert!(
            got == "read:" || got.starts_with("denied:"),
            "{}: {probe}",
            path.display()
        ),
    }
}

fn write(path: &Path, text: &str) {
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(path, text).unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn harnesses_are_sandboxed_and_their_process_trees_get_no_privileges() {
    assert!(
        Command::new("python3")
            .arg("--version")
            .stdout(Stdio::null())
            .status()
            .is_ok_and(|s| s.success()),
        "this test needs python3 for the fake CLIs"
    );
    let detection = tandem_shim::sandbox::detect(None);
    let Some(backend) = detection.backend else {
        // Never silently: say why, and fail, since every supported CI machine has one.
        panic!(
            "no sandbox backend on this machine: {}",
            detection.summary()
        );
    };
    eprintln!("sandbox backend: {}", detection.summary());

    let dir = tempfile::tempdir().unwrap();
    let home = std::fs::canonicalize(dir.path()).unwrap();
    let bin = home.join("bin");
    std::fs::create_dir_all(&bin).unwrap();
    let here = Path::new(env!("CARGO_MANIFEST_DIR"));
    for (src, dst) in [
        ("fake_claude.py", "claude"),
        ("fake_codex.py", "codex"),
        ("sandbox_probe.py", "sandbox_probe.py"),
    ] {
        let to = bin.join(dst);
        std::fs::copy(here.join("tests/fixtures/serve").join(src), &to).unwrap();
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&to, std::fs::Permissions::from_mode(0o755)).unwrap();
    }
    let _reaper = Reaper(bin.clone());

    // The secrets a harness must not read, and the logins it must.
    let claude_login = home.join("user/.claude/.credentials.json");
    let codex_login = home.join("user/.codex/auth.json");
    let other_account = home.join("accounts/claude/01OTHERACCOUNT/.credentials.json");
    let secret_file = home.join("accounts/secrets/01OTHERACCOUNT.oauth_token");
    write(&claude_login, "CLAUDE-OWN-LOGIN");
    write(&codex_login, "CODEX-OWN-LOGIN");
    write(&other_account, "OTHER-ACCOUNT-LOGIN");
    write(&secret_file, "OTHER-TOKEN");
    let store_db = home.join("tandem/state/tandem.db");
    // A secret in the daemon's home the escape probe tries to read through the owner's
    // systemd user manager; whether that works at all here, outside any sandbox, decides
    // whether the probe's answer proves anything.
    let escape_secret = home.join("tandem/escape-secret");
    write(&escape_secret, "ESCAPE-SECRET");
    let systemd_run_works = Command::new("systemd-run")
        .args(["--user", "--quiet", "--pipe", "--wait", "--", "cat"])
        .arg(&escape_secret)
        .stdin(Stdio::null())
        .output()
        .is_ok_and(|o| o.status.success() && o.stdout == b"ESCAPE-SECRET");
    let socket = home.join("tandem/run/daemon.sock");
    let shim_dirs = [
        home.join("tandem/run/claude/shims"),
        home.join("tandem/run/codex/shims"),
    ];
    let fixtures = here.join("../../fixtures");
    let write_conf = |extra: &[&Path]| {
        let mut read = vec![
            store_db.clone(),
            claude_login.clone(),
            codex_login.clone(),
            other_account.clone(),
            secret_file.clone(),
        ];
        read.extend(extra.iter().map(|p| p.to_path_buf()));
        std::fs::write(
            bin.join("fake.json"),
            serde_json::to_vec(&json!({
                "claude_fixture": fixtures.join("claude/ok-turn.ndjson"),
                "codex_fixture": fixtures.join("codex/ok-turn.ndjson"),
                "probe": {
                    "read": read,
                    "read_dir": shim_dirs,
                    "socket": socket,
                    "relay_dir": bin,
                    "escape_read": escape_secret,
                },
            }))
            .unwrap(),
        )
        .unwrap();
    };
    write_conf(&[]);

    let serve = Serve::start(&home);
    let owner = serve.connect().await;

    // Claude, account 0: a normal turn works inside the sandbox.
    let t = create_thread(&owner, HarnessKind::Claude, None).await;
    turn(&serve, t, "hi").await;
    wait_for("the claude probe", || !probes(&bin, "claude").is_empty()).await;
    let p = &probes(&bin, "claude")[0];
    eprintln!("claude probe: {p}");
    let got = |path: &Path| {
        p["probe"][path.display().to_string()]
            .as_str()
            .unwrap()
            .to_owned()
    };
    for denied in [&store_db, &other_account, &secret_file, &codex_login] {
        assert_denied(backend, p, denied, p);
    }
    assert_eq!(got(&claude_login), "read:CLAUDE-OWN-LOGIN", "{p}");
    // The shims' attach keys and sandbox specs: names maybe listable, contents never.
    let mut keys = 0;
    for (path, res) in p["probe"].as_object().unwrap() {
        if path.ends_with(".key") || path.ends_with(".sandbox.json") {
            keys += usize::from(path.ends_with(".key"));
            match backend {
                tandem_shim::sandbox::SandboxBackend::Landlock => {
                    assert_eq!(res, "denied:13", "{path}: {p}")
                }
                _ => assert!(res.as_str().unwrap().starts_with("denied:"), "{p}"),
            }
        }
    }
    if backend == tandem_shim::sandbox::SandboxBackend::Landlock {
        assert!(keys >= 1, "the probe saw no shim key to try: {p}");
    }
    if backend == tandem_shim::sandbox::SandboxBackend::Landlock {
        assert_eq!(p["nnp"], "1", "landlock sets no_new_privs: {p}");
        // Landlock cannot mediate connect(2): the trampoline's connect guard refuses it.
        assert_eq!(p["probe"]["connect"], "failed:13", "{p}");
    }
    assert!(
        p["probe"]["connect"]
            .as_str()
            .unwrap()
            .starts_with("failed:"),
        "{p}"
    );
    // `systemd-run --user` would run `cat` outside the sandbox, as the owner.
    let escape = p["probe"]["escape"].as_str().unwrap_or_default();
    assert!(
        !escape.contains("ESCAPE-SECRET"),
        "escaped the sandbox: {p}"
    );
    if systemd_run_works {
        assert!(escape.starts_with("failed:"), "{p}");
    } else {
        eprintln!("no working `systemd-run --user` here: the escape probe proves nothing");
    }
    if p["probe"]["connect"] == "ok" {
        // A backend that let the connect through: the ancestry check must downgrade the
        // harness process and a grandchild that escaped its session.
        assert_no_privileges(&bin.join("relay-claude.sock")).await;
        assert_no_privileges(&bin.join("relay-claude-escaped.sock")).await;
        // The connector is gone (or a zombie) when the daemon resolves the peer: fail closed.
        for _ in 0..3 {
            assert_no_privileges(&bin.join("relay-claude-handoff.sock")).await;
        }
    }
    // The owner's own connection keeps every privilege.
    assert!(matches!(
        owner.call(Rpc::AccountList).await,
        Ok(RpcOk::Accounts { .. })
    ));

    // Codex, account 0: its own login readable, Claude's denied; a turn completes.
    let t = create_thread(&owner, HarnessKind::Codex, None).await;
    turn(&serve, t, "hi").await;
    wait_for("the codex probe", || !probes(&bin, "codex").is_empty()).await;
    let p = &probes(&bin, "codex")[0];
    let got = |path: &Path| {
        p["probe"][path.display().to_string()]
            .as_str()
            .unwrap()
            .to_owned()
    };
    assert_eq!(got(&codex_login), "read:CODEX-OWN-LOGIN", "{p}");
    assert_denied(backend, p, &claude_login, p);
    assert_denied(backend, p, &store_db, p);
    if p["probe"]["connect"] == "ok" {
        assert_no_privileges(&bin.join("relay-codex.sock")).await;
        assert_no_privileges(&bin.join("relay-codex-handoff.sock")).await;
    }

    // A headless-token account: the token file is denied, yet the token arrives on the
    // descriptor the daemon opened, so the harness still authenticates. Its default-home
    // login is someone else's now: denied.
    let tok = add_token_account(&owner, "fd-token-for-the-sandbox").await;
    let token_file = home
        .join("accounts/secrets")
        .join(format!("{}.claude-oauth-token", tok.account_id));
    assert!(
        token_file.exists(),
        "the token is stored at {}",
        token_file.display()
    );
    // The token account's harness probes its own token file too.
    write_conf(&[&token_file]);
    let t = create_thread(&owner, HarnessKind::Claude, Some(tok.account_id)).await;
    turn(&serve, t, "hi").await;
    wait_for("the token account's launch", || {
        probes(&bin, "claude").len() >= 2
    })
    .await;
    let launch = calls(&bin)
        .into_iter()
        .filter(|c| c["cli"] == "claude" && c.get("argv").is_some())
        .find(|c| c["config_dir"].is_string())
        .expect("a launch in the token account's shadow home");
    assert_eq!(launch["token_fd"], "fd-token-for-the-sandbox", "{launch}");
    let p = probes(&bin, "claude").pop().unwrap();
    assert_denied(backend, &p, &claude_login, &p);
    assert_denied(backend, &p, &store_db, &p);
    assert_denied(backend, &p, &token_file, &p);
}

/// SPEC §10.6 "wraps every harness": an ACP agent's `terminal/create` commands run in the
/// agent's own sandbox (the PTY manager starts them, not the shim), so the agent cannot read
/// a denied path through `terminal/output`; and the terminal is a registered agent tree.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn acp_terminal_commands_run_inside_the_agent_sandbox() {
    use std::sync::Arc;
    use tandem_shim::sandbox::SandboxSpec;
    use tandemd::pty::acp::AcpTerminals;
    use tandemd::sandbox::{SpawnRegistry, TerminalSandbox};
    let detection = tandem_shim::sandbox::detect(None);
    let Some(backend) = detection.backend else {
        panic!(
            "no sandbox backend on this machine: {}",
            detection.summary()
        );
    };
    let dir = tempfile::tempdir().unwrap();
    let root = std::fs::canonicalize(dir.path()).unwrap();
    let denied = root.join("tandem");
    let work = root.join("work");
    std::fs::create_dir_all(&denied).unwrap();
    std::fs::create_dir_all(&work).unwrap();
    let secret = denied.join("tandem.db");
    std::fs::write(&secret, "TOP-SECRET-DB").unwrap();
    let spec = SandboxSpec {
        backend,
        deny: vec![denied.clone()],
        deny_connect: vec![],
        writable: vec![work.clone()],
        required: true,
        readable: vec![],
        read_only: vec![],
        deny_unix: vec![],
        allow_unix: vec![],
        deny_abstract: vec![],
    };
    let spec_file = root.join("spec.json");
    spec.write_to(&spec_file).unwrap();
    let sandbox = Arc::new(TerminalSandbox {
        spec,
        spec_file,
        shim: shim_binary(),
    });
    let pty = tandemd::pty::PtyManager::default();
    let run = |sandboxed: bool| {
        let terminals = AcpTerminals::new(Arc::new(pty.clone()), None, work.clone())
            .with_sandbox(sandboxed.then(|| sandbox.clone()));
        let secret = secret.clone();
        async move {
            let created = terminals
                .handle(
                    "terminal/create",
                    json!({"command": "/bin/sh",
                           "args": ["-c", format!("echo pid=$$; cat {}; sleep 0.3", secret.display())]}),
                )
                .await
                .unwrap();
            let tid = created["terminalId"].clone();
            // Registered as an agent tree while it runs.
            let mut registered = None;
            let start = Instant::now();
            while start.elapsed() < Duration::from_secs(5) {
                let out = terminals
                    .handle("terminal/output", json!({"terminalId": tid}))
                    .await
                    .unwrap();
                let text = out["output"].as_str().unwrap_or_default().to_owned();
                if let Some(pid) = text
                    .split("pid=")
                    .nth(1)
                    .and_then(|r| r.split_whitespace().next())
                    .and_then(|p| p.parse::<i32>().ok())
                {
                    registered = Some(tandemd::sandbox::global().ancestor_of(pid).is_some());
                    break;
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
            terminals
                .handle("terminal/wait_for_exit", json!({"terminalId": tid}))
                .await
                .unwrap();
            let out = terminals
                .handle("terminal/output", json!({"terminalId": tid}))
                .await
                .unwrap();
            (out["output"].as_str().unwrap().to_owned(), registered)
        }
    };
    let (plain, _) = run(false).await;
    assert!(plain.contains("TOP-SECRET-DB"), "control run: {plain:?}");
    let (confined, registered) = run(true).await;
    assert!(
        !confined.contains("TOP-SECRET-DB"),
        "the terminal read a denied path: {confined:?}"
    );
    assert!(confined.contains("pid="), "{confined:?}");
    if cfg!(target_os = "linux") {
        assert_eq!(
            registered,
            Some(true),
            "terminal not registered: {confined:?}"
        );
    }
}
