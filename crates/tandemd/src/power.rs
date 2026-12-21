//! Keeping the machine awake while agents work (SPEC §11.2, setting `power.keep_awake`).
//!
//! While at least one thread has a turn in flight ([`crate::hub::ShellHub::busy`]) and the
//! setting is on, the daemon holds a sleep/idle inhibitor: on Linux, `systemd-inhibit` when it
//! is installed; its child reads its stdin from a pipe the daemon holds, so a daemon crash
//! closes the pipe and releases the lock instead of leaving the machine pinned. On macOS,
//! `/usr/bin/caffeinate -i -w <daemon pid>` (a `PreventUserIdleSystemSleep` assertion that
//! ends with the daemon), so turns keep the Mac awake with the app closed or started from the
//! phone. The desktop app additionally holds its own `IOPMAssertion` while it is open
//! (`apps/desktop/src-tauri/src/power.rs`).
//!
//! The setting is read again each time a hold would start, and [`KeepAwake::poke`] re-reads it
//! at once after `settings.set` so turning it off releases a held lock.

use std::path::PathBuf;
use std::process::Stdio;
use std::sync::Arc;
use std::time::Duration;

use futures::future::BoxFuture;
use tokio::process::{Child, Command};
use tokio::sync::{Notify, watch};

/// Reads the effective `power.keep_awake`.
pub type SettingReader = Arc<dyn Fn() -> BoxFuture<'static, bool> + Send + Sync>;

/// The command holding the lock; it must run until its stdin closes or it is killed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InhibitCommand {
    pub program: PathBuf,
    pub args: Vec<String>,
}

impl InhibitCommand {
    /// `systemd-inhibit` from `PATH` on Linux, `caffeinate` on macOS; `None` elsewhere or when
    /// the tool is not installed.
    pub fn system() -> Option<Self> {
        if cfg!(target_os = "macos") {
            let program = PathBuf::from("/usr/bin/caffeinate");
            return program
                .is_file()
                .then(|| Self::caffeinate(program, std::process::id()));
        }
        if !cfg!(target_os = "linux") {
            return None;
        }
        let program = find_in_path("systemd-inhibit")?;
        Some(Self::systemd_inhibit(program))
    }

    /// macOS: prevents idle sleep (`-i`) until killed or until `pid` exits (`-w`), so a daemon
    /// crash cannot leave the assertion behind.
    pub fn caffeinate(program: PathBuf, pid: u32) -> Self {
        Self {
            program,
            args: vec!["-i".into(), "-w".into(), pid.to_string()],
        }
    }

    fn systemd_inhibit(program: PathBuf) -> Self {
        Self {
            program,
            args: [
                "--what=sleep:idle",
                "--who=tandem",
                "--why=An agent turn is running",
                "--mode=block",
                // Exits when the daemon's end of the pipe closes (crash or release).
                "cat",
            ]
            .map(str::to_owned)
            .to_vec(),
        }
    }
}

fn find_in_path(name: &str) -> Option<PathBuf> {
    std::env::var_os("PATH").and_then(|paths| {
        std::env::split_paths(&paths)
            .map(|d| d.join(name))
            .find(|p| p.is_file())
    })
}

/// Handle on the keep-awake task.
#[derive(Debug, Clone)]
pub struct KeepAwake {
    poke: Arc<Notify>,
    held: watch::Receiver<bool>,
}

impl KeepAwake {
    /// Starts the task. With `command: None` it only tracks state (no inhibitor available).
    pub fn spawn(
        busy: watch::Receiver<usize>,
        enabled: SettingReader,
        command: Option<InhibitCommand>,
    ) -> Self {
        let poke = Arc::new(Notify::new());
        let (held_tx, held) = watch::channel(false);
        tokio::spawn(run(busy, enabled, command, poke.clone(), held_tx));
        Self { poke, held }
    }

    /// Re-reads the setting now (after `settings.set power.keep_awake`).
    pub fn poke(&self) {
        self.poke.notify_one();
    }

    /// Whether the inhibitor is held right now (diagnostics, tests).
    pub fn held(&self) -> watch::Receiver<bool> {
        self.held.clone()
    }
}

async fn run(
    mut busy: watch::Receiver<usize>,
    enabled: SettingReader,
    command: Option<InhibitCommand>,
    poke: Arc<Notify>,
    held_tx: watch::Sender<bool>,
) {
    let mut child: Option<Child> = None;
    let mut warned = false;
    // The inhibitor exited on its own during this busy stretch: do not respawn it in a loop.
    let mut gave_up = false;
    loop {
        let mut want = *busy.borrow_and_update() > 0 && enabled().await;
        // A child that died on its own (e.g. polkit refused the lock) counts as not held.
        if let Some(c) = &mut child
            && let Ok(Some(status)) = c.try_wait()
        {
            if !warned {
                tracing::warn!(%status, "the sleep inhibitor exited; the machine may sleep during turns");
                warned = true;
            }
            child = None;
            gave_up = true;
        }
        if !want {
            gave_up = false;
        }
        want &= !gave_up;
        match (want, child.is_some()) {
            (true, false) => {
                if let Some(cmd) = &command {
                    match start(cmd) {
                        Ok(c) => child = Some(c),
                        Err(e) if !warned => {
                            tracing::warn!(error = %e, program = %cmd.program.display(), "could not start the sleep inhibitor");
                            warned = true;
                        }
                        Err(_) => {}
                    }
                }
            }
            (false, true) => {
                if let Some(mut c) = child.take() {
                    // Closing stdin ends `cat`; the kill covers anything else.
                    drop(c.stdin.take());
                    let _ = tokio::time::timeout(Duration::from_secs(2), c.wait()).await;
                    let _ = c.kill().await;
                }
            }
            _ => {}
        }
        held_tx.send_replace(child.is_some());
        tokio::select! {
            r = busy.changed() => if r.is_err() { break },
            () = poke.notified() => {}
            // Notices an inhibitor that died while held.
            () = tokio::time::sleep(Duration::from_secs(30)), if child.is_some() => {}
        }
    }
    if let Some(mut c) = child {
        let _ = c.kill().await;
    }
}

fn start(cmd: &InhibitCommand) -> std::io::Result<Child> {
    let mut c = Command::new(&cmd.program);
    c.args(&cmd.args)
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .kill_on_drop(true);
    c.spawn()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicBool, Ordering};

    async fn until(rx: &mut watch::Receiver<bool>, want: bool) {
        tokio::time::timeout(Duration::from_secs(10), rx.wait_for(|v| *v == want))
            .await
            .expect("state in time")
            .unwrap();
    }

    /// A fake inhibitor that records it ran and lives until its stdin closes, like
    /// `systemd-inhibit … cat`.
    fn fake(dir: &std::path::Path) -> InhibitCommand {
        let marker = dir.join("held");
        InhibitCommand {
            program: "/bin/sh".into(),
            args: vec![
                "-c".into(),
                format!("echo on >> {}; cat > /dev/null", marker.display()),
            ],
        }
    }

    #[tokio::test]
    async fn holds_while_busy_and_the_setting_is_on() {
        let dir = tempfile::tempdir().unwrap();
        let (busy_tx, busy) = watch::channel(0usize);
        let on = Arc::new(AtomicBool::new(true));
        let reader: SettingReader = {
            let on = on.clone();
            Arc::new(move || {
                let v = on.load(Ordering::SeqCst);
                Box::pin(async move { v })
            })
        };
        let ka = KeepAwake::spawn(busy, reader, Some(fake(dir.path())));
        let mut held = ka.held();
        assert!(!*held.borrow());

        busy_tx.send_replace(2);
        until(&mut held, true).await;
        busy_tx.send_replace(1);
        busy_tx.send_replace(0);
        until(&mut held, false).await;

        // Turned off: a busy daemon holds nothing; turning it on again takes effect on poke.
        on.store(false, Ordering::SeqCst);
        busy_tx.send_replace(1);
        tokio::time::sleep(Duration::from_millis(200)).await;
        assert!(!*held.borrow());
        on.store(true, Ordering::SeqCst);
        ka.poke();
        until(&mut held, true).await;
        on.store(false, Ordering::SeqCst);
        ka.poke();
        until(&mut held, false).await;

        let runs = std::fs::read_to_string(dir.path().join("held")).unwrap();
        assert_eq!(runs.lines().count(), 2, "one inhibitor per busy stretch");
    }

    #[tokio::test]
    async fn an_inhibitor_that_is_refused_is_not_reported_held() {
        let (busy_tx, busy) = watch::channel(0usize);
        let reader: SettingReader = Arc::new(|| Box::pin(async { true }));
        let refused = InhibitCommand {
            program: "/bin/sh".into(),
            args: vec!["-c".into(), "exit 1".into()],
        };
        let ka = KeepAwake::spawn(busy, reader, Some(refused));
        let mut held = ka.held();
        busy_tx.send_replace(1);
        until(&mut held, true).await;
        // The refusal is noticed on the next wake-up.
        tokio::time::sleep(Duration::from_millis(100)).await;
        ka.poke();
        until(&mut held, false).await;
    }

    #[test]
    fn system_command_is_systemd_inhibit_on_linux_and_caffeinate_on_macos() {
        if let Some(c) = InhibitCommand::system() {
            if cfg!(target_os = "macos") {
                assert!(c.program.ends_with("caffeinate"));
                assert_eq!(c.args[2], std::process::id().to_string());
            } else {
                assert!(
                    c.program.ends_with("systemd-inhibit"),
                    "only Linux and macOS"
                );
                assert_eq!(c.args.last().map(String::as_str), Some("cat"));
            }
        }
        let c = InhibitCommand::caffeinate("/usr/bin/caffeinate".into(), 42);
        assert_eq!(c.args, ["-i", "-w", "42"]);
    }

    /// The macOS shape (`caffeinate -i -w <pid>`: ignores stdin, runs until killed or the pid
    /// exits) is held while busy and released when idle. `sleep` stands in for `caffeinate`.
    #[tokio::test]
    async fn an_inhibitor_that_ignores_stdin_is_released_by_kill() {
        let dir = tempfile::tempdir().unwrap();
        let pidfile = dir.path().join("pid");
        let (busy_tx, busy) = watch::channel(0usize);
        let reader: SettingReader = Arc::new(|| Box::pin(async { true }));
        let cmd = InhibitCommand {
            program: "/bin/sh".into(),
            args: vec![
                "-c".into(),
                format!(
                    "echo $$ > {}; exec sleep 600 < /dev/null",
                    pidfile.display()
                ),
            ],
        };
        let ka = KeepAwake::spawn(busy, reader, Some(cmd));
        let mut held = ka.held();
        busy_tx.send_replace(1);
        until(&mut held, true).await;
        busy_tx.send_replace(0);
        until(&mut held, false).await;
        let pid = std::fs::read_to_string(&pidfile).unwrap();
        let alive = std::process::Command::new("kill")
            .args(["-0", pid.trim()])
            .stderr(Stdio::null())
            .status()
            .unwrap();
        assert!(!alive.success(), "the inhibitor process is gone");
    }
}
