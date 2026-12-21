//! Running the `git` CLI (SPEC §8: "`git` CLI; `gix` only where profiling says so").
//!
//! Every command runs in its own process group with a scrubbed environment, a deadline and an
//! output cap. On a deadline the whole group is killed, so a capture that `git add` spends too
//! long on cannot strand filter processes (T3 #26227: killed captures left work behind). A
//! daemon-wide semaphore caps concurrent git processes, as T3's capture service does
//! (`apps/server/src/orchestration-v2/CheckpointCaptureService.ts`).

use std::ffi::{OsStr, OsString};
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::Arc;
use std::time::Duration;

use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::process::Command;
use tokio::sync::Semaphore;
use tokio::time::Instant;

/// Environment that would point git at another repository, index or object store, or change
/// its output. Inherited from whoever started the daemon; never wanted here.
const SCRUBBED_ENV: &[&str] = &[
    "GIT_DIR",
    "GIT_WORK_TREE",
    "GIT_INDEX_FILE",
    "GIT_OBJECT_DIRECTORY",
    "GIT_ALTERNATE_OBJECT_DIRECTORIES",
    "GIT_COMMON_DIR",
    "GIT_NAMESPACE",
    "GIT_PREFIX",
    "GIT_QUARANTINE_PATH",
    "GIT_EXTERNAL_DIFF",
    "GIT_DIFF_OPTS",
    "GIT_CONFIG_PARAMETERS",
    "GIT_CONFIG_COUNT",
    "GIT_PAGER",
    "GIT_TRACE",
    "GIT_TRACE2",
    "GIT_TRACE2_EVENT",
];

/// Stderr kept for error messages.
const STDERR_CAP: usize = 16 * 1024;

#[derive(Debug, thiserror::Error)]
pub enum GitError {
    #[error("could not run git: {0}")]
    Spawn(#[source] std::io::Error),
    #[error("git {command} timed out")]
    Timeout { command: String },
    #[error("git {command} failed (exit {code:?}): {stderr}")]
    Failed {
        command: String,
        code: Option<i32>,
        stderr: String,
    },
    #[error("git {command} printed more than {limit} bytes")]
    TooMuchOutput { command: String, limit: usize },
    #[error("{0}")]
    Invalid(String),
    #[error("{0}")]
    Io(#[from] std::io::Error),
}

impl GitError {
    pub fn is_timeout(&self) -> bool {
        matches!(self, Self::Timeout { .. })
    }
}

#[derive(Debug, Clone)]
pub struct Output {
    pub code: Option<i32>,
    pub stdout: Vec<u8>,
    pub stderr: String,
    /// The output cap was hit in [`Overflow::Truncate`] mode; the process was stopped there.
    pub truncated: bool,
}

impl Output {
    pub fn ok(&self) -> bool {
        self.code == Some(0)
    }

    /// Stdout as UTF-8 with the trailing newline removed.
    pub fn text(&self) -> String {
        String::from_utf8_lossy(&self.stdout).trim_end().to_owned()
    }
}

/// What to do when stdout exceeds the cap.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Overflow {
    /// Fail with [`GitError::TooMuchOutput`] (lists that must be complete).
    Error,
    /// Keep what fits, stop the process, mark the output truncated (patches).
    Truncate,
}

/// The git binary plus the daemon-wide process cap.
#[derive(Debug, Clone)]
pub struct Git {
    bin: PathBuf,
    permits: Arc<Semaphore>,
}

impl Git {
    pub fn new(max_processes: usize) -> Self {
        Self {
            bin: PathBuf::from("git"),
            permits: Arc::new(Semaphore::new(max_processes.max(1))),
        }
    }

    pub fn cmd(&self, cwd: impl Into<PathBuf>) -> Cmd {
        Cmd {
            git: self.clone(),
            cwd: cwd.into(),
            args: Vec::new(),
            env: Vec::new(),
            stdin: None,
            max_output: 64 * 1024 * 1024,
            overflow: Overflow::Error,
            deadline: None,
            allow_fail: false,
        }
    }
}

#[derive(Debug)]
pub struct Cmd {
    git: Git,
    cwd: PathBuf,
    args: Vec<OsString>,
    env: Vec<(OsString, OsString)>,
    stdin: Option<Vec<u8>>,
    max_output: usize,
    overflow: Overflow,
    deadline: Option<Instant>,
    allow_fail: bool,
}

impl Cmd {
    pub fn arg(mut self, a: impl AsRef<OsStr>) -> Self {
        self.args.push(a.as_ref().to_owned());
        self
    }

    pub fn args<I, S>(mut self, args: I) -> Self
    where
        I: IntoIterator<Item = S>,
        S: AsRef<OsStr>,
    {
        self.args
            .extend(args.into_iter().map(|a| a.as_ref().to_owned()));
        self
    }

    pub fn env(mut self, k: impl AsRef<OsStr>, v: impl AsRef<OsStr>) -> Self {
        self.env
            .push((k.as_ref().to_owned(), v.as_ref().to_owned()));
        self
    }

    pub fn stdin(mut self, bytes: Vec<u8>) -> Self {
        self.stdin = Some(bytes);
        self
    }

    pub fn max_output(mut self, bytes: usize, overflow: Overflow) -> Self {
        self.max_output = bytes;
        self.overflow = overflow;
        self
    }

    pub fn deadline(mut self, at: Option<Instant>) -> Self {
        self.deadline = at;
        self
    }

    pub fn timeout(self, d: Duration) -> Self {
        self.deadline(Some(Instant::now() + d))
    }

    /// Return non-zero exits as an [`Output`] instead of [`GitError::Failed`].
    pub fn allow_fail(mut self) -> Self {
        self.allow_fail = true;
        self
    }

    fn describe(&self) -> String {
        // The subcommand, skipping `-c key=value` pairs.
        let mut it = self.args.iter().map(|a| a.to_string_lossy());
        while let Some(a) = it.next() {
            if a == "-c" {
                it.next();
                continue;
            }
            if !a.starts_with('-') {
                return a.into_owned();
            }
        }
        "(none)".into()
    }

    pub async fn run(self) -> Result<Output, GitError> {
        let command = self.describe();
        let _permit = self
            .git
            .permits
            .clone()
            .acquire_owned()
            .await
            .map_err(|_| GitError::Invalid("git runner closed".into()))?;
        let mut cmd = Command::new(&self.git.bin);
        cmd.current_dir(&self.cwd)
            .args(&self.args)
            .stdin(if self.stdin.is_some() {
                Stdio::piped()
            } else {
                Stdio::null()
            })
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true)
            .process_group(0);
        for k in SCRUBBED_ENV {
            cmd.env_remove(k);
        }
        cmd.env("GIT_TERMINAL_PROMPT", "0")
            .env("GIT_ASKPASS", "")
            .env("SSH_ASKPASS", "")
            .env("LC_ALL", "C")
            .env("GIT_OPTIONAL_LOCKS", "0");
        for (k, v) in &self.env {
            cmd.env(k, v);
        }
        let mut child = cmd.spawn().map_err(GitError::Spawn)?;
        let pid = child.id();
        let mut stdout = child.stdout.take().expect("piped");
        let mut stderr = child.stderr.take().expect("piped");
        let stdin = child.stdin.take();
        let input = self.stdin;
        let write = async move {
            if let (Some(mut w), Some(bytes)) = (stdin, input) {
                // A command that exits early closes the pipe; its exit status tells why.
                let _ = w.write_all(&bytes).await;
                let _ = w.shutdown().await;
            }
        };
        let limit = self.max_output;
        let read_out = async move {
            let mut buf = Vec::new();
            let mut chunk = vec![0u8; 64 * 1024];
            loop {
                let n = stdout.read(&mut chunk).await?;
                if n == 0 {
                    return Ok::<_, std::io::Error>((buf, false));
                }
                if buf.len() + n > limit {
                    let room = limit - buf.len();
                    buf.extend_from_slice(&chunk[..room]);
                    return Ok((buf, true));
                }
                buf.extend_from_slice(&chunk[..n]);
            }
        };
        let read_err = async move {
            let mut buf = Vec::new();
            let mut chunk = vec![0u8; 8 * 1024];
            loop {
                let n = stderr.read(&mut chunk).await?;
                if n == 0 {
                    return Ok::<_, std::io::Error>(buf);
                }
                if buf.len() < STDERR_CAP {
                    let take = n.min(STDERR_CAP - buf.len());
                    buf.extend_from_slice(&chunk[..take]);
                }
            }
        };
        let work = async {
            let ((out, over), err, ()) = tokio::try_join!(read_out, read_err, async {
                write.await;
                Ok(())
            })?;
            if over {
                // Stop it there: a patch past the cap is not shown anyway.
                kill_group(pid);
                let _ = child.kill().await;
                return Ok::<_, std::io::Error>((None, out, err, true));
            }
            let status = child.wait().await?;
            Ok((Some(status), out, err, false))
        };
        let result = match self.deadline {
            Some(at) => match tokio::time::timeout_at(at, work).await {
                Ok(r) => r,
                Err(_) => {
                    kill_group(pid);
                    return Err(GitError::Timeout { command });
                }
            },
            None => work.await,
        };
        let (status, stdout, stderr, truncated) = result?;
        let stderr = String::from_utf8_lossy(&stderr).trim().to_owned();
        if truncated && self.overflow == Overflow::Error {
            return Err(GitError::TooMuchOutput {
                command,
                limit: self.max_output,
            });
        }
        let code = match status {
            Some(s) => s.code(),
            None => Some(0),
        };
        let out = Output {
            code,
            stdout,
            stderr,
            truncated,
        };
        if !out.ok() && !self.allow_fail && !truncated {
            return Err(GitError::Failed {
                command,
                code: out.code,
                stderr: out.stderr,
            });
        }
        Ok(out)
    }
}

/// Kills the process group led by `pid` (each git command leads its own, see `process_group`).
/// Done with kill(1) because the workspace forbids `unsafe`, which `killpg` would need.
pub(crate) fn kill_group(pid: Option<u32>) {
    let Some(pid) = pid else { return };
    let _ = std::process::Command::new("kill")
        .args(["-KILL", "--", &format!("-{pid}")])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status();
}

/// Splits NUL-separated output into owned strings, dropping the empty tail.
pub fn split_nul(bytes: &[u8]) -> Vec<String> {
    bytes
        .split(|b| *b == 0)
        .filter(|s| !s.is_empty())
        .map(|s| String::from_utf8_lossy(s).into_owned())
        .collect()
}

/// `true` when `dir` exists and is a directory.
pub fn is_dir(dir: &Path) -> bool {
    std::fs::metadata(dir).is_ok_and(|m| m.is_dir())
}
