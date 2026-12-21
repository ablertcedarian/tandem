//! The real `tandem-shim` binary: kill and restart the daemon side while the child runs.

use std::path::{Path, PathBuf};
use std::time::Duration;

use jsonl_rpc::{ChildSpec, Line, LineReader, Signal};
use tandem_shim::{ShimLaunch, attach};
use tokio::io::AsyncWriteExt;

const SHIM: &str = env!("CARGO_BIN_EXE_tandem-shim");

fn sock(dir: &tempfile::TempDir) -> PathBuf {
    dir.path().join("run").join("s.sock")
}

fn sh(script: &str) -> ChildSpec {
    ChildSpec::new("/bin/sh")
        .args(["-c", script])
        .env("PATH", "/usr/bin:/bin")
}

fn launch(dir: &tempfile::TempDir, child: ChildSpec) -> ShimLaunch {
    let mut l = ShimLaunch::new(SHIM, sock(dir), child);
    l.log = Some(dir.path().join("shim.log"));
    l
}

async fn read_line<R: tokio::io::AsyncRead + Unpin>(r: &mut LineReader<R>) -> Option<String> {
    match tokio::time::timeout(Duration::from_secs(10), r.next_line()).await {
        Ok(Ok(Some(Line::Data(b)))) => Some(String::from_utf8_lossy(&b).into_owned()),
        Ok(_) => None,
        Err(_) => panic!("timed out waiting for a line"),
    }
}

/// `n` for "tick n" lines.
fn tick(line: &str) -> u64 {
    line.strip_prefix("tick ").unwrap().parse().unwrap()
}

const TICKER: &str = "i=0; while :; do echo \"tick $i\"; i=$((i+1)); sleep 0.02; done";

#[tokio::test]
async fn reattach_resumes_exactly_where_the_daemon_left_off() {
    let dir = tempfile::tempdir().unwrap();
    let l = launch(&dir, sh(TICKER));
    l.start().await.unwrap();

    let a = attach(&l.socket, None).await.unwrap();
    let child = a.hello.child_pid;
    let mut r = LineReader::with_offset(a.io.stdout, 1 << 20, a.io.stdout_offset);
    let mut last = None;
    for _ in 0..5 {
        let n = tick(&read_line(&mut r).await.unwrap());
        assert_eq!(n, last.map_or(0, |l: u64| l + 1));
        last = Some(n);
    }
    let offset = r.offset();
    // "Daemon restart": the attachment vanishes without a word.
    drop(r);
    drop(a.io.stdin);
    tokio::time::sleep(Duration::from_millis(300)).await;

    let b = attach(&l.socket, Some(offset)).await.unwrap();
    assert_eq!(b.hello.child_pid, child, "same child after re-attach");
    assert_eq!(b.hello.resume_at, offset);
    assert!(b.hello.gap.is_none());
    assert!(
        b.hello.stdout_end > offset,
        "child kept producing while detached"
    );
    let mut r = LineReader::with_offset(b.io.stdout, 1 << 20, b.io.stdout_offset);
    for _ in 0..20 {
        let n = tick(&read_line(&mut r).await.unwrap());
        assert_eq!(Some(n), last.map(|l| l + 1), "no gap, no duplicate");
        last = Some(n);
    }
    kill(b.io.control.as_ref(), b.io.exit.clone()).await;
}

#[tokio::test]
async fn killing_the_daemon_process_leaves_shim_and_child_running() {
    let dir = tempfile::tempdir().unwrap();
    let socket = sock(&dir);
    // A stand-in daemon process that launches the shim, then is SIGKILLed with its whole
    // process group, like a crashed tandemd.
    let fake_daemon = tokio::process::Command::new("/bin/sh")
        .arg("-c")
        .arg(r#""$0" --socket "$1" -- /bin/sh -c "$2" & wait"#)
        .arg(SHIM)
        .arg(&socket)
        .arg(TICKER)
        .env_clear()
        .env("PATH", "/usr/bin:/bin")
        .process_group(0)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn()
        .unwrap();
    let daemon_pid = fake_daemon.id().unwrap();
    wait_for_socket(&socket).await;

    let a = attach(&socket, None).await.unwrap();
    let child = a.hello.child_pid;
    let shim = a.hello.shim_pid;
    let mut r = LineReader::with_offset(a.io.stdout, 1 << 20, a.io.stdout_offset);
    let first = tick(&read_line(&mut r).await.unwrap());
    let offset = r.offset();
    drop(r);

    jsonl_rpc::process::signal_group(daemon_pid, Signal::Kill).unwrap();
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert!(jsonl_rpc::process::pid_alive(shim), "shim survived");
    assert!(jsonl_rpc::process::pid_alive(child), "child survived");

    // The restarted daemon re-attaches and sees uninterrupted output.
    let b = attach(&socket, Some(offset)).await.unwrap();
    let mut r = LineReader::with_offset(b.io.stdout, 1 << 20, b.io.stdout_offset);
    assert_eq!(tick(&read_line(&mut r).await.unwrap()), first + 1);
    kill(b.io.control.as_ref(), b.io.exit.clone()).await;
    drop(fake_daemon);
}

#[tokio::test]
async fn stdin_round_trip_then_exit_is_reported_and_shim_cleans_up() {
    let dir = tempfile::tempdir().unwrap();
    let l = launch(
        &dir,
        sh("while read l; do echo \"got $l\"; done; echo bye; exit 7"),
    );
    let shim_pid = l.start().await.unwrap();
    {
        let mut a = attach(&l.socket, None).await.unwrap();
        a.io.stdin.write_all(b"hello\nworld\n").await.unwrap();
        a.io.stdin.flush().await.unwrap();
        let mut exit = a.io.exit.clone();
        let mut r = LineReader::with_offset(a.io.stdout, 1 << 20, 0);
        assert_eq!(read_line(&mut r).await.unwrap(), "got hello");
        assert_eq!(read_line(&mut r).await.unwrap(), "got world");
        a.io.control.close_stdin();
        assert_eq!(read_line(&mut r).await.unwrap(), "bye");
        assert_eq!(read_line(&mut r).await, None, "EOF after exit");
        assert_eq!(exit.wait().await.code, Some(7));
    }
    // Exit collected and the daemon hung up: the shim removes its socket and exits.
    wait_gone(shim_pid, &l.socket).await;
}

#[tokio::test]
async fn exit_while_detached_is_kept_for_the_next_daemon() {
    let dir = tempfile::tempdir().unwrap();
    let l = launch(&dir, sh("echo one; echo two; exit 3"));
    l.start().await.unwrap();
    tokio::time::sleep(Duration::from_millis(300)).await;
    let a = attach(&l.socket, None).await.unwrap();
    assert!(a.hello.exited);
    let mut exit = a.io.exit.clone();
    let mut r = LineReader::with_offset(a.io.stdout, 1 << 20, 0);
    assert_eq!(read_line(&mut r).await.unwrap(), "one");
    assert_eq!(read_line(&mut r).await.unwrap(), "two");
    assert_eq!(read_line(&mut r).await, None);
    assert_eq!(exit.wait().await.code, Some(3));
}

#[tokio::test]
async fn orphaned_shim_shuts_the_child_down() {
    let dir = tempfile::tempdir().unwrap();
    let mut l = launch(&dir, sh("cat >/dev/null; exit 0"));
    l.orphan_timeout = Duration::from_millis(300);
    l.exit_linger = Duration::from_millis(200);
    let pid = l.start().await.unwrap();
    // Nobody attaches: after the orphan timeout the shim closes stdin, cat ends, and the shim
    // lingers briefly for a daemon, then exits.
    wait_gone(pid, &l.socket).await;
    assert!(attach(&l.socket, None).await.is_err());
}

#[tokio::test]
async fn shutdown_escalates_to_kill_for_a_stubborn_child() {
    let dir = tempfile::tempdir().unwrap();
    let l = launch(
        &dir,
        sh("trap '' TERM; echo ready; while :; do sleep 0.05; done"),
    );
    l.start().await.unwrap();
    let mut a = attach(&l.socket, None).await.unwrap();
    {
        let mut r = LineReader::with_offset(&mut a.io.stdout, 1 << 20, 0);
        assert_eq!(read_line(&mut r).await.unwrap(), "ready");
    }
    a.request_shutdown(Duration::from_millis(100), Duration::from_millis(200));
    let mut exit = a.io.exit.clone();
    let info = tokio::time::timeout(Duration::from_secs(10), exit.wait())
        .await
        .unwrap();
    assert!(
        info.signal.is_some() || info.code.is_some_and(|c| c != 0),
        "{info:?}"
    );
}

#[tokio::test]
async fn small_buffer_reports_a_gap() {
    let dir = tempfile::tempdir().unwrap();
    let mut l = launch(
        &dir,
        sh("i=0; while [ $i -lt 200 ]; do echo \"line $i\"; i=$((i+1)); done; sleep 30"),
    );
    l.replay_bytes = 64;
    l.start().await.unwrap();
    tokio::time::sleep(Duration::from_millis(300)).await;
    let a = attach(&l.socket, Some(0)).await.unwrap();
    let gap = a.hello.gap.expect("gap");
    assert_eq!(gap.requested, 0);
    assert_eq!(gap.resume_at, a.hello.stdout_end - 64);
    kill(a.io.control.as_ref(), a.io.exit.clone()).await;
}

#[tokio::test]
async fn second_shim_on_a_live_socket_is_refused() {
    let dir = tempfile::tempdir().unwrap();
    let l = launch(&dir, sh("sleep 30"));
    l.start().await.unwrap();
    let out = std::process::Command::new(SHIM)
        .arg("--socket")
        .arg(&l.socket)
        .args(["--", "/bin/true"])
        .output()
        .unwrap();
    assert!(!out.status.success());
    let a = attach(&l.socket, None).await.unwrap();
    kill(a.io.control.as_ref(), a.io.exit.clone()).await;
}

/// `start` on a socket a live shim serves fails and leaves that shim reachable, with the
/// same child.
#[tokio::test]
async fn start_on_a_live_socket_fails_and_keeps_the_running_shim() {
    let dir = tempfile::tempdir().unwrap();
    let l = launch(&dir, sh("sleep 30"));
    l.start().await.unwrap();
    let a = attach(&l.socket, None).await.unwrap();
    let child = a.hello.child_pid;
    drop(a);
    let again = launch(&dir, sh("sleep 30"));
    let err = again.start().await.unwrap_err();
    assert_eq!(err.kind(), std::io::ErrorKind::AddrInUse);
    let b = attach(&l.socket, None).await.unwrap();
    assert_eq!(b.hello.child_pid, child, "the original shim still answers");
    kill(b.io.control.as_ref(), b.io.exit.clone()).await;
}

/// A stale socket file (no shim behind it) does not block a new start.
#[tokio::test]
async fn start_replaces_a_stale_socket_file() {
    let dir = tempfile::tempdir().unwrap();
    let l = launch(&dir, sh("sleep 30"));
    std::fs::create_dir_all(l.socket.parent().unwrap()).unwrap();
    drop(std::os::unix::net::UnixListener::bind(&l.socket).unwrap());
    assert!(l.socket.exists());
    l.start().await.unwrap();
    let a = attach(&l.socket, None).await.unwrap();
    kill(a.io.control.as_ref(), a.io.exit.clone()).await;
}

#[tokio::test]
async fn terminating_the_shim_stops_the_child_and_exits_without_linger() {
    let dir = tempfile::tempdir().unwrap();
    let l = launch(&dir, sh(TICKER));
    let pid = l.start().await.unwrap();
    let a = attach(&l.socket, None).await.unwrap();
    let child = a.hello.child_pid;
    drop(a);
    std::process::Command::new("kill")
        .arg(pid.to_string())
        .status()
        .unwrap();
    wait_gone(pid, &l.socket).await;
    assert!(!alive(child));
}

#[tokio::test]
async fn shim_is_its_own_session_leader() {
    let dir = tempfile::tempdir().unwrap();
    let l = launch(&dir, sh("sleep 30"));
    let pid = l.start().await.unwrap();
    let stat = std::fs::read_to_string(format!("/proc/{pid}/stat")).unwrap();
    let fields: Vec<&str> = stat
        .rsplit(')')
        .next()
        .unwrap()
        .split_whitespace()
        .collect();
    // fields: state ppid pgrp session ...
    assert_eq!(fields[3], pid.to_string(), "session id == shim pid");
    let a = attach(&l.socket, None).await.unwrap();
    kill(a.io.control.as_ref(), a.io.exit.clone()).await;
}

#[test]
fn systemd_scope_argv() {
    let mut l = ShimLaunch::new(
        "/x/tandem-shim",
        "/r/s.sock",
        ChildSpec::new("claude").arg("-p"),
    );
    l.systemd_scope = true;
    let argv: Vec<String> = l
        .argv()
        .into_iter()
        .map(|a| a.into_string().unwrap())
        .collect();
    assert_eq!(
        &argv[..5],
        ["systemd-run", "--user", "--scope", "--quiet", "--collect"]
    );
    assert!(
        argv[5].starts_with(&format!(
            "--unit={}",
            tandem_shim::client::AGENT_SCOPE_PREFIX
        )),
        "{argv:?}"
    );
    assert_eq!(argv[6], "--");
    assert_eq!(argv[7], "/x/tandem-shim");
    assert_eq!(&argv[argv.len() - 3..], ["--", "claude", "-p"]);
}

/// Kills the child and waits for the shim to report it, so no ticker outlives the test.
async fn kill(control: &dyn jsonl_rpc::ProcessControl, mut exit: jsonl_rpc::ExitWatch) {
    control.signal(Signal::Kill).unwrap();
    let info = tokio::time::timeout(Duration::from_secs(10), exit.wait())
        .await
        .expect("exit after kill");
    assert_eq!(info.signal, Some(9));
}

async fn wait_for_socket(path: &Path) {
    for _ in 0..500 {
        if tokio::net::UnixStream::connect(path).await.is_ok() {
            return;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    panic!("socket never appeared");
}

async fn wait_gone(pid: u32, socket: &Path) {
    for _ in 0..200 {
        if !socket.exists() && !alive(pid) {
            return;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    panic!("shim {pid} still running or socket left behind");
}

/// Alive and not a zombie (the launcher's reaper task may not have run yet).
fn alive(pid: u32) -> bool {
    match std::fs::read_to_string(format!("/proc/{pid}/stat")) {
        Ok(stat) => !stat
            .rsplit(')')
            .next()
            .is_some_and(|rest| rest.trim_start().starts_with('Z')),
        Err(_) => false,
    }
}

/// Secret descriptors reach the child the shim runs (SPEC §6), and never its environment.
#[tokio::test]
async fn secret_descriptors_pass_through_the_shim_to_the_child() {
    let dir = tempfile::tempdir().unwrap();
    let secret = dir.path().join("tok");
    std::fs::write(&secret, "oat-through-shim\n").unwrap();
    let mut child = sh("cat <&4; echo; env | grep -c oat-through; sleep 5");
    child.fd_files = vec![(4, secret)];
    let l = launch(&dir, child);
    l.start().await.unwrap();
    let a = attach(&l.socket, None).await.unwrap();
    let mut r = LineReader::with_offset(a.io.stdout, 1 << 20, a.io.stdout_offset);
    assert_eq!(read_line(&mut r).await.unwrap(), "oat-through-shim");
    assert_eq!(read_line(&mut r).await.unwrap(), "0");
    kill(a.io.control.as_ref(), a.io.exit.clone()).await;
}
