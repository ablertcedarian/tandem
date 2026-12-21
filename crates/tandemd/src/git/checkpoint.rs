//! Per-turn checkpoints (SPEC §8), ported from T3's capture
//! (`apps/server/src/vcs/GitVcsDriver.ts:1309-2195`, `checkpointing/CheckpointStore.ts`).
//!
//! A capture snapshots the work tree into a commit under
//! `refs/tandem/checkpoints/<thread>/<n>` without touching the user's index or HEAD:
//! - a scratch index (`GIT_INDEX_FILE` in the worktree's git dir) is seeded from a copy of the
//!   user's index reset to HEAD, so unchanged files keep their stat data and are not rehashed
//!   (the copy's mtime is set just below the original's to keep git's racy-clean check honest,
//!   as T3 does at `GitVcsDriver.ts:1540-1551`);
//! - `git add -A` stages the work tree into it, `write-tree` / `commit-tree` / `update-ref`
//!   publish it; the commit's first parent is HEAD so a turn diff can tell how HEAD moved, and
//!   its second parent is the turn's start snapshot when the tree changed between turns;
//! - the whole capture is time-boxed; past the deadline (or past the untracked-file cap) the
//!   checkpoint is recorded as `too_large` with a marker commit instead of retrying forever
//!   (T3 issue #26227);
//! - submodules get their own ref of the same name, since the superproject tree only records
//!   their HEAD (T3 `GitVcsDriver.ts:2160-2192`).
//!
//! The refs are the source of truth: `git.checkpoints` lists them, and the marker commits carry
//! the state as trailers, so nothing about checkpoints needs a store table.

use std::path::Path;
use std::time::{Duration, SystemTime};

use tandem_proto::{
    AccountId, CheckpointInfo, CheckpointState, FileDiff, HarnessRef, RunId, ThreadId,
};
use tokio::time::Instant;

use super::cmd::{Git, GitError, Overflow, split_nul};
use super::diff::{GITLINK_MODE, diff_trees, parse_raw};
use super::repo::Repo;

pub const REF_ROOT: &str = "refs/tandem/checkpoints";
const IDENTITY: [(&str, &str); 4] = [
    ("GIT_AUTHOR_NAME", "tandem"),
    ("GIT_AUTHOR_EMAIL", "tandem@localhost"),
    ("GIT_COMMITTER_NAME", "tandem"),
    ("GIT_COMMITTER_EMAIL", "tandem@localhost"),
];
/// Config for every command that runs on a scratch index (T3 `GitVcsDriver.ts:1317-1331`):
/// no fsmonitor, no split index whose shared files could expire under the user's index, and
/// no `ignorestat` that would hide later edits from `add -A`.
const INDEX_CONFIG: &[&str] = &[
    "-c",
    "core.fsmonitor=false",
    "-c",
    "core.splitIndex=false",
    "-c",
    "splitIndex.sharedIndexExpire=never",
    "-c",
    "core.ignorestat=false",
    "-c",
    "sparse.expectFilesOutsideOfPatterns=false",
    "-c",
    "advice.addEmbeddedRepo=false",
];

/// Capture limits.
#[derive(Debug, Clone, Copy)]
pub struct Limits {
    /// Whole-capture time box; past it the checkpoint is `too_large`.
    pub timeout: Duration,
    /// Untracked (not ignored) files a capture will add; more is `too_large`.
    pub max_untracked: usize,
}

impl Default for Limits {
    fn default() -> Self {
        Self {
            timeout: Duration::from_secs(15),
            max_untracked: 100_000,
        }
    }
}

pub fn ref_name(thread: ThreadId, ordinal: u32) -> String {
    format!("{REF_ROOT}/{thread}/{ordinal}")
}

fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(SystemTime::UNIX_EPOCH)
        .map_or(0, |d| d.as_millis() as u64)
}

#[derive(Debug, thiserror::Error)]
pub enum SnapshotError {
    #[error("workspace too large: {0}")]
    TooLarge(String),
    #[error(transparent)]
    Git(#[from] GitError),
}

impl SnapshotError {
    fn from_git(e: GitError, timeout: Duration) -> Self {
        if e.is_timeout() {
            Self::TooLarge(format!("capture took longer than {} s", timeout.as_secs()))
        } else {
            Self::Git(e)
        }
    }
}

/// A scratch index file, removed (with its lock) when dropped.
struct ScratchIndex {
    path: std::path::PathBuf,
}

/// Scratch indexes older than this are leftovers of a killed daemon.
const STALE_SCRATCH: Duration = Duration::from_secs(600);

/// Removes scratch indexes a killed daemon left behind (T3 #26227 stranded its temp dirs).
fn sweep_stale(git_dir: &Path) {
    let Ok(entries) = std::fs::read_dir(git_dir) else {
        return;
    };
    for e in entries.flatten() {
        if !e.file_name().to_string_lossy().starts_with("tandem-index-") {
            continue;
        }
        let old = e
            .metadata()
            .and_then(|m| m.modified())
            .ok()
            .and_then(|t| t.elapsed().ok())
            .is_some_and(|age| age > STALE_SCRATCH);
        if old {
            let _ = std::fs::remove_file(e.path());
        }
    }
}

impl ScratchIndex {
    fn new(repo: &Repo) -> Self {
        sweep_stale(&repo.git_dir);
        let id = tandem_proto::OpId::new().to_string().to_ascii_lowercase();
        Self {
            path: repo.git_dir.join(format!("tandem-index-{id}")),
        }
    }
}

impl Drop for ScratchIndex {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.path);
        let mut lock = self.path.clone().into_os_string();
        lock.push(".lock");
        let _ = std::fs::remove_file(lock);
    }
}

/// Copies the user's index so `read-tree` keeps its stat data, with the copy's mtime set one
/// second earlier: entries modified in the same second as the original index stay "racily
/// clean" and get rehashed instead of trusted.
fn seed_index(user: &Path, scratch: &Path) -> std::io::Result<bool> {
    let Ok(meta) = std::fs::metadata(user) else {
        return Ok(false);
    };
    let Ok(mtime) = meta.modified() else {
        return Ok(false);
    };
    std::fs::copy(user, scratch)?;
    let earlier = mtime
        .checked_sub(Duration::from_secs(1))
        .unwrap_or(SystemTime::UNIX_EPOCH);
    std::fs::OpenOptions::new()
        .write(true)
        .open(scratch)?
        .set_times(std::fs::FileTimes::new().set_modified(earlier))?;
    Ok(true)
}

/// Snapshots the work tree under the repo's directory into a tree object without touching the
/// user's index. `head` is the commit the scratch index starts from (`None` when unborn).
pub async fn snapshot(
    git: &Git,
    repo: &Repo,
    head: Option<&str>,
    limits: Limits,
    deadline: Instant,
) -> Result<String, SnapshotError> {
    let scratch = ScratchIndex::new(repo);
    let at = Some(deadline);
    let fail = |e| SnapshotError::from_git(e, limits.timeout);
    if let Some(head) = head {
        seed_index(&repo.index, &scratch.path).map_err(GitError::Io)?;
        git.cmd(&repo.cwd)
            .args(INDEX_CONFIG)
            .args(["read-tree", "--reset", head])
            .env("GIT_INDEX_FILE", &scratch.path)
            .deadline(at)
            .run()
            .await
            .map_err(fail)?;
    }
    // Count what `add -A` would add before adding it: hashing 170k stray files is what made
    // T3's capture never converge.
    let others = git
        .cmd(&repo.cwd)
        .args(INDEX_CONFIG)
        .args([
            "ls-files",
            "--others",
            "--exclude-standard",
            "-z",
            "--",
            ".",
        ])
        .env("GIT_INDEX_FILE", &scratch.path)
        .max_output(limits.max_untracked.saturating_mul(512), Overflow::Truncate)
        .deadline(at)
        .run()
        .await
        .map_err(fail)?;
    let count = others.stdout.iter().filter(|b| **b == 0).count();
    if others.truncated || count > limits.max_untracked {
        return Err(SnapshotError::TooLarge(format!(
            "more than {} untracked files",
            limits.max_untracked
        )));
    }
    git.cmd(&repo.cwd)
        .args(INDEX_CONFIG)
        .args(["add", "-A", "--", "."])
        .env("GIT_INDEX_FILE", &scratch.path)
        .deadline(at)
        .run()
        .await
        .map_err(fail)?;
    let tree = git
        .cmd(&repo.cwd)
        .args(INDEX_CONFIG)
        .arg("write-tree")
        .env("GIT_INDEX_FILE", &scratch.path)
        .deadline(at)
        .run()
        .await
        .map_err(fail)?
        .text();
    if tree.is_empty() {
        return Err(SnapshotError::Git(GitError::Invalid(
            "git write-tree returned no tree".into(),
        )));
    }
    Ok(tree)
}

/// One checkpoint as stored in its ref.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Record {
    pub info: CheckpointInfo,
    pub commit: String,
    pub tree: String,
    /// `[HEAD at capture, turn start snapshot?]`.
    pub parents: Vec<String>,
    /// The run reached the harness (`Tandem-Turn` absent or `yes`), so the conversation holds
    /// a turn for it; `git.revert` rolls back only those.
    pub turn: bool,
    /// Which conversation the checkpoint's turns belong to (empty for checkpoints written
    /// before turns were logged).
    pub log: TurnLog,
}

/// The harness turns that ran between the previous checkpoint and this one, so a revert can
/// tell the harness exactly which turns to drop (SPEC §8) and refuse when they ran somewhere
/// else (another harness, account or native session). Kept as trailers on the checkpoint
/// commit: `Tandem-Harness`, `Tandem-Account`, `Tandem-Session`, one `Tandem-Native-Turn` per
/// turn id, `Tandem-Untracked-Turns`, `Tandem-Mixed`.
#[derive(Debug, Clone, PartialEq, Eq, Default, serde::Serialize, serde::Deserialize)]
#[serde(default)]
pub struct TurnLog {
    pub harness: Option<HarnessRef>,
    pub account: Option<AccountId>,
    pub session: Option<String>,
    /// Native ids of the turns, oldest first.
    pub native_turns: Vec<String>,
    /// Turns the harness started without reporting an id.
    pub untracked: u32,
    /// Turns of more than one conversation landed here.
    pub mixed: bool,
}

impl TurnLog {
    /// Turns the conversation holds for this checkpoint.
    pub fn turns(&self) -> u32 {
        self.native_turns.len() as u32 + self.untracked
    }

    pub fn is_empty(&self) -> bool {
        self.turns() == 0
    }

    /// Records one turn of `harness`/`account`/`session`. A turn of another conversation marks
    /// the log mixed instead of replacing whose it is.
    pub fn record(
        &mut self,
        harness: &HarnessRef,
        account: Option<AccountId>,
        session: Option<&str>,
        native_turn: Option<&str>,
    ) {
        if self.is_empty() && self.harness.is_none() {
            self.harness = Some(harness.clone());
            self.account = account;
            self.session = session.map(str::to_owned);
        } else if self.harness.as_ref() != Some(harness)
            || self.account != account
            || (self.session.is_some() && session.is_some() && self.session.as_deref() != session)
        {
            self.mixed = true;
        } else if self.session.is_none() {
            self.session = session.map(str::to_owned);
        }
        match native_turn {
            Some(id) if !self.native_turns.iter().any(|t| t == id) => {
                self.native_turns.push(id.to_owned())
            }
            Some(_) => {}
            None => self.untracked += 1,
        }
    }

    /// Names the newest turn recorded without an id (a harness that learns a turn's id only
    /// as it ends, [`crate::harness::AdapterEvent::TurnIdentified`]).
    pub fn identify(&mut self, native_turn: &str) {
        if self.untracked == 0 || self.native_turns.iter().any(|t| t == native_turn) {
            return;
        }
        self.untracked -= 1;
        self.native_turns.push(native_turn.to_owned());
    }

    fn trailers(&self, m: &mut String) {
        fn line(v: &str) -> String {
            v.chars().filter(|c| !c.is_control()).take(200).collect()
        }
        if let Some(h) = &self.harness
            && let Ok(json) = serde_json::to_string(h)
        {
            m.push_str(&format!("Tandem-Harness: {json}\n"));
        }
        if let Some(a) = self.account {
            m.push_str(&format!("Tandem-Account: {a}\n"));
        }
        if let Some(s) = &self.session {
            m.push_str(&format!("Tandem-Session: {}\n", line(s)));
        }
        for t in &self.native_turns {
            m.push_str(&format!("Tandem-Native-Turn: {}\n", line(t)));
        }
        if self.untracked > 0 {
            m.push_str(&format!("Tandem-Untracked-Turns: {}\n", self.untracked));
        }
        if self.mixed {
            m.push_str("Tandem-Mixed: yes\n");
        }
    }

    fn parse(body: &str) -> Self {
        Self {
            harness: trailer(body, "Tandem-Harness").and_then(|v| serde_json::from_str(v).ok()),
            account: trailer(body, "Tandem-Account").and_then(|v| v.parse().ok()),
            session: trailer(body, "Tandem-Session").map(str::to_owned),
            native_turns: body
                .lines()
                .filter_map(|l| l.strip_prefix("Tandem-Native-Turn: "))
                .map(|v| v.trim().to_owned())
                .filter(|v| !v.is_empty())
                .collect(),
            untracked: trailer(body, "Tandem-Untracked-Turns")
                .and_then(|v| v.parse().ok())
                .unwrap_or(0),
            mixed: trailer(body, "Tandem-Mixed") == Some("yes"),
        }
    }
}

impl Record {
    pub fn head(&self) -> Option<&str> {
        self.parents.first().map(String::as_str)
    }

    /// The snapshot the turn started from, when it differs from the previous checkpoint.
    pub fn start(&self) -> Option<&str> {
        self.parents.get(1).map(String::as_str)
    }
}

#[allow(clippy::too_many_arguments)]
fn message(
    ref_name: &str,
    run_id: RunId,
    state: CheckpointState,
    files: u32,
    at: u64,
    turn: bool,
    log: &TurnLog,
    note: Option<&str>,
) -> String {
    let state = match state {
        CheckpointState::Captured => "captured",
        CheckpointState::TooLarge => "too_large",
        CheckpointState::Failed => "failed",
    };
    let mut m = format!(
        "tandem checkpoint {ref_name}\n\nTandem-Run: {run_id}\nTandem-State: {state}\nTandem-Files: {files}\nTandem-Captured-Ms: {at}\n"
    );
    if !turn {
        m.push_str("Tandem-Turn: no\n");
    }
    log.trailers(&mut m);
    if let Some(note) = note {
        let note: String = note.chars().filter(|c| *c != '\n').take(300).collect();
        m.push_str(&format!("Tandem-Note: {note}\n"));
    }
    m
}

fn trailer<'a>(body: &'a str, key: &str) -> Option<&'a str> {
    body.lines()
        .find_map(|l| l.strip_prefix(key)?.strip_prefix(": "))
        .map(str::trim)
}

/// Every checkpoint of `thread` in this repository, by ordinal.
pub async fn list(
    git: &Git,
    repo: &Repo,
    thread: ThreadId,
    deadline: Option<Instant>,
) -> Result<Vec<Record>, GitError> {
    list_at(git, &repo.cwd, thread, deadline).await
}

/// [`list`] from any directory inside the repository (git finds it), so it can run alongside
/// [`Repo::open`] instead of after it.
pub async fn list_at(
    git: &Git,
    cwd: &Path,
    thread: ThreadId,
    deadline: Option<Instant>,
) -> Result<Vec<Record>, GitError> {
    let prefix = format!("{REF_ROOT}/{thread}/");
    let out = git
        .cmd(cwd)
        .args([
            "for-each-ref",
            "--format=%(refname)%00%(objectname)%00%(tree)%00%(parent)%00%(contents)%1e",
            &prefix,
        ])
        .deadline(deadline)
        .run()
        .await?;
    let text = String::from_utf8_lossy(&out.stdout);
    let mut records = Vec::new();
    for rec in text.split('\u{1e}') {
        let rec = rec.trim_start_matches('\n');
        let f: Vec<&str> = rec.splitn(5, '\0').collect();
        let [refname, commit, tree, parents, body] = f[..] else {
            continue;
        };
        let Some(Ok(ordinal)) = refname.strip_prefix(&prefix).map(str::parse::<u32>) else {
            continue;
        };
        let state = match trailer(body, "Tandem-State") {
            Some("too_large") => CheckpointState::TooLarge,
            Some("failed") => CheckpointState::Failed,
            Some("captured") => CheckpointState::Captured,
            _ => continue,
        };
        let Some(run_id) = trailer(body, "Tandem-Run").and_then(|r| r.parse::<RunId>().ok()) else {
            continue;
        };
        records.push(Record {
            info: CheckpointInfo {
                run_id,
                ordinal,
                ref_name: refname.to_owned(),
                state,
                files_changed: trailer(body, "Tandem-Files")
                    .and_then(|v| v.parse().ok())
                    .unwrap_or(0),
                captured_ms: trailer(body, "Tandem-Captured-Ms")
                    .and_then(|v| v.parse().ok())
                    .unwrap_or(0),
            },
            commit: commit.to_owned(),
            tree: tree.to_owned(),
            parents: parents.split_whitespace().map(str::to_owned).collect(),
            turn: trailer(body, "Tandem-Turn") != Some("no"),
            log: TurnLog::parse(body),
        });
    }
    records.sort_by_key(|r| r.info.ordinal);
    Ok(records)
}

/// What a capture is asked to record.
#[derive(Debug, Clone)]
pub struct CaptureRequest {
    pub thread: ThreadId,
    pub run_id: RunId,
    pub ordinal: u32,
    /// The turn's start snapshot (second parent), from [`capture_start`].
    pub start: Option<String>,
    /// The commit the turn's changes are counted against (start snapshot or previous
    /// checkpoint).
    pub from: Option<String>,
    /// The run reached the harness (see [`Record::turn`]).
    pub turn: bool,
    /// The turns this checkpoint covers (see [`Record::log`]).
    pub log: TurnLog,
    /// Never replace an existing ref (a baseline must not clobber a turn's checkpoint).
    pub create_only: bool,
}

async fn commit_tree(
    git: &Git,
    repo: &Repo,
    tree: &str,
    parents: &[&str],
    msg: &str,
    deadline: Option<Instant>,
) -> Result<String, GitError> {
    let mut cmd = git
        .cmd(&repo.cwd)
        .args(["commit-tree", "--no-gpg-sign", tree]);
    for p in parents {
        cmd = cmd.args(["-p", p]);
    }
    for (k, v) in IDENTITY {
        cmd = cmd.env(k, v);
    }
    let oid = cmd.args(["-m", msg]).deadline(deadline).run().await?.text();
    if oid.is_empty() {
        return Err(GitError::Invalid(
            "git commit-tree returned no commit".into(),
        ));
    }
    Ok(oid)
}

async fn update_ref(
    git: &Git,
    repo: &Repo,
    name: &str,
    commit: &str,
    create_only: bool,
    deadline: Option<Instant>,
) -> Result<(), GitError> {
    let mut cmd = git
        .cmd(&repo.cwd)
        .args(["update-ref", "-m", "tandem checkpoint", name, commit]);
    if create_only {
        // An empty old value: fail instead of replacing a ref that exists.
        cmd = cmd.arg("");
    }
    cmd.deadline(deadline).run().await.map(|_| ())
}

/// Number of paths that differ between two commits (renames count once per side).
async fn changed_paths(
    git: &Git,
    repo: &Repo,
    from: &str,
    to: &str,
    deadline: Option<Instant>,
) -> Result<u32, GitError> {
    let out = git
        .cmd(&repo.cwd)
        .args([
            "diff-tree",
            "-r",
            "--no-renames",
            "--name-only",
            "-z",
            from,
            to,
        ])
        .deadline(deadline)
        .run()
        .await?;
    Ok(out.stdout.iter().filter(|b| **b == 0).count() as u32)
}

/// Captures checkpoint `req.ordinal` and returns what was recorded. Never fails: a capture that
/// cannot finish is recorded `too_large` or `failed` (with a marker ref when git still works),
/// so the turn's state is always explicit.
pub async fn capture(
    git: &Git,
    repo: &Repo,
    req: &CaptureRequest,
    limits: Limits,
) -> CheckpointInfo {
    let deadline = Instant::now() + limits.timeout;
    let name = ref_name(req.thread, req.ordinal);
    let at = now_ms();
    let mut info = CheckpointInfo {
        run_id: req.run_id,
        ordinal: req.ordinal,
        ref_name: name.clone(),
        state: CheckpointState::Captured,
        files_changed: 0,
        captured_ms: at,
    };
    let result: Result<(), SnapshotError> = async {
        let head = repo
            .head(git, Some(deadline))
            .await
            .map_err(|e| SnapshotError::from_git(e, limits.timeout))?;
        let tree = snapshot(git, repo, head.as_deref(), limits, deadline).await?;
        let files = match &req.from {
            Some(from) => changed_paths(
                git,
                repo,
                &format!("{from}^{{tree}}"),
                &tree,
                Some(deadline),
            )
            .await
            .unwrap_or(0),
            None => 0,
        };
        let mut parents: Vec<&str> = head.iter().map(String::as_str).collect();
        if let (Some(start), false) = (&req.start, head.is_none()) {
            parents.push(start);
        }
        let msg = message(
            &name,
            req.run_id,
            CheckpointState::Captured,
            files,
            at,
            req.turn,
            &req.log,
            None,
        );
        let commit = commit_tree(git, repo, &tree, &parents, &msg, Some(deadline))
            .await
            .map_err(|e| SnapshotError::from_git(e, limits.timeout))?;
        update_ref(git, repo, &name, &commit, req.create_only, Some(deadline))
            .await
            .map_err(|e| SnapshotError::from_git(e, limits.timeout))?;
        info.files_changed = files;
        Ok(())
    }
    .await;
    if let Err(e) = result {
        let (state, note) = match &e {
            SnapshotError::TooLarge(why) => (CheckpointState::TooLarge, why.clone()),
            SnapshotError::Git(g) => (CheckpointState::Failed, g.to_string()),
        };
        tracing::warn!(thread = %req.thread, ordinal = req.ordinal, error = %e, "checkpoint not captured");
        info.state = state;
        // The marker gets a short budget of its own: the capture's is spent.
        let marker = Instant::now() + Duration::from_secs(5);
        let marked = async {
            let head = repo.head(git, Some(marker)).await?;
            let tree = repo.empty_tree(git, Some(marker)).await?;
            let msg = message(
                &name,
                req.run_id,
                state,
                0,
                at,
                req.turn,
                &req.log,
                Some(&note),
            );
            let parents: Vec<&str> = head.iter().map(String::as_str).collect();
            let commit = commit_tree(git, repo, &tree, &parents, &msg, Some(marker)).await?;
            update_ref(git, repo, &name, &commit, req.create_only, Some(marker)).await
        }
        .await;
        if let Err(m) = marked {
            tracing::warn!(error = %m, "could not record the checkpoint marker");
        }
        return info;
    }
    capture_submodules(git, repo, req, limits, deadline).await;
    info
}

/// Captures `req` only when its ref does not exist yet (a thread's checkpoint 0). `None` when
/// the ref is already there, which is left as it was; `create_only` also guards the write.
pub async fn capture_baseline(
    git: &Git,
    repo: &Repo,
    req: &CaptureRequest,
    limits: Limits,
) -> Option<CheckpointInfo> {
    let name = ref_name(req.thread, req.ordinal);
    let deadline = Some(Instant::now() + limits.timeout);
    let exists = git
        .cmd(&repo.cwd)
        .args(["rev-parse", "-q", "--verify", &format!("{name}^{{commit}}")])
        .deadline(deadline)
        .allow_fail()
        .run()
        .await;
    match exists {
        Ok(o) if o.ok() => return None,
        Ok(_) => {}
        Err(e) => {
            tracing::warn!(error = %e, "could not check for an existing checkpoint");
            return None;
        }
    }
    let req = CaptureRequest {
        create_only: true,
        ..req.clone()
    };
    Some(capture(git, repo, &req, limits).await)
}

/// Gives every checked-out submodule its own ref of the same name. One that cannot be captured
/// loses the ref, so a restore leaves it alone instead of applying a stale one.
async fn capture_submodules(
    git: &Git,
    repo: &Repo,
    req: &CaptureRequest,
    limits: Limits,
    deadline: Instant,
) {
    let Ok(subs) = repo.submodules(git, Some(deadline)).await else {
        return;
    };
    let name = ref_name(req.thread, req.ordinal);
    for dir in subs {
        let ok = async {
            let sub = Repo::open(git, &dir, Some(deadline))
                .await
                .map_err(SnapshotError::Git)?
                .ok_or_else(|| SnapshotError::Git(GitError::Invalid("not a repository".into())))?;
            let head = sub.head(git, Some(deadline)).await?;
            let tree = snapshot(git, &sub, head.as_deref(), limits, deadline).await?;
            let msg = message(
                &name,
                req.run_id,
                CheckpointState::Captured,
                0,
                now_ms(),
                req.turn,
                &req.log,
                None,
            );
            let parents: Vec<&str> = head.iter().map(String::as_str).collect();
            let commit = commit_tree(git, &sub, &tree, &parents, &msg, Some(deadline)).await?;
            update_ref(git, &sub, &name, &commit, false, Some(deadline)).await?;
            Ok::<_, SnapshotError>(())
        }
        .await;
        if let Err(e) = ok {
            tracing::warn!(dir = %dir.display(), error = %e, "submodule checkpoint failed");
            let _ = git
                .cmd(&dir)
                .args(["update-ref", "-d", &name])
                .timeout(Duration::from_secs(5))
                .run()
                .await;
        }
    }
}

/// Snapshots the work tree before a turn. Returns a commit to use as the next checkpoint's
/// second parent, or `None` when the tree equals `previous` (nothing changed between turns)
/// or the snapshot did not finish in time (the turn diff then falls back to `previous`).
pub async fn capture_start(
    git: &Git,
    repo: &Repo,
    previous: Option<&Record>,
    limits: Limits,
) -> Option<String> {
    let deadline = Instant::now() + limits.timeout;
    let head = repo.head(git, Some(deadline)).await.ok()?;
    let tree = match snapshot(git, repo, head.as_deref(), limits, deadline).await {
        Ok(t) => t,
        Err(e) => {
            tracing::debug!(error = %e, "turn start snapshot skipped");
            return None;
        }
    };
    if previous.is_some_and(|p| p.tree == tree && p.info.state == CheckpointState::Captured) {
        return None;
    }
    let parents: Vec<&str> = head.iter().map(String::as_str).collect();
    commit_tree(
        git,
        repo,
        &tree,
        &parents,
        "tandem turn start",
        Some(deadline),
    )
    .await
    .ok()
}

/// Deletes the refs of checkpoints after `keep` (a revert makes them unreachable history),
/// in submodules too.
pub async fn delete_after(git: &Git, repo: &Repo, records: &[Record], keep: u32) {
    let doomed: Vec<&Record> = records.iter().filter(|r| r.info.ordinal > keep).collect();
    if doomed.is_empty() {
        return;
    }
    let deadline = Some(Instant::now() + Duration::from_secs(10));
    for dir in std::iter::once(repo.cwd.clone())
        .chain(repo.submodules(git, deadline).await.unwrap_or_default())
    {
        // Missing refs (a submodule that was never captured) make `delete` fail per line;
        // one-by-one keeps the others.
        for r in &doomed {
            let _ = git
                .cmd(&dir)
                .args(["update-ref", "-d", &r.info.ref_name])
                .deadline(deadline)
                .run()
                .await;
        }
    }
}

/// Paths a turn changed between `from` and `to`, leaving out files that only came in through
/// HEAD moving to commits that already existed on other branches or remotes (a `git pull`,
/// merge or checkout during the turn). Commits the turn made itself (only on the current
/// branch) still count. A simplified port of T3's `listAuthoredPaths`
/// (`GitVcsDriver.ts:2612`), which walks reflogs for the same question.
pub async fn authored_paths(
    git: &Git,
    repo: &Repo,
    from: &Record,
    to: &Record,
    from_commit: &str,
    deadline: Option<Instant>,
) -> Result<Option<Vec<String>>, GitError> {
    let (Some(start_head), Some(end_head)) = (from.head(), to.head()) else {
        return Ok(None);
    };
    if start_head == end_head {
        return Ok(None);
    }
    let changed = names(git, repo, &[from_commit, &to.commit], deadline).await?;
    // Commits HEAD gained, and which of them exist on some other ref.
    let gained = rev_list(git, repo, &[end_head, &format!("^{start_head}")], deadline).await?;
    if gained.is_empty() {
        return Ok(None);
    }
    let branch = repo.head_ref(git, deadline).await?;
    let mut not_args = vec![
        end_head.to_owned(),
        format!("^{start_head}"),
        "--not".into(),
    ];
    // `--exclude` patterns for `--branches` are written without `refs/heads/`.
    if let Some(b) = branch
        .as_deref()
        .and_then(|b| b.strip_prefix("refs/heads/"))
    {
        not_args.push(format!("--exclude={b}"));
    }
    not_args.extend(["--branches".into(), "--remotes".into()]);
    let own: std::collections::HashSet<String> = rev_list(
        git,
        repo,
        &not_args.iter().map(String::as_str).collect::<Vec<_>>(),
        deadline,
    )
    .await?
    .into_iter()
    .collect();
    let imported: Vec<&String> = gained.iter().filter(|c| !own.contains(*c)).collect();
    if imported.is_empty() {
        return Ok(None);
    }
    let mut import_paths = std::collections::HashSet::new();
    for c in &imported {
        for p in names(git, repo, &[&format!("{c}^"), c], deadline)
            .await
            .unwrap_or_default()
        {
            import_paths.insert(p);
        }
    }
    let mut own_paths = std::collections::HashSet::new();
    for c in &own {
        for p in names(git, repo, &[&format!("{c}^"), c], deadline)
            .await
            .unwrap_or_default()
        {
            own_paths.insert(p);
        }
    }
    // Uncommitted edits at either end are the turn's (or the user's) work, never imports.
    let dirty_start: std::collections::HashSet<String> =
        names(git, repo, &[start_head, from_commit], deadline)
            .await?
            .into_iter()
            .collect();
    let dirty_end: std::collections::HashSet<String> =
        names(git, repo, &[end_head, &to.commit], deadline)
            .await?
            .into_iter()
            .collect();
    Ok(Some(
        changed
            .into_iter()
            .filter(|p| {
                !import_paths.contains(p)
                    || own_paths.contains(p)
                    || dirty_start.contains(p)
                    || dirty_end.contains(p)
            })
            .collect(),
    ))
}

async fn names(
    git: &Git,
    repo: &Repo,
    revs: &[&str],
    deadline: Option<Instant>,
) -> Result<Vec<String>, GitError> {
    let out = git
        .cmd(&repo.cwd)
        .args([
            "-c",
            "diff.relative=false",
            "diff-tree",
            "-r",
            "--no-renames",
            "--name-only",
            "-z",
        ])
        .args(revs)
        .deadline(deadline)
        .run()
        .await?;
    Ok(split_nul(&out.stdout))
}

async fn rev_list(
    git: &Git,
    repo: &Repo,
    args: &[&str],
    deadline: Option<Instant>,
) -> Result<Vec<String>, GitError> {
    let out = git
        .cmd(&repo.cwd)
        .arg("rev-list")
        .args(args)
        .max_output(4 * 1024 * 1024, Overflow::Error)
        .deadline(deadline)
        .run()
        .await?;
    Ok(out.text().lines().map(str::to_owned).collect())
}

/// What a restore changed.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct RestoreReport {
    pub written: Vec<String>,
    pub deleted: Vec<String>,
}

#[derive(Debug, thiserror::Error)]
pub enum RestoreError {
    #[error("the work tree is too large to snapshot before restoring: {0}")]
    TooLarge(String),
    #[error(transparent)]
    Git(#[from] GitError),
}

/// Time a restore must have left after comparing before it starts changing files.
const MIN_WRITE_BUDGET: Duration = Duration::from_secs(2);

/// Restores the files under the repo's directory to `target` (a checkpoint commit): files the
/// checkpoint has are written from it, files it lacks are deleted. Ignored files, the user's
/// index and HEAD are left alone; T3 instead uses `git restore --staged` + `git clean` +
/// `git reset` (`GitVcsDriver.ts:2299`), which rewrites the user's index. Submodules are
/// restored from their own ref named `ref_name` when they have one.
pub async fn restore(
    git: &Git,
    repo: &Repo,
    target: &str,
    ref_name: &str,
    limits: Limits,
) -> Result<RestoreReport, RestoreError> {
    let deadline = Instant::now() + limits.timeout;
    let at = Some(deadline);
    let head = repo.head(git, at).await?;
    let current = snapshot(git, repo, head.as_deref(), limits, deadline)
        .await
        .map_err(|e| match e {
            SnapshotError::TooLarge(w) => RestoreError::TooLarge(w),
            SnapshotError::Git(g) => RestoreError::Git(g),
        })?;
    let target_tree = format!("{target}^{{tree}}");
    let out = git
        .cmd(&repo.cwd)
        .args([
            "-c",
            "diff.relative=false",
            "diff",
            "--raw",
            "-z",
            "--no-renames",
            "--no-ext-diff",
            &current,
            &target_tree,
            "--",
            ".",
        ])
        .deadline(at)
        .run()
        .await?;
    let mut report = RestoreReport::default();
    let mut write = Vec::new();
    let mut delete = Vec::new();
    for e in parse_raw(&out.stdout) {
        let gitlink = e.new_mode == GITLINK_MODE || e.old_mode == GITLINK_MODE;
        if gitlink {
            continue;
        }
        if e.status == 'D' {
            delete.push(e.path);
        } else {
            write.push(e.path);
        }
    }
    // Everything that cannot touch the work tree happens first, under the shared deadline:
    // the target's index is ready before any file changes.
    let scratch = ScratchIndex::new(repo);
    if !write.is_empty() {
        git.cmd(&repo.top)
            .args(INDEX_CONFIG)
            .args(["read-tree", &target_tree])
            .env("GIT_INDEX_FILE", &scratch.path)
            .deadline(at)
            .run()
            .await?;
    }
    if deadline.saturating_duration_since(Instant::now()) < MIN_WRITE_BUDGET {
        return Err(RestoreError::TooLarge(format!(
            "comparing the work tree used the {} s time box",
            limits.timeout.as_secs()
        )));
    }
    // From the first deletion on, stopping half way would leave the tree half reverted, so the
    // writes get a budget of their own.
    let writes_until = Some(Instant::now() + limits.timeout);
    for path in delete {
        let p = repo.top.join(&path);
        match std::fs::symlink_metadata(&p) {
            Ok(m) if m.is_dir() => {}
            Ok(_) => {
                std::fs::remove_file(&p).map_err(GitError::Io)?;
                remove_empty_parents(&repo.top, &p);
            }
            Err(_) => {}
        }
        report.deleted.push(path);
    }
    if !write.is_empty() {
        // A path that is a directory now and a file in the checkpoint: its files were deleted
        // above, so only the (now empty) directories are left in the way.
        for p in &write {
            let full = repo.top.join(p);
            if full.symlink_metadata().is_ok_and(|m| m.is_dir()) {
                let _ = std::fs::remove_dir_all(&full);
            }
        }
        let mut stdin = Vec::new();
        for p in &write {
            stdin.extend_from_slice(p.as_bytes());
            stdin.push(0);
        }
        git.cmd(&repo.top)
            .args(INDEX_CONFIG)
            .args(["checkout-index", "-f", "-z", "--stdin"])
            .env("GIT_INDEX_FILE", &scratch.path)
            .stdin(stdin)
            .deadline(writes_until)
            .run()
            .await?;
        report.written = write;
    }
    drop(scratch);
    // A submodule without this ref was not captured; restoring it to anything would lose edits.
    for dir in repo.submodules(git, writes_until).await.unwrap_or_default() {
        let Ok(Some(sub)) = Repo::open(git, &dir, writes_until).await else {
            continue;
        };
        let has = git
            .cmd(&dir)
            .args([
                "rev-parse",
                "-q",
                "--verify",
                &format!("{ref_name}^{{commit}}"),
            ])
            .deadline(writes_until)
            .allow_fail()
            .run()
            .await;
        // The top level is already restored: a submodule that cannot be read is skipped.
        let Ok(has) = has.inspect_err(
            |e| tracing::warn!(dir = %dir.display(), error = %e, "submodule check failed"),
        ) else {
            continue;
        };
        if !has.ok() {
            continue;
        }
        let commit = has.text();
        if let Err(e) = Box::pin(restore(git, &sub, &commit, ref_name, limits)).await {
            tracing::warn!(dir = %dir.display(), error = %e, "submodule restore failed");
        }
    }
    Ok(report)
}

fn remove_empty_parents(top: &Path, file: &Path) {
    let mut dir = file.parent();
    while let Some(d) = dir {
        if d == top || !d.starts_with(top) {
            break;
        }
        if std::fs::remove_dir(d).is_err() {
            break;
        }
        dir = d.parent();
    }
}

/// The diff of one turn: from its start snapshot (or the previous checkpoint) to its
/// checkpoint, limited to the paths the turn authored.
pub async fn turn_diff(
    git: &Git,
    repo: &Repo,
    records: &[Record],
    to: &Record,
    deadline: Option<Instant>,
) -> Result<(Vec<FileDiff>, bool), TurnDiffError> {
    if to.info.state != CheckpointState::Captured {
        return Err(TurnDiffError::NotCaptured(to.info.state));
    }
    let previous = records
        .iter()
        .rev()
        .find(|r| r.info.ordinal < to.info.ordinal);
    let (from_record, from_commit) = match (to.start(), previous) {
        (Some(start), _) => {
            // The start snapshot's own parent is HEAD at the turn start.
            let head = git
                .cmd(&repo.cwd)
                .args(["rev-parse", "-q", "--verify", &format!("{start}^1")])
                .deadline(deadline)
                .allow_fail()
                .run()
                .await?;
            let synthetic = Record {
                info: to.info.clone(),
                commit: start.to_owned(),
                tree: String::new(),
                parents: if head.ok() {
                    vec![head.text()]
                } else {
                    Vec::new()
                },
                turn: to.turn,
                log: to.log.clone(),
            };
            (synthetic, start.to_owned())
        }
        (None, Some(p)) if p.info.state == CheckpointState::Captured => {
            (p.clone(), p.commit.clone())
        }
        (None, Some(p)) => return Err(TurnDiffError::NotCaptured(p.info.state)),
        (None, None) => return Err(TurnDiffError::NoBase),
    };
    let authored = authored_paths(git, repo, &from_record, to, &from_commit, deadline).await?;
    Ok(diff_trees(
        git,
        &repo.cwd,
        &format!("{from_commit}^{{tree}}"),
        &format!("{}^{{tree}}", to.commit),
        authored.as_deref(),
        deadline,
    )
    .await?)
}

#[derive(Debug, thiserror::Error)]
pub enum TurnDiffError {
    #[error("the checkpoint was not captured ({0:?})")]
    NotCaptured(CheckpointState),
    #[error("no earlier checkpoint to compare with")]
    NoBase,
    #[error(transparent)]
    Git(#[from] GitError),
}
