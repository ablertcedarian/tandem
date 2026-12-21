//! The daemon's side: launch a shim, attach to it (again, after a daemon restart) and get a
//! [`ChildIo`] that drivers use exactly like a direct child.

use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use bytes::Bytes;
use jsonl_rpc::process::{ExitInfo, ExitWatch, ProcessControl};
use jsonl_rpc::{ChildIo, ChildSpec, Signal, StderrTail};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::UnixStream;
use tokio::sync::mpsc;

use crate::server::ShimConfig;
use crate::wire::{self, Attach, ExitMsg, Frame, Hello, ShutdownMsg, SignalMsg, kind};

/// Name prefix of the systemd scope units shims run in (`tandem-agent-<hex>.scope`).
pub const AGENT_SCOPE_PREFIX: &str = "tandem-agent-";

/// How the daemon starts a shim for one harness session.
#[derive(Debug, Clone)]
pub struct ShimLaunch {
    /// The `tandem-shim` binary.
    pub shim: PathBuf,
    pub socket: PathBuf,
    /// The harness. Its `env` becomes the shim's environment (the shim passes it on), its
    /// `cwd` the shim's working directory.
    pub child: ChildSpec,
    pub replay_bytes: usize,
    pub orphan_timeout: Duration,
    pub exit_linger: Duration,
    /// Shim diagnostics; `/dev/null` when unset.
    pub log: Option<PathBuf>,
    /// Linux with systemd: run the shim in its own `systemd-run --user --scope` so a daemon
    /// crash under `KillMode=control-group` does not take it down (SPEC §4.4).
    pub systemd_scope: bool,
    /// OS sandbox for the child (SPEC §10.6), from `tandemd::sandbox::policy_for`. [`start`]
    /// writes it to [`ShimLaunch::sandbox_spec_path`] (0600) and the shim applies it before
    /// exec'ing the child.
    ///
    /// [`start`]: ShimLaunch::start
    pub sandbox: Option<crate::sandbox::SandboxSpec>,
}

impl ShimLaunch {
    pub fn new(shim: impl Into<PathBuf>, socket: impl Into<PathBuf>, child: ChildSpec) -> Self {
        Self {
            shim: shim.into(),
            socket: socket.into(),
            child,
            replay_bytes: ShimConfig::DEFAULT_REPLAY_BYTES,
            orphan_timeout: ShimConfig::DEFAULT_ORPHAN_TIMEOUT,
            exit_linger: ShimConfig::DEFAULT_EXIT_LINGER,
            log: None,
            systemd_scope: false,
            sandbox: None,
        }
    }

    /// Program and arguments of the shim process.
    pub fn argv(&self) -> Vec<OsString> {
        let mut argv: Vec<OsString> = Vec::new();
        if self.systemd_scope {
            argv.extend(
                ["systemd-run", "--user", "--scope", "--quiet", "--collect"].map(OsString::from),
            );
            // The unit name marks every process in the scope as a harness tree for good: the
            // daemon refuses owner rights to any peer in an `AGENT_SCOPE_PREFIX*.scope` cgroup,
            // which survives re-parenting, `setsid` and the shim's own death (SPEC §10.6).
            let id = wire::random_hex(8).unwrap_or_else(|_| {
                format!(
                    "{:x}{:x}",
                    std::process::id(),
                    std::time::SystemTime::now()
                        .duration_since(std::time::UNIX_EPOCH)
                        .map(|d| d.as_nanos())
                        .unwrap_or_default()
                )
            });
            argv.push(format!("--unit={AGENT_SCOPE_PREFIX}{id}").into());
            argv.push("--".into());
        }
        argv.push(self.shim.clone().into());
        argv.push("--socket".into());
        argv.push(self.socket.clone().into());
        argv.push("--replay-bytes".into());
        argv.push(self.replay_bytes.to_string().into());
        argv.push("--orphan-timeout-ms".into());
        argv.push(self.orphan_timeout.as_millis().to_string().into());
        argv.push("--exit-linger-ms".into());
        argv.push(self.exit_linger.as_millis().to_string().into());
        if self.sandbox.is_some() {
            argv.push(crate::sandbox::SPEC_ARG.into());
            argv.push(self.sandbox_spec_path().into());
        }
        argv.push("--".into());
        argv.push(self.child.program.clone());
        argv.extend(self.child.args.iter().cloned());
        argv
    }

    /// Where [`start`](Self::start) writes the sandbox spec: next to the socket.
    pub fn sandbox_spec_path(&self) -> PathBuf {
        let mut name = self.socket.file_name().unwrap_or_default().to_os_string();
        name.push(".sandbox.json");
        self.socket.with_file_name(name)
    }

    /// Starts the shim detached from the daemon and waits (≤ 10 s) until its socket accepts.
    /// Returns the pid of the launched process (the shim, or `systemd-run`). Fails with
    /// [`std::io::ErrorKind::AddrInUse`], touching nothing, when a live shim already serves
    /// the socket; [`attach`] to it instead.
    pub async fn start(&self) -> std::io::Result<u32> {
        self.start_hooked(|| |_pid| {}).await
    }

    /// [`start`](Self::start), calling `before_spawn` right before the launcher is spawned and
    /// the closure it returns with the launcher's pid right after, with no await in between:
    /// the daemon registers the pid there, before the harness can run (SPEC §10.6). The
    /// closure is dropped uncalled when the spawn fails.
    pub async fn start_hooked<F, G>(&self, before_spawn: F) -> std::io::Result<u32>
    where
        F: FnOnce() -> G,
        G: FnOnce(u32),
    {
        let argv = self.argv();
        let mut cmd = tokio::process::Command::new(&argv[0]);
        cmd.args(&argv[1..])
            .env_clear()
            .envs(self.child.env.iter().map(|(k, v)| (k, v)))
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            // No process_group(0): the shim calls setsid() itself, which a group leader cannot.
            .kill_on_drop(false);
        match &self.log {
            Some(path) => {
                let file = std::fs::OpenOptions::new()
                    .create(true)
                    .append(true)
                    .open(path)?;
                cmd.stderr(file);
            }
            None => {
                cmd.stderr(std::process::Stdio::null());
            }
        }
        if let Some(dir) = &self.child.cwd {
            cmd.current_dir(dir);
        }
        // Secret descriptors go to the shim, which leaves them open for the child it execs.
        jsonl_rpc::process::attach_fd_files(&mut cmd, &self.child.fd_files)?;
        // A live shim already serving this socket keeps it: removing the file would orphan
        // that shim (and its CLI, possibly mid-turn) and start a second CLI on the same
        // session. The caller re-attaches instead. A stale file is left for the new shim's
        // own `bind`, which replaces it.
        if UnixStream::connect(&self.socket).await.is_ok() {
            return Err(std::io::Error::new(
                std::io::ErrorKind::AddrInUse,
                format!("a shim is already serving {}", self.socket.display()),
            ));
        }
        if let Some(spec) = &self.sandbox {
            spec.write_to(&self.sandbox_spec_path())?;
        }
        let spawned = before_spawn();
        let mut child = cmd.spawn()?;
        let pid = child.id().unwrap_or(0);
        spawned(pid);
        // Reap the launcher whenever it exits (the shim outlives a daemon that forgets it).
        let reaper = tokio::spawn(async move { child.wait().await });
        let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
        loop {
            if UnixStream::connect(&self.socket).await.is_ok() {
                return Ok(pid);
            }
            if reaper.is_finished() && !self.systemd_scope {
                return Err(std::io::Error::other("tandem-shim exited during startup"));
            }
            if tokio::time::Instant::now() >= deadline {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::TimedOut,
                    "tandem-shim did not open its socket",
                ));
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    }
}

/// A live attachment.
#[derive(Debug)]
pub struct Attached {
    pub io: ChildIo,
    pub hello: Hello,
    ctl: Arc<ShimControl>,
}

/// Signals and stdin control routed through the shim.
#[derive(Debug)]
struct ShimControl {
    tx: mpsc::UnboundedSender<Frame>,
    child_pid: u32,
}

impl ProcessControl for ShimControl {
    fn signal(&self, sig: Signal) -> std::io::Result<bool> {
        self.tx
            .send(Frame::json(kind::SIGNAL, &SignalMsg { sig: sig.raw() }))
            .map(|_| true)
            .map_err(|_| std::io::Error::other("shim detached"))
    }

    fn close_stdin(&self) {
        let _ = self.tx.send(Frame::new(kind::CLOSE_STDIN, Bytes::new()));
    }

    fn pid(&self) -> Option<u32> {
        Some(self.child_pid)
    }
}

impl Attached {
    /// Asks the shim to run its own graceful shutdown (stdin EOF → TERM → KILL). Unlike
    /// `shutdown_gracefully` from the daemon side, this keeps going if the daemon dies.
    pub fn request_shutdown(&self, after_eof: Duration, after_term: Duration) {
        let _ = self.ctl.tx.send(Frame::json(
            kind::SHUTDOWN,
            &ShutdownMsg {
                after_eof_ms: after_eof.as_millis() as u64,
                after_term_ms: after_term.as_millis() as u64,
            },
        ));
    }
}

/// Attaches to the shim at `socket`, resuming stdout at `from` (the offset just past the last
/// line the daemon processed; `None` replays the whole buffer). Only one daemon is attached at
/// a time; a new attachment replaces the old one.
///
/// The returned stream ends (EOF) after the EXIT frame, or early if the shim drops this
/// attachment (daemon too slow, superseded); in the latter case the exit watch never fills and
/// the caller may re-attach from its last offset.
pub async fn attach(socket: &Path, from: Option<u64>) -> std::io::Result<Attached> {
    // The shim's per-launch key (SPEC §10.6). A shim from before the key existed has none and
    // asks for none.
    let key = match std::fs::read_to_string(wire::key_path(socket)) {
        Ok(k) => Some(k.trim().to_owned()),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => None,
        Err(e) => return Err(e),
    };
    let stream = UnixStream::connect(socket).await?;
    let (mut rd, mut wr) = stream.into_split();
    wire::write_frame(
        &mut wr,
        &Frame::json(
            kind::ATTACH,
            &Attach {
                version: wire::PROTOCOL_VERSION,
                from,
                key,
            },
        ),
    )
    .await?;
    let hello: Hello =
        match tokio::time::timeout(Duration::from_secs(5), wire::read_frame(&mut rd)).await {
            Ok(Ok(Some(f))) if f.kind == kind::HELLO => f.parse()?,
            Ok(Err(e)) => return Err(e),
            _ => return Err(std::io::Error::other("shim did not answer attach")),
        };
    if hello.version != wire::PROTOCOL_VERSION {
        return Err(std::io::Error::other(format!(
            "shim protocol {} (want {})",
            hello.version,
            wire::PROTOCOL_VERSION
        )));
    }

    // Socket writer: stdin bytes and control frames.
    let (out_tx, mut out_rx) = mpsc::unbounded_channel::<Frame>();
    tokio::spawn(async move {
        while let Some(f) = out_rx.recv().await {
            if wire::write_frame(&mut wr, &f).await.is_err() {
                break;
            }
        }
    });

    // stdin: the driver writes into a pipe; we forward as STDIN frames. EOF on the pipe only
    // stops forwarding (a detaching daemon must not close the child's stdin).
    let (stdin_ours, mut stdin_theirs) = tokio::io::duplex(256 * 1024);
    let tx = out_tx.clone();
    tokio::spawn(async move {
        let mut buf = vec![0u8; wire::CHUNK];
        loop {
            match stdin_theirs.read(&mut buf).await {
                Ok(0) | Err(_) => break,
                Ok(n) => {
                    if tx.send(Frame::new(kind::STDIN, buf[..n].to_vec())).is_err() {
                        break;
                    }
                }
            }
        }
    });

    // stdout/stderr/exit.
    let (stdout_ours, mut stdout_theirs) = tokio::io::duplex(1024 * 1024);
    let tail = StderrTail::default();
    let (exit_tx, exit) = ExitWatch::channel();
    let tail2 = tail.clone();
    let mut expected = hello.resume_at;
    tokio::spawn(async move {
        loop {
            let f = match wire::read_frame(&mut rd).await {
                Ok(Some(f)) => f,
                _ => break,
            };
            match f.kind {
                kind::STDOUT => {
                    let Some((offset, data)) = f.stdout_parts() else {
                        continue;
                    };
                    // Drop any overlap with what we already passed on.
                    let skip = expected.saturating_sub(offset) as usize;
                    if skip >= data.len() {
                        continue;
                    }
                    let data = data.slice(skip..);
                    expected = offset + skip as u64 + data.len() as u64;
                    if stdout_theirs.write_all(&data).await.is_err() {
                        break;
                    }
                }
                kind::STDERR => tail2.push(&f.payload),
                kind::EXIT => {
                    if let Ok(ExitMsg { code, signal }) = f.parse() {
                        let _ = exit_tx.send(Some(ExitInfo { code, signal }));
                    }
                    break;
                }
                _ => {}
            }
        }
        let _ = stdout_theirs.shutdown().await;
        // Keep the exit sender alive until the stream ended so `wait` sees a real status.
        drop(exit_tx);
    });

    let control = Arc::new(ShimControl {
        tx: out_tx,
        child_pid: hello.child_pid,
    });
    Ok(Attached {
        io: ChildIo {
            stdout: Box::pin(stdout_ours),
            stdin: Box::pin(stdin_ours),
            stderr: tail,
            exit,
            control: control.clone(),
            stdout_offset: hello.resume_at,
        },
        ctl: control,
        hello,
    })
}
