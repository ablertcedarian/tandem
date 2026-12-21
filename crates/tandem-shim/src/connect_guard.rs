//! The landlock trampoline's connect guard (SPEC §10.6). Landlock does not mediate
//! `connect(2)` on unix sockets, and the owner's session offers several sockets that run a
//! command *outside* any sandbox: the systemd user manager and the session bus
//! (`systemd-run --user`, `StartTransientUnit`, the Secret Service), tmux and screen servers.
//! A harness that can reach one of them has left its landlock domain, its cgroup scope and the
//! shim's process tree, and can then read `~/.tandem` and pass the daemon's peer check as the
//! owner.
//!
//! So the trampoline forks: the child installs a seccomp filter that hands every `connect(2)`
//! to the parent ([`install`], `SECCOMP_RET_USER_NOTIF`) and becomes the harness; the parent
//! stays outside the sandbox and answers each call ([`supervise`]). It never lets the kernel
//! re-read the caller's arguments (`SECCOMP_USER_NOTIF_FLAG_CONTINUE` would race a second
//! thread rewriting the address): it copies the address once, takes the caller's socket with
//! `pidfd_getfd`, and connects that socket itself. A path is opened `O_PATH` first, the opened
//! inode is what [`UnixPolicy`] judges, and the connect goes through `/proc/self/fd/<n>`, so a
//! symlink or directory swapped after the check reaches nothing new. Every other address
//! family is connected the same way, unchanged.
//!
//! Also refused: `io_uring_setup` (its `IORING_OP_CONNECT` bypasses seccomp) and every syscall
//! of a foreign ABI (x32, 32-bit compat: a second `connect` number the filter would miss).
//!
//! Costs, stated: every `connect(2)` of the harness tree takes a round trip through the parent
//! (tens of microseconds); a unix server sees the parent's pid in `SO_PEERCRED` (same uid; the
//! parent is itself inside the shim's tree); a program inside that wants its own seccomp
//! listener gets `EBUSY` (one listener per filter chain); if the parent dies, every `connect`
//! fails (`ENOSYS`): closed, not open.

use std::path::{Path, PathBuf};

use crate::sandbox::SandboxSpec;

/// Which unix sockets the guard refuses.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct UnixPolicy {
    /// Always refused, with everything beneath (`deny` and `deny_connect` of the spec).
    deny: Vec<PathBuf>,
    /// `(dev, ino)` of the `deny_connect` sockets: a hard link elsewhere is the same socket.
    deny_inodes: Vec<(u64, u64)>,
    /// Refused unless beneath an `allow` entry.
    deny_unix: Vec<PathBuf>,
    allow_unix: Vec<PathBuf>,
    deny_abstract: Vec<Vec<u8>>,
}

fn real(p: &Path) -> PathBuf {
    std::fs::canonicalize(p).unwrap_or_else(|_| p.to_path_buf())
}

#[cfg(unix)]
fn dev_ino(p: &Path) -> Option<(u64, u64)> {
    use std::os::unix::fs::MetadataExt;
    std::fs::metadata(p).ok().map(|m| (m.dev(), m.ino()))
}

impl UnixPolicy {
    pub fn from_spec(spec: &SandboxSpec) -> Self {
        let mut deny: Vec<PathBuf> = spec
            .deny
            .iter()
            .chain(&spec.deny_connect)
            .map(|p| real(p))
            .collect();
        // The spelling as given too: a path that does not exist yet cannot be canonicalized now
        // and may be created later under its given name.
        deny.extend(spec.deny.iter().chain(&spec.deny_connect).cloned());
        deny.sort();
        deny.dedup();
        let mut deny_unix: Vec<PathBuf> = spec.deny_unix.iter().map(|p| real(p)).collect();
        deny_unix.extend(spec.deny_unix.iter().cloned());
        deny_unix.sort();
        deny_unix.dedup();
        Self {
            deny,
            deny_inodes: spec
                .deny_connect
                .iter()
                .filter_map(|p| dev_ino(p))
                .collect(),
            deny_unix,
            allow_unix: spec.allow_unix.iter().map(|p| real(p)).collect(),
            deny_abstract: spec
                .deny_abstract
                .iter()
                .map(|n| n.as_bytes().to_vec())
                .collect(),
        }
    }

    /// Whether a connect to the socket at `real` (the opened inode's path, symlinks resolved)
    /// with identity `inode` is refused.
    pub fn refuses_path(&self, real: &Path, inode: Option<(u64, u64)>) -> bool {
        if self.deny.iter().any(|d| real.starts_with(d)) {
            return true;
        }
        if inode.is_some_and(|i| self.deny_inodes.contains(&i)) {
            return true;
        }
        self.deny_unix.iter().any(|d| real.starts_with(d))
            && !self.allow_unix.iter().any(|a| real.starts_with(a))
    }

    /// Whether a connect to the abstract name `name` (without the leading NUL) is refused.
    pub fn refuses_abstract(&self, name: &[u8]) -> bool {
        // The kernel compares the whole `sun_path` after the NUL; D-Bus binds without padding.
        let trimmed = name
            .iter()
            .rposition(|b| *b != 0)
            .map_or(&name[..0], |i| &name[..=i]);
        self.deny_abstract.iter().any(|d| d == name || d == trimmed)
    }
}

#[cfg(target_os = "linux")]
pub use linux::{install, sandboxed_exec, supervise};

#[cfg(target_os = "linux")]
#[allow(unsafe_code)] // seccomp, pidfd and ioctl syscalls, each with a SAFETY note
mod linux {
    use std::os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd};
    use std::os::unix::ffi::OsStrExt;
    use std::path::{Path, PathBuf};
    use std::sync::Arc;

    use super::UnixPolicy;

    #[cfg(target_arch = "x86_64")]
    const AUDIT_ARCH: u32 = 0xC000_003E;
    #[cfg(target_arch = "aarch64")]
    const AUDIT_ARCH: u32 = 0xC000_00B7;
    #[cfg(not(any(target_arch = "x86_64", target_arch = "aarch64")))]
    compile_error!("the connect guard knows the seccomp ABI of x86_64 and aarch64 only");

    /// x32 syscalls on x86_64 carry this bit; aarch64 numbers never reach it.
    const X32_SYSCALL_BIT: u32 = 0x4000_0000;
    const BPF_LD_W_ABS: u16 = 0x20;
    const BPF_JEQ_K: u16 = 0x15;
    const BPF_JGE_K: u16 = 0x35;
    const BPF_RET_K: u16 = 0x06;
    /// `struct sockaddr_storage`: the kernel refuses longer addresses with `EINVAL`.
    const SOCKADDR_MAX: usize = 128;

    fn stmt(code: u16, k: u32) -> libc::sock_filter {
        libc::sock_filter {
            code,
            jt: 0,
            jf: 0,
            k,
        }
    }

    fn jump(code: u16, k: u32, jt: u8, jf: u8) -> libc::sock_filter {
        libc::sock_filter { code, jt, jf, k }
    }

    fn errno() -> i32 {
        std::io::Error::last_os_error()
            .raw_os_error()
            .unwrap_or(libc::EIO)
    }

    /// Installs the filter on the calling process (which must have `no_new_privs`, as
    /// landlock's `restrict_self` sets) and returns the listener the supervisor reads.
    pub fn install() -> std::io::Result<OwnedFd> {
        let mut filter = [
            stmt(BPF_LD_W_ABS, 4),                                         // 0: arch
            jump(BPF_JEQ_K, AUDIT_ARCH, 0, 7),                             // 1: foreign ABI -> 9
            stmt(BPF_LD_W_ABS, 0),                                         // 2: nr
            jump(BPF_JGE_K, X32_SYSCALL_BIT, 4, 0),                        // 3: x32 -> 8
            jump(BPF_JEQ_K, libc::SYS_connect as u32, 2, 0),               // 4: connect -> 7
            jump(BPF_JEQ_K, libc::SYS_io_uring_setup as u32, 2, 0),        // 5: io_uring -> 8
            stmt(BPF_RET_K, libc::SECCOMP_RET_ALLOW),                      // 6
            stmt(BPF_RET_K, libc::SECCOMP_RET_USER_NOTIF),                 // 7
            stmt(BPF_RET_K, libc::SECCOMP_RET_ERRNO | libc::EPERM as u32), // 8
            stmt(BPF_RET_K, libc::SECCOMP_RET_KILL_PROCESS),               // 9
        ];
        let prog = libc::sock_fprog {
            len: filter.len() as u16,
            filter: filter.as_mut_ptr(),
        };
        // SAFETY: prog points at a valid filter array that outlives the call.
        let fd = unsafe {
            libc::syscall(
                libc::SYS_seccomp,
                libc::SECCOMP_SET_MODE_FILTER,
                libc::SECCOMP_FILTER_FLAG_NEW_LISTENER,
                &prog as *const libc::sock_fprog,
            )
        };
        if fd < 0 {
            return Err(std::io::Error::last_os_error());
        }
        // SAFETY: the kernel returned a fresh descriptor (close-on-exec) that we now own.
        Ok(unsafe { OwnedFd::from_raw_fd(fd as RawFd) })
    }

    /// `pidfd_open(pid)` then `pidfd_getfd(fd)`: a duplicate of descriptor `fd` of process
    /// `pid` (the caller must be allowed to ptrace it: an ancestor, under Yama).
    pub(crate) fn take_fd(pid: i32, fd: i32) -> Result<OwnedFd, i32> {
        let pidfd = pidfd_open(pid)?;
        // SAFETY: integer arguments; pidfd is open.
        let got = unsafe { libc::syscall(libc::SYS_pidfd_getfd, pidfd.as_raw_fd(), fd, 0u32) };
        if got < 0 {
            return Err(errno());
        }
        // SAFETY: fresh descriptor from pidfd_getfd.
        Ok(unsafe { OwnedFd::from_raw_fd(got as RawFd) })
    }

    /// A pidfd for `tid`: the thread itself (`PIDFD_THREAD`, Linux 6.9), else its thread
    /// group leader (whose descriptor table threads share).
    fn pidfd_open(tid: i32) -> Result<OwnedFd, i32> {
        let open = |pid: i32, flags: libc::c_int| {
            // SAFETY: integer arguments.
            let fd = unsafe { libc::syscall(libc::SYS_pidfd_open, pid, flags) };
            if fd < 0 {
                Err(errno())
            } else {
                // SAFETY: fresh descriptor from pidfd_open.
                Ok(unsafe { OwnedFd::from_raw_fd(fd as RawFd) })
            }
        };
        match open(tid, libc::O_EXCL) {
            Ok(fd) => Ok(fd),
            Err(_) => {
                let tgid = std::fs::read_to_string(format!("/proc/{tid}/status"))
                    .ok()
                    .and_then(|s| {
                        s.lines()
                            .find_map(|l| l.strip_prefix("Tgid:"))
                            .and_then(|v| v.trim().parse::<i32>().ok())
                    })
                    .ok_or(libc::ESRCH)?;
                open(tgid, 0)
            }
        }
    }

    fn id_valid(listener: RawFd, id: u64) -> bool {
        let mut id = id;
        // SAFETY: id is a valid u64 the ioctl reads.
        unsafe {
            libc::ioctl(
                listener,
                libc::SECCOMP_IOCTL_NOTIF_ID_VALID as _,
                &mut id as *mut u64,
            ) == 0
        }
    }

    fn respond(listener: RawFd, id: u64, result: Result<i64, i32>) {
        let mut resp = libc::seccomp_notif_resp {
            id,
            val: 0,
            error: 0,
            flags: 0,
        };
        match result {
            Ok(v) => resp.val = v,
            Err(e) => resp.error = -e,
        }
        // SAFETY: resp is a valid, initialized response; ENOENT (the caller is gone or was
        // interrupted) needs nothing.
        unsafe {
            libc::ioctl(
                listener,
                libc::SECCOMP_IOCTL_NOTIF_SEND as _,
                &mut resp as *mut libc::seccomp_notif_resp,
            );
        }
    }

    /// Answers the filter's notifications until the listener fails. One thread per call: a
    /// blocking TCP connect must not hold up the others.
    pub fn supervise(listener: OwnedFd, policy: Arc<UnixPolicy>) {
        let listener = Arc::new(listener);
        loop {
            // SAFETY: the kernel requires a zeroed request; seccomp_notif is plain data.
            let mut req: libc::seccomp_notif = unsafe { std::mem::zeroed() };
            // SAFETY: req is a valid out-parameter of the size the ioctl expects.
            let rc = unsafe {
                libc::ioctl(
                    listener.as_raw_fd(),
                    libc::SECCOMP_IOCTL_NOTIF_RECV as _,
                    &mut req as *mut libc::seccomp_notif,
                )
            };
            if rc < 0 {
                match errno() {
                    libc::EINTR | libc::ENOENT => continue,
                    _ => return,
                }
            }
            let raw = listener.as_raw_fd();
            let (listener, policy) = (listener.clone(), policy.clone());
            let spawned = std::thread::Builder::new()
                .name("connect-guard".into())
                .spawn(move || {
                    let r = if req.data.nr as libc::c_long == libc::SYS_connect {
                        connect_for(listener.as_raw_fd(), &req, &policy)
                    } else {
                        Some(Err(libc::ENOSYS))
                    };
                    if let Some(r) = r {
                        respond(listener.as_raw_fd(), req.id, r);
                    }
                });
            if spawned.is_err() {
                respond(raw, req.id, Err(libc::EAGAIN));
            }
        }
    }

    /// Wrapper so the returned `Option` reads "no answer: the call is gone".
    fn connect_for(
        listener: RawFd,
        req: &libc::seccomp_notif,
        policy: &UnixPolicy,
    ) -> Option<Result<i64, i32>> {
        connect_inner(listener, req, policy).ok()
    }

    struct Gone;

    fn connect_inner(
        listener: RawFd,
        req: &libc::seccomp_notif,
        policy: &UnixPolicy,
    ) -> Result<Result<i64, i32>, Gone> {
        let tid = req.pid as i32;
        let sockfd = req.data.args[0] as i32;
        let len = req.data.args[2] as u32 as i32;
        if len < 0 || len as usize > SOCKADDR_MAX {
            return Ok(Err(libc::EINVAL));
        }
        let len = len as usize;
        let mut addr = [0u8; SOCKADDR_MAX];
        if len > 0 {
            let local = libc::iovec {
                iov_base: addr.as_mut_ptr().cast(),
                iov_len: len,
            };
            let remote = libc::iovec {
                iov_base: req.data.args[1] as *mut libc::c_void,
                iov_len: len,
            };
            // SAFETY: local points at our buffer of `len` bytes; the remote side is only read
            // by the kernel, with the caller's address-space checks.
            let n = unsafe { libc::process_vm_readv(tid, &local, 1, &remote, 1, 0) };
            if n != len as isize {
                return if id_valid(listener, req.id) {
                    Ok(Err(libc::EFAULT))
                } else {
                    Err(Gone)
                };
            }
        }
        let theirs = match take_fd(tid, sockfd) {
            Ok(fd) => fd,
            Err(e) => {
                return if id_valid(listener, req.id) {
                    Ok(Err(e))
                } else {
                    Err(Gone)
                };
            }
        };
        // The pid could have been reused between the notification and pidfd_open.
        if !id_valid(listener, req.id) {
            return Err(Gone);
        }
        let family = if len >= 2 {
            u16::from_ne_bytes([addr[0], addr[1]]) as i32
        } else {
            -1
        };
        if family != libc::AF_UNIX || len <= 2 {
            return Ok(raw_connect(theirs.as_raw_fd(), &addr[..len]));
        }
        let path = &addr[2..len];
        if path[0] == 0 {
            if policy.refuses_abstract(&path[1..]) {
                return Ok(Err(libc::EACCES));
            }
            return Ok(raw_connect(theirs.as_raw_fd(), &addr[..len]));
        }
        let end = path.iter().position(|b| *b == 0).unwrap_or(path.len());
        let path = &path[..end];
        let target: PathBuf = if path.first() == Some(&b'/') {
            PathBuf::from(std::ffi::OsStr::from_bytes(path))
        } else {
            Path::new(&format!("/proc/{tid}/cwd")).join(std::ffi::OsStr::from_bytes(path))
        };
        Ok(connect_path(theirs.as_raw_fd(), &target, policy))
    }

    /// Opens `target` (`O_PATH`, following symlinks as `connect` does), judges the inode it
    /// reached, and connects `sock` to that very inode through `/proc/self/fd/<n>`.
    fn connect_path(sock: RawFd, target: &Path, policy: &UnixPolicy) -> Result<i64, i32> {
        let c = std::ffi::CString::new(target.as_os_str().as_bytes()).map_err(|_| libc::EINVAL)?;
        // SAFETY: c is a valid C string.
        let fd = unsafe { libc::open(c.as_ptr(), libc::O_PATH | libc::O_CLOEXEC) };
        if fd < 0 {
            return Err(match errno() {
                // What connect(2) itself answers for a missing socket.
                libc::ENOENT => libc::ENOENT,
                e => e,
            });
        }
        // SAFETY: fresh descriptor from open.
        let fd = unsafe { OwnedFd::from_raw_fd(fd) };
        // SAFETY: zeroed stat is a valid out-parameter.
        let mut st: libc::stat = unsafe { std::mem::zeroed() };
        // SAFETY: fd is open; st is a valid out pointer.
        if unsafe { libc::fstat(fd.as_raw_fd(), &mut st) } != 0 {
            return Err(errno());
        }
        if st.st_mode & libc::S_IFMT != libc::S_IFSOCK {
            return Err(libc::ECONNREFUSED);
        }
        let via = format!("/proc/self/fd/{}", fd.as_raw_fd());
        let real = std::fs::read_link(&via).map_err(|_| libc::EACCES)?;
        if policy.refuses_path(&real, Some((st.st_dev, st.st_ino))) {
            return Err(libc::EACCES);
        }
        // SAFETY: zeroed sockaddr_un is valid; the path fits (well under 108 bytes).
        let mut sun: libc::sockaddr_un = unsafe { std::mem::zeroed() };
        sun.sun_family = libc::AF_UNIX as libc::sa_family_t;
        for (d, s) in sun.sun_path.iter_mut().zip(via.as_bytes()) {
            *d = *s as libc::c_char;
        }
        let len = std::mem::size_of::<libc::sa_family_t>() + via.len() + 1;
        // SAFETY: sun is a valid sockaddr_un of at least `len` bytes; sock is open.
        let rc = unsafe {
            libc::connect(
                sock,
                (&sun as *const libc::sockaddr_un).cast(),
                len as libc::socklen_t,
            )
        };
        if rc == 0 { Ok(0) } else { Err(errno()) }
    }

    /// The landlock trampoline (`tandem-shim __landlock-exec`): forks; the child applies the
    /// landlock ruleset and the connect filter, hands the filter's listener to the parent and
    /// execs `program`; the parent stays outside, supervises the child's `connect(2)` calls
    /// and ends the way the child ends (exit code or signal). Returns only on failure, with
    /// the message for the shim log; the program never runs unconfined.
    ///
    /// The parent is a child subreaper, so whatever the harness orphans stays its descendant
    /// (Yama `ptrace_scope=1` lets it read only its descendants). It ignores the job-control
    /// and termination signals the shim and the terminal send to the whole process group: the
    /// harness gets them itself and the parent follows it out.
    pub fn sandboxed_exec(
        spec: &crate::sandbox::SandboxSpec,
        program: &std::ffi::OsStr,
        args: &[std::ffi::OsString],
    ) -> String {
        use std::io::{Read, Write};
        let policy = Arc::new(UnixPolicy::from_spec(spec));
        let (mut ours, mut theirs) = match std::os::unix::net::UnixStream::pair() {
            Ok(p) => p,
            Err(e) => return format!("socketpair: {e}"),
        };
        // SAFETY: this process is single-threaded here (the trampoline runs before any
        // runtime or thread starts), so the child may do anything after fork.
        let pid = unsafe { libc::fork() };
        if pid < 0 {
            return format!("fork: {}", std::io::Error::last_os_error());
        }
        if pid == 0 {
            drop(ours);
            let fail = |msg: String| -> ! {
                eprintln!("tandem-shim sandbox: {msg}");
                std::process::exit(126);
            };
            if let Err(e) = crate::sandbox::landlock::restrict_self(spec) {
                fail(format!("landlock: {e}"));
            }
            let listener = match install() {
                Ok(l) => l,
                Err(e) => fail(format!("seccomp connect filter: {e}")),
            };
            let n = listener.as_raw_fd().to_le_bytes();
            let mut ack = [0u8; 1];
            if theirs.write_all(&n).is_err() || theirs.read_exact(&mut ack).is_err() || ack[0] != 1
            {
                fail("the connect guard did not take the listener".into());
            }
            drop(listener);
            drop(theirs);
            use std::os::unix::process::CommandExt;
            let err = std::process::Command::new(program).args(args).exec();
            fail(format!("exec {}: {err}", program.to_string_lossy()));
        }
        drop(theirs);
        let mut n = [0u8; 4];
        let listener = match ours.read_exact(&mut n) {
            Ok(()) => take_fd(pid, i32::from_le_bytes(n)),
            Err(_) => Err(libc::EPIPE),
        };
        let _ = ours.write_all(&[u8::from(listener.is_ok())]);
        drop(ours);
        let listener = listener.ok();
        // SAFETY: prctl and signal with integer arguments.
        unsafe {
            libc::prctl(libc::PR_SET_CHILD_SUBREAPER, 1, 0, 0, 0);
            for sig in [
                libc::SIGINT,
                libc::SIGTERM,
                libc::SIGHUP,
                libc::SIGQUIT,
                libc::SIGTSTP,
                libc::SIGTTIN,
                libc::SIGTTOU,
                libc::SIGPIPE,
            ] {
                libc::signal(sig, libc::SIG_IGN);
            }
        }
        if let Some(l) = listener {
            let _ = std::thread::Builder::new()
                .name("connect-guard".into())
                .spawn(move || supervise(l, policy));
        }
        // Without a listener the child failed before exec (it exits 126): wait for it.
        loop {
            let mut status = 0;
            // SAFETY: status is a valid out pointer.
            let got = unsafe { libc::waitpid(-1, &mut status, 0) };
            if got < 0 {
                if errno() == libc::EINTR {
                    continue;
                }
                return format!("waitpid: {}", std::io::Error::last_os_error());
            }
            if got != pid {
                continue; // an adopted orphan
            }
            if libc::WIFEXITED(status) {
                std::process::exit(libc::WEXITSTATUS(status));
            }
            if libc::WIFSIGNALED(status) {
                let sig = libc::WTERMSIG(status);
                // SAFETY: restoring the default action and re-raising, integer arguments.
                unsafe {
                    libc::signal(sig, libc::SIG_DFL);
                    libc::kill(libc::getpid(), sig);
                }
                std::process::exit(128 + sig);
            }
        }
    }

    fn raw_connect(sock: RawFd, addr: &[u8]) -> Result<i64, i32> {
        // SAFETY: addr is a readable buffer of addr.len() bytes; sock is open.
        let rc = unsafe {
            libc::connect(
                sock,
                if addr.is_empty() {
                    std::ptr::null()
                } else {
                    addr.as_ptr().cast()
                },
                addr.len() as libc::socklen_t,
            )
        };
        if rc == 0 { Ok(0) } else { Err(errno()) }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::sandbox::SandboxBackend;

    fn spec() -> SandboxSpec {
        SandboxSpec {
            backend: SandboxBackend::Landlock,
            deny: vec!["/h/.tandem".into()],
            deny_connect: vec!["/h/.tandem/run/daemon.sock".into()],
            writable: vec![],
            required: true,
            readable: vec![],
            read_only: vec![],
            deny_unix: vec!["/run/user/7".into(), "/tmp/tmux-7".into()],
            allow_unix: vec!["/run/user/7/gnupg".into(), "/run/user/7/keyring/ssh".into()],
            deny_abstract: vec!["/tmp/dbus-abc".into()],
        }
    }

    #[test]
    fn the_policy_refuses_session_sockets_but_keeps_the_agents() {
        let p = UnixPolicy::from_spec(&spec());
        for refused in [
            "/run/user/7/bus",
            "/run/user/7/systemd/private",
            "/tmp/tmux-7/default",
            "/h/.tandem/run/daemon.sock",
            "/h/.tandem/run/claude/shims/x.sock",
            "/run/user/7/keyring/control",
        ] {
            assert!(p.refuses_path(Path::new(refused), None), "{refused}");
        }
        for allowed in [
            "/run/user/7/gnupg/S.gpg-agent",
            "/run/user/7/keyring/ssh",
            "/tmp/pytest-sock/x.sock",
            "/run/user/70/bus",
        ] {
            assert!(!p.refuses_path(Path::new(allowed), None), "{allowed}");
        }
        assert!(p.refuses_abstract(b"/tmp/dbus-abc"));
        assert!(p.refuses_abstract(b"/tmp/dbus-abc\0\0"));
        assert!(!p.refuses_abstract(b"/tmp/.X11-unix/X0"));
    }

    #[test]
    fn a_hard_link_to_the_daemon_socket_is_the_daemon_socket() {
        let mut s = spec();
        let dir = tempfile::tempdir().unwrap();
        let f = dir.path().join("sock");
        std::fs::write(&f, "").unwrap();
        s.deny_connect = vec![f.clone()];
        let p = UnixPolicy::from_spec(&s);
        use std::os::unix::fs::MetadataExt;
        let m = std::fs::metadata(&f).unwrap();
        assert!(p.refuses_path(Path::new("/elsewhere/link"), Some((m.dev(), m.ino()))));
    }
}
