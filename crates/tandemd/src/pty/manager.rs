//! The daemon's terminals (SPEC §8): `portable-pty` processes whose output feeds a VT parser
//! and fans out to any number of viewers.
//!
//! Threads per PTY: a reader (blocking reads from the master, parse, fan out), a writer (input
//! queue → master) and a waiter (exit status). Viewers come in two kinds:
//!
//! - **Lossy** viewers are client connections. Their queue is bounded; when it overflows the
//!   viewer is marked lagged, and its connection skips ahead with a fresh screen snapshot
//!   instead of replaying what it missed. A slow phone never slows the program or the other
//!   viewers.
//! - **Paced** viewers are [`PtyHandle`]s from the [`PtyService`] trait (ACP `terminal/*`
//!   output capture). The reader waits for them, so a flooding program is paced by its slowest
//!   paced consumer and no byte is lost.
//!
//! Every chunk gets a sequence number under the parser lock; a viewer registered at seq `s`
//! (with a snapshot that already contains chunks ≤ `s`) only receives chunks after `s`, which
//! makes attach atomic without holding the lock while fanning out.

use std::collections::{HashMap, VecDeque};
use std::io::{Read, Write};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::Duration;

use futures::future::BoxFuture;
use portable_pty::{ChildKiller, CommandBuilder, MasterPty, PtySize, native_pty_system};
use tandem_proto::{ChannelId, ForwardInfo, PtyExitStatus, PtyId, PtyInfo, ThreadId};
use tokio::sync::{Notify, mpsc, watch};

use super::ports::{PortWatch, ScanRoot};
use super::screen::{self, Parser};
use super::{PortWatchGuard, PtyError, PtyExit, PtyHandle, PtyService, PtySpec, ScreenSnapshot};

/// Environment variables naming the PTY and thread, inherited by everything the shell starts;
/// port detection attributes listeners by them (after T3's `T3CODE_THREAD_ID`,
/// `~/ref/t3code/apps/server/src/preview/PortScanner.ts`).
pub const ENV_PTY_ID: &str = "TANDEM_PTY_ID";
pub const ENV_THREAD_ID: &str = "TANDEM_THREAD_ID";

/// Multiplexer variables a nested shell must not inherit (T3 `terminal/Manager.ts:134-135`).
const STRIPPED_ENV: &[&str] = &["TMUX", "TMUX_PANE", "STY", "ZELLIJ", "ZELLIJ_SESSION_NAME"];

/// Inherited variables a terminal may see beyond the harness allowlist
/// ([`crate::accounts::env::ALLOW`]): display and editor settings a shell user expects.
const TERMINAL_ALLOW: &[&str] = &[
    "DISPLAY",
    "WAYLAND_DISPLAY",
    "XAUTHORITY",
    "XDG_SESSION_TYPE",
    "XDG_CURRENT_DESKTOP",
    "EDITOR",
    "VISUAL",
    "PAGER",
];

/// The environment a PTY starts with (review A4): the daemon's own environment is never
/// inherited wholesale. Only allowlisted variables pass, minus credential overrides and host
/// multiplexer variables; `extra` (the caller's variables) is applied on top, except secret
/// references (`TANDEM_SECRET_*`), which name files a terminal command must not find.
pub fn terminal_env(
    inherited: impl IntoIterator<Item = (std::ffi::OsString, std::ffi::OsString)>,
    extra: &[(String, String)],
) -> Vec<(std::ffi::OsString, std::ffi::OsString)> {
    use crate::accounts::env::{ALLOW, ALLOW_PREFIXES, is_stripped};
    let mut out: Vec<(std::ffi::OsString, std::ffi::OsString)> = inherited
        .into_iter()
        .filter(|(k, _)| {
            k.to_str().is_some_and(|k| {
                (ALLOW.contains(&k)
                    || TERMINAL_ALLOW.contains(&k)
                    || ALLOW_PREFIXES.iter().any(|p| k.starts_with(p)))
                    && !is_stripped(k)
                    && !STRIPPED_ENV.contains(&k)
            })
        })
        .collect();
    for (k, v) in extra {
        if k.starts_with("TANDEM_SECRET_") {
            continue;
        }
        out.retain(|(ek, _)| ek.to_str() != Some(k.as_str()));
        out.push((k.into(), v.into()));
    }
    out
}

const READ_CHUNK: usize = 16 * 1024;
/// Lossy viewer queue, in chunks (≤ 16 KiB each).
const VIEWER_QUEUE: usize = 64;
/// Paced viewer queue, in chunks.
const PACED_QUEUE: usize = 16;
/// Input chunks waiting for the writer thread; a full queue refuses input rather than block.
const INPUT_QUEUE: usize = 256;
/// After the process exits, how long the reader may keep draining output before the PTY is
/// declared finished anyway (a background job can hold the terminal open).
const EXIT_GRACE: Duration = Duration::from_millis(300);
/// `close`: SIGHUP to the process group, then SIGKILL after this long.
const KILL_GRACE: Duration = Duration::from_millis(1500);
pub const MAX_DIM: u16 = 1000;

#[derive(Debug, Clone)]
pub struct PtyConfig {
    /// Scrollback rows each PTY's parser keeps.
    pub scrollback_lines: usize,
    /// Scrollback rows a snapshot sends.
    pub snapshot_scrollback: usize,
    /// Exited PTYs kept for their final screen and output until closed; older ones are dropped.
    pub keep_exited: usize,
    pub port_scan_interval: Duration,
}

impl Default for PtyConfig {
    fn default() -> Self {
        Self {
            // 1,000 rows × 120 columns × 32 B/cell ≈ 3.8 MB per terminal (SPEC §0 RSS budget).
            scrollback_lines: 1000,
            snapshot_scrollback: 1000,
            keep_exited: 16,
            port_scan_interval: Duration::from_secs(2),
        }
    }
}

/// What a lossy viewer receives.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ViewerMsg {
    Output(Arc<[u8]>),
    Resize { cols: u16, rows: u16 },
}

#[derive(Debug)]
enum Slot {
    Lossy {
        id: u64,
        start: u64,
        tx: mpsc::Sender<(u64, ViewerMsg)>,
        lagged: Arc<AtomicBool>,
        wake: Arc<Notify>,
    },
    Paced {
        id: u64,
        start: u64,
        tx: mpsc::Sender<Vec<u8>>,
    },
}

impl Slot {
    fn id(&self) -> u64 {
        match self {
            Slot::Lossy { id, .. } | Slot::Paced { id, .. } => *id,
        }
    }
}

struct State {
    parser: Parser,
    /// Seq of the last chunk parsed.
    seq: u64,
    cols: u16,
    rows: u16,
    viewers: Vec<Slot>,
    finished: bool,
}

pub(crate) struct Pty {
    id: PtyId,
    thread_id: Option<ThreadId>,
    /// [`PtySpec::agent`].
    agent: bool,
    cwd: String,
    pid: Option<u32>,
    state: Mutex<State>,
    /// The writer thread's queue; `close` drops it, which ends that thread and its dup of the
    /// master.
    input: Mutex<Option<std::sync::mpsc::SyncSender<Vec<u8>>>>,
    master: Mutex<Option<Box<dyn MasterPty + Send>>>,
    /// The slave device (`/dev/pts/N`), to find processes still holding it.
    tty: Option<PathBuf>,
    /// The reader thread ended: no process holds the slave any more and its master dup is
    /// closed.
    pub(crate) reader_done: watch::Sender<bool>,
    killer: Mutex<Box<dyn ChildKiller + Send + Sync>>,
    exit: watch::Sender<Option<PtyExitStatus>>,
    next_viewer: AtomicU64,
    snapshot_scrollback: usize,
}

impl std::fmt::Debug for Pty {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Pty")
            .field("id", &self.id)
            .field("pid", &self.pid)
            .finish_non_exhaustive()
    }
}

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(PoisonError::into_inner)
}

impl Pty {
    fn exit_status(&self) -> Option<PtyExitStatus> {
        *self.exit.borrow()
    }

    fn snapshot_locked(&self, st: &mut State) -> ScreenSnapshot {
        ScreenSnapshot {
            cols: st.cols,
            rows: st.rows,
            vt: screen::snapshot(&mut st.parser, self.snapshot_scrollback),
        }
    }

    fn info(&self, channel_id: ChannelId) -> PtyInfo {
        let st = lock(&self.state);
        PtyInfo {
            pty_id: self.id,
            channel_id,
            cols: st.cols,
            rows: st.rows,
            thread_id: self.thread_id,
            cwd: self.cwd.clone(),
            title: st.parser.callbacks().title.clone(),
            exit: self.exit_status(),
        }
    }

    /// Parses one chunk and delivers it. Runs on the reader thread only.
    fn on_output(&self, data: &[u8]) {
        let (seq, targets) = {
            let mut st = lock(&self.state);
            st.parser.process(data);
            st.seq += 1;
            let targets: Vec<Target> = st.viewers.iter().map(Target::of).collect();
            (st.seq, targets)
        };
        let chunk: Arc<[u8]> = data.into();
        let mut gone = Vec::new();
        for t in targets {
            match t {
                Target::Lossy {
                    id,
                    start,
                    tx,
                    lagged,
                    wake,
                } => {
                    if seq <= start {
                        continue;
                    }
                    match tx.try_send((seq, ViewerMsg::Output(chunk.clone()))) {
                        Ok(()) => {}
                        Err(mpsc::error::TrySendError::Full(_)) => {
                            lagged.store(true, Ordering::Release);
                        }
                        Err(mpsc::error::TrySendError::Closed(_)) => gone.push(id),
                    }
                    wake.notify_one();
                }
                Target::Paced { id, start, tx } => {
                    if seq > start && tx.blocking_send(chunk.to_vec()).is_err() {
                        gone.push(id);
                    }
                }
            }
        }
        if !gone.is_empty() {
            lock(&self.state)
                .viewers
                .retain(|v| !gone.contains(&v.id()));
        }
    }

    /// Marks the PTY finished and ends every viewer's stream (a closed queue means exited; the
    /// exit status is in `exit`). Idempotent; the reader and the waiter both call it.
    fn finish(&self) {
        let viewers = {
            let mut st = lock(&self.state);
            if st.finished {
                return;
            }
            st.finished = true;
            std::mem::take(&mut st.viewers)
        };
        for v in viewers {
            if let Slot::Lossy { wake, .. } = v {
                wake.notify_one();
            }
        }
    }

    fn resize(&self, cols: u16, rows: u16) -> Result<(), PtyError> {
        if cols == 0 || rows == 0 || cols > MAX_DIM || rows > MAX_DIM {
            return Err(PtyError::Io(std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                format!("terminal size {cols}x{rows} is out of range"),
            )));
        }
        if let Some(m) = lock(&self.master).as_ref() {
            m.resize(PtySize {
                rows,
                cols,
                pixel_width: 0,
                pixel_height: 0,
            })
            .map_err(|e| PtyError::Io(std::io::Error::other(e.to_string())))?;
        }
        let mut st = lock(&self.state);
        if (st.cols, st.rows) == (cols, rows) {
            return Ok(());
        }
        st.cols = cols;
        st.rows = rows;
        screen::resize(&mut st.parser, cols, rows);
        let seq = st.seq;
        for v in &st.viewers {
            if let Slot::Lossy {
                tx, lagged, wake, ..
            } = v
            {
                if tx
                    .try_send((seq, ViewerMsg::Resize { cols, rows }))
                    .is_err()
                {
                    // The resync snapshot carries the size.
                    lagged.store(true, Ordering::Release);
                }
                wake.notify_one();
            }
        }
        Ok(())
    }

    /// Sends `signal` to the shell's process group and to every other process that belongs
    /// to the terminal (see [`super::reap`]); returns how many processes that was. Blocking
    /// (`/proc` walk), so callers run it off the async threads.
    /// How many processes other than the daemon still belong to the terminal (blocking).
    fn members(&self) -> usize {
        super::reap::members(
            std::path::Path::new("/proc"),
            self.live_pid(),
            self.tty.as_deref(),
            self.id,
            std::process::id(),
        )
        .len()
    }

    /// The shell's pid while it runs. Once it was reaped the number may belong to someone
    /// else (as a process, group or session id), so it is no longer used to find anything.
    fn live_pid(&self) -> Option<u32> {
        self.pid.filter(|_| self.exit_status().is_none())
    }

    fn signal_all(&self, signal: &str) -> usize {
        if let Some(pid) = self.live_pid() {
            // The child is a session leader, so its pgid is its pid.
            let _ = std::process::Command::new("kill")
                .args(["-s", signal, "--", &format!("-{pid}")])
                .stdout(std::process::Stdio::null())
                .stderr(std::process::Stdio::null())
                .status();
        }
        let pids = super::reap::members(
            std::path::Path::new("/proc"),
            self.live_pid(),
            self.tty.as_deref(),
            self.id,
            std::process::id(),
        );
        super::reap::signal(&pids, signal);
        pids.len()
    }
}

enum Target {
    Lossy {
        id: u64,
        start: u64,
        tx: mpsc::Sender<(u64, ViewerMsg)>,
        lagged: Arc<AtomicBool>,
        wake: Arc<Notify>,
    },
    Paced {
        id: u64,
        start: u64,
        tx: mpsc::Sender<Vec<u8>>,
    },
}

impl Target {
    fn of(s: &Slot) -> Self {
        match s {
            Slot::Lossy {
                id,
                start,
                tx,
                lagged,
                wake,
            } => Target::Lossy {
                id: *id,
                start: *start,
                tx: tx.clone(),
                lagged: lagged.clone(),
                wake: wake.clone(),
            },
            Slot::Paced { id, start, tx } => Target::Paced {
                id: *id,
                start: *start,
                tx: tx.clone(),
            },
        }
    }
}

/// One client's view of a PTY (see the module docs for lossy viewers). Dropping it detaches.
#[derive(Debug)]
pub struct Viewer {
    pty: Arc<Pty>,
    rx: mpsc::Receiver<(u64, ViewerMsg)>,
    lagged: Arc<AtomicBool>,
    /// Output up to this seq is already in the last snapshot sent.
    skip_through: u64,
}

impl Viewer {
    pub fn pty_id(&self) -> PtyId {
        self.pty.id
    }

    /// Next queued message. `Err(Disconnected)` once the PTY finished (see [`Viewer::exit`]).
    pub fn try_next(&mut self) -> Result<ViewerMsg, mpsc::error::TryRecvError> {
        loop {
            let (seq, msg) = self.rx.try_recv()?;
            if matches!(msg, ViewerMsg::Output(_)) && seq <= self.skip_through {
                continue;
            }
            return Ok(msg);
        }
    }

    /// True once since the queue last overflowed; answer it with [`Viewer::resync`].
    pub fn take_lag(&self) -> bool {
        self.lagged.swap(false, Ordering::AcqRel)
    }

    /// A snapshot of the screen now; queued output it already contains is skipped.
    pub fn resync(&mut self) -> ScreenSnapshot {
        let mut st = lock(&self.pty.state);
        self.skip_through = st.seq;
        self.pty.snapshot_locked(&mut st)
    }

    pub fn exit(&self) -> Option<PtyExitStatus> {
        self.pty.exit_status()
    }
}

#[derive(Debug)]
struct Inner {
    ptys: Mutex<HashMap<PtyId, Arc<Pty>>>,
    exited: Mutex<VecDeque<PtyId>>,
    config: PtyConfig,
    ports: PortWatch,
}

/// The real [`PtyService`]; cheap to clone.
#[derive(Debug, Clone)]
pub struct PtyManager {
    inner: Arc<Inner>,
}

impl Default for PtyManager {
    fn default() -> Self {
        Self::new(PtyConfig::default())
    }
}

fn to_status(s: std::process::ExitStatus) -> PtyExitStatus {
    use std::os::unix::process::ExitStatusExt;
    PtyExitStatus {
        code: s.code(),
        signal: s.signal(),
    }
}

pub fn exit_of(s: PtyExitStatus) -> PtyExit {
    match (s.code, s.signal) {
        (_, Some(sig)) => PtyExit::Signal(sig),
        (Some(c), None) => PtyExit::Code(c),
        (None, None) => PtyExit::Code(-1),
    }
}

fn io_err(e: impl std::fmt::Display) -> PtyError {
    PtyError::Io(std::io::Error::other(e.to_string()))
}

impl PtyManager {
    pub fn new(config: PtyConfig) -> Self {
        let ports = PortWatch::new(config.port_scan_interval);
        Self {
            inner: Arc::new(Inner {
                ptys: Mutex::default(),
                exited: Mutex::default(),
                config,
                ports,
            }),
        }
    }

    pub(crate) fn get(&self, id: PtyId) -> Result<Arc<Pty>, PtyError> {
        lock(&self.inner.ptys)
            .get(&id)
            .cloned()
            .ok_or(PtyError::NotFound)
    }

    /// Spawns a PTY. Must run inside a tokio runtime (port detection starts on first use).
    pub fn spawn(&self, spec: PtySpec) -> Result<PtyId, PtyError> {
        Ok(self.spawn_with(spec, None)?.id)
    }

    /// Spawns a PTY with a lossy viewer that sees every byte from the first one (the opener's
    /// view: the shell's first prompt must not race the registration).
    pub fn spawn_viewer(&self, spec: PtySpec, wake: Arc<Notify>) -> Result<Viewer, PtyError> {
        let (tx, rx) = mpsc::channel(VIEWER_QUEUE);
        let lagged = Arc::new(AtomicBool::new(false));
        let slot = Slot::Lossy {
            id: 0,
            start: 0,
            tx,
            lagged: lagged.clone(),
            wake,
        };
        let pty = self.spawn_with(spec, Some(slot))?;
        Ok(Viewer {
            pty,
            rx,
            lagged,
            skip_through: 0,
        })
    }

    /// Spawns a PTY with `first` registered before the reader starts.
    fn spawn_with(&self, spec: PtySpec, first: Option<Slot>) -> Result<Arc<Pty>, PtyError> {
        if spec.cols == 0 || spec.rows == 0 || spec.cols > MAX_DIM || spec.rows > MAX_DIM {
            return Err(PtyError::Io(std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                format!("terminal size {}x{} is out of range", spec.cols, spec.rows),
            )));
        }
        if !spec.cwd.is_dir() {
            return Err(PtyError::Io(std::io::Error::new(
                std::io::ErrorKind::NotFound,
                format!("{} is not a directory", spec.cwd.display()),
            )));
        }
        let id = PtyId::new();
        let pair = native_pty_system()
            .openpty(PtySize {
                rows: spec.rows,
                cols: spec.cols,
                pixel_width: 0,
                pixel_height: 0,
            })
            .map_err(io_err)?;
        let mut cmd = match &spec.command {
            None => CommandBuilder::new_default_prog(),
            Some(argv) => {
                let (prog, args) = argv.split_first().ok_or_else(|| {
                    PtyError::Io(std::io::Error::new(
                        std::io::ErrorKind::InvalidInput,
                        "empty command",
                    ))
                })?;
                let mut c = CommandBuilder::new(prog);
                c.args(args);
                c
            }
        };
        cmd.cwd(&spec.cwd);
        cmd.env_clear();
        let mut extra = vec![
            ("TERM".to_owned(), "xterm-256color".to_owned()),
            ("COLORTERM".to_owned(), "truecolor".to_owned()),
            (ENV_PTY_ID.to_owned(), id.to_string()),
        ];
        if let Some(t) = spec.thread_id {
            extra.push((ENV_THREAD_ID.to_owned(), t.to_string()));
        }
        extra.extend(spec.env.iter().cloned());
        for (k, v) in terminal_env(crate::user_path::agent_inherited(), &extra) {
            cmd.env(k, v);
        }
        let mut child = pair.slave.spawn_command(cmd).map_err(io_err)?;
        // The slave stays open only in the child, so EOF on the master means it hung up.
        drop(pair.slave);
        let pid = child.process_id();
        let killer = child.clone_killer();
        let tty = pair.master.tty_name();
        let mut reader = pair.master.try_clone_reader().map_err(io_err)?;
        let mut writer = pair.master.take_writer().map_err(io_err)?;
        let (input, input_rx) = std::sync::mpsc::sync_channel::<Vec<u8>>(INPUT_QUEUE);
        let pty = Arc::new(Pty {
            id,
            thread_id: spec.thread_id,
            agent: spec.agent,
            cwd: spec.cwd.display().to_string(),
            pid,
            state: Mutex::new(State {
                parser: screen::new_parser(
                    spec.cols,
                    spec.rows,
                    self.inner.config.scrollback_lines,
                ),
                seq: 0,
                cols: spec.cols,
                rows: spec.rows,
                viewers: first.into_iter().collect(),
                finished: false,
            }),
            input: Mutex::new(Some(input)),
            master: Mutex::new(Some(pair.master)),
            tty,
            reader_done: watch::channel(false).0,
            killer: Mutex::new(killer),
            exit: watch::channel(None).0,
            next_viewer: AtomicU64::new(1),
            snapshot_scrollback: self.inner.config.snapshot_scrollback,
        });
        lock(&self.inner.ptys).insert(id, pty.clone());

        let name = |what: &str| format!("pty-{what}");
        let p = pty.clone();
        std::thread::Builder::new()
            .name(name("reader"))
            .spawn(move || {
                let mut buf = vec![0u8; READ_CHUNK];
                loop {
                    match reader.read(&mut buf) {
                        Ok(0) => break,
                        Ok(n) => p.on_output(&buf[..n]),
                        Err(e) if e.kind() == std::io::ErrorKind::Interrupted => {}
                        // EIO: every slave fd closed.
                        Err(_) => break,
                    }
                }
                // Output is complete; wait (briefly) for the status so viewers can report it.
                let mut rx = p.exit.subscribe();
                let deadline = std::time::Instant::now() + Duration::from_secs(5);
                while rx.borrow_and_update().is_none() && std::time::Instant::now() < deadline {
                    std::thread::sleep(Duration::from_millis(5));
                }
                p.finish();
                // The reader's dup of the master closes as this thread ends.
                drop(reader);
                p.reader_done.send_replace(true);
            })
            .map_err(PtyError::Io)?;
        std::thread::Builder::new()
            .name(name("writer"))
            .spawn(move || {
                while let Ok(data) = input_rx.recv() {
                    if writer
                        .write_all(&data)
                        .and_then(|()| writer.flush())
                        .is_err()
                    {
                        break;
                    }
                }
            })
            .map_err(PtyError::Io)?;
        let p = pty.clone();
        let mgr = Arc::downgrade(&self.inner);
        std::thread::Builder::new()
            .name(name("waiter"))
            .spawn(move || {
                // Downcast to the std child for the raw status (signal number, not its name).
                let plain: &mut dyn portable_pty::Child = &mut *child;
                let status = match plain.downcast_mut::<std::process::Child>() {
                    Some(c) => c.wait().map(to_status),
                    None => child.wait().map(|s| PtyExitStatus {
                        code: Some(s.exit_code() as i32),
                        signal: None,
                    }),
                }
                .unwrap_or(PtyExitStatus {
                    code: None,
                    signal: None,
                });
                p.exit.send_replace(Some(status));
                std::thread::sleep(EXIT_GRACE);
                p.finish();
                if let Some(inner) = mgr.upgrade() {
                    retire(&inner, p.id);
                }
            })
            .map_err(PtyError::Io)?;
        self.inner.ports.wake();
        self.start_port_watch();
        Ok(pty)
    }

    /// Registers a lossy viewer. With `snapshot` the viewer starts from the current screen;
    /// without, from the next byte (the opener of a new PTY).
    pub fn viewer(
        &self,
        id: PtyId,
        wake: Arc<Notify>,
        snapshot: bool,
    ) -> Result<(Option<ScreenSnapshot>, Viewer), PtyError> {
        let pty = self.get(id)?;
        let (tx, rx) = mpsc::channel(VIEWER_QUEUE);
        let lagged = Arc::new(AtomicBool::new(false));
        let mut st = lock(&pty.state);
        let snap = snapshot.then(|| pty.snapshot_locked(&mut st));
        let start = st.seq;
        if !st.finished {
            st.viewers.push(Slot::Lossy {
                id: pty.next_viewer.fetch_add(1, Ordering::Relaxed),
                start,
                tx,
                lagged: lagged.clone(),
                wake,
            });
        }
        // A finished PTY's viewer gets the final screen and an immediately closed queue.
        drop(st);
        Ok((
            snap,
            Viewer {
                pty,
                rx,
                lagged,
                skip_through: start,
            },
        ))
    }

    fn paced(&self, pty: &Arc<Pty>) -> (ScreenSnapshot, PtyHandle) {
        let (tx, output) = mpsc::channel(PACED_QUEUE);
        let mut st = lock(&pty.state);
        let snap = pty.snapshot_locked(&mut st);
        if !st.finished {
            let start = st.seq;
            st.viewers.push(Slot::Paced {
                id: pty.next_viewer.fetch_add(1, Ordering::Relaxed),
                start,
                tx,
            });
        }
        (snap, PtyHandle { id: pty.id, output })
    }

    pub fn info(&self, id: PtyId, channel_id: ChannelId) -> Result<PtyInfo, PtyError> {
        Ok(self.get(id)?.info(channel_id))
    }

    /// Every PTY (of `thread_id` when given), oldest first; `channel_id` is unset (nil) since
    /// a listing has no channel.
    pub fn infos(&self, thread_id: Option<ThreadId>) -> Vec<PtyInfo> {
        let ptys: Vec<_> = lock(&self.inner.ptys).values().cloned().collect();
        let mut out: Vec<PtyInfo> = ptys
            .iter()
            .filter(|p| thread_id.is_none() || p.thread_id == thread_id)
            .map(|p| p.info(ChannelId::from_parts(0, [0; 10])))
            .collect();
        out.sort_by_key(|i| i.pty_id);
        out
    }

    /// Current screen as plain text (tests, diagnostics, terminal excerpts).
    pub fn screen_text(&self, id: PtyId) -> Result<String, PtyError> {
        Ok(lock(&self.get(id)?.state).parser.screen().contents())
    }

    pub fn exit_status(&self, id: PtyId) -> Result<Option<PtyExitStatus>, PtyError> {
        Ok(self.get(id)?.exit_status())
    }

    /// Detected dev-server ports (SPEC §8): listeners opened by processes in a PTY's tree or
    /// carrying a tandem thread/PTY id in their environment.
    pub fn forwards(&self) -> Vec<ForwardInfo> {
        self.inner.ports.current()
    }

    /// Called with the full set whenever detected ports change.
    pub fn on_forwards(&self, f: impl Fn(Vec<ForwardInfo>) + Send + Sync + 'static) {
        self.inner.ports.set_listener(Box::new(f));
    }

    /// Root processes for port attribution: live PTY children and harness session processes.
    pub(crate) fn roots(&self) -> Vec<ScanRoot> {
        let mut roots: Vec<ScanRoot> = lock(&self.inner.ptys)
            .values()
            .filter(|p| p.exit_status().is_none())
            .filter_map(|p| p.pid.map(|pid| ScanRoot::pty(pid, p.id, p.thread_id)))
            .collect();
        roots.extend(self.inner.ports.session_roots());
        roots
    }

    /// Forces a port scan now (tests; the watcher otherwise scans on its interval).
    pub async fn rescan_ports(&self) -> Vec<ForwardInfo> {
        self.inner.ports.scan_and_publish(self.roots()).await
    }

    /// Starts the periodic port scan once. It holds the manager weakly (stopping with it),
    /// skips `/proc` entirely while no PTY or harness session is alive and nothing is detected,
    /// and backs off while scans change nothing (`PortWatch::next_delay`).
    fn start_port_watch(&self) {
        if !self.inner.ports.mark_started() {
            return;
        }
        let Ok(handle) = tokio::runtime::Handle::try_current() else {
            return;
        };
        let weak = Arc::downgrade(&self.inner);
        handle.spawn(async move {
            loop {
                let delay = match weak.upgrade() {
                    Some(inner) => inner.ports.next_delay(),
                    None => break,
                };
                tokio::time::sleep(delay).await;
                let Some(inner) = weak.upgrade() else { break };
                let mgr = PtyManager { inner };
                let roots = mgr.roots();
                if !mgr.inner.ports.idle(&roots) {
                    mgr.inner.ports.scan_and_publish(roots).await;
                }
            }
        });
    }

    async fn close_pty(&self, pty: Arc<Pty>) -> Result<PtyExit, PtyError> {
        let mut rx = pty.exit.subscribe();
        let mut done = pty.reader_done.subscribe();
        // No more input: the writer thread ends and closes its dup of the master.
        drop(lock(&pty.input).take());
        // Everything belonging to the terminal hangs up, even when the shell is gone already:
        // jobs in groups of their own, `nohup`ed or `setsid` ones may not be.
        let hup_at = tokio::time::Instant::now();
        let p = pty.clone();
        let _ = tokio::task::spawn_blocking(move || p.signal_all("HUP")).await;
        let gone = async {
            let _ = rx.wait_for(Option::is_some).await;
            let _ = done.wait_for(|d| *d).await;
        };
        let _ = tokio::time::timeout(KILL_GRACE, gone).await;
        // Whatever ignores the hangup gets the rest of the grace period, then SIGKILL.
        loop {
            let p = pty.clone();
            let left = tokio::task::spawn_blocking(move || p.members())
                .await
                .unwrap_or(0);
            let shell_alive = rx.borrow().is_none();
            if left == 0 && !shell_alive {
                break;
            }
            if hup_at.elapsed() >= KILL_GRACE {
                let p = pty.clone();
                let _ = tokio::task::spawn_blocking(move || {
                    p.signal_all("KILL");
                    let _ = lock(&p.killer).kill();
                })
                .await;
                break;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        if tokio::time::timeout(KILL_GRACE, done.wait_for(|d| *d))
            .await
            .is_err()
        {
            tracing::warn!(pty = %pty.id, "a process outside the terminal's reach still holds it open");
        }
        drop(lock(&pty.master).take());
        let status = match rx.wait_for(Option::is_some).await {
            Ok(s) => s.expect("waited for some"),
            Err(_) => PtyExitStatus {
                code: None,
                signal: None,
            },
        };
        pty.finish();
        lock(&self.inner.ptys).remove(&pty.id);
        lock(&self.inner.exited).retain(|id| *id != pty.id);
        Ok(exit_of(status))
    }
}

/// Moves an exited PTY onto the bounded retention list; the oldest beyond the cap are dropped.
fn retire(inner: &Inner, id: PtyId) {
    let mut exited = lock(&inner.exited);
    exited.push_back(id);
    while exited.len() > inner.config.keep_exited {
        if let Some(old) = exited.pop_front() {
            lock(&inner.ptys).remove(&old);
        }
    }
}

impl PtyService for PtyManager {
    fn watch_ports(&self, thread: ThreadId, pid: Option<u32>) -> Option<PortWatchGuard> {
        let key = self.inner.ports.session_started(pid, thread);
        self.start_port_watch();
        let weak = Arc::downgrade(&self.inner);
        Some(PortWatchGuard::new(move || {
            if let Some(inner) = weak.upgrade() {
                inner.ports.session_ended(key);
            }
        }))
    }

    fn open(&self, spec: PtySpec) -> BoxFuture<'_, Result<PtyHandle, PtyError>> {
        Box::pin(async move {
            let (tx, output) = mpsc::channel(PACED_QUEUE);
            let slot = Slot::Paced {
                id: 0,
                start: 0,
                tx,
            };
            let pty = self.spawn_with(spec, Some(slot))?;
            Ok(PtyHandle { id: pty.id, output })
        })
    }

    fn attach(&self, id: PtyId) -> BoxFuture<'_, Result<(ScreenSnapshot, PtyHandle), PtyError>> {
        Box::pin(async move {
            let pty = self.get(id)?;
            Ok(self.paced(&pty))
        })
    }

    fn write(&self, id: PtyId, data: &[u8]) -> Result<(), PtyError> {
        let pty = self.get(id)?;
        // Typing may start a server: scan at the base interval again.
        self.inner.ports.wake();
        if pty.exit_status().is_some() {
            return Err(PtyError::Io(std::io::Error::new(
                std::io::ErrorKind::BrokenPipe,
                "the terminal's process has exited",
            )));
        }
        let input = lock(&pty.input);
        let Some(input) = input.as_ref() else {
            return Err(PtyError::Io(std::io::Error::new(
                std::io::ErrorKind::BrokenPipe,
                "the terminal is closing",
            )));
        };
        input.try_send(data.to_vec()).map_err(|e| match e {
            std::sync::mpsc::TrySendError::Full(_) => PtyError::Io(std::io::Error::new(
                std::io::ErrorKind::WouldBlock,
                "terminal input queue is full",
            )),
            std::sync::mpsc::TrySendError::Disconnected(_) => PtyError::Io(std::io::Error::new(
                std::io::ErrorKind::BrokenPipe,
                "terminal input is closed",
            )),
        })
    }

    fn resize(&self, id: PtyId, cols: u16, rows: u16) -> Result<(), PtyError> {
        self.get(id)?.resize(cols, rows)
    }

    fn close(&self, id: PtyId) -> BoxFuture<'_, Result<PtyExit, PtyError>> {
        Box::pin(async move {
            let pty = self.get(id)?;
            self.close_pty(pty).await
        })
    }

    fn thread_of(&self, id: PtyId) -> Option<ThreadId> {
        let pty = self.get(id).ok()?;
        if pty.agent { pty.thread_id } else { None }
    }

    fn list(&self, thread_id: Option<ThreadId>) -> Vec<PtyId> {
        self.infos(thread_id)
            .into_iter()
            .map(|i| i.pty_id)
            .collect()
    }

    fn wait(&self, id: PtyId) -> BoxFuture<'_, Result<PtyExit, PtyError>> {
        Box::pin(async move {
            let pty = self.get(id)?;
            let mut rx = pty.exit.subscribe();
            let s = rx
                .wait_for(Option::is_some)
                .await
                .map_err(|_| PtyError::NotFound)?;
            Ok(exit_of(s.expect("waited for some")))
        })
    }
}

/// Resolves a PTY's working directory: an explicit one must be an absolute directory.
pub fn resolve_cwd(explicit: Option<&str>, fallback: Option<PathBuf>) -> Result<PathBuf, String> {
    if let Some(c) = explicit {
        let p = PathBuf::from(c);
        if !p.is_absolute() {
            return Err(format!("cwd must be absolute: {c}"));
        }
        if !p.is_dir() {
            return Err(format!("{c} is not a directory"));
        }
        return Ok(p);
    }
    if let Some(f) = fallback.filter(|f| f.is_dir()) {
        return Ok(f);
    }
    Ok(std::env::var_os("HOME")
        .map(PathBuf::from)
        .filter(|h| h.is_dir())
        .unwrap_or_else(|| PathBuf::from("/")))
}
