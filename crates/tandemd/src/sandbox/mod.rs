//! Agent sandbox and harness process trees (SPEC §10.6). Owner: M5 sandbox track
//! (`docs/M5-INTERFACES.md` §8).
//!
//! Two halves:
//! - **Spawn registry**: every process tandem starts on an agent's behalf (shim, harness CLI,
//!   ACP terminal, MCP stdio server, hook) is registered with its pid. A unix-socket peer whose
//!   ancestry reaches a registered spawn is downgraded to a no-privilege `Agent` principal
//!   ([`principal_for_unix_peer`]), so an agent cannot drive the daemon as the owner.
//! - **OS sandbox**: harnesses run inside bubblewrap/landlock (Linux) or `sandbox-exec`
//!   (macOS), applied by `tandem-shim` from a [`tandem_shim::sandbox::SandboxSpec`] that
//!   [`policy_for`] builds; it denies `~/.tandem`, shadow-home credential files and the daemon
//!   socket.

use std::path::{Path, PathBuf};
use std::sync::Arc;

use tandem_proto::{HarnessRef, Principal, PrincipalId, PrincipalKind, ThreadId};
pub use tandem_shim::sandbox::{SandboxBackend, SandboxSpec};

/// What kind of process a spawn is. Every kind is an agent-controlled tree except none: user
/// terminals (`pty.open` by a person) are deliberately not registered.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum SpawnKind {
    /// A `tandem-shim` (its pid is the ancestor of the harness CLI it execs, even after the
    /// daemon restarted: the shim outlives it, so re-attached shims are re-registered from
    /// `shim_sessions.shim_pid` at startup).
    Shim,
    /// A harness CLI started without a shim (tests, `--no-shim`), or a Codex app-server.
    Harness,
    /// An ACP agent's `terminal/*` PTY.
    AgentTerminal,
    /// A stdio MCP upstream server the gateway started.
    McpServer,
    /// Worktree setup scripts and other hooks run for a thread.
    Hook,
}

/// One registered process.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SpawnRecord {
    pub pid: u32,
    /// Kernel start time of `pid` (Linux `/proc/<pid>/stat` field 22, macOS `p_starttime`), so a
    /// reused pid never matches; `None` when unknown (then the pid alone matches).
    pub start_time: Option<u64>,
    pub kind: SpawnKind,
    pub thread_id: Option<ThreadId>,
    pub harness: Option<HarnessRef>,
}

/// Handle returned by [`SpawnRegistry::register`]; pass it to `unregister` when the process is
/// gone (or hold a [`SpawnGuard`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct SpawnToken(pub u64);

/// The registry the daemon's spawn sites report to and `resolve_principal` consults.
pub trait SpawnRegistry: Send + Sync {
    fn register(&self, record: SpawnRecord) -> SpawnToken;
    fn unregister(&self, token: SpawnToken);
    /// The registered spawn `pid` descends from (or is), walking the parent chain up to pid 1.
    fn ancestor_of(&self, pid: i32) -> Option<SpawnRecord>;
}

/// Unregisters on drop.
pub struct SpawnGuard {
    registry: Arc<dyn SpawnRegistry>,
    token: SpawnToken,
}

impl SpawnGuard {
    pub fn new(registry: Arc<dyn SpawnRegistry>, record: SpawnRecord) -> Self {
        let token = registry.register(record);
        Self { registry, token }
    }
}

impl Drop for SpawnGuard {
    fn drop(&mut self) {
        self.registry.unregister(self.token);
    }
}

impl std::fmt::Debug for SpawnGuard {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_tuple("SpawnGuard").field(&self.token).finish()
    }
}

/// The stand-in until the sandbox track lands: nothing is registered, nothing is downgraded
/// (pre-M5 behaviour, `docs/M0-INTERFACES.md` "Harness process trees").
#[derive(Debug, Clone, Copy, Default)]
pub struct NoSpawns;

impl SpawnRegistry for NoSpawns {
    fn register(&self, _record: SpawnRecord) -> SpawnToken {
        SpawnToken(0)
    }
    fn unregister(&self, _token: SpawnToken) {}
    fn ancestor_of(&self, _pid: i32) -> Option<SpawnRecord> {
        None
    }
}

/// Fixed id of the no-privilege principal harness process trees act as.
pub fn agent_principal_id() -> PrincipalId {
    PrincipalId::from_parts(0, [0xA6; 10])
}

/// The no-privilege principal of a harness process tree.
pub fn agent_principal(name: String) -> Principal {
    Principal {
        id: agent_principal_id(),
        kind: PrincipalKind::Agent,
        name,
    }
}

/// A unix peer with the owner's uid: the owner only when tandem can tell it is not a harness
/// process. Fails closed (SPEC §10.6): the peer is an `Agent` principal, which `authorize`
/// refuses everything, when
/// - its process descends from a registered spawn ([`SpawnRegistry::ancestor_of`]);
/// - it sits in a shim's systemd scope (`tandem-agent-*.scope`), which survives re-parenting,
///   `setsid` and the shim's death ([`in_agent_scope`]);
/// - its pid is unknown, gone or a zombie by the time the daemon looks: `SO_PEERCRED` names
///   the process that called `connect(2)`, which may have handed the descriptor to a child
///   and exited, so a peer whose ancestry cannot be checked is not trusted.
///
/// The liveness check runs after the ancestry walk, so a peer that was alive throughout had a
/// complete walk. (A dead peer's pid reused by an unrelated owner process between its exit and
/// this check would pass; that needs a pid wrap-around within the accept latency.)
/// Platforms that cannot report peer pids at all keep the pre-M5 rule: the owner.
pub fn principal_for_unix_peer(
    pid: Option<i32>,
    owner: &Principal,
    spawns: &dyn SpawnRegistry,
) -> Option<Principal> {
    const PIDS_KNOWN: bool = cfg!(any(target_os = "linux", target_os = "macos"));
    let Some(pid) = pid.filter(|p| *p > 0) else {
        return Some(if PIDS_KNOWN {
            agent_principal("unix peer without a pid".into())
        } else {
            owner.clone()
        });
    };
    if let Some(spawn) = spawns.ancestor_of(pid) {
        return Some(agent_principal(format!(
            "agent process {} ({:?})",
            spawn.pid, spawn.kind
        )));
    }
    if in_agent_scope(pid) {
        return Some(agent_principal(format!("agent process {pid} (shim scope)")));
    }
    if PIDS_KNOWN && proc_info(pid).is_none() {
        return Some(agent_principal(format!(
            "unix peer {pid} that exited before it could be checked"
        )));
    }
    Some(owner.clone())
}

/// Whether `pid` is in the systemd scope of a shim (`tandem_shim::client::AGENT_SCOPE_PREFIX`,
/// any level of its cgroup path). Linux only; `false` elsewhere or when unreadable.
pub fn in_agent_scope(pid: i32) -> bool {
    #[cfg(target_os = "linux")]
    {
        std::fs::read_to_string(format!("/proc/{pid}/cgroup")).is_ok_and(|c| {
            c.lines()
                .filter_map(|l| l.splitn(3, ':').nth(2))
                .any(cgroup_is_agent_scope)
        })
    }
    #[cfg(not(target_os = "linux"))]
    {
        let _ = pid;
        false
    }
}

/// Whether a cgroup path has a `tandem-agent-*.scope` component.
pub fn cgroup_is_agent_scope(path: &str) -> bool {
    path.split('/')
        .any(|c| c.starts_with(tandem_shim::client::AGENT_SCOPE_PREFIX) && c.ends_with(".scope"))
}

// ---- Spawn gate: no connection is judged while a spawn is between fork and registration ----

fn gate() -> &'static tokio::sync::watch::Sender<usize> {
    static GATE: std::sync::OnceLock<tokio::sync::watch::Sender<usize>> =
        std::sync::OnceLock::new();
    GATE.get_or_init(|| tokio::sync::watch::channel(0).0)
}

/// Held by a spawn site from just before it starts a process until it has registered the pid
/// ([`spawning`]).
#[derive(Debug)]
pub struct SpawnGateGuard(());

impl Drop for SpawnGateGuard {
    fn drop(&mut self) {
        gate().send_modify(|n| *n = n.saturating_sub(1));
    }
}

/// Opens the gate for one spawn: until the guard drops, [`spawns_settled`] waits. Take it right
/// before the spawn call and drop it right after [`register`], with no await in between where
/// possible, so a harness that connects the moment it runs is judged against a registry that
/// already holds its tree.
pub fn spawning() -> SpawnGateGuard {
    gate().send_modify(|n| *n += 1);
    SpawnGateGuard(())
}

/// Waits (≤ `timeout`) until no spawn is between fork and registration. `false` on timeout:
/// the caller treats the peer as an agent.
pub async fn spawns_settled(timeout: std::time::Duration) -> bool {
    let mut rx = gate().subscribe();
    if *rx.borrow() == 0 {
        return true;
    }
    matches!(
        tokio::time::timeout(timeout, rx.wait_for(|n| *n == 0)).await,
        Ok(Ok(_))
    )
}

/// Registers the process listening on every live `*.sock` in `dirs` as a shim: shims that
/// outlived the previous daemon (Codex app-servers have no `shim_sessions` row) are harness
/// trees from the daemon's first connection on. `SO_PEERCRED` on a connected client socket
/// names the listener.
pub async fn register_live_shims(dirs: &[PathBuf]) -> usize {
    let mut n = 0;
    for dir in dirs {
        let Ok(entries) = std::fs::read_dir(dir) else {
            continue;
        };
        for e in entries.flatten() {
            let path = e.path();
            if path.extension().is_none_or(|x| x != "sock") {
                continue;
            }
            let Ok(Ok(stream)) = tokio::time::timeout(
                std::time::Duration::from_millis(500),
                tokio::net::UnixStream::connect(&path),
            )
            .await
            else {
                continue;
            };
            if let Some(pid) = stream
                .peer_cred()
                .ok()
                .and_then(|c| c.pid())
                .filter(|p| *p > 0)
            {
                register(pid as u32, SpawnKind::Shim, None, None);
                n += 1;
            }
        }
    }
    n
}

/// Inputs to a harness's sandbox policy.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PolicyInput {
    /// `~/.tandem` (always denied).
    pub tandem_home: PathBuf,
    /// The daemon socket (always denied, on top of the ancestry check).
    pub daemon_socket: PathBuf,
    /// The account's shadow home, if any: credential files inside it are denied, the rest is
    /// the harness's config dir and stays readable/writable.
    pub shadow_home: Option<PathBuf>,
    /// Credential files of the default (account 0) home, denied to every other account.
    pub credential_files: Vec<PathBuf>,
    /// The session's working directory (worktree or project root).
    pub cwd: Option<PathBuf>,
    // ---- M5 sandbox
    /// The backend [`Sandboxer`] detected; `None` runs unsandboxed.
    pub backend: Option<SandboxBackend>,
    /// The accounts state root (`~/.local/state/tandem`: every shadow home and the account
    /// secrets): denied, except `shadow_home`.
    pub accounts_root: Option<PathBuf>,
    /// Re-exposed read-only beneath a denied path (the session's MCP config, attachments).
    pub readable: Vec<PathBuf>,
    /// Re-exposed read-write beneath a denied path (worktrees, the title-session directory).
    pub writable: Vec<PathBuf>,
    /// Refuse the launch when the backend cannot be applied.
    pub required: bool,
    /// The owner's session sockets the harness must not reach ([`session_sockets`]).
    pub sockets: SessionSockets,
    /// Files and directories in the owner's home that run commands as the owner later,
    /// outside any sandbox ([`persistence_paths`]): read-only to the harness.
    pub persistence: Vec<PathBuf>,
}

/// Unix sockets of the owner's session that run a command for whoever connects, outside any
/// sandbox and as the owner: the systemd user manager and the session bus in
/// `$XDG_RUNTIME_DIR` (`systemd-run --user`, D-Bus `StartTransientUnit`, the Secret Service
/// that may hold tandem's own account secrets, rootless container daemons, terminal
/// emulators' and editors' IPC sockets), tmux and screen servers (`send-keys` into the
/// owner's shells). The whole runtime directory is refused rather than a list of known
/// services, with the ssh agent and gpg-agent kept: they sign, they do not run commands.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SessionSockets {
    pub deny_unix: Vec<PathBuf>,
    pub allow_unix: Vec<PathBuf>,
    pub deny_abstract: Vec<String>,
}

/// [`SessionSockets`] of this process's session, from its environment.
pub fn session_sockets() -> SessionSockets {
    let env = |k: &str| {
        std::env::var_os(k)
            .filter(|v| !v.is_empty())
            .map(PathBuf::from)
    };
    let uid = jsonl_rpc::sys::geteuid();
    let mut out = SessionSockets::default();
    let runtime = env("XDG_RUNTIME_DIR").or_else(|| {
        let d = PathBuf::from(format!("/run/user/{uid}"));
        d.is_dir().then_some(d)
    });
    if let Some(r) = &runtime {
        out.deny_unix.push(real(r));
        out.allow_unix.push(real(&r.join("gnupg")));
    }
    let tmp = env("TMUX_TMPDIR").unwrap_or_else(|| PathBuf::from("/tmp"));
    out.deny_unix.push(real(&tmp).join(format!("tmux-{uid}")));
    if let Some(user) = std::env::var_os("USER").filter(|u| !u.is_empty()) {
        let mut s = std::ffi::OsString::from("S-");
        s.push(user);
        out.deny_unix.push(PathBuf::from("/run/screen").join(&s));
        out.deny_unix
            .push(PathBuf::from("/var/run/screen").join(&s));
    }
    if let Some(home) = env("HOME") {
        out.deny_unix.push(home.join(".screen"));
    }
    if let Ok(addr) = std::env::var("DBUS_SESSION_BUS_ADDRESS") {
        for part in addr.split(';') {
            for kv in part
                .split_once(':')
                .map(|(_, r)| r)
                .unwrap_or("")
                .split(',')
            {
                match kv.split_once('=') {
                    Some(("path", p)) => out.deny_unix.push(real(Path::new(p))),
                    Some(("abstract", n)) => out.deny_abstract.push(n.to_owned()),
                    Some(("dir" | "tmpdir", d)) => out.deny_unix.push(real(Path::new(d))),
                    _ => {}
                }
            }
        }
    }
    if let Some(agent) = env("SSH_AUTH_SOCK") {
        out.allow_unix.push(real(&agent));
    }
    out.deny_unix.sort();
    out.deny_unix.dedup();
    out
}

/// Startup files, user units and tool configs in `home` through which a write today becomes
/// a command the owner (or the daemon's own git) runs tomorrow, unsandboxed: shell rc and
/// profile files, `~/.config/systemd`, autostart entries, `environment.d`, ssh config
/// (`ProxyCommand`, `rc`), the global git config (`core.fsmonitor`, `core.hooksPath`,
/// `core.sshCommand`). Directories among them that are missing are created first by
/// [`Sandboxer::launch`] (so landlock can give them a rule without walling off their parent).
pub fn persistence_paths(home: &Path) -> Vec<PathBuf> {
    [
        ".bashrc",
        ".bash_profile",
        ".bash_login",
        ".bash_logout",
        ".profile",
        ".zshrc",
        ".zshenv",
        ".zprofile",
        ".zlogin",
        ".zlogout",
        ".pam_environment",
        ".xprofile",
        ".xsessionrc",
        ".xinitrc",
        ".ssh",
        ".gitconfig",
        ".config/git",
        ".config/fish",
        ".config/systemd",
        ".config/autostart",
        ".config/environment.d",
        ".local/share/systemd",
    ]
    .iter()
    .map(|p| home.join(p))
    .collect()
}

/// The directories of [`persistence_paths`] that [`Sandboxer::launch`] creates when missing.
const PERSISTENCE_DIRS: [&str; 4] = [
    ".config/systemd",
    ".config/autostart",
    ".config/environment.d",
    ".local/share/systemd",
];

/// `path` resolved through symlinks when it exists (sandboxes match real paths), else as is.
fn real(path: &Path) -> PathBuf {
    std::fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf())
}

/// The sandbox a harness session runs in, or `None` to run unsandboxed (no backend; callers
/// log that loudly and `doctor` reports it).
///
/// Denied: `~/.tandem` (database, keys, daemon socket, other sessions' MCP configs and shim
/// sockets), the accounts root (every other account's shadow home with its credentials, and
/// the account secret files: headless tokens and API keys reach the harness on an inherited
/// descriptor the daemon opened, so the files themselves can stay denied), and the default
/// homes' credential files the account does not own. Re-exposed: the account's own shadow
/// home (the CLI keeps and refreshes its own login there), the working directory, and the
/// listed carve-outs.
pub fn policy_for(input: &PolicyInput) -> Option<SandboxSpec> {
    let backend = input.backend?;
    let mut deny = vec![real(&input.tandem_home)];
    if let Some(root) = &input.accounts_root {
        deny.push(real(root));
    }
    let own_home = input.shadow_home.as_deref().map(real);
    for f in &input.credential_files {
        let f = real(f);
        if own_home.as_ref().is_some_and(|h| f.starts_with(h)) || deny.contains(&f) {
            continue;
        }
        deny.push(f);
    }
    let mut writable: Vec<PathBuf> = own_home.into_iter().collect();
    writable.extend(input.cwd.as_deref().map(real));
    writable.extend(input.writable.iter().map(|p| real(p)));
    let readable = input.readable.iter().map(|p| real(p)).collect();
    // A harness that could write `cgroup.procs` could leave the shim scope that marks it.
    let mut read_only: Vec<PathBuf> = [Path::new("/sys/fs/cgroup")]
        .into_iter()
        .filter(|p| cfg!(target_os = "linux") && p.is_dir())
        .map(Path::to_path_buf)
        .collect();
    // Startup files: never re-exposed by a carve-out (the worktree is never one of them).
    read_only.extend(
        input
            .persistence
            .iter()
            .filter(|p| p.exists())
            .map(|p| real(p))
            .filter(|p| !deny.iter().any(|d| p.starts_with(d))),
    );
    Some(SandboxSpec {
        backend,
        deny,
        deny_connect: vec![real(&input.daemon_socket)],
        writable,
        required: input.required,
        readable,
        read_only,
        deny_unix: input.sockets.deny_unix.clone(),
        allow_unix: input.sockets.allow_unix.clone(),
        deny_abstract: input.sockets.deny_abstract.clone(),
    })
}

// ---- Spawn registry (Linux /proc, macOS proc_pidinfo) ----

/// What the kernel says about a process: parent, start time, session id.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ProcInfo {
    pub ppid: i32,
    pub start_time: u64,
    pub sid: i32,
}

/// [`ProcInfo`] of `pid`, or `None` when it is gone (or the platform cannot say).
pub fn proc_info(pid: i32) -> Option<ProcInfo> {
    #[cfg(target_os = "linux")]
    {
        let stat = std::fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
        // `pid (comm) state ppid pgrp session … starttime(22)`: comm may hold spaces and
        // parentheses, so split after the last ')'.
        let rest = &stat[stat.rfind(')')? + 2..];
        let f: Vec<&str> = rest.split_whitespace().collect();
        // rest[0] is field 3 (state).
        if f.first() == Some(&"Z") {
            return None;
        }
        Some(ProcInfo {
            ppid: f.get(1)?.parse().ok()?,
            sid: f.get(3)?.parse().ok()?,
            start_time: f.get(19)?.parse().ok()?,
        })
    }
    #[cfg(target_os = "macos")]
    {
        macos::proc_info(pid).map(|(ppid, start_time, sid)| ProcInfo {
            ppid,
            start_time,
            sid,
        })
    }
    #[cfg(not(any(target_os = "linux", target_os = "macos")))]
    {
        let _ = pid;
        None
    }
}

#[cfg(target_os = "macos")]
#[path = "proc_macos.rs"]
mod macos;

/// The daemon's spawn registry: every process tandem starts for an agent, keyed by pid and
/// kernel start time (a reused pid never matches). Entries of processes that are gone are
/// pruned as lookups meet them, so a site that cannot easily unregister (a shim that outlives
/// the session) does not leak.
#[derive(Debug, Default)]
pub struct ProcSpawns {
    inner: parking_lot::Mutex<SpawnTable>,
}

#[derive(Debug, Default)]
struct SpawnTable {
    next: u64,
    by_token: std::collections::HashMap<u64, SpawnRecord>,
}

impl ProcSpawns {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn len(&self) -> usize {
        self.inner.lock().by_token.len()
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    fn matches(rec: &SpawnRecord, pid: i32, info: &ProcInfo) -> bool {
        rec.pid as i32 == pid && rec.start_time.is_none_or(|t| t == info.start_time)
    }
}

/// Parent chains longer than this are cut (pid 1 is normally reached in a handful of steps).
const MAX_ANCESTRY: usize = 128;

impl SpawnRegistry for ProcSpawns {
    fn register(&self, mut record: SpawnRecord) -> SpawnToken {
        if record.start_time.is_none() {
            record.start_time = proc_info(record.pid as i32).map(|i| i.start_time);
        }
        let mut t = self.inner.lock();
        t.next += 1;
        let token = t.next;
        t.by_token.insert(token, record);
        SpawnToken(token)
    }

    fn unregister(&self, token: SpawnToken) {
        self.inner.lock().by_token.remove(&token.0);
    }

    fn ancestor_of(&self, pid: i32) -> Option<SpawnRecord> {
        let records: Vec<(u64, SpawnRecord)> = {
            let t = self.inner.lock();
            if t.by_token.is_empty() {
                return None;
            }
            t.by_token.iter().map(|(k, v)| (*k, v.clone())).collect()
        };
        // Prune the dead first (their pids may be reused by anyone).
        let mut live = Vec::with_capacity(records.len());
        let mut dead = Vec::new();
        for (token, rec) in records {
            match proc_info(rec.pid as i32) {
                Some(info) if rec.start_time.is_none_or(|t| t == info.start_time) => {
                    live.push((rec, info));
                }
                _ => dead.push(token),
            }
        }
        if !dead.is_empty() {
            let mut t = self.inner.lock();
            for token in dead {
                t.by_token.remove(&token);
            }
        }
        if live.is_empty() {
            return None;
        }
        let mut cur = pid;
        let mut first = None;
        for _ in 0..MAX_ANCESTRY {
            let Some(info) = proc_info(cur) else { break };
            if let Some((rec, _)) = live.iter().find(|(r, _)| Self::matches(r, cur, &info)) {
                return Some(rec.clone());
            }
            first.get_or_insert(info);
            if info.ppid <= 1 || info.ppid == cur {
                break;
            }
            cur = info.ppid;
        }
        // A process that left the tree (a double fork re-parented to init where no subreaper
        // catches it) usually still sits in the session a registered spawn leads: shims and
        // PTY children call setsid(), and harness tool processes rarely do.
        let sid = first?.sid;
        live.into_iter()
            .find(|(r, _)| r.pid as i32 == sid)
            .map(|(r, _)| r)
    }
}

/// The process-wide registry every spawn site reports to; `serve` hands it to the daemon
/// (`Daemon::set_spawns`). Shared by every daemon in a process (tests): only descendants of
/// processes some daemon started are downgraded, which no test client is.
pub fn global() -> Arc<ProcSpawns> {
    static GLOBAL: std::sync::OnceLock<Arc<ProcSpawns>> = std::sync::OnceLock::new();
    GLOBAL.get_or_init(|| Arc::new(ProcSpawns::new())).clone()
}

/// Registers `pid` with the global registry (pid 0, "unknown", is ignored). The entry lives
/// until the process is gone; the token is for callers that want to drop it earlier.
pub fn register(
    pid: u32,
    kind: SpawnKind,
    thread_id: Option<ThreadId>,
    harness: Option<HarnessRef>,
) -> Option<SpawnToken> {
    (pid != 0).then(|| {
        global().register(SpawnRecord {
            pid,
            start_time: None,
            kind,
            thread_id,
            harness,
        })
    })
}

/// `launch.start()`, with the launcher's pid (the shim, or `systemd-run`, which execs it in
/// place) registered before the harness can run, under the spawn gate.
pub async fn start_shim(
    launch: &tandem_shim::ShimLaunch,
    thread_id: Option<ThreadId>,
    harness: Option<HarnessRef>,
) -> std::io::Result<u32> {
    launch
        .start_hooked(move || {
            let gate = spawning();
            move |pid| {
                register(pid, SpawnKind::Shim, thread_id, harness);
                drop(gate);
            }
        })
        .await
}

/// [`jsonl_rpc::spawn`] for a harness started without a shim, registered under the spawn
/// gate.
pub fn spawn_direct(
    child: &jsonl_rpc::ChildSpec,
    thread_id: Option<ThreadId>,
    harness: Option<HarnessRef>,
) -> std::io::Result<jsonl_rpc::process::AgentProcess> {
    let _gate = spawning();
    let p = jsonl_rpc::spawn(child)?;
    register(p.pid, SpawnKind::Harness, thread_id, harness);
    Ok(p)
}

/// How an ACP agent's `terminal/create` commands are confined: in the agent session's own
/// spec (SPEC §10.6 "wraps every harness"; the PTY manager starts them, not the shim).
#[derive(Debug, Clone)]
pub struct TerminalSandbox {
    pub spec: SandboxSpec,
    /// Where the spec is on disk (the landlock trampoline reads it).
    pub spec_file: PathBuf,
    /// The `tandem-shim` binary (the landlock trampoline).
    pub shim: PathBuf,
}

impl TerminalSandbox {
    /// The terminal sandbox of a shim launch that has a spec.
    pub fn for_launch(launch: &tandem_shim::ShimLaunch, shim: &Path) -> Option<Self> {
        launch.sandbox.clone().map(|spec| Self {
            spec,
            spec_file: launch.sandbox_spec_path(),
            shim: shim.to_path_buf(),
        })
    }

    /// The spec a shim at `socket` was started with, re-read after a daemon restart.
    pub fn for_socket(socket: &Path, shim: &Path) -> Option<Self> {
        let probe = tandem_shim::ShimLaunch::new(shim, socket, jsonl_rpc::ChildSpec::new("x"));
        let spec_file = probe.sandbox_spec_path();
        let spec = SandboxSpec::read_from(&spec_file).ok()?;
        Some(Self {
            spec,
            spec_file,
            shim: shim.to_path_buf(),
        })
    }

    /// `command` (program and arguments) wrapped to run inside the spec.
    pub fn wrap(&self, command: Vec<String>) -> Vec<String> {
        let mut it = command.into_iter();
        let program = it.next().unwrap_or_default();
        let (p, args) = tandem_shim::sandbox::wrap_command(
            &self.spec,
            &self.spec_file,
            &self.shim,
            program.into(),
            it.map(Into::into).collect(),
        );
        std::iter::once(p)
            .chain(args)
            .map(|a| a.to_string_lossy().into_owned())
            .collect()
    }
}

/// The daemon's child whose environment holds `marker` (`NAME=value`), for spawn sites that
/// do not learn the pid themselves (ACP terminals open through the PTY manager). Linux only;
/// `None` elsewhere or when no such child exists.
pub fn child_with_env(marker: &str) -> Option<u32> {
    #[cfg(target_os = "linux")]
    {
        let me = std::process::id() as i32;
        for e in std::fs::read_dir("/proc").ok()?.flatten() {
            let Some(pid) = e.file_name().to_str().and_then(|s| s.parse::<i32>().ok()) else {
                continue;
            };
            if proc_info(pid).is_none_or(|i| i.ppid != me) {
                continue;
            }
            let Ok(env) = std::fs::read(format!("/proc/{pid}/environ")) else {
                continue;
            };
            if env.split(|b| *b == 0).any(|kv| kv == marker.as_bytes()) {
                return Some(pid as u32);
            }
        }
        None
    }
    #[cfg(not(target_os = "linux"))]
    {
        let _ = marker;
        None
    }
}

// ---- Sandboxer: what the drivers call before each launch ----

/// `sandbox.mode`: `auto` (best available), a forced backend, or `off`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SandboxMode {
    Auto,
    Force(SandboxBackend),
    Off,
}

impl SandboxMode {
    pub fn parse(s: &str) -> Self {
        match s {
            "bubblewrap" => Self::Force(SandboxBackend::Bubblewrap),
            "landlock" => Self::Force(SandboxBackend::Landlock),
            "sandbox-exec" => Self::Force(SandboxBackend::SandboxExec),
            "off" => Self::Off,
            _ => Self::Auto,
        }
    }
}

/// The effective `sandbox.*` settings.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SandboxSettings {
    pub mode: SandboxMode,
    pub required: bool,
}

impl Default for SandboxSettings {
    fn default() -> Self {
        Self {
            mode: SandboxMode::Auto,
            required: false,
        }
    }
}

pub type SettingsReader =
    Arc<dyn Fn() -> futures::future::BoxFuture<'static, SandboxSettings> + Send + Sync>;

/// Where the things a policy names live (from `TandemPaths` and `AccountsConfig`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SandboxPaths {
    pub tandem_home: PathBuf,
    pub daemon_socket: PathBuf,
    pub accounts_root: PathBuf,
    pub claude_shared: PathBuf,
    pub codex_shared: PathBuf,
    /// Re-exposed read-write to account-wide launches ([`LaunchRequest::account_wide`]):
    /// thread worktrees and the title-session directory.
    pub writable: Vec<PathBuf>,
    /// Re-exposed read-only: prompt attachments.
    pub readable: Vec<PathBuf>,
    /// Created (0700) before a landlock launch when missing: directories harnesses create on
    /// first run directly in `$HOME`, where landlock lets nothing be created
    /// ([`tandem_shim::sandbox::landlock_rules`]).
    pub precreate: Vec<PathBuf>,
    /// The owner's home, whose startup files stay read-only ([`persistence_paths`]).
    pub home: Option<PathBuf>,
}

/// Which default-home login a harness process uses as its own (and may therefore read).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OwnLogin {
    Claude,
    Codex,
    /// An ACP agent with neither (its own login lives outside tandem's homes).
    Neither,
}

/// One launch to sandbox.
#[derive(Debug, Clone)]
pub struct LaunchRequest<'a> {
    pub own: OwnLogin,
    pub home: &'a crate::harness::AccountHome,
    pub cwd: Option<&'a Path>,
    /// Session files outside the shared carve-outs (the Claude MCP config).
    pub readable: Vec<PathBuf>,
    /// One process serves every thread of the account in any worktree (a Codex app-server):
    /// it gets every thread worktree and the title directory. Other launches get only their
    /// own `cwd`, so one thread's harness cannot touch another thread's worktree.
    pub account_wide: bool,
}

/// What a launch gets.
#[derive(Debug, Clone, Default)]
pub struct LaunchSandbox {
    pub spec: Option<SandboxSpec>,
    /// Set when the harness runs without the sandbox the settings asked for: shown to the
    /// session as a warning (and logged at error level, once per reason).
    pub warning: Option<String>,
}

/// Builds the sandbox spec of every harness launch (SPEC §10.6): detects the backend once,
/// reads `sandbox.*` per launch, and never degrades silently.
pub struct Sandboxer {
    paths: SandboxPaths,
    detected: tokio::sync::OnceCell<tandem_shim::sandbox::Detection>,
    settings: parking_lot::RwLock<Option<SettingsReader>>,
    /// The last unsandboxed-launch message logged ([`Self::log_unsandboxed`]).
    logged: parking_lot::Mutex<Option<String>>,
}

impl std::fmt::Debug for Sandboxer {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Sandboxer")
            .field("paths", &self.paths)
            .field("detected", &self.detected.get())
            .finish_non_exhaustive()
    }
}

impl Sandboxer {
    pub fn new(paths: SandboxPaths) -> Self {
        Self {
            paths,
            detected: tokio::sync::OnceCell::new(),
            settings: parking_lot::RwLock::new(None),
            logged: parking_lot::Mutex::new(None),
        }
    }

    /// Logs an unsandboxed launch at error level when the reason is new. Titles and recaps
    /// launch an agent each, and a line per launch pushes every other warning out of the
    /// diagnostics tail ([`crate::logring`]). Threads still get their own notice every time.
    fn log_unsandboxed(&self, msg: &str) {
        let mut logged = self.logged.lock();
        if logged.as_deref() == Some(msg) {
            tracing::debug!("{msg}");
        } else {
            tracing::error!("{msg}");
            *logged = Some(msg.to_owned());
        }
    }

    pub fn paths(&self) -> &SandboxPaths {
        &self.paths
    }

    /// `serve` connects the settings once the store is open; until then the defaults apply.
    pub fn set_settings(&self, reader: SettingsReader) {
        *self.settings.write() = Some(reader);
    }

    /// The machine's best backend (probed once; bubblewrap's probe runs a process).
    pub async fn detection(&self) -> &tandem_shim::sandbox::Detection {
        self.detected
            .get_or_init(|| async {
                let d = tokio::task::spawn_blocking(|| tandem_shim::sandbox::detect(None))
                    .await
                    .unwrap_or_else(|_| tandem_shim::sandbox::Detection {
                        backend: None,
                        landlock_abi: None,
                        notes: vec!["detection panicked".into()],
                    });
                match d.backend {
                    Some(SandboxBackend::Landlock) => tracing::warn!(
                        "agent sandbox: {} (degraded: landlock cannot hide the daemon socket, \
                         which the peer ancestry check covers, and blocks creating entries \
                         directly in $HOME)",
                        d.summary()
                    ),
                    Some(_) => tracing::info!("agent sandbox: {}", d.summary()),
                    None => tracing::error!("agent sandbox: {}", d.summary()),
                }
                d
            })
            .await
    }

    async fn settings(&self) -> SandboxSettings {
        let reader = self.settings.read().clone();
        match reader {
            Some(r) => r().await,
            None => SandboxSettings::default(),
        }
    }

    /// The spec for one launch. `Err` refuses the launch (`sandbox.required` with no usable
    /// backend); `Ok` with no spec runs unsandboxed and carries the warning to show.
    pub async fn launch(&self, req: LaunchRequest<'_>) -> Result<LaunchSandbox, String> {
        let settings = self.settings().await;
        let detected = self.detection().await;
        let backend = match settings.mode {
            SandboxMode::Off => None,
            SandboxMode::Auto => detected.backend,
            SandboxMode::Force(b) if detected.backend == Some(b) => Some(b),
            SandboxMode::Force(b) => {
                // Forced to a backend that is not the detected best: check it on its own.
                tokio::task::spawn_blocking(move || tandem_shim::sandbox::detect(Some(b)))
                    .await
                    .ok()
                    .and_then(|d| d.backend)
            }
        };
        let Some(backend) = backend else {
            let why = match settings.mode {
                SandboxMode::Off => "sandbox.mode is off".to_owned(),
                _ => detected.summary(),
            };
            let msg = format!(
                "This agent runs WITHOUT tandem's OS sandbox ({why}): it can read ~/.tandem and \
                 other accounts' credentials."
            );
            if settings.required && settings.mode != SandboxMode::Off {
                return Err(format!(
                    "sandbox.required is on and no sandbox is available ({why})"
                ));
            }
            self.log_unsandboxed(&msg);
            return Ok(LaunchSandbox {
                spec: None,
                warning: Some(msg),
            });
        };
        let p = &self.paths;
        if backend == SandboxBackend::Landlock {
            for d in &p.precreate {
                if !d.exists() {
                    let _ = crate::accounts::links::mkdir_private(d);
                }
            }
        }
        let own_home = match req.home {
            crate::harness::AccountHome::Shadow(h) => Some(h.clone()),
            crate::harness::AccountHome::Default => None,
        };
        let default_home = own_home.is_none();
        let claude_creds = p.claude_shared.join(".credentials.json");
        let codex_creds = p.codex_shared.join("auth.json");
        let mut credential_files = Vec::new();
        if !(default_home && req.own == OwnLogin::Claude) {
            credential_files.push(claude_creds);
        }
        if !(default_home && req.own == OwnLogin::Codex) {
            credential_files.push(codex_creds);
        }
        let mut readable = p.readable.clone();
        readable.extend(req.readable);
        let persistence = match &p.home {
            Some(home) => {
                for d in PERSISTENCE_DIRS {
                    let d = home.join(d);
                    if !d.exists() {
                        let _ = crate::accounts::links::mkdir_private(&d);
                    }
                }
                persistence_paths(home)
            }
            None => Vec::new(),
        };
        let input = PolicyInput {
            tandem_home: p.tandem_home.clone(),
            daemon_socket: p.daemon_socket.clone(),
            shadow_home: own_home,
            credential_files,
            cwd: req.cwd.map(Path::to_path_buf),
            backend: Some(backend),
            accounts_root: Some(p.accounts_root.clone()),
            readable,
            writable: if req.account_wide {
                p.writable.clone()
            } else {
                Vec::new()
            },
            required: settings.required,
            sockets: session_sockets(),
            persistence,
        };
        Ok(LaunchSandbox {
            spec: policy_for(&input),
            warning: None,
        })
    }
}

/// Sandboxers by daemon home, so [`attach`] finds the one [`Sandboxer::for_home`] built for
/// the drivers.
static BY_HOME: parking_lot::Mutex<Vec<(PathBuf, std::sync::Weak<Sandboxer>)>> =
    parking_lot::Mutex::new(Vec::new());

impl Sandboxer {
    /// The sandboxer of the daemon at `paths`, with the accounts layout of `accounts`.
    pub fn for_home(
        paths: &crate::transport::TandemPaths,
        accounts: &crate::accounts::AccountsConfig,
    ) -> Arc<Self> {
        let root = &paths.root;
        let s = Arc::new(Self::new(SandboxPaths {
            tandem_home: root.clone(),
            daemon_socket: paths.socket(),
            accounts_root: accounts.state_root.clone(),
            claude_shared: accounts.claude_shared.clone(),
            codex_shared: accounts.codex_shared.clone(),
            writable: vec![root.join("worktrees"), root.join("state").join("titles")],
            readable: {
                let mut r = vec![root.join("state").join("attachments")];
                // Agents run `tandemd mcp-bridge` (stdio MCP), and the binary may live under
                // the denied `~/.tandem` (`bin/<version>/tandemd` on ssh hosts): re-expose the
                // file itself, read-only (executable under every backend).
                r.extend(std::env::current_exe().ok().filter(|p| p.is_file()));
                r
            },
            precreate: {
                let mut v = vec![
                    accounts.claude_shared.clone(),
                    accounts.codex_shared.clone(),
                ];
                if let Some(home) = accounts.claude_shared.parent() {
                    v.extend([".cache", ".config", ".local/share"].map(|d| home.join(d)));
                }
                v
            },
            home: accounts.claude_shared.parent().map(Path::to_path_buf),
        }));
        let mut all = BY_HOME.lock();
        all.retain(|(_, w)| w.strong_count() > 0);
        all.push((root.clone(), Arc::downgrade(&s)));
        s
    }
}

/// `serve`'s one call (`docs/M5-INTERFACES.md` §9): the daemon consults the process-wide spawn
/// registry for every unix peer, and the drivers' sandboxer reads `sandbox.*` from its store.
pub fn attach(daemon: &crate::daemon::Daemon, paths: &crate::transport::TandemPaths) {
    daemon.set_spawns(global());
    let sandboxer = BY_HOME
        .lock()
        .iter()
        .rev()
        .find(|(root, _)| *root == paths.root)
        .and_then(|(_, w)| w.upgrade());
    if let Some(s) = sandboxer {
        let store = daemon.store().clone();
        s.set_settings(Arc::new(move || {
            let store = store.clone();
            Box::pin(async move {
                let stored = store
                    .settings(tandem_proto::SettingsScope::Daemon)
                    .await
                    .unwrap_or_default();
                let v = crate::settings::resolve(&stored, None);
                SandboxSettings {
                    mode: SandboxMode::parse(
                        v.get("sandbox.mode")
                            .and_then(|m| m.as_str())
                            .unwrap_or("auto"),
                    ),
                    required: v
                        .get("sandbox.required")
                        .and_then(serde_json::Value::as_bool)
                        .unwrap_or(false),
                }
            })
        }));
        // Probe now, so the log says what agents will run in before the first launch.
        tokio::spawn(async move {
            s.detection().await;
        });
    }
}

/// The driver-side hook: the sandboxer (`None` in tests and tools without one: harnesses run
/// unsandboxed exactly as before M5).
pub type SandboxHook = Option<Arc<Sandboxer>>;

/// Applies `hook` to a shim launch: sets `launch.sandbox`, or refuses. Returns the warning to
/// surface when the harness runs unsandboxed.
pub async fn prepare_shim_launch(
    hook: &SandboxHook,
    launch: &mut tandem_shim::ShimLaunch,
    req: LaunchRequest<'_>,
) -> Result<Option<String>, crate::harness::HarnessError> {
    let Some(s) = hook else { return Ok(None) };
    let decided = s
        .launch(req)
        .await
        .map_err(crate::harness::HarnessError::Unavailable)?;
    launch.sandbox = decided.spec;
    Ok(decided.warning)
}

/// A direct (shim-less) launch cannot be sandboxed: refuse when required, else warn.
pub async fn check_direct_launch(
    hook: &SandboxHook,
) -> Result<Option<String>, crate::harness::HarnessError> {
    let Some(s) = hook else { return Ok(None) };
    let settings = s.settings().await;
    if settings.mode == SandboxMode::Off {
        return Ok(None);
    }
    let msg = "This agent runs WITHOUT tandem's OS sandbox (no tandem-shim to apply it)".to_owned();
    if settings.required {
        return Err(crate::harness::HarnessError::Unavailable(format!(
            "sandbox.required is on: {msg}"
        )));
    }
    s.log_unsandboxed(&msg);
    Ok(Some(msg))
}

#[cfg(test)]
mod tests {
    use super::*;

    struct One(u32);
    impl SpawnRegistry for One {
        fn register(&self, _r: SpawnRecord) -> SpawnToken {
            SpawnToken(1)
        }
        fn unregister(&self, _t: SpawnToken) {}
        fn ancestor_of(&self, pid: i32) -> Option<SpawnRecord> {
            (pid as u32 == self.0).then_some(SpawnRecord {
                pid: self.0,
                start_time: None,
                kind: SpawnKind::Shim,
                thread_id: None,
                harness: None,
            })
        }
    }

    #[test]
    fn harness_trees_are_downgraded() {
        let owner = Principal {
            id: PrincipalId::new(),
            kind: PrincipalKind::Owner,
            name: "o".into(),
        };
        let me = std::process::id() as i32;
        assert_eq!(
            principal_for_unix_peer(Some(me), &owner, &NoSpawns),
            Some(owner.clone())
        );
        let p = principal_for_unix_peer(Some(me), &owner, &One(me as u32)).unwrap();
        assert_eq!(p.kind, PrincipalKind::Agent);
        // Fail closed: no pid, or a peer that is already gone, is not the owner.
        #[cfg(any(target_os = "linux", target_os = "macos"))]
        {
            let none = principal_for_unix_peer(None, &owner, &NoSpawns).unwrap();
            assert_eq!(none.kind, PrincipalKind::Agent);
            let mut c = std::process::Command::new("true").spawn().unwrap();
            let gone = c.id() as i32;
            c.wait().unwrap();
            let p = principal_for_unix_peer(Some(gone), &owner, &NoSpawns).unwrap();
            assert_eq!(p.kind, PrincipalKind::Agent, "{p:?}");
            // A zombie (exited, not yet reaped) is gone too.
            let z = std::process::Command::new("true").spawn().unwrap();
            let zpid = z.id() as i32;
            std::thread::sleep(std::time::Duration::from_millis(200));
            let p = principal_for_unix_peer(Some(zpid), &owner, &NoSpawns).unwrap();
            assert_eq!(p.kind, PrincipalKind::Agent, "{p:?}");
            drop(z);
        }
    }

    #[tokio::test]
    async fn unsandboxed_launches_warn_each_time_but_log_once() {
        use tracing_subscriber::layer::SubscriberExt;
        // The ring is shared with other tests, so a unique message is counted.
        let count = |msg: &str| {
            crate::logring::tail(crate::logring::CAPACITY)
                .iter()
                .filter(|l| l.contains(msg))
                .count()
        };
        let _guard = tracing::subscriber::set_default(
            tracing_subscriber::registry().with(crate::logring::layer()),
        );
        let none = PathBuf::from("/nonexistent");
        let s = Sandboxer::new(SandboxPaths {
            tandem_home: none.clone(),
            daemon_socket: none.clone(),
            accounts_root: none.clone(),
            claude_shared: none.clone(),
            codex_shared: none,
            writable: Vec::new(),
            readable: Vec::new(),
            precreate: Vec::new(),
            home: None,
        });
        s.set_settings(Arc::new(|| {
            Box::pin(async {
                SandboxSettings {
                    mode: SandboxMode::Off,
                    required: false,
                }
            })
        }));
        for _ in 0..3 {
            let got = s
                .launch(LaunchRequest {
                    own: OwnLogin::Neither,
                    home: &crate::harness::AccountHome::Default,
                    cwd: None,
                    readable: Vec::new(),
                    account_wide: false,
                })
                .await
                .unwrap();
            assert!(got.spec.is_none());
            assert!(got.warning.unwrap().contains("sandbox.mode is off"));
        }
        assert_eq!(count("sandbox.mode is off"), 1);
        // Another reason is news, and so is the first one coming back.
        s.log_unsandboxed("log-once test: other reason");
        s.log_unsandboxed("log-once test: other reason");
        assert_eq!(count("log-once test: other reason"), 1);
        s.log_unsandboxed("log-once test: first reason");
        s.log_unsandboxed("log-once test: other reason");
        assert_eq!(count("log-once test: other reason"), 2);
    }

    #[test]
    fn shim_scopes_mark_agent_cgroups() {
        assert!(cgroup_is_agent_scope(
            "/user.slice/user-1000.slice/user@1000.service/app.slice/tandem-agent-0123abcd.scope"
        ));
        assert!(cgroup_is_agent_scope(
            "/user.slice/u.service/app.slice/tandem-agent-1.scope/sub"
        ));
        assert!(!cgroup_is_agent_scope(
            "/user.slice/user-1000.slice/session-5.scope"
        ));
        assert!(!cgroup_is_agent_scope("/tandem-agent-x.service"));
        assert!(!in_agent_scope(std::process::id() as i32));
    }

    /// Shims that outlived the previous daemon (Codex app-servers have no `shim_sessions` row)
    /// are registered from their listening socket before the daemon accepts anyone.
    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn live_shim_sockets_are_registered_by_their_listener_pid() {
        let dir = tempfile::tempdir().unwrap();
        let sock = dir.path().join("codex-01X-abc.sock");
        let mut child = std::process::Command::new("python3")
            .args([
                "-c",
                "import socket,sys,time\ns=socket.socket(socket.AF_UNIX)\ns.bind(sys.argv[1])\n\
                 s.listen(4)\nprint('up',flush=True)\ntime.sleep(30)",
            ])
            .arg(&sock)
            .stdout(std::process::Stdio::piped())
            .spawn()
            .expect("python3");
        let mut line = String::new();
        std::io::BufRead::read_line(
            &mut std::io::BufReader::new(child.stdout.take().unwrap()),
            &mut line,
        )
        .unwrap();
        assert_eq!(line.trim(), "up");
        std::fs::write(dir.path().join("not-a-socket.log"), "x").unwrap();
        assert_eq!(register_live_shims(&[dir.path().to_path_buf()]).await, 1);
        let pid = child.id() as i32;
        let found = global().ancestor_of(pid).expect("registered");
        assert_eq!((found.pid as i32, found.kind), (pid, SpawnKind::Shim));
        let _ = child.kill();
        let _ = child.wait();
        assert!(global().ancestor_of(pid).is_none(), "pruned once gone");
    }

    #[tokio::test]
    async fn the_spawn_gate_holds_judgement_until_registration() {
        assert!(spawns_settled(std::time::Duration::from_secs(5)).await);
        let g = spawning();
        assert!(!spawns_settled(std::time::Duration::from_millis(20)).await);
        let waiter = tokio::spawn(spawns_settled(std::time::Duration::from_secs(5)));
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        drop(g);
        assert!(waiter.await.unwrap());
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn the_registry_finds_descendants_and_forgets_dead_spawns() {
        use std::process::{Command, Stdio};
        let reg = ProcSpawns::new();
        // sh (registered) -> sleep (its child): the child descends from the spawn.
        let mut sh = Command::new("sh")
            .args(["-c", "sleep 30 & echo $!; wait"])
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        let mut line = String::new();
        std::io::BufRead::read_line(
            &mut std::io::BufReader::new(sh.stdout.as_mut().unwrap()),
            &mut line,
        )
        .unwrap();
        let grandchild: i32 = line.trim().parse().unwrap();
        assert_eq!(reg.ancestor_of(grandchild), None);
        let token = reg.register(SpawnRecord {
            pid: sh.id(),
            start_time: None,
            kind: SpawnKind::Harness,
            thread_id: None,
            harness: None,
        });
        assert_eq!(reg.ancestor_of(grandchild).unwrap().pid, sh.id());
        assert_eq!(
            reg.ancestor_of(sh.id() as i32).unwrap().kind,
            SpawnKind::Harness
        );
        // This test process is not an agent.
        assert_eq!(reg.ancestor_of(std::process::id() as i32), None);
        // A record whose start time does not match (a reused pid) never matches.
        reg.unregister(token);
        reg.register(SpawnRecord {
            pid: sh.id(),
            start_time: Some(1),
            kind: SpawnKind::Harness,
            thread_id: None,
            harness: None,
        });
        assert_eq!(reg.ancestor_of(grandchild), None);
        assert!(reg.is_empty(), "the mismatched record was pruned");
        let _ = Command::new("kill").arg(grandchild.to_string()).status();
        let _ = sh.kill();
        let _ = sh.wait();
    }

    #[test]
    fn policy_denies_homes_and_logins_but_keeps_the_own_login_and_carve_outs() {
        let dir = tempfile::tempdir().unwrap();
        let r = std::fs::canonicalize(dir.path()).unwrap();
        let own = r.join("accounts/claude/A");
        std::fs::create_dir_all(&own).unwrap();
        let input = PolicyInput {
            tandem_home: r.join("tandem"),
            daemon_socket: r.join("tandem/run/daemon.sock"),
            shadow_home: Some(own.clone()),
            credential_files: vec![
                r.join("home/.claude/.credentials.json"),
                own.join(".credentials.json"),
            ],
            cwd: Some(r.join("home")),
            backend: Some(SandboxBackend::Landlock),
            accounts_root: Some(r.join("accounts")),
            readable: vec![r.join("tandem/run/claude/mcp.json")],
            writable: vec![r.join("tandem/worktrees")],
            required: true,
            sockets: SessionSockets {
                deny_unix: vec![r.join("run/user/7")],
                allow_unix: vec![r.join("run/user/7/gnupg")],
                deny_abstract: vec!["/tmp/dbus-x".into()],
            },
            persistence: vec![
                r.join("home/.bashrc"),
                r.join("home/.zshrc"),
                r.join("tandem/x"),
            ],
        };
        std::fs::create_dir_all(r.join("home")).unwrap();
        std::fs::write(r.join("home/.bashrc"), "").unwrap();
        let spec = policy_for(&input).unwrap();
        // Existing startup files read-only; missing ones and denied ones not listed again.
        assert!(spec.read_only.contains(&r.join("home/.bashrc")));
        assert!(!spec.read_only.contains(&r.join("home/.zshrc")));
        assert!(!spec.read_only.contains(&r.join("tandem/x")));
        assert_eq!(spec.deny_unix, vec![r.join("run/user/7")]);
        assert_eq!(spec.allow_unix, vec![r.join("run/user/7/gnupg")]);
        assert_eq!(spec.deny_abstract, vec!["/tmp/dbus-x".to_string()]);
        assert_eq!(
            spec.deny,
            vec![
                r.join("tandem"),
                r.join("accounts"),
                r.join("home/.claude/.credentials.json")
            ]
        );
        assert_eq!(spec.deny_connect, vec![r.join("tandem/run/daemon.sock")]);
        assert!(spec.writable.contains(&own));
        // `home` contains a denied login: the shim ignores it as a carve-out.
        assert!(!spec.effective_writable().contains(&r.join("home")));
        assert!(spec.required);
        assert_eq!(
            policy_for(&PolicyInput {
                backend: None,
                ..input
            }),
            None
        );
    }
}
