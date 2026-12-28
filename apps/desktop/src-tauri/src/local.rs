//! Reaching the Mac's own daemon. macOS normally runs it as a LaunchAgent ([`crate::launchd`]),
//! but it may not be allowed yet, may be refused for a self-built app, or may still be starting:
//! then the app starts the bundled `tandemd` itself, the way an ssh attach starts one on a
//! remote machine. The daemon's lock keeps it to one: the loser of a race exits.

use std::io;
use std::path::Path;
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

use tandem_wire::UnixTransport;

/// How long launchd gets to bring up an agent it already runs before the app starts one.
const LAUNCHD_GRACE: Duration = Duration::from_secs(3);
/// From starting a daemon to its socket: it asks the login shell for its PATH first (up to 5 s).
const START_DEADLINE: Duration = Duration::from_secs(20);
const POLL: Duration = Duration::from_millis(50);

/// Connects to the daemon under `home` (`~/.tandem`), starting `tandemd` when nobody listens.
pub async fn connect(home: &Path, tandemd: &Path, agent: bool) -> Result<UnixTransport, String> {
    let socket = home.join("run").join("daemon.sock");
    match UnixTransport::connect(&socket).await {
        Ok(t) => return Ok(t),
        Err(e) if not_listening(&e) => {}
        Err(e) => return Err(format!("Cannot reach the tandem daemon on this Mac: {e}")),
    }
    if agent && let Some(t) = wait_for(&socket, LAUNCHD_GRACE, None).await? {
        return Ok(t);
    }
    tracing::info!(tandemd = %tandemd.display(), "no local daemon is listening; starting it");
    let mut child = start(home, tandemd)
        .map_err(|e| format!("Could not start the tandem daemon on this Mac: {e}"))?;
    let t = wait_for(&socket, START_DEADLINE, Some(&mut child)).await;
    // Reaped whenever it ends; it keeps running when the app quits.
    std::thread::spawn(move || child.wait());
    t?.ok_or_else(|| {
        format!(
            "The tandem daemon on this Mac did not answer within {} s. See {}.",
            START_DEADLINE.as_secs(),
            home.join("logs/daemon.log").display()
        )
    })
}

fn not_listening(e: &io::Error) -> bool {
    matches!(
        e.kind(),
        io::ErrorKind::NotFound | io::ErrorKind::ConnectionRefused
    )
}

/// Polls the socket until it answers. `Ok(None)` on timeout; an error when `child` ended and
/// still nothing listens a moment later.
async fn wait_for(
    socket: &Path,
    timeout: Duration,
    mut child: Option<&mut Child>,
) -> Result<Option<UnixTransport>, String> {
    let deadline = Instant::now() + timeout;
    let mut ended: Option<(Instant, bool)> = None;
    loop {
        if let Ok(t) = UnixTransport::connect(socket).await {
            return Ok(Some(t));
        }
        if ended.is_none()
            && let Some(c) = child.as_deref_mut()
            && let Ok(Some(status)) = c.try_wait()
        {
            ended = Some((Instant::now(), status.success()));
        }
        match ended {
            Some((_, false)) => {
                return Err("The tandem daemon on this Mac stopped while starting. See ~/.tandem/logs/daemon.log.".into());
            }
            // It exits cleanly when another daemon holds the lock: that one may be starting too.
            Some((at, true)) if at.elapsed() >= START_DEADLINE / 2 => {
                return Err("Another tandem daemon is running on this Mac but does not answer. Restart it: run `pkill -x tandemd` in Terminal.".into());
            }
            _ => {}
        }
        if Instant::now() >= deadline {
            return Ok(None);
        }
        tokio::time::sleep(POLL).await;
    }
}

fn start(home: &Path, tandemd: &Path) -> io::Result<Child> {
    use std::os::unix::fs::DirBuilderExt;
    use std::os::unix::process::CommandExt;
    let logs = home.join("logs");
    std::fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(&logs)?;
    let log = std::fs::File::options()
        .create(true)
        .append(true)
        .open(logs.join("daemon.log"))?;
    let mut cmd = Command::new(tandemd);
    if std::env::var_os("RUST_LOG").is_none() {
        cmd.env("RUST_LOG", "info");
    }
    cmd.arg("--home")
        .arg(home)
        .arg("serve")
        .current_dir("/")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(log)
        // Its own process group: signals to the app do not reach it.
        .process_group(0)
        .spawn()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;

    fn script(dir: &Path, body: &str) -> std::path::PathBuf {
        let p = dir.join("fake-tandemd");
        std::fs::write(&p, format!("#!/bin/sh\n{body}\n")).unwrap();
        std::fs::set_permissions(&p, std::fs::Permissions::from_mode(0o755)).unwrap();
        p
    }

    #[tokio::test]
    async fn uses_a_daemon_that_already_listens() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join("run")).unwrap();
        let _l = tokio::net::UnixListener::bind(dir.path().join("run/daemon.sock")).unwrap();
        connect(dir.path(), Path::new("/nonexistent"), true)
            .await
            .unwrap();
    }

    #[tokio::test]
    async fn starts_one_when_nothing_listens() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join("run")).unwrap();
        let bin = script(dir.path(), "echo started >&2; sleep 2");
        let sock = dir.path().join("run/daemon.sock");
        let late = tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(300)).await;
            let l = tokio::net::UnixListener::bind(sock).unwrap();
            tokio::time::sleep(Duration::from_secs(5)).await;
            drop(l);
        });
        connect(dir.path(), &bin, false).await.unwrap();
        let log = std::fs::read_to_string(dir.path().join("logs/daemon.log")).unwrap();
        assert!(log.contains("started"), "{log}");
        late.abort();
    }

    #[tokio::test]
    async fn a_daemon_that_dies_is_an_error_at_once() {
        let dir = tempfile::tempdir().unwrap();
        let bin = script(dir.path(), "exit 3");
        let t = Instant::now();
        let e = connect(dir.path(), &bin, false).await.unwrap_err();
        assert!(e.contains("stopped while starting"), "{e}");
        assert!(t.elapsed() < Duration::from_secs(5));
    }
}
