# Agent sandbox (SPEC §10.6, M5 sandbox track)

Agents run as the owner's uid, so without help they could read the daemon's database and keys,
other accounts' logins, and drive the daemon socket as the owner. M5 adds two independent
layers:

1. **An OS sandbox around every harness**, applied by `tandem-shim` before it execs the CLI
   (`crates/tandem-shim/src/sandbox.rs`), with a policy the daemon builds per launch
   (`crates/tandemd/src/sandbox/mod.rs`, `policy_for` / `Sandboxer`).
2. **A spawn registry + peer ancestry check that fails closed**: every process tandem starts
   for an agent is registered (pid + kernel start time) before it can run; a unix-socket peer
   that descends from one, still sits in its session, sits in a shim's systemd scope, or can
   no longer be checked (gone, zombie, no pid) becomes the no-privilege `Agent` principal,
   which `authorize` refuses everything.

Both are on by default (`sandbox.mode = auto`).

## Policy

Denied (no read, no write; under landlock the *names* in denied directories stay listable,
because list rights on `/` and on every directory on the way are inherited downward, so
nothing secret may live in a file name: shim sockets are guarded by a key, see below):

| Path | Why |
| --- | --- |
| `~/.tandem` | store, relay/Noise keys, daemon socket, shim sockets, other threads' MCP configs (gateway bearer tokens) |
| accounts root (`~/.local/state/tandem`, macOS `~/Library/Application Support/tandem`) | every shadow home (other accounts' `.credentials.json` / `auth.json`), account secret files (headless tokens, API keys), MCP gateway state (plaintext secret file, session token files) |
| `~/.claude/.credentials.json`, `~/.codex/auth.json` | the default homes' logins, unless they are the session's own (account 0 of that harness, or an ACP agent whose quirk entry uses that home) |

Re-exposed beneath a denied path:

| Path | Access | Why |
| --- | --- | --- |
| the account's own shadow home | read-write | the CLI keeps and refreshes its own login there |
| the session cwd | read-write | worktrees live in `~/.tandem/worktrees`; Claude and ACP sessions get only their own (title sessions' cwd is `~/.tandem/state/titles`) |
| `~/.tandem/worktrees`, `~/.tandem/state/titles` | read-write | Codex app-servers only: one serves every thread of an account, in any worktree |
| the session's MCP config (`~/.tandem/run/claude/claude-mcp-<thread>.json`) | read | its own gateway bearer token |
| `~/.tandem/state/attachments` | read | prompt attachments by content hash; every session (see Open problems) |

Read-only everywhere: `/sys/fs/cgroup` (Linux), so a harness cannot write `cgroup.procs` to
leave the shim scope that marks it (below); and the owner's startup files
(`sandbox::persistence_paths`: shell rc and profile files, `~/.ssh`, `~/.gitconfig`,
`~/.config/{git,fish,systemd,autostart,environment.d}`, `~/.local/share/systemd`), through which
a write today becomes a command the owner or the daemon's own git runs later, unsandboxed.
Missing systemd/autostart/environment.d directories are created first so the rule exists.

**The owner's session sockets** (`deny_unix`, `allow_unix`, `deny_abstract`;
`sandbox::session_sockets`): a process that runs commands for whoever connects runs them
outside any sandbox, as the owner. Refused: all of `$XDG_RUNTIME_DIR` (the session bus, the
systemd user manager, rootless docker/podman, the keyring control socket, editor and terminal
IPC), every `DBUS_SESSION_BUS_ADDRESS` target, `/tmp/tmux-<uid>` and screen's directories;
kept: `$XDG_RUNTIME_DIR/gnupg` and `$SSH_AUTH_SOCK` (they sign, they run nothing). bubblewrap
mounts a private writable tmpfs over each directory and binds the kept sockets back;
landlock relies on the connect guard (below); Seatbelt denies `network-outbound` to them, and
also `launchctl`, `open`, LaunchServices lookups and Apple Events. Because the Secret Service
is on the session bus, the harness cannot read tandem's own keyring secrets either. Costs: a
harness cannot use the owner's rootless docker, the Secret Service or `systemctl --user`.

A carve-out that contains a denied path (a thread whose cwd is `$HOME`) is dropped, never
allowed to re-open the denial.

**How the harness still authenticates.** Subscription logins (`claude login`, `codex login`)
are the CLI's own file in its own home, which it must read and refresh, so the account's home
stays readable; only *other* accounts' files are denied. Headless tokens and API keys never
need their file: the daemon opens it and hands the value on an inherited pipe descriptor
(`CLAUDE_CODE_OAUTH_TOKEN_FILE_DESCRIPTOR`, `fd_files`), which survives the shim, the landlock
trampoline's exec and bubblewrap, so the file itself is denied. The token is in no
environment, so tool commands do not inherit it either. Protecting the account's *own* login
from the tools the model runs is the harness's own sandbox's job (it runs inside ours).

## Backends

`detect()` (shim crate; the daemon probes once at start, `doctor` reports it):

| Backend | When | Mechanism |
| --- | --- | --- |
| bubblewrap | Linux, `bwrap` on `PATH` and a probe run with the same operations succeeds | argv prefix: `--dev-bind / /`, `--unshare-pid --proc /proc` (with the host `/proc`, `/proc/<daemon pid>/root/…` and `/proc/<pid>/fd/*` of unsandboxed same-uid processes would lead back past every denial), `--tmpfs` + `--remount-ro` per denied dir, `/dev/null` over denied files and the socket, carve-outs bound back, `/sys/fs/cgroup` read-only; host network; `--die-with-parent` (killing bwrap's namespace init kills everything inside). Never ran end to end on the dev box (AppArmor blocks user namespaces there) |
| landlock | Linux, bubblewrap unusable (e.g. Ubuntu 24.04's `apparmor_restrict_unprivileged_userns=1`: "setting up uid map: Permission denied") | `tandem-shim __landlock-exec <spec> -- cmd`: forks; the child builds the ruleset, sets `no_new_privs`, `landlock_restrict_self`, installs the connect guard's seccomp filter and execs; the parent supervises `connect(2)` and exits as the child does |
| sandbox-exec | macOS | `sandbox-exec -p <profile>`: `(allow default)`, denials, carve-outs (last match wins), then the socket denial (`network-outbound` + `literal`) |

No backend: the harness runs unsandboxed and the launch says so loudly: `tracing::error!` per
launch, a session warning notice (Claude, Codex, ACP), `doctor` fails the
`sandbox` check. `sandbox.required = true` refuses the launch instead. A direct launch without
a shim (tests, missing `tandem-shim`) is treated the same way. An unreadable spec file makes
the shim (exit 1) or the trampoline (exit 126) refuse; neither ever falls back to running the
CLI unconfined.

**Layering.** The harness's own sandbox runs inside ours and can only narrow it. Under
bubblewrap, Claude Code's bubblewrap and Codex's sandbox nest (unprivileged user namespaces
work, or we would not have chosen bubblewrap). Under landlock (chosen only when bubblewrap
cannot create user namespaces, so the harness's bubblewrap could not either), Codex's own
landlock/seccomp stacks; landlock forbids mount changes, so a harness that needs its own
bubblewrap fails the same way it would without tandem. macOS: whether a Seatbelt profile can be
applied inside another is checked by `macos_sandbox_check.sh --run` (Mac step below).

### Landlock's limits (stated, not hidden)

Landlock only allows, and a rule covers everything beneath it, so "all but the denied paths"
is: list rights on `/`, list rights on each directory on the way to a denied path, full rights
on every other entry of those directories, then the carve-outs. Hence:

- nothing can be created, renamed or removed directly in `/`, `$HOME`, `~/.local`,
  `~/.local/state` (and `~/.claude` / `~/.codex` when their login file is denied): rights
  there would be inherited by the denied tree. In-place writes to existing files there work;
  write-to-temp-then-rename directly in `$HOME` does not. Granting "create" was tried and
  measured useless: landlock checks write access when the new file is opened, so it only lets
  the harness litter empty files. The daemon pre-creates `~/.claude`, `~/.codex`, `~/.cache`,
  `~/.config`, `~/.local/share` (0700) before a landlock launch;
- entries another process adds to those directories after the harness started are invisible
  to it until it restarts (the Codex app-server lives as long as its account's server);
- `connect(2)` on path sockets is not mediated by landlock (ABI ≤ 6). The trampoline closes
  that gap itself: it forks, the child applies landlock and a seccomp filter that hands every
  `connect(2)` to the parent (`tandem_shim::connect_guard`), and the parent, outside the
  sandbox, refuses the daemon socket, anything under a denied path (shim sockets) and the
  owner's session sockets (below), and makes every other connect for the caller without
  re-reading its arguments. `io_uring_setup` is refused (its connect bypasses seccomp);
  syscalls of a foreign ABI kill the process. A harness tree can no longer reach
  `systemd-run --user`, the session bus or a tmux server (tested with real `systemd-run`
  from the shim test and from a real `tandemd serve` harness);
- `chmod`/`utime` are not mediated either;
- `no_new_privs`: setuid programs (`sudo`) do not elevate inside the sandbox.

## Spawn registry and peer check

`sandbox::global()` (`ProcSpawns`) is consulted by `auth::resolve_principal` for every unix
peer with the owner's uid (`principal_for_unix_peer`). Registered: shims (at launch, at
re-attach, from `shim_sessions.shim_pid` in `Daemon::reattach_shims`, and every live
`*.sock` in `run/{claude,acp,codex}/shims` by its listener's `SO_PEERCRED` pid before the
daemon listens, which covers Codex app-servers that have no row), direct harness children,
Codex app-servers, ACP agents, ACP terminals (pid found through a `TANDEM_SPAWN` marker in the
child's environment, Linux), stdio MCP upstreams and worktree setup hooks. User PTYs are not
registered.

`ancestor_of(pid)` walks `/proc/<pid>/stat` (macOS: `proc_pidinfo`) to pid 1 matching pid +
start time, then falls back to the peer's session id. Entries whose process is gone are pruned
on lookup. The peer check fails closed:

- **ancestry**: a descendant of a registered spawn is an agent;
- **shim scope**: shims run in `systemd-run --user --scope --unit=tandem-agent-<hex>` when
  systemd is there; any peer whose cgroup path has a `tandem-agent-*.scope` component is an
  agent. The cgroup survives re-parenting, `setsid` and the shim's death, needs no
  registration (so no daemon-restart window either), and the sandbox makes `/sys/fs/cgroup`
  read-only so the harness cannot move out of it;
- **unverifiable peer**: no pid, a pid that is gone, or a zombie, is an agent. `SO_PEERCRED`
  names the process that called `connect(2)`; it may hand the descriptor to a child and exit
  before the daemon looks (tested: `relay-*-handoff.sock`). The liveness check runs after the
  walk, so a peer alive throughout had a complete walk; a dead peer's pid reused by an
  unrelated owner process within the accept latency would pass (needs a pid wrap-around);
- **registration window**: every spawn site holds the *spawn gate* (`sandbox::spawning`)
  from just before the spawn call until the pid is registered (`start_shim` registers the
  launcher pid, which is the shim's: `systemd-run --scope` execs in place); `Daemon::serve`
  waits for the gate to close (≤ 5 s, else agent) before judging a unix peer, so a harness that
  connects the moment it runs meets a registry that already holds it.

Escapes, and what closes them:

- **double fork**: the shim is a child subreaper (`PR_SET_CHILD_SUBREAPER`) and reaps the
  orphans it adopts, so they keep the shim as an ancestor (tested: a double-forked, `setsid`
  grandchild gets `Forbidden`);
- **outliving the shim** (`setsid cmd &`, then the harness exits): when the harness child
  exits, and again when the shim exits, the shim SIGKILLs its process group and then every
  child it has (adopted orphans included) until none is left (tested in
  `tandem-shim/tests/sandbox.rs`). A shim that is itself SIGKILLed cannot do that; its scope
  cgroup still marks the leftovers (systemd hosts only);
- **`setsid` + reparent to init** from non-shim spawns (ACP terminals, MCP servers, hooks):
  not closed on Linux without systemd scopes for those; macOS has no subreaper (Seatbelt
  denies the daemon socket itself).

## Shim sockets

Shim sockets live in `~/.tandem/run/*/shims`, denied by the sandbox, but under landlock they
are still connectable and their names listable. Each shim writes a 32-byte random key to
`<socket>.key` (0600, created before the socket exists) and refuses an `ATTACH` without it
(constant-time compare); the daemon's `attach` reads the file, which the sandbox denies to
harnesses (tested: the probe lists the shim directories, every `.key` read gets `EACCES`, and a
keyless or wrong-key attach gets no `HELLO`). So a harness in thread A cannot read thread B's
replay, inject stdin or JSON-RPC, or signal it. The shim removes the key with its socket.

## Secret storage

- MCP gateway secrets (`mcp/secrets.rs`, unchanged): Secret Service through `secret-tool` when
  a session bus exists and a provider answers a probe round trip; else one 0600 file named
  `secrets.plaintext.json`, labeled "plaintext file (0600)".
- Account tokens and API keys (`accounts/vault.rs`): the same rule. With a keyring, the secret
  is an item `service=tandem key=account/<id>/<name>`, no file stays on disk (a file from
  before is removed on the next sign-in), and the daemon keeps each one in a sealed,
  close-on-exec memfd it loads at start; launches reference it as `/proc/self/fd/<n>`, so
  `attach_fd_files` pipes the value to the harness exactly as from a file. Without one: 0600
  files `<accounts root>/secrets/<id>.<name>`, plaintext at rest (macOS today, no session bus,
  no `secret-tool`, or no provider). The sandbox denies the directory either way. `doctor`
  reports which (without a probe write). The dev box has no `secret-tool`, so the keyring path
  is tested against a fake `secret-tool` only.

## Spawn latency

Profiled with `strace -c` first: the landlock trampoline's cost is one syscall group per rule
(`openat` + `landlock_add_rule` + `close`; one rule per entry of `$HOME`, 541 rules on the dev
box with 440 entries in `$HOME`) plus one extra exec of the shim. `fstat` per rule was removed
by taking the type from `readdir`. Medians on the shared dev box (load average 50-60, so
expect noise):

| Measure | No sandbox | landlock | Overhead |
| --- | --- | --- | --- |
| `true` vs `tandem-shim __landlock-exec <real-home spec> -- true` (n=80 ×3) | 0.8-0.9 ms | 6.6-7.2 ms | ≈ +6 ms |
| same, empty spec (exec + `no_new_privs` only) | | 2.5-2.8 ms | ≈ +1.7 ms |
| shim launch → first child stdout line (`tests/sandbox.rs spawn_latency`, n=25 ×3, release) | p50 12.4-13.3 ms | p50 13.0-13.7 ms | p50 ≈ +0.8 ms (min +6-8 ms; the launcher polls the shim socket every 10 ms, which hides most of it) |
| `detect()` once per daemon (bubblewrap probe fails fast here) | | 8-14 ms | |

Against a harness CLI start of 0.5-2 s this is under 1%. Not done, because it is not needed at
these numbers: building the ruleset once in the daemon and passing the ruleset descriptor down
(invalidated on `$HOME` mtime), which would take the per-launch cost to one syscall.

Reproduce: `cargo test -p tandem-shim --release --test sandbox -- --ignored --nocapture spawn_latency`.

## Tests

- `crates/tandemd/tests/sandbox_serve.rs` (real `tandemd serve`, real Claude/Codex drivers and
  shims, fake CLIs + `sandbox_probe.py`): denied paths unreadable from inside the harness
  (`EACCES` exactly under landlock, so a missing file cannot pass for a denied one), own login
  readable, headless token on its descriptor with its file denied (probed by the token
  account's own harness), shim keys unreadable, daemon connections from the harness process,
  from an escaped grandchild and from a connector that handed its descriptor on and exited get
  `Forbidden` on every call (the handoff case fails without the fail-closed rule: checked),
  the owner's connection keeps working, normal turns complete on both harnesses. A second test
  runs an ACP `terminal/create` command under a real `PtyManager` with the agent's spec: it
  cannot read a denied file (the unwrapped control run can) and is a registered agent tree.
  (`tandemd serve` has no command-line option for ACP agents yet, so the ACP case drives
  `AcpTerminals` directly.)
- `crates/tandemd/tests/serve_drivers.rs` (unchanged) now runs sandboxed too, including
  restarts that re-attach shim-held CLIs; the ignored real-Codex case passes inside landlock with
  the dev Codex 0.173.0.
- `crates/tandem-shim/tests/sandbox.rs`: the real shim applies the detected backend
  (including a read-only path); an unreadable spec or trampoline spec never runs the child;
  attaching needs the key; `setsid`/double-forked processes do not outlive the shim.
- Unit tests: bwrap argv order (pid namespace), Seatbelt rule order and quoting, landlock rule
  set (read-only paths), carve-out containment, ancestry + principal downgrade, fail-closed
  for gone and zombie peers, shim-scope cgroup names, the spawn gate, live-shim registration
  by listener pid, account secrets in a (fake) Secret Service.

## Mac steps (cannot run on the Linux dev box)

1. `rustup target add aarch64-apple-darwin` is enough to compile-check from Linux:
   `crates/tandemd/tests/macos_sandbox_check.sh` (done here: passes).
2. On a Mac: `crates/tandemd/tests/macos_sandbox_check.sh --run`. It runs the registry unit
   test natively (`proc_pidinfo` start times), tandem-shim's sandbox tests under
   `sandbox-exec`, and the exact profile on a probe, which must print `PASS`. The probe's last
   two checks decide the layering question: if a nested `sandbox-exec` cannot start, Claude
   Code's and Codex's own Seatbelt sandboxes break under tandem's and the macOS default must
   change (e.g. `sandbox.mode = off` for harnesses with their own sandbox) before release.
3. On a Mac with real logins: run one Claude and one Codex turn through the desktop app with
   `sandbox.mode = auto`, check `tandemd doctor` shows `sandbox: sandbox-exec`, and that
   `cat ~/.tandem/state/tandem.db` from a Bash tool call is refused.

**macOS limitation: Claude logins in the Keychain are not isolated.** Claude Code keeps OAuth
credentials in the login Keychain (one generic-password item per config dir), not in
`.credentials.json`, and reads them over Mach IPC to `securityd`, which the profile must leave
open for the session's own login. Seatbelt cannot allow one Keychain item and deny another, so
on macOS any sandboxed harness (another Claude account, a Codex session, a tool command) can
read every Claude account's token with `security find-generic-password -s 'Claude
Code-credentials…' -w`. The `.credentials.json` denial only covers Linux and file-based logins.
`macos_sandbox_check.sh --run` prints a `NOTE` when the Keychain item is readable inside the
profile. Closing it needs the daemon to hold Claude tokens itself and hand them on descriptors
(as for headless tokens), which Claude Code's subscription login does not support today.

## Open problems

- **Escapes the deny-list does not cover.** Path sockets other than the session ones above
  (an ssh `ControlMaster` socket at a configured path, a user's own daemon socket elsewhere),
  `PATH` hijacks (a harness can still write `~/.local/bin`, `~/.cargo/bin`, a project's
  `node_modules/.bin`), and git config inside the worktree that the daemon's own git commands
  read (`core.fsmonitor` in `.git/config`) can each still turn a write into a command the owner
  runs later. Closing them needs an allow-list for writes in `$HOME` and running the daemon's
  git with `core.fsmonitor`/hooks disabled; not done. Under bubblewrap, abstract sockets
  (`unix:abstract=` session buses) stay reachable (host network namespace); the connect guard
  covers them under landlock only. Missing startup files directly in `$HOME` can be created
  under bubblewrap (landlock cannot create anything there).
- The connect guard costs a round trip per `connect(2)` (tens of microseconds), servers see the
  guard's pid in `SO_PEERCRED`, and a program in the harness tree that wants its own seccomp
  listener gets `EBUSY`.
- Landlock mode: Claude Code account 0 rewriting `~/.claude.json` with a temp file + rename in
  `$HOME` would fail; not verifiable here without a real Claude login. bubblewrap does not have
  the problem.
- ACP terminal pid lookup (for the registry) is Linux-only; on macOS the terminal is sandboxed
  but not registered.
- Prompt attachments are shared by content hash in one directory, readable (and, under
  landlock and bubblewrap, listable) by every session. Per-thread attachment directories need
  an actor change (the sandbox is fixed at launch, attachments arrive per turn); landlock cannot
  make a directory unlistable beneath a listable `$HOME`.
- macOS Keychain (above).
