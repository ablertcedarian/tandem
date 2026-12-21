//! The shim process (SPEC §4.4): owns one harness child, keeps reading its stdout while no
//! daemon is attached (so the child never blocks on a full pipe), and serves one daemon at a
//! time on a per-session unix socket with a replay buffer.
//!
//! Lifetime rules:
//! - The shim makes itself a session leader, so a daemon crash, a hangup or a group kill aimed
//!   at the daemon never reaches it. The child runs in its own process group with
//!   `PR_SET_PDEATHSIG=SIGTERM`, so it dies with the shim ("shims die with their child" and
//!   vice versa).
//! - With no daemon attached for `orphan_timeout` (30 min by default), the child is shut down
//!   gracefully: stdin EOF, 10 s, SIGTERM to its group, 5 s, SIGKILL.
//! - After the child exits and its stdout is drained, the shim waits for a daemon to collect
//!   the remaining output and the exit status (or `exit_linger` passes), removes its socket and
//!   exits.
//! - SIGTERM/SIGINT/SIGHUP to the shim are forwarded to the child's group as SIGTERM.
//! - When the child exits, and again when the shim exits, everything left of its tree is
//!   SIGKILLed: its process group and (Linux, where the shim is a subreaper) every orphan the
//!   shim adopted, `setsid`/double-forked ones included (SPEC §10.6).
//! - Only a peer holding the per-launch key ([`wire::key_path`], 0600) may attach.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

use bytes::Bytes;
use jsonl_rpc::process::{ExitInfo, ExitWatch};
use jsonl_rpc::{ChildSpec, Signal};
use parking_lot::Mutex;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{UnixListener, UnixStream};
use tokio::sync::mpsc;

use crate::ring::Ring;
use crate::wire::{self, Attach, ExitMsg, Frame, Gap, Hello, ShutdownMsg, SignalMsg, kind};

#[derive(Debug, Clone)]
pub struct ShimConfig {
    pub socket: PathBuf,
    pub child: ChildSpec,
    pub replay_bytes: usize,
    pub orphan_timeout: Duration,
    pub exit_linger: Duration,
}

impl ShimConfig {
    pub const DEFAULT_REPLAY_BYTES: usize = 4 * 1024 * 1024;
    pub const DEFAULT_ORPHAN_TIMEOUT: Duration = Duration::from_secs(30 * 60);
    pub const DEFAULT_EXIT_LINGER: Duration = Duration::from_secs(10 * 60);
}

/// Frames queued to the attached daemon before the shim gives up on it (it can re-attach and
/// replay from the ring).
const SINK_QUEUE: usize = 4096;

struct Sink {
    id: u64,
    tx: mpsc::Sender<Frame>,
}

struct State {
    ring: Ring,
    stdout_eof: bool,
    exit: Option<ExitInfo>,
    exit_at: Option<Instant>,
    sink: Option<Sink>,
    next_conn: u64,
    /// When the last daemon detached (or the shim started).
    detached_at: Instant,
    /// The exit status reached a daemon's queue.
    exit_delivered: bool,
    /// A delivered exit's daemon has since disconnected.
    collected: bool,
    shutting_down: bool,
    /// The shim itself was asked to stop: exit as soon as the child is gone, no linger.
    terminated: bool,
}

impl State {
    fn send(&mut self, frame: Frame) {
        if let Some(sink) = &self.sink
            && sink.tx.try_send(frame).is_err()
        {
            // Full or gone: drop the attachment; the daemon re-attaches and replays.
            tracing::warn!("daemon not keeping up; detaching it");
            self.detach();
        }
    }

    fn detach(&mut self) {
        if self.sink.take().is_some() {
            self.detached_at = Instant::now();
            if self.exit_delivered {
                self.collected = true;
            }
        }
    }

    fn maybe_send_exit(&mut self) {
        if let (true, Some(exit), true) = (self.stdout_eof, self.exit, self.sink.is_some()) {
            self.send(Frame::json(
                kind::EXIT,
                &ExitMsg {
                    code: exit.code,
                    signal: exit.signal,
                },
            ));
            if self.sink.is_some() {
                self.exit_delivered = true;
            }
        }
    }
}

struct Shim {
    state: Mutex<State>,
    child_pid: u32,
    /// The attach key (see [`wire::Attach::key`]).
    key: String,
    stdin: mpsc::UnboundedSender<Option<Bytes>>,
    exit: ExitWatch,
}

/// Binds the socket, spawns the child and serves until the child is gone and collected.
/// Returns the child's exit status.
pub async fn run(config: ShimConfig) -> std::io::Result<ExitInfo> {
    let key = wire::random_hex(32)?;
    let listener = bind(&config.socket, &key)?;
    let mut spec = config.child.clone();
    spec.parent_death_signal = Some(Signal::Terminate.raw());
    let mut child = spec.command().spawn()?;
    let child_pid = child.id().unwrap_or(0);
    reap_adopted_orphans(child_pid);
    let mut stdout = child
        .stdout
        .take()
        .ok_or_else(|| std::io::Error::other("no stdout"))?;
    let mut stderr = child
        .stderr
        .take()
        .ok_or_else(|| std::io::Error::other("no stderr"))?;
    let mut child_stdin = child.stdin.take();

    let (exit_tx, exit) = ExitWatch::channel();
    let (stdin_tx, mut stdin_rx) = mpsc::unbounded_channel::<Option<Bytes>>();
    let shim = Arc::new(Shim {
        state: Mutex::new(State {
            ring: Ring::new(config.replay_bytes),
            stdout_eof: false,
            exit: None,
            exit_at: None,
            sink: None,
            next_conn: 1,
            detached_at: Instant::now(),
            exit_delivered: false,
            collected: false,
            shutting_down: false,
            terminated: false,
        }),
        child_pid,
        key,
        stdin: stdin_tx,
        exit,
    });

    // stdin writer: frames from whichever daemon is attached; `None` closes stdin.
    tokio::spawn(async move {
        while let Some(msg) = stdin_rx.recv().await {
            match (msg, child_stdin.as_mut()) {
                (Some(data), Some(w)) => {
                    if w.write_all(&data).await.is_err() || w.flush().await.is_err() {
                        child_stdin = None;
                    }
                }
                (None, _) => child_stdin = None,
                (Some(_), None) => {}
            }
        }
    });

    // stdout → ring + attached daemon.
    let s = shim.clone();
    tokio::spawn(async move {
        let mut buf = vec![0u8; wire::CHUNK];
        loop {
            match stdout.read(&mut buf).await {
                Ok(0) | Err(_) => break,
                Ok(n) => {
                    let mut st = s.state.lock();
                    let at = st.ring.push(&buf[..n]);
                    st.send(Frame::stdout(at, &buf[..n]));
                }
            }
        }
        let mut st = s.state.lock();
        st.stdout_eof = true;
        st.maybe_send_exit();
    });

    // stderr → attached daemon (the daemon keeps the tail).
    let s = shim.clone();
    tokio::spawn(async move {
        let mut buf = vec![0u8; 8192];
        loop {
            match stderr.read(&mut buf).await {
                Ok(0) | Err(_) => break,
                Ok(n) => s
                    .state
                    .lock()
                    .send(Frame::new(kind::STDERR, buf[..n].to_vec())),
            }
        }
    });

    // Reaper.
    let s = shim.clone();
    tokio::spawn(async move {
        let info = match child.wait().await {
            Ok(st) => ExitInfo::from_status(st),
            Err(_) => ExitInfo::default(),
        };
        // The harness is gone: so is everything it started (SPEC §10.6). Leftovers would also
        // hold its stdout open, and the shim would never see EOF.
        let _ = tokio::task::spawn_blocking(move || kill_descendants(child_pid)).await;
        {
            let mut st = s.state.lock();
            st.exit = Some(info);
            st.exit_at = Some(Instant::now());
            st.maybe_send_exit();
        }
        let _ = exit_tx.send(Some(info));
    });

    // Forward termination signals to the child's group.
    {
        use tokio::signal::unix::{SignalKind, signal};
        for k in [
            SignalKind::terminate(),
            SignalKind::interrupt(),
            SignalKind::hangup(),
        ] {
            if let Ok(mut sig) = signal(k) {
                let pid = child_pid;
                let s = shim.clone();
                tokio::spawn(async move {
                    while sig.recv().await.is_some() {
                        s.state.lock().terminated = true;
                        let _ = jsonl_rpc::process::signal_group(pid, Signal::Terminate);
                    }
                });
            }
        }
    }

    let mut tick = tokio::time::interval(Duration::from_millis(200));
    loop {
        tokio::select! {
            accepted = listener.accept() => {
                if let Ok((stream, _)) = accepted {
                    tokio::spawn(serve_conn(shim.clone(), stream));
                }
            }
            _ = tick.tick() => {
                let mut st = shim.state.lock();
                if st.exit.is_some() && st.stdout_eof {
                    let lingered = st.exit_at.is_some_and(|t| t.elapsed() >= config.exit_linger);
                    if st.collected || lingered || st.terminated {
                        break;
                    }
                } else if st.sink.is_none()
                    && !st.shutting_down
                    && st.detached_at.elapsed() >= config.orphan_timeout
                {
                    tracing::info!("no daemon for {:?}; shutting the child down", config.orphan_timeout);
                    st.shutting_down = true;
                    let s = shim.clone();
                    tokio::spawn(async move { s.graceful(ShutdownMsg { after_eof_ms: 10_000, after_term_ms: 5_000 }).await });
                }
            }
        }
    }
    let _ = std::fs::remove_file(&config.socket);
    let _ = std::fs::remove_file(wire::key_path(&config.socket));
    // Nothing the harness started outlives the shim (SPEC §10.6): a `setsid cmd &` the model
    // ran would otherwise keep running re-parented to init, outside every tree the daemon
    // knows, and connect to it as the owner.
    kill_descendants(child_pid);
    let exit = shim.state.lock().exit.unwrap_or_default();
    Ok(exit)
}

impl Shim {
    async fn graceful(&self, msg: ShutdownMsg) {
        let _ = self.stdin.send(None);
        let mut exit = self.exit.clone();
        if exit
            .wait_timeout(Duration::from_millis(msg.after_eof_ms))
            .await
            .is_some()
        {
            return;
        }
        let _ = jsonl_rpc::process::signal_group(self.child_pid, Signal::Terminate);
        if exit
            .wait_timeout(Duration::from_millis(msg.after_term_ms))
            .await
            .is_some()
        {
            return;
        }
        let _ = jsonl_rpc::process::signal_group(self.child_pid, Signal::Kill);
    }
}

async fn serve_conn(shim: Arc<Shim>, stream: UnixStream) {
    // Only the owning uid may attach (the socket is 0600 in a 0700 dir as well).
    match stream.peer_cred() {
        Ok(cred) if cred.uid() == jsonl_rpc::sys::geteuid() => {}
        _ => return,
    }
    let (mut rd, mut wr) = stream.into_split();
    let attach: Attach =
        match tokio::time::timeout(Duration::from_secs(5), wire::read_frame(&mut rd)).await {
            Ok(Ok(Some(f))) if f.kind == kind::ATTACH => match f.parse() {
                Ok(a) => a,
                Err(_) => return,
            },
            _ => return,
        };
    if attach.version != wire::PROTOCOL_VERSION {
        return;
    }
    // Same uid is not enough: under landlock a sandboxed harness can reach every shim socket
    // in the run directory. Only the daemon can read the key file (SPEC §10.6).
    if !attach
        .key
        .as_deref()
        .is_some_and(|k| wire::key_eq(k, &shim.key))
    {
        tracing::warn!("refused an attach without the shim's key");
        return;
    }
    let (tx, mut rx) = mpsc::channel::<Frame>(SINK_QUEUE);
    let id = {
        let mut st = shim.state.lock();
        let id = st.next_conn;
        st.next_conn += 1;
        // Replace any previous attachment (its writer ends when its sender drops).
        st.detach();
        st.collected = false;
        let requested = attach.from.unwrap_or(st.ring.start());
        let resume_at = requested.clamp(st.ring.start(), st.ring.end());
        let gap = (requested < st.ring.start()).then_some(Gap {
            requested,
            resume_at,
        });
        let hello = Hello {
            version: wire::PROTOCOL_VERSION,
            shim_pid: std::process::id(),
            child_pid: shim.child_pid,
            resume_at,
            gap,
            stdout_end: st.ring.end(),
            exited: st.exit.is_some(),
        };
        // Queue hello + replay atomically with registering the sink, so live output that
        // arrives meanwhile lands after the replay with no gap or duplicate.
        let _ = tx.try_send(Frame::json(kind::HELLO, &hello));
        for (offset, chunk) in st.ring.chunks_from(resume_at, wire::CHUNK) {
            let _ = tx.try_send(Frame::stdout(offset, &chunk));
        }
        st.sink = Some(Sink { id, tx });
        st.maybe_send_exit();
        id
    };

    let writer = tokio::spawn(async move {
        while let Some(f) = rx.recv().await {
            if wire::write_frame(&mut wr, &f).await.is_err() {
                break;
            }
        }
        let _ = wr.shutdown().await;
    });

    loop {
        let frame = match wire::read_frame(&mut rd).await {
            Ok(Some(f)) => f,
            _ => break,
        };
        if shim.state.lock().sink.as_ref().map(|s| s.id) != Some(id) {
            // Superseded by a newer attachment.
            break;
        }
        match frame.kind {
            kind::STDIN => {
                let _ = shim.stdin.send(Some(frame.payload));
            }
            kind::CLOSE_STDIN => {
                let _ = shim.stdin.send(None);
            }
            kind::SIGNAL => {
                if let Ok(SignalMsg { sig }) = frame.parse()
                    && let Some(sig) = Signal::from_raw(sig)
                {
                    let _ = jsonl_rpc::process::signal_group(shim.child_pid, sig);
                }
            }
            kind::SHUTDOWN => {
                if let Ok(msg) = frame.parse::<ShutdownMsg>() {
                    let s = shim.clone();
                    tokio::spawn(async move { s.graceful(msg).await });
                }
            }
            _ => {}
        }
    }
    {
        let mut st = shim.state.lock();
        if st.sink.as_ref().map(|s| s.id) == Some(id) {
            st.detach();
        }
    }
    let _ = writer.await;
}

/// Linux: makes the shim a child subreaper (`PR_SET_CHILD_SUBREAPER`), so processes the
/// harness's tree orphans are re-parented to the shim rather than to init and keep the shim as
/// an ancestor (the daemon downgrades connections from descendants of registered spawns, SPEC
/// §10.6). A no-op elsewhere.
#[allow(unsafe_code)] // one prctl
pub fn become_subreaper() {
    #[cfg(target_os = "linux")]
    {
        // SAFETY: prctl with integer arguments.
        if unsafe { libc::prctl(libc::PR_SET_CHILD_SUBREAPER, 1, 0, 0, 0) } != 0 {
            tracing::warn!(
                "PR_SET_CHILD_SUBREAPER failed: {}",
                std::io::Error::last_os_error()
            );
        }
    }
}

/// The shim's own children, adopted orphans included (Linux: every thread's
/// `/proc/self/task/<tid>/children`; orphans are re-parented to a thread of the subreaper).
/// Empty elsewhere.
fn own_children() -> Vec<i32> {
    #[cfg(target_os = "linux")]
    {
        let mut out = Vec::new();
        if let Ok(tasks) = std::fs::read_dir("/proc/self/task") {
            for t in tasks.flatten() {
                if let Ok(list) = std::fs::read_to_string(t.path().join("children")) {
                    out.extend(
                        list.split_whitespace()
                            .filter_map(|p| p.parse::<i32>().ok()),
                    );
                }
            }
        }
        out.sort_unstable();
        out.dedup();
        out
    }
    #[cfg(not(target_os = "linux"))]
    {
        Vec::new()
    }
}

/// Reaps every exited adopted orphan (never `child_pid`, which tokio reaps).
#[allow(unsafe_code)] // waitpid
#[cfg(target_os = "linux")]
fn reap_exited_orphans(child_pid: u32) {
    for pid in own_children() {
        if pid as u32 != child_pid {
            // SAFETY: WNOHANG on one of our own children; reaps it only if it exited.
            unsafe { libc::waitpid(pid, std::ptr::null_mut(), libc::WNOHANG) };
        }
    }
}

/// Reaps the orphans [`become_subreaper`] adopts, on every SIGCHLD (and every 5 s).
fn reap_adopted_orphans(child_pid: u32) {
    #[cfg(target_os = "linux")]
    tokio::spawn(async move {
        let mut sigchld =
            tokio::signal::unix::signal(tokio::signal::unix::SignalKind::child()).ok();
        loop {
            match sigchld.as_mut() {
                Some(s) => {
                    let _ = tokio::time::timeout(Duration::from_secs(5), s.recv()).await;
                }
                None => tokio::time::sleep(Duration::from_secs(1)).await,
            }
            reap_exited_orphans(child_pid);
        }
    });
    #[cfg(not(target_os = "linux"))]
    let _ = child_pid;
}

/// SIGKILLs everything left of the harness's tree once the child is gone: its process group,
/// then (Linux, where the shim is a subreaper and so inherits every orphan) each remaining
/// child until none is left, so a process that called `setsid` or double-forked cannot
/// outlive the shim.
#[allow(unsafe_code)] // kill/waitpid
pub fn kill_descendants(child_pid: u32) {
    if child_pid != 0 {
        let _ = jsonl_rpc::process::signal_group(child_pid, Signal::Kill);
    }
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        let kids = own_children();
        if kids.is_empty() {
            return;
        }
        for &pid in &kids {
            // SAFETY: plain kill/waitpid on our own children.
            unsafe {
                libc::kill(pid, libc::SIGKILL);
                libc::waitpid(pid, std::ptr::null_mut(), libc::WNOHANG);
            }
        }
        if Instant::now() >= deadline {
            tracing::warn!(left = kids.len(), "harness processes survived SIGKILL");
            return;
        }
        // Killed parents hand their children to us; the next pass gets them.
        std::thread::sleep(Duration::from_millis(5));
    }
}

/// Binds `path` (0600) inside a 0700 directory. A live shim already on the path is an error;
/// a stale socket file is replaced. `key` is written to [`wire::key_path`] (0600) before the
/// socket exists, so a daemon that sees the socket always finds the key.
fn bind(path: &Path, key: &str) -> std::io::Result<UnixListener> {
    use std::os::unix::fs::PermissionsExt;
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir)?;
        let meta = std::fs::metadata(dir)?;
        if meta.permissions().mode() & 0o077 != 0 {
            std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o700))?;
        }
    }
    if path.exists() {
        if std::os::unix::net::UnixStream::connect(path).is_ok() {
            return Err(std::io::Error::new(
                std::io::ErrorKind::AddrInUse,
                format!("a shim is already serving {}", path.display()),
            ));
        }
        std::fs::remove_file(path)?;
    }
    {
        use std::io::Write;
        use std::os::unix::fs::OpenOptionsExt;
        let key_file = wire::key_path(path);
        let _ = std::fs::remove_file(&key_file);
        let mut f = std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&key_file)?;
        f.write_all(key.as_bytes())?;
    }
    let listener = UnixListener::bind(path)?;
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600))?;
    Ok(listener)
}
