//! Codex driver (SPEC §5, R3 §1-§2, §4.2): one long-lived, pre-warmed `codex app-server` per
//! account, shared by every thread on that account; types from `codex-proto` (generated from the
//! CLI's own schema, decoded tolerantly).
//!
//! - [`spawn`]: argv, allowlisted env, mode → approval/sandbox mapping, per-thread MCP config.
//! - [`server`]: the per-account app-server: initialize, version gate, routing by thread id.
//! - [`session`]: one thread's event loop (turns, deltas, approvals, steering, interrupt).
//! - [`inbox`]: the reader → session queue that coalesces deltas instead of blocking.
//! - [`usage`]: rate-limit snapshots, token usage, usage-limit classification.
//! - [`fixture`]: recording real app-server sessions and replaying them offline.
//!
//! Quirk table (SPEC §5, audited): `CODEX_HOME` for shadow homes (absolute, no `~`);
//! `-c thread_unload_delay_secs=0`; inherited `CODEX_*`/`OPENAI_*` stripped; full access is a
//! granular policy, never `never`; MCP server names normalized to `[a-z0-9_-]`.

pub mod fixture;
pub mod inbox;
pub mod rollback;
pub mod server;
pub mod session;
pub mod spawn;
pub mod usage;

use std::collections::HashMap;
use std::io;
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::sync::Arc;
use std::task::{Context, Poll};
use std::time::{Duration, SystemTime};

use codex_proto::Version;
use futures::future::BoxFuture;
use jsonl_rpc::{ChildIo, ChildSpec, Signal};
use serde_json::Value;
use tandem_proto::{
    AccountId, AccountInfo, AuthState, HarnessKind, HarnessRef, ModelInfo, RuntimeMode,
};
use tokio::io::{AsyncRead, AsyncWrite, ReadBuf};

use super::claude::Launcher;
use super::claude::session::Tap;
use super::{
    AccountEnv, AccountHome, AuthStatus, Caps, Harness, HarnessError, RollbackPlan, SessionHandle,
    SessionSpec,
};
pub use server::{AppServer, ServerOptions};
pub use session::{SessionInit, SessionOptions};

/// Starts the app-server process for a launch plan (tests and replays substitute a fake).
pub type IoFactory = Arc<dyn Fn(&ChildSpec) -> io::Result<ChildIo> + Send + Sync>;

pub use super::AccountResolver;

#[derive(Clone)]
pub struct CodexConfig {
    pub binary: PathBuf,
    /// 0700 directory for shim sockets and logs.
    pub run_dir: PathBuf,
    pub launcher: Launcher,
    pub server: ServerOptions,
    pub session: SessionOptions,
    /// Extra `codex app-server` arguments (never secrets).
    pub extra_args: Vec<String>,
    /// Maps an account to its home and quirk env (M2 owns accounts).
    pub accounts: AccountResolver,
    pub io_factory: Option<IoFactory>,
    /// The OS sandbox app-servers launch in (SPEC §10.6); `None` launches unsandboxed.
    pub sandbox: crate::sandbox::SandboxHook,
    /// Sees every line in both directions (fixture recording).
    pub tap: Option<Arc<dyn Tap>>,
}

impl std::fmt::Debug for CodexConfig {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("CodexConfig")
            .field("binary", &self.binary)
            .field("run_dir", &self.run_dir)
            .field("launcher", &self.launcher)
            .finish_non_exhaustive()
    }
}

impl CodexConfig {
    pub fn new(run_dir: impl Into<PathBuf>) -> Self {
        Self {
            binary: "codex".into(),
            run_dir: run_dir.into(),
            launcher: Launcher::Direct,
            server: ServerOptions::default(),
            session: SessionOptions::default(),
            extra_args: Vec::new(),
            accounts: super::default_resolver(),
            io_factory: None,
            tap: None,
            sandbox: None,
        }
    }
}

/// Codex's capabilities. Rollback is `thread/revert` by the turn ids tandem records per
/// checkpoint, checked against `thread/turns/list` before any file changes ([`rollback`]); a
/// user-facing thread fork (`thread/fork`) is not driven yet. Model and effort changes apply
/// from the next turn.
pub fn codex_caps() -> Caps {
    Caps {
        fork: false,
        // `thread/revert` (git.revert, SPEC §8).
        rollback: true,
        steer: true,
        plan_mode: true,
        images: true,
        mcp_http: true,
        native_cross_account_resume: false,
        set_model_mid_session: true,
        effort: true,
        stop_task: false,
        rollback_by_fork: false,
        modes: RuntimeMode::ALL.to_vec(),
    }
}

struct Running {
    server: Arc<AppServer>,
    binary_mtime: Option<SystemTime>,
}

/// What an app-server is shared by: the account *and* the home and environment it was started
/// with. Keying by account id alone let a server started on the wrong login (a resolver that
/// fell back to the default home) serve that account's sessions later (review A1).
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct ServerKey {
    pub account: AccountId,
    pub home: AccountHome,
    pub env: Vec<(String, String)>,
}

impl ServerKey {
    pub fn of(account: &AccountEnv) -> Self {
        Self {
            account: account.account_id,
            home: account.home.clone(),
            env: account.env.clone(),
        }
    }

    /// Stable across daemon restarts (FNV-1a over home and env), so a shim-held server is
    /// found again by its socket name only when the login it runs on is the same.
    pub fn digest(&self) -> u32 {
        let mut h: u32 = 0x811c_9dc5;
        let mut feed = |bytes: &[u8]| {
            for b in bytes.iter().chain(&[0u8]) {
                h ^= u32::from(*b);
                h = h.wrapping_mul(0x0100_0193);
            }
        };
        match &self.home {
            AccountHome::Default => feed(b"default"),
            AccountHome::Shadow(p) => feed(p.as_os_str().as_encoded_bytes()),
        }
        for (k, v) in &self.env {
            feed(k.as_bytes());
            feed(v.as_bytes());
        }
        h
    }

    /// The shim socket of this server under `dir`.
    pub fn socket(&self, dir: &Path) -> PathBuf {
        dir.join(format!("codex-{}-{:08x}.sock", self.account, self.digest()))
    }
}

/// The binary's mtime when checked, and the checked version (or why it is unusable).
type CheckedVersion = (Option<SystemTime>, Result<Version, String>);

pub struct CodexHarness {
    config: CodexConfig,
    servers: tokio::sync::Mutex<HashMap<ServerKey, Running>>,
    /// Re-read when the binary changes (an upgrade), like Claude's.
    version: tokio::sync::Mutex<Option<CheckedVersion>>,
    /// Accounts whose app-server runs without the OS sandbox the settings asked for: every
    /// session on it shows this warning (SPEC §10.6).
    sandbox_warnings: parking_lot::Mutex<HashMap<AccountId, String>>,
}

impl std::fmt::Debug for CodexHarness {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("CodexHarness")
            .field("config", &self.config)
            .finish_non_exhaustive()
    }
}

fn mtime(p: &Path) -> Option<SystemTime> {
    std::fs::metadata(p).and_then(|m| m.modified()).ok()
}

impl CodexHarness {
    pub fn new(config: CodexConfig) -> Self {
        Self {
            config,
            servers: tokio::sync::Mutex::new(HashMap::new()),
            version: tokio::sync::Mutex::new(None),
            sandbox_warnings: parking_lot::Mutex::default(),
        }
    }

    pub fn config(&self) -> &CodexConfig {
        &self.config
    }

    /// `codex --version`, checked against the floor; re-read when the binary's mtime changes.
    pub async fn version(&self) -> Result<Version, HarnessError> {
        let binary = self.config.binary.clone();
        let env = self.plan_for(&AccountHome::Default, &[]).env;
        let at = mtime(&binary);
        let mut cached = self.version.lock().await;
        if let Some((when, r)) = cached.as_ref()
            && *when == at
        {
            return r.clone().map_err(HarnessError::Unavailable);
        }
        let r = async {
            let mut cmd = tokio::process::Command::new(&binary);
            cmd.arg("--version")
                .env_clear()
                .envs(env.iter().map(|(k, v)| (k, v)))
                .stdin(std::process::Stdio::null())
                .kill_on_drop(true);
            let out = tokio::time::timeout(Duration::from_secs(30), cmd.output())
                .await
                .map_err(|_| format!("{}: --version timed out", binary.display()))?
                .map_err(|e| format!("{}: {e}", binary.display()))?;
            let text = String::from_utf8_lossy(&out.stdout);
            let v = Version::from_cli_output(&text)
                .ok_or_else(|| format!("unrecognized `codex --version` output: {text}"))?;
            if !v.meets_floor() {
                return Err(format!(
                    "Codex {v} is older than the supported {}",
                    codex_proto::MIN_VERSION
                ));
            }
            Ok(v)
        }
        .await;
        *cached = Some((at, r.clone()));
        r.map_err(HarnessError::Unavailable)
    }

    /// The version already checked for the binary as it is now, without running it.
    async fn known_version(&self) -> Option<Version> {
        let at = mtime(&self.config.binary);
        match self.version.lock().await.as_ref() {
            Some((when, Ok(v))) if *when == at => Some(*v),
            _ => None,
        }
    }

    fn plan_for(&self, home: &AccountHome, quirks: &[(String, String)]) -> spawn::LaunchPlan {
        let inherited = crate::user_path::agent_inherited();
        spawn::plan(
            &self.config.binary,
            home,
            quirks,
            &inherited,
            &self.config.extra_args,
        )
    }

    /// Starts (or returns) the account's app-server. `serve` calls it at daemon start for every
    /// Codex account, so `thread/start` never waits on a cold process (R3 §1.3), and a server
    /// that outlived the previous daemon under its shim is re-attached instead of left alone.
    pub async fn prewarm(&self, account: &AccountInfo) -> Result<Arc<AppServer>, HarnessError> {
        let env = (self.config.accounts)(account).await?;
        self.server_for(&env).await
    }

    /// The account's app-server for exactly this home and environment.
    async fn server_for(&self, account: &AccountEnv) -> Result<Arc<AppServer>, HarnessError> {
        let key = ServerKey::of(account);
        let mut servers = self.servers.lock().await;
        // A server of the same account on another home/env (the login it was started with is
        // not this one) is retired once no session uses it.
        let stale: Vec<ServerKey> = servers
            .iter()
            .filter(|(k, r)| {
                k.account == key.account && **k != key && r.server.session_count() == 0
            })
            .map(|(k, _)| k.clone())
            .collect();
        for k in stale {
            if let Some(r) = servers.remove(&k)
                && !r.server.is_retired()
            {
                r.server.shutdown().await;
            }
        }
        if let Some(r) = servers.get(&key) {
            let changed = mtime(&self.config.binary) != r.binary_mtime;
            if !r.server.is_retired() && !(changed && r.server.session_count() == 0) {
                return Ok(r.server.clone());
            }
            // Restart when idle if the binary changed (SPEC §5), or after it died.
            if !r.server.is_retired() {
                r.server.shutdown().await;
            }
            servers.remove(&key);
        }
        let mut plan = self.plan_for(&account.home, &account.env);
        crate::accounts::env::resolve_refs_os(&mut plan.env)
            .map_err(|e| HarnessError::Unavailable(format!("reading account secrets: {e}")))?;
        let child = ChildSpec {
            program: plan.program.clone().into_os_string(),
            args: plan.args.iter().map(Into::into).collect(),
            env: plan.env.clone(),
            cwd: None,
            parent_death_signal: None,
            fd_files: Vec::new(),
        };
        let (io, reattached) = self.launch(&key, &account.home, child).await?;
        let io = match &self.config.tap {
            Some(tap) => tap_io(io, tap.clone()),
            None => io,
        };
        let known = match self.known_version().await {
            Some(v) => Some(v),
            // A shim-held server that outlived a restart answers `initialize` with "Already
            // initialized" and no version, so the version must come from the binary.
            None if reattached
                || (self.config.io_factory.is_none()
                    && matches!(self.config.launcher, Launcher::Shim { .. })) =>
            {
                self.version().await.ok()
            }
            None => None,
        };
        let server = AppServer::start(io, self.config.server.clone(), known).await?;
        if reattached {
            // Still under the servers lock: no session of this daemon can be on it yet.
            interrupt_orphaned_turns(&server).await;
        }
        servers.insert(
            key,
            Running {
                server: server.clone(),
                binary_mtime: mtime(&self.config.binary),
            },
        );
        Ok(server)
    }

    /// Retires the shim-held app-servers of a previous daemon that no current Codex login
    /// matches (a removed account, a changed home or quirk env), so they do not run on
    /// unsupervised. Kept: the socket of every account's resolved login (pre-warmed or not),
    /// every socket of an account whose login could not be resolved right now (it may resolve
    /// on the next open, and its server may be mid-turn), and every server this daemon runs.
    /// Runs under the servers lock, so a server started meanwhile is never taken for stale.
    pub async fn retire_stale_shims(&self, accounts: &[AccountInfo]) {
        let Launcher::Shim { .. } = &self.config.launcher else {
            return;
        };
        let dir = self.config.run_dir.join("shims");
        let mut expected = std::collections::HashSet::new();
        let mut unresolved = Vec::new();
        for a in accounts {
            match (self.config.accounts)(a).await {
                Ok(env) => {
                    expected.insert(ServerKey::of(&env).socket(&dir));
                }
                Err(e) => {
                    tracing::info!(account = %a.account_id, error = %e, "keeping the codex shims of an account whose login did not resolve");
                    unresolved.push(format!("codex-{}-", a.account_id));
                }
            }
        }
        let servers = self.servers.lock().await;
        expected.extend(servers.keys().map(|k| k.socket(&dir)));
        let Ok(entries) = std::fs::read_dir(&dir) else {
            return;
        };
        for e in entries.flatten() {
            let path = e.path();
            let name = e.file_name().to_string_lossy().into_owned();
            if path.extension().is_none_or(|x| x != "sock")
                || expected.contains(&path)
                || unresolved.iter().any(|p| name.starts_with(p.as_str()))
            {
                continue;
            }
            tracing::info!(socket = %path.display(), "retiring a codex shim no current login matches");
            if let Err(e) = super::orphan::free_shim_socket(&path, false).await {
                tracing::warn!(socket = %path.display(), error = %e, "could not retire a codex shim");
            }
        }
        drop(servers);
    }

    /// Account ids with a running app-server (diagnostics and tests).
    pub async fn running(&self) -> Vec<ServerKey> {
        self.servers
            .lock()
            .await
            .iter()
            .filter(|(_, r)| !r.server.is_retired())
            .map(|(k, _)| k.clone())
            .collect()
    }

    fn set_sandbox_warning(&self, account: AccountId, warning: Option<String>) {
        let mut w = self.sandbox_warnings.lock();
        match warning {
            Some(msg) => {
                w.insert(account, msg);
            }
            None => {
                w.remove(&account);
            }
        }
    }

    /// Starts the server process; `true` when it re-attached to one that outlived a restart.
    async fn launch(
        &self,
        key: &ServerKey,
        home: &AccountHome,
        mut child: ChildSpec,
    ) -> Result<(ChildIo, bool), HarnessError> {
        let account = key.account;
        if let Some(f) = &self.config.io_factory {
            return Ok((f(&child)?, false));
        }
        match &self.config.launcher {
            Launcher::Direct => {
                let warning = crate::sandbox::check_direct_launch(&self.config.sandbox).await?;
                self.set_sandbox_warning(account, warning);
                child.parent_death_signal = Some(Signal::Terminate.raw());
                let p = crate::sandbox::spawn_direct(&child, None, Some(codex_ref()))?;
                Ok((p.io, false))
            }
            Launcher::Shim {
                binary,
                systemd_scope,
                orphan_timeout,
            } => {
                let dir = self.config.run_dir.join("shims");
                ensure_private_dir(&dir)?;
                let socket = key.socket(&dir);
                let mut launch = tandem_shim::ShimLaunch::new(binary, &socket, child);
                launch.systemd_scope = *systemd_scope;
                launch.orphan_timeout = *orphan_timeout;
                launch.log = Some(socket.with_extension("log"));
                // One app-server serves every thread of the account, in any worktree: the
                // worktrees directory is a carve-out of every policy, so no cwd here.
                let warning = crate::sandbox::prepare_shim_launch(
                    &self.config.sandbox,
                    &mut launch,
                    crate::sandbox::LaunchRequest {
                        own: crate::sandbox::OwnLogin::Codex,
                        home,
                        cwd: None,
                        readable: Vec::new(),
                        account_wide: true,
                    },
                )
                .await?;
                self.set_sandbox_warning(account, warning);
                let attached = match crate::sandbox::start_shim(&launch, None, Some(codex_ref()))
                    .await
                {
                    Ok(_) => tandem_shim::attach(&socket, None).await.map(|a| (a, false)),
                    // The account's app-server outlived a daemon restart (SPEC §4.4): use it.
                    // It answers `initialize` with "Already initialized" (R3 §5 #1). Output
                    // from before the restart is skipped: its JSON-RPC ids belong to the old
                    // connection and would answer this one's requests.
                    Err(e) if e.kind() == io::ErrorKind::AddrInUse => {
                        tracing::info!(%account, "re-attaching to the running codex app-server");
                        tandem_shim::attach(&socket, Some(u64::MAX))
                            .await
                            .map(|a| (a, true))
                    }
                    Err(e) => Err(e),
                };
                let (attached, reattached) = attached?;
                crate::sandbox::register(
                    attached.hello.shim_pid,
                    crate::sandbox::SpawnKind::Shim,
                    None,
                    Some(codex_ref()),
                );
                Ok((attached.io, reattached))
            }
        }
    }

    /// Re-attaches to the shim-held app-server of `account` after a daemon restart (what
    /// [`prewarm`](Self::prewarm) does when the server's socket is live). The server answers
    /// `initialize` with "Already initialized", which counts as success (R3 §5 #1); threads
    /// re-subscribe with `thread/resume` when their sessions reopen.
    pub async fn reattach(&self, account: &AccountEnv) -> Result<Arc<AppServer>, HarnessError> {
        self.server_for(account).await
    }

    /// Opens a session on the account's app-server.
    pub async fn open_session(&self, spec: SessionSpec) -> Result<SessionHandle, HarnessError> {
        self.open_with(spec, false).await
    }

    /// [`open_session`](Self::open_session); `ephemeral` threads are never written to disk.
    pub async fn open_with(
        &self,
        spec: SessionSpec,
        ephemeral: bool,
    ) -> Result<SessionHandle, HarnessError> {
        let server = self.server_for(&spec.account).await?;
        // Native servers only matter when the gateway delivers some (reads config.toml).
        let natives = if spec.mcp.is_empty() {
            Vec::new()
        } else {
            spawn::native_mcp_servers(&spec.account.home)
        };
        let config = spawn::thread_config(spec.thread_id, &spec.mcp, &natives)?;
        let caps = codex_caps();
        let (handle, end) = SessionHandle::pair(caps.clone());
        let warning = self
            .sandbox_warnings
            .lock()
            .get(&spec.account.account_id)
            .cloned();
        if let Some(message) = warning {
            let _ = end.events.try_send(super::AdapterEvent::Notice {
                level: tandem_proto::NoticeLevel::Warning,
                message,
            });
        }
        let init = SessionInit {
            thread: spec.thread_id,
            cwd: spec.cwd.clone(),
            model: spec.model.clone(),
            effort: spec.effort,
            mode: spec.mode,
            interaction: spec.interaction,
            config,
            resume: spec.resume.clone(),
            caps,
            ephemeral,
        };
        let pid = server.pid;
        tokio::spawn(session::run(server, end, init, self.config.session.clone()));
        Ok(handle.with_pid(pid))
    }

    /// Stops every app-server (daemon shutdown).
    pub async fn shutdown(&self) {
        let servers: Vec<Arc<AppServer>> = self
            .servers
            .lock()
            .await
            .drain()
            .map(|(_, r)| r.server)
            .collect();
        for s in servers {
            s.shutdown().await;
        }
    }
}

impl Harness for CodexHarness {
    fn harness(&self) -> HarnessRef {
        HarnessRef {
            kind: HarnessKind::Codex,
            agent: None,
        }
    }

    fn capabilities(&self, _account: &AccountInfo) -> Caps {
        codex_caps()
    }

    fn open(&self, spec: SessionSpec) -> BoxFuture<'_, Result<SessionHandle, HarnessError>> {
        Box::pin(self.open_session(spec))
    }

    fn open_ephemeral(
        &self,
        spec: SessionSpec,
    ) -> BoxFuture<'_, Result<SessionHandle, HarnessError>> {
        Box::pin(self.open_with(spec, true))
    }

    /// `account/read` on the account's (pre-warmed) app-server; never logs the email.
    fn auth_status(
        &self,
        account: &AccountInfo,
    ) -> BoxFuture<'_, Result<AuthStatus, HarnessError>> {
        let env = (self.config.accounts)(account);
        Box::pin(async move {
            let server = self.server_for(&env.await?).await?;
            let t = Some(server.options().discovery_timeout);
            let v = server
                .conn()
                .request_with_timeout("account/read", Some(serde_json::json!({})), t)
                .await
                .map_err(|e| HarnessError::Protocol(format!("codex account/read: {e}")))?;
            Ok(parse_account(&v))
        })
    }

    /// Lists the thread's turns on the account's app-server ([`rollback::check`]).
    fn check_rollback(
        &self,
        account: AccountEnv,
        plan: RollbackPlan,
    ) -> BoxFuture<'_, Result<(), HarnessError>> {
        Box::pin(async move {
            let server = self.server_for(&account).await?;
            rollback::check(&ServerRequests(&server), &plan).await
        })
    }

    /// The account's app-server lists skills for `cwd` (`skills/list`), as a session would.
    fn commands(
        &self,
        account: AccountEnv,
        cwd: std::path::PathBuf,
    ) -> BoxFuture<'_, Result<Vec<tandem_proto::CommandInfo>, HarnessError>> {
        Box::pin(async move {
            let server = self.server_for(&account).await?;
            let t = Some(server.options().discovery_timeout);
            let v = server
                .conn()
                .request_with_timeout(
                    "skills/list",
                    Some(serde_json::json!({"cwds": [cwd.display().to_string()]})),
                    t,
                )
                .await
                .map_err(|e| HarnessError::Protocol(format!("codex skills/list: {e}")))?;
            let resp: codex_proto::latest::SkillsListResponse = serde_json::from_value(v)
                .map_err(|e| HarnessError::Protocol(format!("codex skills/list: {e}")))?;
            let skills: Vec<_> = resp.data.into_iter().flat_map(|e| e.skills).collect();
            Ok(session::commands_from(&skills))
        })
    }

    fn models(&self, account: &AccountInfo) -> BoxFuture<'_, Result<Vec<ModelInfo>, HarnessError>> {
        let env = (self.config.accounts)(account);
        Box::pin(async move {
            let server = self.server_for(&env.await?).await?;
            Ok(session::models_from(&server.models()))
        })
    }
}

struct ServerRequests<'a>(&'a AppServer);

impl rollback::Requester for ServerRequests<'_> {
    fn request<'a>(
        &'a self,
        method: &'a str,
        params: Value,
    ) -> BoxFuture<'a, Result<Value, String>> {
        Box::pin(async move {
            let t = Some(self.0.options().discovery_timeout);
            self.0
                .conn()
                .request_with_timeout(method, Some(params), t)
                .await
                .map_err(|e| e.to_string())
        })
    }
}

/// `account/read` → state and identity (email for ChatGPT accounts, else the auth kind).
/// Interrupts every turn still running on an app-server that outlived the previous daemon
/// (SPEC §4.4, review A6). Its output from before the restart is skipped, so no session of
/// this daemon follows those turns, and the actor settles their runs as interrupted: left
/// alone, they would keep editing the worktree after the "interrupted" checkpoint. Checked
/// against codex 0.173: `thread/loaded/list` names the loaded threads, `thread/turns/list`
/// reports a running turn as `inProgress`, and `turn/interrupt` ends it as `interrupted`.
async fn interrupt_orphaned_turns(server: &AppServer) {
    let t = Some(Duration::from_secs(5));
    let conn = server.conn();
    let threads = match conn
        .request_with_timeout("thread/loaded/list", Some(serde_json::json!({})), t)
        .await
    {
        Ok(v) => v,
        Err(e) => {
            tracing::warn!(error = %e, "codex re-attach: listing loaded threads failed; running turns are not interrupted");
            return;
        }
    };
    let ids: Vec<String> = threads["data"]
        .as_array()
        .map(|a| {
            a.iter()
                .filter_map(|v| v.as_str().map(str::to_owned))
                .collect()
        })
        .unwrap_or_default();
    for thread in ids {
        let turns = match conn
            .request_with_timeout(
                "thread/turns/list",
                Some(serde_json::json!({"threadId": thread, "limit": 5})),
                t,
            )
            .await
        {
            Ok(v) => v,
            Err(e) => {
                tracing::warn!(%thread, error = %e, "codex re-attach: listing turns failed");
                continue;
            }
        };
        let running = turns["data"]
            .as_array()
            .into_iter()
            .flatten()
            .filter(|turn| turn["status"] == "inProgress")
            .filter_map(|turn| turn["id"].as_str());
        for turn in running {
            tracing::info!(%thread, %turn, "interrupting a codex turn no daemon follows any more");
            if let Err(e) = conn
                .request_with_timeout(
                    "turn/interrupt",
                    Some(serde_json::json!({"threadId": thread, "turnId": turn})),
                    t,
                )
                .await
            {
                tracing::warn!(%thread, %turn, error = %e, "codex re-attach: interrupting a turn failed");
            }
        }
    }
}

pub fn parse_account(v: &Value) -> AuthStatus {
    match v.get("account").filter(|a| !a.is_null()) {
        Some(a) => AuthStatus {
            state: AuthState::SignedIn,
            identity: a
                .get("email")
                .and_then(Value::as_str)
                .filter(|e| !e.is_empty())
                .map(str::to_owned)
                .or_else(|| a.get("type").and_then(Value::as_str).map(str::to_owned)),
        },
        None => AuthStatus {
            state: if v.get("requiresOpenaiAuth").and_then(Value::as_bool) == Some(false) {
                AuthState::Unknown
            } else {
                AuthState::SignedOut
            },
            identity: None,
        },
    }
}

fn ensure_private_dir(dir: &Path) -> io::Result<()> {
    use std::os::unix::fs::PermissionsExt;
    std::fs::create_dir_all(dir)?;
    let mode = std::fs::metadata(dir)?.permissions().mode();
    if mode & 0o077 != 0 {
        std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o700))?;
    }
    Ok(())
}

/// Wraps a child's stdio so `tap` sees every complete line in both directions.
pub fn tap_io(io: ChildIo, tap: Arc<dyn Tap>) -> ChildIo {
    let ChildIo {
        stdout,
        stdin,
        stderr,
        exit,
        control,
        stdout_offset,
    } = io;
    ChildIo {
        stdout: Box::pin(TapRead {
            inner: stdout,
            tap: tap.clone(),
            buf: Vec::new(),
        }),
        stdin: Box::pin(TapWrite {
            inner: stdin,
            tap,
            buf: Vec::new(),
        }),
        stderr,
        exit,
        control,
        stdout_offset,
    }
}

struct TapRead {
    inner: jsonl_rpc::process::BoxRead,
    tap: Arc<dyn Tap>,
    buf: Vec<u8>,
}

impl AsyncRead for TapRead {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        out: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        let before = out.filled().len();
        let r = self.inner.as_mut().poll_read(cx, out);
        if let Poll::Ready(Ok(())) = &r {
            let new = out.filled()[before..].to_vec();
            let this = &mut *self;
            for b in new {
                if b == b'\n' {
                    if !this.buf.is_empty() {
                        this.tap.inbound(&this.buf);
                    }
                    this.buf.clear();
                } else {
                    this.buf.push(b);
                }
            }
        }
        r
    }
}

struct TapWrite {
    inner: jsonl_rpc::process::BoxWrite,
    tap: Arc<dyn Tap>,
    buf: Vec<u8>,
}

impl AsyncWrite for TapWrite {
    fn poll_write(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        data: &[u8],
    ) -> Poll<io::Result<usize>> {
        let r = self.inner.as_mut().poll_write(cx, data);
        if let Poll::Ready(Ok(n)) = &r {
            let this = &mut *self;
            for &b in &data[..*n] {
                if b == b'\n' {
                    if let Ok(v) = serde_json::from_slice::<Value>(&this.buf) {
                        this.tap.outbound(&v);
                    }
                    this.buf.clear();
                } else {
                    this.buf.push(b);
                }
            }
        }
        r
    }

    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        self.inner.as_mut().poll_flush(cx)
    }

    fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        self.inner.as_mut().poll_shutdown(cx)
    }
}

#[cfg(test)]
mod tests;

fn codex_ref() -> HarnessRef {
    HarnessRef {
        kind: tandem_proto::HarnessKind::Codex,
        agent: None,
    }
}
