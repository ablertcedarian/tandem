//! Checkpoints, diffs, restore and worktrees on real temporary repositories.

use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::Duration;

use tandem_proto::{CheckpointState, DiffLineKind, FileStatus, RunId, ThreadId};

use super::checkpoint::{self, CaptureRequest, Limits, Record};
use super::*;

fn git_sync(dir: &Path, args: &[&str]) -> String {
    let out = Command::new("git")
        .args([
            "-c",
            "user.name=test",
            "-c",
            "user.email=test@example.com",
            "-c",
            "commit.gpgsign=false",
            "-c",
            "protocol.file.allow=always",
            "-c",
            "init.defaultBranch=main",
        ])
        .args(args)
        .env("GIT_OPTIONAL_LOCKS", "0")
        .current_dir(dir)
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "git {args:?} failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8_lossy(&out.stdout).trim().to_owned()
}

fn write(dir: &Path, rel: &str, body: impl AsRef<[u8]>) {
    let p = dir.join(rel);
    fs::create_dir_all(p.parent().unwrap()).unwrap();
    fs::write(p, body).unwrap();
}

fn read(dir: &Path, rel: &str) -> String {
    fs::read_to_string(dir.join(rel)).unwrap()
}

/// A repository with one commit holding `a.txt`, `c.txt` and a `.gitignore` for `*.log`.
fn repo() -> (tempfile::TempDir, PathBuf) {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path().join("proj");
    fs::create_dir(&dir).unwrap();
    git_sync(&dir, &["init", "-q"]);
    write(&dir, "a.txt", "one\ntwo\nthree\n");
    write(&dir, "c.txt", "gone soon\n");
    write(&dir, ".gitignore", "*.log\n");
    git_sync(&dir, &["add", "-A"]);
    git_sync(&dir, &["commit", "-q", "-m", "init"]);
    (tmp, dir)
}

fn service() -> GitService {
    GitService::new(GitConfig::default())
}

async fn open(svc: &GitService, dir: &Path) -> Repo {
    svc.repo(dir).await.expect("a repository")
}

async fn capture(
    svc: &GitService,
    repo: &Repo,
    thread: ThreadId,
    run: RunId,
    ordinal: u32,
    start: Option<String>,
) -> tandem_proto::CheckpointInfo {
    let records = svc.records(repo, thread).await.unwrap();
    let from = start
        .clone()
        .or_else(|| records.last().map(|r| r.commit.clone()));
    checkpoint::capture(
        svc.git(),
        repo,
        &CaptureRequest {
            thread,
            run_id: run,
            ordinal,
            start,
            from,
            turn: true,
            create_only: false,
            log: Default::default(),
        },
        Limits::default(),
    )
    .await
}

async fn record(svc: &GitService, repo: &Repo, thread: ThreadId, ordinal: u32) -> Record {
    svc.records(repo, thread)
        .await
        .unwrap()
        .into_iter()
        .find(|r| r.info.ordinal == ordinal)
        .unwrap()
}

fn paths(d: &tandem_proto::Diff) -> Vec<&str> {
    d.files.iter().map(|f| f.path.as_str()).collect()
}

#[tokio::test]
async fn capture_never_touches_the_users_index_or_head() {
    let (_tmp, dir) = repo();
    // Staged and unstaged work the capture must leave exactly as it is.
    write(&dir, "staged.txt", "staged\n");
    git_sync(&dir, &["add", "staged.txt"]);
    write(&dir, "a.txt", "one\nTWO\nthree\n");
    // Status refreshes the index's stat data, so it runs before the index is read.
    let status_before = git_sync(&dir, &["status", "--porcelain"]);
    let index_before = fs::read(dir.join(".git/index")).unwrap();
    let head_before = git_sync(&dir, &["rev-parse", "HEAD"]);

    let svc = service();
    let r = open(&svc, &dir).await;
    let t = ThreadId::new();
    let info = capture(&svc, &r, t, RunId::new(), 0, None).await;
    assert_eq!(info.state, CheckpointState::Captured);
    assert_eq!(info.ref_name, format!("refs/tandem/checkpoints/{t}/0"));

    assert_eq!(fs::read(dir.join(".git/index")).unwrap(), index_before);
    assert_eq!(git_sync(&dir, &["status", "--porcelain"]), status_before);
    assert_eq!(git_sync(&dir, &["rev-parse", "HEAD"]), head_before);
    // The snapshot holds the work tree (unstaged edit and staged file), not the index.
    let rec = record(&svc, &r, t, 0).await;
    assert_eq!(
        git_sync(&dir, &["show", &format!("{}:a.txt", rec.commit)]),
        "one\nTWO\nthree"
    );
    assert_eq!(
        rec.head(),
        Some(head_before.as_str()),
        "HEAD is the first parent"
    );
    let leftovers: Vec<_> = fs::read_dir(dir.join(".git"))
        .unwrap()
        .filter_map(Result::ok)
        .filter(|e| e.file_name().to_string_lossy().starts_with("tandem-index"))
        .collect();
    assert!(leftovers.is_empty(), "scratch index removed");
}

#[tokio::test]
async fn stale_scratch_indexes_are_swept() {
    let (_tmp, dir) = repo();
    let stale = dir.join(".git/tandem-index-left-by-a-crash");
    fs::write(&stale, "x").unwrap();
    let old = std::time::SystemTime::now() - Duration::from_secs(3600);
    fs::File::options()
        .write(true)
        .open(&stale)
        .unwrap()
        .set_times(fs::FileTimes::new().set_modified(old))
        .unwrap();
    let svc = service();
    let r = open(&svc, &dir).await;
    capture(&svc, &r, ThreadId::new(), RunId::new(), 0, None).await;
    assert!(!stale.exists());
}

#[tokio::test]
async fn turn_diff_lists_added_modified_and_deleted_files_with_hunks() {
    let (_tmp, dir) = repo();
    let svc = service();
    let r = open(&svc, &dir).await;
    let t = ThreadId::new();
    let run = RunId::new();
    capture(&svc, &r, t, run, 0, None).await;
    write(&dir, "a.txt", "one\n2\nthree\nfour\n");
    write(&dir, "b/new.txt", "fresh\n");
    fs::remove_file(dir.join("c.txt")).unwrap();
    write(&dir, "noise.log", "ignored\n");
    let info = capture(&svc, &r, t, run, 1, None).await;
    assert_eq!(info.state, CheckpointState::Captured);
    assert_eq!(info.files_changed, 3);

    let d = svc
        .diff(
            &dir,
            t,
            tandem_proto::DiffTarget::Turn { run_id: run },
            None,
        )
        .await
        .unwrap();
    assert!(!d.truncated);
    assert_eq!(paths(&d), ["a.txt", "b/new.txt", "c.txt"]);
    let a = &d.files[0];
    assert_eq!(a.status, FileStatus::Modified);
    assert_eq!((a.additions, a.deletions), (2, 1));
    let kinds: Vec<_> = a.hunks[0]
        .lines
        .iter()
        .map(|l| (l.kind, l.text.as_str()))
        .collect();
    assert_eq!(
        kinds,
        [
            (DiffLineKind::Context, "one"),
            (DiffLineKind::Remove, "two"),
            (DiffLineKind::Add, "2"),
            (DiffLineKind::Context, "three"),
            (DiffLineKind::Add, "four"),
        ]
    );
    assert_eq!(d.files[1].status, FileStatus::Added);
    assert_eq!(d.files[2].status, FileStatus::Deleted);
}

#[tokio::test]
async fn turn_diff_leaves_out_edits_made_between_turns() {
    let (_tmp, dir) = repo();
    let svc = service();
    let r = open(&svc, &dir).await;
    let t = ThreadId::new();
    let (run1, run2) = (RunId::new(), RunId::new());
    capture(&svc, &r, t, run1, 0, None).await;
    write(&dir, "a.txt", "turn one\n");
    capture(&svc, &r, t, run1, 1, None).await;
    // The user edits between turns; turn 2 starts from that state.
    write(&dir, "user.txt", "mine\n");
    let prev = record(&svc, &r, t, 1).await;
    let start = checkpoint::capture_start(svc.git(), &r, Some(&prev), Limits::default()).await;
    assert!(start.is_some(), "the tree changed since checkpoint 1");
    write(&dir, "agent.txt", "turn two\n");
    capture(&svc, &r, t, run2, 2, start).await;

    let d = svc
        .diff(
            &dir,
            t,
            tandem_proto::DiffTarget::Turn { run_id: run2 },
            None,
        )
        .await
        .unwrap();
    assert_eq!(paths(&d), ["agent.txt"]);
    // Nothing changed between turns: no start snapshot is needed.
    let prev = record(&svc, &r, t, 2).await;
    assert_eq!(
        checkpoint::capture_start(svc.git(), &r, Some(&prev), Limits::default()).await,
        None
    );
}

#[tokio::test]
async fn binary_files_and_renames() {
    let (_tmp, dir) = repo();
    let body: String = (0..40).map(|i| format!("line {i}\n")).collect();
    write(&dir, "docs/long.txt", &body);
    write(&dir, "img.bin", [0u8, 1, 2, 3, 0, 255, 0, 7]);
    git_sync(&dir, &["add", "-A"]);
    git_sync(&dir, &["commit", "-q", "-m", "more"]);
    let svc = service();
    let r = open(&svc, &dir).await;
    let t = ThreadId::new();
    let run = RunId::new();
    capture(&svc, &r, t, run, 0, None).await;
    fs::rename(dir.join("docs/long.txt"), dir.join("docs/renamed.txt")).unwrap();
    write(&dir, "img.bin", [9u8, 0, 0, 0, 1, 2, 0, 0, 3]);
    capture(&svc, &r, t, run, 1, None).await;

    let d = svc
        .diff(
            &dir,
            t,
            tandem_proto::DiffTarget::Turn { run_id: run },
            None,
        )
        .await
        .unwrap();
    assert_eq!(paths(&d), ["docs/renamed.txt", "img.bin"]);
    let ren = &d.files[0];
    assert_eq!(ren.status, FileStatus::Renamed);
    assert_eq!(ren.old_path.as_deref(), Some("docs/long.txt"));
    assert!(ren.hunks.is_empty());
    let bin = &d.files[1];
    assert!(bin.binary);
    assert!(bin.hunks.is_empty());
}

#[tokio::test]
async fn a_capture_past_its_time_box_is_recorded_too_large() {
    let (_tmp, dir) = repo();
    for i in 0..3000 {
        write(
            &dir,
            &format!("big/{}/{i}.txt", i % 30),
            format!("file {i}\n"),
        );
    }
    let svc = service();
    let r = open(&svc, &dir).await;
    let t = ThreadId::new();
    let run = RunId::new();
    let req = CaptureRequest {
        thread: t,
        run_id: run,
        ordinal: 1,
        start: None,
        from: None,
        turn: true,
        create_only: false,
        log: Default::default(),
    };
    let started = std::time::Instant::now();
    let info = checkpoint::capture(
        svc.git(),
        &r,
        &req,
        Limits {
            timeout: Duration::from_millis(5),
            max_untracked: 1_000_000,
        },
    )
    .await;
    assert_eq!(info.state, CheckpointState::TooLarge);
    assert!(started.elapsed() < Duration::from_secs(8), "the box held");
    // The explicit state survives in the ref.
    let rec = record(&svc, &r, t, 1).await;
    assert_eq!(rec.info.state, CheckpointState::TooLarge);
    assert_eq!(rec.info.run_id, run);
    let d = svc
        .diff(
            &dir,
            t,
            tandem_proto::DiffTarget::Turn { run_id: run },
            None,
        )
        .await
        .unwrap_err();
    assert_eq!(d.code, tandem_proto::ErrorCode::Conflict);

    // The untracked-file cap trips before any hashing.
    let info = checkpoint::capture(
        svc.git(),
        &r,
        &CaptureRequest { ordinal: 2, ..req },
        Limits {
            timeout: Duration::from_secs(30),
            max_untracked: 100,
        },
    )
    .await;
    assert_eq!(info.state, CheckpointState::TooLarge);
    let leftovers: Vec<_> = fs::read_dir(dir.join(".git"))
        .unwrap()
        .filter_map(Result::ok)
        .filter(|e| e.file_name().to_string_lossy().starts_with("tandem-index"))
        .collect();
    assert!(
        leftovers.is_empty(),
        "killed captures leave no scratch index"
    );
}

#[tokio::test]
async fn restore_brings_back_the_checkpoint_and_keeps_the_index() {
    let (_tmp, dir) = repo();
    write(&dir, "staged.txt", "staged\n");
    git_sync(&dir, &["add", "staged.txt"]);
    let svc = service();
    let r = open(&svc, &dir).await;
    let t = ThreadId::new();
    let run = RunId::new();
    capture(&svc, &r, t, run, 0, None).await;

    write(&dir, "a.txt", "rewritten\n");
    fs::remove_file(dir.join("c.txt")).unwrap();
    write(&dir, "deep/nested/new.txt", "new\n");
    write(&dir, "keep.log", "ignored stays\n");
    let index_before = fs::read(dir.join(".git/index")).unwrap();

    let rec = record(&svc, &r, t, 0).await;
    let report = checkpoint::restore(
        svc.git(),
        &r,
        &rec.commit,
        &rec.info.ref_name,
        Limits::default(),
    )
    .await
    .unwrap();
    assert_eq!(read(&dir, "a.txt"), "one\ntwo\nthree\n");
    assert_eq!(read(&dir, "c.txt"), "gone soon\n");
    assert!(
        !dir.join("deep").exists(),
        "new files and their empty dirs are removed"
    );
    assert_eq!(read(&dir, "keep.log"), "ignored stays\n");
    assert_eq!(read(&dir, "staged.txt"), "staged\n");
    assert_eq!(report.deleted, ["deep/nested/new.txt"]);
    let mut written = report.written.clone();
    written.sort();
    assert_eq!(written, ["a.txt", "c.txt"]);
    assert_eq!(fs::read(dir.join(".git/index")).unwrap(), index_before);
    // A file replaced by a directory and back.
    fs::remove_file(dir.join("a.txt")).unwrap();
    write(&dir, "a.txt/inner", "x");
    checkpoint::restore(
        svc.git(),
        &r,
        &rec.commit,
        &rec.info.ref_name,
        Limits::default(),
    )
    .await
    .unwrap();
    assert_eq!(read(&dir, "a.txt"), "one\ntwo\nthree\n");
}

#[tokio::test]
async fn submodules_get_their_own_checkpoint() {
    let tmp = tempfile::tempdir().unwrap();
    let lib = tmp.path().join("lib");
    fs::create_dir(&lib).unwrap();
    git_sync(&lib, &["init", "-q"]);
    write(&lib, "lib.txt", "v1\n");
    git_sync(&lib, &["add", "-A"]);
    git_sync(&lib, &["commit", "-q", "-m", "lib"]);
    let (_tmp2, dir) = repo();
    git_sync(
        &dir,
        &[
            "submodule",
            "add",
            "-q",
            lib.to_str().unwrap(),
            "vendor/lib",
        ],
    );
    git_sync(&dir, &["commit", "-q", "-m", "sub"]);

    let svc = service();
    let r = open(&svc, &dir).await;
    let t = ThreadId::new();
    let run = RunId::new();
    capture(&svc, &r, t, run, 0, None).await;
    let sub = dir.join("vendor/lib");
    let sub_ref = git_sync(
        &sub,
        &["rev-parse", &format!("refs/tandem/checkpoints/{t}/0")],
    );
    assert!(
        !sub_ref.is_empty(),
        "the submodule has a ref of the same name"
    );

    write(&sub, "lib.txt", "edited inside the submodule\n");
    write(&sub, "extra.txt", "new\n");
    write(&dir, "a.txt", "top edit\n");
    capture(&svc, &r, t, run, 1, None).await;
    let d = svc
        .diff(
            &dir,
            t,
            tandem_proto::DiffTarget::Turn { run_id: run },
            None,
        )
        .await
        .unwrap();
    assert_eq!(
        paths(&d),
        ["a.txt"],
        "a dirty submodule at the same commit is no change"
    );

    let rec = record(&svc, &r, t, 0).await;
    checkpoint::restore(
        svc.git(),
        &r,
        &rec.commit,
        &rec.info.ref_name,
        Limits::default(),
    )
    .await
    .unwrap();
    assert_eq!(read(&dir, "a.txt"), "one\ntwo\nthree\n");
    assert_eq!(read(&sub, "lib.txt"), "v1\n");
    assert!(!sub.join("extra.txt").exists());
}

#[tokio::test]
async fn worktrees_branch_off_and_checkpoint_independently() {
    let (tmp, dir) = repo();
    let svc = service();
    let t = ThreadId::new();
    let root = tmp.path().join("worktrees");
    let info = worktree::create(
        svc.git(),
        worktree::CreateRequest {
            project: &dir,
            thread: t,
            title: "Fix parser",
            prefix: "tandem/",
            branch: None,
            base: None,
            root: &root,
        },
    )
    .await
    .unwrap();
    assert!(info.branch.starts_with("tandem/fix-parser-"));
    assert_eq!(info.base_branch.as_deref(), Some("main"));
    let wt = PathBuf::from(&info.path);
    assert!(wt.starts_with(&root));
    assert_eq!(read(&wt, "a.txt"), "one\ntwo\nthree\n");
    assert_eq!(
        git_sync(&dir, &["rev-parse", "--abbrev-ref", "HEAD"]),
        "main",
        "the project checkout stays on its branch"
    );

    // A second thread with the same title gets its own branch and directory.
    let other = worktree::create(
        svc.git(),
        worktree::CreateRequest {
            project: &dir,
            thread: t,
            title: "Fix parser",
            prefix: "tandem/",
            branch: None,
            base: None,
            root: &root,
        },
    )
    .await
    .unwrap();
    assert_ne!(other.branch, info.branch);
    assert_ne!(other.path, info.path);

    let r = open(&svc, &wt).await;
    assert_ne!(
        r.git_dir, r.common_dir,
        "a linked worktree has its own git dir"
    );
    let run = RunId::new();
    capture(&svc, &r, t, run, 0, None).await;
    write(&wt, "a.txt", "worktree edit\n");
    capture(&svc, &r, t, run, 1, None).await;
    let d = svc
        .diff(&wt, t, tandem_proto::DiffTarget::Turn { run_id: run }, None)
        .await
        .unwrap();
    assert_eq!(paths(&d), ["a.txt"]);
    assert_eq!(
        read(&dir, "a.txt"),
        "one\ntwo\nthree\n",
        "the main checkout is untouched"
    );
    // Branch diff against the base: the worktree's uncommitted edit counts.
    let b = svc
        .diff(
            &wt,
            t,
            tandem_proto::DiffTarget::Branch { base: None },
            info.base_branch.as_deref(),
        )
        .await
        .unwrap();
    assert_eq!(paths(&b), ["a.txt"]);
    let rec = record(&svc, &r, t, 0).await;
    checkpoint::restore(
        svc.git(),
        &r,
        &rec.commit,
        &rec.info.ref_name,
        Limits::default(),
    )
    .await
    .unwrap();
    assert_eq!(read(&wt, "a.txt"), "one\ntwo\nthree\n");

    // Explicit, invalid and existing branch names.
    let bad = worktree::create(
        svc.git(),
        worktree::CreateRequest {
            project: &dir,
            thread: t,
            title: "x",
            prefix: "tandem/",
            branch: Some("no..dots"),
            base: None,
            root: &root,
        },
    )
    .await;
    assert!(matches!(bad, Err(worktree::WorktreeError::BadBranch(_))));
    git_sync(&dir, &["branch", "existing"]);
    let existing = worktree::create(
        svc.git(),
        worktree::CreateRequest {
            project: &dir,
            thread: t,
            title: "x",
            prefix: "tandem/",
            branch: Some("existing"),
            base: None,
            root: &root,
        },
    )
    .await
    .unwrap();
    assert_eq!(existing.branch, "existing");
}

#[tokio::test]
async fn uncommitted_diff_includes_untracked_files() {
    let (_tmp, dir) = repo();
    write(&dir, "a.txt", "one\ntwo\nthree\nmore\n");
    write(&dir, "new.txt", "hi\n");
    write(&dir, "x.log", "ignored\n");
    let svc = service();
    let d = svc
        .diff(
            &dir,
            ThreadId::new(),
            tandem_proto::DiffTarget::Uncommitted,
            None,
        )
        .await
        .unwrap();
    assert_eq!(paths(&d), ["a.txt", "new.txt"]);
    assert_eq!(d.files[0].additions, 1);
    let not_repo = tempfile::tempdir().unwrap();
    let e = svc
        .diff(
            not_repo.path(),
            ThreadId::new(),
            tandem_proto::DiffTarget::Uncommitted,
            None,
        )
        .await
        .unwrap_err();
    assert_eq!(e.code, tandem_proto::ErrorCode::Unsupported);
}

#[tokio::test]
async fn turn_diff_skips_files_pulled_in_by_head_moving() {
    let (_tmp, dir) = repo();
    // Work that exists on another branch before the turn.
    git_sync(&dir, &["checkout", "-q", "-b", "feature"]);
    write(&dir, "feature.txt", "from feature\n");
    git_sync(&dir, &["add", "-A"]);
    git_sync(&dir, &["commit", "-q", "-m", "feature"]);
    git_sync(&dir, &["checkout", "-q", "main"]);

    let svc = service();
    let r = open(&svc, &dir).await;
    let t = ThreadId::new();
    let run = RunId::new();
    capture(&svc, &r, t, run, 0, None).await;
    // During the turn: the agent merges `feature` (fast-forward), edits a file, and commits
    // a file of its own.
    git_sync(&dir, &["merge", "-q", "--ff-only", "feature"]);
    write(&dir, "a.txt", "agent edit\n");
    write(&dir, "own.txt", "agent commit\n");
    git_sync(&dir, &["add", "own.txt"]);
    git_sync(&dir, &["commit", "-q", "-m", "own"]);
    capture(&svc, &r, t, run, 1, None).await;

    let d = svc
        .diff(
            &dir,
            t,
            tandem_proto::DiffTarget::Turn { run_id: run },
            None,
        )
        .await
        .unwrap();
    assert_eq!(paths(&d), ["a.txt", "own.txt"]);
}

#[tokio::test]
async fn setup_scripts_run_in_the_worktree_and_report() {
    let tmp = tempfile::tempdir().unwrap();
    let svc = Arc::new(service());
    let t = ThreadId::new();
    svc.start_setup(
        t,
        "echo ready > setup.out; echo done; echo $TANDEM_THREAD_ID".into(),
        tmp.path().to_owned(),
        tmp.path().to_owned(),
    );
    let r = svc.wait_setup(t).await.unwrap();
    assert!(r.ok, "{r:?}");
    assert!(r.tail.contains("done"));
    assert!(r.tail.contains(&t.to_string()));
    assert_eq!(read(tmp.path(), "setup.out"), "ready\n");
    assert_eq!(svc.wait_setup(t).await, None, "reported once");

    let failing = ThreadId::new();
    svc.start_setup(
        failing,
        "echo boom >&2; exit 3".into(),
        tmp.path().into(),
        tmp.path().into(),
    );
    let r = svc.wait_setup(failing).await.unwrap();
    assert_eq!((r.ok, r.code), (false, Some(3)));
    assert!(r.tail.contains("boom"));

    let never = tokio::sync::Notify::new();
    let slow = worktree::run_setup(
        "sleep 30",
        tmp.path(),
        tmp.path(),
        t,
        Duration::from_millis(100),
        &never,
    )
    .await;
    assert!(slow.timed_out && !slow.ok);

    // A job left in the background keeps the pipes open; the result follows `sh`, not them.
    let started = std::time::Instant::now();
    let bg = worktree::run_setup(
        "echo up; sleep 30 & echo started",
        tmp.path(),
        tmp.path(),
        t,
        Duration::from_secs(20),
        &never,
    )
    .await;
    assert!(bg.ok, "{bg:?}");
    assert!(bg.tail.contains("up") && bg.tail.contains("started"));
    assert!(started.elapsed() < Duration::from_secs(5));
}

#[tokio::test]
async fn a_running_setup_script_can_be_cancelled() {
    let tmp = tempfile::tempdir().unwrap();
    let svc = Arc::new(service());
    let t = ThreadId::new();
    assert!(!svc.cancel_setup(t), "nothing to cancel");
    svc.start_setup(
        t,
        "echo begin; sleep 30".into(),
        tmp.path().to_owned(),
        tmp.path().to_owned(),
    );
    tokio::time::sleep(Duration::from_millis(200)).await;
    let started = std::time::Instant::now();
    assert!(svc.cancel_setup(t));
    let r = svc.wait_setup(t).await.unwrap();
    assert!(!r.ok && !r.timed_out, "{r:?}");
    assert!(started.elapsed() < Duration::from_secs(5));
}

#[tokio::test]
async fn turn_trailers_survive_and_a_baseline_never_replaces_a_checkpoint() {
    let (_tmp, dir) = repo();
    let svc = service();
    let repo = open(&svc, &dir).await;
    let t = ThreadId::new();
    let first = RunId::new();
    capture(&svc, &repo, t, first, 0, None).await;
    let skipped = RunId::new();
    let info = checkpoint::capture(
        svc.git(),
        &repo,
        &CaptureRequest {
            thread: t,
            run_id: skipped,
            ordinal: 1,
            start: None,
            from: None,
            turn: false,
            create_only: false,
            log: Default::default(),
        },
        Limits::default(),
    )
    .await;
    assert_eq!(info.state, CheckpointState::Captured);
    assert!(record(&svc, &repo, t, 0).await.turn);
    assert!(!record(&svc, &repo, t, 1).await.turn);
    assert_eq!(
        record(&svc, &repo, t, 1).await.log,
        checkpoint::TurnLog::default()
    );

    // The conversation a checkpoint's turns belong to is kept with it.
    let harness = tandem_proto::HarnessRef {
        kind: tandem_proto::HarnessKind::Codex,
        agent: None,
    };
    let mut log = checkpoint::TurnLog::default();
    log.record(&harness, None, Some("thread-a"), Some("turn-1"));
    log.record(&harness, None, Some("thread-a"), Some("turn-2"));
    log.record(&harness, None, Some("thread-a"), None);
    checkpoint::capture(
        svc.git(),
        &repo,
        &CaptureRequest {
            thread: t,
            run_id: RunId::new(),
            ordinal: 2,
            start: None,
            from: None,
            turn: true,
            create_only: false,
            log: log.clone(),
        },
        Limits::default(),
    )
    .await;
    let got = record(&svc, &repo, t, 2).await.log;
    assert_eq!(got, log);
    assert_eq!(got.native_turns, ["turn-1", "turn-2"]);
    assert_eq!(got.turns(), 3);
    assert!(!got.mixed);
    let mut other = log.clone();
    other.record(&harness, None, Some("thread-b"), Some("turn-9"));
    assert!(other.mixed, "a second conversation marks the log mixed");

    write(&dir, "a.txt", "changed");
    let req = CaptureRequest {
        thread: t,
        run_id: RunId::new(),
        ordinal: 0,
        start: None,
        from: None,
        turn: true,
        create_only: false,
        log: Default::default(),
    };
    assert_eq!(
        checkpoint::capture_baseline(svc.git(), &repo, &req, Limits::default()).await,
        None,
        "checkpoint 0 exists"
    );
    assert_eq!(record(&svc, &repo, t, 0).await.info.run_id, first);
    let fresh = ThreadId::new();
    let made = checkpoint::capture_baseline(
        svc.git(),
        &repo,
        &CaptureRequest {
            thread: fresh,
            ..req
        },
        Limits::default(),
    )
    .await
    .unwrap();
    assert_eq!(made.state, CheckpointState::Captured);
}

#[test]
fn the_guard_sees_busy_threads_in_the_same_checkout() {
    use tandem_proto::{Selection, Seq, ThreadStatus, ThreadSummary};
    let summary = |title: &str, status: ThreadStatus| ThreadSummary {
        thread_id: ThreadId::new(),
        project_id: None,
        title: title.into(),
        status,
        selection: Selection {
            harness: tandem_proto::HarnessRef {
                kind: tandem_proto::HarnessKind::Claude,
                agent: None,
            },
            account_id: None,
            model: None,
            effort: None,
            mode: tandem_proto::RuntimeMode::ApprovalRequired,
            interaction: tandem_proto::InteractionMode::Default,
        },
        head_seq: Seq(1),
        created_ms: 0,
        updated_ms: 0,
        pinned_ms: None,
        archived_ms: None,
        worktree: None,
        parent_thread_id: None,
        tainted: false,
        watchers: 0,
        taint_cap: None,
        recap: None,
    };
    let me = summary("me", ThreadStatus::Idle);
    let busy_same = summary("busy", ThreadStatus::Running);
    let busy_nested = summary("pkg", ThreadStatus::WaitingForApproval);
    let idle_same = summary("idle", ThreadStatus::Idle);
    let busy_elsewhere = summary("elsewhere", ThreadStatus::Running);
    let checkout = Path::new("/repo");
    let threads = [
        (&me, Some(PathBuf::from("/repo"))),
        (&busy_same, Some(PathBuf::from("/repo"))),
        (&busy_nested, Some(PathBuf::from("/repo/packages/a"))),
        (&idle_same, Some(PathBuf::from("/repo"))),
        (&busy_elsewhere, Some(PathBuf::from("/repo-2"))),
    ];
    assert_eq!(
        worktree::busy_sharing(me.thread_id, checkout, threads.iter().cloned()),
        ["busy", "pkg"]
    );
}

/// What an uncached thread load spends in git: `rev-parse` then `for-each-ref` over the
/// thread's checkpoints, serially and overlapped (`Actor::load` runs them together):
/// `cargo test --release -p tandemd --lib load_git_cost -- --ignored --nocapture`.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore]
async fn load_git_cost() {
    let (_tmp, dir) = repo();
    let svc = service();
    let r = open(&svc, &dir).await;
    let thread = ThreadId::new();
    for i in 0..20 {
        write(&dir, "a.txt", format!("v{i}\n"));
        capture(&svc, &r, thread, RunId::new(), i, None).await;
    }
    let ms = |d: Duration| d.as_secs_f64() * 1e3;
    let mut serial = Vec::new();
    let mut parts = (Vec::new(), Vec::new());
    let mut joined = Vec::new();
    for _ in 0..40 {
        let t = std::time::Instant::now();
        let repo = svc.repo(&dir).await.unwrap();
        let a = t.elapsed();
        let recs = svc.records(&repo, thread).await.unwrap();
        serial.push(ms(t.elapsed()));
        parts.0.push(ms(a));
        parts.1.push(ms(t.elapsed() - a));
        assert_eq!(recs.len(), 20);
        let t = std::time::Instant::now();
        let (repo, recs) = svc.repo_and_records(&dir, thread).await;
        joined.push(ms(t.elapsed()));
        assert!(repo.is_some());
        assert_eq!(recs.unwrap().len(), 20);
    }
    let p = |v: &mut Vec<f64>| {
        v.sort_by(f64::total_cmp);
        (v[20], v[37])
    };
    let (s50, s95) = p(&mut serial);
    let (a50, _) = p(&mut parts.0);
    let (b50, _) = p(&mut parts.1);
    let (j50, j95) = p(&mut joined);
    eprintln!(
        "rev-parse p50 {a50:.2} ms, for-each-ref (20 checkpoints) p50 {b50:.2} ms; \
         serial p50 {s50:.2} / p95 {s95:.2} ms; overlapped p50 {j50:.2} / p95 {j95:.2} ms"
    );
}

#[tokio::test]
async fn repo_and_records_matches_the_serial_lookup() {
    let (_tmp, dir) = repo();
    let svc = service();
    let r = open(&svc, &dir).await;
    let thread = ThreadId::new();
    capture(&svc, &r, thread, RunId::new(), 0, None).await;
    let (repo, recs) = svc.repo_and_records(&dir, thread).await;
    assert_eq!(repo.unwrap().top, r.top);
    let serial = svc.records(&r, thread).await.unwrap();
    let recs = recs.unwrap();
    assert_eq!(recs.len(), 1);
    assert_eq!(recs[0].commit, serial[0].commit);
    // Not a repository: no repo, and no error surfaced for the checkpoints.
    let plain = tempfile::tempdir().unwrap();
    let (repo, recs) = svc.repo_and_records(plain.path(), thread).await;
    assert!(repo.is_none());
    assert!(recs.is_none());
}
