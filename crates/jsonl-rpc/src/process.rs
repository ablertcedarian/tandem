//! Spawning harness processes (SPEC §4.4) and the uniform [`ChildIo`] view drivers consume.
//!
//! Every child gets its own process group so teardown reaches grandchildren (MCP stdio servers,
//! git/ssh helpers: R1 §2.4, R3 §1.2), a cleared environment the caller builds from an
//! allowlist (R2 C.5.6), and optionally `PR_SET_PDEATHSIG`. `PR_SET_PDEATHSIG` fires when the
//! *thread* that forked exits, so (SPEC §4.4) every child that asks for it is forked by one
//! dedicated, process-lifetime spawner thread, whichever runtime or thread calls [`spawn`].

use std::ffi::OsString;
use std::fmt;
use std::io;
use std::path::PathBuf;
use std::pin::Pin;
use std::process::Stdio;
use std::sync::Arc;
use std::time::Duration;

use tokio::io::{AsyncRead, AsyncWrite};
use tokio::sync::watch;

use crate::stderr::StderrTail;
use crate::sys;

/// How a child ended. Both `None` when the status could not be collected.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct ExitInfo {
    pub code: Option<i32>,
    pub signal: Option<i32>,
}

impl ExitInfo {
    pub fn from_status(status: std::process::ExitStatus) -> Self {
        use std::os::unix::process::ExitStatusExt;
        Self {
            code: status.code(),
            signal: status.signal(),
        }
    }

    pub fn success(&self) -> bool {
        self.code == Some(0)
    }
}

impl fmt::Display for ExitInfo {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match (self.code, self.signal) {
            (Some(c), _) => write!(f, "exit code {c}"),
            (None, Some(s)) => write!(f, "signal {s}"),
            (None, None) => f.write_str("unknown exit status"),
        }
    }
}

/// Signals tandem sends to harness process groups.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Signal {
    Interrupt,
    Terminate,
    Kill,
}

impl Signal {
    pub fn raw(self) -> i32 {
        match self {
            Self::Interrupt => libc::SIGINT,
            Self::Terminate => libc::SIGTERM,
            Self::Kill => libc::SIGKILL,
        }
    }

    pub fn from_raw(sig: i32) -> Option<Self> {
        match sig {
            libc::SIGINT => Some(Self::Interrupt),
            libc::SIGTERM => Some(Self::Terminate),
            libc::SIGKILL => Some(Self::Kill),
            _ => None,
        }
    }
}

/// Exit status of a child, observable by any number of waiters.
#[derive(Debug, Clone)]
pub struct ExitWatch {
    rx: watch::Receiver<Option<ExitInfo>>,
}

impl ExitWatch {
    /// A watch plus the sender that fills it (for transports that learn the status themselves).
    pub fn channel() -> (watch::Sender<Option<ExitInfo>>, Self) {
        let (tx, rx) = watch::channel(None);
        (tx, Self { rx })
    }

    pub fn get(&self) -> Option<ExitInfo> {
        *self.rx.borrow()
    }

    /// Waits for the exit. A dropped sender without a status yields `ExitInfo::default()`.
    pub async fn wait(&mut self) -> ExitInfo {
        let seen = self.rx.wait_for(Option::is_some).await.map(|v| *v);
        match seen {
            Ok(v) => v.unwrap_or_default(),
            Err(_) => self.get().unwrap_or_default(),
        }
    }

    pub async fn wait_timeout(&mut self, limit: Duration) -> Option<ExitInfo> {
        tokio::time::timeout(limit, self.wait()).await.ok()
    }
}

/// Signals and stdin control for a running child, wherever it actually runs.
pub trait ProcessControl: Send + Sync + fmt::Debug {
    /// Signals the child's whole process group. `Ok(false)` if it is already gone.
    fn signal(&self, sig: Signal) -> io::Result<bool>;
    /// Closes the child's stdin (graceful end for Claude: R1 §2.4). Dropping the
    /// [`ChildIo::stdin`] writer does this for a direct child; a shim attachment needs the
    /// explicit call because detaching from a shim must *not* close the child's stdin.
    fn close_stdin(&self);
    fn pid(&self) -> Option<u32>;
}

pub type BoxRead = Pin<Box<dyn AsyncRead + Send>>;
pub type BoxWrite = Pin<Box<dyn AsyncWrite + Send>>;

/// A running harness as a driver sees it: byte streams, a stderr tail, the exit status and
/// group signals. Built by [`spawn`] for direct children and by `tandem-shim`'s client for
/// shim-held children.
pub struct ChildIo {
    pub stdout: BoxRead,
    pub stdin: BoxWrite,
    pub stderr: StderrTail,
    pub exit: ExitWatch,
    pub control: Arc<dyn ProcessControl>,
    /// Stream offset of the first `stdout` byte (non-zero after a shim re-attach).
    pub stdout_offset: u64,
}

impl fmt::Debug for ChildIo {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ChildIo")
            .field("control", &self.control)
            .field("exit", &self.exit.get())
            .field("stdout_offset", &self.stdout_offset)
            .finish_non_exhaustive()
    }
}

/// What to run. The environment is always cleared first; `env` is the complete environment.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct ChildSpec {
    pub program: OsString,
    pub args: Vec<OsString>,
    pub env: Vec<(OsString, OsString)>,
    pub cwd: Option<PathBuf>,
    /// Linux `PR_SET_PDEATHSIG` (e.g. `SIGTERM`): the child is signalled when its parent dies.
    pub parent_death_signal: Option<i32>,
    /// Secrets handed over on descriptors (SPEC §6 "passed by file descriptor"): `(fd, file)`
    /// puts the 0600 file's contents into a pipe whose read end is the child's descriptor `fd`
    /// (3 or above). The value never sits in `env` or argv, so tool commands the child starts
    /// do not inherit it in their environment. See [`attach_fd_files`].
    pub fd_files: Vec<(i32, PathBuf)>,
}

impl ChildSpec {
    pub fn new(program: impl Into<OsString>) -> Self {
        Self {
            program: program.into(),
            ..Self::default()
        }
    }

    pub fn arg(mut self, a: impl Into<OsString>) -> Self {
        self.args.push(a.into());
        self
    }

    pub fn args<I, S>(mut self, args: I) -> Self
    where
        I: IntoIterator<Item = S>,
        S: Into<OsString>,
    {
        self.args.extend(args.into_iter().map(Into::into));
        self
    }

    pub fn env(mut self, k: impl Into<OsString>, v: impl Into<OsString>) -> Self {
        self.env.push((k.into(), v.into()));
        self
    }

    pub fn cwd(mut self, dir: impl Into<PathBuf>) -> Self {
        self.cwd = Some(dir.into());
        self
    }

    pub fn command(&self) -> tokio::process::Command {
        let mut cmd = tokio::process::Command::new(&self.program);
        cmd.args(&self.args)
            .env_clear()
            .envs(self.env.iter().map(|(k, v)| (k, v)))
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .process_group(0)
            .kill_on_drop(false);
        if let Some(dir) = &self.cwd {
            cmd.current_dir(dir);
        }
        if let Some(sig) = self.parent_death_signal {
            sys::set_parent_death_signal(&mut cmd, sig);
        }
        cmd
    }
}

/// Largest secret [`attach_fd_files`] passes: it must fit a pipe buffer, since nobody reads the
/// pipe until the child runs.
pub const MAX_FD_SECRET: usize = 16 * 1024;

/// Arranges for `cmd`'s child to find each file's contents (trailing newlines trimmed) on a
/// pipe at descriptor `fd`. The pipe is filled and its write end closed before the spawn, so
/// the child reads the value and then EOF. Descriptors without `FD_CLOEXEC` are inherited across
/// `exec`, so a launcher (`tandem-shim`, `systemd-run --scope`) passes them on to the process it
/// runs.
pub fn attach_fd_files(
    cmd: &mut tokio::process::Command,
    files: &[(i32, PathBuf)],
) -> io::Result<()> {
    if files.is_empty() {
        return Ok(());
    }
    let mut pipes = Vec::with_capacity(files.len());
    for (target, path) in files {
        if *target < 3 {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "secret descriptors start at 3",
            ));
        }
        let data = std::fs::read(path)?;
        let mut end = data.len();
        while end > 0 && matches!(data[end - 1], b'\n' | b'\r') {
            end -= 1;
        }
        if end > MAX_FD_SECRET || pipes.len() >= 16 {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "secret too large (or too many) to pass on descriptors",
            ));
        }
        let (read, write) = sys::cloexec_pipe()?;
        let mut file = std::fs::File::from(write);
        std::io::Write::write_all(&mut file, &data[..end])?;
        drop(file);
        pipes.push((*target, read));
    }
    sys::dup_into_child(cmd, pipes);
    Ok(())
}

/// Process-group control for a direct child.
#[derive(Debug)]
pub struct GroupControl {
    pgid: u32,
}

impl GroupControl {
    pub fn new(pgid: u32) -> Self {
        Self { pgid }
    }
}

impl ProcessControl for GroupControl {
    fn signal(&self, sig: Signal) -> io::Result<bool> {
        sys::killpg(self.pgid, sig.raw())
    }

    fn close_stdin(&self) {}

    fn pid(&self) -> Option<u32> {
        Some(self.pgid)
    }
}

/// A spawned child. Its group leader pid equals its pgid.
#[derive(Debug)]
pub struct AgentProcess {
    pub pid: u32,
    pub io: ChildIo,
}

/// Spawns `spec` in its own process group, with stderr pumped into an 8 KiB tail and the exit
/// status reaped by a background task.
pub fn spawn(spec: &ChildSpec) -> io::Result<AgentProcess> {
    let mut cmd = spec.command();
    attach_fd_files(&mut cmd, &spec.fd_files)?;
    let mut child = if spec.parent_death_signal.is_some() {
        spawner::spawn(cmd)?
    } else {
        cmd.spawn()?
    };
    let pid = child
        .id()
        .ok_or_else(|| io::Error::other("child exited before its pid was read"))?;
    let stdin = child
        .stdin
        .take()
        .ok_or_else(|| io::Error::other("no stdin"))?;
    let stdout = child
        .stdout
        .take()
        .ok_or_else(|| io::Error::other("no stdout"))?;
    let stderr = child
        .stderr
        .take()
        .ok_or_else(|| io::Error::other("no stderr"))?;
    let tail = StderrTail::default();
    tokio::spawn(tail.clone().pump(stderr, |_| {}));
    let (exit_tx, exit) = ExitWatch::channel();
    tokio::spawn(async move {
        let info = match child.wait().await {
            Ok(status) => ExitInfo::from_status(status),
            Err(_) => ExitInfo::default(),
        };
        let _ = exit_tx.send(Some(info));
    });
    Ok(AgentProcess {
        pid,
        io: ChildIo {
            stdout: Box::pin(stdout),
            stdin: Box::pin(stdin),
            stderr: tail,
            exit,
            control: Arc::new(GroupControl::new(pid)),
            stdout_offset: 0,
        },
    })
}

/// The dedicated spawner thread (SPEC §4.4). It never exits before the process does, so a
/// child's `PR_SET_PDEATHSIG` fires only when the daemon itself dies, never because a
/// blocking-pool or per-test runtime thread that happened to call [`spawn`] went away.
mod spawner {
    use std::io;
    use std::sync::mpsc;
    use std::sync::{Mutex, OnceLock};

    type Reply = mpsc::SyncSender<io::Result<tokio::process::Child>>;
    type Job = (tokio::runtime::Handle, tokio::process::Command, Reply);

    static JOBS: OnceLock<Mutex<mpsc::Sender<Job>>> = OnceLock::new();

    fn jobs() -> io::Result<mpsc::Sender<Job>> {
        if let Some(tx) = JOBS.get() {
            return Ok(tx.lock().unwrap_or_else(|e| e.into_inner()).clone());
        }
        let (tx, rx) = mpsc::channel::<Job>();
        let started = std::thread::Builder::new()
            .name("tandem-spawner".into())
            .spawn(move || {
                for (handle, mut cmd, reply) in rx {
                    // The child's pipes and reaper belong to the caller's runtime.
                    let _guard = handle.enter();
                    let _ = reply.send(cmd.spawn());
                }
            });
        started?;
        let tx = JOBS.get_or_init(|| Mutex::new(tx));
        Ok(tx.lock().unwrap_or_else(|e| e.into_inner()).clone())
    }

    /// Forks `cmd` on the spawner thread. Must be called inside a tokio runtime.
    pub(super) fn spawn(cmd: tokio::process::Command) -> io::Result<tokio::process::Child> {
        let handle = tokio::runtime::Handle::try_current()
            .map_err(|_| io::Error::other("spawn needs a tokio runtime"))?;
        let (reply, rx) = mpsc::sync_channel(1);
        jobs()?
            .send((handle, cmd, reply))
            .map_err(|_| io::Error::other("spawner thread is gone"))?;
        rx.recv()
            .map_err(|_| io::Error::other("spawner thread is gone"))?
    }
}

/// Timings for [`shutdown_gracefully`]. Defaults follow R2 C.5.1(b): close stdin, wait about
/// 10 s, SIGTERM, 5 s, SIGKILL. SIGKILL only as a last resort: a CLI killed mid token refresh
/// can sign the account out (T3 issue #40466).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Grace {
    pub after_eof: Duration,
    pub after_term: Duration,
}

impl Default for Grace {
    fn default() -> Self {
        Self {
            after_eof: Duration::from_secs(10),
            after_term: Duration::from_secs(5),
        }
    }
}

/// Closes stdin (via `control`), then escalates TERM → KILL on the process group. The caller
/// must already have dropped its stdin writer. Returns the exit status.
pub async fn shutdown_gracefully(
    control: &dyn ProcessControl,
    exit: &mut ExitWatch,
    grace: Grace,
) -> ExitInfo {
    control.close_stdin();
    let info = match exit.wait_timeout(grace.after_eof).await {
        Some(info) => info,
        None => {
            let _ = control.signal(Signal::Terminate);
            match exit.wait_timeout(grace.after_term).await {
                Some(info) => info,
                None => {
                    let _ = control.signal(Signal::Kill);
                    exit.wait_timeout(Duration::from_secs(5))
                        .await
                        .unwrap_or_default()
                }
            }
        }
    };
    reap_group(control).await;
    info
}

/// After the group leader exited: TERM whatever is left in its group (MCP stdio servers and
/// other grandchildren survive their parent, R1 §2.4), then KILL stragglers after 2 s.
pub async fn reap_group(control: &dyn ProcessControl) {
    if matches!(control.signal(Signal::Terminate), Ok(true)) {
        tokio::time::sleep(Duration::from_secs(2)).await;
        let _ = control.signal(Signal::Kill);
    }
}

/// Whether a process with this pid exists.
pub fn pid_alive(pid: u32) -> bool {
    sys::pid_alive(pid)
}

/// Signals process group `pgid`. `Ok(false)` if the group is gone.
pub fn signal_group(pgid: u32, sig: Signal) -> io::Result<bool> {
    sys::killpg(pgid, sig.raw())
}

#[cfg(test)]
mod fd_tests {
    use super::*;

    /// The child reads the secret from its descriptor; it is not in its environment.
    #[tokio::test]
    async fn fd_files_reach_the_child_on_a_pipe_and_not_in_env() {
        let dir = tempfile::tempdir().unwrap();
        let secret = dir.path().join("tok");
        std::fs::write(&secret, "oat-secret\n").unwrap();
        let spec = ChildSpec {
            program: "/bin/sh".into(),
            args: vec![
                "-c".into(),
                "cat <&5; echo; env | grep -c oat-secret; true".into(),
            ],
            env: vec![("PATH".into(), "/usr/bin:/bin".into())],
            fd_files: vec![(5, secret)],
            ..ChildSpec::default()
        };
        let mut cmd = spec.command();
        attach_fd_files(&mut cmd, &spec.fd_files).unwrap();
        let out = cmd.output().await.unwrap();
        assert_eq!(String::from_utf8_lossy(&out.stdout), "oat-secret\n0\n");
    }
}
