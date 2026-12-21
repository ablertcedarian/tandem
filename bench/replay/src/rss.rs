//! `--target rss`: the SPEC §0 "`tandemd` RSS, idle, 20 loaded threads" budget (≤ 60 MB,
//! process only). Starts the real `tandemd` binary (release build by default) in a temp home
//! with the replay harness, creates `--threads` threads (default 20), runs one turn of the
//! fixture in each so every thread has an actor, history and a closed session, then lets the
//! daemon idle and samples `/proc/<pid>/status`.
//!
//! `RssAnon` is the process's own memory (heap, stacks); `RssFile` is mapped files (the binary
//! and the SQLite database, which the store maps up to `mmap_bytes`: page cache the kernel can
//! drop). The budget says "process only, mmap/cache capped", so the check is on `RssAnon` plus
//! the binary's text, i.e. `VmRSS` minus the database mapping; both are printed.

use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

use anyhow::{Context, bail};
use serde::Serialize;
use tandem_proto::{
    Event, HarnessKind, HarnessRef, InteractionMode, Rpc, RpcOk, RuntimeMode, Selection, Seq,
    ServerMsg, ThreadId, TurnInput,
};
use tandemd::client::{Client, hello};

#[derive(Debug, Clone, Copy, Default, Serialize)]
pub struct Mem {
    pub vm_rss_kib: u64,
    pub rss_anon_kib: u64,
    pub rss_file_kib: u64,
    pub vm_hwm_kib: u64,
    /// Resident pages of the database file mapping (from `/proc/<pid>/smaps`).
    pub db_mapped_kib: u64,
}

impl Mem {
    /// Process memory without the database mapping (page cache).
    pub fn process_kib(&self) -> u64 {
        self.vm_rss_kib.saturating_sub(self.db_mapped_kib)
    }
}

#[derive(Debug, Serialize)]
pub struct RssReport {
    pub threads: usize,
    pub fixture: PathBuf,
    pub binary: PathBuf,
    pub started: Mem,
    pub loaded_busy: Mem,
    pub idle: Mem,
    pub idle_no_clients: Mem,
    pub budget_kib: u64,
}

fn status(pid: u32) -> anyhow::Result<Mem> {
    let raw = std::fs::read_to_string(format!("/proc/{pid}/status"))?;
    let field = |name: &str| -> u64 {
        raw.lines()
            .find_map(|l| l.strip_prefix(name))
            .and_then(|v| v.split_whitespace().next())
            .and_then(|v| v.parse().ok())
            .unwrap_or(0)
    };
    // Resident size of every mapping of the database file.
    let smaps = std::fs::read_to_string(format!("/proc/{pid}/smaps")).unwrap_or_default();
    let mut db = 0;
    let mut in_db = false;
    for line in smaps.lines() {
        if line.contains(':')
            && line
                .split_whitespace()
                .next()
                .is_some_and(|f| f.contains('-'))
        {
            in_db = line.ends_with("tandem.db") || line.ends_with("tandem.db-shm");
        } else if in_db && let Some(v) = line.strip_prefix("Rss:") {
            db += v
                .split_whitespace()
                .next()
                .and_then(|v| v.parse::<u64>().ok())
                .unwrap_or(0);
        }
    }
    Ok(Mem {
        vm_rss_kib: field("VmRSS:"),
        rss_anon_kib: field("RssAnon:"),
        rss_file_kib: field("RssFile:"),
        vm_hwm_kib: field("VmHWM:"),
        db_mapped_kib: db,
    })
}

struct Daemon {
    child: Child,
    home: PathBuf,
}

impl Drop for Daemon {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

fn default_binary() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../../target/release/tandemd")
}

async fn connect(socket: &Path) -> anyhow::Result<Client> {
    let start = Instant::now();
    loop {
        match Client::connect_unix(socket, hello("bench-rss", Vec::new())).await {
            Ok(c) => return Ok(c),
            Err(_) if start.elapsed() < Duration::from_secs(20) => {
                tokio::time::sleep(Duration::from_millis(25)).await;
            }
            Err(e) => bail!("could not connect: {e}"),
        }
    }
}

async fn settle(pid: u32, secs: u64) -> anyhow::Result<Mem> {
    tokio::time::sleep(Duration::from_secs(secs)).await;
    status(pid)
}

pub async fn run(
    binary: Option<PathBuf>,
    fixture: PathBuf,
    threads: usize,
) -> anyhow::Result<RssReport> {
    let binary = binary.unwrap_or_else(default_binary);
    anyhow::ensure!(
        binary.exists(),
        "{} not found: cargo build --release -p tandemd",
        binary.display()
    );
    let stem = fixture
        .file_stem()
        .and_then(|s| s.to_str())
        .context("fixture name")?
        .to_owned();
    let tmp = tempfile::tempdir()?;
    let home = tmp.path().to_owned();
    let child = Command::new(&binary)
        .arg("--home")
        .arg(&home)
        .arg("serve")
        .arg("--no-drivers")
        .arg("--fixture")
        .arg(&fixture)
        .args(["--replay-speed", "50"])
        .env("HOME", home.join("user"))
        .env("TANDEM_ACCOUNTS_ROOT", home.join("accounts"))
        .env("TANDEM_CLAUDE_BIN", home.join("no-claude"))
        .env("TANDEM_CODEX_BIN", home.join("no-codex"))
        .env("RUST_LOG", "warn")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::inherit())
        .spawn()
        .context("spawn tandemd")?;
    let daemon = Daemon { child, home };
    let pid = daemon.child.id();
    let socket = daemon.home.join("run").join("daemon.sock");
    let mut c = connect(&socket).await?;
    let started = settle(pid, 2).await?;

    let selection = Selection {
        harness: HarnessRef {
            kind: HarnessKind::Acp,
            agent: Some(format!("replay:{stem}")),
        },
        account_id: None,
        model: None,
        effort: None,
        mode: RuntimeMode::FullAccess,
        interaction: InteractionMode::Default,
    };
    let mut ids: Vec<ThreadId> = Vec::new();
    for i in 0..threads {
        let RpcOk::Thread { thread } = c
            .call(Rpc::ThreadCreate {
                project_id: None,
                title: Some(format!("rss {i}")),
                selection: Some(selection.clone()),
                worktree: false,
            })
            .await
            .map_err(|e| anyhow::anyhow!("thread.create: {e:?}"))?
        else {
            bail!("thread.create: unexpected reply");
        };
        let id = thread.thread_id;
        c.call(Rpc::Subscribe {
            thread_id: id,
            from_seq: Some(Seq(0)),
        })
        .await
        .map_err(|e| anyhow::anyhow!("subscribe: {e:?}"))?;
        c.call(Rpc::TurnSend {
            thread_id: id,
            input: TurnInput {
                text: "Say hello in one short sentence.".into(),
                attachments: Vec::new(),
            },
        })
        .await
        .map_err(|e| anyhow::anyhow!("turn.send: {e:?}"))?;
        ids.push(id);
    }
    let mut done = std::collections::HashSet::new();
    let deadline = Instant::now() + Duration::from_secs(120);
    while done.len() < ids.len() {
        let left = deadline.saturating_duration_since(Instant::now());
        let rx = c
            .next_within(left)
            .await
            .context("stream ended before every turn completed")?;
        if let ServerMsg::Event(env) = &rx.msg
            && matches!(env.event, Event::RunCompleted { .. })
        {
            done.insert(env.thread_id);
        }
    }
    let loaded_busy = status(pid)?;
    let idle = settle(pid, 10).await?;
    drop(c);
    let idle_no_clients = settle(pid, 5).await?;
    Ok(RssReport {
        threads,
        fixture,
        binary,
        started,
        loaded_busy,
        idle,
        idle_no_clients,
        budget_kib: 60 * 1024,
    })
}

pub fn print_human(r: &RssReport) {
    println!(
        "bench/replay target=rss: {} threads ({}), {}",
        r.threads,
        r.fixture.file_name().unwrap_or_default().to_string_lossy(),
        r.binary.display()
    );
    let row = |name: &str, m: &Mem| {
        println!(
            "  {name:<28} VmRSS {:>7.1} MiB  anon {:>6.1}  file {:>6.1}  (db mapped {:>5.1})  process {:>6.1} MiB  HWM {:>6.1}",
            m.vm_rss_kib as f64 / 1024.0,
            m.rss_anon_kib as f64 / 1024.0,
            m.rss_file_kib as f64 / 1024.0,
            m.db_mapped_kib as f64 / 1024.0,
            m.process_kib() as f64 / 1024.0,
            m.vm_hwm_kib as f64 / 1024.0,
        )
    };
    row("started, no threads", &r.started);
    row("turns just completed", &r.loaded_busy);
    row("idle 10 s, client attached", &r.idle);
    row("idle, no clients", &r.idle_no_clients);
    let p = r.idle.process_kib();
    println!(
        "  budget: idle process RSS {:.1} MiB vs {} MiB ({})",
        p as f64 / 1024.0,
        r.budget_kib / 1024,
        if p <= r.budget_kib { "met" } else { "MISSED" }
    );
}
