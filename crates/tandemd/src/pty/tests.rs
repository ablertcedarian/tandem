//! Real-process tests for [`PtyManager`] and the ACP surface (Linux `/bin/sh`).

use std::sync::Arc;
use std::time::Duration;

use serde_json::json;
use tandem_proto::ThreadId;
use tokio::sync::Notify;
use tokio::sync::mpsc::error::TryRecvError;

use super::acp::AcpTerminals;
use super::*;

fn spec(cmd: &[&str]) -> PtySpec {
    PtySpec {
        thread_id: None,
        cwd: std::env::temp_dir(),
        cols: 80,
        rows: 24,
        command: Some(cmd.iter().map(|s| (*s).to_owned()).collect()),
        env: vec![("PS1".into(), "$ ".into())],
        agent: false,
    }
}

async fn eventually(what: &str, mut f: impl FnMut() -> bool) {
    for _ in 0..1000 {
        if f() {
            return;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    panic!("timed out waiting for {what}");
}

/// Drains a viewer into a string until `pred` holds.
async fn read_until(v: &mut Viewer, out: &mut Vec<u8>, pred: impl Fn(&str) -> bool) {
    for _ in 0..1000 {
        loop {
            match v.try_next() {
                Ok(ViewerMsg::Output(d)) => out.extend_from_slice(&d),
                Ok(ViewerMsg::Resize { .. }) => {}
                Err(_) => break,
            }
        }
        if pred(&String::from_utf8_lossy(out)) {
            return;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    panic!(
        "viewer never matched; got {:?}",
        String::from_utf8_lossy(out)
    );
}

#[tokio::test]
async fn command_output_and_exit_code() {
    let m = PtyManager::default();
    let h = m
        .open(spec(&["sh", "-c", "printf 'hello\\n'; exit 7"]))
        .await
        .unwrap();
    let mut out = Vec::new();
    let mut rx = h.output;
    while let Some(c) = rx.recv().await {
        out.extend(c);
    }
    assert_eq!(String::from_utf8_lossy(&out), "hello\r\n");
    assert_eq!(m.wait(h.id).await.unwrap(), PtyExit::Code(7));
    let info = m.info(h.id, tandem_proto::ChannelId::new()).unwrap();
    assert_eq!(info.exit.unwrap().code, Some(7));
    // The exited PTY keeps its final screen until closed.
    assert!(m.screen_text(h.id).unwrap().contains("hello"));
    assert_eq!(m.close(h.id).await.unwrap(), PtyExit::Code(7));
    assert!(matches!(m.screen_text(h.id), Err(PtyError::NotFound)));
}

#[tokio::test]
async fn interactive_shell_input_and_environment() {
    let m = PtyManager::default();
    let thread = ThreadId::new();
    let mut s = spec(&["sh"]);
    s.thread_id = Some(thread);
    let id = m.spawn(s).unwrap();
    let (snap, mut v) = m.viewer(id, Arc::new(Notify::new()), false).unwrap();
    assert!(snap.is_none());
    m.write(id, b"echo $((40+2)) $TANDEM_THREAD_ID $TERM\n")
        .unwrap();
    let mut out = Vec::new();
    let want = format!("42 {thread} xterm-256color");
    read_until(&mut v, &mut out, |s| s.contains(&want)).await;
    eventually("screen state", || {
        m.screen_text(id).unwrap().contains(&want)
    })
    .await;
    assert_eq!(m.list(Some(thread)), vec![id]);
    assert!(m.list(Some(ThreadId::new())).is_empty());
    let exit = m.close(id).await.unwrap();
    assert!(matches!(exit, PtyExit::Signal(_) | PtyExit::Code(_)));
    assert!(m.list(None).is_empty());
}

#[tokio::test]
async fn attach_snapshot_then_live_bytes_for_many_viewers() {
    let m = PtyManager::default();
    let id = m.spawn(spec(&["sh"])).unwrap();
    m.write(id, b"echo first-line\n").unwrap();
    eventually("first output", || {
        m.screen_text(id).unwrap().matches("first-line").count() >= 2
    })
    .await;
    // Two late viewers: both see the screen so far in their snapshot, then the same live bytes.
    let (s1, mut v1) = m.viewer(id, Arc::new(Notify::new()), true).unwrap();
    let (s2, mut v2) = m.viewer(id, Arc::new(Notify::new()), true).unwrap();
    for s in [&s1, &s2] {
        let s = s.as_ref().unwrap();
        let mut p = screen::new_parser(s.cols, s.rows, 100);
        p.process(&s.vt);
        assert!(p.screen().contents().contains("first-line"));
    }
    m.write(id, b"echo second-line\n").unwrap();
    let (mut o1, mut o2) = (Vec::new(), Vec::new());
    read_until(&mut v1, &mut o1, |s| s.matches("second-line").count() >= 2).await;
    read_until(&mut v2, &mut o2, |s| s.matches("second-line").count() >= 2).await;
    // Nothing from before the snapshot is repeated live.
    assert!(!String::from_utf8_lossy(&o1).contains("first-line"));
    // Dropping a viewer detaches it; the PTY keeps running for the other.
    drop(v1);
    m.write(id, b"echo third-line\n").unwrap();
    read_until(&mut v2, &mut o2, |s| s.contains("third-line")).await;
    m.close(id).await.unwrap();
    eventually("viewer end", || {
        loop {
            match v2.try_next() {
                Ok(_) => continue,
                Err(TryRecvError::Disconnected) => return true,
                Err(TryRecvError::Empty) => return false,
            }
        }
    })
    .await;
    assert!(v2.exit().is_some());
}

#[tokio::test]
async fn resize_reaches_program_parser_and_viewers() {
    let m = PtyManager::default();
    let id = m.spawn(spec(&["sh"])).unwrap();
    let (_, mut v) = m.viewer(id, Arc::new(Notify::new()), false).unwrap();
    m.resize(id, 100, 30).unwrap();
    m.write(id, b"stty size\n").unwrap();
    let mut out = Vec::new();
    let mut resized = None;
    for _ in 0..500 {
        while let Ok(msg) = v.try_next() {
            match msg {
                ViewerMsg::Output(d) => out.extend_from_slice(&d),
                ViewerMsg::Resize { cols, rows } => resized = Some((cols, rows)),
            }
        }
        if String::from_utf8_lossy(&out).contains("30 100") {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert!(String::from_utf8_lossy(&out).contains("30 100"));
    assert_eq!(resized, Some((100, 30)));
    let info = m.info(id, tandem_proto::ChannelId::new()).unwrap();
    assert_eq!((info.cols, info.rows), (100, 30));
    assert!(m.resize(id, 0, 10).is_err());
    assert!(m.resize(id, 10, 5000).is_err());
    m.close(id).await.unwrap();
}

#[tokio::test]
async fn slow_viewer_lags_and_resyncs_without_pacing_the_program() {
    let m = PtyManager::default();
    // ~4 MiB of output: far beyond a lossy viewer's queue.
    let id = m
        .spawn(spec(&[
            "sh",
            "-c",
            "head -c 4000000 /dev/zero | tr '\\0' x; echo; echo END",
        ]))
        .unwrap();
    let (_, mut v) = m.viewer(id, Arc::new(Notify::new()), false).unwrap();
    // Never read: the program still finishes (lossy viewers do not pace it).
    assert_eq!(m.wait(id).await.unwrap(), PtyExit::Code(0));
    assert!(v.take_lag(), "the viewer overflowed");
    assert!(!v.take_lag(), "lag is reported once");
    // The reader may still be draining the tail after the exit status arrived.
    eventually("all output parsed", || {
        m.screen_text(id).unwrap().lines().any(|l| l == "END")
    })
    .await;
    let snap = v.resync();
    let mut p = screen::new_parser(snap.cols, snap.rows, 0);
    p.process(&snap.vt);
    assert!(p.screen().contents().contains("END"));
    // Everything queued before the resync is skipped; the stream then ends.
    loop {
        match v.try_next() {
            Ok(ViewerMsg::Output(d)) => panic!("stale output after resync: {} bytes", d.len()),
            Ok(ViewerMsg::Resize { .. }) => {}
            Err(TryRecvError::Disconnected) => break,
            Err(TryRecvError::Empty) => tokio::time::sleep(Duration::from_millis(10)).await,
        }
    }
    m.close(id).await.unwrap();
}

#[tokio::test]
async fn paced_handle_receives_every_byte() {
    let m = PtyManager::default();
    let h = m
        .open(spec(&["sh", "-c", "head -c 300000 /dev/zero | tr '\\0' y"]))
        .await
        .unwrap();
    let mut rx = h.output;
    tokio::time::sleep(Duration::from_millis(200)).await; // let the reader block on us
    let mut n = 0;
    while let Some(c) = rx.recv().await {
        n += c.iter().filter(|b| **b == b'y').count();
    }
    assert_eq!(n, 300_000);
}

#[tokio::test]
async fn close_kills_the_process_group() {
    let m = PtyManager::default();
    let id = m
        .spawn(spec(&["sh", "-c", "trap '' HUP; sleep 1000 & sleep 1000"]))
        .unwrap();
    tokio::time::sleep(Duration::from_millis(200)).await;
    let exit = tokio::time::timeout(Duration::from_secs(10), m.close(id))
        .await
        .expect("close finished");
    assert!(matches!(exit.unwrap(), PtyExit::Signal(_)));
}

#[tokio::test]
async fn bad_specs_are_rejected() {
    let m = PtyManager::default();
    let mut s = spec(&["sh"]);
    s.cwd = "/definitely/not/here".into();
    assert!(m.spawn(s).is_err());
    let mut s = spec(&["sh"]);
    s.cols = 0;
    assert!(m.spawn(s).is_err());
    assert!(m.write(tandem_proto::PtyId::new(), b"x").is_err());
    assert!(
        m.viewer(tandem_proto::PtyId::new(), Arc::default(), true)
            .is_err()
    );
    assert_eq!(
        resolve_cwd(Some("relative"), None).unwrap_err(),
        "cwd must be absolute: relative"
    );
}

#[tokio::test]
async fn ports_opened_in_a_pty_are_detected_and_retracted() {
    if std::process::Command::new("python3")
        .arg("-V")
        .output()
        .is_err()
    {
        eprintln!("skipping: no python3");
        return;
    }
    let m = PtyManager::default();
    let seen: Arc<std::sync::Mutex<Vec<Vec<tandem_proto::ForwardInfo>>>> = Arc::default();
    let s2 = seen.clone();
    m.on_forwards(move |f| s2.lock().unwrap().push(f));
    let thread = ThreadId::new();
    let mut s = spec(&[
        "python3",
        "-c",
        "import socket,time\ns=socket.socket()\ns.bind(('127.0.0.1',0))\ns.listen()\nprint('PORT',s.getsockname()[1],flush=True)\ntime.sleep(60)",
    ]);
    s.thread_id = Some(thread);
    let id = m.spawn(s).unwrap();
    let mut port = 0u16;
    eventually("port printed", || {
        let text = m.screen_text(id).unwrap();
        if let Some(rest) = text.split("PORT ").nth(1) {
            port = rest.trim().parse().unwrap_or(0);
        }
        port != 0
    })
    .await;
    let found = m.rescan_ports().await;
    let f = found.iter().find(|f| f.port == port).expect("detected");
    assert_eq!(f.pty_id, Some(id));
    assert_eq!(f.thread_id, Some(thread));
    assert_eq!(f.host, "127.0.0.1");
    assert!(f.detected);
    assert_eq!(m.forwards(), found);
    assert!(
        seen.lock()
            .unwrap()
            .iter()
            .any(|s| s.iter().any(|f| f.port == port))
    );
    m.close(id).await.unwrap();
    let after = m.rescan_ports().await;
    assert!(after.iter().all(|f| f.port != port));
}

#[tokio::test]
async fn acp_terminal_lifecycle() {
    let m = PtyManager::default();
    let acp = AcpTerminals::new(
        Arc::new(m.clone()),
        Some(ThreadId::new()),
        std::env::temp_dir(),
    );
    let r = acp
        .handle(
            "terminal/create",
            json!({"sessionId": "s", "command": "sh", "args": ["-c", "printf 'a\\033[31mb\\033[0m\\n'; echo $FOO; exit 3"], "env": [{"name": "FOO", "value": "bar"}]}),
        )
        .await
        .unwrap();
    let tid = r["terminalId"].as_str().unwrap().to_owned();
    let pty = acp.pty_id(&tid).unwrap();
    assert!(m.list(None).contains(&pty), "visible to terminal viewers");
    let exit = acp
        .handle(
            "terminal/wait_for_exit",
            json!({"sessionId": "s", "terminalId": tid}),
        )
        .await
        .unwrap();
    assert_eq!(exit, json!({"exitCode": 3, "signal": null}));
    let out = acp
        .handle(
            "terminal/output",
            json!({"sessionId": "s", "terminalId": tid}),
        )
        .await
        .unwrap();
    assert_eq!(out["output"], "ab\nbar\n");
    assert_eq!(out["truncated"], false);
    assert_eq!(out["exitStatus"]["exitCode"], 3);
    acp.handle(
        "terminal/release",
        json!({"sessionId": "s", "terminalId": tid}),
    )
    .await
    .unwrap();
    assert!(acp.pty_id(&tid).is_none());
    assert!(!m.list(None).contains(&pty));
    let err = acp
        .handle(
            "terminal/output",
            json!({"sessionId": "s", "terminalId": tid}),
        )
        .await
        .unwrap_err();
    assert_eq!(err.code, -32602);
}

#[tokio::test]
async fn acp_kill_and_output_limit() {
    let m = PtyManager::default();
    let acp = AcpTerminals::new(Arc::new(m.clone()), None, std::env::temp_dir());
    let r = acp
        .handle(
            "terminal/create",
            json!({"sessionId": "s", "command": "sh", "args": ["-c", "i=0; while [ $i -lt 200 ]; do echo line$i; i=$((i+1)); done; sleep 1000"], "outputByteLimit": 64}),
        )
        .await
        .unwrap();
    let tid = r["terminalId"].as_str().unwrap().to_owned();
    let mut out = json!(null);
    for _ in 0..1000 {
        out = acp
            .handle(
                "terminal/output",
                json!({"sessionId": "s", "terminalId": tid}),
            )
            .await
            .unwrap();
        if out["output"].as_str().unwrap().contains("line199\n") {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    let text = out["output"].as_str().unwrap();
    assert!(text.len() <= 64 && text.ends_with("line199\n"), "{text:?}");
    assert_eq!(out["truncated"], true);
    assert!(out.get("exitStatus").is_none(), "still running");
    acp.handle(
        "terminal/kill",
        json!({"sessionId": "s", "terminalId": tid}),
    )
    .await
    .unwrap();
    let exit = acp
        .handle(
            "terminal/wait_for_exit",
            json!({"sessionId": "s", "terminalId": tid}),
        )
        .await
        .unwrap();
    assert!(exit["signal"].is_string(), "{exit}");
    assert_eq!(
        acp.handle("terminal/nope", json!({}))
            .await
            .unwrap_err()
            .code,
        -32601
    );
    let bad = acp
        .handle(
            "terminal/create",
            json!({"sessionId": "s", "command": "sh", "cwd": "rel"}),
        )
        .await
        .unwrap_err();
    assert_eq!(bad.code, -32602);
}

/// An ACP terminal keeps its exit status after the manager's exited-PTY retention dropped the
/// PTY itself.
#[tokio::test]
async fn acp_exit_status_outlives_exited_pty_retention() {
    let m = PtyManager::new(PtyConfig {
        keep_exited: 1,
        ..PtyConfig::default()
    });
    let acp = AcpTerminals::new(Arc::new(m.clone()), None, std::env::temp_dir());
    let r = acp
        .handle(
            "terminal/create",
            json!({"sessionId": "s", "command": "sh", "args": ["-c", "echo done; exit 4"]}),
        )
        .await
        .unwrap();
    let tid = r["terminalId"].as_str().unwrap().to_owned();
    let pty = acp.pty_id(&tid).unwrap();
    // Other terminals exit after it, pushing it out of retention.
    for _ in 0..3 {
        let id = m.spawn(spec(&["sh", "-c", "exit 0"])).unwrap();
        let _ = m.wait(id).await;
    }
    eventually("retention to drop the ACP terminal's PTY", || {
        !m.list(None).contains(&pty)
    })
    .await;
    let exit = acp
        .handle(
            "terminal/wait_for_exit",
            json!({"sessionId": "s", "terminalId": tid}),
        )
        .await
        .unwrap();
    assert_eq!(exit, json!({"exitCode": 4, "signal": null}));
    let out = acp
        .handle(
            "terminal/output",
            json!({"sessionId": "s", "terminalId": tid}),
        )
        .await
        .unwrap();
    assert_eq!(out["exitStatus"]["exitCode"], 4);
    assert_eq!(out["output"], "done\n");
    acp.handle(
        "terminal/kill",
        json!({"sessionId": "s", "terminalId": tid}),
    )
    .await
    .unwrap();
    acp.handle(
        "terminal/release",
        json!({"sessionId": "s", "terminalId": tid}),
    )
    .await
    .unwrap();
}

/// Closing a terminal reaches jobs that left the shell's process group and ignore the hangup,
/// even after the shell itself exited.
#[tokio::test]
async fn close_reaps_what_the_shell_left_behind() {
    let m = PtyManager::default();
    let mut v = m
        .spawn_viewer(
            spec(&[
                "sh",
                "-c",
                "set -m; nohup sleep 300 >/dev/null 2>&1 & echo pid=$!; exit 0",
            ]),
            Arc::new(Notify::new()),
        )
        .unwrap();
    let id = v.pty_id();
    let mut out = Vec::new();
    read_until(&mut v, &mut out, |s| s.contains("pid=") && s.contains('\n')).await;
    let text = String::from_utf8_lossy(&out).into_owned();
    let pid: u32 = text
        .split("pid=")
        .nth(1)
        .and_then(|r| r.split_whitespace().next())
        .and_then(|p| p.parse().ok())
        .expect("a pid");
    let alive = |pid: u32| {
        std::fs::read_to_string(format!("/proc/{pid}/stat"))
            .is_ok_and(|s| !s.split(") ").nth(1).is_some_and(|r| r.starts_with('Z')))
    };
    eventually("the shell to exit", || m.exit_status(id).unwrap().is_some()).await;
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert!(alive(pid), "the nohup job outlived its shell");
    let pty = m.get(id).unwrap();
    tokio::time::timeout(Duration::from_secs(10), m.close(id))
        .await
        .expect("close finished")
        .unwrap();
    eventually("the leftover job to die", || !alive(pid)).await;
    eventually("the reader thread to end", || *pty.reader_done.borrow()).await;
    assert!(m.write(id, b"x").is_err(), "input is closed");
}

/// Review A4: a PTY never inherits the daemon's environment wholesale, and secret references
/// never reach it.
#[test]
fn terminal_env_is_an_allowlist_without_secret_references() {
    let inherited = [
        ("PATH", "/usr/bin"),
        ("LC_ALL", "C"),
        ("CARGO_HOME", "/c"),
        ("AWS_SECRET_ACCESS_KEY", "k"),
        ("ANTHROPIC_API_KEY", "k"),
        ("TANDEM_SECRET_ENV_TOKEN", "/run/secret"),
        ("TMUX", "/tmp/tmux"),
        ("EDITOR", "vi"),
    ]
    .map(|(k, v)| (k.into(), v.into()));
    let extra = [
        ("TANDEM_SECRET_ENV_API", "/run/other"),
        ("TANDEM_SECRET_FD_API", "3"),
        ("FOO", "bar"),
        ("PATH", "/agent/bin"),
    ]
    .map(|(k, v)| (k.to_owned(), v.to_owned()));
    let env: Vec<(String, String)> = manager::terminal_env(inherited, &extra)
        .into_iter()
        .map(|(k, v)| (k.into_string().unwrap(), v.into_string().unwrap()))
        .collect();
    let mut names: Vec<&str> = env.iter().map(|(k, _)| k.as_str()).collect();
    names.sort();
    assert_eq!(names, ["EDITOR", "FOO", "LC_ALL", "PATH"]);
    assert!(env.contains(&("PATH".into(), "/agent/bin".into())));
}

#[tokio::test]
async fn a_pty_sees_neither_daemon_variables_nor_secret_references() {
    assert!(
        std::env::vars().any(|(k, _)| k.starts_with("CARGO")),
        "cargo test runs with CARGO_* set"
    );
    let m = PtyManager::default();
    let mut s = spec(&["sh", "-c", "env; echo END-OF-ENV"]);
    s.env
        .push(("TANDEM_SECRET_ENV_TOKEN".into(), "/run/secret".into()));
    s.env.push(("VISIBLE".into(), "yes".into()));
    let h = m.open(s).await.unwrap();
    let mut out = Vec::new();
    let mut rx = h.output;
    while let Some(c) = rx.recv().await {
        out.extend(c);
    }
    let out = String::from_utf8_lossy(&out);
    assert!(out.contains("END-OF-ENV"), "{out}");
    assert!(out.contains("VISIBLE=yes"), "{out}");
    assert!(out.contains("TERM=xterm-256color"), "{out}");
    assert!(out.contains("PATH="), "{out}");
    for line in out.lines() {
        assert!(!line.starts_with("CARGO"), "{line}");
        assert!(!line.starts_with("TANDEM_SECRET"), "{line}");
        assert!(!line.starts_with("RUST_"), "{line}");
    }
}
