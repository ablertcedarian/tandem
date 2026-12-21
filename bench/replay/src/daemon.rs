//! Daemon measurements (SPEC §13 `bench/replay`): fixture → `ReplayHarness` inside an
//! in-process tandemd → headless client over a memory transport speaking the real protocol.
//!
//! 1. One daemon per fixture with a probed `ReplayHarness` registered as
//!    `acp:replay:<stem>`; each iteration creates a thread, subscribes, sends the fixture's
//!    prompt and answers its requests with the answers the fixture expects. The replay checks
//!    every command the daemon sends, so a run that drove the harness wrongly fails the bench.
//! 2. **in→out latency**: the probe stamps each adapter event as it enters the session queue.
//!    Events that become durable frames pair by order per type (`item_started` → `item.started`
//!    ...); `text_delta`s pair with the first `delta` frame covering their first byte, by
//!    cumulative offset per item. Delta latency is reported raw: it includes up to one
//!    `COALESCE_TICK` (16 ms), which the §0 budget excludes.
//! 3. **wire bytes**: bytes the client read for the run, and a cold open after it (a snapshot
//!    subscribe and a full replay from seq 0) against the ≤ 100 KB budget.
//! 4. **SQLite bytes**: the store's own writer-thread `/proc` counters across every iteration
//!    plus a final checkpoint, per KB of streamed text (budget ≤ 3 KB/KB). `write_bytes` is
//!    only reported where an fsynced probe write shows up (not on tmpfs).
//! 5. **commit latency**: what each actor waited for its commit, group commit included.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use anyhow::{Context, bail, ensure};
use serde::Serialize;
use tandem_fixtures::{Entry, Transcript};
use tandem_proto::{
    Event, HarnessKind, InteractionMode, ItemId, RequestAnswer, Rpc, RpcOk, RunOutcome,
    RuntimeMode, Selection, Seq, ServerMsg, ThreadId, TurnInput,
};
use tandem_wire::PeerInfo;
use tandem_wire::transport::memory_pair;
use tandemd::Daemon;
use tandemd::actor::task::ActorConfig;
use tandemd::client::{Client, hello};
use tandemd::harness::replay::{Emitted, ReplayHarness, ReplayOptions, Speed};
use tandemd::serve::{named_replay, open_daemon, replay_ref};
use tandemd::transport::TandemPaths;
use tokio::sync::mpsc;

use crate::harness::{load, shape};
use crate::stats::Summary;

#[derive(Debug, Clone, Serialize)]
pub struct DaemonReport {
    pub fixture: PathBuf,
    pub iterations: usize,
    pub streamed_text_bytes: usize,
    /// Adapter event in → durable event frame received.
    pub durable: Option<Summary>,
    /// Adapter `text_delta` in → first live `delta` frame carrying it (includes coalescing).
    pub delta: Option<Summary>,
    pub wire_bytes_per_run: u64,
    /// L2 caps the client offered (`--wire-caps`): what `wire_bytes_per_run` was measured with.
    pub wire_caps: Vec<String>,
    /// Process CPU (daemon + client, user + system) per run, in microseconds.
    pub cpu_us_per_run: u64,
    pub cold_open_snapshot_bytes: u64,
    pub cold_open_replay_bytes: u64,
    /// Writer-thread `write_bytes` per run, checkpoint included; `None` where block
    /// accounting does not move.
    pub sqlite_write_bytes_per_run: Option<u64>,
    /// The same per KB streamed (KB written per KB of text: the §0 ratio).
    pub sqlite_write_kb_per_kb: Option<f64>,
    /// Writer-thread `wchar` (bytes handed to `write(2)`) per KB streamed.
    pub sqlite_wchar_kb_per_kb: Option<f64>,
    pub commit: Option<Summary>,
}

/// Why a fixture cannot run against the daemon: it expects a command no M0 RPC produces.
pub fn unsupported(t: &Transcript) -> Option<String> {
    t.entries.iter().find_map(|e| match e {
        Entry::ExpectOutbound { frame, .. } => {
            let ty = frame["type"].as_str().unwrap_or("");
            (!matches!(
                ty,
                "send_turn" | "answer" | "close" | "interrupt" | "stop_task"
            ))
            .then(|| format!("expects `{ty}`, which no M0 RPC sends"))
        }
        _ => None,
    })
}

pub(crate) struct Script {
    prompt: String,
    /// The turn cap the fixture expects, which the thread's mode must produce.
    mode: RuntimeMode,
    answers: Vec<RequestAnswer>,
    /// Native key of the background item the fixture expects a `stop_task` for, once the turn
    /// has completed.
    stop_key: Option<String>,
    /// Per `emit_inbound` ordinal: what frame it should produce.
    emits: Vec<Emit>,
}

#[derive(Debug, Clone)]
enum Emit {
    /// Becomes the k-th durable event of this type.
    Durable(&'static str),
    /// Streamed text: native item key and its starting byte offset in that item.
    Delta { key: String, offset: u64 },
    /// No frame (session_started, usage, ...).
    Nothing,
}

pub(crate) fn script(t: &Transcript) -> anyhow::Result<Script> {
    let mut prompt = None;
    let mut answers = Vec::new();
    let mut emits = Vec::new();
    let mut offsets: HashMap<String, u64> = HashMap::new();
    let mut stop_task = None;
    let mut mode = RuntimeMode::ApprovalRequired;
    let mut task_keys: HashMap<String, String> = HashMap::new();
    for entry in &t.entries {
        match entry {
            Entry::ExpectOutbound { frame, .. } => match frame["type"].as_str() {
                Some("send_turn") if prompt.is_none() => {
                    prompt = frame["text"].as_str().map(str::to_owned);
                    if let Ok(cap) = serde_json::from_value(frame["cap"].clone()) {
                        mode = cap;
                    }
                }
                Some("answer") => answers.push(
                    serde_json::from_value(frame["answer"].clone())
                        .context("fixture answer is not a RequestAnswer")?,
                ),
                Some("stop_task") => stop_task = frame["task_id"].as_str().map(str::to_owned),
                _ => {}
            },
            Entry::EmitInbound { frame, .. } => {
                let key = || frame["key"].as_str().unwrap_or_default().to_owned();
                if let Some(task) = frame["meta"]["task_id"].as_str() {
                    task_keys.insert(task.to_owned(), key());
                }
                emits.push(match frame["type"].as_str().unwrap_or("") {
                    "item_started" => Emit::Durable("item.started"),
                    "item_completed" => Emit::Durable("item.completed"),
                    "item_updated" => Emit::Durable("item.updated"),
                    "request_opened" => Emit::Durable("request.opened"),
                    "turn_completed" => Emit::Durable("run.completed"),
                    "notice" | "error" => Emit::Durable("thread.notice"),
                    "text_delta" => {
                        let text = frame["text"].as_str().unwrap_or("");
                        let at = offsets.entry(key()).or_default();
                        let e = Emit::Delta {
                            key: key(),
                            offset: *at,
                        };
                        *at += text.len() as u64;
                        if text.is_empty() { Emit::Nothing } else { e }
                    }
                    _ => Emit::Nothing,
                });
            }
            Entry::Exit { .. } => {}
        }
    }
    let stop_key = match stop_task {
        Some(task) => Some(
            task_keys
                .remove(&task)
                .with_context(|| format!("no item carries task_id {task}"))?,
        ),
        None => None,
    };
    Ok(Script {
        prompt: prompt.context("fixture sends no prompt")?,
        mode,
        answers,
        stop_key,
        emits,
    })
}

/// Item ids in the order their `item.started` arrived, matched to native keys in the order the
/// fixture started them.
fn native_keys(t: &Transcript) -> Vec<String> {
    t.entries
        .iter()
        .filter_map(|e| match e {
            Entry::EmitInbound { frame, .. } if frame["type"] == "item_started" => {
                frame["key"].as_str().map(str::to_owned)
            }
            _ => None,
        })
        .collect()
}

/// The L2 caps the bench client offers (`--wire-caps`; default this build's full set).
pub static WIRE_CAPS: std::sync::OnceLock<Vec<String>> = std::sync::OnceLock::new();

fn wire_caps() -> Vec<String> {
    WIRE_CAPS
        .get()
        .cloned()
        .unwrap_or_else(tandemd::link::wire_caps)
}

/// Process CPU time (user + system) so far.
fn cpu_now() -> Duration {
    let mut ru = std::mem::MaybeUninit::<libc::rusage>::zeroed();
    // SAFETY: getrusage fills the struct it is given; RUSAGE_SELF is always valid.
    #[allow(unsafe_code)]
    let ru = unsafe {
        libc::getrusage(libc::RUSAGE_SELF, ru.as_mut_ptr());
        ru.assume_init()
    };
    let tv = |t: libc::timeval| {
        Duration::from_secs(t.tv_sec as u64) + Duration::from_micros(t.tv_usec as u64)
    };
    tv(ru.ru_utime) + tv(ru.ru_stime)
}

async fn connect(d: &Daemon) -> anyhow::Result<Client> {
    let (ours, theirs) = memory_pair(256 * 1024);
    let d = d.clone();
    tokio::spawn(async move { d.serve(theirs, PeerInfo::Memory).await });
    let mut h = hello("bench", Vec::new());
    h.caps = wire_caps();
    Ok(Client::connect(ours, h).await?)
}

pub(crate) struct Iteration {
    pub(crate) durable: Vec<Duration>,
    pub(crate) delta: Vec<Duration>,
    pub(crate) wire_bytes: u64,
    pub(crate) thread_id: ThreadId,
}

pub(crate) async fn iteration(
    d: &Daemon,
    fixture: &Path,
    t: &Transcript,
    s: &Script,
    probe: &mut mpsc::UnboundedReceiver<Emitted>,
) -> anyhow::Result<Iteration> {
    let mut c = connect(d).await?;
    let selection = Selection {
        harness: replay_ref(fixture),
        account_id: None,
        model: None,
        effort: None,
        mode: s.mode,
        interaction: InteractionMode::Default,
    };
    debug_assert_eq!(selection.harness.kind, HarnessKind::Acp);
    let RpcOk::Thread { thread } = c
        .call(Rpc::ThreadCreate {
            project_id: None,
            title: Some("bench".into()),
            selection: Some(selection),
            worktree: false,
        })
        .await?
    else {
        bail!("thread.create returned something else");
    };
    let thread_id = thread.thread_id;
    c.call(Rpc::Subscribe {
        thread_id,
        from_seq: Some(Seq(1)),
    })
    .await?;
    let wire_before = c.wire_bytes();
    c.call(Rpc::TurnSend {
        thread_id,
        input: TurnInput {
            text: s.prompt.clone(),
            attachments: Vec::new(),
        },
    })
    .await?;

    let mut events: HashMap<&'static str, Vec<Instant>> = HashMap::new();
    let mut deltas: HashMap<ItemId, Vec<(u64, u64, Instant)>> = HashMap::new();
    let mut started_items = Vec::new();
    let mut answers = s.answers.iter();
    // Set once the turn completed and `task.stop` went out: the run ends with that item.
    let mut stopping: Option<ItemId> = None;
    let deadline = Instant::now() + Duration::from_secs(120);
    loop {
        let left = deadline.saturating_duration_since(Instant::now());
        let Some(rx) = c.next_within(left).await else {
            bail!("{}: no run.completed within 120 s", fixture.display());
        };
        match &rx.msg {
            ServerMsg::Event(env) => {
                let name = env.event.type_name();
                events.entry(name).or_default().push(rx.at);
                match &env.event {
                    Event::ItemStarted { item_id, .. } => started_items.push(*item_id),
                    Event::RequestOpened { request } => {
                        let answer = answers
                            .next()
                            .context("fixture opened more requests than it answers")?;
                        c.call(Rpc::RequestAnswer {
                            thread_id,
                            request_id: request.request_id,
                            answer: answer.clone(),
                        })
                        .await?;
                    }
                    Event::RunCompleted {
                        outcome: RunOutcome::Failed { message },
                        ..
                    } => bail!("{}: the run failed: {message}", fixture.display()),
                    Event::RunCompleted { .. } => {
                        let Some(key) = &s.stop_key else { break };
                        let item_id = native_keys(t)
                            .iter()
                            .position(|k| k == key)
                            .and_then(|i| started_items.get(i).copied())
                            .context("the background item never started")?;
                        c.call(Rpc::TaskStop { thread_id, item_id }).await?;
                        stopping = Some(item_id);
                    }
                    Event::ItemCompleted { item_id, .. } if stopping == Some(*item_id) => break,
                    _ => {}
                }
            }
            ServerMsg::Delta {
                item_id,
                offset,
                text,
                ..
            } => deltas.entry(*item_id).or_default().push((
                *offset,
                *offset + text.len() as u64,
                rx.at,
            )),
            _ => {}
        }
    }
    let wire_bytes = c.wire_bytes() - wire_before;

    let keys: HashMap<String, ItemId> = native_keys(t).into_iter().zip(started_items).collect();
    let mut seen: HashMap<&'static str, usize> = HashMap::new();
    let mut out = Iteration {
        durable: Vec::new(),
        delta: Vec::new(),
        wire_bytes,
        thread_id,
    };
    // Trailing emits (after the turn) may still be in flight; give them a moment to stamp.
    tokio::time::sleep(Duration::from_millis(20)).await;
    while let Ok(stamp) = probe.try_recv() {
        match s.emits.get(stamp.ordinal) {
            Some(Emit::Durable(name)) => {
                let k = seen.entry(name).or_default();
                if let Some(at) = events.get(name).and_then(|v| v.get(*k)) {
                    out.durable.push(at.saturating_duration_since(stamp.at));
                }
                *k += 1;
            }
            Some(Emit::Delta { key, offset }) => {
                let frame = keys
                    .get(key)
                    .and_then(|id| deltas.get(id))
                    .and_then(|v| v.iter().find(|(from, to, _)| from <= offset && offset < to));
                if let Some((_, _, at)) = frame {
                    out.delta.push(at.saturating_duration_since(stamp.at));
                }
            }
            _ => {}
        }
    }
    Ok(out)
}

/// Waits for the iteration's session to close and fails if the replay recorded a wrong drive
/// (the replay records its verdict when the session closes; idle close is immediate).
pub(crate) async fn settle(reports: &ReplayHarness, fixture: &Path) -> anyhow::Result<()> {
    let start = Instant::now();
    loop {
        let done = reports.take_reports();
        if let Some(err) = done.iter().find_map(|r| r.error.as_ref()) {
            bail!(
                "{}: the daemon drove the fixture wrongly: {err}",
                fixture.display()
            );
        }
        if !done.is_empty() {
            return Ok(());
        }
        ensure!(
            start.elapsed() < Duration::from_secs(10),
            "{}: session never closed",
            fixture.display()
        );
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
}

/// Bytes a fresh client reads to open `thread_id`: a snapshot, and a full replay from seq 0.
async fn cold_open(d: &Daemon, thread_id: ThreadId) -> anyhow::Result<(u64, u64)> {
    let head = head_of(d, thread_id).await.context("thread not listed")?;
    let mut sizes = [0u64; 2];
    for (i, from_seq) in [None, Some(Seq(0))].into_iter().enumerate() {
        let mut c = connect(d).await?;
        let before = c.wire_bytes();
        c.call(Rpc::Subscribe {
            thread_id,
            from_seq,
        })
        .await?;
        // The stream is complete once it reaches the head (snapshot or the last event).
        loop {
            let rx = c
                .next_within(Duration::from_secs(10))
                .await
                .context("cold open stalled")?;
            match rx.msg {
                ServerMsg::Snapshot { snapshot } if snapshot.head_seq == head => break,
                ServerMsg::Event(env) if env.seq == head => break,
                _ => {}
            }
        }
        sizes[i] = c.wire_bytes() - before;
    }
    Ok((sizes[0], sizes[1]))
}

async fn head_of(d: &Daemon, thread_id: ThreadId) -> Option<Seq> {
    let c = connect(d).await.ok()?;
    let RpcOk::ThreadPage { threads, .. } = c
        .call(Rpc::ThreadList {
            project_id: None,
            include_archived: true,
            cursor: None,
            limit: None,
        })
        .await
        .ok()?
    else {
        return None;
    };
    threads
        .into_iter()
        .find(|t| t.thread_id == thread_id)
        .map(|t| t.head_seq)
}

pub async fn run_fixture(
    fixture: &Path,
    speed: Speed,
    iterations: usize,
    db_dir: &Path,
) -> anyhow::Result<DaemonReport> {
    let t = load(fixture)?;
    if let Some(why) = unsupported(&t) {
        bail!("{}: {why}", fixture.display());
    }
    let s = script(&t)?;
    let shape = shape(&t);
    let home = tempfile::tempdir_in(db_dir)?;
    let paths = TandemPaths::new(home.path());
    paths.ensure_dirs()?;
    let (tx, mut probe) = mpsc::unbounded_channel();
    let replay = ReplayHarness::new(
        t.clone(),
        ReplayOptions {
            speed,
            probe: Some(tx),
        },
    )?;
    let reports = replay.clone();
    let actor = ActorConfig {
        session_idle_close: Duration::ZERO,
        ..ActorConfig::default()
    };
    let d = open_daemon(&paths, vec![named_replay(fixture, replay)], actor)?;
    let io_ok = crate::procio::self_test(home.path()).is_ok();
    let io_before = d.store().io_stats();

    let mut durable = Vec::new();
    let mut delta = Vec::new();
    let mut wire = Vec::new();
    let mut last = None;
    let cpu_before = cpu_now();
    for _ in 0..iterations {
        let it = iteration(&d, fixture, &t, &s, &mut probe).await?;
        durable.extend(it.durable);
        delta.extend(it.delta);
        wire.push(it.wire_bytes);
        last = Some(it.thread_id);
        settle(&reports, fixture).await?;
    }
    let cpu_us_per_run = (cpu_now() - cpu_before).as_micros() as u64 / iterations as u64;
    d.store().checkpoint().await?;
    let io_after = d.store().io_stats();
    let per_run = |f: fn(&tandem_store::IoStats) -> u64| {
        io_before
            .zip(io_after)
            .map(|(b, a)| (f(&a) - f(&b)) / iterations as u64)
    };
    let ratio = |bytes: Option<u64>| bytes.map(|b| b as f64 / shape.streamed_text_bytes as f64);
    let write_per_run = per_run(|s| s.write_bytes).filter(|_| io_ok);
    let (snap, replay_bytes) = cold_open(&d, last.context("no iterations")?).await?;
    wire.sort_unstable();
    let commit: Vec<Duration> = d
        .actor_metrics()
        .commit_samples()
        .into_iter()
        .map(|us| Duration::from_micros(u64::from(us)))
        .collect();
    d.shutdown();
    Ok(DaemonReport {
        fixture: fixture.to_owned(),
        iterations,
        streamed_text_bytes: shape.streamed_text_bytes,
        durable: Summary::of(&durable),
        delta: Summary::of(&delta),
        wire_bytes_per_run: wire[wire.len() / 2],
        wire_caps: wire_caps(),
        cpu_us_per_run,
        cold_open_snapshot_bytes: snap,
        cold_open_replay_bytes: replay_bytes,
        sqlite_write_bytes_per_run: write_per_run,
        sqlite_write_kb_per_kb: ratio(write_per_run),
        sqlite_wchar_kb_per_kb: ratio(per_run(|s| s.wchar)),
        commit: Summary::of(&commit),
    })
}

pub fn print_human(r: &DaemonReport) {
    let name = r.fixture.file_name().unwrap_or_default().to_string_lossy();
    let ms = |s: Option<Summary>| {
        s.map_or("n/a".into(), |s| {
            format!(
                "p50 {:.2} ms, p99 {:.2} ms, max {:.2} ms (n={})",
                s.p50_us / 1e3,
                s.p99_us / 1e3,
                s.max_us / 1e3,
                s.count
            )
        })
    };
    let kb = |v: Option<f64>| {
        v.map_or("n/a (no block accounting here)".into(), |v| {
            format!("{v:.2} KB/KB")
        })
    };
    println!(
        "{name}: x{} runs, {} B streamed",
        r.iterations, r.streamed_text_bytes
    );
    println!("  in->out durable: {}", ms(r.durable));
    println!(
        "  in->out delta (incl. <=16 ms coalescing): {}",
        ms(r.delta)
    );
    println!("  commit: {}", ms(r.commit));
    println!(
        "  wire ({}): {} B per run; cold open {} B snapshot, {} B full replay; cpu {:.2} ms per run",
        if r.wire_caps.is_empty() {
            "no caps".to_string()
        } else {
            r.wire_caps.join("+")
        },
        r.wire_bytes_per_run,
        r.cold_open_snapshot_bytes,
        r.cold_open_replay_bytes,
        r.cpu_us_per_run as f64 / 1e3
    );
    println!(
        "  sqlite: write_bytes {} B per run = {}, wchar {}",
        r.sqlite_write_bytes_per_run
            .map_or("n/a".into(), |b| b.to_string()),
        kb(r.sqlite_write_kb_per_kb),
        kb(r.sqlite_wchar_kb_per_kb)
    );
}

/// Runs every supported fixture; unsupported ones are listed, not silently dropped.
pub async fn run(
    fixtures: &[PathBuf],
    speed: Speed,
    iterations: usize,
    db_dir: &Path,
) -> anyhow::Result<(Vec<DaemonReport>, Vec<(PathBuf, String)>)> {
    let mut reports = Vec::new();
    let mut skipped = Vec::new();
    for f in fixtures {
        let t = load(f)?;
        if let Some(why) = unsupported(&t) {
            skipped.push((f.clone(), why));
            continue;
        }
        reports.push(run_fixture(f, speed, iterations, db_dir).await?);
    }
    Ok((reports, skipped))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fixture(name: &str) -> PathBuf {
        Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../../fixtures")
            .join(name)
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn measures_a_real_run_through_the_daemon() {
        let dir = tempfile::tempdir().unwrap();
        let path = fixture("long-tools-approval.json");
        let r = run_fixture(&path, Speed::INSTANT, 2, dir.path())
            .await
            .unwrap();
        let shape = shape(&load(&path).unwrap());
        let durable = r.durable.unwrap();
        let delta = r.delta.unwrap();
        assert!(durable.count >= 2 * 10, "{durable:?}");
        // Every streamed delta reached the client in some frame.
        let deltas = load(&path)
            .unwrap()
            .entries
            .iter()
            .filter(
                |e| matches!(e, Entry::EmitInbound { frame, .. } if frame["type"] == "text_delta"),
            )
            .count();
        assert_eq!(delta.count, 2 * deltas);
        assert!(r.wire_bytes_per_run as usize > shape.streamed_text_bytes);
        assert!(r.cold_open_replay_bytes >= r.cold_open_snapshot_bytes / 2);
        assert!(r.commit.unwrap().count > 0);
        assert!(r.sqlite_wchar_kb_per_kb.unwrap() > 0.0);
    }

    #[test]
    fn every_fixture_is_driven_through_the_daemon() {
        for name in [
            "background-task.json",
            "short-chat.json",
            "long-tools-approval.json",
        ] {
            assert_eq!(unsupported(&load(&fixture(name)).unwrap()), None, "{name}");
        }
    }

    /// The background task outlives the turn and stops only on `task.stop`; the replay fails
    /// the run if the daemon never sends `stop_task` for it.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_background_task_is_stopped_after_its_turn() {
        let dir = tempfile::tempdir().unwrap();
        let path = fixture("background-task.json");
        let r = run_fixture(&path, Speed::INSTANT, 1, dir.path())
            .await
            .unwrap();
        // item.started x2, run.completed, notice, item.updated and both item.completed.
        assert!(r.durable.unwrap().count >= 7);
    }
}
