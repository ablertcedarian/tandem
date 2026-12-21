//! Harness-only baseline: fixture → `ReplayHarness` → `Autopilot`, with no daemon in between.
//! It proves each fixture is self-consistent, measures how faithfully the replay keeps the
//! recorded cadence, and gives the floor under the daemon's in→out number (one channel hop
//! between harness and consumer).

use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use anyhow::{Context, bail};
use serde::Serialize;
use tandem_fixtures::{Entry, Transcript};
use tandem_proto::{
    AccountId, Author, AuthorKind, InteractionMode, PrincipalId, RuntimeMode, ThreadId,
};
use tandemd::harness::replay::{Autopilot, ReplayHarness, ReplayOptions, Speed};
use tandemd::harness::{AccountEnv, AccountHome, Harness, SandboxProfile, SessionSpec, TurnSpec};
use tokio::sync::mpsc;

use crate::stats::Summary;

#[derive(Debug, Clone, Serialize)]
pub struct FixtureReport {
    pub fixture: PathBuf,
    pub scenario: String,
    pub iterations: usize,
    pub events: usize,
    pub commands: usize,
    /// UTF-8 bytes of streamed text (`text_delta`), the denominator of the §0 SQLite budget.
    pub streamed_text_bytes: usize,
    /// Sum of recorded delays at speed 1.
    pub nominal_ms: f64,
    /// Median wall time per replay.
    pub elapsed_p50_ms: f64,
    /// How far the median replay ran over the scaled recording; `None` at wire speed.
    pub schedule_overrun_pct: Option<f64>,
    /// Emit → consumer receive, per event across all iterations.
    pub hop: Option<Summary>,
}

/// Fixture shape, independent of playback.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Shape {
    pub events: usize,
    pub commands: usize,
    pub streamed_text_bytes: usize,
    pub nominal_ms: u64,
}

pub fn shape(t: &Transcript) -> Shape {
    let mut s = Shape {
        events: 0,
        commands: 0,
        streamed_text_bytes: 0,
        nominal_ms: 0,
    };
    for entry in &t.entries {
        match entry {
            Entry::EmitInbound {
                frame, after_ms, ..
            } => {
                s.events += 1;
                s.nominal_ms += after_ms.unwrap_or(0);
                if frame["type"] == "text_delta" {
                    s.streamed_text_bytes += frame["text"].as_str().map_or(0, str::len);
                }
            }
            Entry::ExpectOutbound { .. } => s.commands += 1,
            Entry::Exit { .. } => {}
        }
    }
    s
}

pub fn load(path: &Path) -> anyhow::Result<Transcript> {
    let text = std::fs::read_to_string(path).with_context(|| path.display().to_string())?;
    Transcript::from_json(&text).with_context(|| path.display().to_string())
}

pub fn spec() -> SessionSpec {
    SessionSpec {
        thread_id: ThreadId::new(),
        account: AccountEnv {
            account_id: AccountId::new(),
            home: AccountHome::Default,
            env: vec![],
        },
        cwd: std::env::temp_dir(),
        model: None,
        effort: None,
        mode: RuntimeMode::ApprovalRequired,
        interaction: InteractionMode::Default,
        mcp: vec![],
        sandbox: SandboxProfile::default(),
        resume: None,
        fork_at: None,
    }
}

pub fn pilot() -> Autopilot {
    Autopilot {
        turn: TurnSpec {
            text: String::new(),
            attachments: vec![],
            author: Author {
                principal: PrincipalId::new(),
                kind: AuthorKind::Human,
                name: Some("bench".into()),
            },
            cap: RuntimeMode::ApprovalRequired,
            interaction: InteractionMode::Default,
            turn_cap: None,
        },
    }
}

pub async fn run(path: &Path, speed: Speed, iterations: usize) -> anyhow::Result<FixtureReport> {
    let transcript = load(path)?;
    let shape = shape(&transcript);
    let pilot = pilot();
    let mut hops = Vec::with_capacity(shape.events * iterations);
    let mut elapsed = Vec::with_capacity(iterations);
    for _ in 0..iterations {
        let (tx, mut rx) = mpsc::unbounded_channel();
        let options = ReplayOptions {
            speed,
            probe: Some(tx),
        };
        let harness = ReplayHarness::new(transcript.clone(), options)?;
        let mut session = harness.open(spec()).await?;
        let start = Instant::now();
        let flight = pilot
            .fly(&mut session, &transcript)
            .await
            .with_context(|| path.display().to_string())?;
        elapsed.push(start.elapsed());
        for report in harness.take_reports() {
            if let Some(e) = report.error {
                bail!("{}: {e}", path.display());
            }
        }
        // Emits are stamped in order and the pilot received them in order; trailing exit
        // events are not stamped and fall off the zip.
        let mut received = flight.received.iter();
        while let Ok(stamp) = rx.try_recv() {
            let Some((_, at)) = received.next() else {
                break;
            };
            hops.push(at.saturating_duration_since(stamp.at));
        }
    }
    let elapsed_p50 = Summary::of(&elapsed).map_or(0.0, |s| s.p50_us / 1e3);
    let scaled = speed
        .delay(Some(shape.nominal_ms))
        .map(|d: Duration| d.as_secs_f64() * 1e3);
    Ok(FixtureReport {
        fixture: path.to_owned(),
        scenario: transcript.scenario.clone(),
        iterations,
        events: shape.events,
        commands: shape.commands,
        streamed_text_bytes: shape.streamed_text_bytes,
        nominal_ms: shape.nominal_ms as f64,
        elapsed_p50_ms: elapsed_p50,
        schedule_overrun_pct: scaled.map(|s| (elapsed_p50 - s) / s * 100.0),
        hop: Summary::of(&hops),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fixture(name: &str) -> PathBuf {
        Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../../fixtures")
            .join(name)
    }

    #[test]
    fn shape_counts_streamed_bytes() {
        let s = shape(&load(&fixture("short-chat.json")).unwrap());
        assert_eq!(s.commands, 2);
        assert_eq!(
            s.streamed_text_bytes,
            "tandem is a control plane that drives the coding agents you already use from one \
             fast desktop, phone and web UI."
                .len()
        );
        assert!(s.nominal_ms > 500);
    }

    #[tokio::test]
    async fn baseline_measures_every_emit() {
        let path = fixture("long-tools-approval.json");
        let r = run(&path, Speed::INSTANT, 2).await.unwrap();
        assert_eq!(r.hop.unwrap().count, 2 * r.events);
        assert_eq!(r.schedule_overrun_pct, None);
        assert!(r.streamed_text_bytes > 1500);
    }

    #[tokio::test]
    async fn a_broken_fixture_fails_the_run() {
        let dir = tempfile::tempdir().unwrap();
        let mut t = load(&fixture("short-chat.json")).unwrap();
        // A command no actor could ever send.
        let Entry::ExpectOutbound { frame, .. } = &mut t.entries[1] else {
            panic!("entry 1 is the prompt")
        };
        frame["type"] = "warp".into();
        let path = dir.path().join("broken.json");
        std::fs::write(&path, serde_json::to_string(&t).unwrap()).unwrap();
        assert!(run(&path, Speed::INSTANT, 1).await.is_err());
    }
}
