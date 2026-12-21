//! `tandemd` command line.

use std::path::PathBuf;

use clap::{Parser, Subcommand};

#[derive(Debug, Parser)]
#[command(name = "tandemd", version, about = "tandem daemon")]
pub struct Cli {
    /// State directory (default: $TANDEM_HOME or ~/.tandem).
    #[arg(long, global = true, env = "TANDEM_HOME")]
    pub home: Option<PathBuf>,
    #[command(subcommand)]
    pub command: Command,
}

#[derive(Debug, Subcommand)]
pub enum Command {
    /// Run the daemon in the foreground (systemd / LaunchAgent run this).
    #[command(alias = "run")]
    Serve(ServeArgs),
    /// Splice this process's stdio to the daemon socket (used over ssh); starts the daemon
    /// when it is not running.
    Attach {
        #[arg(long, required = true)]
        stdio: bool,
        /// Socket path (default: <home>/run/daemon.sock). With an explicit socket the daemon
        /// is never started.
        #[arg(long)]
        socket: Option<PathBuf>,
    },
    /// Check harness versions, sandbox, linger, sockets and relay link.
    Doctor,
    /// Serve one MCP gateway endpoint as a stdio MCP server, for agents without HTTP MCP
    /// (the ACP driver lists this in `session/new.mcpServers`). The bearer comes from an
    /// environment variable, never argv.
    #[command(hide = true)]
    McpBridge {
        /// The gateway endpoint (`http://127.0.0.1:<port>/mcp/<slug>`).
        #[arg(long)]
        url: String,
        /// Environment variable holding the bearer token.
        #[arg(long, default_value = crate::mcp::bridge::TOKEN_ENV)]
        token_env: String,
    },
    /// Print how many runs are open (started, not ended) in <home>/state/tandem.db, read-only
    /// beside a running daemon. `scripts/deploy-daemon.sh --when-idle` waits for 0.
    OpenRuns,
}

#[derive(Debug, Clone, Default, clap::Args)]
pub struct ServeArgs {
    /// Also serve the dev-only loopback WebSocket on this port (0 picks a free one). The URL
    /// and bearer token are written to <home>/run/dev-ws.json.
    #[arg(long)]
    pub dev_ws: Option<u16>,
    /// Bearer token for the dev WebSocket (at least 16 bytes; random when unset).
    #[arg(long, env = "TANDEM_DEV_WS_TOKEN", hide_env_values = true)]
    pub dev_ws_token: Option<String>,
    /// Run the direct listener on exactly this address (`ip:port`, port 0 picks one) whatever
    /// the `network.direct.*` settings say. `--dev-ws` implies `127.0.0.1:0` for local tools.
    #[arg(long)]
    pub direct: Option<std::net::SocketAddr>,
    /// With `--dev-ws`, take the direct listener from the `network.direct.*` settings instead of
    /// the implied loopback address (UI tests of Settings › Network access).
    #[arg(long, conflicts_with = "direct")]
    pub direct_from_settings: bool,
    /// Register a replay fixture as a harness (`acp` agent `replay:<file stem>`). Repeatable.
    #[arg(long = "fixture")]
    pub fixtures: Vec<PathBuf>,
    /// Do not register the real Claude, Codex and ACP drivers (replay fixtures only) and do
    /// not pre-warm Codex.
    #[arg(long, env = "TANDEM_NO_DRIVERS")]
    pub no_drivers: bool,
    /// Register the UI bench agent (`acp` agent `bench`, `harness::bench`): stamped token
    /// streams and long threads for bench/ui. Spawns nothing.
    #[arg(long, hide = true)]
    pub bench_harness: bool,
    /// Replay speed multiplier for fixtures; `inf` skips recorded delays.
    #[arg(long, default_value = "1")]
    pub replay_speed: f64,
    /// Close a harness session this many seconds after its thread went quiet.
    #[arg(long, default_value_t = 300.0)]
    pub session_idle_close_secs: f64,
    /// Flush streaming text to the store once this many bytes are pending (default 32 KiB).
    #[arg(long, hide = true)]
    pub chunk_min_bytes: Option<usize>,
    /// Minimum interval between chunk flushes in milliseconds (capped by the SPEC cadence).
    #[arg(long, hide = true)]
    pub chunk_interval_ms: Option<u64>,
    /// Unload an idle thread's actor after this many seconds (tests).
    #[arg(long, hide = true)]
    pub unload_after_secs: Option<f64>,
    /// The `tandem-shim` binary (default: next to `tandemd`).
    #[arg(long, hide = true)]
    pub shim: Option<PathBuf>,
    /// Never run shims in their own systemd user scope (tests; default: detect).
    #[arg(long, hide = true)]
    pub no_systemd_scope: bool,
}

#[cfg(test)]
mod tests {
    use super::*;
    use clap::CommandFactory;

    #[test]
    fn cli_definition_is_valid_and_parses() {
        Cli::command().debug_assert();
        let cli = Cli::try_parse_from(["tandemd", "attach", "--stdio"]).unwrap();
        assert!(matches!(
            cli.command,
            Command::Attach {
                stdio: true,
                socket: None
            }
        ));
        assert!(Cli::try_parse_from(["tandemd", "attach"]).is_err());
        let cli = Cli::try_parse_from(["tandemd", "--home", "/h", "open-runs"]).unwrap();
        assert!(matches!(cli.command, Command::OpenRuns));
        let cli =
            Cli::try_parse_from(["tandemd", "--home", "/x", "run", "--dev-ws", "7777"]).unwrap();
        assert_eq!(cli.home, Some(PathBuf::from("/x")));
        assert!(matches!(
            cli.command,
            Command::Serve(ServeArgs {
                dev_ws: Some(7777),
                ..
            })
        ));
        let cli = Cli::try_parse_from([
            "tandemd",
            "serve",
            "--fixture",
            "a.json",
            "--fixture",
            "b.json",
            "--replay-speed",
            "inf",
        ])
        .unwrap();
        let Command::Serve(args) = cli.command else {
            panic!("serve")
        };
        assert_eq!(args.fixtures.len(), 2);
        assert!(args.replay_speed.is_infinite());
    }
}
