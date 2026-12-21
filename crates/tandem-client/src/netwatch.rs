//! Network changes on the client (M5 §15.8): a phone moving from Wi-Fi to cellular, joining the
//! home network, or Tailscale coming up. A TCP session on an address that went away can sit
//! silent until the 30 s dead timer; a better route that just became reachable would wait for
//! the next 30 s probe. The native shells watch this machine's usable addresses instead and,
//! when the set changes and settles, end the current session at once so the reconnect (resume
//! plus `op_id` re-send, exactly once) races the routes again from the top.
//!
//! Only changes that can matter count: container/VM bridges are ignored (a `docker compose up`
//! on a desktop is not a network change), and an IPv6 global address counts by its /64, so
//! privacy addresses regenerating on macOS/iOS change nothing. A settled change that only
//! *added* addresses ends the session only when a higher-priority route now answers (the shell
//! checks that); one that removed an address ends it at once, since the socket may sit on it.
//!
//! Polling `getifaddrs(3)` every couple of seconds is cheap, needs no platform plugin and no
//! entitlement, and sees every kind of change (Wi-Fi, cellular, VPN/Tailscale tunnels).
#![allow(unsafe_code)]

use std::net::IpAddr;
use std::time::Duration;

/// How often the shells look at the addresses.
pub const POLL: Duration = Duration::from_secs(2);
/// How long a new set must hold before it counts (a handoff changes addresses in steps).
pub const SETTLE: Duration = Duration::from_secs(1);

/// The addresses a route could leave from: everything up except loopback, link-local and
/// virtual bridges, IPv6 global addresses reduced to their /64, sorted (interface name,
/// address). Empty where the platform cannot list them.
pub fn usable_addrs() -> Vec<(String, IpAddr)> {
    normalize(raw_addrs())
}

fn normalize(raw: Vec<(String, IpAddr)>) -> Vec<(String, IpAddr)> {
    let mut out: Vec<(String, IpAddr)> = raw
        .into_iter()
        .filter(|(name, ip)| usable(*ip) && !is_virtual_iface(name))
        .map(|(name, ip)| (name, prefix_of(ip)))
        .collect();
    out.sort();
    out.dedup();
    out
}

/// An IPv6 global address by its /64 (temporary addresses share it); everything else as is.
fn prefix_of(ip: IpAddr) -> IpAddr {
    match ip {
        IpAddr::V6(v6) if (v6.segments()[0] & 0xe000) == 0x2000 => IpAddr::V6(
            std::net::Ipv6Addr::from(u128::from(v6) & !((1u128 << 64) - 1)),
        ),
        other => other,
    }
}

/// Container, VM and overlay plumbing on a desktop (Docker/Podman/libvirt/VMware/VirtualBox
/// bridges, veth pairs, Kubernetes CNI devices, macOS `bridge1xx`): never a route's way out.
pub fn is_virtual_iface(name: &str) -> bool {
    const PREFIXES: &[&str] = &[
        "docker", "br-", "veth", "cni", "flannel", "cali", "cilium", "lxc", "lxd", "virbr", "vnet",
        "podman", "vmnet", "vboxnet", "weave", "vxlan", "kube", "bridge1", "incusbr",
    ];
    let n = name.to_ascii_lowercase();
    PREFIXES.iter().any(|p| n.starts_with(p))
}

/// Whether `after` lost any address `before` had (the current socket may have been on it).
pub fn lost_any(before: &[(String, IpAddr)], after: &[(String, IpAddr)]) -> bool {
    before.iter().any(|a| !after.contains(a))
}

fn usable(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(v4) => !(v4.is_loopback() || v4.is_link_local() || v4.is_unspecified()),
        IpAddr::V6(v6) => {
            !(v6.is_loopback() || v6.is_unspecified() || (v6.segments()[0] & 0xffc0) == 0xfe80)
        }
    }
}

#[cfg(unix)]
fn raw_addrs() -> Vec<(String, IpAddr)> {
    use std::net::{Ipv4Addr, Ipv6Addr};
    let mut out = Vec::new();
    let mut head: *mut libc::ifaddrs = std::ptr::null_mut();
    // SAFETY: getifaddrs fills `head` with a list freed below; we read only through pointers
    // the list owns while it is alive.
    if unsafe { libc::getifaddrs(&mut head) } != 0 {
        return out;
    }
    let mut cur = head;
    while !cur.is_null() {
        // SAFETY: `cur` is a node of the live list.
        let ifa = unsafe { &*cur };
        cur = ifa.ifa_next;
        let up = (ifa.ifa_flags & libc::IFF_UP as libc::c_uint) != 0;
        if !up || ifa.ifa_addr.is_null() || ifa.ifa_name.is_null() {
            continue;
        }
        // SAFETY: a NUL-terminated name owned by the list.
        let name = unsafe { std::ffi::CStr::from_ptr(ifa.ifa_name) }
            .to_string_lossy()
            .into_owned();
        // SAFETY: non-null sockaddr whose family names its type.
        let family = i32::from(unsafe { (*ifa.ifa_addr).sa_family });
        let ip = if family == libc::AF_INET {
            // SAFETY: AF_INET is a sockaddr_in.
            let sin = unsafe { &*(ifa.ifa_addr as *const libc::sockaddr_in) };
            IpAddr::V4(Ipv4Addr::from(u32::from_be(sin.sin_addr.s_addr)))
        } else if family == libc::AF_INET6 {
            // SAFETY: AF_INET6 is a sockaddr_in6.
            let sin6 = unsafe { &*(ifa.ifa_addr as *const libc::sockaddr_in6) };
            IpAddr::V6(Ipv6Addr::from(sin6.sin6_addr.s6_addr))
        } else {
            continue;
        };
        out.push((name, ip));
    }
    // SAFETY: `head` came from a successful getifaddrs.
    unsafe { libc::freeifaddrs(head) };
    out
}

#[cfg(not(unix))]
fn raw_addrs() -> Vec<(String, IpAddr)> {
    Vec::new()
}

/// Resolves with the new set once `source()` differs from `start` and the new value holds for
/// `settle` (polled every `poll`). Never resolves while nothing changes, or when `source`
/// lists nothing at all (a platform without `getifaddrs`, or no network yet: the dead timer
/// covers that).
pub async fn changed_from<F>(
    start: Vec<(String, IpAddr)>,
    poll: Duration,
    settle: Duration,
    source: F,
) -> Vec<(String, IpAddr)>
where
    F: Fn() -> Vec<(String, IpAddr)>,
{
    loop {
        tokio::time::sleep(poll).await;
        let now = source();
        if now == start || (now.is_empty() && start.is_empty()) {
            continue;
        }
        tokio::time::sleep(settle).await;
        let again = source();
        if again == now {
            tracing::info!(before = start.len(), after = again.len(), "network changed");
            return again;
        }
    }
}

/// [`changed_from`] on this machine's addresses with the default timings.
pub async fn network_changed(start: Vec<(String, IpAddr)>) -> Vec<(String, IpAddr)> {
    changed_from(start, POLL, SETTLE, usable_addrs).await
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::{Arc, Mutex};

    fn a(name: &str, ip: &str) -> (String, IpAddr) {
        (name.into(), ip.parse().unwrap())
    }

    #[test]
    fn loopback_and_link_local_never_count() {
        assert!(!usable("127.0.0.1".parse().unwrap()));
        assert!(!usable("169.254.3.4".parse().unwrap()));
        assert!(!usable("fe80::1".parse().unwrap()));
        assert!(usable("192.168.1.2".parse().unwrap()));
        assert!(usable("100.101.102.103".parse().unwrap()));
        assert!(usable("2001:db8::1".parse().unwrap()));
        assert!(usable_addrs().iter().all(|(_, ip)| !ip.is_loopback()));
    }

    #[test]
    fn bridges_and_privacy_addresses_never_count() {
        let base = vec![a("en0", "192.168.1.2"), a("en0", "2001:db8:1:2::aaaa")];
        // A Docker bridge appearing and a new temporary IPv6 address: the same network.
        let later = vec![
            a("en0", "192.168.1.2"),
            a("en0", "2001:db8:1:2:9f3c::1"),
            a("docker0", "172.17.0.1"),
            a("br-1234", "172.18.0.1"),
            a("vmnet8", "192.168.150.1"),
        ];
        assert_eq!(normalize(base.clone()), normalize(later));
        // A new /64 (another network) or a lost address does count.
        let moved = vec![a("en0", "192.168.1.2"), a("en0", "2001:db8:9:9::1")];
        assert_ne!(normalize(base.clone()), normalize(moved));
        let n = normalize(base);
        assert!(!lost_any(
            &n,
            &[n.clone(), vec![a("utun4", "100.64.0.9")]].concat()
        ));
        assert!(lost_any(&n, &n[..1]));
    }

    #[tokio::test(start_paused = true)]
    async fn a_change_counts_once_it_settles() {
        let wifi = vec![a("en0", "192.168.1.2"), a("utun3", "100.100.1.1")];
        let cell = vec![a("pdp_ip0", "10.20.30.40"), a("utun3", "100.100.1.1")];
        let cur = Arc::new(Mutex::new(wifi.clone()));
        let src = {
            let cur = cur.clone();
            move || cur.lock().unwrap().clone()
        };
        let watch = tokio::spawn(changed_from(
            wifi.clone(),
            Duration::from_secs(2),
            Duration::from_secs(1),
            src,
        ));
        // Polls land on even seconds; change things between them.
        tokio::time::sleep(Duration::from_millis(9500)).await;
        assert!(!watch.is_finished(), "nothing changed");
        // A flap that reverts within the settle time does not count.
        *cur.lock().unwrap() = vec![a("utun3", "100.100.1.1")];
        tokio::time::sleep(Duration::from_millis(1000)).await; // 10.5: seen, settling
        *cur.lock().unwrap() = wifi.clone();
        tokio::time::sleep(Duration::from_secs(5)).await;
        assert!(!watch.is_finished(), "flap ignored");
        *cur.lock().unwrap() = cell;
        tokio::time::sleep(Duration::from_secs(4)).await;
        assert!(watch.is_finished(), "Wi-Fi to cellular counts");
    }
}
