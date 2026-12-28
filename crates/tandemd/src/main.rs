use std::time::Duration;

use clap::Parser;
use tandemd::cli::{Cli, Command};
use tandemd::harness::replay::Speed;
use tandemd::serve::{ServeOptions, chunk_policy, serve};
use tandemd::transport::{TandemPaths, attach};
use tracing_subscriber::Layer;

fn main() -> std::process::ExitCode {
    // `tandemd` doubles as `tandem-shim` (the daemon launches itself as the shim when no
    // separate binary sits next to it): decided before any runtime exists, since the shim
    // forks its child from a single thread.
    if tandem_shim::cli::is_shim_invocation() {
        return tandem_shim::cli::main();
    }
    let rt = match tokio::runtime::Builder::new_multi_thread().enable_all().build() {
        Ok(rt) => rt,
        Err(e) => {
            eprintln!("Error: {e}");
            return std::process::ExitCode::FAILURE;
        }
    };
    match rt.block_on(run()) {
        Ok(()) => std::process::ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("Error: {e:?}");
            std::process::ExitCode::FAILURE
        }
    }
}

/// Started as the Mac app's LaunchAgent (apps/desktop/src-tauri/launchd); launchd names the job.
fn launched_by_launchd() -> bool {
    std::env::var_os("XPC_SERVICE_NAME").is_some_and(|v| v == "dev.tandem.daemon")
}

/// `logs/daemon.log`, the file a daemon started by `attach` logs to as well.
fn open_log(home: Option<std::path::PathBuf>) -> Option<std::fs::File> {
    let paths = match home {
        Some(home) => TandemPaths::new(home),
        None => TandemPaths::from_env().ok()?,
    };
    paths.ensure_dirs().ok()?;
    std::fs::File::options()
        .create(true)
        .append(true)
        .open(paths.logs().join("daemon.log"))
        .ok()
}

async fn run() -> anyhow::Result<()> {
    // Logs go to stderr: stdout is the protocol stream under `attach --stdio`.
    use tracing_subscriber::layer::SubscriberExt;
    use tracing_subscriber::util::SubscriberInitExt;
    let cli = Cli::parse();
    // The Mac's LaunchAgent gets no stderr (its plist cannot name a file under the user's home),
    // so a daemon started that way writes its own log file.
    let log_file = (matches!(cli.command, Command::Serve(_)) && launched_by_launchd())
        .then(|| open_log(cli.home.clone()))
        .flatten();
    let (writer, filter) = match log_file {
        Some(f) => (
            tracing_subscriber::fmt::writer::BoxMakeWriter::new(std::sync::Mutex::new(f)),
            std::env::var("RUST_LOG").unwrap_or_else(|_| "info".into()),
        ),
        None => (
            tracing_subscriber::fmt::writer::BoxMakeWriter::new(std::io::stderr),
            std::env::var("RUST_LOG").unwrap_or_default(),
        ),
    };
    tracing_subscriber::registry()
        .with(
            tracing_subscriber::fmt::layer()
                .with_writer(writer)
                .with_filter(tracing_subscriber::EnvFilter::builder().parse_lossy(filter)),
        )
        .with(tandemd::logring::layer())
        .init();
    if let Command::McpBridge { url, token_env } = &cli.command {
        // Runs inside the agent's sandbox: no state directory, nothing but the endpoint.
        let token = std::env::var(token_env).ok();
        let cfg =
            tandemd::mcp::bridge::BridgeConfig::new(url, token).map_err(|e| anyhow::anyhow!(e))?;
        tandemd::mcp::bridge::run(cfg, tokio::io::stdin(), tokio::io::stdout()).await?;
        return Ok(());
    }
    let paths = match cli.home {
        Some(home) => TandemPaths::new(home),
        None => TandemPaths::from_env()?,
    };
    match cli.command {
        Command::Attach { socket, .. } => {
            attach(&paths, socket.as_deref()).await?;
            Ok(())
        }
        Command::Serve(args) => {
            let mut opts = ServeOptions {
                dev_ws: args.dev_ws,
                dev_ws_token: args.dev_ws_token,
                direct: args.direct,
                direct_from_settings: args.direct_from_settings,
                fixtures: args.fixtures,
                replay_speed: Speed(args.replay_speed),
                bench_harness: args.bench_harness,
                ..ServeOptions::default()
            };
            opts.drivers.enabled = !args.no_drivers;
            opts.drivers.shim = args.shim;
            if args.no_systemd_scope {
                opts.drivers.systemd_scope = Some(false);
            }
            if let Some(s) = args.unload_after_secs {
                opts.actor.unload_after = Duration::from_secs_f64(s);
            }
            opts.actor.session_idle_close = Duration::from_secs_f64(args.session_idle_close_secs);
            opts.actor.chunk_policy = chunk_policy(args.chunk_min_bytes, args.chunk_interval_ms);
            serve(&paths, opts).await
        }
        // Handled before the state directory is resolved.
        Command::McpBridge { .. } => Ok(()),
        Command::OpenRuns => {
            println!("{}", tandem_store::open_run_count(&paths.db())?);
            Ok(())
        }
        Command::Doctor => {
            tokio::task::spawn_blocking(tandemd::user_path::init).await?;
            let path = tandemd::user_path::effective().into_string().ok();
            let checks = tandemd::doctor::checks(&paths, path.as_deref()).await;
            for c in &checks {
                println!(
                    "{} {}: {}",
                    if c.ok { "ok  " } else { "FAIL" },
                    c.name,
                    c.detail
                );
            }
            if checks.iter().any(|c| !c.ok) {
                std::process::exit(1);
            }
            Ok(())
        }
    }
}
