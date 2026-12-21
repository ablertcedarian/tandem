//! Resolving the repository a thread works in, and its submodules.

use std::path::{Path, PathBuf};

use tokio::time::Instant;

use super::cmd::{Git, GitError, split_nul};

/// A working tree: the repository top level, where its index lives, and where the thread's
/// directory sits inside it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Repo {
    /// The thread's directory (a project root, a worktree, or a folder inside one).
    pub cwd: PathBuf,
    pub top: PathBuf,
    /// The per-worktree git dir (`.git` or `.git/worktrees/<name>`).
    pub git_dir: PathBuf,
    /// Shared by all worktrees: objects and refs.
    pub common_dir: PathBuf,
    /// The user's index for this worktree. Read (copied), never written.
    pub index: PathBuf,
    /// `cwd` relative to `top`, `/`-terminated, empty at the top.
    pub prefix: String,
}

impl Repo {
    /// Resolves the repository containing `cwd`; `None` when it is not inside a work tree.
    pub async fn open(
        git: &Git,
        cwd: &Path,
        deadline: Option<Instant>,
    ) -> Result<Option<Self>, GitError> {
        if !cwd.is_dir() {
            return Ok(None);
        }
        let out = git
            .cmd(cwd)
            .args([
                "rev-parse",
                "--path-format=absolute",
                "--show-toplevel",
                "--git-dir",
                "--git-common-dir",
                "--git-path",
                "index",
                "--path-format=relative",
                "--show-prefix",
            ])
            .deadline(deadline)
            .allow_fail()
            .run()
            .await?;
        if !out.ok() {
            return Ok(None);
        }
        let text = String::from_utf8_lossy(&out.stdout).into_owned();
        let mut lines = text.lines();
        let mut next = || lines.next().map(str::to_owned);
        let (Some(top), Some(git_dir), Some(common_dir), Some(index)) =
            (next(), next(), next(), next())
        else {
            return Ok(None);
        };
        let prefix = next().unwrap_or_default();
        Ok(Some(Self {
            cwd: cwd.to_owned(),
            top: top.into(),
            git_dir: git_dir.into(),
            common_dir: common_dir.into(),
            index: index.into(),
            prefix,
        }))
    }

    /// HEAD's commit, `None` on an unborn branch.
    pub async fn head(
        &self,
        git: &Git,
        deadline: Option<Instant>,
    ) -> Result<Option<String>, GitError> {
        let out = git
            .cmd(&self.cwd)
            .args(["rev-parse", "-q", "--verify", "HEAD^{commit}"])
            .deadline(deadline)
            .allow_fail()
            .run()
            .await?;
        Ok(out.ok().then(|| out.text()).filter(|s| !s.is_empty()))
    }

    /// The branch HEAD points at (`refs/heads/x`), `None` when detached.
    pub async fn head_ref(
        &self,
        git: &Git,
        deadline: Option<Instant>,
    ) -> Result<Option<String>, GitError> {
        let out = git
            .cmd(&self.cwd)
            .args(["symbolic-ref", "-q", "HEAD"])
            .deadline(deadline)
            .allow_fail()
            .run()
            .await?;
        Ok(out.ok().then(|| out.text()).filter(|s| !s.is_empty()))
    }

    /// The empty tree's id in this repository's hash.
    pub async fn empty_tree(
        &self,
        git: &Git,
        deadline: Option<Instant>,
    ) -> Result<String, GitError> {
        Ok(git
            .cmd(&self.cwd)
            .arg("mktree")
            .stdin(Vec::new())
            .deadline(deadline)
            .run()
            .await?
            .text())
    }

    /// Checked-out submodules under the thread's directory (absolute paths). A gitlink whose
    /// folder has no repository of its own (not initialized) is skipped: there is nothing to
    /// capture in it.
    pub async fn submodules(
        &self,
        git: &Git,
        deadline: Option<Instant>,
    ) -> Result<Vec<PathBuf>, GitError> {
        if !self.top.join(".gitmodules").exists() {
            return Ok(Vec::new());
        }
        let out = git
            .cmd(&self.cwd)
            .args(["ls-files", "-s", "-z", "--full-name", "--", "."])
            .deadline(deadline)
            .run()
            .await?;
        let mut subs = Vec::new();
        for rec in split_nul(&out.stdout) {
            let Some((meta, path)) = rec.split_once('\t') else {
                continue;
            };
            if !meta.starts_with(super::diff::GITLINK_MODE) {
                continue;
            }
            let dir = self.top.join(path);
            if dir.join(".git").exists() {
                subs.push(dir);
            }
        }
        Ok(subs)
    }
}
