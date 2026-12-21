//! Git (SPEC §8): worktree per thread, per-turn checkpoints, diffs with daemon-side hunks, and
//! revert. Everything runs the `git` CLI through [`cmd::Git`]; nothing here touches the user's
//! index or HEAD except `git worktree add`, which only creates a new branch and directory.
//!
//! - [`checkpoint`] — capture, list, restore, turn diffs (port of T3's checkpoint store)
//! - [`diff`] — raw/numstat/patch parsing into proto [`Diff`]s
//! - [`worktree`] — worktree creation, setup scripts, the shared-checkout guard
//! - [`repo`] — repository resolution
//!
//! [`GitService`] is the daemon-facing surface: the thread actor captures on turn boundaries
//! through it and the daemon answers `git.checkpoints` / `git.diff` with it.

pub mod checkpoint;
pub mod cmd;
pub mod diff;
pub mod repo;
pub mod worktree;

#[cfg(test)]
mod tests;

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use tandem_proto::{CheckpointInfo, Diff, DiffTarget, ErrorCode, RpcError, ThreadId};
use tokio::sync::watch;
use tokio::time::Instant;

pub use checkpoint::{Limits, Record};
pub use cmd::{Git, GitError};
pub use repo::Repo;
pub use worktree::SetupResult;

/// Git knobs; defaults follow the SPEC, tests shorten them.
#[derive(Debug, Clone)]
pub struct GitConfig {
    pub limits: Limits,
    /// Worktrees are created under `<worktrees_dir>/<repo>-<hash>/<branch>`.
    pub worktrees_dir: PathBuf,
    /// A setup script still running after this is killed.
    pub setup_timeout: Duration,
    /// Concurrent git processes across the daemon.
    pub max_processes: usize,
    /// Time box for diffs and listings.
    pub read_timeout: Duration,
}

impl Default for GitConfig {
    fn default() -> Self {
        Self {
            limits: Limits::default(),
            worktrees_dir: std::env::temp_dir().join("tandem-worktrees"),
            setup_timeout: Duration::from_secs(15 * 60),
            max_processes: 8,
            read_timeout: Duration::from_secs(30),
        }
    }
}

/// A setup script started for a thread's new worktree.
#[derive(Debug)]
struct Setup {
    result: watch::Receiver<Option<SetupResult>>,
    cancel: Arc<tokio::sync::Notify>,
}

/// Git operations shared by every actor and the daemon.
#[derive(Debug)]
pub struct GitService {
    git: Git,
    config: GitConfig,
    /// Setup scripts of new worktrees, by thread; the first turn waits for its thread's.
    setups: Mutex<HashMap<ThreadId, Setup>>,
    /// One lane per checkout: captures and restores in the same work tree never interleave.
    lanes: Mutex<HashMap<PathBuf, Arc<tokio::sync::Mutex<()>>>>,
}

fn internal(e: impl std::fmt::Display) -> RpcError {
    RpcError::new(ErrorCode::Internal, crate::daemon::internal_message(e))
}

pub fn not_a_repo(cwd: &Path) -> RpcError {
    RpcError::new(
        ErrorCode::Unsupported,
        format!("{} is not inside a git work tree", cwd.display()),
    )
}

impl GitService {
    pub fn new(config: GitConfig) -> Self {
        Self {
            git: Git::new(config.max_processes),
            config,
            setups: Mutex::default(),
            lanes: Mutex::default(),
        }
    }

    pub fn git(&self) -> &Git {
        &self.git
    }

    pub fn config(&self) -> &GitConfig {
        &self.config
    }

    fn read_deadline(&self) -> Option<Instant> {
        Some(Instant::now() + self.config.read_timeout)
    }

    /// The repository `cwd` is in, or `None`.
    pub async fn repo(&self, cwd: &Path) -> Option<Repo> {
        match Repo::open(&self.git, cwd, self.read_deadline()).await {
            Ok(r) => r,
            Err(e) => {
                tracing::warn!(cwd = %cwd.display(), error = %e, "git rev-parse failed");
                None
            }
        }
    }

    /// Serializes work on one checkout.
    pub async fn lane(&self, repo: &Repo) -> tokio::sync::OwnedMutexGuard<()> {
        let lock = self
            .lanes
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .entry(repo.top.clone())
            .or_default()
            .clone();
        lock.lock_owned().await
    }

    pub async fn records(&self, repo: &Repo, thread: ThreadId) -> Result<Vec<Record>, RpcError> {
        checkpoint::list(&self.git, repo, thread, self.read_deadline())
            .await
            .map_err(internal)
    }

    /// The repository `cwd` is in and the thread's checkpoints, with the two git processes
    /// run at once (a thread load needs both; serially they are two process round trips).
    /// `None` checkpoints when `cwd` is not in a repository; an error listing them is logged.
    pub async fn repo_and_records(
        &self,
        cwd: &Path,
        thread: ThreadId,
    ) -> (Option<Repo>, Option<Vec<Record>>) {
        let deadline = self.read_deadline();
        let (repo, records) = tokio::join!(
            self.repo(cwd),
            checkpoint::list_at(&self.git, cwd, thread, deadline)
        );
        let Some(repo) = repo else {
            return (None, None);
        };
        let records = match records {
            Ok(r) => Some(r),
            Err(e) => {
                tracing::warn!(%thread, error = %e, "listing checkpoints failed");
                Some(Vec::new())
            }
        };
        (Some(repo), records)
    }

    /// `git.checkpoints`.
    pub async fn checkpoints(
        &self,
        cwd: &Path,
        thread: ThreadId,
    ) -> Result<Vec<CheckpointInfo>, RpcError> {
        let Some(repo) = self.repo(cwd).await else {
            return Ok(Vec::new());
        };
        Ok(self
            .records(&repo, thread)
            .await?
            .into_iter()
            .map(|r| r.info)
            .collect())
    }

    /// `git.diff`. `base_hint` is the thread's worktree base branch, used for branch diffs
    /// without an explicit base.
    pub async fn diff(
        &self,
        cwd: &Path,
        thread: ThreadId,
        target: DiffTarget,
        base_hint: Option<&str>,
    ) -> Result<Diff, RpcError> {
        let repo = self.repo(cwd).await.ok_or_else(|| not_a_repo(cwd))?;
        let deadline = self.read_deadline();
        let git = &self.git;
        let (files, truncated) = match &target {
            DiffTarget::Turn { run_id } => {
                let records = self.records(&repo, thread).await?;
                let to = records
                    .iter()
                    .rev()
                    .find(|r| r.info.run_id == *run_id && r.info.ordinal > 0)
                    .ok_or_else(|| {
                        RpcError::new(
                            ErrorCode::NotFound,
                            "that turn has no checkpoint (not captured yet, or reverted)",
                        )
                    })?;
                checkpoint::turn_diff(git, &repo, &records, to, deadline)
                    .await
                    .map_err(|e| match e {
                        checkpoint::TurnDiffError::Git(g) => internal(g),
                        e => RpcError::new(ErrorCode::Conflict, e.to_string()),
                    })?
            }
            DiffTarget::Uncommitted => {
                let head = repo.head(git, deadline).await.map_err(internal)?;
                let tree = self.snapshot(&repo, head.as_deref()).await?;
                let from = match &head {
                    Some(h) => format!("{h}^{{tree}}"),
                    None => repo.empty_tree(git, deadline).await.map_err(internal)?,
                };
                diff::diff_trees(git, &repo.cwd, &from, &tree, None, deadline)
                    .await
                    .map_err(internal)?
            }
            DiffTarget::Branch { base } => {
                let head = repo
                    .head(git, deadline)
                    .await
                    .map_err(internal)?
                    .ok_or_else(|| RpcError::new(ErrorCode::Conflict, "no commits yet"))?;
                let base = match base.as_deref().or(base_hint) {
                    Some(b) => b.to_owned(),
                    None => self.default_base(&repo).await.ok_or_else(|| {
                        RpcError::new(ErrorCode::InvalidArgument, "no base branch found; pass one")
                    })?,
                };
                let mb = git
                    .cmd(&repo.cwd)
                    .args(["merge-base", &base, &head])
                    .deadline(deadline)
                    .allow_fail()
                    .run()
                    .await
                    .map_err(internal)?;
                if !mb.ok() {
                    return Err(RpcError::new(
                        ErrorCode::InvalidArgument,
                        format!("no merge base between {base} and HEAD"),
                    ));
                }
                let tree = self.snapshot(&repo, Some(&head)).await?;
                diff::diff_trees(
                    git,
                    &repo.cwd,
                    &format!("{}^{{tree}}", mb.text()),
                    &tree,
                    None,
                    deadline,
                )
                .await
                .map_err(internal)?
            }
        };
        Ok(Diff {
            target,
            files,
            truncated,
        })
    }

    async fn snapshot(&self, repo: &Repo, head: Option<&str>) -> Result<String, RpcError> {
        let deadline = Instant::now() + self.config.limits.timeout;
        checkpoint::snapshot(&self.git, repo, head, self.config.limits, deadline)
            .await
            .map_err(|e| match e {
                checkpoint::SnapshotError::TooLarge(w) => {
                    RpcError::new(ErrorCode::Unavailable, format!("workspace too large: {w}"))
                }
                checkpoint::SnapshotError::Git(g) => internal(g),
            })
    }

    /// `origin/HEAD`'s target, else `main` or `master`.
    async fn default_base(&self, repo: &Repo) -> Option<String> {
        let at = self.read_deadline();
        let origin = self
            .git
            .cmd(&repo.cwd)
            .args(["symbolic-ref", "-q", "--short", "refs/remotes/origin/HEAD"])
            .deadline(at)
            .allow_fail()
            .run()
            .await
            .ok()?;
        if origin.ok() && !origin.text().is_empty() {
            return Some(origin.text());
        }
        for b in ["main", "master"] {
            let ok = self
                .git
                .cmd(&repo.cwd)
                .args(["show-ref", "--verify", "-q", &format!("refs/heads/{b}")])
                .deadline(at)
                .allow_fail()
                .run()
                .await
                .ok()?;
            if ok.ok() {
                return Some(b.to_owned());
            }
        }
        None
    }

    /// Starts `script` in a new worktree; the thread's first turn waits for it.
    pub fn start_setup(
        self: &Arc<Self>,
        thread: ThreadId,
        script: String,
        worktree: PathBuf,
        project: PathBuf,
    ) {
        let (tx, rx) = watch::channel(None);
        let cancel = Arc::new(tokio::sync::Notify::new());
        self.setups
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .insert(
                thread,
                Setup {
                    result: rx,
                    cancel: cancel.clone(),
                },
            );
        let timeout = self.config.setup_timeout;
        tokio::spawn(async move {
            let r =
                worktree::run_setup(&script, &worktree, &project, thread, timeout, &cancel).await;
            tx.send_replace(Some(r));
        });
    }

    /// Kills the thread's setup script if it is still running (the user stopped the turn
    /// waiting for it). True when there was one to kill; its result still reports once.
    pub fn cancel_setup(&self, thread: ThreadId) -> bool {
        let setups = self.setups.lock().unwrap_or_else(PoisonError::into_inner);
        match setups.get(&thread) {
            Some(s) if s.result.borrow().is_none() => {
                s.cancel.notify_one();
                true
            }
            _ => false,
        }
    }

    /// Waits for the thread's setup script, if one is running or finished unreported. Each
    /// result is handed out once.
    pub async fn wait_setup(&self, thread: ThreadId) -> Option<SetupResult> {
        let mut rx = self
            .setups
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .get(&thread)
            .map(|s| s.result.clone())?;
        let r = rx
            .wait_for(Option::is_some)
            .await
            .ok()
            .and_then(|r| r.clone());
        self.setups
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .remove(&thread);
        r
    }
}
