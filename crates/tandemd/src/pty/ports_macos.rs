//! macOS port detection (SPEC §8): the same process trees as on Linux, walked with libproc's
//! `proc_listchildpids`, and their listening TCP sockets from `lsof` (as T3's scanner does,
//! `~/ref/t3code/apps/server/src/preview/PortScanner.ts`).
//!
//! `proc_pidfdinfo(PROC_PIDFDSOCKETINFO)` would avoid the `lsof` process, but its
//! `socket_fdinfo` struct is not in the `libc` crate and would have to be mirrored by hand
//! from `<sys/proc_info.h>`, which cannot be checked without a Mac. `lsof` ships with macOS.
//!
//! Only std and libc here, so the module can be compile-checked for `aarch64-apple-darwin`
//! on its own (`crates/tandemd/tests/macos_ports_check.sh`; a full `cargo check` for that
//! target needs a macOS C toolchain for ring and zstd-sys). Every macOS-only line of port
//! detection is in this file: `ports.rs` reaches it through [`ProcSource`] and [`Libproc`],
//! which exist on every platform so that the call sites type-check on Linux too. The output
//! parser and the attribution in `ports::scan_source` are unit-tested on Linux.
#![allow(unsafe_code)]

/// Where the macOS scan gets its process facts; a fake in tests.
pub(crate) trait ProcSource {
    /// `(pid, root pid)` for every process under `roots`, roots included.
    fn descendants(&self, roots: &[u32]) -> Vec<(u32, u32)>;
    /// NUL-separated environment entries.
    fn environ(&self, pid: u32) -> Option<Vec<u8>>;
    /// Every loopback or wildcard TCP listener of the user's processes, with its process (one
    /// `lsof` run). Not limited to the trees: a server that left its tree is attributed by
    /// environment.
    fn listeners(&self) -> Vec<LsofListener>;
}

/// The real source: libproc, `sysctl` and `lsof` on macOS; empty elsewhere (never called).
#[derive(Debug, Clone, Copy)]
pub(crate) struct Libproc;

impl ProcSource for Libproc {
    fn descendants(&self, roots: &[u32]) -> Vec<(u32, u32)> {
        #[cfg(target_os = "macos")]
        return descendants(roots);
        #[cfg(not(target_os = "macos"))]
        {
            let _ = roots;
            Vec::new()
        }
    }
    fn environ(&self, pid: u32) -> Option<Vec<u8>> {
        #[cfg(target_os = "macos")]
        return environ(pid);
        #[cfg(not(target_os = "macos"))]
        {
            let _ = pid;
            None
        }
    }
    fn listeners(&self) -> Vec<LsofListener> {
        #[cfg(target_os = "macos")]
        return listeners();
        #[cfg(not(target_os = "macos"))]
        Vec::new()
    }
}

/// A listening socket `lsof` reported.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LsofListener {
    pub pid: u32,
    pub comm: String,
    pub host: String,
    pub port: u16,
}

/// Loopback or wildcard hosts, as `lsof -n` prints them.
fn local_host(host: &str) -> Option<&'static str> {
    match host {
        "*" | "0.0.0.0" => Some("0.0.0.0"),
        "127.0.0.1" => Some("127.0.0.1"),
        "[::]" => Some("::"),
        "[::1]" => Some("::1"),
        "[::ffff:127.0.0.1]" => Some("127.0.0.1"),
        _ => None,
    }
}

/// Parses `lsof -nP -a -iTCP -sTCP:LISTEN -p <pids> -Fpcn` output: `p<pid>` starts a process,
/// `c<command>` names it, and each `n<host>:<port>` is one listening socket.
pub fn parse_lsof(out: &str) -> Vec<LsofListener> {
    let mut found = Vec::new();
    let mut pid = None;
    let mut comm = String::new();
    for line in out.lines() {
        let Some(tag) = line.chars().next() else {
            continue;
        };
        let rest = &line[tag.len_utf8()..];
        match tag {
            'p' => {
                pid = rest.parse::<u32>().ok();
                comm.clear();
            }
            'c' => comm = rest.to_owned(),
            'n' => {
                let (Some(pid), Some((host, port))) = (pid, rest.rsplit_once(':')) else {
                    continue;
                };
                let (Some(host), Ok(port)) = (local_host(host), port.parse::<u16>()) else {
                    continue;
                };
                if port == 0 {
                    continue;
                }
                found.push(LsofListener {
                    pid,
                    comm: comm.clone(),
                    host: host.to_owned(),
                    port,
                });
            }
            _ => {}
        }
    }
    found
}

/// The `TANDEM_PTY_ID` / `TANDEM_THREAD_ID`-style values in a `KERN_PROCARGS2` buffer:
/// `argc` (native-endian i32), the exec path, NUL padding, `argc` arguments, then the
/// environment, each NUL-terminated. Returns the environment entries.
pub fn procargs_env(buf: &[u8]) -> Vec<&[u8]> {
    if buf.len() < 4 {
        return Vec::new();
    }
    let argc = i32::from_ne_bytes([buf[0], buf[1], buf[2], buf[3]]).max(0) as usize;
    let mut rest = &buf[4..];
    // Exec path, then any run of NULs.
    let Some(end) = rest.iter().position(|b| *b == 0) else {
        return Vec::new();
    };
    rest = &rest[end..];
    let start = rest.iter().position(|b| *b != 0).unwrap_or(rest.len());
    rest = &rest[start..];
    let mut parts = rest.split(|b| *b == 0);
    for _ in 0..argc {
        if parts.next().is_none() {
            return Vec::new();
        }
    }
    parts.take_while(|e| !e.is_empty()).collect()
}

/// A process's environment (`sysctl KERN_PROCARGS2`), NUL-separated like Linux's `environ`.
/// Readable for the user's own processes only.
#[cfg(target_os = "macos")]
pub fn environ(pid: u32) -> Option<Vec<u8>> {
    let mut mib = [libc::CTL_KERN, libc::KERN_PROCARGS2, pid as libc::c_int];
    let mut size: libc::size_t = 0;
    // SAFETY: a size query (null buffer) on a valid mib.
    let rc = unsafe {
        libc::sysctl(
            mib.as_mut_ptr(),
            3,
            std::ptr::null_mut(),
            &mut size,
            std::ptr::null_mut(),
            0,
        )
    };
    if rc != 0 || size == 0 {
        return None;
    }
    let mut buf = vec![0u8; size];
    // SAFETY: `buf` is valid for `size` bytes, which sysctl updates to what it wrote.
    let rc = unsafe {
        libc::sysctl(
            mib.as_mut_ptr(),
            3,
            buf.as_mut_ptr().cast(),
            &mut size,
            std::ptr::null_mut(),
            0,
        )
    };
    if rc != 0 {
        return None;
    }
    buf.truncate(size);
    Some(procargs_env(&buf).join(&0u8))
}

/// Direct children of `pid` (libproc).
#[cfg(target_os = "macos")]
pub fn children(pid: u32) -> Vec<u32> {
    let mut buf: Vec<libc::pid_t> = vec![0; 256];
    loop {
        let bytes = (buf.len() * std::mem::size_of::<libc::pid_t>()) as libc::c_int;
        // SAFETY: the buffer is valid for `bytes` bytes; libproc writes at most that many.
        let n =
            unsafe { libc::proc_listchildpids(pid as libc::pid_t, buf.as_mut_ptr().cast(), bytes) };
        if n <= 0 {
            return Vec::new();
        }
        // Older systems return a count, newer ones bytes; both fit when below capacity.
        let count = (n as usize).min(buf.len());
        if count < buf.len() || buf.len() >= 65_536 {
            return buf[..count]
                .iter()
                .filter(|p| **p > 0)
                .map(|p| *p as u32)
                .collect();
        }
        buf.resize(buf.len() * 4, 0);
    }
}

/// Every process under `roots` (roots included), by walking `proc_listchildpids`.
#[cfg(target_os = "macos")]
pub fn descendants(roots: &[u32]) -> Vec<(u32, u32)> {
    let mut out = Vec::new();
    let mut seen = std::collections::HashSet::new();
    for &root in roots {
        let mut stack = vec![root];
        while let Some(p) = stack.pop() {
            if !seen.insert(p) {
                continue;
            }
            out.push((p, root));
            stack.extend(children(p));
        }
    }
    out
}

/// Listening TCP sockets of the user's processes, from one `lsof` run.
#[cfg(target_os = "macos")]
pub fn listeners() -> Vec<LsofListener> {
    // SAFETY: getuid(2) cannot fail and touches no memory.
    let uid = unsafe { libc::getuid() };
    let out = std::process::Command::new("/usr/sbin/lsof")
        .args(["-nP", "-a", "-iTCP", "-sTCP:LISTEN", "-Fpcn", "-u"])
        .arg(uid.to_string())
        .stdin(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .output();
    match out {
        // lsof exits 1 when nothing matched.
        Ok(o) => parse_lsof(&String::from_utf8_lossy(&o.stdout)),
        Err(_) => Vec::new(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_lsof_field_output() {
        let out = "p501\ncnode\nf23\nn127.0.0.1:5173\nf24\nn[::1]:5173\n\
                   p777\ncpython3.12\nf3\nn*:8000\nf4\nn10.0.0.2:9000\np900\ncx\nn[::]:0\n";
        let got = parse_lsof(out);
        assert_eq!(
            got,
            vec![
                LsofListener {
                    pid: 501,
                    comm: "node".into(),
                    host: "127.0.0.1".into(),
                    port: 5173
                },
                LsofListener {
                    pid: 501,
                    comm: "node".into(),
                    host: "::1".into(),
                    port: 5173
                },
                LsofListener {
                    pid: 777,
                    comm: "python3.12".into(),
                    host: "0.0.0.0".into(),
                    port: 8000
                },
            ]
        );
        assert!(parse_lsof("").is_empty());
    }

    #[test]
    fn procargs_environment() {
        let mut buf = 2i32.to_ne_bytes().to_vec();
        buf.extend_from_slice(b"/usr/bin/node\0\0\0node\0vite\0A=1\0TANDEM_THREAD_ID=x\0\0junk");
        assert_eq!(
            procargs_env(&buf),
            vec![b"A=1".as_slice(), b"TANDEM_THREAD_ID=x".as_slice()]
        );
        assert!(procargs_env(&[1, 0]).is_empty());
    }
}
