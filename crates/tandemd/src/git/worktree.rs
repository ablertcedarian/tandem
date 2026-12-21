//! Worktree per thread (SPEC §8): own branch and directory, a setup-script hook that runs before
//! the first turn (T3's `runOnWorktreeCreate`, `docs/user/t3-json.md`), and the shared-checkout
//! guard (T3 `apps/server/src/git/sharedCheckoutGuard.ts`).

use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use tandem_proto::{ThreadId, ThreadStatus, ThreadSummary, WorktreeInfo};
use tokio::io::AsyncReadExt;
use tokio::time::Instant;

use super::cmd::{Git, GitError};
use super::repo::Repo;

#[derive(Debug, thiserror::Error)]
pub enum WorktreeError {
    #[error("{0} is not inside a git work tree")]
    NotARepo(String),
    #[error("the repository has no commits yet; make one before creating a worktree")]
    Unborn,
    #[error("invalid branch name {0:?}")]
    BadBranch(String),
    #[error(transparent)]
    Git(#[from] GitError),
}

#[derive(Debug, Clone)]
pub struct CreateRequest<'a> {
    /// The project checkout the worktree branches off.
    pub project: &'a Path,
    pub thread: ThreadId,
    /// Used for the branch name when none is given.
    pub title: &'a str,
    pub prefix: &'a str,
    pub branch: Option<&'a str>,
    /// Defaults to the project's current branch (or commit when detached).
    pub base: Option<&'a str>,
    /// Worktrees live under `<root>/<repo>-<hash>/`.
    pub root: &'a Path,
}

/// Lowercase ASCII words joined by `-`, at most 32 bytes.
pub fn slug(title: &str) -> String {
    let mut s = String::new();
    for c in title.chars() {
        if c.is_ascii_alphanumeric() {
            s.push(c.to_ascii_lowercase());
        } else if !s.ends_with('-') && !s.is_empty() {
            s.push('-');
        }
        if s.len() >= 32 {
            break;
        }
    }
    s.trim_matches('-').to_owned()
}

/// `<prefix><slug>-<id>` with the last 8 characters of the thread id.
pub fn branch_name(prefix: &str, title: &str, thread: ThreadId) -> String {
    let id = thread.to_string().to_ascii_lowercase();
    let short = &id[id.len().saturating_sub(8)..];
    match slug(title).as_str() {
        "" | "new-thread" => format!("{prefix}{short}"),
        s => format!("{prefix}{s}-{short}"),
    }
}

fn dir_hash(path: &Path) -> String {
    // FNV-1a: stable across runs and platforms, no dependency.
    let mut h: u64 = 0xcbf29ce484222325;
    for b in path.as_os_str().as_encoded_bytes() {
        h ^= u64::from(*b);
        h = h.wrapping_mul(0x100000001b3);
    }
    format!("{:08x}", h as u32)
}

async fn ref_exists(
    git: &Git,
    repo: &Repo,
    name: &str,
    at: Option<Instant>,
) -> Result<bool, GitError> {
    Ok(git
        .cmd(&repo.cwd)
        .args(["show-ref", "--verify", "-q", name])
        .deadline(at)
        .allow_fail()
        .run()
        .await?
        .ok())
}

/// Creates the thread's worktree. An explicit branch that exists is checked out; otherwise a new
/// branch is made from `base`, with a numeric suffix if the generated name is taken.
pub async fn create(git: &Git, req: CreateRequest<'_>) -> Result<WorktreeInfo, WorktreeError> {
    let at = Some(Instant::now() + Duration::from_secs(60));
    let repo = Repo::open(git, req.project, at)
        .await?
        .ok_or_else(|| WorktreeError::NotARepo(req.project.display().to_string()))?;
    if repo.head(git, at).await?.is_none() {
        return Err(WorktreeError::Unborn);
    }
    let base = match req.base {
        Some(b) => b.to_owned(),
        None => match repo.head_ref(git, at).await? {
            Some(r) => r.trim_start_matches("refs/heads/").to_owned(),
            None => repo.head(git, at).await?.unwrap_or_default(),
        },
    };
    let check = |name: String| async move {
        let ok = git
            .cmd(req.project)
            .args(["check-ref-format", "--branch", &name])
            .deadline(at)
            .allow_fail()
            .run()
            .await?;
        if ok.ok() {
            Ok(name)
        } else {
            Err(WorktreeError::BadBranch(name))
        }
    };
    let (branch, existing) = match req.branch {
        Some(b) => {
            let b = check(b.to_owned()).await?;
            let exists = ref_exists(git, &repo, &format!("refs/heads/{b}"), at).await?;
            (b, exists)
        }
        None => {
            let stem = check(branch_name(req.prefix, req.title, req.thread)).await?;
            let mut name = stem.clone();
            let mut n = 2;
            while ref_exists(git, &repo, &format!("refs/heads/{name}"), at).await? {
                name = format!("{stem}-{n}");
                n += 1;
            }
            (name, false)
        }
    };
    let repo_name = repo
        .top
        .file_name()
        .map_or_else(|| "repo".into(), |n| n.to_string_lossy().into_owned());
    let repo_slug = match slug(&repo_name) {
        s if s.is_empty() => "repo".to_owned(),
        s => s,
    };
    let parent = req
        .root
        .join(format!("{repo_slug}-{}", dir_hash(&repo.top)));
    std::fs::create_dir_all(&parent).map_err(GitError::Io)?;
    let leaf = branch.replace('/', "-");
    let mut path = parent.join(&leaf);
    let mut n = 2;
    while path.exists() {
        path = parent.join(format!("{leaf}-{n}"));
        n += 1;
    }
    let mut cmd = git.cmd(&repo.top).args(["worktree", "add"]);
    cmd = if existing {
        cmd.arg(&path).arg(&branch)
    } else {
        cmd.args(["--no-track", "-b", &branch])
            .arg(&path)
            .arg(&base)
    };
    cmd.deadline(at).run().await?;
    Ok(WorktreeInfo {
        path: path.to_string_lossy().into_owned(),
        branch,
        base_branch: Some(base),
    })
}

/// Removes a worktree made by [`create`] (used when the thread that asked for it could not be
/// created). The branch is kept: it may already hold work.
pub async fn remove(git: &Git, project: &Path, path: &Path) {
    let r = git
        .cmd(project)
        .args(["worktree", "remove", "--force"])
        .arg(path)
        .timeout(Duration::from_secs(30))
        .run()
        .await;
    if let Err(e) = r {
        tracing::warn!(path = %path.display(), error = %e, "could not remove worktree");
    }
}

/// How a setup script ended.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SetupResult {
    pub ok: bool,
    pub code: Option<i32>,
    pub timed_out: bool,
    /// Last few KiB of combined output.
    pub tail: String,
}

/// Output kept from a setup script.
const SETUP_TAIL: usize = 4 * 1024;
/// After `sh` exits, how long its output may still take to arrive.
const SETUP_DRAIN: Duration = Duration::from_millis(200);

/// Runs `script` with `sh -c` in the new worktree, in its own process group, killed at
/// `timeout`. The script comes from owner-set daemon or project settings, never from the repo.
pub async fn run_setup(
    script: &str,
    worktree: &Path,
    project: &Path,
    thread: ThreadId,
    timeout: Duration,
    cancel: &tokio::sync::Notify,
) -> SetupResult {
    let mut cmd = tokio::process::Command::new("sh");
    cmd.arg("-c")
        .arg(script)
        .current_dir(worktree)
        .env("TANDEM_WORKTREE_PATH", worktree)
        .env("TANDEM_PROJECT_PATH", project)
        .env("TANDEM_THREAD_ID", thread.to_string())
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true)
        .process_group(0);
    let gate = crate::sandbox::spawning();
    let mut child = match cmd.spawn() {
        Ok(c) => c,
        Err(e) => {
            return SetupResult {
                ok: false,
                code: None,
                timed_out: false,
                tail: format!("could not start sh: {e}"),
            };
        }
    };
    let pid = child.id();
    crate::sandbox::register(
        pid.unwrap_or(0),
        crate::sandbox::SpawnKind::Hook,
        Some(thread),
        None,
    );
    drop(gate);
    let mut out = child.stdout.take().expect("piped");
    let mut err = child.stderr.take().expect("piped");
    let tail = Arc::new(Mutex::new(Vec::new()));
    let sink = tail.clone();
    // Output is collected on the side: a job the script leaves in the background (`npm run dev
    // &`) can hold the pipes open long after `sh` exits, so the result waits on `sh` itself.
    let collect = tokio::spawn(async move {
        let mut a = vec![0u8; 8192];
        let mut b = vec![0u8; 8192];
        let (mut out_done, mut err_done) = (false, false);
        while !(out_done && err_done) {
            let n = tokio::select! {
                r = out.read(&mut a), if !out_done => match r { Ok(0) | Err(_) => { out_done = true; continue } Ok(n) => (n, true) },
                r = err.read(&mut b), if !err_done => match r { Ok(0) | Err(_) => { err_done = true; continue } Ok(n) => (n, false) },
            };
            let chunk = if n.1 { &a[..n.0] } else { &b[..n.0] };
            let mut tail = sink.lock().unwrap_or_else(PoisonError::into_inner);
            tail.extend_from_slice(chunk);
            if tail.len() > SETUP_TAIL * 2 {
                let cut = tail.len() - SETUP_TAIL;
                tail.drain(..cut);
            }
        }
    });
    let ended = tokio::select! {
        s = child.wait() => Some(s),
        () = tokio::time::sleep(timeout) => None,
        () = cancel.notified() => {
            super::cmd::kill_group(pid);
            let _ = child.wait().await;
            Some(Err(std::io::Error::other("cancelled")))
        }
    };
    let Some(status) = ended else {
        super::cmd::kill_group(pid);
        collect.abort();
        return SetupResult {
            ok: false,
            code: None,
            timed_out: true,
            tail: String::new(),
        };
    };
    // Whatever was already written is still in the pipes: give the reader a moment for it.
    let mut collect = collect;
    if tokio::time::timeout(SETUP_DRAIN, &mut collect)
        .await
        .is_err()
    {
        collect.abort();
    }
    let tail = std::mem::take(&mut *tail.lock().unwrap_or_else(PoisonError::into_inner));
    let code = status.ok().and_then(|s| s.code());
    let start = tail.len().saturating_sub(SETUP_TAIL);
    SetupResult {
        ok: code == Some(0),
        code,
        timed_out: false,
        tail: String::from_utf8_lossy(&tail[start..]).into_owned(),
    }
}

/// Where a thread works: its worktree, else its project's checkout.
pub fn checkout_of(thread: &ThreadSummary, project_path: Option<&Path>) -> Option<PathBuf> {
    match &thread.worktree {
        Some(w) => Some(PathBuf::from(&w.path)),
        None => project_path.map(Path::to_path_buf),
    }
}

fn busy(status: ThreadStatus) -> bool {
    matches!(
        status,
        ThreadStatus::Running | ThreadStatus::WaitingForApproval | ThreadStatus::WaitingForInput
    )
}

/// The shared-checkout guard: titles of other threads with a live run in the same checkout
/// (one directory inside the other counts, as a monorepo package shares its repository).
/// Changing files under them would move their work mid-turn (T3 `sharedCheckoutGuard.ts:41`).
pub fn busy_sharing<'a>(
    me: ThreadId,
    checkout: &Path,
    threads: impl IntoIterator<Item = (&'a ThreadSummary, Option<PathBuf>)>,
) -> Vec<String> {
    threads
        .into_iter()
        .filter(|(t, _)| t.thread_id != me && busy(t.status))
        .filter(|(_, dir)| {
            dir.as_deref()
                .is_some_and(|d| d.starts_with(checkout) || checkout.starts_with(d))
        })
        .map(|(t, _)| t.title.clone())
        .collect()
}

/// The user-facing refusal for [`busy_sharing`].
pub fn describe_busy(titles: &[String]) -> String {
    let quoted: Vec<String> = titles.iter().map(|t| format!("'{t}'")).collect();
    let names = if quoted.len() <= 2 {
        quoted.join(" and ")
    } else {
        format!("{} and {} more", quoted[..2].join(", "), quoted.len() - 2)
    };
    let one = quoted.len() == 1;
    format!(
        "{names} {} still working in this checkout. Wait for {} to finish, or use a worktree.",
        if one { "is" } else { "are" },
        if one { "it" } else { "them" }
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn branch_names() {
        let t = ThreadId::new();
        let id = t.to_string().to_ascii_lowercase();
        let short = &id[id.len() - 8..];
        assert_eq!(
            branch_name("tandem/", "New thread", t),
            format!("tandem/{short}")
        );
        assert_eq!(
            branch_name("tandem/", "Fix the  Parser!! (v2)", t),
            format!("tandem/fix-the-parser-v2-{short}")
        );
        assert_eq!(slug("ÄÖ"), "");
        assert!(slug(&"x".repeat(100)).len() <= 32);
    }

    #[test]
    fn busy_message() {
        assert_eq!(
            describe_busy(&["a".into()]),
            "'a' is still working in this checkout. Wait for it to finish, or use a worktree."
        );
        assert!(
            describe_busy(&["a".into(), "b".into(), "c".into()])
                .starts_with("'a', 'b' and 1 more are")
        );
    }
}
