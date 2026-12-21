//! The few libc calls std has no safe wrapper for. Every `unsafe` block is a plain syscall
//! with integer arguments.
#![allow(unsafe_code)]

use std::io;

/// `killpg(pgid, sig)`. ESRCH (group already gone) is reported as `Ok(false)`.
pub(crate) fn killpg(pgid: u32, sig: i32) -> io::Result<bool> {
    let pgid = libc::pid_t::try_from(pgid).map_err(|_| io::Error::other("pgid out of range"))?;
    if pgid <= 1 {
        // Never signal "every process" (0/-1) or init by accident.
        return Err(io::Error::other("refusing to signal process group <= 1"));
    }
    // SAFETY: killpg takes two integers and has no memory effects.
    let rc = unsafe { libc::killpg(pgid, sig) };
    if rc == 0 {
        return Ok(true);
    }
    let err = io::Error::last_os_error();
    if err.raw_os_error() == Some(libc::ESRCH) {
        Ok(false)
    } else {
        Err(err)
    }
}

/// `kill(pid, 0)`: whether a process exists (and we may signal it).
pub(crate) fn pid_alive(pid: u32) -> bool {
    let Ok(pid) = libc::pid_t::try_from(pid) else {
        return false;
    };
    // SAFETY: signal 0 only checks permissions/existence.
    unsafe { libc::kill(pid, 0) == 0 }
}

/// Makes the calling process a session (and group) leader. Used by `tandem-shim` so a daemon
/// crash, a terminal hangup or a group kill aimed at the daemon never reaches it.
pub fn setsid() -> io::Result<()> {
    // SAFETY: setsid has no arguments and no memory effects.
    let rc = unsafe { libc::setsid() };
    if rc == -1 {
        let err = io::Error::last_os_error();
        // EPERM: already a group leader (e.g. spawned with process_group(0)); still fine.
        if err.raw_os_error() == Some(libc::EPERM) {
            return Ok(());
        }
        return Err(err);
    }
    Ok(())
}

/// Installs `PR_SET_PDEATHSIG` in a pre-exec hook (Linux only; a no-op elsewhere).
pub(crate) fn set_parent_death_signal(cmd: &mut tokio::process::Command, sig: i32) {
    #[cfg(target_os = "linux")]
    {
        // SAFETY: getpid has no preconditions.
        let parent = unsafe { libc::getpid() };
        // SAFETY: the closure runs between fork and exec and only calls async-signal-safe
        // prctl/getppid; it allocates nothing.
        unsafe {
            cmd.pre_exec(move || {
                if libc::prctl(libc::PR_SET_PDEATHSIG, sig as libc::c_ulong, 0, 0, 0) == -1 {
                    return Err(io::Error::last_os_error());
                }
                // The parent may already have died between fork and prctl. Compare with the
                // forking process, not 1: under a subreaper (systemd --user) an orphan's ppid
                // is the subreaper.
                if libc::getppid() != parent {
                    return Err(io::Error::other("parent exited before exec"));
                }
                Ok(())
            });
        }
    }
    #[cfg(not(target_os = "linux"))]
    {
        let _ = (cmd, sig);
    }
}

/// Current effective uid.
pub fn geteuid() -> u32 {
    // SAFETY: no arguments, cannot fail.
    unsafe { libc::geteuid() }
}

/// A pipe with `FD_CLOEXEC` on both ends: `(read, write)`.
pub(crate) fn cloexec_pipe() -> io::Result<(std::os::fd::OwnedFd, std::os::fd::OwnedFd)> {
    use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
    let mut fds = [0 as libc::c_int; 2];
    // SAFETY: `fds` is a valid two-element array.
    if unsafe { libc::pipe(fds.as_mut_ptr()) } == -1 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: pipe() just returned these two descriptors, owned by nobody else.
    let (read, write) = unsafe { (OwnedFd::from_raw_fd(fds[0]), OwnedFd::from_raw_fd(fds[1])) };
    for fd in [&read, &write] {
        // SAFETY: fcntl with integer arguments on a descriptor we own.
        if unsafe { libc::fcntl(fd.as_raw_fd(), libc::F_SETFD, libc::FD_CLOEXEC) } == -1 {
            return Err(io::Error::last_os_error());
        }
    }
    Ok((read, write))
}

/// In the child (between fork and exec), places each owned descriptor at its target number
/// without `FD_CLOEXEC`. At most 16 descriptors (the caller checks).
pub(crate) fn dup_into_child(
    cmd: &mut tokio::process::Command,
    pipes: Vec<(i32, std::os::fd::OwnedFd)>,
) {
    use std::os::fd::AsRawFd;
    // SAFETY: the closure runs between fork and exec and only calls async-signal-safe
    // fcntl/dup2/close on descriptors it owns; it allocates nothing.
    unsafe {
        cmd.pre_exec(move || {
            // Move every source out of the way first, so no dup2 target clobbers a source.
            let mut moved = [0 as libc::c_int; 16];
            for (i, (_, fd)) in pipes.iter().enumerate().take(moved.len()) {
                let high = libc::fcntl(fd.as_raw_fd(), libc::F_DUPFD_CLOEXEC, 64);
                if high == -1 {
                    return Err(io::Error::last_os_error());
                }
                moved[i] = high;
            }
            for (i, (target, _)) in pipes.iter().enumerate().take(moved.len()) {
                // dup2 clears FD_CLOEXEC on the new descriptor.
                if libc::dup2(moved[i], *target) == -1 {
                    return Err(io::Error::last_os_error());
                }
                libc::close(moved[i]);
            }
            Ok(())
        });
    }
}
