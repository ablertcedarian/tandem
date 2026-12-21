//! `bench/replay` (SPEC §13): replays fixtures through the fake harness and reports the §0
//! daemon budgets. `--target harness` runs today (fixture consistency, replay cadence, the
//! harness→consumer hop). `--target daemon` drives an in-process tandemd with a headless client
//! over the real protocol (in→out latency, wire bytes, SQLite bytes, commit latency).
//! `--target drivers` replays the recorded Claude, Codex and ACP fixtures through the real
//! drivers. See bench/README.md for the budget → bench map.

mod daemon;
mod drivers;
mod harness;
mod procio;
mod rss;
mod stats;
mod synth;
mod walamp;

use std::path::{Path, PathBuf};
use std::process::ExitCode;

use anyhow::Context;
use clap::{Parser, ValueEnum};
use serde::Serialize;
use tandemd::harness::replay::Speed;

#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
enum Target {
    Harness,
    Daemon,
    /// Charge every WAL frame to the table or index it wrote (write amplification).
    Wal,
    Drivers,
    /// The real `tandemd` binary idle with `--threads` loaded threads (SPEC §0 RSS budget).
    Rss,
}

#[derive(Debug, Parser)]
#[command(
    name = "replay",
    about = "Replay fixtures through tandem and report §0 budgets"
)]
struct Args {
    /// Fixture files; defaults to every `*.json` in the repo's `fixtures/`.
    #[arg(long = "fixture")]
    fixtures: Vec<PathBuf>,
    /// Playback speed multiplier; `inf` (default) skips recorded delays (wire speed).
    #[arg(long, default_value = "inf")]
    speed: f64,
    #[arg(long, default_value_t = 20)]
    iterations: usize,
    #[arg(long, value_enum, default_value = "harness")]
    target: Target,
    /// Print the report as JSON.
    #[arg(long)]
    json: bool,
    /// Where `--target daemon` puts its database. SQLite byte counts need a directory on a
    /// real block device (not tmpfs).
    #[arg(long)]
    db_dir: Option<PathBuf>,
    /// Also replay a generated stream of this many KiB (one assistant message), written into
    /// the db dir. Its cadence is `--synthetic-rate`; at `--speed inf` no chunk is ever due.
    #[arg(long)]
    synthetic_kb: Option<usize>,
    /// Bytes per second of the synthetic stream at speed 1.
    #[arg(long, default_value_t = 4000)]
    synthetic_rate: u64,
    /// Bytes per delta of the synthetic stream.
    #[arg(long, default_value_t = 40)]
    synthetic_delta: usize,
    /// L2 caps the `--target daemon` client offers: `none` (pre-M5: everything on channel 0),
    /// `channels` (channel plan only) or `zstd` (channel plan + streaming zstd, the default).
    #[arg(long, default_value = "zstd")]
    wire_caps: String,
    /// Only the synthetic stream, not the checked-in fixtures.
    #[arg(long)]
    synthetic_only: bool,
    /// `--target rss`: loaded threads (one turn each).
    #[arg(long, default_value_t = 20)]
    threads: usize,
    /// `--target rss`: the daemon binary (default target/release/tandemd).
    #[arg(long)]
    tandemd: Option<PathBuf>,
}

#[derive(Debug, Serialize)]
struct Report {
    target: &'static str,
    speed: Option<f64>,
    fixtures: Vec<harness::FixtureReport>,
}

fn default_fixtures() -> anyhow::Result<Vec<PathBuf>> {
    let dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../fixtures");
    let mut paths: Vec<PathBuf> = std::fs::read_dir(&dir)
        .with_context(|| dir.display().to_string())?
        .filter_map(|e| e.ok().map(|e| e.path()))
        .filter(|p| p.extension().is_some_and(|x| x == "json"))
        .collect();
    paths.sort();
    Ok(paths)
}

fn print_human(r: &Report) {
    println!(
        "bench/replay target={} speed={}",
        r.target,
        r.speed.map_or("inf".into(), |s| s.to_string())
    );
    for f in &r.fixtures {
        let name = f.fixture.file_name().unwrap_or_default().to_string_lossy();
        println!(
            "{name}: {} events, {} commands, {} B streamed, x{} runs, elapsed p50 {:.1} ms",
            f.events, f.commands, f.streamed_text_bytes, f.iterations, f.elapsed_p50_ms
        );
        if let Some(pct) = f.schedule_overrun_pct {
            println!(
                "  cadence: {pct:+.2}% vs recording ({:.0} ms nominal)",
                f.nominal_ms
            );
        }
        if let Some(h) = f.hop {
            println!(
                "  harness->consumer hop: p50 {:.1} us, p99 {:.1} us, max {:.1} us (n={})",
                h.p50_us, h.p99_us, h.max_us, h.count
            );
        }
    }
}

#[tokio::main]
async fn main() -> ExitCode {
    let args = Args::parse();
    match run(args).await {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("replay: {e:#}");
            ExitCode::FAILURE
        }
    }
}

async fn run(args: Args) -> anyhow::Result<()> {
    anyhow::ensure!(args.iterations > 0, "--iterations must be at least 1");
    let speed = Speed(args.speed);
    let fixtures_given = !args.fixtures.is_empty();
    if args.target == Target::Rss {
        let fixture = args.fixtures.first().cloned().unwrap_or_else(|| {
            Path::new(env!("CARGO_MANIFEST_DIR")).join("../../fixtures/short-chat.json")
        });
        let r = rss::run(args.tandemd.clone(), fixture, args.threads).await?;
        if args.json {
            println!("{}", serde_json::to_string_pretty(&r)?);
        } else {
            rss::print_human(&r);
        }
        return Ok(());
    }
    if args.target == Target::Drivers {
        let fixtures = if fixtures_given {
            args.fixtures.clone()
        } else {
            drivers::default_fixtures()?
        };
        let mut reports = Vec::new();
        for path in &fixtures {
            reports.push(drivers::run(path, args.iterations).await?);
        }
        if args.json {
            let out = serde_json::json!({"target": "drivers", "fixtures": reports});
            println!("{}", serde_json::to_string_pretty(&out)?);
        } else {
            println!("bench/replay target=drivers (wire speed)");
            for r in &reports {
                drivers::print_human(r);
            }
        }
        return Ok(());
    }
    let mut fixtures = if args.synthetic_only {
        Vec::new()
    } else if !fixtures_given {
        default_fixtures()?
    } else {
        args.fixtures.clone()
    };
    let db_dir = match &args.db_dir {
        Some(d) => d.clone(),
        None => std::env::current_dir()?,
    };
    // The wal target gives every iteration (and its warm-up) a text of its own; the others
    // replay one variant.
    let mut synthetic = Vec::new();
    if let Some(kb) = args.synthetic_kb {
        anyhow::ensure!(args.synthetic_rate > 0 && args.synthetic_delta > 0);
        let variants = if args.target == Target::Wal {
            args.iterations + 1
        } else {
            1
        };
        for seed in 0..variants as u64 {
            synthetic.push(synth::write(
                &db_dir,
                kb,
                args.synthetic_rate,
                args.synthetic_delta,
                seed,
            )?);
        }
    }
    if args.target == Target::Wal {
        let (reports, skipped) =
            walamp::run(&fixtures, &synthetic, speed, args.iterations, &db_dir).await?;
        if args.json {
            println!("{}", serde_json::to_string_pretty(&reports)?);
        } else {
            println!(
                "bench/replay target=wal speed={}",
                if args.speed.is_finite() {
                    args.speed.to_string()
                } else {
                    "inf".into()
                }
            );
            for r in &reports {
                walamp::print_human(r);
            }
        }
        for (f, why) in &skipped {
            eprintln!("{}: skipped, {why}", f.display());
        }
        return Ok(());
    }
    fixtures.extend(synthetic);
    if args.target == Target::Daemon {
        let caps: Vec<String> = match args.wire_caps.as_str() {
            "none" => Vec::new(),
            "channels" => vec![tandem_proto::caps::CHANNELS.to_owned()],
            "zstd" => tandemd::link::wire_caps(),
            other => anyhow::bail!("--wire-caps: unknown value {other} (none, channels, zstd)"),
        };
        let _ = daemon::WIRE_CAPS.set(caps);
        let (reports, skipped) = daemon::run(&fixtures, speed, args.iterations, &db_dir).await?;
        if args.json {
            let skipped: Vec<_> = skipped
                .iter()
                .map(|(f, why)| serde_json::json!({ "fixture": f, "reason": why }))
                .collect();
            let out = serde_json::json!({
                "target": "daemon",
                "speed": args.speed.is_finite().then_some(args.speed),
                "fixtures": reports,
                "skipped": skipped,
            });
            println!("{}", serde_json::to_string_pretty(&out)?);
        } else {
            println!(
                "bench/replay target=daemon speed={}",
                if args.speed.is_finite() {
                    args.speed.to_string()
                } else {
                    "inf".into()
                }
            );
            for r in &reports {
                daemon::print_human(r);
            }
            for (f, why) in &skipped {
                println!("{}: skipped, {why}", f.display());
            }
        }
        return Ok(());
    }
    let mut report = Report {
        target: "harness",
        speed: args.speed.is_finite().then_some(args.speed),
        fixtures: Vec::new(),
    };
    for path in &fixtures {
        report
            .fixtures
            .push(harness::run(path, speed, args.iterations).await?);
    }
    if args.json {
        println!("{}", serde_json::to_string_pretty(&report)?);
    } else {
        print_human(&report);
    }
    Ok(())
}
