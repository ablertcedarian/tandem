//! `tandemd serve`: take the single-instance lock, open the store, and serve the unix socket
//! (plus the dev-only loopback WebSocket when asked) until SIGINT/SIGTERM.

use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use anyhow::Context;
use futures::future::BoxFuture;
use serde::{Deserialize, Serialize};
use tandem_proto::{AccountInfo, HarnessKind, HarnessRef, Principal, PrincipalId, PrincipalKind};
use tandem_store::{ChunkPolicy, PrincipalRow, ProjectionOp, Store, StoreOptions};
use tandem_wire::{DevWsListener, Transport, UnixListener};

use crate::accounts::{AccountsConfig, AccountsSlot};
use crate::actor::task::ActorConfig;
use crate::daemon::{Daemon, DaemonConfig};
use crate::harness::acp::{AcpConfig, AcpHarness, AgentSpec};
use crate::harness::claude::{ClaudeConfig, ClaudeHarness, Launcher};
use crate::harness::codex::{CodexConfig, CodexHarness};
use crate::harness::gemini::{GeminiConfig, GeminiHarness};
use crate::harness::replay::{ReplayHarness, ReplayOptions, Speed};
use crate::harness::{Caps, Harness, HarnessError, SessionHandle, SessionSpec};
use crate::pty::{PtyManager, PtyService};
use crate::transport::{TandemPaths, acquire_instance_lock};

#[derive(Debug, Clone)]
pub struct ServeOptions {
    /// Serve the dev WebSocket on this loopback port (0 picks one).
    pub dev_ws: Option<u16>,
    /// Bearer token for the dev WebSocket; random when absent.
    pub dev_ws_token: Option<String>,
    /// Fixed direct listener address (overrides `network.direct.*`; `--dev-ws` implies
    /// `127.0.0.1:0`).
    pub direct: Option<std::net::SocketAddr>,
    /// Ignore `--dev-ws`'s implied loopback direct listener; the settings decide.
    pub direct_from_settings: bool,
    /// Replay fixtures registered as harnesses (`acp` agent `replay:<file stem>`).
    pub fixtures: Vec<PathBuf>,
    pub replay_speed: Speed,
    /// Register the UI bench agent (`harness::bench`).
    pub bench_harness: bool,
    pub actor: ActorConfig,
    pub drivers: DriverOptions,
}

impl Default for ServeOptions {
    fn default() -> Self {
        Self {
            dev_ws: None,
            dev_ws_token: None,
            direct: None,
            direct_from_settings: false,
            fixtures: Vec::new(),
            replay_speed: Speed::REALTIME,
            bench_harness: false,
            actor: ActorConfig::default(),
            drivers: DriverOptions::default(),
        }
    }
}

/// The real harness drivers `serve` registers next to any replay fixtures (SPEC §5).
#[derive(Debug, Clone)]
pub struct DriverOptions {
    /// Register Claude, Codex and the configured ACP agents.
    pub enabled: bool,
    /// `tandem-shim` binary; `None` looks next to the running executable. Without one the
    /// harnesses run as direct children and die with the daemon.
    pub shim: Option<PathBuf>,
    /// ACP agents to register (M3 settings will fill this; empty by default).
    pub acp_agents: Vec<AgentSpec>,
    /// The `claude`/`codex` binaries; `None` uses the accounts config (`TANDEM_CLAUDE_BIN`,
    /// `TANDEM_CODEX_BIN`, else `PATH`), so drivers, sign-in and status checks run one CLI.
    pub claude_bin: Option<PathBuf>,
    pub codex_bin: Option<PathBuf>,
    /// Antigravity's `agy` for the Gemini harness; `None` uses the accounts config
    /// (`TANDEM_AGY_BIN`, else `PATH`).
    pub gemini_bin: Option<PathBuf>,
    /// Run shims in their own `systemd-run --user --scope` (SPEC §4.4); `None` detects a
    /// running systemd user manager.
    pub systemd_scope: Option<bool>,
}

impl Default for DriverOptions {
    fn default() -> Self {
        Self {
            enabled: true,
            shim: None,
            acp_agents: Vec::new(),
            claude_bin: None,
            codex_bin: None,
            gemini_bin: None,
            systemd_scope: None,
        }
    }
}

/// Whether shims can get their own systemd user scope: Linux, `systemd-run` on `PATH`, and a
/// user manager listening at `$XDG_RUNTIME_DIR/systemd/private` (review B12).
pub fn systemd_user_available() -> bool {
    systemd_user_available_in(
        std::env::var_os("XDG_RUNTIME_DIR").map(PathBuf::from),
        std::env::var_os("PATH"),
    )
}

fn systemd_user_available_in(
    runtime_dir: Option<PathBuf>,
    path: Option<std::ffi::OsString>,
) -> bool {
    if !cfg!(target_os = "linux") {
        return false;
    }
    let manager = runtime_dir.is_some_and(|d| {
        use std::os::unix::fs::FileTypeExt;
        std::fs::metadata(d.join("systemd/private")).is_ok_and(|m| m.file_type().is_socket())
    });
    let tool = path
        .is_some_and(|p| std::env::split_paths(&p).any(|dir| dir.join("systemd-run").is_file()));
    manager && tool
}

/// On Linux, where the desktop app uploads `tandemd` alone, the daemon is its own shim
/// (`tandemd --socket … -- program`, see `tandem_shim::cli`), so agents outlive a daemon
/// restart or upgrade and re-attach. The shim keeps the file it started from: replacing
/// `tandemd` with a rename leaves running shims alone.
fn self_shim(exe: &std::path::Path) -> Option<PathBuf> {
    (cfg!(target_os = "linux") && exe.is_file()).then(|| exe.to_path_buf())
}

/// The real drivers for `paths`, plus the Codex driver to pre-warm. `accounts` resolves every
/// account's home and env once the daemon's account manager exists (review A1).
pub fn drivers(
    paths: &TandemPaths,
    opts: &DriverOptions,
    pty: Arc<dyn PtyService>,
    accounts: &AccountsSlot,
) -> (Vec<Arc<dyn Harness>>, Option<Arc<CodexHarness>>) {
    if !opts.enabled {
        return (Vec::new(), None);
    }
    let shim = opts.shim.clone().or_else(|| {
        let exe = std::env::current_exe().ok()?;
        Some(exe.with_file_name("tandem-shim"))
            .filter(|p| p.is_file())
            .or_else(|| self_shim(&exe))
    });
    let launcher = match shim {
        Some(binary) => Launcher::Shim {
            binary,
            systemd_scope: opts.systemd_scope.unwrap_or_else(systemd_user_available),
            orphan_timeout: Duration::from_secs(30 * 60),
        },
        None => {
            tracing::warn!(
                "tandem-shim not found next to tandemd; harnesses will not survive a daemon restart"
            );
            Launcher::Direct
        }
    };
    let run = paths.run_dir();
    let bins = AccountsConfig::from_env();
    // SPEC §10.6: every harness launch goes through one sandboxer (settings `sandbox.*`).
    let sandbox = Some(crate::sandbox::Sandboxer::for_home(paths, &bins));
    let mut claude = ClaudeConfig::new(run.join("claude"));
    claude.sandbox = sandbox.clone();
    claude.launcher = launcher.clone();
    claude.binary = opts.claude_bin.clone().unwrap_or(bins.claude_bin);
    claude.accounts = accounts.resolver();
    let mut codex = CodexConfig::new(run.join("codex"));
    codex.launcher = launcher.clone();
    codex.binary = opts.codex_bin.clone().unwrap_or(bins.codex_bin);
    codex.accounts = accounts.resolver();
    codex.sandbox = sandbox.clone();
    let codex = Arc::new(CodexHarness::new(codex));
    // Gateway servers reach ACP agents without HTTP MCP through `tandemd mcp-bridge`.
    let mcp_bridge = std::env::current_exe().ok();
    let mut gemini = GeminiConfig::new(
        opts.gemini_bin.clone().unwrap_or(bins.gemini_bin),
        pty.clone(),
        run.join("gemini"),
    );
    gemini.acp.launcher = launcher.clone();
    gemini.acp.sandbox = sandbox.clone();
    gemini.acp.session.mcp_bridge = mcp_bridge.clone();
    gemini.accounts = accounts.resolver();
    gemini.probe_timeout = bins.status_timeout;
    let mut out: Vec<Arc<dyn Harness>> = vec![
        Arc::new(ClaudeHarness::new(claude)),
        codex.clone(),
        Arc::new(GeminiHarness::new(gemini)),
    ];
    for agent in &opts.acp_agents {
        let mut c = AcpConfig::new(agent.clone(), pty.clone());
        c.launcher = launcher.clone();
        c.run_dir = run.join("acp");
        c.sandbox = sandbox.clone();
        c.session.mcp_bridge = mcp_bridge.clone();
        out.push(Arc::new(AcpHarness::new(c)));
    }
    (out, Some(codex))
}

/// SPEC §5: every Codex account's app-server starts with the daemon (one per account), so the
/// first thread on any account skips the process start, `initialize` and discovery. A server
/// that outlived the previous daemon under its shim is re-attached here rather than left
/// running unsupervised.
pub async fn prewarm_codex(accounts: Arc<crate::accounts::Accounts>, codex: Arc<CodexHarness>) {
    let infos = match accounts.infos().await {
        Ok(i) => i,
        Err(e) => {
            tracing::warn!(error = %e.message, "codex pre-warm: listing accounts failed");
            return;
        }
    };
    let codex_ref = codex.harness();
    let infos: Vec<AccountInfo> = infos
        .into_iter()
        .filter(|a| a.harness == codex_ref)
        .collect();
    let warm = infos.iter().map(|account| {
        let codex = codex.clone();
        async move {
            if let Err(e) = codex.prewarm(account).await {
                tracing::info!(account = %account.account_id, error = %e, "codex pre-warm skipped");
            }
        }
    });
    futures::future::join_all(warm).await;
    // Shim sockets of servers no current account login matches (a removed account, a changed
    // home) belong to a previous daemon: retire them rather than leave them running.
    codex.retire_stale_shims(&infos).await;
}

/// What `run/dev-ws.json` holds, so local tools can find the dev WebSocket.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DevWsInfo {
    pub url: String,
    pub token: String,
}

/// Persistent identity of this daemon and its owner.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Identity {
    /// Derived from the daemon's Ed25519 key (`tandem_proto::relay::daemon_id_for`, M5 §2);
    /// files written before M5 held a random id, which [`Identity::load_or_create`] migrates.
    pub daemon_id: String,
    pub owner_principal: PrincipalId,
    /// The random pre-M5 id, kept only so local caches keyed by it can be recognized; nothing
    /// remote was ever paired to it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub legacy_daemon_id: Option<String>,
}

impl Identity {
    /// Loads `state/identity.json`, creating it if missing, and makes its `daemon_id` the one
    /// derived from the key files (`daemon_id`), rewriting the file once when it differs.
    pub fn load_or_create(paths: &TandemPaths, daemon_id: &str) -> anyhow::Result<Self> {
        let path = paths.root.join("state").join("identity.json");
        let id = match std::fs::read_to_string(&path) {
            Ok(text) => {
                let mut id = serde_json::from_str::<Self>(&text)
                    .with_context(|| path.display().to_string())?;
                if id.daemon_id == daemon_id {
                    return Ok(id);
                }
                let old = std::mem::replace(&mut id.daemon_id, daemon_id.to_owned());
                id.legacy_daemon_id.get_or_insert(old);
                id
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Self {
                daemon_id: daemon_id.to_owned(),
                owner_principal: PrincipalId::new(),
                legacy_daemon_id: None,
            },
            Err(e) => return Err(e).with_context(|| path.display().to_string()),
        };
        if let Some(dir) = path.parent() {
            std::fs::create_dir_all(dir)?;
        }
        write_private(&path, serde_json::to_string_pretty(&id)?.as_bytes())?;
        Ok(id)
    }
}

/// Writes a file only the owner can read (0600), replacing it atomically.
pub fn write_private(path: &Path, data: &[u8]) -> std::io::Result<()> {
    use std::io::Write;
    use std::os::unix::fs::OpenOptionsExt;
    let tmp = path.with_extension("tmp");
    let mut f = std::fs::OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(true)
        .mode(0o600)
        .open(&tmp)?;
    f.write_all(data)?;
    f.sync_all()?;
    std::fs::rename(&tmp, path)
}

/// 32 bytes from the OS RNG, hex-encoded.
pub fn random_token() -> std::io::Result<String> {
    use std::io::Read;
    let mut b = [0u8; 32];
    std::fs::File::open("/dev/urandom")?.read_exact(&mut b)?;
    Ok(tandem_store::hex(&b))
}

/// A harness registered under another name (fixtures all replay through one driver type).
struct Named {
    name: HarnessRef,
    inner: Arc<dyn Harness>,
}

impl Harness for Named {
    fn harness(&self) -> HarnessRef {
        self.name.clone()
    }

    fn capabilities(&self, account: &AccountInfo) -> Caps {
        self.inner.capabilities(account)
    }

    fn open(&self, spec: SessionSpec) -> BoxFuture<'_, Result<SessionHandle, HarnessError>> {
        self.inner.open(spec)
    }

    fn models(
        &self,
        account: &AccountInfo,
    ) -> BoxFuture<'_, Result<Vec<tandem_proto::ModelInfo>, HarnessError>> {
        self.inner.models(account)
    }
}

/// The selection name of a fixture's replay harness.
pub fn replay_ref(fixture: &Path) -> HarnessRef {
    let stem = fixture
        .file_stem()
        .map(|s| s.to_string_lossy().into_owned())
        .unwrap_or_default();
    HarnessRef {
        kind: HarnessKind::Acp,
        agent: Some(format!("replay:{stem}")),
    }
}

/// Wraps `harness` so it registers as [`replay_ref`] of `fixture`.
pub fn named_replay(fixture: &Path, harness: ReplayHarness) -> Arc<dyn Harness> {
    Arc::new(Named {
        name: replay_ref(fixture),
        inner: Arc::new(harness),
    })
}

pub fn replay_harnesses(
    fixtures: &[PathBuf],
    speed: Speed,
) -> anyhow::Result<Vec<Arc<dyn Harness>>> {
    fixtures
        .iter()
        .map(|path| {
            let h = ReplayHarness::from_file(path, ReplayOptions { speed, probe: None })
                .with_context(|| path.display().to_string())?;
            Ok(named_replay(path, h))
        })
        .collect()
}

/// Builds the daemon for `paths` (identity, owner, store); the caller holds the lock.
pub fn open_daemon(
    paths: &TandemPaths,
    harnesses: Vec<Arc<dyn Harness>>,
    actor: ActorConfig,
) -> anyhow::Result<Daemon> {
    open_daemon_with(paths, harnesses, actor, AccountsConfig::from_env())
}

/// [`open_daemon`] with explicit account locations (tests use a throwaway tree).
pub fn open_daemon_with(
    paths: &TandemPaths,
    harnesses: Vec<Arc<dyn Harness>>,
    actor: ActorConfig,
    accounts: AccountsConfig,
) -> anyhow::Result<Daemon> {
    open_daemon_on(paths, harnesses, actor, accounts, PtyManager::default())
}

/// [`open_daemon_with`] on given daemon terminals (`serve` shares them with the ACP drivers,
/// whose `terminal/*` commands run there).
pub fn open_daemon_on(
    paths: &TandemPaths,
    harnesses: Vec<Arc<dyn Harness>>,
    mut actor: ActorConfig,
    accounts: AccountsConfig,
    terminals: PtyManager,
) -> anyhow::Result<Daemon> {
    if actor.git.worktrees_dir == crate::git::GitConfig::default().worktrees_dir {
        actor.git.worktrees_dir = paths.root.join("worktrees");
    }
    actor.attachments_dir = paths.root.join("state").join("attachments");
    // Threads without a project start in the owner's home directory (where their repos and
    // dotfiles are), not in a temp dir the agent can do nothing useful in.
    if actor.scratch_cwd == std::env::temp_dir()
        && let Some(home) = std::env::var_os("HOME").map(std::path::PathBuf::from)
        && home.is_dir()
    {
        actor.scratch_cwd = home;
    }
    let store = Store::open(paths.db(), StoreOptions::default())
        .with_context(|| format!("opening {}", paths.db().display()))?;
    let owner_uid = paths.ensure_dirs()?;
    let keys = Arc::new(crate::relay::FileIdentity::load_or_create(
        &paths.root.join(crate::relay::KEYS_DIR),
    )?);
    let identity =
        Identity::load_or_create(paths, crate::relay::DaemonIdentity::daemon_id(&*keys))?;
    let owner = Principal {
        id: identity.owner_principal,
        kind: PrincipalKind::Owner,
        name: std::env::var("USER").unwrap_or_else(|_| "owner".into()),
    };
    // Queued when called; the single writer applies it before any later commit, so nothing
    // needs to wait for the reply.
    drop(store.commit(tandem_store::CommitBatch {
        projection_ops: vec![ProjectionOp::UpsertPrincipal(PrincipalRow {
            principal: owner.clone(),
            noise_static: None,
            enrolled_ms: 0,
            revoked_ms: None,
        })],
        ..Default::default()
    }));
    let daemon = Daemon::with_terminals_and_accounts(
        store,
        harnesses,
        terminals,
        accounts,
        DaemonConfig {
            daemon_id: identity.daemon_id,
            owner,
            owner_uid,
            actor,
        },
    );
    daemon.set_identity(keys);
    daemon.set_trust(Arc::new(crate::trust::Trust::open(
        daemon.store().clone(),
        daemon.identity(),
        daemon.config().owner.clone(),
    )?));
    Ok(daemon)
}

pub async fn serve(paths: &TandemPaths, opts: ServeOptions) -> anyhow::Result<()> {
    paths.ensure_dirs()?;
    // Another daemon already serves this home (e.g. one an ssh attach started): that is not a
    // failure, so exit 0. launchd's KeepAlive{SuccessfulExit=false} then does not relaunch
    // the LaunchAgent every ThrottleInterval (apps/desktop/src-tauri/launchd).
    let _lock = match acquire_instance_lock(&paths.lock()) {
        Ok(l) => l,
        Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
            tracing::info!(home = %paths.root.display(), "another tandemd already serves this home; exiting");
            return Ok(());
        }
        Err(e) => {
            return Err(e).with_context(|| format!("locking {}", paths.lock().display()));
        }
    };
    // Harness CLIs are found on the user's login-shell PATH, not on the one ssh or launchd
    // handed us (user_path). Replay-only daemons (UI tests) stay hermetic.
    if opts.drivers.enabled {
        tokio::task::spawn_blocking(crate::user_path::init).await?;
    }
    let mut harnesses = replay_harnesses(&opts.fixtures, opts.replay_speed)?;
    if opts.bench_harness {
        harnesses.push(Arc::new(crate::harness::bench::BenchHarness));
    }
    // One set of daemon terminals: `pty.*` viewers and ACP agents' `terminal/*` commands share
    // it, so a viewer can attach to the PTY an agent's command runs in.
    let terminals = PtyManager::default();
    let slot = AccountsSlot::default();
    let (real, codex) = drivers(paths, &opts.drivers, Arc::new(terminals.clone()), &slot);
    harnesses.extend(real);
    let mut actor = opts.actor.clone();
    if opts.drivers.enabled && actor.titles_cwd.is_none() {
        // One fixed directory for every title session (harness::title).
        actor.titles_cwd = Some(paths.root.join("state").join("titles"));
    }
    let daemon = open_daemon_on(
        paths,
        harnesses,
        actor,
        AccountsConfig::from_env(),
        terminals,
    )?;
    crate::sandbox::attach(&daemon, paths);
    slot.set(daemon.accounts());
    daemon.set_home(paths.clone());
    if let Some(codex) = codex {
        tokio::spawn(prewarm_codex(daemon.accounts().clone(), codex));
    }
    // SPEC §4.4 Startup: re-attach live shims (and retire the ones nothing records).
    let run = paths.run_dir();
    // SPEC §10.6: every shim still running (Codex app-servers included, which have no
    // `shim_sessions` row) is a harness tree before the listener accepts anyone.
    let live = crate::sandbox::register_live_shims(&[
        run.join("claude/shims"),
        run.join("acp/shims"),
        run.join("gemini/shims"),
        run.join("codex/shims"),
    ])
    .await;
    if live > 0 {
        tracing::info!(shims = live, "registered running shims as harness trees");
    }
    let woken = daemon
        .reattach_shims(&[
            run.join("claude/shims"),
            run.join("acp/shims"),
            run.join("gemini/shims"),
        ])
        .await;
    if !woken.is_empty() {
        tracing::info!(threads = woken.len(), "re-attaching shim-held sessions");
    }

    match daemon.start_mcp().await {
        Ok(addr) => tracing::info!(%addr, "MCP gateway ready"),
        Err(e) => {
            tracing::warn!(error = %e, "MCP gateway did not start; sessions get no MCP servers")
        }
    }
    // SPEC §11.2: a sleep inhibitor while turns run (`power.keep_awake`: systemd-inhibit on
    // Linux, caffeinate on macOS; the Mac app also holds an IOPMAssertion for its local daemon).
    daemon.start_keep_awake(crate::power::InhibitCommand::system());
    // PR auto-fix watchers that were on before the restart.
    crate::pr::resume(&daemon, &paths.root);
    // SPEC §4.4: resume runs a restart interrupted when `runs.auto_resume` is on.
    let d = daemon.clone();
    tokio::spawn(async move {
        let resumed = d.auto_resume_interrupted().await;
        if !resumed.is_empty() {
            tracing::info!(threads = resumed.len(), "auto-resumed interrupted runs");
        }
    });
    let listener = UnixListener::bind(paths.socket())?;
    std::fs::set_permissions(listener.path(), std::fs::Permissions::from_mode(0o600))?;
    tracing::info!(socket = %listener.path().display(), "tandemd listening");
    let d = daemon.clone();
    tokio::spawn(async move {
        loop {
            match listener.accept().await {
                Ok(t) => {
                    let peer = t.peer().clone();
                    let d = d.clone();
                    tokio::spawn(async move { d.serve(t, peer).await });
                }
                Err(e) => {
                    tracing::warn!(error = %e, "accept failed");
                    tokio::time::sleep(Duration::from_millis(50)).await;
                }
            }
        }
    });

    // M5 relay track: the outbound relay link (idle until `relay.enabled` and `relay.url`).
    crate::relay::start(&daemon);
    // Direct connections (M5 §15): idle until `network.direct.enabled`, unless `--direct`
    // (or `--dev-ws`, on loopback) fixes the address.
    let direct_override = opts
        .direct
        .or_else(|| {
            opts.dev_ws
                .filter(|_| !opts.direct_from_settings)
                .map(|_| ([127, 0, 0, 1], 0).into())
        })
        .map(|addr: std::net::SocketAddr| crate::direct::DirectConfig {
            enabled: true,
            bind: vec![crate::direct::BindItem::Addr(addr.ip())],
            port: addr.port(),
            tls: None,
        });
    crate::direct::start(&daemon, direct_override);

    if let Some(port) = opts.dev_ws {
        let token = match opts.dev_ws_token.clone() {
            Some(t) => t,
            None => random_token()?,
        };
        let ws = DevWsListener::bind(([127, 0, 0, 1], port).into(), token.clone()).await?;
        let info = DevWsInfo {
            url: format!("ws://{}", ws.addr),
            token,
        };
        write_private(
            &paths.run_dir().join("dev-ws.json"),
            serde_json::to_string(&info)?.as_bytes(),
        )?;
        eprintln!(
            "tandemd: dev websocket on {} (token in {})",
            info.url,
            paths.run_dir().join("dev-ws.json").display()
        );
        let d = daemon.clone();
        tokio::spawn(async move {
            loop {
                match ws.accept().await {
                    Ok(t) => {
                        let peer = t.peer().clone();
                        let d = d.clone();
                        tokio::spawn(async move { d.serve(t, peer).await });
                    }
                    Err(e) => {
                        tracing::warn!(error = %e, "dev websocket accept failed");
                        tokio::time::sleep(Duration::from_millis(50)).await;
                    }
                }
            }
        });
    }

    let d = daemon.clone();
    tokio::spawn(async move {
        let mut hourly = tokio::time::interval(Duration::from_secs(3600));
        loop {
            hourly.tick().await;
            if let Err(e) = d.prune_receipts().await {
                tracing::warn!(error = %e, "pruning receipts failed");
            }
        }
    });

    let mut term = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())?;
    tokio::select! {
        _ = tokio::signal::ctrl_c() => {}
        _ = term.recv() => {}
    }
    tracing::info!("shutting down");
    // Shim-held CLIs stay running for the next daemon (SPEC §4.4): drivers whose handles go
    // away now detach instead of closing them.
    crate::harness::DAEMON_EXITING.store(true, std::sync::atomic::Ordering::SeqCst);
    daemon.shutdown();
    tokio::time::sleep(Duration::from_millis(200)).await;
    let _ = std::fs::remove_file(paths.socket());
    let _ = std::fs::remove_file(paths.run_dir().join("dev-ws.json"));
    Ok(())
}

/// Chunk policy from `serve` flags: unset fields keep the defaults.
pub fn chunk_policy(min_bytes: Option<usize>, interval_ms: Option<u64>) -> ChunkPolicy {
    let d = ChunkPolicy::default();
    ChunkPolicy {
        min_bytes: min_bytes.unwrap_or(d.min_bytes),
        min_interval: interval_ms.map_or(d.min_interval, Duration::from_millis),
        ..d
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn identity_takes_the_key_derived_id_and_keeps_the_old_one() {
        let dir = tempfile::tempdir().unwrap();
        let paths = TandemPaths::new(dir.path().to_path_buf());
        let file = dir.path().join("state").join("identity.json");
        std::fs::create_dir_all(file.parent().unwrap()).unwrap();
        let owner = PrincipalId::new();
        std::fs::write(
            &file,
            serde_json::json!({"daemon_id": "OLDRANDOM", "owner_principal": owner}).to_string(),
        )
        .unwrap();
        let id = Identity::load_or_create(&paths, "NEWKEYID").unwrap();
        assert_eq!(id.daemon_id, "NEWKEYID");
        assert_eq!(id.owner_principal, owner);
        assert_eq!(id.legacy_daemon_id.as_deref(), Some("OLDRANDOM"));
        let again = Identity::load_or_create(&paths, "NEWKEYID").unwrap();
        assert_eq!(again.legacy_daemon_id.as_deref(), Some("OLDRANDOM"));
        assert_eq!(again.owner_principal, owner);
        let fresh_dir = tempfile::tempdir().unwrap();
        let fresh =
            Identity::load_or_create(&TandemPaths::new(fresh_dir.path().to_path_buf()), "K")
                .unwrap();
        assert_eq!(
            (fresh.daemon_id.as_str(), fresh.legacy_daemon_id),
            ("K", None)
        );
    }

    #[test]
    fn drivers_register_claude_codex_gemini_and_configured_acp_agents() {
        let dir = tempfile::tempdir().unwrap();
        let paths = TandemPaths::new(dir.path().to_path_buf());
        let opts = DriverOptions {
            enabled: true,
            shim: Some(dir.path().join("tandem-shim")),
            systemd_scope: Some(false),
            claude_bin: None,
            codex_bin: None,
            gemini_bin: None,
            acp_agents: vec![AgentSpec {
                id: "gemini".into(),
                command: "gemini".into(),
                args: vec!["--experimental-acp".into()],
                env: vec![],
            }],
        };
        let pty: Arc<dyn PtyService> = Arc::new(crate::pty::NoPty);
        let slot = AccountsSlot::default();
        let (hs, codex) = drivers(&paths, &opts, pty.clone(), &slot);
        let refs: Vec<HarnessRef> = hs.iter().map(|h| h.harness()).collect();
        assert_eq!(
            refs,
            vec![
                HarnessRef {
                    kind: HarnessKind::Claude,
                    agent: None
                },
                HarnessRef {
                    kind: HarnessKind::Codex,
                    agent: None
                },
                HarnessRef {
                    kind: HarnessKind::Gemini,
                    agent: None
                },
                HarnessRef {
                    kind: HarnessKind::Acp,
                    agent: Some("gemini".into())
                },
            ]
        );
        let codex = codex.unwrap();
        assert!(matches!(codex.config().launcher, Launcher::Shim { .. }));
        let (hs, codex) = drivers(
            &paths,
            &DriverOptions {
                enabled: false,
                ..opts
            },
            pty,
            &slot,
        );
        assert!(hs.is_empty() && codex.is_none());
    }

    #[test]
    fn systemd_scope_needs_a_user_manager_and_systemd_run() {
        let dir = tempfile::tempdir().unwrap();
        let rt = dir.path().join("rt");
        std::fs::create_dir_all(rt.join("systemd")).unwrap();
        let bin = dir.path().join("bin");
        std::fs::create_dir_all(&bin).unwrap();
        let path = Some(bin.clone().into_os_string());
        assert!(!systemd_user_available_in(Some(rt.clone()), path.clone()));
        let _l = std::os::unix::net::UnixListener::bind(rt.join("systemd/private")).unwrap();
        assert!(
            !systemd_user_available_in(Some(rt.clone()), path.clone()),
            "no systemd-run"
        );
        std::fs::write(bin.join("systemd-run"), "").unwrap();
        assert_eq!(
            systemd_user_available_in(Some(rt.clone()), path.clone()),
            cfg!(target_os = "linux")
        );
        assert!(!systemd_user_available_in(None, path));
    }

    /// The drivers resolve accounts through the daemon's manager, never by guessing account 0.
    #[tokio::test]
    async fn driver_resolvers_fail_until_the_account_manager_exists() {
        let slot = AccountsSlot::default();
        let resolve = slot.resolver();
        let account = crate::actor::task::default_account(&HarnessRef {
            kind: HarnessKind::Codex,
            agent: None,
        });
        assert!(matches!(
            resolve(&account).await,
            Err(HarnessError::Unavailable(_))
        ));
    }
}

#[cfg(test)]
mod lock_tests {
    use super::*;

    #[tokio::test]
    async fn a_second_serve_exits_cleanly_while_another_holds_the_lock() {
        let dir = tempfile::tempdir().unwrap();
        let paths = TandemPaths::new(dir.path().join("t"));
        paths.ensure_dirs().unwrap();
        let _held = acquire_instance_lock(&paths.lock()).unwrap();
        let r = tokio::time::timeout(
            std::time::Duration::from_secs(5),
            serve(&paths, ServeOptions::default()),
        )
        .await
        .expect("returns at once");
        assert!(r.is_ok(), "{r:?}");
    }
}
