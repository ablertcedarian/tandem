//! Shims that outlive a daemon restart (SPEC §4.4 Startup).
//!
//! A Claude or ACP session's CLI runs under `tandem-shim` on a per-thread socket, and
//! `ShimLaunch::start` refuses a socket a live shim still serves. After a restart the actor
//! recovers the thread's run as `interrupted` and the next turn opens a session again, which
//! would fail with `AddrInUse` until the orphan's own timeout (30 min). Until the store
//! persists shim records for a full re-attach, the driver frees the socket here and the new
//! CLI resumes the conversation from the harness's own history (`SessionSpec::resume`).

use std::path::Path;
use std::time::Duration;

use super::HarnessError;

/// How long a shim gets to go away (stdin EOF, then TERM, then KILL inside the shim).
const FREE_WITHIN: Duration = Duration::from_secs(15);

/// Makes `socket` free for a new shim. `ours` is whether this daemon launched or attached the
/// shim serving it: that one is shutting down with its closed session, so only wait. Any other
/// live shim is an orphan from a previous daemon: ask it to shut down, then wait.
pub(crate) async fn free_shim_socket(socket: &Path, ours: bool) -> Result<(), HarnessError> {
    if !live(socket).await {
        return Ok(());
    }
    let deadline = tokio::time::Instant::now() + FREE_WITHIN;
    if !ours {
        // Past the end: replay nothing, the orphan's output belongs to a run already ended.
        // An attach that fails means the shim went away meanwhile (or never answered): the
        // wait below decides.
        if let Ok(attached) = tandem_shim::attach(socket, Some(u64::MAX)).await {
            retire(socket, attached).await;
        }
    }
    while live(socket).await {
        if tokio::time::Instant::now() >= deadline {
            return Err(HarnessError::Io(std::io::Error::new(
                std::io::ErrorKind::AddrInUse,
                format!("a shim is still serving {}", socket.display()),
            )));
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    Ok(())
}

async fn retire(socket: &Path, mut attached: tandem_shim::Attached) {
    tracing::info!(socket = %socket.display(), "shutting down a shim left by a previous daemon");
    attached.request_shutdown(Duration::from_secs(2), Duration::from_secs(3));
    // Drain stdout so the EXIT frame arrives, then detach: a shim whose exit was delivered and
    // collected stops serving at once instead of lingering for a daemon.
    let mut stdout = std::mem::replace(&mut attached.io.stdout, Box::pin(tokio::io::empty()));
    tokio::spawn(async move { tokio::io::copy(&mut stdout, &mut tokio::io::sink()).await });
    let _ = attached.io.exit.wait_timeout(FREE_WITHIN).await;
}

async fn live(socket: &Path) -> bool {
    tokio::net::UnixStream::connect(socket).await.is_ok()
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    #[tokio::test]
    async fn a_free_socket_needs_nothing() {
        let dir = tempfile::tempdir().unwrap();
        let socket = dir.path().join("t.sock");
        free_shim_socket(&socket, false).await.unwrap();
        // A stale file with no listener is free too (the new shim's bind replaces it).
        drop(std::os::unix::net::UnixListener::bind(&socket).unwrap());
        free_shim_socket(&socket, false).await.unwrap();
    }

    #[tokio::test]
    async fn our_own_closing_shim_is_waited_for() {
        let dir = tempfile::tempdir().unwrap();
        let socket = dir.path().join("t.sock");
        let listener = tokio::net::UnixListener::bind(&socket).unwrap();
        let t0 = std::time::Instant::now();
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(300)).await;
            drop(listener);
        });
        free_shim_socket(&socket, true).await.unwrap();
        assert!(t0.elapsed() >= Duration::from_millis(250));
    }

    /// The real shim, rebuilt by `cargo build -p tandem-shim` every time (a no-op when it is up
    /// to date), so a stale binary from an older checkout is never tested. A missing binary
    /// fails the test (it used to pass without testing).
    pub(crate) fn shim_binary() -> std::path::PathBuf {
        let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
        let dir = std::env::var_os("CARGO_TARGET_DIR")
            .map(std::path::PathBuf::from)
            .unwrap_or_else(|| root.join("target"));
        let bin = dir.join("debug/tandem-shim");
        static BUILT: std::sync::Once = std::sync::Once::new();
        BUILT.call_once(|| {
            let cargo = option_env!("CARGO").unwrap_or("cargo");
            let status = std::process::Command::new(cargo)
                .args(["build", "-p", "tandem-shim", "--bin", "tandem-shim"])
                .current_dir(&root)
                .status()
                .expect("running cargo build -p tandem-shim");
            assert!(status.success(), "cargo build -p tandem-shim failed");
        });
        assert!(bin.is_file(), "no tandem-shim at {}", bin.display());
        bin
    }

    #[tokio::test]
    async fn an_orphan_from_a_previous_daemon_is_shut_down() {
        let bin = shim_binary();
        let dir = tempfile::tempdir().unwrap();
        let socket = dir.path().join("o.sock");
        // A child that ignores stdin EOF, so the shim has to escalate to TERM.
        let child = jsonl_rpc::ChildSpec {
            program: "sleep".into(),
            args: vec!["300".into()],
            env: vec![],
            cwd: None,
            parent_death_signal: None,
            fd_files: Vec::new(),
        };
        let launch = tandem_shim::ShimLaunch::new(&bin, &socket, child);
        launch.start().await.unwrap();
        assert_eq!(
            launch.start().await.unwrap_err().kind(),
            std::io::ErrorKind::AddrInUse
        );
        free_shim_socket(&socket, false).await.unwrap();
        assert!(!live(&socket).await);
        launch.start().await.unwrap();
        free_shim_socket(&socket, false).await.unwrap();
    }
}
