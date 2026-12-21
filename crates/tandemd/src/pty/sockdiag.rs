//! Listening TCP sockets from the kernel's `NETLINK_SOCK_DIAG` interface (`inet_diag`, the
//! source `ss -ltn` uses): one dump per address family, filtered in the kernel to the LISTEN
//! state, so the cost scales with the listeners rather than every socket on the box. Reading
//! `/proc/net/tcp{,6}` instead formats every TCP socket in text on each scan (about 20 ms of
//! system time on a busy box, docs/perf/integration-perf.md).
//!
//! The socket, send and receive are plain syscalls with no safe std wrapper (std has no
//! `AF_NETLINK`); replies are parsed from bytes without `unsafe`.
#![allow(unsafe_code)]

use std::io;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};

use super::ports::Listener;

const SOCK_DIAG_BY_FAMILY: u16 = 20;
const NLM_F_REQUEST: u16 = 0x1;
const NLM_F_DUMP: u16 = 0x300;
const NLMSG_ERROR: u16 = 2;
const NLMSG_DONE: u16 = 3;
const TCP_LISTEN: u32 = 10;
const NLMSG_HDR: usize = 16;
/// `struct inet_diag_req_v2`: family, protocol, ext, pad, states, then a 48-byte sockid.
const REQ_LEN: usize = 56;
/// `struct inet_diag_msg`: family, state, timer, retrans, 48-byte sockid, expires, rqueue,
/// wqueue, uid, inode.
const MSG_LEN: usize = 72;

fn request(family: u8, seq: u32) -> Vec<u8> {
    let len = (NLMSG_HDR + REQ_LEN) as u32;
    let mut b = Vec::with_capacity(len as usize);
    b.extend_from_slice(&len.to_ne_bytes());
    b.extend_from_slice(&SOCK_DIAG_BY_FAMILY.to_ne_bytes());
    b.extend_from_slice(&(NLM_F_REQUEST | NLM_F_DUMP).to_ne_bytes());
    b.extend_from_slice(&seq.to_ne_bytes());
    b.extend_from_slice(&0u32.to_ne_bytes());
    b.push(family);
    b.push(libc::IPPROTO_TCP as u8);
    b.push(0); // no extensions
    b.push(0);
    b.extend_from_slice(&(1u32 << TCP_LISTEN).to_ne_bytes());
    b.resize(len as usize, 0); // wildcard sockid
    b
}

/// Loopback or wildcard, as [`super::ports::parse_proc_net_tcp`] names them; `None` for any
/// other address (a server bound to one interface is not offered).
fn host(family: u8, addr: &[u8]) -> Option<&'static str> {
    let v4 = |a: &[u8]| match a {
        [0, 0, 0, 0] => Some("0.0.0.0"),
        [127, 0, 0, 1] => Some("127.0.0.1"),
        _ => None,
    };
    if family == libc::AF_INET as u8 {
        return v4(&addr[..4]);
    }
    match addr {
        [0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0] => Some("::"),
        [0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 1] => Some("::1"),
        [0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0xff, 0xff, rest @ ..] => v4(rest),
        _ => None,
    }
}

/// Parses one reply datagram. `Ok(true)` once the dump is done.
fn parse(buf: &[u8], seq: u32, out: &mut Vec<Listener>) -> io::Result<bool> {
    let mut off = 0;
    while off + NLMSG_HDR <= buf.len() {
        let u32_at = |o: usize| u32::from_ne_bytes(buf[o..o + 4].try_into().unwrap());
        let len = u32_at(off) as usize;
        let ty = u16::from_ne_bytes([buf[off + 4], buf[off + 5]]);
        if len < NLMSG_HDR || off + len > buf.len() {
            return Err(io::Error::other("truncated sock_diag reply"));
        }
        if u32_at(off + 8) == seq {
            match ty {
                NLMSG_DONE => return Ok(true),
                NLMSG_ERROR => {
                    let errno = i32::from_ne_bytes(buf[off + 16..off + 20].try_into().unwrap());
                    return Err(io::Error::from_raw_os_error(-errno));
                }
                SOCK_DIAG_BY_FAMILY if len >= NLMSG_HDR + MSG_LEN => {
                    let m = &buf[off + NLMSG_HDR..off + NLMSG_HDR + MSG_LEN];
                    let family = m[0];
                    let port = u16::from_be_bytes([m[4], m[5]]);
                    let uid = u32::from_ne_bytes(m[64..68].try_into().unwrap());
                    let inode = u64::from(u32::from_ne_bytes(m[68..72].try_into().unwrap()));
                    if let Some(h) = host(family, &m[8..24])
                        && port != 0
                        && inode != 0
                    {
                        out.push(Listener {
                            port,
                            host: h.to_owned(),
                            inode,
                            uid: Some(uid),
                        });
                    }
                }
                _ => {}
            }
        }
        // Messages are 4-byte aligned.
        off += (len + 3) & !3;
    }
    Ok(false)
}

/// Every loopback or wildcard TCP listener in this network namespace, IPv4 and IPv6.
pub fn tcp_listeners() -> io::Result<Vec<Listener>> {
    // SAFETY: plain socket(2); the returned descriptor is owned below.
    let fd = unsafe {
        libc::socket(
            libc::AF_NETLINK,
            libc::SOCK_DGRAM | libc::SOCK_CLOEXEC,
            libc::NETLINK_SOCK_DIAG,
        )
    };
    if fd < 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: `fd` is a fresh descriptor nothing else owns.
    let fd = unsafe { OwnedFd::from_raw_fd(fd) };
    let mut out = Vec::new();
    let mut buf = vec![0u8; 32 * 1024];
    for (seq, family) in [(1u32, libc::AF_INET), (2, libc::AF_INET6)] {
        let req = request(family as u8, seq);
        // SAFETY: `req` is valid for its length; the kernel is the default destination.
        let sent = unsafe { libc::send(fd.as_raw_fd(), req.as_ptr().cast(), req.len(), 0) };
        if sent < 0 {
            return Err(io::Error::last_os_error());
        }
        loop {
            // SAFETY: `buf` is valid for writes of its length.
            let n = unsafe { libc::recv(fd.as_raw_fd(), buf.as_mut_ptr().cast(), buf.len(), 0) };
            if n < 0 {
                let e = io::Error::last_os_error();
                if e.kind() == io::ErrorKind::Interrupted {
                    continue;
                }
                return Err(e);
            }
            if n == 0 || parse(&buf[..n as usize], seq, &mut out)? {
                break;
            }
        }
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The kernel's answer matches `/proc/net/tcp` for a listener this test opens: port, host,
    /// inode and owner.
    #[test]
    fn finds_a_fresh_listener_like_proc_net_tcp() {
        let l4 = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let l6 = std::net::TcpListener::bind("[::1]:0").ok();
        let got = tcp_listeners().expect("sock_diag");
        let port = l4.local_addr().unwrap().port();
        let mine = got
            .iter()
            .find(|l| l.port == port && l.host == "127.0.0.1")
            .unwrap_or_else(|| panic!("{port} not in {got:?}"));
        let proc: Vec<Listener> = super::super::ports::parse_proc_net_tcp(
            &std::fs::read_to_string("/proc/net/tcp").unwrap(),
        );
        let from_proc = proc.iter().find(|l| l.port == port).unwrap();
        assert_eq!(mine.inode, from_proc.inode);
        assert_eq!(mine.uid, from_proc.uid);
        use std::os::unix::fs::MetadataExt;
        assert_eq!(
            mine.uid,
            Some(std::fs::metadata("/proc/self").unwrap().uid())
        );
        if let Some(l6) = l6 {
            let p6 = l6.local_addr().unwrap().port();
            assert!(
                got.iter().any(|l| l.port == p6 && l.host == "::1"),
                "{got:?}"
            );
        }
        // Connected (non-listening) sockets are filtered out in the kernel.
        let c = std::net::TcpStream::connect(("127.0.0.1", port)).unwrap();
        let local = c.local_addr().unwrap().port();
        assert!(!tcp_listeners().unwrap().iter().any(|l| l.port == local));
    }

    #[test]
    fn hosts_match_the_proc_parser() {
        let af4 = libc::AF_INET as u8;
        let af6 = libc::AF_INET6 as u8;
        let mut a = [0u8; 16];
        assert_eq!(host(af4, &a), Some("0.0.0.0"));
        assert_eq!(host(af6, &a), Some("::"));
        a[15] = 1;
        assert_eq!(host(af6, &a), Some("::1"));
        a[..4].copy_from_slice(&[127, 0, 0, 1]);
        assert_eq!(host(af4, &a), Some("127.0.0.1"));
        assert_eq!(
            host(af4, &[10, 0, 0, 1, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0]),
            None
        );
        let mapped = [0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0xff, 0xff, 127, 0, 0, 1];
        assert_eq!(host(af6, &mapped), Some("127.0.0.1"));
        let doc = [0x20, 0x01, 0x0d, 0xb8, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 1];
        assert_eq!(host(af6, &doc), None);
    }
}
