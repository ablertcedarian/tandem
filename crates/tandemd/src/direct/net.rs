//! What addresses this machine has and what they are (M5 §15): interface addresses from
//! `getifaddrs(3)`, classified as loopback, LAN (RFC 1918 / IPv6 ULA) or Tailscale
//! (100.64.0.0/10, fd7a:115c:a1e0::/48), plus the MagicDNS name from `tailscale status --json`
//! when the CLI is installed. Read-only: nothing here changes Tailscale's configuration.
#![allow(unsafe_code)]

use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};
use std::time::Duration;

use tandem_proto::RouteVia;

/// One interface address.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct IfAddr {
    pub name: String,
    pub ip: IpAddr,
}

/// What an address is, for binding and for the route's `via`. `None`: not something a remote
/// device can reach (link-local, multicast, unspecified, public addresses: the direct listener
/// never binds a public address unless the owner lists it).
pub fn classify(ip: IpAddr) -> Option<RouteVia> {
    match ip {
        IpAddr::V4(v4) => classify_v4(v4),
        IpAddr::V6(v6) => {
            if let Some(v4) = v6.to_ipv4_mapped() {
                return classify_v4(v4);
            }
            classify_v6(v6)
        }
    }
}

fn classify_v4(ip: Ipv4Addr) -> Option<RouteVia> {
    let o = ip.octets();
    if ip.is_loopback() {
        Some(RouteVia::Loopback)
    } else if o[0] == 100 && (o[1] & 0xc0) == 64 {
        Some(RouteVia::Tailscale)
    } else if ip.is_private() {
        Some(RouteVia::Lan)
    } else {
        None
    }
}

fn classify_v6(ip: Ipv6Addr) -> Option<RouteVia> {
    let s = ip.segments();
    if ip.is_loopback() {
        Some(RouteVia::Loopback)
    } else if s[0] == 0xfd7a && s[1] == 0x115c && s[2] == 0xa1e0 {
        Some(RouteVia::Tailscale)
    } else if (s[0] & 0xfe00) == 0xfc00 {
        Some(RouteVia::Lan)
    } else {
        None
    }
}

/// Interfaces that are container, VM or overlay plumbing on this machine, not a network a
/// phone can be on: Docker/Podman/libvirt/LXC/VMware/VirtualBox bridges, veth pairs and
/// Kubernetes CNI devices (flannel, Calico, Cilium, Weave), and macOS's Internet-sharing/VM
/// `bridge1xx`. `lan` never binds or advertises their addresses (an owner who really wants one
/// lists the address).
pub fn is_virtual_iface(name: &str) -> bool {
    const PREFIXES: &[&str] = &[
        "docker", "br-", "veth", "cni", "flannel", "cali", "cilium", "lxc", "lxd", "lxcbr",
        "virbr", "vnet", "podman", "vmnet", "vboxnet", "weave", "vxlan", "kube", "tunl", "genev",
        "bridge1", "nerdctl", "incusbr",
    ];
    let n = name.to_ascii_lowercase();
    PREFIXES.iter().any(|p| n.starts_with(p))
}

/// The Tailscale interface names (`tailscale0` on Linux, a `utun` on macOS/iOS).
pub fn is_tailscale_iface(name: &str) -> bool {
    name.starts_with("tailscale") || name.starts_with("utun")
}

/// What an interface address is, judged by the address *and* the interface (M5 §15.2):
/// - Tailscale only for an address `tailscale status` lists as this node's, or (when the CLI
///   did not answer) a 100.64.0.0/10 address on a Tailscale interface or one in Tailscale's
///   own IPv6 range. Carrier-grade NAT (Starlink, LTE modems) and other overlays use
///   100.64.0.0/10 too: such an address is `None`, never "Tailscale".
/// - LAN for a private address on a real interface, `None` on a [virtual one](is_virtual_iface).
pub fn classify_iface(a: &IfAddr, ts: Option<&TailscaleSelf>) -> Option<RouteVia> {
    match classify(a.ip)? {
        RouteVia::Tailscale => {
            let ok = match ts {
                Some(t) => t.ips.contains(&a.ip),
                None => is_tailscale_iface(&a.name) || a.ip.is_ipv6(),
            };
            ok.then_some(RouteVia::Tailscale)
        }
        RouteVia::Lan if is_virtual_iface(&a.name) => None,
        v => Some(v),
    }
}

/// Every address of every interface that is up.
pub fn interface_addrs() -> Vec<IfAddr> {
    let mut out = Vec::new();
    let mut head: *mut libc::ifaddrs = std::ptr::null_mut();
    // SAFETY: getifaddrs fills `head` with a list we free with freeifaddrs below; we only read
    // through pointers the list owns while it is alive.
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
        // SAFETY: `ifa_addr` is non-null and points at a sockaddr whose family says its type.
        let family = i32::from(unsafe { (*ifa.ifa_addr).sa_family });
        let ip = if family == libc::AF_INET {
            // SAFETY: AF_INET means sockaddr_in.
            let sin = unsafe { &*(ifa.ifa_addr as *const libc::sockaddr_in) };
            IpAddr::V4(Ipv4Addr::from(u32::from_be(sin.sin_addr.s_addr)))
        } else if family == libc::AF_INET6 {
            // SAFETY: AF_INET6 means sockaddr_in6.
            let sin6 = unsafe { &*(ifa.ifa_addr as *const libc::sockaddr_in6) };
            IpAddr::V6(Ipv6Addr::from(sin6.sin6_addr.s6_addr))
        } else {
            continue;
        };
        out.push(IfAddr { name, ip });
    }
    // SAFETY: `head` came from a successful getifaddrs.
    unsafe { libc::freeifaddrs(head) };
    out.sort_by(|a, b| (a.name.as_str(), a.ip).cmp(&(b.name.as_str(), b.ip)));
    out.dedup();
    out
}

/// What `tailscale status --json` says about this node.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct TailscaleSelf {
    /// MagicDNS name without the trailing dot (`box.tail1234.ts.net`).
    pub dns_name: Option<String>,
    pub ips: Vec<IpAddr>,
}

/// Parses the `Self` part of `tailscale status --json`; `None` unless the backend is running.
pub fn parse_tailscale_status(json: &[u8]) -> Option<TailscaleSelf> {
    let v: serde_json::Value = serde_json::from_slice(json).ok()?;
    if v["BackendState"].as_str() != Some("Running") {
        return None;
    }
    let me = &v["Self"];
    let dns_name = me["DNSName"]
        .as_str()
        .map(|s| s.trim_end_matches('.').to_ascii_lowercase())
        .filter(|s| {
            !s.is_empty()
                && s.len() <= 253
                && s.bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'.')
        });
    let ips = me["TailscaleIPs"]
        .as_array()
        .map(|a| {
            a.iter()
                .filter_map(|x| x.as_str()?.parse().ok())
                .filter(|ip| classify(*ip) == Some(RouteVia::Tailscale))
                .collect()
        })
        .unwrap_or_default();
    Some(TailscaleSelf { dns_name, ips })
}

/// Runs `tailscale status --json` (read-only) with a short timeout. `None` when the CLI is
/// missing, Tailscale is not running, or it does not answer in time.
pub async fn tailscale_self() -> Option<TailscaleSelf> {
    let bin = std::env::var_os("TANDEM_TAILSCALE_BIN").unwrap_or_else(|| "tailscale".into());
    if bin.is_empty() {
        return None;
    }
    let out = tokio::time::timeout(
        Duration::from_secs(3),
        tokio::process::Command::new(bin)
            .args(["status", "--json"])
            .stdin(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .kill_on_drop(true)
            .output(),
    )
    .await
    .ok()?
    .ok()?;
    if !out.status.success() {
        return None;
    }
    parse_tailscale_status(&out.stdout)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ip(s: &str) -> IpAddr {
        s.parse().unwrap()
    }

    #[test]
    fn addresses_classify() {
        for (a, want) in [
            ("127.0.0.1", Some(RouteVia::Loopback)),
            ("::1", Some(RouteVia::Loopback)),
            ("100.101.102.103", Some(RouteVia::Tailscale)),
            ("100.64.0.1", Some(RouteVia::Tailscale)),
            ("100.127.255.254", Some(RouteVia::Tailscale)),
            ("100.128.0.1", None),
            ("100.63.0.1", None),
            ("fd7a:115c:a1e0::1234", Some(RouteVia::Tailscale)),
            ("192.168.1.20", Some(RouteVia::Lan)),
            ("10.0.0.5", Some(RouteVia::Lan)),
            ("172.20.1.1", Some(RouteVia::Lan)),
            ("fd12:3456::1", Some(RouteVia::Lan)),
            ("::ffff:192.168.1.2", Some(RouteVia::Lan)),
            ("169.254.1.1", None),
            ("fe80::1", None),
            ("8.8.8.8", None),
            ("2001:db8::1", None),
            ("0.0.0.0", None),
        ] {
            assert_eq!(classify(ip(a)), want, "{a}");
        }
    }

    #[test]
    fn tailscale_status_parses_self() {
        let j = br#"{"BackendState":"Running","Self":{"DNSName":"DevBox.tail1234.ts.net.",
            "TailscaleIPs":["100.101.102.103","fd7a:115c:a1e0::1","8.8.8.8"]}}"#;
        let s = parse_tailscale_status(j).unwrap();
        assert_eq!(s.dns_name.as_deref(), Some("devbox.tail1234.ts.net"));
        assert_eq!(s.ips, vec![ip("100.101.102.103"), ip("fd7a:115c:a1e0::1")]);
        assert!(parse_tailscale_status(br#"{"BackendState":"Stopped","Self":{}}"#).is_none());
        let bad = br#"{"BackendState":"Running","Self":{"DNSName":"x y/../z"}}"#;
        assert_eq!(parse_tailscale_status(bad).unwrap().dns_name, None);
    }

    #[test]
    fn interfaces_decide_tailscale_and_lan() {
        let a = |name: &str, s: &str| IfAddr {
            name: name.into(),
            ip: ip(s),
        };
        let ts = TailscaleSelf {
            dns_name: None,
            ips: vec![ip("100.101.102.103")],
        };
        // Container and VM bridges are never LAN.
        for (name, addr) in [
            ("docker0", "172.17.0.1"),
            ("br-9857e7d06a6a", "172.18.0.1"),
            ("cni0", "10.42.0.1"),
            ("flannel.1", "10.42.0.0"),
            ("virbr0", "192.168.122.1"),
            ("veth12ab", "10.1.0.1"),
            ("bridge100", "192.168.64.1"),
        ] {
            assert_eq!(classify_iface(&a(name, addr), None), None, "{name}");
        }
        assert_eq!(
            classify_iface(&a("eth0", "10.104.0.63"), None),
            Some(RouteVia::Lan)
        );
        assert_eq!(
            classify_iface(&a("en0", "192.168.1.20"), None),
            Some(RouteVia::Lan)
        );
        // 100.64/10 is Tailscale only when Tailscale says so, or on its interface.
        assert_eq!(
            classify_iface(&a("tailscale0", "100.101.102.103"), Some(&ts)),
            Some(RouteVia::Tailscale)
        );
        assert_eq!(
            classify_iface(&a("tailscale0", "100.101.102.103"), None),
            Some(RouteVia::Tailscale)
        );
        assert_eq!(classify_iface(&a("wwan0", "100.72.1.9"), None), None);
        assert_eq!(classify_iface(&a("eth1", "100.72.1.9"), Some(&ts)), None);
        assert_eq!(classify_iface(&a("wt0", "100.90.0.1"), Some(&ts)), None);
    }

    #[test]
    fn loopback_is_always_listed() {
        assert!(interface_addrs().iter().any(|a| a.ip.is_loopback()));
    }
}
