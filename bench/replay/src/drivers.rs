//! `--target drivers`: the real Claude, Codex and ACP drivers replaying their recorded
//! fixtures (`fixtures/{claude,codex,acp}/*.ndjson`) through the drivers' own fake-process
//! replayers, at wire speed. This covers the NDJSON decode, control protocol and inbox paths
//! that sit inside the §0 "harness token → pixels" budget and that the M0 replay harness
//! skips.
//!
//! Each session is split at its milestones (`DriveTiming`):
//! - `start`: open to `SessionStarted` (spawn, handshake). For ACP this includes the driver's
//!   `commands_wait` (300 ms): the recorded agents never send `available_commands_update`,
//!   so the driver waits out the timer before it reports the session, as it does live.
//! - `turn`: `SessionStarted` to the last adapter event before `Exited` (the scripted prompt,
//!   permission answers, cancel; the work whose cost per line the bench is after). No timer
//!   runs in it.
//! - `session`: open to the last event before `Exited` (`start` + `turn`).
//! - `teardown`: the whole replay, the drivers' shutdown grace (about 2 s for Codex and ACP,
//!   waiting for the fake process to exit) included; for reference only.
//!
//! `per_line_us` is `turn` p50 over every inbound line of the fixture: an upper bound on the
//! driver's cost per line (handshake lines are counted but their time is not), not a pure
//! parse time.

use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use anyhow::Context;
use serde::Serialize;
use tandem_fixtures::{Entry, Transcript};
use tandemd::harness::{acp, claude, codex};

use crate::stats::Summary;

#[derive(Debug, Serialize)]
pub struct DriverReport {
    pub fixture: PathBuf,
    pub driver: &'static str,
    /// Lines the recorded process sent the driver.
    pub inbound_lines: usize,
    pub adapter_events: usize,
    pub iterations: usize,
    /// Open to `SessionStarted`.
    pub start: Option<Summary>,
    /// `SessionStarted` to the last event before `Exited`.
    pub turn: Option<Summary>,
    /// Open to the last event before `Exited`.
    pub session: Option<Summary>,
    /// Open to `Exited` and the driver's shutdown, grace included.
    pub teardown: Option<Summary>,
    /// Turn p50 divided by inbound lines.
    pub per_line_us: Option<f64>,
}

/// Every recorded driver fixture under `fixtures/`.
pub fn default_fixtures() -> anyhow::Result<Vec<PathBuf>> {
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../fixtures");
    let mut out = Vec::new();
    for sub in ["claude", "codex", "acp"] {
        let dir = root.join(sub);
        let mut v: Vec<PathBuf> = std::fs::read_dir(&dir)
            .with_context(|| dir.display().to_string())?
            .filter_map(|e| e.ok().map(|e| e.path()))
            .filter(|p| p.extension().is_some_and(|x| x == "ndjson"))
            .collect();
        v.sort();
        out.extend(v);
    }
    Ok(out)
}

pub async fn run(path: &Path, iterations: usize) -> anyhow::Result<DriverReport> {
    let text = std::fs::read_to_string(path).with_context(|| path.display().to_string())?;
    let t = Transcript::from_ndjson(&text).with_context(|| path.display().to_string())?;
    let driver: &'static str = if t.protocol.starts_with("claude") {
        "claude"
    } else if t.protocol.starts_with("codex") {
        "codex"
    } else if t.protocol.starts_with("acp") {
        "acp"
    } else {
        anyhow::bail!("{}: unknown protocol {}", path.display(), t.protocol);
    };
    let inbound_lines = t
        .entries
        .iter()
        .filter(|e| matches!(e, Entry::EmitInbound { .. }))
        .count();
    let mut samples: Vec<Duration> = Vec::with_capacity(iterations);
    let mut starts: Vec<Duration> = Vec::with_capacity(iterations);
    let mut turns: Vec<Duration> = Vec::with_capacity(iterations);
    let mut whole: Vec<Duration> = Vec::with_capacity(iterations);
    let mut adapter_events = 0;
    for _ in 0..iterations {
        let start = Instant::now();
        let (events, error, timing) = match driver {
            "claude" => {
                let o = claude::fixture::replay(&t)
                    .await
                    .map_err(anyhow::Error::msg)?;
                (o.events.len(), o.error, o.timing)
            }
            "codex" => {
                let o = codex::fixture::replay(&t)
                    .await
                    .map_err(anyhow::Error::msg)?;
                (o.events.len(), o.error, o.timing)
            }
            _ => {
                let o = acp::fixture::replay(&t).await.map_err(anyhow::Error::msg)?;
                (o.events.len(), o.error, o.timing)
            }
        };
        whole.push(start.elapsed());
        let settled = timing
            .settled
            .with_context(|| format!("{}: no events", path.display()))?;
        let started = timing
            .started
            .with_context(|| format!("{}: no SessionStarted", path.display()))?;
        samples.push(settled.duration_since(start));
        starts.push(started.duration_since(start));
        turns.push(settled.duration_since(started));
        if let Some(e) = error {
            anyhow::bail!(
                "{}: driver diverged from the recording: {e}",
                path.display()
            );
        }
        adapter_events = events;
    }
    let session = Summary::of(&samples);
    let start = Summary::of(&starts);
    let turn = Summary::of(&turns);
    let teardown = Summary::of(&whole);
    let per_line_us = turn
        .filter(|_| inbound_lines > 0)
        .map(|s| s.p50_us / inbound_lines as f64);
    Ok(DriverReport {
        fixture: path.to_path_buf(),
        driver,
        inbound_lines,
        adapter_events,
        iterations,
        start,
        turn,
        session,
        teardown,
        per_line_us,
    })
}

pub fn print_human(r: &DriverReport) {
    let name = r.fixture.file_name().unwrap_or_default().to_string_lossy();
    print!(
        "{}/{name}: {} inbound lines -> {} adapter events, x{}",
        r.driver, r.inbound_lines, r.adapter_events, r.iterations
    );
    for (name, s) in [("start", r.start), ("turn", r.turn), ("session", r.session)] {
        if let Some(s) = s {
            print!(
                ", {name} p50 {:.2} ms p99 {:.2} ms",
                s.p50_us / 1e3,
                s.p99_us / 1e3
            );
        }
    }
    if let Some(u) = r.per_line_us {
        print!(", <= {u:.1} us/line");
    }
    if let Some(s) = r.teardown {
        print!(" (with shutdown: p50 {:.2} ms)", s.p50_us / 1e3);
    }
    println!();
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The ACP driver's 300 ms `commands_wait` (the recorded agents never send
    /// `available_commands_update`) lands in `start`, never in `turn`, so the per-line bound
    /// measures the driver and not a timer.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn acp_turn_excludes_the_commands_wait() {
        let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../fixtures/acp");
        let r = run(&root.join("v1-permission.ndjson"), 3).await.unwrap();
        let (start, turn) = (r.start.unwrap(), r.turn.unwrap());
        assert!(start.p50_us >= 300_000.0, "start {start:?}");
        assert!(turn.p50_us < 250_000.0, "turn {turn:?}");
        assert!(r.per_line_us.unwrap() < 25_000.0, "{:?}", r.per_line_us);
    }
}
