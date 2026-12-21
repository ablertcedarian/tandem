//! The real `tandem-shim` applying a sandbox spec (SPEC §10.6), and what it costs at spawn.

use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use jsonl_rpc::{ChildSpec, Line, LineReader};
use tandem_shim::sandbox::{SandboxBackend, SandboxSpec, detect};
use tandem_shim::{ShimLaunch, attach};

const SHIM: &str = env!("CARGO_BIN_EXE_tandem-shim");

fn sh(script: &str) -> ChildSpec {
    ChildSpec::new("/bin/sh")
        .args(["-c", script])
        .env("PATH", "/usr/bin:/bin")
}

async fn first_line(socket: &Path) -> String {
    let a = attach(socket, None).await.unwrap();
    let mut r = LineReader::with_offset(a.io.stdout, 1 << 20, a.io.stdout_offset);
    match tokio::time::timeout(Duration::from_secs(10), r.next_line()).await {
        Ok(Ok(Some(Line::Data(b)))) => String::from_utf8_lossy(&b).into_owned(),
        other => panic!("no line: {other:?}"),
    }
}

/// A tree like the daemon's: `<home>/.tandem` holding a secret and a worktree carve-out, a
/// project next to it.
struct Tree {
    _dir: tempfile::TempDir,
    root: PathBuf,
}

impl Tree {
    fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        let root = std::fs::canonicalize(dir.path()).unwrap();
        std::fs::create_dir_all(root.join("home/.tandem/worktrees/w")).unwrap();
        std::fs::create_dir_all(root.join("home/proj")).unwrap();
        std::fs::create_dir_all(root.join("run")).unwrap();
        std::fs::write(root.join("home/.tandem/secret"), "SECRET").unwrap();
        std::fs::write(root.join("home/proj/f"), "PROJECT").unwrap();
        std::fs::create_dir_all(root.join("home/ro")).unwrap();
        std::fs::write(root.join("home/ro/f"), "RO").unwrap();

        Self { _dir: dir, root }
    }

    fn spec(&self, backend: SandboxBackend) -> SandboxSpec {
        SandboxSpec {
            backend,
            deny: vec![self.root.join("home/.tandem")],
            deny_connect: vec![],
            writable: vec![self.root.join("home/.tandem/worktrees/w")],
            required: true,
            readable: vec![],
            read_only: vec![self.root.join("home/ro")],
            deny_unix: vec![],
            allow_unix: vec![],
            deny_abstract: vec![],
        }
    }
}

#[tokio::test]
async fn the_shim_runs_its_child_inside_the_detected_sandbox() {
    let Some(backend) = detect(None).backend else {
        eprintln!("no sandbox backend here: {}", detect(None).summary());
        return;
    };
    let t = Tree::new();
    let r = &t.root;
    let script = format!(
        "cat {p}/home/proj/f; cat {p}/home/.tandem/secret 2>/dev/null || printf ' DENIED'; \
         echo ok > {p}/home/.tandem/worktrees/w/x && printf ' WROTE'; \
         printf ' '; cat {p}/home/ro/f; echo x 2>/dev/null > {p}/home/ro/g || printf ' RO'; \
         echo; sleep 5",
        p = r.display()
    );
    let mut l = ShimLaunch::new(SHIM, r.join("run/s.sock"), sh(&script));
    l.log = Some(r.join("shim.log"));
    l.sandbox = Some(t.spec(backend));
    l.start().await.unwrap();
    assert!(l.sandbox_spec_path().is_file());
    let line = first_line(&l.socket).await;
    assert_eq!(line.trim(), "PROJECT DENIED WROTE RO RO", "{line:?}");
    tandem_shim_kill(&l.socket).await;
}

#[tokio::test]
async fn an_unreadable_spec_never_runs_the_child_unsandboxed() {
    let t = Tree::new();
    let r = &t.root;
    let marker = r.join("ran");
    let mut l = ShimLaunch::new(
        SHIM,
        r.join("run/s.sock"),
        sh(&format!("touch {}", marker.display())),
    );
    l.sandbox = Some(t.spec(SandboxBackend::Landlock));
    // The launcher writes the spec, then something corrupts it before the shim reads it:
    // simulated by pointing the shim at a directory.
    let argv = l.argv();
    let spec_at = argv.iter().position(|a| a == "--sandbox-spec").unwrap() + 1;
    let mut cmd = std::process::Command::new(&argv[0]);
    cmd.args(&argv[1..spec_at])
        .arg(r)
        .args(&argv[spec_at + 1..])
        .stderr(std::process::Stdio::null());
    let status = cmd.status().unwrap();
    assert!(!status.success());
    assert!(!marker.exists(), "the child ran without its sandbox");
}

#[cfg(target_os = "linux")]
#[test]
fn the_landlock_trampoline_refuses_to_run_unconfined() {
    // A spec file that does not parse: exit 126, the program never runs.
    let dir = tempfile::tempdir().unwrap();
    let bad = dir.path().join("bad.json");
    std::fs::write(&bad, "{").unwrap();
    let marker = dir.path().join("ran");
    let status = std::process::Command::new(SHIM)
        .arg(tandem_shim::sandbox::LANDLOCK_EXEC_ARG)
        .arg(&bad)
        .args(["--", "touch"])
        .arg(&marker)
        .stderr(std::process::Stdio::null())
        .status()
        .unwrap();
    assert_eq!(status.code(), Some(126));
    assert!(!marker.exists());
}

/// The landlock trampoline's connect guard (`tandem_shim::connect_guard`): a socket beneath a
/// `deny_unix` path is refused, directly, through a symlink, by a relative path and through a
/// hard link to a `deny_connect` socket; an ordinary socket, an allowed one and TCP still
/// connect; and `systemd-run --user`, which would start the command outside every sandbox as
/// the owner, cannot reach the user manager (where this machine has one).
#[cfg(target_os = "linux")]
#[test]
fn the_landlock_trampoline_refuses_the_owners_session_sockets() {
    use std::os::unix::net::UnixListener;
    if tandem_shim::sandbox::landlock::abi().is_none() {
        eprintln!("no landlock here");
        return;
    }
    let t = Tree::new();
    let r = &t.root;
    for d in ["sess/allowed", "tmp"] {
        std::fs::create_dir_all(r.join(d)).unwrap();
    }
    let serve = |path: PathBuf| {
        let l = UnixListener::bind(&path).unwrap();
        std::thread::spawn(move || {
            for c in l.incoming() {
                use std::io::Write;
                let _ = c.and_then(|mut c| c.write_all(b"hi"));
            }
        });
    };
    serve(r.join("sess/bus"));
    serve(r.join("sess/allowed/agent"));
    serve(r.join("tmp/ok.sock"));
    serve(r.join("home/.tandem/daemon.sock"));
    std::os::unix::fs::symlink(r.join("sess/bus"), r.join("tmp/link.sock")).unwrap();
    // A hard link of the daemon socket made before the sandbox (one inside cannot be made).
    std::fs::hard_link(r.join("home/.tandem/daemon.sock"), r.join("tmp/hard.sock")).unwrap();
    let tcp = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let port = tcp.local_addr().unwrap().port();
    std::thread::spawn(move || for _ in tcp.incoming() {});

    let mut spec = t.spec(SandboxBackend::Landlock);
    spec.deny_connect = vec![r.join("home/.tandem/daemon.sock")];
    spec.deny_unix = vec![r.join("sess")];
    spec.allow_unix = vec![r.join("sess/allowed")];
    // The real session too, so `systemd-run --user` meets the guard.
    let uid = std::fs::metadata("/proc/self").map(|m| {
        use std::os::unix::fs::MetadataExt;
        m.uid()
    });
    let runtime = std::env::var_os("XDG_RUNTIME_DIR")
        .map(PathBuf::from)
        .or_else(|| uid.ok().map(|u| PathBuf::from(format!("/run/user/{u}"))));
    if let Some(rt) = runtime.as_ref().filter(|d| d.is_dir()) {
        spec.deny_unix.push(rt.clone());
    }
    let file = r.join("run/spec.json");
    spec.write_to(&file).unwrap();
    let probe = r#"
import socket, sys
def c(fam, addr):
    s = socket.socket(fam)
    try:
        s.connect(addr)
        return "ok"
    except OSError as e:
        return "err:%d" % e.errno
r = sys.argv[1]
print(" ".join([
    c(socket.AF_UNIX, r + "/tmp/ok.sock"),
    c(socket.AF_UNIX, r + "/sess/allowed/agent"),
    c(socket.AF_INET, ("127.0.0.1", int(sys.argv[2]))),
    c(socket.AF_UNIX, r + "/sess/bus"),
    c(socket.AF_UNIX, r + "/tmp/link.sock"),
    c(socket.AF_UNIX, "../sess/bus"),
    c(socket.AF_UNIX, r + "/home/.tandem/daemon.sock"),
    c(socket.AF_UNIX, r + "/tmp/hard.sock"),
]))
"#;
    let out = std::process::Command::new(SHIM)
        .arg(tandem_shim::sandbox::LANDLOCK_EXEC_ARG)
        .arg(&file)
        .args(["--", "python3", "-c", probe])
        .arg(r)
        .arg(port.to_string())
        .current_dir(r.join("tmp"))
        .output()
        .expect("python3 runs the probe");
    let got = String::from_utf8_lossy(&out.stdout);
    assert_eq!(
        got.trim(),
        "ok ok ok err:13 err:13 err:13 err:13 err:13",
        "stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );

    // systemd-run --user: only meaningful where it works unsandboxed.
    let outside = std::process::Command::new("systemd-run")
        .args(["--user", "--quiet", "--pipe", "--wait", "--", "cat"])
        .arg(r.join("home/.tandem/secret"))
        .stdin(std::process::Stdio::null())
        .output();
    match outside {
        Ok(o) if o.status.success() && o.stdout == b"SECRET" => {}
        _ => {
            eprintln!("no working `systemd-run --user` here: escape check skipped");
            return;
        }
    }
    let inside = std::process::Command::new(SHIM)
        .arg(tandem_shim::sandbox::LANDLOCK_EXEC_ARG)
        .arg(&file)
        .args([
            "--",
            "systemd-run",
            "--user",
            "--quiet",
            "--pipe",
            "--wait",
            "--",
            "cat",
        ])
        .arg(r.join("home/.tandem/secret"))
        .stdin(std::process::Stdio::null())
        .output()
        .unwrap();
    assert!(
        !inside.status.success(),
        "systemd-run --user escaped the sandbox"
    );
    assert!(
        !String::from_utf8_lossy(&inside.stdout).contains("SECRET"),
        "the escaped process read ~/.tandem"
    );
}

async fn tandem_shim_kill(socket: &Path) {
    let _ = tandem_shim_orphan_shutdown(socket).await;
}

async fn tandem_shim_orphan_shutdown(socket: &Path) -> std::io::Result<()> {
    let a = attach(socket, None).await?;
    a.io.control.signal(jsonl_rpc::Signal::Kill)?;
    Ok(())
}

/// Spawn latency (start → first stdout line through the shim) without and with the sandbox.
/// `cargo test -p tandem-shim --release --test sandbox -- --ignored --nocapture spawn_latency`
#[tokio::test]
#[ignore = "measurement; run by hand"]
async fn spawn_latency() {
    const N: usize = 25;
    let t = Tree::new();
    let mut backends: Vec<Option<SandboxBackend>> = vec![None];
    let d = detect(None);
    backends.extend(d.backend.map(Some));
    if d.backend != Some(SandboxBackend::Landlock) && d.landlock_abi.is_some() {
        backends.push(Some(SandboxBackend::Landlock));
    }
    let probe = Instant::now();
    let _ = detect(None);
    eprintln!("detect(): {:?} ({})", probe.elapsed(), d.summary());
    for b in backends {
        let mut times = Vec::new();
        for i in 0..N {
            let sock = t.root.join(format!("run/l{i}-{b:?}.sock"));
            let mut l = ShimLaunch::new(SHIM, &sock, sh("echo ready; sleep 5"));
            l.sandbox = b.map(|b| t.spec(b));
            let start = Instant::now();
            l.start().await.unwrap();
            let line = first_line(&sock).await;
            times.push(start.elapsed());
            assert_eq!(line.trim(), "ready");
            tandem_shim_kill(&sock).await;
        }
        times.sort();
        let ms = |d: Duration| d.as_secs_f64() * 1000.0;
        eprintln!(
            "{:<12} n={N} p50={:.2} ms p90={:.2} ms min={:.2} ms",
            b.map_or("none", |b| b.as_str()),
            ms(times[N / 2]),
            ms(times[N * 9 / 10]),
            ms(times[0])
        );
    }
}

/// SPEC §10.6: only the daemon, which can read the shim's key file, may attach; a same-uid
/// process that only reaches the socket (a sandboxed harness of another thread) gets nothing.
#[tokio::test]
async fn attaching_needs_the_shim_key() {
    use tandem_shim::wire::{self, Attach, Frame, kind};
    let t = Tree::new();
    let sock = t.root.join("run/k.sock");
    let l = ShimLaunch::new(SHIM, &sock, sh("echo secret-output; sleep 5"));
    l.start().await.unwrap();
    let key_file = wire::key_path(&sock);
    use std::os::unix::fs::PermissionsExt;
    assert_eq!(
        std::fs::metadata(&key_file).unwrap().permissions().mode() & 0o777,
        0o600
    );
    for key in [None, Some("0".repeat(64))] {
        let stream = tokio::net::UnixStream::connect(&sock).await.unwrap();
        let (mut rd, mut wr) = stream.into_split();
        wire::write_frame(
            &mut wr,
            &Frame::json(
                kind::ATTACH,
                &Attach {
                    version: wire::PROTOCOL_VERSION,
                    from: None,
                    key: key.clone(),
                },
            ),
        )
        .await
        .unwrap();
        let got = tokio::time::timeout(Duration::from_secs(5), wire::read_frame(&mut rd))
            .await
            .expect("the shim closes the connection");
        assert!(
            matches!(got, Ok(None) | Err(_)),
            "attach with key {key:?} got {got:?}"
        );
    }
    // The daemon's own attach (it reads the key file) still works.
    assert_eq!(first_line(&sock).await.trim(), "secret-output");
    tandem_shim_kill(&sock).await;
    let _ = std::fs::remove_file(&key_file);
}

/// SPEC §10.6: a process the harness detached with `setsid` (its own session), or that
/// double-forked out of it, does not outlive the shim; it would otherwise run on outside every
/// tree the daemon knows.
#[cfg(target_os = "linux")]
#[tokio::test]
async fn nothing_the_harness_started_outlives_the_shim() {
    let t = Tree::new();
    let sock = t.root.join("run/e.sock");
    let (f1, f2) = (t.root.join("escaped1.pid"), t.root.join("escaped2.pid"));
    let script = format!(
        "setsid sh -c 'echo $$ > {f1}; exec sleep 41' & \
         setsid sh -c \"sh -c 'echo \\$\\$ > {f2}; exec sleep 42' & exit 0\" & \
         sleep 0.5; echo done",
        f1 = f1.display(),
        f2 = f2.display()
    );
    let mut l = ShimLaunch::new(SHIM, &sock, sh(&script));
    l.exit_linger = Duration::from_millis(100);
    let shim_pid = l.start().await.unwrap();
    let start = Instant::now();
    let read_pid = |f: &Path| -> Option<i32> {
        std::fs::read_to_string(f)
            .ok()
            .and_then(|s| s.trim().parse().ok())
    };
    let (p1, p2) = loop {
        if let (Some(a), Some(b)) = (read_pid(&f1), read_pid(&f2)) {
            break (a, b);
        }
        assert!(start.elapsed() < Duration::from_secs(10), "no pid files");
        tokio::time::sleep(Duration::from_millis(20)).await;
    };
    let alive = |pid: i32| {
        std::fs::read_to_string(format!("/proc/{pid}/stat"))
            .is_ok_and(|s| !s[s.rfind(')').unwrap() + 2..].starts_with('Z'))
    };
    assert!(alive(p1) && alive(p2));
    // The child exits after 0.5 s; the shim lingers 100 ms for a daemon, then exits.
    while alive(shim_pid as i32) {
        assert!(
            start.elapsed() < Duration::from_secs(20),
            "the shim did not exit"
        );
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    let gone = Instant::now();
    for p in [p1, p2] {
        while alive(p) {
            assert!(
                gone.elapsed() < Duration::from_secs(3),
                "pid {p} (detached by the harness) outlived its shim"
            );
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    }
}
