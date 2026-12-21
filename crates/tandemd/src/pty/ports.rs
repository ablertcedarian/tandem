//! Dev-server port detection (SPEC §8, R6 §3.7): listening TCP sockets owned by processes that
//! a tandem terminal or agent started, offered to clients as forwards.
//!
//! Only the process trees of live PTYs and harness sessions are walked, never all of `/proc`
//! on every scan (docs/perf/integration-perf.md). Linux takes loopback or wildcard listeners,
//! their socket inodes and owners from `NETLINK_SOCK_DIAG` ([`super::sockdiag`]; a fake `/proc`
//! in tests, or a kernel without `inet_diag`, falls back to `/proc/net/tcp{,6}`), and reads
//! `/proc/<pid>/task/*/children` for
//! the trees, `/proc/<pid>/stat` for names and start times, `/proc/<pid>/environ` for
//! `TANDEM_THREAD_ID` under a Codex app-server shared by several threads, and
//! `/proc/<pid>/fd` links (`socket:[inode]`) to tie a listener to its process. Socket links
//! are read again only when the listener set or the watched processes change. Ported from
//! T3's scanner (`~/ref/t3code/apps/server/src/preview/PortScanner.ts`, `parseProcNetTcp` /
//! `procLocalAddress` / `parseProcStatParent`). macOS: [`super::ports_macos`] (libproc for
//! the trees, `lsof` for the sockets).

use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::Path;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use tandem_proto::{ChannelId, ForwardInfo, PtyId, ThreadId};

use super::manager::{ENV_PTY_ID, ENV_THREAD_ID};
use super::ports_macos::{Libproc, ProcSource};

/// A listening socket (`/proc/net/tcp{,6}` or `NETLINK_SOCK_DIAG`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Listener {
    pub port: u16,
    pub host: String,
    pub inode: u64,
    /// The socket owner's uid, when the source reports it.
    pub uid: Option<u32>,
}

const TCP_LISTEN: &str = "0A";

/// Loopback or wildcard, IPv4 or IPv6 (including v4-mapped). Each 32-bit word of the hex
/// address is little-endian.
fn local_address(hex: &str) -> Option<&'static str> {
    match hex.len() {
        8 => match hex {
            "00000000" => Some("0.0.0.0"),
            "0100007F" => Some("127.0.0.1"),
            _ => None,
        },
        32 => {
            if hex == "0".repeat(32) {
                Some("::")
            } else if hex == format!("{}01000000", "0".repeat(24)) {
                Some("::1")
            } else if let Some(v4) = hex.strip_prefix(&format!("{}FFFF0000", "0".repeat(16))) {
                local_address(v4)
            } else {
                None
            }
        }
        _ => None,
    }
}

/// Parses `/proc/net/tcp` or `/proc/net/tcp6`: listeners on loopback or wildcard addresses.
pub fn parse_proc_net_tcp(raw: &str) -> Vec<Listener> {
    let mut out = Vec::new();
    for line in raw.lines().skip(1) {
        let fields: Vec<&str> = line.split_whitespace().collect();
        if fields.len() < 10 || fields[3] != TCP_LISTEN {
            continue;
        }
        let Some((addr, port_hex)) = fields[1].split_once(':') else {
            continue;
        };
        let Some(host) = local_address(&addr.to_ascii_uppercase()) else {
            continue;
        };
        let (Ok(port), Ok(inode)) = (u16::from_str_radix(port_hex, 16), fields[9].parse::<u64>())
        else {
            continue;
        };
        if port == 0 || inode == 0 {
            continue;
        }
        out.push(Listener {
            port,
            host: host.to_owned(),
            inode,
            uid: fields[7].parse().ok(),
        });
    }
    out
}

/// `(ppid, comm)` from `/proc/<pid>/stat`, whose command field may hold spaces and parens.
pub fn parse_stat(raw: &str) -> Option<(u32, String)> {
    let open = raw.find('(')?;
    let close = raw.rfind(')')?;
    let comm = raw.get(open + 1..close)?.to_owned();
    let rest: Vec<&str> = raw.get(close + 1..)?.split_whitespace().collect();
    // rest[0] = state, rest[1] = ppid
    let ppid = rest.get(1)?.parse().ok()?;
    Some((ppid, comm))
}

/// The tandem PTY / thread a process's environment names.
pub fn parse_environ(raw: &[u8]) -> (Option<PtyId>, Option<ThreadId>) {
    let mut pty = None;
    let mut thread = None;
    for entry in raw.split(|b| *b == 0) {
        let Ok(s) = std::str::from_utf8(entry) else {
            continue;
        };
        if let Some(v) = s.strip_prefix(ENV_PTY_ID).and_then(|v| v.strip_prefix('=')) {
            pty = v.parse().ok();
        } else if let Some(v) = s
            .strip_prefix(ENV_THREAD_ID)
            .and_then(|v| v.strip_prefix('='))
        {
            thread = v.parse().ok();
        }
    }
    (pty, thread)
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
struct Owner {
    pty: Option<PtyId>,
    thread: Option<ThreadId>,
}

/// What started a process tree the scan watches.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RootKind {
    /// A PTY's child (the shell): it and everything under it are the terminal's.
    Pty,
    /// A harness CLI (Claude, an ACP agent) or a Codex app-server. Its own sockets are the
    /// harness's (MCP, IDE bridges) and never offered; its descendants are the agent's tools.
    Harness,
}

/// A process tree to attribute listeners to.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ScanRoot {
    pub pid: u32,
    pub kind: RootKind,
    pub pty: Option<PtyId>,
    pub thread: Option<ThreadId>,
}

impl ScanRoot {
    pub fn pty(pid: u32, pty: PtyId, thread: Option<ThreadId>) -> Self {
        Self {
            pid,
            kind: RootKind::Pty,
            pty: Some(pty),
            thread,
        }
    }

    pub fn harness(pid: u32, thread: ThreadId) -> Self {
        Self {
            pid,
            kind: RootKind::Harness,
            pty: None,
            thread: Some(thread),
        }
    }
}

/// `(ppid, comm, starttime)` from `/proc/<pid>/stat`; the start time (field 22, clock ticks
/// since boot) tells a re-used pid from the process seen before.
fn parse_stat_full(raw: &str) -> Option<(u32, String, u64)> {
    let (ppid, comm) = parse_stat(raw)?;
    let close = raw.rfind(')')?;
    // After the comm: state is field 3, so starttime (field 22) is index 19 here.
    let start = raw
        .get(close + 1..)?
        .split_whitespace()
        .nth(19)?
        .parse()
        .ok()?;
    Some((ppid, comm, start))
}

/// Children of `pid` from `/proc/<pid>/task/*/children` (each thread lists the children it
/// forked). `None` if the kernel has no `children` files (CONFIG_PROC_CHILDREN off).
fn children_of(proc: &Path, pid: u32, out: &mut Vec<u32>) -> Option<()> {
    let task_dir = proc.join(pid.to_string()).join("task");
    // Gone already: no children.
    let Ok(tasks) = std::fs::read_dir(&task_dir) else {
        return Some(());
    };
    let mut any = false;
    for t in tasks.flatten() {
        let Ok(raw) = std::fs::read_to_string(t.path().join("children")) else {
            continue;
        };
        any = true;
        out.extend(raw.split_whitespace().filter_map(|c| c.parse::<u32>().ok()));
    }
    // Threads listed but no `children` file in any of them: the kernel has none.
    (any || !task_dir.exists()).then_some(())
}

/// Children by parent from a sweep of every `/proc/<pid>/stat`: the fallback for kernels
/// without `children` files. Costs a read per process on the box.
fn children_by_sweep(proc: &Path) -> HashMap<u32, Vec<u32>> {
    let mut children: HashMap<u32, Vec<u32>> = HashMap::new();
    if let Ok(dir) = std::fs::read_dir(proc) {
        for e in dir.flatten() {
            let Some(pid) = e.file_name().to_str().and_then(|s| s.parse::<u32>().ok()) else {
                continue;
            };
            if let Some((ppid, _)) = std::fs::read_to_string(e.path().join("stat"))
                .ok()
                .and_then(|r| parse_stat(&r))
            {
                children.entry(ppid).or_default().push(pid);
            }
        }
    }
    children
}

#[derive(Debug, Clone)]
struct Known {
    start: u64,
    comm: String,
    owner: Owner,
}

/// What one scan did, for tests and the bench.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct ScanCost {
    /// Whether listeners outside the watched trees were looked for by environment (a sweep of
    /// the user's processes): only when a listener of the user's appeared that no watched
    /// process holds and that was not looked for before.
    pub orphan_sweep: bool,
    /// Processes in the watched trees (plus re-parented ones still alive).
    pub pids: usize,
    /// Whether socket links were read; false when neither the listener set nor the watched
    /// processes changed since the last scan, so the previous result stands.
    pub read_fds: bool,
    /// Whether the scan swept all of `/proc` (kernels without `children` files).
    pub swept: bool,
}

/// Incremental scanner: walks only the process trees of live PTYs and harness sessions, and
/// re-reads socket links only when the listener set or the watched processes changed.
///
/// Processes seen in a tree are remembered (pid + start time), so a dev server that re-parents
/// itself to init after it was seen keeps its attribution. One that leaves its tree before any
/// scan sees it (`npm run dev &` from an agent's shell that exits at once) is found when its
/// listener appears: a listener of the user's that no watched process holds is looked for once
/// by `TANDEM_PTY_ID`/`TANDEM_THREAD_ID` in the environment of the user's other processes,
/// matched against the live PTYs and threads, and the owner is remembered like a tree process.
#[derive(Debug, Default)]
pub struct Scanner {
    known: HashMap<u32, Known>,
    last_key: Option<ScanKey>,
    last: Vec<ForwardInfo>,
    no_children_files: bool,
    /// Listener inodes already looked for outside the trees, while they listen and the live
    /// PTYs and threads stay the same (`checked_tags`).
    checked: HashSet<u64>,
    checked_tags: Tags,
    /// Whether `NETLINK_SOCK_DIAG` works (`None` before the first live scan).
    #[cfg(target_os = "linux")]
    diag: Option<bool>,
}

/// What a scan's result depends on: the listener inodes, the watched processes and their
/// owners, and the live PTYs and threads (which tagged processes outside the trees count).
type ScanKey = (Vec<u64>, Vec<(u32, Owner)>, Tags);
type Tags = (Vec<PtyId>, Vec<ThreadId>);

fn live_tags(roots: &[ScanRoot]) -> Tags {
    let mut ptys: Vec<PtyId> = roots.iter().filter_map(|r| r.pty).collect();
    let mut threads: Vec<ThreadId> = roots.iter().filter_map(|r| r.thread).collect();
    ptys.sort_unstable();
    ptys.dedup();
    threads.sort_unstable();
    threads.dedup();
    (ptys, threads)
}

/// Socket inodes among a process's open fds.
fn socket_inodes(proc: &Path, pid: u32) -> Vec<u64> {
    let Ok(fds) = std::fs::read_dir(proc.join(pid.to_string()).join("fd")) else {
        return Vec::new();
    };
    fds.flatten()
        .filter_map(|fd| {
            std::fs::read_link(fd.path()).ok().and_then(|t| {
                t.to_str()
                    .and_then(|t| t.strip_prefix("socket:["))
                    .and_then(|t| t.strip_suffix(']'))
                    .and_then(|t| t.parse::<u64>().ok())
            })
        })
        .collect()
}

impl Scanner {
    pub fn scan(
        &mut self,
        proc: &Path,
        roots: &[ScanRoot],
        self_pid: u32,
    ) -> (Vec<ForwardInfo>, ScanCost) {
        let mut cost = ScanCost::default();
        if roots.is_empty() && self.known.is_empty() {
            self.last_key = None;
            self.last.clear();
            return (Vec::new(), cost);
        }
        let listeners = self.listeners(proc);
        // Harness roots shared by several threads (one Codex app-server per account): their
        // descendants are attributed by the thread id in their environment.
        let mut root_threads: HashMap<u32, HashSet<Option<ThreadId>>> = HashMap::new();
        for r in roots {
            root_threads.entry(r.pid).or_default().insert(r.thread);
        }
        let swept = if self.no_children_files {
            cost.swept = true;
            Some(children_by_sweep(proc))
        } else {
            None
        };
        let mut seen: HashMap<u32, Known> = HashMap::new();
        let mut excluded: HashSet<u32> = HashSet::new();
        excluded.insert(self_pid);
        let mut kids = Vec::new();
        for root in roots {
            let shared = root.kind == RootKind::Harness && root_threads[&root.pid].len() > 1;
            if root.kind == RootKind::Harness {
                excluded.insert(root.pid);
            }
            let mut stack = vec![root.pid];
            while let Some(p) = stack.pop() {
                if seen.contains_key(&p) {
                    continue;
                }
                let Some((_, comm, start)) =
                    std::fs::read_to_string(proc.join(p.to_string()).join("stat"))
                        .ok()
                        .and_then(|r| parse_stat_full(&r))
                else {
                    continue;
                };
                let owner = if root.kind == RootKind::Pty {
                    Owner {
                        pty: root.pty,
                        thread: root.thread,
                    }
                } else if shared && p != root.pid {
                    match std::fs::read(proc.join(p.to_string()).join("environ")) {
                        Ok(raw) => {
                            let (pty, thread) = parse_environ(&raw);
                            Owner { pty, thread }
                        }
                        Err(_) => Owner::default(),
                    }
                } else {
                    Owner {
                        pty: None,
                        thread: root.thread,
                    }
                };
                seen.insert(p, Known { start, comm, owner });
                kids.clear();
                match &swept {
                    Some(map) => kids.extend(map.get(&p).into_iter().flatten()),
                    None => {
                        if children_of(proc, p, &mut kids).is_none() {
                            // A live process without `children` files: sweep from now on.
                            self.no_children_files = true;
                        }
                    }
                }
                stack.extend(kids.iter().copied());
            }
        }
        // Re-parented processes seen in an earlier scan, while the same process lives.
        for (pid, k) in std::mem::take(&mut self.known) {
            if seen.contains_key(&pid) {
                continue;
            }
            let alive = std::fs::read_to_string(proc.join(pid.to_string()).join("stat"))
                .ok()
                .and_then(|r| parse_stat_full(&r))
                .is_some_and(|(_, _, start)| start == k.start);
            if alive {
                seen.insert(pid, k);
            }
        }
        seen.retain(|pid, _| !excluded.contains(pid));
        cost.pids = seen.len();
        let candidates: Vec<(u32, Owner)> = {
            let mut v: Vec<_> = seen
                .iter()
                .filter(|(_, k)| k.owner.pty.is_some() || k.owner.thread.is_some())
                .map(|(p, k)| (*p, k.owner))
                .collect();
            v.sort_unstable_by_key(|(p, _)| *p);
            v
        };
        let mut inodes: Vec<u64> = listeners.keys().copied().collect();
        inodes.sort_unstable();
        let key = (inodes, candidates, live_tags(roots));
        self.known = seen;
        if self.last_key.as_ref() == Some(&key) {
            return (self.last.clone(), cost);
        }
        cost.read_fds = true;
        let mut found: BTreeMap<u16, ForwardInfo> = BTreeMap::new();
        let mut held: HashSet<u64> = HashSet::new();
        if !listeners.is_empty() {
            for (pid, owner) in &key.1 {
                for inode in socket_inodes(proc, *pid) {
                    let Some(l) = listeners.get(&inode) else {
                        continue;
                    };
                    held.insert(inode);
                    found.entry(l.port).or_insert_with(|| ForwardInfo {
                        port: l.port,
                        host: l.host.clone(),
                        channel_id: ChannelId::from_parts(0, [0; 10]),
                        label: self.known.get(pid).map(|k| k.comm.clone()),
                        detected: true,
                        thread_id: owner.thread,
                        pty_id: owner.pty,
                        pid: Some(*pid),
                    });
                }
            }
        }
        let mut key = key;
        let tags = key.2.clone();
        self.orphans(
            proc, tags, &excluded, &listeners, &held, &mut found, &mut key.1, &mut cost,
        );
        self.last = found.into_values().collect();
        self.last_key = Some(key);
        (self.last.clone(), cost)
    }
}

impl Scanner {
    /// Loopback or wildcard listeners by inode: from `NETLINK_SOCK_DIAG` on the live `/proc`,
    /// else (a fake `/proc`, or no `inet_diag` in the kernel) from `net/tcp{,6}`.
    fn listeners(&mut self, proc: &Path) -> HashMap<u64, Listener> {
        #[cfg(target_os = "linux")]
        if proc == Path::new("/proc") && self.diag != Some(false) {
            match super::sockdiag::tcp_listeners() {
                Ok(v) => {
                    self.diag = Some(true);
                    return v.into_iter().map(|l| (l.inode, l)).collect();
                }
                Err(e) => {
                    tracing::debug!(error = %e, "sock_diag unavailable; reading /proc/net/tcp");
                    self.diag = Some(false);
                }
            }
        }
        let mut listeners = HashMap::new();
        for f in ["net/tcp", "net/tcp6"] {
            if let Ok(raw) = std::fs::read_to_string(proc.join(f)) {
                for l in parse_proc_net_tcp(&raw) {
                    listeners.insert(l.inode, l);
                }
            }
        }
        listeners
    }

    /// Listeners no watched process holds: looked for once in the environment of the user's
    /// other processes (a server that left its tree before a scan saw it). An owner tagged
    /// with a live PTY or thread is attributed, remembered in `known` and added to the scan key.
    #[allow(clippy::too_many_arguments)]
    fn orphans(
        &mut self,
        proc: &Path,
        tags: Tags,
        excluded: &HashSet<u32>,
        listeners: &HashMap<u64, Listener>,
        held: &HashSet<u64>,
        found: &mut BTreeMap<u16, ForwardInfo>,
        candidates: &mut Vec<(u32, Owner)>,
        cost: &mut ScanCost,
    ) {
        use std::os::unix::fs::MetadataExt;
        if tags != self.checked_tags {
            // A new PTY or thread may own a listener looked for before.
            self.checked.clear();
            self.checked_tags = tags;
        }
        self.checked.retain(|i| listeners.contains_key(i));
        // Our uid: only the user's own processes can carry our environment tags.
        let uid = std::fs::metadata(proc.join("self")).ok().map(|m| m.uid());
        let wanted: HashSet<u64> = listeners
            .values()
            .filter(|l| !held.contains(&l.inode) && !self.checked.contains(&l.inode))
            .filter(|l| uid.is_none() || l.uid.is_none() || l.uid == uid)
            .map(|l| l.inode)
            .collect();
        if wanted.is_empty() {
            return;
        }
        self.checked.extend(wanted.iter().copied());
        let (ptys, threads) = &self.checked_tags;
        if ptys.is_empty() && threads.is_empty() {
            return;
        }
        cost.orphan_sweep = true;
        let Ok(dir) = std::fs::read_dir(proc) else {
            return;
        };
        for e in dir.flatten() {
            let Some(pid) = e.file_name().to_str().and_then(|s| s.parse::<u32>().ok()) else {
                continue;
            };
            if excluded.contains(&pid) || self.known.contains_key(&pid) {
                continue;
            }
            if let Some(uid) = uid
                && e.metadata().ok().map(|m| m.uid()) != Some(uid)
            {
                continue;
            }
            let Ok(env) = std::fs::read(e.path().join("environ")) else {
                continue;
            };
            let owner = match parse_environ(&env) {
                (Some(pty), thread) if ptys.contains(&pty) => Owner {
                    pty: Some(pty),
                    thread,
                },
                (_, Some(thread)) if threads.contains(&thread) => Owner {
                    pty: None,
                    thread: Some(thread),
                },
                _ => continue,
            };
            let mine: Vec<&Listener> = socket_inodes(proc, pid)
                .iter()
                .filter(|i| wanted.contains(i))
                .filter_map(|i| listeners.get(i))
                .collect();
            if mine.is_empty() {
                continue;
            }
            let Some((_, comm, start)) = std::fs::read_to_string(e.path().join("stat"))
                .ok()
                .and_then(|r| parse_stat_full(&r))
            else {
                continue;
            };
            for l in mine {
                found.entry(l.port).or_insert_with(|| ForwardInfo {
                    port: l.port,
                    host: l.host.clone(),
                    channel_id: ChannelId::from_parts(0, [0; 10]),
                    label: Some(comm.clone()),
                    detected: true,
                    thread_id: owner.thread,
                    pty_id: owner.pty,
                    pid: Some(pid),
                });
            }
            self.known.insert(pid, Known { start, comm, owner });
            candidates.push((pid, owner));
        }
        candidates.sort_unstable_by_key(|(p, _)| *p);
    }
}

/// macOS: the watched trees from libproc, the user's listeners from one `lsof` run. Same
/// attribution as the Linux scanner: harness roots' own sockets skipped, shared roots by
/// environment, and a listener outside every tree by the live PTY or thread its process's
/// environment names (a server that left its tree). Stateless: every scan sees every
/// listener, so nothing needs remembering.
pub(crate) fn scan_source(
    mac: &impl ProcSource,
    roots: &[ScanRoot],
    self_pid: u32,
) -> Vec<ForwardInfo> {
    let mut root_threads: HashMap<u32, HashSet<Option<ThreadId>>> = HashMap::new();
    for r in roots {
        root_threads.entry(r.pid).or_default().insert(r.thread);
    }
    let root_pids: Vec<u32> = roots.iter().map(|r| r.pid).collect();
    let mut excluded: HashSet<u32> = roots
        .iter()
        .filter(|r| r.kind == RootKind::Harness)
        .map(|r| r.pid)
        .collect();
    excluded.insert(self_pid);
    let mut in_tree: HashSet<u32> = HashSet::new();
    let mut owners: HashMap<u32, Owner> = HashMap::new();
    for (pid, root_pid) in mac.descendants(&root_pids) {
        let Some(root) = roots.iter().find(|r| r.pid == root_pid) else {
            continue;
        };
        in_tree.insert(pid);
        if excluded.contains(&pid) {
            continue;
        }
        let owner = match root.kind {
            RootKind::Pty => Owner {
                pty: root.pty,
                thread: root.thread,
            },
            RootKind::Harness if root_threads[&root.pid].len() > 1 => {
                let (pty, thread) = mac
                    .environ(pid)
                    .map(|e| parse_environ(&e))
                    .unwrap_or_default();
                Owner { pty, thread }
            }
            RootKind::Harness => Owner {
                pty: None,
                thread: root.thread,
            },
        };
        if owner.pty.is_some() || owner.thread.is_some() {
            owners.insert(pid, owner);
        }
    }
    if roots.is_empty() {
        return Vec::new();
    }
    let (ptys, threads) = live_tags(roots);
    let mut found: BTreeMap<u16, ForwardInfo> = BTreeMap::new();
    for l in mac.listeners() {
        if excluded.contains(&l.pid) {
            continue;
        }
        if !in_tree.contains(&l.pid) && !owners.contains_key(&l.pid) {
            // Outside every tree: looked up once per scan by environment.
            in_tree.insert(l.pid);
            let owner = match mac.environ(l.pid).map(|e| parse_environ(&e)) {
                Some((Some(pty), thread)) if ptys.contains(&pty) => Owner {
                    pty: Some(pty),
                    thread,
                },
                Some((_, Some(thread))) if threads.contains(&thread) => Owner {
                    pty: None,
                    thread: Some(thread),
                },
                _ => continue,
            };
            owners.insert(l.pid, owner);
        }
        let Some(owner) = owners.get(&l.pid) else {
            continue;
        };
        found.entry(l.port).or_insert_with(|| ForwardInfo {
            port: l.port,
            host: l.host.clone(),
            channel_id: ChannelId::from_parts(0, [0; 10]),
            label: Some(l.comm.clone()),
            detected: true,
            thread_id: owner.thread,
            pty_id: owner.pty,
            pid: Some(l.pid),
        });
    }
    found.into_values().collect()
}

/// One full scan with a fresh [`Scanner`] (tests pass a fake `/proc`).
pub fn scan(proc: &Path, roots: &[ScanRoot], self_pid: u32) -> Vec<ForwardInfo> {
    Scanner::default().scan(proc, roots, self_pid).0
}

/// The previous full-`/proc` scan, kept for the cost comparison in the ignored bench below
/// (docs/perf/integration-perf.md). Not used by the daemon.
#[cfg(all(test, target_os = "linux"))]
fn scan_full_proc(
    proc: &Path,
    roots: &[(u32, PtyId, Option<ThreadId>)],
    self_pid: u32,
) -> Vec<ForwardInfo> {
    let mut listeners: HashMap<u64, Listener> = HashMap::new();
    for f in ["net/tcp", "net/tcp6"] {
        if let Ok(raw) = std::fs::read_to_string(proc.join(f)) {
            for l in parse_proc_net_tcp(&raw) {
                listeners.insert(l.inode, l);
            }
        }
    }
    if listeners.is_empty() {
        return Vec::new();
    }
    let mut table: HashMap<u32, (u32, String)> = HashMap::new();
    if let Ok(dir) = std::fs::read_dir(proc) {
        for e in dir.flatten() {
            let Some(pid) = e.file_name().to_str().and_then(|s| s.parse::<u32>().ok()) else {
                continue;
            };
            if let Some(st) = std::fs::read_to_string(e.path().join("stat"))
                .ok()
                .and_then(|r| parse_stat(&r))
            {
                table.insert(pid, st);
            }
        }
    }
    let mut children: HashMap<u32, Vec<u32>> = HashMap::new();
    for (pid, (ppid, _)) in &table {
        children.entry(*ppid).or_default().push(*pid);
    }
    let mut owners: HashMap<u32, Owner> = HashMap::new();
    for (root, pty, thread) in roots {
        let mut stack = vec![*root];
        while let Some(p) = stack.pop() {
            if owners.contains_key(&p) {
                continue;
            }
            owners.insert(
                p,
                Owner {
                    pty: Some(*pty),
                    thread: *thread,
                },
            );
            if let Some(c) = children.get(&p) {
                stack.extend(c);
            }
        }
    }
    for pid in table.keys() {
        if owners.contains_key(pid) || *pid == self_pid {
            continue;
        }
        if let Ok(raw) = std::fs::read(proc.join(pid.to_string()).join("environ")) {
            let (pty, thread) = parse_environ(&raw);
            if pty.is_some() || thread.is_some() {
                owners.insert(*pid, Owner { pty, thread });
            }
        }
    }
    let mut found: BTreeMap<u16, ForwardInfo> = BTreeMap::new();
    for (pid, owner) in owners.iter().filter(|(p, _)| **p != self_pid) {
        let Ok(fds) = std::fs::read_dir(proc.join(pid.to_string()).join("fd")) else {
            continue;
        };
        for fd in fds.flatten() {
            let Some(inode) = std::fs::read_link(fd.path()).ok().and_then(|t| {
                t.to_str()
                    .and_then(|t| t.strip_prefix("socket:["))
                    .and_then(|t| t.strip_suffix(']'))
                    .and_then(|t| t.parse::<u64>().ok())
            }) else {
                continue;
            };
            if let Some(l) = listeners.get(&inode) {
                found.entry(l.port).or_insert_with(|| ForwardInfo {
                    port: l.port,
                    host: l.host.clone(),
                    channel_id: ChannelId::from_parts(0, [0; 10]),
                    label: table.get(pid).map(|(_, c)| c.clone()),
                    detected: true,
                    thread_id: owner.thread,
                    pty_id: owner.pty,
                    pid: Some(*pid),
                });
            }
        }
    }
    found.into_values().collect()
}

type ListenerFn = Box<dyn Fn(Vec<ForwardInfo>) + Send + Sync>;

/// How far the periodic scan backs off while nothing changes: up to this many base intervals.
pub const MAX_BACKOFF: u32 = 4;

#[derive(Default)]
struct WatchState {
    current: Vec<ForwardInfo>,
    started: bool,
    /// Live harness sessions by guard: their process (when the driver knows it) and thread.
    /// Their trees are scanned even while no PTY is alive.
    sessions: HashMap<u64, (Option<u32>, ThreadId)>,
    next_session: u64,
    listener: Option<Arc<ListenerFn>>,
    /// Consecutive scans that changed nothing.
    quiet: u32,
}

/// Detected-port state owned by the [`PtyManager`], which runs the periodic scan; it publishes
/// only changes.
#[derive(Default)]
pub struct PortWatch {
    interval: Duration,
    state: Mutex<WatchState>,
    scanner: Arc<Mutex<Scanner>>,
}

impl std::fmt::Debug for PortWatch {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("PortWatch")
            .field("interval", &self.interval)
            .finish_non_exhaustive()
    }
}

fn lock<T>(m: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    m.lock().unwrap_or_else(PoisonError::into_inner)
}

impl PortWatch {
    pub fn new(interval: Duration) -> Self {
        Self {
            interval,
            state: Mutex::default(),
            scanner: Arc::default(),
        }
    }

    pub fn interval(&self) -> Duration {
        self.interval
    }

    /// The wait before the next periodic scan: the base interval, doubled for every quiet scan
    /// up to [`MAX_BACKOFF`] intervals. Any change, a new PTY or session, or PTY input resets it.
    pub fn next_delay(&self) -> Duration {
        let quiet = lock(&self.state).quiet.min(8);
        self.interval * (1u32 << quiet).min(MAX_BACKOFF)
    }

    /// Something happened that may start a server: scan at the base interval again.
    pub fn wake(&self) {
        lock(&self.state).quiet = 0;
    }

    pub fn current(&self) -> Vec<ForwardInfo> {
        lock(&self.state).current.clone()
    }

    pub fn set_listener(&self, f: ListenerFn) {
        lock(&self.state).listener = Some(Arc::new(f));
    }

    /// True the first time only: the caller then starts the periodic scan.
    pub fn mark_started(&self) -> bool {
        !std::mem::replace(&mut lock(&self.state).started, true)
    }

    /// Whether a periodic scan can be skipped: nothing to attribute and nothing to retract.
    pub fn idle(&self, roots: &[ScanRoot]) -> bool {
        let st = lock(&self.state);
        roots.is_empty() && st.current.is_empty() && st.sessions.is_empty()
    }

    /// A harness session opened; returns the key [`session_ended`](Self::session_ended) takes.
    pub fn session_started(&self, pid: Option<u32>, thread: ThreadId) -> u64 {
        let mut st = lock(&self.state);
        st.next_session += 1;
        let key = st.next_session;
        st.sessions.insert(key, (pid, thread));
        st.quiet = 0;
        key
    }

    pub fn session_ended(&self, key: u64) {
        lock(&self.state).sessions.remove(&key);
    }

    /// Harness session roots to scan.
    pub fn session_roots(&self) -> Vec<ScanRoot> {
        lock(&self.state)
            .sessions
            .values()
            .filter_map(|(pid, thread)| pid.map(|p| ScanRoot::harness(p, *thread)))
            .collect()
    }

    /// Scans off the runtime threads and publishes the result if it changed.
    pub async fn scan_and_publish(&self, roots: Vec<ScanRoot>) -> Vec<ForwardInfo> {
        self.scan_and_publish_with(Path::new("/proc").to_owned(), roots)
            .await
            .0
    }

    pub(crate) async fn scan_and_publish_with(
        &self,
        proc: std::path::PathBuf,
        roots: Vec<ScanRoot>,
    ) -> (Vec<ForwardInfo>, ScanCost) {
        let scanner = self.scanner.clone();
        let (ports, cost) = tokio::task::spawn_blocking(move || {
            if cfg!(target_os = "macos") {
                let pid = std::process::id();
                (scan_source(&Libproc, &roots, pid), ScanCost::default())
            } else {
                lock(&scanner).scan(&proc, &roots, std::process::id())
            }
        })
        .await
        .unwrap_or_default();
        let listener = {
            let mut st = lock(&self.state);
            if st.current == ports {
                if !cost.read_fds {
                    st.quiet = st.quiet.saturating_add(1);
                }
                return (ports, cost);
            }
            st.quiet = 0;
            st.current = ports.clone();
            st.listener.clone()
        };
        if let Some(f) = listener {
            f(ports.clone());
        }
        (ports, cost)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const TCP: &str = "  sl  local_address rem_address   st tx_queue rx_queue tr tm->when retrnsmt   uid  timeout inode
   0: 0100007F:1435 00000000:0000 0A 00000000:00000000 00:00000000 00000000  1001        0 111 1 0000000000000000 100 0 0 10 0
   1: 00000000:0BB8 00000000:0000 0A 00000000:00000000 00:00000000 00000000  1001        0 222 1 0000000000000000 100 0 0 10 0
   2: 0A000001:1F90 00000000:0000 0A 00000000:00000000 00:00000000 00000000  1001        0 333 1 0000000000000000 100 0 0 10 0
   3: 0100007F:1435 0100007F:D2F0 01 00000000:00000000 00:00000000 00000000  1001        0 444 1 0000000000000000 100 0 0 10 0
";
    const TCP6: &str = "  sl  local_address                         remote_address                        st tx_queue rx_queue tr tm->when retrnsmt   uid  timeout inode
   0: 00000000000000000000000000000000:1F40 00000000000000000000000000000000:0000 0A 00000000:00000000 00:00000000 00000000  1001        0 555 1 0000000000000000 100 0 0 10 0
   1: 00000000000000000000000001000000:2328 00000000000000000000000000000000:0000 0A 00000000:00000000 00:00000000 00000000  1001        0 666 1 0000000000000000 100 0 0 10 0
   2: 0000000000000000FFFF00000100007F:1388 00000000000000000000000000000000:0000 0A 00000000:00000000 00:00000000 00000000  1001        0 777 1 0000000000000000 100 0 0 10 0
   3: 20010DB8000000000000000000000001:1770 00000000000000000000000000000000:0000 0A 00000000:00000000 00:00000000 00000000  1001        0 888 1 0000000000000000 100 0 0 10 0
";

    #[test]
    fn parses_loopback_and_wildcard_listeners_only() {
        let v4 = parse_proc_net_tcp(TCP);
        assert_eq!(
            v4,
            vec![
                Listener {
                    port: 5173,
                    host: "127.0.0.1".into(),
                    inode: 111,
                    uid: Some(1001),
                },
                Listener {
                    port: 3000,
                    host: "0.0.0.0".into(),
                    inode: 222,
                    uid: Some(1001),
                },
            ]
        );
        let v6: Vec<_> = parse_proc_net_tcp(TCP6)
            .into_iter()
            .map(|l| (l.port, l.host, l.inode))
            .collect();
        assert_eq!(
            v6,
            vec![
                (8000, "::".into(), 555),
                (9000, "::1".into(), 666),
                (5000, "127.0.0.1".into(), 777),
            ]
        );
    }

    #[test]
    fn stat_parent_with_spaces_and_parens_in_comm() {
        assert_eq!(
            parse_stat("4242 (node (vite) x) S 4200 4242 4242 0 -1"),
            Some((4200, "node (vite) x".into()))
        );
        assert_eq!(parse_stat("garbage"), None);
    }

    #[test]
    fn environ_names_pty_and_thread() {
        let pty = PtyId::new();
        let thread = ThreadId::new();
        let raw = format!("A=1\0{ENV_PTY_ID}={pty}\0{ENV_THREAD_ID}={thread}\0B=2");
        assert_eq!(parse_environ(raw.as_bytes()), (Some(pty), Some(thread)));
        assert_eq!(parse_environ(b"X=1\0"), (None, None));
    }

    /// A fake `/proc` entry: `stat` (with a start time), `environ`, socket fds and the
    /// `task/<pid>/children` file the tree walk reads.
    fn mk(p: &Path, pid: u32, ppid: u32, comm: &str, env: &str, sockets: &[u64], children: &[u32]) {
        let d = p.join(pid.to_string());
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(d.join("fd")).unwrap();
        std::fs::create_dir_all(d.join("task").join(pid.to_string())).unwrap();
        set_stat(p, pid, ppid, comm, 1000 + u64::from(pid));
        std::fs::write(d.join("environ"), env).unwrap();
        set_children(p, pid, children);
        for (i, s) in sockets.iter().enumerate() {
            std::os::unix::fs::symlink(format!("socket:[{s}]"), d.join("fd").join(i.to_string()))
                .unwrap();
        }
        std::os::unix::fs::symlink("/dev/null", d.join("fd").join("99")).unwrap();
    }

    fn set_stat(p: &Path, pid: u32, ppid: u32, comm: &str, start: u64) {
        std::fs::write(
            p.join(pid.to_string()).join("stat"),
            format!("{pid} ({comm}) S {ppid} 1 1 0 -1 0 0 0 0 0 0 0 0 0 20 0 1 0 {start} 0 0"),
        )
        .unwrap();
    }

    fn set_children(p: &Path, pid: u32, children: &[u32]) {
        let list: Vec<String> = children.iter().map(u32::to_string).collect();
        std::fs::write(
            p.join(pid.to_string())
                .join("task")
                .join(pid.to_string())
                .join("children"),
            list.join(" "),
        )
        .unwrap();
    }

    fn fake_proc() -> tempfile::TempDir {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join("net")).unwrap();
        std::fs::write(dir.path().join("net/tcp"), TCP).unwrap();
        std::fs::write(dir.path().join("net/tcp6"), TCP6).unwrap();
        dir
    }

    #[test]
    fn stat_start_time() {
        assert_eq!(
            parse_stat_full("7 (a b) S 3 1 1 0 -1 0 0 0 0 0 0 0 0 0 20 0 1 0 4242 0 0"),
            Some((3, "a b".into(), 4242))
        );
    }

    /// PTY shell 100 → node 101 (5173). Harness CLI 200 listens on 3000 itself (its own
    /// socket: never offered) → python 201 (8000). 400 listens on 9000 outside every tree, with
    /// a tagged environment: the tree walk never looks at it. The daemon (999) listens on 5000.
    #[test]
    fn scan_walks_only_the_watched_trees() {
        let dir = fake_proc();
        let p = dir.path();
        let pty = PtyId::new();
        let thread = ThreadId::new();
        let other = ThreadId::new();
        mk(p, 100, 1, "bash", "", &[], &[101]);
        mk(p, 101, 100, "node", "", &[111], &[]);
        mk(p, 200, 1, "claude", "", &[222], &[201]);
        mk(p, 201, 200, "python3", "", &[555], &[]);
        mk(
            p,
            400,
            1,
            "other",
            &format!("{ENV_THREAD_ID}={other}\0"),
            &[666],
            &[],
        );
        mk(p, 999, 1, "tandemd", "", &[777], &[]);
        let roots = [
            ScanRoot::pty(100, pty, Some(thread)),
            ScanRoot::harness(200, thread),
        ];
        let found = scan(p, &roots, 999);
        let ports: Vec<_> = found.iter().map(|f| f.port).collect();
        assert_eq!(ports, vec![5173, 8000], "{found:?}");
        assert_eq!(found[0].pty_id, Some(pty));
        assert_eq!(found[0].thread_id, Some(thread));
        assert_eq!(found[0].label.as_deref(), Some("node"));
        assert_eq!(found[1].pty_id, None);
        assert_eq!(found[1].thread_id, Some(thread));
        assert_eq!(found[1].pid, Some(201));
        assert!(found.iter().all(|f| f.detected));
        assert!(scan(p, &[], 999).is_empty());
    }

    /// One Codex app-server (300) serves two threads: its tools are told apart by the thread id
    /// in their environment; an untagged one belongs to neither.
    #[test]
    fn shared_harness_root_attributes_by_environment() {
        let dir = fake_proc();
        let p = dir.path();
        let (a, b) = (ThreadId::new(), ThreadId::new());
        mk(p, 300, 1, "codex", "", &[], &[301, 302, 303]);
        mk(
            p,
            301,
            300,
            "vite",
            &format!("{ENV_THREAD_ID}={a}\0"),
            &[111],
            &[],
        );
        mk(
            p,
            302,
            300,
            "rails",
            &format!("{ENV_THREAD_ID}={b}\0"),
            &[222],
            &[],
        );
        mk(p, 303, 300, "stray", "", &[555], &[]);
        let found = scan(
            p,
            &[ScanRoot::harness(300, a), ScanRoot::harness(300, b)],
            999,
        );
        let got: Vec<_> = found.iter().map(|f| (f.port, f.thread_id)).collect();
        assert_eq!(got, vec![(3000, Some(b)), (5173, Some(a))]);
    }

    /// A server seen in a tree keeps its attribution after re-parenting to init, until its pid
    /// is reused by another process.
    #[test]
    fn reparented_servers_stay_attributed_while_alive() {
        let dir = fake_proc();
        let p = dir.path();
        let pty = PtyId::new();
        mk(p, 100, 1, "bash", "", &[], &[101]);
        mk(p, 101, 100, "node", "", &[111], &[]);
        let roots = [ScanRoot::pty(100, pty, None)];
        let mut s = Scanner::default();
        assert_eq!(s.scan(p, &roots, 999).0.len(), 1);
        set_children(p, 100, &[]);
        set_stat(p, 101, 1, "node", 1101);
        let (found, _) = s.scan(p, &roots, 999);
        assert_eq!(found.len(), 1);
        assert_eq!(found[0].pty_id, Some(pty));
        // The PTY is gone too: still the same process, still attributed.
        let (found, _) = s.scan(p, &[], 999);
        assert_eq!(found.len(), 1);
        // Same pid, different process.
        set_stat(p, 101, 1, "node", 5);
        assert!(s.scan(p, &[], 999).0.is_empty());
    }

    /// `npm run dev &` from a shell that exits at once: the server is orphaned to init before
    /// any scan sees it in a tree. Its listener appears with no watched holder, so the scan
    /// looks for it once by environment: tagged with a live PTY or thread it is attributed
    /// (and remembered), tagged with a dead one or untagged it is not, the harness CLI's own
    /// socket stays unoffered even though the CLI carries the thread tag, and the next scan
    /// does not sweep again.
    #[test]
    fn servers_orphaned_before_the_first_scan_are_found_by_environment() {
        let dir = fake_proc();
        let p = dir.path();
        let (pty, thread, dead) = (PtyId::new(), ThreadId::new(), ThreadId::new());
        // The PTY's shell and the harness CLI have no children left.
        mk(p, 100, 1, "bash", "", &[], &[]);
        mk(
            p,
            200,
            1,
            "claude",
            &format!("{ENV_THREAD_ID}={thread}\0"),
            &[222],
            &[],
        );
        // Orphans: one per live owner, one of a dead thread, one untagged.
        mk(
            p,
            301,
            1,
            "node",
            &format!("{ENV_PTY_ID}={pty}\0{ENV_THREAD_ID}={thread}\0"),
            &[111],
            &[],
        );
        mk(
            p,
            302,
            1,
            "python3",
            &format!("{ENV_THREAD_ID}={thread}\0"),
            &[555],
            &[],
        );
        mk(
            p,
            303,
            1,
            "ruby",
            &format!("{ENV_THREAD_ID}={dead}\0"),
            &[666],
            &[],
        );
        mk(p, 304, 1, "stray", "", &[777], &[]);
        let roots = [
            ScanRoot::pty(100, pty, Some(thread)),
            ScanRoot::harness(200, thread),
        ];
        let mut s = Scanner::default();
        let (found, cost) = s.scan(p, &roots, 999);
        assert!(cost.orphan_sweep);
        let got: Vec<_> = found
            .iter()
            .map(|f| (f.port, f.pty_id, f.thread_id, f.pid))
            .collect();
        assert_eq!(
            got,
            vec![
                (5173, Some(pty), Some(thread), Some(301)),
                (8000, None, Some(thread), Some(302)),
            ]
        );
        assert_eq!(found[0].label.as_deref(), Some("node"));
        // Steady state: no sweep, no socket reads, same result.
        let (again, cost) = s.scan(p, &roots, 999);
        assert_eq!(again, found);
        assert!(!cost.orphan_sweep && !cost.read_fds, "{cost:?}");
        // A new listener of an orphan already known: found through the remembered owner.
        mk(
            p,
            301,
            1,
            "node",
            &format!("{ENV_PTY_ID}={pty}\0"),
            &[111, 333],
            &[],
        );
        std::fs::write(
            p.join("net/tcp"),
            TCP.replace("0A000001:1F90", "0100007F:1F90"),
        )
        .unwrap();
        let (found, cost) = s.scan(p, &roots, 999);
        assert!(!cost.orphan_sweep, "{cost:?}");
        assert!(found.iter().any(|f| f.port == 8080 && f.pid == Some(301)));
        // The dead thread's PTY comes back: its orphan is looked for again.
        let roots2 = [roots[0], roots[1], ScanRoot::harness(400, dead)];
        let (found, cost) = s.scan(p, &roots2, 999);
        assert!(cost.orphan_sweep);
        assert!(
            found
                .iter()
                .any(|f| f.port == 9000 && f.thread_id == Some(dead))
        );
    }

    /// The same on the real `/proc` and `NETLINK_SOCK_DIAG`: a shell starts a server in the
    /// background and exits before any scan, so the server is re-parented outside the tree.
    #[test]
    #[cfg(target_os = "linux")]
    fn orphaned_server_on_the_real_proc_is_detected() {
        if std::process::Command::new("python3")
            .arg("-V")
            .output()
            .is_err()
        {
            eprintln!("skipped: no python3");
            return;
        }
        let pty = PtyId::new();
        let mut sh = std::process::Command::new("sh")
            .arg("-c")
            .arg("python3 -m http.server 0 --bind 127.0.0.1 >/dev/null 2>&1 &")
            .env(ENV_PTY_ID, pty.to_string())
            .spawn()
            .unwrap();
        let sh_pid = sh.id();
        sh.wait().unwrap();
        let roots = [ScanRoot::pty(sh_pid, pty, None)];
        let mut s = Scanner::default();
        let deadline = std::time::Instant::now() + Duration::from_secs(30);
        let found = loop {
            let (found, _) = s.scan(Path::new("/proc"), &roots, std::process::id());
            if !found.is_empty() || std::time::Instant::now() > deadline {
                break found;
            }
            std::thread::sleep(Duration::from_millis(100));
        };
        for f in &found {
            if let Some(pid) = f.pid {
                let _ = std::process::Command::new("kill")
                    .arg(pid.to_string())
                    .status();
            }
        }
        assert_eq!(found.len(), 1, "{found:?}");
        assert_eq!(found[0].pty_id, Some(pty));
        assert_eq!(found[0].host, "127.0.0.1");
        assert_eq!(s.diag, Some(true), "sock_diag was not used");
    }

    /// Nothing changed (same listeners, same processes): no socket links are read.
    #[test]
    fn unchanged_scans_skip_the_fd_reads() {
        let dir = fake_proc();
        let p = dir.path();
        let pty = PtyId::new();
        mk(p, 100, 1, "bash", "", &[], &[101]);
        mk(p, 101, 100, "node", "", &[111], &[]);
        let roots = [ScanRoot::pty(100, pty, None)];
        let mut s = Scanner::default();
        let (first, cost) = s.scan(p, &roots, 999);
        assert!(cost.read_fds);
        assert_eq!(cost.pids, 2);
        assert!(!cost.swept);
        let (again, cost) = s.scan(p, &roots, 999);
        assert!(!cost.read_fds);
        assert_eq!(again, first);
        // A new process in the tree: read again.
        mk(p, 102, 100, "python3", "", &[222], &[]);
        set_children(p, 100, &[101, 102]);
        let (found, cost) = s.scan(p, &roots, 999);
        assert!(cost.read_fds);
        assert_eq!(found.len(), 2);
        // A listener closes: read again, and it is retracted.
        std::fs::write(
            p.join("net/tcp"),
            TCP.lines()
                .filter(|l| !l.contains(" 222 "))
                .collect::<Vec<_>>()
                .join("\n"),
        )
        .unwrap();
        let (found, cost) = s.scan(p, &roots, 999);
        assert!(cost.read_fds);
        assert_eq!(found.len(), 1);
    }

    /// Without `children` files the scan falls back to sweeping `stat`.
    #[test]
    fn no_children_files_falls_back_to_a_sweep() {
        let dir = fake_proc();
        let p = dir.path();
        let pty = PtyId::new();
        mk(p, 100, 1, "bash", "", &[], &[101]);
        mk(p, 101, 100, "node", "", &[111], &[]);
        for pid in [100, 101] {
            let task = p.join(pid.to_string()).join("task").join(pid.to_string());
            std::fs::remove_file(task.join("children")).unwrap();
        }
        let roots = [ScanRoot::pty(100, pty, None)];
        let mut s = Scanner::default();
        let _ = s.scan(p, &roots, 999);
        let (found, cost) = s.scan(p, &roots, 999);
        assert!(cost.swept);
        assert_eq!(found.len(), 1);
        assert_eq!(found[0].port, 5173);
    }

    /// The macOS path's attribution, over a fake libproc/lsof: trees, the shared root by
    /// environment, and orphans outside every tree by environment (500 of a live thread is
    /// offered, 501 of a dead thread and untagged 502 are not).
    #[test]
    fn macos_scan_attribution() {
        use crate::pty::ports_macos::LsofListener;
        struct Fake(ThreadId);
        impl ProcSource for Fake {
            fn descendants(&self, roots: &[u32]) -> Vec<(u32, u32)> {
                let tree = [
                    (100, 100),
                    (101, 100),
                    (200, 200),
                    (201, 200),
                    (300, 300),
                    (301, 300),
                ];
                tree.into_iter()
                    .filter(|(_, r)| roots.contains(r))
                    .collect()
            }
            fn environ(&self, pid: u32) -> Option<Vec<u8>> {
                match pid {
                    // In the shared Codex tree, and an orphan of the same thread.
                    301 | 500 => Some(format!("{ENV_THREAD_ID}={}", self.0).into_bytes()),
                    // An orphan of a thread with no live session.
                    501 => Some(format!("{ENV_THREAD_ID}={}", ThreadId::new()).into_bytes()),
                    // The harness CLI and the daemon carry tags too; never offered.
                    200 | 999 => Some(format!("{ENV_THREAD_ID}={}", self.0).into_bytes()),
                    _ => None,
                }
            }
            fn listeners(&self) -> Vec<LsofListener> {
                let l = |pid, port| LsofListener {
                    pid,
                    comm: format!("p{pid}"),
                    host: "127.0.0.1".into(),
                    port,
                };
                vec![
                    l(101, 5173),
                    l(200, 4000),
                    l(201, 8000),
                    l(301, 9000),
                    l(500, 7000),
                    l(501, 7001),
                    l(502, 7002),
                    l(999, 1),
                ]
            }
        }
        let (t, u) = (ThreadId::new(), ThreadId::new());
        let pty = PtyId::new();
        let roots = [
            ScanRoot::pty(100, pty, Some(t)),
            ScanRoot::harness(200, t),
            ScanRoot::harness(300, t),
            ScanRoot::harness(300, u),
        ];
        let got: Vec<_> = scan_source(&Fake(u), &roots, 999)
            .into_iter()
            .map(|f| (f.port, f.pty_id, f.thread_id))
            .collect();
        assert_eq!(
            got,
            vec![
                (5173, Some(pty), Some(t)),
                (7000, None, Some(u)),
                (8000, None, Some(t)),
                (9000, None, Some(u))
            ]
        );
    }

    #[test]
    fn quiet_scans_back_off_and_wake_resets() {
        let w = PortWatch::new(Duration::from_secs(2));
        assert_eq!(w.next_delay(), Duration::from_secs(2));
        lock(&w.state).quiet = 1;
        assert_eq!(w.next_delay(), Duration::from_secs(4));
        lock(&w.state).quiet = 5;
        assert_eq!(w.next_delay(), Duration::from_secs(2) * MAX_BACKOFF);
        w.wake();
        assert_eq!(w.next_delay(), Duration::from_secs(2));
    }

    /// Per-scan cost on the real `/proc` (the box's few hundred processes), full sweep vs tree
    /// walk: `cargo test --release -p tandemd --lib scan_cost -- --ignored --nocapture`.
    #[test]
    #[ignore]
    #[cfg(target_os = "linux")]
    fn scan_cost_real_proc() {
        let mut child = std::process::Command::new("sh")
            .arg("-c")
            .arg("python3 -m http.server 0 --bind 127.0.0.1 >/dev/null 2>&1 & sleep 60")
            .spawn()
            .unwrap();
        // Pad the box to at least 500 processes.
        let count = || {
            std::fs::read_dir("/proc")
                .unwrap()
                .flatten()
                .filter(|e| {
                    e.file_name()
                        .to_str()
                        .is_some_and(|n| n.parse::<u32>().is_ok())
                })
                .count()
        };
        let mut pad = Vec::new();
        while count() + pad.len() < 500 {
            pad.push(
                std::process::Command::new("sleep")
                    .arg("60")
                    .spawn()
                    .unwrap(),
            );
        }
        std::thread::sleep(Duration::from_millis(1500));
        let pty = PtyId::new();
        let pids = count();
        let ms = |f: &mut dyn FnMut() -> usize| {
            let mut v = Vec::new();
            let mut n = 0;
            for _ in 0..60 {
                let t = std::time::Instant::now();
                n = f();
                v.push(t.elapsed().as_secs_f64() * 1e3);
            }
            v.sort_by(f64::total_cmp);
            (n, v[30], v[57])
        };
        let proc = Path::new("/proc");
        let me = std::process::id();
        let full = ms(&mut || scan_full_proc(proc, &[(child.id(), pty, None)], me).len());
        let roots = [ScanRoot::pty(child.id(), pty, None)];
        let cold = ms(&mut || Scanner::default().scan(proc, &roots, me).0.len());
        let mut s = Scanner::default();
        let warm = ms(&mut || s.scan(proc, &roots, me).0.len());
        // Where the time goes: the listener source alone.
        let files = ms(&mut || {
            ["/proc/net/tcp", "/proc/net/tcp6"]
                .iter()
                .map(|f| parse_proc_net_tcp(&std::fs::read_to_string(f).unwrap()).len())
                .sum()
        });
        let diag = ms(&mut || super::super::sockdiag::tcp_listeners().unwrap().len());
        let sockets = std::fs::read_to_string("/proc/net/tcp")
            .unwrap()
            .lines()
            .count()
            + std::fs::read_to_string("/proc/net/tcp6")
                .unwrap()
                .lines()
                .count();
        eprintln!(
            "pids={pids} tcp sockets={sockets} full sweep: found {} p50 {:.3} ms p95 {:.3} ms | tree walk (cold): found {} p50 {:.3} ms p95 {:.3} ms | tree walk (unchanged): found {} p50 {:.3} ms p95 {:.3} ms",
            full.0, full.1, full.2, cold.0, cold.1, cold.2, warm.0, warm.1, warm.2
        );
        eprintln!(
            "listeners only: /proc/net/tcp{{,6}} {} p50 {:.3} ms p95 {:.3} ms | sock_diag {} p50 {:.3} ms p95 {:.3} ms",
            files.0, files.1, files.2, diag.0, diag.1, diag.2
        );
        assert_eq!(full.0, cold.0);
        let _ = child.kill();
        let _ = child.wait();
        for mut p in pad {
            let _ = p.kill();
            let _ = p.wait();
        }
    }

    #[test]
    fn live_harness_sessions_keep_the_scan_awake() {
        let w = PortWatch::new(Duration::from_secs(1));
        let t = ThreadId::new();
        assert!(w.idle(&[]));
        let a = w.session_started(Some(42), t);
        let b = w.session_started(None, t);
        w.session_ended(a);
        assert!(!w.idle(&[]), "one session is still open");
        assert!(w.session_roots().is_empty(), "no pid known for it");
        w.session_ended(b);
        w.session_ended(b);
        assert!(w.idle(&[]));
        let c = w.session_started(Some(7), t);
        assert_eq!(w.session_roots(), vec![ScanRoot::harness(7, t)]);
        w.session_ended(c);
    }
}
