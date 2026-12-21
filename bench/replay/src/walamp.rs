//! `--target wal`: where the SQLite bytes go. Same daemon and drive as `--target daemon`, but
//! instead of one byte total it charges every WAL frame of every commit to the table or index
//! whose page it is (`tandem_store::walstat`), and reports bytes per run, per commit, per
//! durable event and per KB of streamed text.
//!
//! Procedure, per fixture:
//! 1. One warm-up iteration (schema pages, first rows), then a full checkpoint.
//! 2. A read transaction is held open on its own connection for the measured window. It reads
//!    the database file only, so no checkpoint can copy a frame back and the WAL keeps every
//!    frame the window commits (the first commit still restarts it from frame 0).
//! 3. After each iteration the new frames are read from the WAL file and attributed with a
//!    `dbstat` page map taken right then.
//! 4. The pin is released and a checkpoint copies every distinct page once. The writer and
//!    checkpointer threads' `wchar` over the window must equal WAL bytes + distinct pages x page
//!    size (+ WAL headers); the report shows both so the attribution is checked against the
//!    kernel's count.
//!
//! The daemon's checkpointer would normally copy pages back every 30 s or 1,000 frames, so the
//! window's distinct pages understate what a long-running daemon copies; the per-iteration
//! distinct pages (one checkpoint per run) are the other bound, and both are reported.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use anyhow::{Context, bail, ensure};
use rusqlite::{Connection, OpenFlags};
use serde::Serialize;
use tandem_store::CHECKPOINT_PAGES;
use tandem_store::walstat::{self, Attribution, WalLog};
use tandemd::actor::task::ActorConfig;
use tandemd::harness::replay::{ReplayHarness, ReplayOptions, Speed};
use tandemd::serve::{named_replay, open_daemon};
use tandemd::transport::TandemPaths;
use tokio::sync::mpsc;

use crate::daemon::{iteration, script, settle, unsupported};
use crate::harness::{load, shape};
use crate::stats::nearest_rank;

/// Checkpoint cadences the report models, in seconds.
const CKPT_INTERVALS: [u64; 3] = [30, 120, 300];

#[derive(Debug, Clone, Serialize)]
pub struct WalReport {
    pub fixture: PathBuf,
    pub iterations: usize,
    pub streamed_text_bytes: usize,
    pub page_size: u32,
    pub durable_events_per_run: f64,
    pub commits_per_run: f64,
    pub frames_per_commit: FrameStats,
    pub wal_bytes_per_run: f64,
    pub wal_bytes_per_commit: f64,
    pub wal_bytes_per_event: f64,
    pub wal_kb_per_kb: f64,
    /// Checkpoint copy if the daemon checkpointed once per run (distinct pages per iteration).
    pub ckpt_bytes_per_run_each: f64,
    /// Checkpoint copy amortized over the whole window (distinct pages over all iterations).
    pub ckpt_bytes_per_run_window: f64,
    /// Checkpoint copy per run if the daemon checkpointed every `secs` of wall time or at
    /// [`CHECKPOINT_PAGES`] frames, whichever comes first (see `modelled_checkpoint_pages`).
    /// The time trigger only means something at a finite `--speed`.
    pub ckpt_bytes_per_run_at: Vec<(u64, f64)>,
    /// (WAL + per-run checkpoint) per KB streamed: the §0 ratio for a daemon that checkpoints
    /// after every turn.
    pub total_kb_per_kb_each: f64,
    /// Kernel `wchar` of the store threads over the window, per run, and what the frames
    /// predict for it (WAL bytes + window distinct pages + WAL headers).
    pub wchar_per_run: Option<f64>,
    pub predicted_wchar_per_run: f64,
    pub by_btree: Vec<BtreeRow>,
    pub by_commit_kind: Vec<CommitKindRow>,
    /// Frames whose page type contradicts their attributed owner (a page that changed hands
    /// within the iteration); an upper bound on misattributed frames.
    pub mismatched_frames: u64,
}

#[derive(Debug, Clone, Copy, Serialize)]
pub struct FrameStats {
    pub mean: f64,
    pub p50: f64,
    pub p90: f64,
    pub max: f64,
}

#[derive(Debug, Clone, Serialize)]
pub struct BtreeRow {
    pub btree: String,
    pub frames_per_run: f64,
    pub share: f64,
    pub distinct_pages_per_run: f64,
    /// Pages the b-tree holds at the end (its size).
    pub pages_at_end: u64,
}

#[derive(Debug, Clone, Serialize)]
pub struct CommitKindRow {
    /// The b-trees the commit touched.
    pub kind: String,
    pub per_run: f64,
    pub mean_frames: f64,
}

/// Pages a checkpointer would copy over `iterations` (each: when it ended, in seconds, and the
/// page of every frame it appended) if it ran like the store's: once `every` seconds have passed
/// since the last checkpoint, or as soon as the WAL holds [`CHECKPOINT_PAGES`] frames, whichever
/// comes first. Each checkpoint copies the distinct pages written since the previous one.
fn modelled_checkpoint_pages(iterations: &[(f64, Vec<u32>)], every: f64) -> usize {
    let mut copied = 0;
    let mut pending = std::collections::BTreeSet::new();
    let (mut frames, mut last) = (0u64, 0.0);
    for (at, pages) in iterations {
        pending.extend(pages.iter().copied());
        frames += pages.len() as u64;
        if frames >= CHECKPOINT_PAGES || at - last >= every {
            copied += pending.len();
            pending.clear();
            frames = 0;
            last = *at;
        }
    }
    copied + pending.len()
}

/// Committed frames appended since `prev` (same salts: the WAL kept growing; new salts: it
/// restarted, and everything in it is new).
fn new_frames(prev: Option<&WalLog>, now: &WalLog) -> anyhow::Result<std::ops::Range<usize>> {
    match prev {
        Some(p) if p.salt == now.salt => {
            ensure!(now.frames.len() >= p.frames.len(), "the WAL shrank");
            Ok(p.frames.len()..now.frames.len())
        }
        _ => Ok(0..now.frames.len()),
    }
}

fn count_events(c: &Connection) -> anyhow::Result<u64> {
    Ok(c.query_row("SELECT count(*) FROM events", [], |r| r.get::<_, i64>(0))? as u64)
}

/// One fixture's runs. Iteration `k` (0 = the warm-up) replays `variants[k % len]`: the
/// synthetic stream passes one variant per iteration so each run's final body is new text
/// (bodies are content-addressed, so a repeated text would skip its blob write).
pub async fn run_fixture(
    variants: &[PathBuf],
    speed: Speed,
    iterations: usize,
    db_dir: &Path,
) -> anyhow::Result<WalReport> {
    let fixture = variants.first().context("no fixture")?.as_path();
    let home = tempfile::tempdir_in(db_dir)?;
    let paths = TandemPaths::new(home.path());
    paths.ensure_dirs()?;
    let (tx, mut probe) = mpsc::unbounded_channel();
    let mut runs = Vec::new();
    let mut harnesses = Vec::new();
    for path in variants {
        let t = load(path)?;
        if let Some(why) = unsupported(&t) {
            bail!("{}: {why}", path.display());
        }
        let s = script(&t)?;
        let replay = ReplayHarness::new(
            t.clone(),
            ReplayOptions {
                speed,
                probe: Some(tx.clone()),
            },
        )?;
        harnesses.push(named_replay(path, replay.clone()));
        runs.push((path.clone(), t, s, replay));
    }
    let shape = shape(&runs[0].1);
    let actor = ActorConfig {
        session_idle_close: std::time::Duration::ZERO,
        ..ActorConfig::default()
    };
    let d = open_daemon(&paths, harnesses, actor)?;
    let store = d.store().clone();
    let wal_path = store.wal_path();
    let mut k = 0usize;
    let mut next_run = async || -> anyhow::Result<()> {
        let (path, t, s, replay) = &runs[k % runs.len()];
        k += 1;
        iteration(&d, path, t, s, &mut probe).await?;
        settle(replay, path).await
    };

    // 1. Warm-up.
    next_run().await?;
    let ck = store.checkpoint().await?;
    ensure!(!ck.busy && ck.checkpointed == ck.wal_frames, "{ck:?}");

    // 2. Pin.
    let flags = OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX;
    let pin = Connection::open_with_flags(store.path(), flags)?;
    pin.execute_batch("BEGIN")?;
    pin.query_row("SELECT count(*) FROM sqlite_schema", [], |r| {
        r.get::<_, i64>(0)
    })?;
    let look = Connection::open_with_flags(store.path(), flags)?;

    let io_before = store.io_stats();
    let groups_before = store.stats().groups;
    let events_before = count_events(&look)?;
    let mut prev = walstat::read_wal(&wal_path)?;
    let mut page_size = prev.as_ref().map_or(4096, |w| w.page_size);
    let mut total = Attribution::default();
    let mut distinct_each = 0u64;
    let mut window_pages = std::collections::BTreeSet::new();
    let mut map = walstat::PageMap::default();
    let started = std::time::Instant::now();
    let mut per_iteration: Vec<(f64, Vec<u32>)> = Vec::new();

    // 3. Measured iterations.
    for _ in 0..iterations {
        next_run().await?;
        let now = walstat::read_wal(&wal_path)?.context("no WAL after an iteration")?;
        let range = new_frames(prev.as_ref(), &now)?;
        page_size = now.page_size;
        map = walstat::page_map(&look)?;
        let frames = &now.frames[range];
        let at = walstat::attribute(frames, &map);
        distinct_each += at.distinct_pages;
        window_pages.extend(frames.iter().map(|f| f.pgno));
        per_iteration.push((
            started.elapsed().as_secs_f64(),
            frames.iter().map(|f| f.pgno).collect(),
        ));
        merge(&mut total, at);
        prev = Some(now);
    }
    let groups = store.stats().groups - groups_before;
    ensure!(
        groups == total.commits.len() as u64,
        "the store committed {groups} transactions but the WAL holds {}; the WAL restarted \
         mid-window (is another reader or checkpointer active?)",
        total.commits.len()
    );
    let events = count_events(&look)? - events_before;
    drop(look);

    // 4. Release and copy back.
    pin.execute_batch("COMMIT")?;
    drop(pin);
    let ck = store.checkpoint().await?;
    ensure!(!ck.busy, "final checkpoint was busy: {ck:?}");
    let io_after = store.io_stats();
    drop(next_run);
    d.shutdown();

    let n = iterations as f64;
    let frame_bytes = (walstat::FRAME_HEADER + u64::from(page_size)) as f64;
    let commits = total.commits.len() as f64;
    let wal_bytes = total.frames as f64 * frame_bytes;
    let text = shape.streamed_text_bytes as f64;
    let mut per_commit: Vec<f64> = total.commits.iter().map(|c| c.frames as f64).collect();
    per_commit.sort_by(f64::total_cmp);
    let sizes = map.sizes();
    let mut by_btree: Vec<BtreeRow> = total
        .by_btree
        .iter()
        .map(|(name, w)| BtreeRow {
            btree: name.clone(),
            frames_per_run: w.frames as f64 / n,
            share: w.frames as f64 / total.frames.max(1) as f64,
            distinct_pages_per_run: w.pages as f64 / n,
            pages_at_end: sizes.get(name).copied().unwrap_or(0),
        })
        .collect();
    by_btree.sort_by(|a, b| b.frames_per_run.total_cmp(&a.frames_per_run));
    let mut kinds: BTreeMap<String, (u64, u64)> = BTreeMap::new();
    for c in &total.commits {
        let e = kinds.entry(c.label()).or_default();
        e.0 += 1;
        e.1 += c.frames;
    }
    let mut by_commit_kind: Vec<CommitKindRow> = kinds
        .into_iter()
        .map(|(kind, (count, frames))| CommitKindRow {
            kind,
            per_run: count as f64 / n,
            mean_frames: frames as f64 / count as f64,
        })
        .collect();
    by_commit_kind
        .sort_by(|a, b| (b.per_run * b.mean_frames).total_cmp(&(a.per_run * a.mean_frames)));
    let ckpt_each = distinct_each as f64 * f64::from(page_size) / n;
    let ckpt_window = window_pages.len() as f64 * f64::from(page_size) / n;
    let ckpt_at = CKPT_INTERVALS
        .iter()
        .map(|&secs| {
            let pages = modelled_checkpoint_pages(&per_iteration, secs as f64);
            (secs, pages as f64 * f64::from(page_size) / n)
        })
        .collect();
    Ok(WalReport {
        fixture: fixture.to_owned(),
        iterations,
        streamed_text_bytes: shape.streamed_text_bytes,
        page_size,
        durable_events_per_run: events as f64 / n,
        commits_per_run: commits / n,
        frames_per_commit: FrameStats {
            mean: total.frames as f64 / commits.max(1.0),
            p50: nearest_rank(&per_commit, 0.5).unwrap_or(0.0),
            p90: nearest_rank(&per_commit, 0.9).unwrap_or(0.0),
            max: per_commit.last().copied().unwrap_or(0.0),
        },
        wal_bytes_per_run: wal_bytes / n,
        wal_bytes_per_commit: wal_bytes / commits.max(1.0),
        wal_bytes_per_event: wal_bytes / (events.max(1) as f64),
        wal_kb_per_kb: wal_bytes / n / text,
        ckpt_bytes_per_run_each: ckpt_each,
        ckpt_bytes_per_run_window: ckpt_window,
        ckpt_bytes_per_run_at: ckpt_at,
        total_kb_per_kb_each: (wal_bytes / n + ckpt_each) / text,
        wchar_per_run: io_before
            .zip(io_after)
            .map(|(b, a)| (a.wchar - b.wchar) as f64 / n),
        predicted_wchar_per_run: (wal_bytes + window_pages.len() as f64 * f64::from(page_size)) / n
            + walstat::WAL_HEADER as f64 / n,
        by_btree,
        by_commit_kind,
        mismatched_frames: total.mismatched,
    })
}

fn merge(total: &mut Attribution, at: Attribution) {
    total.frames += at.frames;
    total.mismatched += at.mismatched;
    total.commits.extend(at.commits);
    for (name, w) in at.by_btree {
        let t = total.by_btree.entry(name).or_default();
        t.frames += w.frames;
        t.pages += w.pages;
    }
}

pub fn print_human(r: &WalReport) {
    let name = r.fixture.file_name().unwrap_or_default().to_string_lossy();
    let kib = |b: f64| b / 1024.0;
    println!(
        "{name}: x{} runs, {} B streamed, {:.1} durable events and {:.1} commits per run",
        r.iterations, r.streamed_text_bytes, r.durable_events_per_run, r.commits_per_run
    );
    let f = r.frames_per_commit;
    println!(
        "  frames/commit: mean {:.1}, p50 {:.0}, p90 {:.0}, max {:.0} ({} B pages)",
        f.mean, f.p50, f.p90, f.max, r.page_size
    );
    println!(
        "  WAL: {:.1} KiB/run, {:.1} KiB/commit, {:.1} KiB/durable event, {:.2} KB/KB",
        kib(r.wal_bytes_per_run),
        kib(r.wal_bytes_per_commit),
        kib(r.wal_bytes_per_event),
        r.wal_kb_per_kb
    );
    println!(
        "  checkpoint: {:.1} KiB/run if once per run, {:.1} KiB/run over the window; \
         WAL + per-run checkpoint = {:.2} KB/KB",
        kib(r.ckpt_bytes_per_run_each),
        kib(r.ckpt_bytes_per_run_window),
        r.total_kb_per_kb_each
    );
    let at: Vec<String> = r
        .ckpt_bytes_per_run_at
        .iter()
        .map(|(secs, b)| format!("{:.1} KiB @ {secs} s", kib(*b)))
        .collect();
    println!("  checkpoint per run by cadence: {}", at.join(", "));
    println!(
        "  check: wchar {} KiB/run vs predicted {:.1} KiB/run; {} mismatched frames",
        r.wchar_per_run
            .map_or("n/a".into(), |w| format!("{:.1}", kib(w))),
        kib(r.predicted_wchar_per_run),
        r.mismatched_frames
    );
    println!("  by b-tree (frames/run, share, distinct pages/run, pages at end):");
    for b in &r.by_btree {
        println!(
            "    {:<22} {:>7.2} {:>5.1}% {:>7.2} {:>6}",
            b.btree,
            b.frames_per_run,
            b.share * 100.0,
            b.distinct_pages_per_run,
            b.pages_at_end
        );
    }
    println!("  by commit kind (per run, mean frames):");
    for k in &r.by_commit_kind {
        println!(
            "    {:>5.2} x {:>5.1}  {}",
            k.per_run, k.mean_frames, k.kind
        );
    }
}

/// Every supported fixture, then the synthetic variants (if any) as one more fixture.
pub async fn run(
    fixtures: &[PathBuf],
    synthetic: &[PathBuf],
    speed: Speed,
    iterations: usize,
    db_dir: &Path,
) -> anyhow::Result<(Vec<WalReport>, Vec<(PathBuf, String)>)> {
    let mut reports = Vec::new();
    let mut skipped = Vec::new();
    for f in fixtures {
        let t = load(f)?;
        if let Some(why) = unsupported(&t) {
            skipped.push((f.clone(), why));
            continue;
        }
        reports.push(run_fixture(std::slice::from_ref(f), speed, iterations, db_dir).await?);
    }
    if !synthetic.is_empty() {
        reports.push(run_fixture(synthetic, speed, iterations, db_dir).await?);
    }
    Ok((reports, skipped))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_checkpoint_model_honours_both_triggers() {
        // 100 frames per 10 s iteration, all on the same 10 pages after the first 90 distinct.
        let it = |i: u32| {
            let at = f64::from(i + 1) * 10.0;
            let pages: Vec<u32> = (0..90).map(|p| 1000 * (i + 1) + p).chain(0..10).collect();
            (at, pages)
        };
        let run: Vec<_> = (0..24).map(it).collect();
        // Time alone at 30 s: a checkpoint every 3 iterations, each copying 3 x 90 + 10 pages.
        assert_eq!(modelled_checkpoint_pages(&run, 30.0), 8 * 280);
        // At 300 s the size trigger (1,000 frames = 10 iterations) fires first: 10 + 10 + 4
        // iterations, not one 240 s bucket.
        assert_eq!(
            modelled_checkpoint_pages(&run, 300.0),
            (900 + 10) + (900 + 10) + (360 + 10)
        );
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn attributes_every_commit_of_a_real_run() {
        let dir = tempfile::tempdir().unwrap();
        let path = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../fixtures/short-chat.json");
        let r = run_fixture(&[path], Speed::INSTANT, 2, dir.path())
            .await
            .unwrap();
        assert!(r.commits_per_run >= 2.0, "{r:?}");
        assert!(r.durable_events_per_run >= 4.0, "{r:?}");
        // Every turn writes its events.
        assert!(r.by_btree.iter().any(|b| b.btree == "events"), "{r:?}");
        let shares: f64 = r.by_btree.iter().map(|b| b.share).sum();
        assert!((shares - 1.0).abs() < 1e-9);
        // The frames account for what the kernel saw the store threads write.
        if let Some(w) = r.wchar_per_run {
            let err = (w - r.predicted_wchar_per_run).abs() / w;
            assert!(
                err < 0.05,
                "wchar {w} vs predicted {}",
                r.predicted_wchar_per_run
            );
        }
    }
}
