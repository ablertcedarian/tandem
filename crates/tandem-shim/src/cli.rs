//! The `tandem-shim` command line, shared by the `tandem-shim` binary and by `tandemd`, which
//! runs as its own shim when no separate binary sits next to it (see [`is_shim_invocation`]).
//!
//! `tandem-shim --socket PATH [options] -- PROGRAM [ARGS...]`
//!
//! The shim's own environment is passed to the child unchanged; the daemon builds it.

use std::path::PathBuf;
use std::time::Duration;

use clap::Parser;
use jsonl_rpc::ChildSpec;

use crate::ShimConfig;

/// Whether this process's arguments are a shim's: `--socket …` (a launch), the landlock
/// trampoline, or the sandbox plan. `tandemd`'s own command line never starts with these.
pub fn is_shim_invocation() -> bool {
    std::env::args_os().nth(1).is_some_and(|a| {
        a == "--socket" || a == crate::sandbox::LANDLOCK_EXEC_ARG || a == "__sandbox-plan"
    })
}

#[derive(Debug, Parser)]
#[command(
    name = "tandem-shim",
    about = "Holds a harness child's stdio across daemon restarts"
)]
struct Args {
    /// Per-session unix socket (created 0600 in a 0700 directory).
    #[arg(long)]
    socket: PathBuf,
    #[arg(long, default_value_t = ShimConfig::DEFAULT_REPLAY_BYTES)]
    replay_bytes: usize,
    /// Shut the child down after this long without a daemon.
    #[arg(long, default_value_t = ShimConfig::DEFAULT_ORPHAN_TIMEOUT.as_millis() as u64)]
    orphan_timeout_ms: u64,
    /// After the child exits, wait this long for a daemon to collect its output.
    #[arg(long, default_value_t = ShimConfig::DEFAULT_EXIT_LINGER.as_millis() as u64)]
    exit_linger_ms: u64,
    /// OS sandbox for the child (SPEC §10.6): a JSON `SandboxSpec` the daemon wrote (0600).
    #[arg(long = "sandbox-spec")]
    sandbox_spec: Option<PathBuf>,
    /// The harness command.
    #[arg(last = true, required = true)]
    command: Vec<std::ffi::OsString>,
}

/// Runs the shim (or its trampoline / plan) from this process's arguments.
pub fn main() -> std::process::ExitCode {
    // The landlock trampoline: restrict this process, then become the harness.
    let raw: Vec<std::ffi::OsString> = std::env::args_os().collect();
    if raw
        .get(1)
        .is_some_and(|a| a == crate::sandbox::LANDLOCK_EXEC_ARG)
    {
        return landlock_exec(&raw[2..]);
    }
    // Diagnostics: the command a spec turns `true` into, one argument per line; a multi-line
    // argument (the Seatbelt profile) is followed by `__END_PROFILE__`.
    if raw.get(1).is_some_and(|a| a == "__sandbox-plan") {
        return sandbox_plan(raw.get(2));
    }
    let args = Args::parse();
    tracing_subscriber::fmt()
        .with_writer(std::io::stderr)
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_env("TANDEM_SHIM_LOG")
                .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("info")),
        )
        .init();
    // Leave the daemon's session and process group before anything else.
    if let Err(e) = jsonl_rpc::sys::setsid() {
        tracing::warn!("setsid failed: {e}");
    }
    // Orphans of the harness's tree (a tool's `cmd &` whose shell exited, a double fork) are
    // re-parented to the shim instead of init, so the daemon's peer ancestry check still sees
    // them as the harness's (SPEC §10.6); the server reaps them.
    crate::server::become_subreaper();
    let mut command = args.command.into_iter();
    let Some(mut program) = command.next() else {
        return std::process::ExitCode::from(2);
    };
    let mut child_args: Vec<std::ffi::OsString> = command.collect();
    if let Some(file) = &args.sandbox_spec {
        match crate::sandbox::SandboxSpec::read_from(file) {
            Ok(spec) => {
                let exe = std::env::current_exe().unwrap_or_else(|_| "tandem-shim".into());
                tracing::info!(backend = spec.backend.as_str(), "sandboxing the child");
                (program, child_args) =
                    crate::sandbox::wrap_command(&spec, file, &exe, program, child_args);
            }
            Err(e) => {
                // Never fall back to running unsandboxed when the daemon asked for a sandbox.
                tracing::error!("cannot read sandbox spec {}: {e}", file.display());
                return std::process::ExitCode::from(1);
            }
        }
    }
    let child = ChildSpec {
        program,
        args: child_args,
        env: std::env::vars_os().collect(),
        cwd: None,
        parent_death_signal: None,
        fd_files: Vec::new(),
    };
    let config = ShimConfig {
        socket: args.socket,
        child,
        replay_bytes: args.replay_bytes,
        orphan_timeout: Duration::from_millis(args.orphan_timeout_ms),
        exit_linger: Duration::from_millis(args.exit_linger_ms),
    };
    // One thread: the thread that forks the child is the one PR_SET_PDEATHSIG watches.
    let rt = match tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
    {
        Ok(rt) => rt,
        Err(e) => {
            tracing::error!("runtime: {e}");
            return std::process::ExitCode::from(1);
        }
    };
    match rt.block_on(crate::run(config)) {
        Ok(exit) => {
            tracing::info!("child ended: {exit}");
            std::process::ExitCode::SUCCESS
        }
        Err(e) => {
            tracing::error!("tandem-shim: {e}");
            std::process::ExitCode::from(1)
        }
    }
}

/// `tandem-shim __landlock-exec <spec> -- program args…`: applies the spec's landlock ruleset
/// and the connect guard (`crate::connect_guard`) and runs the program under them. A
/// spec that cannot be applied stops the launch with exit code 126 and a message on stderr
/// (the shim log); it never runs the program unconfined.
fn landlock_exec(rest: &[std::ffi::OsString]) -> std::process::ExitCode {
    let fail = |msg: String| {
        eprintln!("tandem-shim sandbox: {msg}");
        std::process::ExitCode::from(126)
    };
    let (Some(spec), Some(sep)) = (rest.first(), rest.get(1)) else {
        return fail("usage: __landlock-exec <spec> -- program args".into());
    };
    if sep != "--" || rest.len() < 3 {
        return fail("usage: __landlock-exec <spec> -- program args".into());
    }
    let spec = match crate::sandbox::SandboxSpec::read_from(std::path::Path::new(spec)) {
        Ok(s) => s,
        Err(e) => return fail(format!("reading the spec: {e}")),
    };
    #[cfg(target_os = "linux")]
    {
        fail(crate::connect_guard::sandboxed_exec(
            &spec,
            &rest[2],
            &rest[3..],
        ))
    }
    #[cfg(not(target_os = "linux"))]
    {
        let _ = spec;
        fail("landlock is Linux-only".into())
    }
}

/// `tandem-shim __sandbox-plan <spec>`: prints what the shim would exec for `true`.
fn sandbox_plan(file: Option<&std::ffi::OsString>) -> std::process::ExitCode {
    let Some(file) = file else {
        eprintln!("usage: __sandbox-plan <spec>");
        return std::process::ExitCode::from(2);
    };
    let path = std::path::Path::new(file);
    let spec = match crate::sandbox::SandboxSpec::read_from(path) {
        Ok(s) => s,
        Err(e) => {
            eprintln!("{e}");
            return std::process::ExitCode::from(1);
        }
    };
    let exe = std::env::current_exe().unwrap_or_else(|_| "tandem-shim".into());
    let (program, args) =
        crate::sandbox::wrap_command(&spec, path, &exe, "true".into(), Vec::new());
    println!("{}", program.to_string_lossy());
    for a in args {
        let a = a.to_string_lossy();
        println!("{a}");
        if a.contains('\n') {
            println!("__END_PROFILE__");
        }
    }
    std::process::ExitCode::SUCCESS
}
