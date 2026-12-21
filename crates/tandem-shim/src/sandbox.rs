//! What OS sandbox the shim wraps its child in (SPEC §10.6). Owner: M5 sandbox track
//! (`docs/M5-INTERFACES.md` §8).
//!
//! The daemon builds a [`SandboxSpec`] (`tandemd::sandbox::policy_for`) and sets
//! `ShimLaunch::sandbox`; the launcher writes it as JSON to a 0600 file next to the socket and
//! passes `--sandbox-spec <file>` to the shim, which applies it before exec'ing the harness
//! ([`wrap_command`]):
//! - **bubblewrap** (Linux, preferred): an argv prefix, `bwrap --dev-bind / / --tmpfs <denied
//!   dir> … -- program args` ([`bwrap_args`]). Denied directories become empty read-only
//!   tmpfs mounts, denied files and sockets are covered by `/dev/null`, carve-outs are bound
//!   back from the host. Needs unprivileged user namespaces ([`probe_bwrap`] checks).
//! - **landlock** (Linux fallback): the shim re-execs itself as a trampoline
//!   (`tandem-shim __landlock-exec <spec> -- program args`), which restricts itself with
//!   [`landlock::restrict_self`] and execs the harness. Landlock is allow-list only, so the
//!   ruleset grants everything *except* the denied paths ([`landlock_rules`]); its limits are
//!   spelled out there.
//! - **sandbox-exec** (macOS): `sandbox-exec -p <profile> program args` ([`seatbelt_profile`]).
//!
//! It stacks under the harness's own sandbox: Claude Code's and Codex's per-command sandboxes
//! run inside it and can only narrow what it allows.

use std::ffi::OsString;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

/// How to confine the harness. Every path is absolute and canonical.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SandboxSpec {
    pub backend: SandboxBackend,
    /// Never readable or writable (`~/.tandem`, shadow-home credential files, other accounts'
    /// homes).
    pub deny: Vec<PathBuf>,
    /// Unix sockets the child may not connect to (the daemon socket).
    pub deny_connect: Vec<PathBuf>,
    /// Stay readable and writable even beneath a denied path (the worktree, the account's own
    /// shadow home, the title-session directory). Entries that contain a denied path are
    /// ignored: re-exposing them would undo the denial.
    pub writable: Vec<PathBuf>,
    /// Fail the launch (instead of running unsandboxed) when the backend is unavailable.
    pub required: bool,
    // ---- M5 sandbox
    /// Stay readable (not writable) beneath a denied path: the session's own MCP config file,
    /// prompt attachments. Same containment rule as `writable`.
    #[serde(default)]
    pub readable: Vec<PathBuf>,
    /// Readable but never writable, wherever they are (`/sys/fs/cgroup` on Linux: a harness
    /// that could write `cgroup.procs` could move itself out of the scope that marks it as a
    /// harness tree).
    #[serde(default)]
    pub read_only: Vec<PathBuf>,
    /// Unix sockets beneath these paths stay unreachable (`connect(2)` refused) though the
    /// files themselves are not denied: the user's session bus and systemd user manager
    /// (`$XDG_RUNTIME_DIR`), tmux and screen servers. Any of them runs a command for the
    /// harness *outside* the sandbox, as the owner (`systemd-run --user`, `tmux send-keys`, a
    /// D-Bus `StartTransientUnit`, the Secret Service holding tandem's own account secrets).
    /// bubblewrap mounts an empty tmpfs over each; landlock cannot mediate `connect(2)`, so the
    /// trampoline's connect guard ([`crate::connect_guard`]) refuses them; Seatbelt denies
    /// `network-outbound` to them.
    #[serde(default)]
    pub deny_unix: Vec<PathBuf>,
    /// Sockets (or directories of sockets) beneath a `deny_unix` path that stay reachable: the
    /// ssh agent (`$SSH_AUTH_SOCK`), gpg-agent. Never reopens `deny` or `deny_connect`.
    #[serde(default)]
    pub allow_unix: Vec<PathBuf>,
    /// Abstract unix socket names (without the leading NUL) refused the same way: a session
    /// bus at `unix:abstract=…`. Enforced by the connect guard (landlock) only: bubblewrap
    /// keeps the host network namespace, where abstract names live.
    #[serde(default)]
    pub deny_abstract: Vec<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SandboxBackend {
    Bubblewrap,
    Landlock,
    SandboxExec,
}

impl SandboxBackend {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Bubblewrap => "bubblewrap",
            Self::Landlock => "landlock",
            Self::SandboxExec => "sandbox-exec",
        }
    }
}

/// The shim argument naming the spec file.
pub const SPEC_ARG: &str = "--sandbox-spec";

/// First argument of the landlock trampoline (`tandem-shim __landlock-exec <spec> -- cmd…`).
pub const LANDLOCK_EXEC_ARG: &str = "__landlock-exec";

/// `/usr/bin/sandbox-exec` (macOS).
pub const SANDBOX_EXEC: &str = "/usr/bin/sandbox-exec";

impl SandboxSpec {
    /// `writable`/`readable` without the entries that contain a denied path.
    fn carve_outs<'a>(&'a self, list: &'a [PathBuf]) -> impl Iterator<Item = &'a PathBuf> + 'a {
        list.iter().filter(move |c| {
            c.is_absolute()
                && !self
                    .deny
                    .iter()
                    .chain(&self.deny_connect)
                    .chain(&self.read_only)
                    .any(|d| d.starts_with(c))
        })
    }

    pub fn effective_writable(&self) -> Vec<PathBuf> {
        self.carve_outs(&self.writable).cloned().collect()
    }

    pub fn effective_readable(&self) -> Vec<PathBuf> {
        self.carve_outs(&self.readable).cloned().collect()
    }

    /// Writes the spec as a 0600 JSON file (replacing an older one).
    pub fn write_to(&self, path: &Path) -> std::io::Result<()> {
        use std::io::Write;
        use std::os::unix::fs::OpenOptionsExt;
        let _ = std::fs::remove_file(path);
        let mut f = std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(path)?;
        f.write_all(&serde_json::to_vec(self).map_err(std::io::Error::other)?)?;
        Ok(())
    }

    pub fn read_from(path: &Path) -> std::io::Result<Self> {
        let bytes = std::fs::read(path)?;
        serde_json::from_slice(&bytes)
            .map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidData, e))
    }
}

/// The program and arguments the shim runs instead of `program args` to apply `spec`.
/// `spec_file` is where the spec was read from (the landlock trampoline reads it again) and
/// `shim_exe` the shim binary itself.
pub fn wrap_command(
    spec: &SandboxSpec,
    spec_file: &Path,
    shim_exe: &Path,
    program: OsString,
    args: Vec<OsString>,
) -> (OsString, Vec<OsString>) {
    match spec.backend {
        SandboxBackend::Bubblewrap => {
            let mut out = bwrap_args(spec);
            out.push("--".into());
            out.push(program);
            out.extend(args);
            (bwrap_binary().into_os_string(), out)
        }
        SandboxBackend::Landlock => {
            let mut out: Vec<OsString> = vec![
                LANDLOCK_EXEC_ARG.into(),
                spec_file.as_os_str().to_owned(),
                "--".into(),
                program,
            ];
            out.extend(args);
            (shim_exe.as_os_str().to_owned(), out)
        }
        SandboxBackend::SandboxExec => {
            let mut out: Vec<OsString> = vec!["-p".into(), seatbelt_profile(spec).into(), program];
            out.extend(args);
            (SANDBOX_EXEC.into(), out)
        }
    }
}

/// `bwrap` from `PATH` (falls back to the bare name).
pub fn bwrap_binary() -> PathBuf {
    std::env::var_os("PATH")
        .and_then(|p| {
            std::env::split_paths(&p)
                .map(|d| d.join("bwrap"))
                .find(|p| p.is_file())
        })
        .unwrap_or_else(|| PathBuf::from("bwrap"))
}

/// bubblewrap options for `spec` (without the trailing `-- program`): the host root as is,
/// denied directories replaced by empty read-only tmpfs mounts, denied files and sockets by
/// `/dev/null`, carve-outs bound back from the host (bwrap resolves bind sources outside the
/// new mounts).
///
/// A new pid namespace with its own `/proc`: with the host's `/proc`, `/proc/<pid>/root` and
/// `/proc/<pid>/fd/*` of any unsandboxed same-uid process (the daemon, the user's shell) lead
/// back into the host mount namespace, past every denial. The host network stays. The shim
/// still signals the harness's process group from outside (the group keeps its members), and
/// when bwrap's init inside the namespace dies the kernel kills everything in it.
pub fn bwrap_args(spec: &SandboxSpec) -> Vec<OsString> {
    let mut a: Vec<OsString> = Vec::new();
    let mut push = |xs: &[&std::ffi::OsStr]| a.extend(xs.iter().map(|x| x.to_os_string()));
    push(&["--dev-bind".as_ref(), "/".as_ref(), "/".as_ref()]);
    push(&[
        "--unshare-pid".as_ref(),
        "--proc".as_ref(),
        "/proc".as_ref(),
    ]);
    push(&["--die-with-parent".as_ref()]);
    let mut dirs = Vec::new();
    for d in &spec.deny {
        if d.is_dir() {
            push(&["--tmpfs".as_ref(), d.as_os_str()]);
            dirs.push(d);
        } else if d.exists() {
            push(&["--ro-bind".as_ref(), "/dev/null".as_ref(), d.as_os_str()]);
        }
    }
    for w in spec.effective_writable() {
        if w.exists() {
            push(&["--bind".as_ref(), w.as_os_str(), w.as_os_str()]);
        }
    }
    for r in spec.effective_readable() {
        if r.exists() {
            push(&["--ro-bind".as_ref(), r.as_os_str(), r.as_os_str()]);
        }
    }
    for r in &spec.read_only {
        if r.exists() {
            push(&["--ro-bind".as_ref(), r.as_os_str(), r.as_os_str()]);
        }
    }
    for d in dirs {
        push(&["--remount-ro".as_ref(), d.as_os_str()]);
    }
    // Socket directories: a private, writable, empty tmpfs (the harness may keep its own
    // runtime files there), with the allowed sockets bound back; single sockets: /dev/null.
    let mut hidden = Vec::new();
    for u in &spec.deny_unix {
        if u.is_dir() {
            push(&["--tmpfs".as_ref(), u.as_os_str()]);
            hidden.push(u);
        } else if u.exists() {
            push(&["--ro-bind".as_ref(), "/dev/null".as_ref(), u.as_os_str()]);
        }
    }
    for k in &spec.allow_unix {
        if k.exists() && hidden.iter().any(|h| k.starts_with(h)) {
            push(&["--bind".as_ref(), k.as_os_str(), k.as_os_str()]);
        }
    }
    for s in &spec.deny_connect {
        if s.exists() {
            push(&["--ro-bind".as_ref(), "/dev/null".as_ref(), s.as_os_str()]);
        }
    }
    a
}

/// Runs `bwrap` with the operations [`bwrap_args`] uses on a throwaway directory. `Err` holds
/// bwrap's own complaint (on Ubuntu 24.04 with `apparmor_restrict_unprivileged_userns=1`:
/// "setting up uid map: Permission denied").
pub fn probe_bwrap(bwrap: &Path) -> Result<(), String> {
    let dir = std::env::temp_dir().join(format!("tandem-bwrap-probe-{}", std::process::id()));
    let _ = std::fs::create_dir_all(dir.join("keep"));
    let out = std::process::Command::new(bwrap)
        .args([
            "--dev-bind",
            "/",
            "/",
            "--unshare-pid",
            "--proc",
            "/proc",
            "--die-with-parent",
            "--tmpfs",
        ])
        .arg(&dir)
        .arg("--bind")
        .arg(dir.join("keep"))
        .arg(dir.join("keep"))
        .arg("--remount-ro")
        .arg(&dir)
        .args(["--", "true"])
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::piped())
        .output();
    let _ = std::fs::remove_dir_all(&dir);
    match out {
        Ok(o) if o.status.success() => Ok(()),
        Ok(o) => Err(String::from_utf8_lossy(&o.stderr).trim().to_owned()),
        Err(e) => Err(e.to_string()),
    }
}

/// What this machine can sandbox with, and why the better backends are out.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Detection {
    pub backend: Option<SandboxBackend>,
    /// Landlock ABI version, when the kernel has it.
    pub landlock_abi: Option<u32>,
    /// One line per backend that was tried and not chosen.
    pub notes: Vec<String>,
}

impl Detection {
    /// One line for logs and `doctor`.
    pub fn summary(&self) -> String {
        let mut s = match (self.backend, self.landlock_abi) {
            (Some(SandboxBackend::Landlock), Some(abi)) => format!("landlock (ABI {abi})"),
            (Some(b), _) => b.as_str().to_owned(),
            (None, _) => "none: harnesses run UNSANDBOXED".to_owned(),
        };
        if !self.notes.is_empty() {
            s.push_str("; ");
            s.push_str(&self.notes.join("; "));
        }
        s
    }
}

/// Finds the best backend without privileges: a working `bwrap`, else landlock, on Linux;
/// `sandbox-exec` on macOS. `prefer` restricts the choice to one backend (settings).
pub fn detect(prefer: Option<SandboxBackend>) -> Detection {
    let mut notes = Vec::new();
    let landlock_abi = landlock::abi();
    if cfg!(target_os = "macos") {
        let ok = Path::new(SANDBOX_EXEC).is_file();
        if !ok {
            notes.push(format!("{SANDBOX_EXEC} is missing"));
        }
        let backend = (ok && matches!(prefer, None | Some(SandboxBackend::SandboxExec)))
            .then_some(SandboxBackend::SandboxExec);
        return Detection {
            backend,
            landlock_abi: None,
            notes,
        };
    }
    if !cfg!(target_os = "linux") {
        notes.push("no sandbox backend for this OS".into());
        return Detection {
            backend: None,
            landlock_abi: None,
            notes,
        };
    }
    if matches!(prefer, None | Some(SandboxBackend::Bubblewrap)) {
        let bwrap = bwrap_binary();
        if !bwrap.is_absolute() {
            notes.push("bubblewrap is not installed".into());
        } else {
            match probe_bwrap(&bwrap) {
                Ok(()) => {
                    return Detection {
                        backend: Some(SandboxBackend::Bubblewrap),
                        landlock_abi,
                        notes,
                    };
                }
                Err(e) => notes.push(format!("bubblewrap unusable ({e})")),
            }
        }
    }
    if matches!(prefer, None | Some(SandboxBackend::Landlock)) {
        match landlock_abi {
            Some(_) => {
                return Detection {
                    backend: Some(SandboxBackend::Landlock),
                    landlock_abi,
                    notes,
                };
            }
            None => notes.push("landlock is not enabled in this kernel".into()),
        }
    }
    Detection {
        backend: None,
        landlock_abi,
        notes,
    }
}

fn sbpl_quote(p: &Path) -> String {
    let s = p.to_string_lossy();
    let mut out = String::with_capacity(s.len() + 2);
    out.push('"');
    for c in s.chars() {
        if c == '"' || c == '\\' {
            out.push('\\');
        }
        out.push(c);
    }
    out.push('"');
    out
}

/// The macOS Seatbelt profile for `spec`. Everything stays allowed except the denied trees;
/// the carve-outs come after the denials because the last matching rule wins, and the socket
/// denial comes last of all so no carve-out reopens it.
pub fn seatbelt_profile(spec: &SandboxSpec) -> String {
    let mut p = String::from("(version 1)\n(allow default)\n");
    for d in &spec.deny {
        p.push_str(&format!(
            "(deny file-read* file-write* (subpath {}))\n",
            sbpl_quote(d)
        ));
    }
    for w in spec.effective_writable() {
        p.push_str(&format!(
            "(allow file-read* file-write* (subpath {}))\n",
            sbpl_quote(&w)
        ));
    }
    for r in spec.effective_readable() {
        p.push_str(&format!(
            "(allow file-read* (subpath {}))\n",
            sbpl_quote(&r)
        ));
    }
    for r in &spec.read_only {
        p.push_str(&format!("(deny file-write* (subpath {}))\n", sbpl_quote(r)));
    }
    for u in &spec.deny_unix {
        p.push_str(&format!(
            "(deny network-outbound (remote unix-socket (subpath {})))\n",
            sbpl_quote(u)
        ));
    }
    for k in &spec.allow_unix {
        p.push_str(&format!(
            "(allow network-outbound (remote unix-socket (subpath {})))\n",
            sbpl_quote(k)
        ));
    }
    // Ways to have launchd or another app run a command outside this sandbox, as the owner:
    // `launchctl submit/bootstrap`, `open` (LaunchServices starts the app unsandboxed) and
    // Apple Events (`tell application "Terminal" to do script`).
    p.push_str(
        "(deny process-exec (literal \"/bin/launchctl\") (literal \"/usr/bin/open\"))\n\
         (deny mach-lookup (global-name \"com.apple.coreservices.launchservicesd\"))\n\
         (deny appleevent-send)\n",
    );
    for s in &spec.deny_connect {
        p.push_str(&format!(
            "(deny network-outbound (remote unix-socket (path-literal {})))\n",
            sbpl_quote(s)
        ));
        p.push_str(&format!(
            "(deny file-read* file-write* (literal {}))\n",
            sbpl_quote(s)
        ));
    }
    p
}

/// What a landlock rule grants on one path.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Grant {
    /// Everything the ruleset handles.
    Full,
    /// Read, list, execute.
    Read,
    /// Listing only (the root: lets `ls` work on every directory, including denied ones,
    /// whose *names* are then visible but not their contents).
    List,
    /// A directory on the way to a denied path: listing only. Whatever is granted here is
    /// inherited by the denied tree, and landlock checks write access when a new file is
    /// opened, so even "create" rights would only let the harness litter empty files (measured:
    /// `mkdir ~/.x` succeeds, writing inside it does not). The daemon pre-creates the harness
    /// config dirs instead.
    Ancestor,
}

/// The landlock rules for `spec`. Landlock can only allow, and a rule covers everything
/// beneath its path, so "all but the denied paths" becomes: list rights on `/`, [`Grant::Ancestor`]
/// on every directory on the way to a denied path, full rights on every other entry of those
/// directories, then the carve-outs. Consequences, stated rather than hidden:
/// - directly inside a directory on the way to a denied path (`/`, `$HOME`, `~/.local/state`,
///   …) nothing can be created, renamed or removed (rights there are inherited by the denied
///   tree), so a write-to-temp-then-rename directly in `$HOME` fails while in-place writes to
///   existing files work; an entry created there by *another* process after the harness
///   started is not reachable by the harness until it restarts;
/// - landlock does not mediate `connect(2)` on path sockets, so `deny_connect` is enforced by
///   the daemon's peer ancestry check alone under this backend.
///
/// Symlinked entries get no rule: access through them is checked at their target.
pub fn landlock_rules(spec: &SandboxSpec) -> Vec<(PathBuf, Grant)> {
    landlock_rules_typed(spec)
        .into_iter()
        .map(|(p, g, _)| (p, g))
        .collect()
}

/// [`landlock_rules`] with whether each path is a directory, when `readdir` said so (saves an
/// `fstat` per rule; there are hundreds, one per entry of `$HOME`).
fn landlock_rules_typed(spec: &SandboxSpec) -> Vec<(PathBuf, Grant, Option<bool>)> {
    // Read-only paths are walked around like denied ones (so no `Full` rule covers them), then
    // get their own `Read` rule.
    let deny: Vec<&PathBuf> = spec
        .deny
        .iter()
        .chain(&spec.deny_connect)
        .chain(&spec.read_only)
        .collect();
    let mut rules = vec![(PathBuf::from("/"), Grant::List, Some(true))];
    type Rules = Vec<(PathBuf, Grant, Option<bool>)>;
    fn visit(dir: &Path, deny: &[&PathBuf], rules: &mut Rules) {
        let Ok(entries) = std::fs::read_dir(dir) else {
            return;
        };
        let mut entries: Vec<_> = entries.flatten().collect();
        entries.sort_by_key(|e| e.file_name());
        for e in entries {
            let path = e.path();
            if deny.iter().any(|d| **d == path) {
                continue;
            }
            let Ok(ft) = e.file_type() else { continue };
            if ft.is_symlink() {
                continue;
            }
            if ft.is_dir() && deny.iter().any(|d| d.starts_with(&path)) {
                rules.push((path.clone(), Grant::Ancestor, Some(true)));
                visit(&path, deny, rules);
            } else {
                rules.push((path, Grant::Full, Some(ft.is_dir())));
            }
        }
    }
    if deny.is_empty() {
        rules[0].1 = Grant::Full;
    } else {
        visit(Path::new("/"), &deny, &mut rules);
    }
    for w in spec.effective_writable() {
        rules.push((w, Grant::Full, None));
    }
    for r in spec.effective_readable() {
        rules.push((r, Grant::Read, None));
    }
    for r in &spec.read_only {
        rules.push((r.clone(), Grant::Read, None));
    }
    rules
}

/// Raw landlock (Linux ≥ 5.13). No crate: three syscalls whose numbers are the same on every
/// architecture.
#[allow(unsafe_code)] // raw syscalls, each with a SAFETY note
pub mod landlock {
    #[cfg(target_os = "linux")]
    use super::Grant;
    use super::SandboxSpec;

    /// What [`restrict_self`] applied.
    #[derive(Debug, Clone, PartialEq, Eq)]
    pub struct Applied {
        pub abi: u32,
        pub rules: usize,
        /// Paths whose rule could not be added (vanished, unreadable mount points).
        pub skipped: usize,
    }

    #[cfg(target_os = "linux")]
    mod sys {
        pub const SYS_CREATE_RULESET: libc::c_long = 444;
        pub const SYS_ADD_RULE: libc::c_long = 445;
        pub const SYS_RESTRICT_SELF: libc::c_long = 446;
        pub const CREATE_RULESET_VERSION: u32 = 1;
        pub const RULE_PATH_BENEATH: libc::c_int = 1;

        pub const EXECUTE: u64 = 1 << 0;
        pub const WRITE_FILE: u64 = 1 << 1;
        pub const READ_FILE: u64 = 1 << 2;
        pub const READ_DIR: u64 = 1 << 3;
        pub const ABI1_ALL: u64 = (1 << 13) - 1;
        pub const REFER: u64 = 1 << 13;
        pub const TRUNCATE: u64 = 1 << 14;
        pub const IOCTL_DEV: u64 = 1 << 15;

        #[repr(C)]
        pub struct RulesetAttr {
            pub handled_access_fs: u64,
        }

        #[repr(C, packed)]
        pub struct PathBeneathAttr {
            pub allowed_access: u64,
            pub parent_fd: i32,
        }
    }

    /// The kernel's landlock ABI version, or `None` when landlock is unavailable (old kernel,
    /// not in the `lsm=` list, other OS).
    pub fn abi() -> Option<u32> {
        #[cfg(target_os = "linux")]
        {
            // SAFETY: the version query takes no attribute pointer.
            let v = unsafe {
                libc::syscall(
                    sys::SYS_CREATE_RULESET,
                    std::ptr::null::<u8>(),
                    0usize,
                    sys::CREATE_RULESET_VERSION,
                )
            };
            (v > 0).then_some(v as u32)
        }
        #[cfg(not(target_os = "linux"))]
        {
            None
        }
    }

    #[cfg(target_os = "linux")]
    fn handled(abi: u32) -> u64 {
        let mut h = sys::ABI1_ALL;
        if abi >= 2 {
            h |= sys::REFER;
        }
        if abi >= 3 {
            h |= sys::TRUNCATE;
        }
        if abi >= 5 {
            h |= sys::IOCTL_DEV;
        }
        h
    }

    /// Restricts the calling process (and everything it execs) to [`super::landlock_rules`]
    /// of `spec`. Sets `PR_SET_NO_NEW_PRIVS` (which landlock requires; setuid binaries such as
    /// `sudo` stop elevating inside the sandbox).
    pub fn restrict_self(spec: &SandboxSpec) -> std::io::Result<Applied> {
        #[cfg(target_os = "linux")]
        {
            use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
            use std::os::unix::ffi::OsStrExt;
            let abi = abi().ok_or_else(|| {
                std::io::Error::new(
                    std::io::ErrorKind::Unsupported,
                    "landlock is not available in this kernel",
                )
            })?;
            let handled = handled(abi);
            let attr = sys::RulesetAttr {
                handled_access_fs: handled,
            };
            // SAFETY: attr is a valid, initialized struct of the size passed.
            let fd = unsafe {
                libc::syscall(
                    sys::SYS_CREATE_RULESET,
                    &attr as *const sys::RulesetAttr,
                    std::mem::size_of::<sys::RulesetAttr>(),
                    0u32,
                )
            };
            if fd < 0 {
                return Err(std::io::Error::last_os_error());
            }
            // SAFETY: the syscall returned a fresh descriptor we now own.
            let ruleset = unsafe { OwnedFd::from_raw_fd(fd as i32) };
            let file_rights = handled
                & (sys::EXECUTE
                    | sys::WRITE_FILE
                    | sys::READ_FILE
                    | sys::TRUNCATE
                    | sys::IOCTL_DEV);
            let rules = super::landlock_rules_typed(spec);
            let (mut added, mut skipped) = (0, 0);
            for (path, grant, known_dir) in &rules {
                let Ok(c) = std::ffi::CString::new(path.as_os_str().as_bytes()) else {
                    skipped += 1;
                    continue;
                };
                // SAFETY: c is a valid C string; O_PATH opens need no access to the file.
                let pfd = unsafe {
                    libc::open(
                        c.as_ptr(),
                        libc::O_PATH | libc::O_CLOEXEC | libc::O_NOFOLLOW,
                    )
                };
                if pfd < 0 {
                    skipped += 1;
                    continue;
                }
                // SAFETY: fresh descriptor from open.
                let pfd = unsafe { OwnedFd::from_raw_fd(pfd) };
                let is_dir = match known_dir {
                    Some(d) => *d,
                    None => {
                        // SAFETY: zeroed stat is a valid out-parameter for fstat.
                        let mut st: libc::stat = unsafe { std::mem::zeroed() };
                        // SAFETY: pfd is open; st is a valid out pointer.
                        if unsafe { libc::fstat(pfd.as_raw_fd(), &mut st) } != 0
                            || st.st_mode & libc::S_IFMT == libc::S_IFLNK
                        {
                            skipped += 1;
                            continue;
                        }
                        st.st_mode & libc::S_IFMT == libc::S_IFDIR
                    }
                };
                let want = match grant {
                    Grant::Full => handled,
                    Grant::Read => sys::EXECUTE | sys::READ_FILE | sys::READ_DIR,
                    Grant::List => sys::READ_DIR,
                    Grant::Ancestor => sys::READ_DIR,
                };
                let allowed = if is_dir { want } else { want & file_rights };
                if allowed == 0 {
                    continue;
                }
                let rule = sys::PathBeneathAttr {
                    allowed_access: allowed,
                    parent_fd: pfd.as_raw_fd(),
                };
                // SAFETY: rule is a valid packed attribute; both descriptors are open.
                let rc = unsafe {
                    libc::syscall(
                        sys::SYS_ADD_RULE,
                        ruleset.as_raw_fd(),
                        sys::RULE_PATH_BENEATH,
                        &rule as *const sys::PathBeneathAttr,
                        0u32,
                    )
                };
                if rc == 0 {
                    added += 1;
                } else {
                    skipped += 1;
                }
            }
            // SAFETY: prctl with integer arguments.
            if unsafe { libc::prctl(libc::PR_SET_NO_NEW_PRIVS, 1, 0, 0, 0) } != 0 {
                return Err(std::io::Error::last_os_error());
            }
            // SAFETY: the ruleset descriptor is open.
            if unsafe { libc::syscall(sys::SYS_RESTRICT_SELF, ruleset.as_raw_fd(), 0u32) } != 0 {
                return Err(std::io::Error::last_os_error());
            }
            Ok(Applied {
                abi,
                rules: added,
                skipped,
            })
        }
        #[cfg(not(target_os = "linux"))]
        {
            let _ = spec;
            Err(std::io::Error::new(
                std::io::ErrorKind::Unsupported,
                "landlock is Linux-only",
            ))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn spec(backend: SandboxBackend) -> SandboxSpec {
        SandboxSpec {
            backend,
            deny: vec!["/home/u/.tandem".into(), "/home/u/.codex/auth.json".into()],
            deny_connect: vec!["/home/u/.tandem/run/daemon.sock".into()],
            writable: vec![
                "/home/u/.tandem/worktrees".into(),
                // Contains a denied path: ignored.
                "/home/u".into(),
            ],
            required: false,
            readable: vec!["/home/u/.tandem/run/claude/mcp.json".into()],
            read_only: vec!["/sys/fs/cgroup".into()],
            deny_unix: vec![],
            allow_unix: vec![],
            deny_abstract: vec![],
        }
    }

    #[test]
    fn carve_outs_never_contain_a_denied_path() {
        let s = spec(SandboxBackend::Landlock);
        assert_eq!(
            s.effective_writable(),
            vec![PathBuf::from("/home/u/.tandem/worktrees")]
        );
        assert_eq!(s.effective_readable().len(), 1);
    }

    #[test]
    fn seatbelt_denies_then_carves_out_then_denies_the_socket() {
        let p = seatbelt_profile(&spec(SandboxBackend::SandboxExec));
        let deny = p
            .find("(deny file-read* file-write* (subpath \"/home/u/.tandem\"))")
            .unwrap();
        let carve = p
            .find("(allow file-read* file-write* (subpath \"/home/u/.tandem/worktrees\"))")
            .unwrap();
        let sock = p
            .find("(deny network-outbound (remote unix-socket (path-literal \"/home/u/.tandem/run/daemon.sock\")))")
            .unwrap();
        assert!(deny < carve && carve < sock, "{p}");
        assert!(!p.contains("(subpath \"/home/u\"))"), "{p}");
        assert_eq!(
            sbpl_quote(Path::new("/a\"b\\c")),
            "\"/a\\\"b\\\\c\"".to_string()
        );
    }

    #[test]
    fn bwrap_hides_denied_dirs_and_binds_carve_outs_back_before_remounting() {
        let dir = tempfile::tempdir().unwrap();
        let home = dir.path();
        let tandem = home.join(".tandem");
        let wt = tandem.join("worktrees");
        std::fs::create_dir_all(&wt).unwrap();
        let cred = home.join("auth.json");
        std::fs::write(&cred, "{}").unwrap();
        let s = SandboxSpec {
            backend: SandboxBackend::Bubblewrap,
            deny: vec![tandem.clone(), cred.clone()],
            deny_connect: vec![],
            writable: vec![wt.clone()],
            required: true,
            readable: vec![],
            read_only: vec![],
            deny_unix: vec![],
            allow_unix: vec![],
            deny_abstract: vec![],
        };
        let a: Vec<String> = bwrap_args(&s)
            .iter()
            .map(|x| x.to_string_lossy().into_owned())
            .collect();
        let t = tandem.display().to_string();
        let w = wt.display().to_string();
        let c = cred.display().to_string();
        let pos = |xs: &[&str]| {
            a.windows(xs.len())
                .position(|win| win.iter().zip(xs).all(|(x, y)| x == y))
                .unwrap_or_else(|| panic!("{xs:?} not in {a:?}"))
        };
        // Own pid namespace and /proc: no way back to the host mounts via /proc/<pid>/root.
        assert!(pos(&["--unshare-pid"]) < pos(&["--proc", "/proc"]));
        let tmpfs = pos(&["--tmpfs", &t]);
        let bind = pos(&["--bind", &w, &w]);
        let ro = pos(&["--remount-ro", &t]);
        pos(&["--ro-bind", "/dev/null", &c]);
        assert!(tmpfs < bind && bind < ro);
        let (prog, args) = wrap_command(
            &s,
            Path::new("/s.json"),
            Path::new("/shim"),
            "claude".into(),
            vec!["-p".into()],
        );
        assert!(prog.to_string_lossy().ends_with("bwrap"));
        assert_eq!(
            &args[args.len() - 3..],
            &["--".into(), OsString::from("claude"), "-p".into()]
        );
    }

    #[test]
    fn session_sockets_are_hidden_by_bwrap_and_seatbelt_and_ignored_by_landlock_rules() {
        let dir = tempfile::tempdir().unwrap();
        let rt = std::fs::canonicalize(dir.path()).unwrap();
        std::fs::create_dir_all(rt.join("gnupg")).unwrap();
        std::fs::write(rt.join("bus"), "").unwrap();
        let mut s = spec(SandboxBackend::Bubblewrap);
        s.deny_unix = vec![rt.clone()];
        s.allow_unix = vec![rt.join("gnupg")];
        let a: Vec<String> = bwrap_args(&s)
            .iter()
            .map(|x| x.to_string_lossy().into_owned())
            .collect();
        let r = rt.display().to_string();
        let g = rt.join("gnupg").display().to_string();
        let tmpfs = a
            .windows(2)
            .position(|w| w == ["--tmpfs", r.as_str()])
            .unwrap();
        let back = a
            .windows(3)
            .position(|w| w == ["--bind", g.as_str(), g.as_str()])
            .unwrap();
        assert!(tmpfs < back, "{a:?}");
        // Writable (the harness may keep runtime files there): never remounted read-only.
        assert!(
            !a.windows(2).any(|w| w == ["--remount-ro", r.as_str()]),
            "{a:?}"
        );

        let p = seatbelt_profile(&s);
        let deny = p
            .find(&format!(
                "(deny network-outbound (remote unix-socket (subpath \"{r}\")))"
            ))
            .unwrap();
        let allow = p
            .find(&format!(
                "(allow network-outbound (remote unix-socket (subpath \"{g}\")))"
            ))
            .unwrap();
        let sock = p
            .find("(path-literal \"/home/u/.tandem/run/daemon.sock\")")
            .unwrap();
        assert!(deny < allow && allow < sock, "{p}");
        assert!(p.contains("(deny appleevent-send)"), "{p}");

        s.backend = SandboxBackend::Landlock;
        assert!(
            !landlock_rules(&s)
                .iter()
                .any(|(q, g)| q.starts_with(&rt) && *g == Grant::Ancestor),
            "deny_unix must not wall off the runtime directory's files"
        );
    }

    #[test]
    fn landlock_rules_skip_denied_entries_and_their_ancestors() {
        let dir = tempfile::tempdir().unwrap();
        let root = std::fs::canonicalize(dir.path()).unwrap();
        for d in ["home/.tandem/worktrees/w", "home/proj", "home/.claude"] {
            std::fs::create_dir_all(root.join(d)).unwrap();
        }
        std::fs::write(root.join("home/.claude/.credentials.json"), "{}").unwrap();
        std::fs::write(root.join("home/.claude/settings.json"), "{}").unwrap();
        let s = SandboxSpec {
            backend: SandboxBackend::Landlock,
            deny: vec![
                root.join("home/.tandem"),
                root.join("home/.claude/.credentials.json"),
            ],
            deny_connect: vec![],
            writable: vec![root.join("home/.tandem/worktrees/w")],
            required: false,
            readable: vec![],
            read_only: vec![root.join("sys/cgroup")],
            deny_unix: vec![],
            allow_unix: vec![],
            deny_abstract: vec![],
        };
        std::fs::create_dir_all(root.join("sys/cgroup")).unwrap();
        std::fs::create_dir_all(root.join("sys/other")).unwrap();
        let rules = landlock_rules(&s);
        assert_eq!(
            rules
                .iter()
                .filter(|(q, _)| q == &root.join("sys/cgroup"))
                .map(|(_, g)| *g)
                .collect::<Vec<_>>(),
            vec![Grant::Read],
            "read-only: one Read rule, no Full"
        );
        let has = |p: &Path| rules.iter().find(|(q, _)| q == p).map(|(_, g)| *g);
        assert_eq!(has(&root.join("sys/other")), Some(Grant::Full));
        assert_eq!(has(&root.join("sys")), Some(Grant::Ancestor));
        assert_eq!(has(Path::new("/")), Some(Grant::List));
        assert_eq!(has(&root.join("home/proj")), Some(Grant::Full));
        assert_eq!(
            has(&root.join("home/.claude/settings.json")),
            Some(Grant::Full)
        );
        assert_eq!(
            has(&root.join("home/.tandem/worktrees/w")),
            Some(Grant::Full)
        );
        for ancestor in [root.join("home"), root.join("home/.claude")] {
            assert_eq!(
                has(&ancestor),
                Some(Grant::Ancestor),
                "{}",
                ancestor.display()
            );
        }
        for denied in [
            root.join("home/.tandem"),
            root.join("home/.claude/.credentials.json"),
        ] {
            assert_eq!(has(&denied), None, "{}", denied.display());
        }
    }
}
