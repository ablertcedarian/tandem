//! `tandem`: a small command-line client of the daemon (create threads, send turns, tail a
//! thread's stream, manage accounts). It speaks the same protocol as the UI, over the owner's unix socket.

use std::io::Write;
use std::path::PathBuf;
use std::time::Duration;

use anyhow::{Context, bail};
use clap::{Parser, Subcommand};
use tandem_proto::{
    AccountId, AccountKind, ApprovalDecision, Event, HarnessKind, HarnessRef, RequestAnswer,
    RequestKind, ResumeCursor, Rpc, RpcOk, RunOutcome, RuntimeMode, Selection, Seq, ServerMsg,
    SignInMethod, ThreadId, TurnInput,
};
use tandem_wire::UnixTransport;
use tandemd::client::{Client, ThreadView, apply_and_repair, hello};
use tandemd::transport::{TandemPaths, connect_or_start};

#[derive(Debug, Parser)]
#[command(name = "tandem", version, about = "tandem command-line client")]
struct Cli {
    /// State directory (default: $TANDEM_HOME or ~/.tandem).
    #[arg(long, global = true, env = "TANDEM_HOME")]
    home: Option<PathBuf>,
    /// Socket path; with an explicit socket the daemon is never started.
    #[arg(long, global = true)]
    socket: Option<PathBuf>,
    #[command(subcommand)]
    command: Cmd,
}

#[derive(Debug, Subcommand)]
enum Cmd {
    #[command(subcommand)]
    Thread(ThreadCmd),
    #[command(subcommand)]
    Account(AccountCmd),
    /// Send a prompt to a thread (prints the accepted user-message id).
    Send {
        thread: ThreadId,
        text: String,
        /// Then tail the thread until it is idle again.
        #[arg(long)]
        wait: bool,
        #[command(flatten)]
        tail: TailArgs,
    },
    /// Print a thread's stream: durable events on stderr, live text on stdout.
    Tail {
        thread: ThreadId,
        #[command(flatten)]
        tail: TailArgs,
    },
}

#[derive(Debug, Subcommand)]
enum ThreadCmd {
    /// Create a scratch thread and print its id.
    Create {
        #[arg(long)]
        title: Option<String>,
        /// Harness as `kind` or `kind:agent` (for example `acp:replay:short-chat`).
        #[arg(long)]
        harness: Option<String>,
        #[arg(long, value_enum, default_value = "approval-required")]
        mode: Mode,
    },
    /// List threads.
    List {
        #[arg(long)]
        archived: bool,
    },
}

#[derive(Debug, Subcommand)]
enum AccountCmd {
    /// List accounts: id, harness, auth state, label, identity.
    List,
    /// Add an account (prints its id); sign in with `tandem account login`.
    Add {
        /// `claude` or `codex`.
        harness: String,
        label: String,
        #[arg(long, value_enum, default_value = "subscription")]
        kind: Kind,
    },
    /// Sign an account in through the daemon: prints the URL (and code) to open anywhere,
    /// then reads the pasted code, or waits for Enter after a device code was approved.
    /// API keys and tokens are read from stdin and never echoed.
    Login {
        account: AccountId,
        #[arg(long, value_enum, default_value = "browser")]
        method: Method,
    },
    /// Remove an account and its shadow home.
    Remove { account: AccountId },
    /// Print an account's usage meters.
    Usage { account: AccountId },
}

#[derive(Debug, Clone, Copy, clap::ValueEnum)]
enum Kind {
    Subscription,
    ApiKey,
    HeadlessToken,
}

#[derive(Debug, Clone, Copy, clap::ValueEnum)]
enum Method {
    Browser,
    DeviceCode,
    ApiKey,
}

#[derive(Debug, Clone, Copy, clap::ValueEnum)]
enum Mode {
    ApprovalRequired,
    AutoAcceptEdits,
    Auto,
    FullAccess,
}

impl From<Mode> for RuntimeMode {
    fn from(m: Mode) -> Self {
        match m {
            Mode::ApprovalRequired => Self::ApprovalRequired,
            Mode::AutoAcceptEdits => Self::AutoAcceptEdits,
            Mode::Auto => Self::Auto,
            Mode::FullAccess => Self::FullAccess,
        }
    }
}

#[derive(Debug, Clone, clap::Args)]
struct TailArgs {
    /// Replay durable events after this seq (default: start from a snapshot).
    #[arg(long)]
    from_seq: Option<u64>,
    /// Exit once a run completed and the thread is idle.
    #[arg(long)]
    until_idle: bool,
    /// Accept every approval request as it opens (for scripted runs against fake harnesses).
    #[arg(long)]
    approve: bool,
    /// Give up after this many seconds without any message.
    #[arg(long, default_value_t = 600)]
    idle_timeout: u64,
}

fn parse_harness(s: &str) -> anyhow::Result<HarnessRef> {
    let (kind, agent) = match s.split_once(':') {
        Some((k, a)) => (k, Some(a.to_owned())),
        None => (s, None),
    };
    let kind: HarnessKind = serde_json::from_value(serde_json::Value::String(kind.into()))
        .with_context(|| format!("unknown harness kind {kind:?}"))?;
    Ok(HarnessRef { kind, agent })
}

async fn connect(cli: &Cli, resume: Vec<ResumeCursor>) -> anyhow::Result<Client> {
    let hello = hello("tandem-cli", resume);
    let transport = match &cli.socket {
        Some(s) => UnixTransport::connect(s).await?,
        None => {
            let paths = match &cli.home {
                Some(h) => TandemPaths::new(h),
                None => TandemPaths::from_env()?,
            };
            connect_or_start(&paths, &paths.socket()).await?
        }
    };
    Ok(Client::connect(transport, hello).await?)
}

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    let cli = Cli::parse();
    match &cli.command {
        Cmd::Thread(ThreadCmd::Create {
            title,
            harness,
            mode,
        }) => {
            let client = connect(&cli, Vec::new()).await?;
            let selection = match harness {
                Some(h) => Some(Selection {
                    harness: parse_harness(h)?,
                    account_id: None,
                    model: None,
                    effort: None,
                    mode: (*mode).into(),
                    interaction: Default::default(),
                }),
                None => None,
            };
            let ok = client
                .call(Rpc::ThreadCreate {
                    project_id: None,
                    title: title.clone(),
                    selection,
                    worktree: false,
                })
                .await?;
            let RpcOk::Thread { thread } = ok else {
                bail!("unexpected reply {ok:?}");
            };
            println!("{}", thread.thread_id);
        }
        Cmd::Account(cmd) => account(&cli, cmd).await?,
        Cmd::Thread(ThreadCmd::List { archived }) => {
            let client = connect(&cli, Vec::new()).await?;
            let ok = client
                .call(Rpc::ThreadList {
                    project_id: None,
                    include_archived: *archived,
                    cursor: None,
                    limit: None,
                })
                .await?;
            let RpcOk::ThreadPage { threads, .. } = ok else {
                bail!("unexpected reply {ok:?}");
            };
            for t in threads {
                println!(
                    "{}\t{:?}\tseq {}\t{}",
                    t.thread_id, t.status, t.head_seq.0, t.title
                );
            }
        }
        Cmd::Send {
            thread,
            text,
            wait,
            tail,
        } => {
            let mut client = connect(&cli, Vec::new()).await?;
            if *wait {
                // Subscribe first so nothing the turn produces is missed.
                client
                    .call(Rpc::Subscribe {
                        thread_id: *thread,
                        from_seq: tail.from_seq.map(Seq),
                    })
                    .await?;
            }
            let ok = client
                .call(Rpc::TurnSend {
                    thread_id: *thread,
                    input: TurnInput {
                        text: text.clone(),
                        attachments: Vec::new(),
                    },
                })
                .await?;
            if let RpcOk::TurnAccepted { item_id, queued } = ok {
                eprintln!(
                    "accepted {item_id}{}",
                    if queued { " (queued)" } else { "" }
                );
            }
            if *wait {
                let tail = TailArgs {
                    until_idle: true,
                    ..tail.clone()
                };
                follow(&mut client, *thread, &tail).await?;
            }
        }
        Cmd::Tail { thread, tail } => {
            let mut client = connect(&cli, Vec::new()).await?;
            client
                .call(Rpc::Subscribe {
                    thread_id: *thread,
                    from_seq: tail.from_seq.map(Seq),
                })
                .await?;
            follow(&mut client, *thread, tail).await?;
        }
    }
    Ok(())
}

/// Prints the stream of `thread` as it arrives, repairing gaps the way every client must.
async fn follow(client: &mut Client, thread: ThreadId, args: &TailArgs) -> anyhow::Result<()> {
    let mut view = ThreadView::default();
    let mut printed = std::collections::HashMap::<tandem_proto::ItemId, usize>::new();
    let mut stdout = std::io::stdout();
    let mut seen_run = false;
    loop {
        let Some(rx) = client
            .next_within(Duration::from_secs(args.idle_timeout))
            .await
        else {
            bail!(
                "no message for {} s (or the connection closed)",
                args.idle_timeout
            );
        };
        let msg = rx.msg;
        apply_and_repair(client, thread, &mut view, &msg).await?;
        // Text is printed from the view, so repairs and resyncs never print twice.
        for (item_id, text, _) in view.texts() {
            let done = printed.entry(item_id).or_default();
            if text.len() > *done && text.is_char_boundary(*done) {
                stdout.write_all(&text.as_bytes()[*done..])?;
                stdout.flush()?;
                *done = text.len();
            }
        }
        match &msg {
            ServerMsg::Event(env) => {
                eprintln!("[{}] {}", env.seq.0, env.event.type_name());
                match &env.event {
                    Event::RunStarted { .. } => seen_run = true,
                    Event::RequestOpened { request } if args.approve => {
                        let fits = !matches!(
                            request.kind,
                            RequestKind::UserInput | RequestKind::McpElicitation
                        );
                        if fits {
                            client
                                .call(Rpc::RequestAnswer {
                                    thread_id: thread,
                                    request_id: request.request_id,
                                    answer: RequestAnswer::Approval {
                                        decision: ApprovalDecision::Accept,
                                        feedback: None,
                                    },
                                })
                                .await?;
                        }
                    }
                    Event::ItemCompleted { .. } => println!(),
                    Event::ThreadNotice { level, message } => eprintln!("  {level:?}: {message}"),
                    Event::RunCompleted { outcome, .. } => {
                        if let RunOutcome::Failed { message } = outcome {
                            eprintln!("run failed: {message}");
                        }
                        if args.until_idle && seen_run {
                            return Ok(());
                        }
                    }
                    _ => {}
                }
            }
            ServerMsg::Snapshot { snapshot } => {
                eprintln!("[snapshot] head seq {}", snapshot.thread.head_seq.0);
                if snapshot.active_run.is_some() {
                    seen_run = true;
                }
            }
            ServerMsg::Resync { from_seq, .. } => eprintln!("[resync from {}]", from_seq.0),
            ServerMsg::Goaway(g) => bail!("daemon closed the connection: {:?}", g.reason),
            _ => {}
        }
    }
}

async fn account(cli: &Cli, cmd: &AccountCmd) -> anyhow::Result<()> {
    let client = connect(cli, Vec::new()).await?;
    match cmd {
        AccountCmd::List => {
            let ok = client.call(Rpc::AccountList).await?;
            let RpcOk::Accounts { accounts } = ok else {
                bail!("unexpected reply {ok:?}");
            };
            for a in accounts {
                println!(
                    "{}\t{:?}{}\t{:?}\t{}{}\t{}",
                    a.account_id,
                    a.harness.kind,
                    a.harness.agent.map(|g| format!(":{g}")).unwrap_or_default(),
                    a.auth,
                    a.label,
                    if a.is_default { " (default)" } else { "" },
                    a.identity.unwrap_or_default()
                );
            }
        }
        AccountCmd::Add {
            harness,
            label,
            kind,
        } => {
            let kind = match kind {
                Kind::Subscription => AccountKind::Subscription,
                Kind::ApiKey => AccountKind::ApiKey,
                Kind::HeadlessToken => AccountKind::HeadlessToken,
            };
            let ok = client
                .call(Rpc::AccountAdd {
                    harness: parse_harness(harness)?,
                    label: label.clone(),
                    kind,
                })
                .await?;
            let RpcOk::Account { account } = ok else {
                bail!("unexpected reply {ok:?}");
            };
            println!("{}", account.account_id);
        }
        AccountCmd::Login { account, method } => {
            let method = match method {
                Method::Browser => SignInMethod::Browser,
                Method::DeviceCode => SignInMethod::DeviceCode,
                Method::ApiKey => SignInMethod::ApiKey,
            };
            let ok = client
                .call(Rpc::AccountSignInStart {
                    account_id: *account,
                    method,
                })
                .await?;
            let RpcOk::SignIn { challenge } = ok else {
                bail!("unexpected reply {ok:?}");
            };
            if let Some(url) = &challenge.url {
                eprintln!("Open: {url}");
            }
            if let Some(code) = &challenge.user_code {
                eprintln!("Code: {code}");
            }
            let secret = if challenge.paste_back {
                eprint!(
                    "{}",
                    if method == SignInMethod::ApiKey {
                        "Key (read from stdin, not echoed): "
                    } else {
                        "Paste the code shown after sign-in: "
                    }
                );
                std::io::stderr().flush()?;
                let mut line = String::new();
                std::io::stdin().read_line(&mut line)?;
                Some(line.trim().to_owned())
            } else {
                eprint!("Press Enter once the code is approved: ");
                std::io::stderr().flush()?;
                let mut line = String::new();
                std::io::stdin().read_line(&mut line)?;
                None
            };
            let ok = client
                .call(Rpc::AccountSignInComplete {
                    account_id: *account,
                    flow_id: challenge.flow_id,
                    secret,
                })
                .await?;
            let RpcOk::Account { account } = ok else {
                bail!("unexpected reply {ok:?}");
            };
            eprintln!(
                "{:?} {}",
                account.auth,
                account.identity.unwrap_or_default()
            );
        }
        AccountCmd::Remove { account } => {
            client
                .call(Rpc::AccountRemove {
                    account_id: *account,
                })
                .await?;
        }
        AccountCmd::Usage { account } => {
            let ok = client
                .call(Rpc::AccountUsage {
                    account_id: *account,
                })
                .await?;
            let RpcOk::Usage { usage } = ok else {
                bail!("unexpected reply {ok:?}");
            };
            for w in usage.windows {
                println!(
                    "{}\t{}%\t{}",
                    w.label,
                    w.used_percent,
                    w.reset_ms.map(|r| r.to_string()).unwrap_or_default()
                );
            }
        }
    }
    Ok(())
}
