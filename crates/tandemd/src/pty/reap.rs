//! Finding everything a closed terminal left running (SPEC §8 `pty.close`).
//!
//! Signalling the shell's process group misses jobs the shell put in groups of their own (job
//! control), `nohup`ed commands, and anything that called `setsid`. While any of them holds the
//! slave side open, the master never reads EOF, so the reader thread and its file descriptors
//! would live on after the PTY left the manager. A close therefore signals every process that
//! belongs to the terminal: its session while the shell runs (the shell is the session leader,
//! so the session id is its pid; once reaped, that number may be reused), anything with the
//! terminal device open, and anything whose environment names the PTY (which survives `setsid`
//! and re-parenting).

use std::path::Path;

use tandem_proto::PtyId;

use super::ports::parse_environ;

/// Session id from `/proc/<pid>/stat` (the field after state, ppid and pgrp).
pub fn parse_sid(raw: &str) -> Option<u32> {
    let close = raw.rfind(')')?;
    let rest: Vec<&str> = raw.get(close + 1..)?.split_whitespace().collect();
    rest.get(3)?.parse().ok()
}

/// Pids in `proc` (a `/proc` mount; tests pass a fake tree) that belong to the terminal whose
/// shell was `leader`, other than `self_pid`. Sorted, without duplicates.
pub fn members(
    proc: &Path,
    leader: Option<u32>,
    tty: Option<&Path>,
    pty_id: PtyId,
    self_pid: u32,
) -> Vec<u32> {
    let mut out = Vec::new();
    let Ok(dir) = std::fs::read_dir(proc) else {
        return out;
    };
    for e in dir.flatten() {
        let Some(pid) = e.file_name().to_str().and_then(|s| s.parse::<u32>().ok()) else {
            continue;
        };
        if pid == self_pid {
            continue;
        }
        let path = e.path();
        let in_session = leader.is_some_and(|l| {
            std::fs::read_to_string(path.join("stat"))
                .ok()
                .and_then(|r| parse_sid(&r))
                == Some(l)
        });
        if in_session || names_pty(&path, pty_id) || tty.is_some_and(|t| holds_tty(&path, t)) {
            out.push(pid);
        }
    }
    out.sort_unstable();
    out
}

fn names_pty(proc_pid: &Path, pty_id: PtyId) -> bool {
    std::fs::read(proc_pid.join("environ")).is_ok_and(|raw| parse_environ(&raw).0 == Some(pty_id))
}

fn holds_tty(proc_pid: &Path, tty: &Path) -> bool {
    let Ok(fds) = std::fs::read_dir(proc_pid.join("fd")) else {
        return false;
    };
    fds.flatten()
        .any(|fd| std::fs::read_link(fd.path()).is_ok_and(|t| t == tty))
}

/// Sends `signal` to each pid (one `kill(1)`, keeping the crate free of `unsafe`).
pub fn signal(pids: &[u32], signal: &str) {
    if pids.is_empty() {
        return;
    }
    let _ = std::process::Command::new("kill")
        .args(["-s", signal, "--"])
        .args(pids.iter().map(u32::to_string))
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .status();
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sid_survives_spaces_and_parens_in_comm() {
        let raw = "4242 (my (odd) cmd) S 1 4242 4240 34816 4242 4194560";
        assert_eq!(parse_sid(raw), Some(4240));
        assert_eq!(parse_sid("garbage"), None);
    }

    /// A fake /proc: 100 is the shell (session leader), 101 a job in its own group but the
    /// same session, 200 a `setsid` daemon that still names the PTY, 300 something holding the
    /// tty after leaving the session, 400 unrelated.
    #[test]
    fn members_cover_session_environment_and_tty_holders() {
        let tmp = tempfile::tempdir().unwrap();
        let proc = tmp.path();
        let pty = PtyId::new();
        let tty = Path::new("/dev/pts/7");
        let mk = |pid: u32, stat: &str, environ: &str, fd: Option<&Path>| {
            let d = proc.join(pid.to_string());
            std::fs::create_dir_all(d.join("fd")).unwrap();
            std::fs::write(d.join("stat"), stat).unwrap();
            std::fs::write(d.join("environ"), environ).unwrap();
            if let Some(t) = fd {
                std::os::unix::fs::symlink(t, d.join("fd/0")).unwrap();
            }
        };
        mk(100, "100 (bash) S 1 100 100 0", "HOME=/h\0", Some(tty));
        mk(101, "101 (sleep) S 100 101 100 0", "HOME=/h\0", None);
        mk(
            200,
            "200 (daemon) S 1 200 200 0",
            &format!("TANDEM_PTY_ID={pty}\0"),
            None,
        );
        mk(300, "300 (holder) S 1 300 300 0", "", Some(tty));
        mk(
            400,
            "400 (other) S 1 400 400 0",
            "TANDEM_PTY_ID=nope\0",
            None,
        );
        assert_eq!(
            members(proc, Some(100), Some(tty), pty, 1),
            [100, 101, 200, 300]
        );
        assert_eq!(members(proc, None, None, pty, 1), [200]);
        assert_eq!(
            members(proc, Some(100), Some(tty), pty, 100),
            [101, 200, 300]
        );
    }
}
