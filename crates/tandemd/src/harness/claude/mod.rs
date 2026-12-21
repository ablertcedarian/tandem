//! Claude Code driver (SPEC §5, R1). Spawns `claude -p` in stream-json mode (directly or under
//! `tandem-shim`), speaks the full control protocol, and maps frames to [`AdapterEvent`]s.
//!
//! - [`spawn`]: exact argv, allowlisted env, 0600 MCP config.
//! - [`session`]: the per-session event loop.
//! - [`usage`]: rate limits, `get_usage`, usage-limit classification.
//! - [`fixture`]: recording real sessions as replay transcripts and replaying them offline.
//!
//! Quirk table (SPEC §5, audited): `CLAUDE_CONFIG_DIR` for shadow homes (never `HOME`);
//! `CLAUDE_CODE_ENTRYPOINT=sdk-ts`; `--strict-mcp-config` dropped when managed MCP config exists;
//! `--allow-dangerously-skip-permissions` dropped as root; close only via stdin EOF.

#[cfg(test)]
mod cap_tests;
pub mod fixture;
pub mod rollback;
pub mod session;
pub mod spawn;
pub mod usage;

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::AtomicU64;
use std::time::Duration;

use futures::future::BoxFuture;
use jsonl_rpc::{ChildIo, ChildSpec, Signal};
use parking_lot::Mutex;
use serde_json::Value;
use tandem_proto::{
    AccountInfo, AuthState, CommandInfo, HarnessKind, HarnessRef, ModelInfo, NoticeLevel,
    RuntimeMode, ThreadId,
};

use super::{
    AccountEnv, AccountHome, AuthStatus, Caps, Harness, HarnessError, SessionHandle, SessionSpec,
};
pub use session::{Ids, SessionOptions, Tap};

/// Oldest Claude Code tandem drives. Below it `perTaskStopAffordance`, `cancel_queued` and
/// startup-failure results are missing (R1 §3, §4.6).
pub const MIN_VERSION: (u32, u32, u32) = (2, 1, 300);

/// How session processes are started.
#[derive(Debug, Clone)]
pub enum Launcher {
    /// A direct child with `PR_SET_PDEATHSIG`: dies with the daemon (tests, `--no-shim`).
    Direct,
    /// Under `tandem-shim`, so the session survives daemon restarts (SPEC §4.4).
    Shim {
        binary: PathBuf,
        systemd_scope: bool,
        orphan_timeout: Duration,
    },
}

pub use super::AccountResolver;

#[derive(Clone)]
pub struct ClaudeConfig {
    pub binary: PathBuf,
    /// 0700 directory for per-session files (MCP config, shim sockets).
    pub run_dir: PathBuf,
    pub launcher: Launcher,
    /// `--strict-mcp-config` unless managed MCP is present (SPEC §5).
    pub strict_mcp: bool,
    pub session: SessionOptions,
    /// Maps an account to its home and quirk env (M2 owns accounts; the default is the
    /// existing login with no overrides).
    pub accounts: AccountResolver,
    /// The OS sandbox launches go through (SPEC §10.6); `None` launches unsandboxed.
    pub sandbox: crate::sandbox::SandboxHook,
}

impl std::fmt::Debug for ClaudeConfig {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ClaudeConfig")
            .field("binary", &self.binary)
            .field("run_dir", &self.run_dir)
            .field("launcher", &self.launcher)
            .field("strict_mcp", &self.strict_mcp)
            .finish_non_exhaustive()
    }
}

impl ClaudeConfig {
    pub fn new(run_dir: impl Into<PathBuf>) -> Self {
        Self {
            binary: "claude".into(),
            run_dir: run_dir.into(),
            launcher: Launcher::Direct,
            strict_mcp: true,
            session: SessionOptions::default(),
            accounts: super::default_resolver(),
            sandbox: None,
        }
    }
}

/// Per-session extras for tests and fixture recording.
#[derive(Default)]
pub struct OpenExtras {
    pub tap: Option<Arc<dyn Tap>>,
    pub ids: Option<Ids>,
    /// `--no-session-persistence`: nothing is written to Claude's session history.
    pub ephemeral: bool,
}

impl std::fmt::Debug for OpenExtras {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("OpenExtras")
            .field("tap", &self.tap.is_some())
            .finish_non_exhaustive()
    }
}

/// Where a shim-held session lives, for re-attach after a daemon restart.
#[derive(Debug, Clone)]
pub struct ShimSession {
    pub socket: PathBuf,
    /// Just past the last stdout line the driver processed.
    pub offset: Arc<AtomicU64>,
    pub session_id: String,
    pub shim_pid: u32,
    pub child_pid: u32,
}

type Catalog = (Vec<ModelInfo>, Vec<CommandInfo>);
/// Binary mtime when checked, and the checked version (or why it is unusable).
type CheckedVersion = (Option<std::time::SystemTime>, Result<String, String>);

#[derive(Debug)]
pub struct ClaudeHarness {
    config: ClaudeConfig,
    /// The checked CLI version and the binary's mtime when it was read; re-read when the
    /// binary changes (an upgrade), as Codex does.
    version: tokio::sync::Mutex<Option<CheckedVersion>>,
    /// Models and commands from the first real session, per (binary version, account) (SPEC
    /// §5: no disposable probes).
    catalog: Arc<Mutex<HashMap<(String, tandem_proto::AccountId), Catalog>>>,
    /// Live shim-held sessions; an entry goes when its session task ends (review A7).
    shims: Arc<Mutex<HashMap<ThreadId, ShimSession>>>,
}

/// Claude's capabilities. Rollback is a fork of the session cut after the kept turn, made when
/// the session next opens ([`rollback`]); a user-facing thread fork is not driven yet.
pub fn claude_caps() -> Caps {
    Caps {
        fork: false,
        rollback: true,
        steer: true,
        plan_mode: true,
        images: true,
        mcp_http: true,
        native_cross_account_resume: false,
        set_model_mid_session: true,
        effort: true,
        stop_task: true,
        rollback_by_fork: true,
        modes: RuntimeMode::ALL.to_vec(),
    }
}

/// The settings file "always allow" rules go to when Claude cannot write them itself: a shadow
/// home's `settings.json` is a link to the shared user settings (accounts::claude_home), and
/// Claude refuses to write through a link (R2 C.4), so tandem writes the link's target.
pub fn shared_user_settings(home: &AccountHome) -> Option<PathBuf> {
    let AccountHome::Shadow(dir) = home else {
        return None;
    };
    let link = dir.join("settings.json");
    let target = std::fs::read_link(&link).ok()?;
    Some(if target.is_absolute() {
        target
    } else {
        dir.join(target)
    })
}

/// `2.1.332 (Claude Code)` → `(2, 1, 332)`.
pub fn parse_version(s: &str) -> Option<(u32, u32, u32)> {
    let v = s.split_whitespace().next()?;
    let mut parts = v.split('.').map(|p| {
        p.chars()
            .take_while(char::is_ascii_digit)
            .collect::<String>()
            .parse::<u32>()
            .ok()
    });
    Some((
        parts.next()??,
        parts.next()??,
        parts.next().flatten().unwrap_or(0),
    ))
}

/// `claude auth status --json` → state and identity (R1 §7). Reads key names only; tandem never
/// reads credential files (R2 C.5.1(d)).
pub fn parse_auth_status(json: &Value) -> AuthStatus {
    let logged_in = json.get("loggedIn").and_then(Value::as_bool) == Some(true);
    let identity = json
        .get("email")
        .and_then(Value::as_str)
        .or_else(|| json.get("orgName").and_then(Value::as_str))
        .filter(|s| !s.is_empty())
        .map(str::to_owned);
    AuthStatus {
        state: if logged_in {
            AuthState::SignedIn
        } else {
            AuthState::SignedOut
        },
        identity: if logged_in { identity } else { None },
    }
}

impl ClaudeHarness {
    pub fn new(config: ClaudeConfig) -> Self {
        Self {
            config,
            version: tokio::sync::Mutex::new(None),
            catalog: Arc::default(),
            shims: Arc::default(),
        }
    }

    pub fn config(&self) -> &ClaudeConfig {
        &self.config
    }

    fn host_env(&self) -> Vec<(std::ffi::OsString, std::ffi::OsString)> {
        crate::user_path::agent_inherited()
    }

    /// Environment for auxiliary commands (`--version`, `auth status`) for `account`.
    fn aux_env(&self, account: &AccountEnv) -> Vec<(std::ffi::OsString, std::ffi::OsString)> {
        let spec = SessionSpec {
            thread_id: ThreadId::new(),
            account: account.clone(),
            cwd: std::env::temp_dir(),
            model: None,
            effort: None,
            mode: RuntimeMode::ApprovalRequired,
            interaction: Default::default(),
            mcp: vec![],
            sandbox: Default::default(),
            resume: None,
            fork_at: None,
        };
        spawn::plan(&self.config.binary, &spec, &self.host_facts()).env
    }

    fn host_facts(&self) -> spawn::HostFacts {
        spawn::HostFacts {
            inherited_env: self.host_env(),
            managed_mcp: spawn::managed_mcp_present(),
            is_root: jsonl_rpc::sys::geteuid() == 0,
            run_dir: self.config.run_dir.clone(),
            strict_mcp: self.config.strict_mcp,
        }
    }

    /// The installed CLI version, checked against [`MIN_VERSION`] once per harness.
    pub async fn version(&self) -> Result<String, HarnessError> {
        let binary = self.config.binary.clone();
        let env = self.aux_env(&AccountEnv {
            account_id: tandem_proto::AccountId::from_parts(0, [0; 10]),
            home: AccountHome::Default,
            env: vec![],
        });
        let mtime = std::fs::metadata(&binary).and_then(|m| m.modified()).ok();
        let mut cached = self.version.lock().await;
        if let Some((at, r)) = cached.as_ref()
            && *at == mtime
        {
            return r.clone().map_err(HarnessError::Unavailable);
        }
        let r = async {
            let out = run_aux(&binary, &["--version"], &env, Duration::from_secs(30))
                .await
                .map_err(|e| format!("{}: {e}", binary.display()))?;
            let v = parse_version(&out)
                .ok_or_else(|| format!("unrecognized `claude --version` output: {out}"))?;
            if v < MIN_VERSION {
                let (a, b, c) = MIN_VERSION;
                return Err(format!(
                    "Claude Code {}.{}.{} is older than the supported {a}.{b}.{c}",
                    v.0, v.1, v.2
                ));
            }
            Ok(format!("{}.{}.{}", v.0, v.1, v.2))
        }
        .await;
        if let Ok(v) = &r {
            // Catalogs of older versions are stale after an upgrade.
            self.catalog.lock().retain(|(ver, _), _| ver == v);
        }
        *cached = Some((mtime, r.clone()));
        r.map_err(HarnessError::Unavailable)
    }

    /// The catalog of `account` for the current CLI version (none when the version is unknown
    /// or no session of that version has started yet).
    async fn catalog_for(&self, account: tandem_proto::AccountId) -> Option<Catalog> {
        let version = self.version().await.ok()?;
        self.catalog.lock().get(&(version, account)).cloned()
    }

    /// Shim state of a live session (persist it to re-attach after a restart).
    pub fn shim_session(&self, thread: ThreadId) -> Option<ShimSession> {
        self.shims.lock().get(&thread).cloned()
    }

    /// Opens a session with test/recording extras.
    pub async fn open_with(
        &self,
        spec: SessionSpec,
        extras: OpenExtras,
    ) -> Result<SessionHandle, HarnessError> {
        let version = self.version().await?;
        let host = self.host_facts();
        let mut plan = spawn::plan(&self.config.binary, &spec, &host);
        if extras.ephemeral {
            plan.args.push("--no-session-persistence".into());
        }
        // Headless tokens go on a descriptor (SPEC §6); other references become values.
        let fd_files = crate::accounts::env::take_fd_refs_os(&mut plan.env);
        crate::accounts::env::resolve_refs_os(&mut plan.env)
            .map_err(|e| HarnessError::Unavailable(format!("reading account secrets: {e}")))?;
        if let Some(file) = &plan.mcp_file {
            ensure_private_dir(&self.config.run_dir)?;
            crate::mcp::deliver::write_claude_config(file, &spec.mcp)?;
        }
        let child = ChildSpec {
            program: plan.program.clone().into_os_string(),
            args: plan.args.iter().map(Into::into).collect(),
            env: plan.env.clone(),
            cwd: Some(plan.cwd.clone()),
            parent_death_signal: None,
            fd_files,
        };
        let offset = Arc::new(AtomicU64::new(0));
        let io = match self.launch(&spec, child, &plan, offset.clone()).await {
            Ok(io) => io,
            Err(e) => {
                // The config holds gateway bearer tokens; no session will clean it up.
                if let Some(file) = &plan.mcp_file {
                    let _ = std::fs::remove_file(file);
                }
                return Err(e);
            }
        };
        let (io, sandbox_warning) = io;
        let mut notices = Vec::new();
        if let Some(w) = sandbox_warning {
            notices.push((NoticeLevel::Warning, w));
        }
        if plan.managed_mcp {
            notices.push((
                NoticeLevel::Warning,
                "Managed MCP configuration is present for this account; tandem's MCP tools are unavailable in this session".to_string(),
            ));
        }
        Ok(self.start_session(
            io,
            &spec,
            plan.session_id,
            version,
            offset,
            notices,
            plan.mcp_file.into_iter().collect(),
            extras,
        ))
    }

    /// Starts the CLI; the second value is a warning to show when it runs unsandboxed.
    async fn launch(
        &self,
        spec: &SessionSpec,
        mut child: ChildSpec,
        plan: &spawn::LaunchPlan,
        offset: Arc<AtomicU64>,
    ) -> Result<(ChildIo, Option<String>), HarnessError> {
        let thread = spec.thread_id;
        match &self.config.launcher {
            Launcher::Direct => {
                let warning = crate::sandbox::check_direct_launch(&self.config.sandbox).await?;
                child.parent_death_signal = Some(Signal::Terminate.raw());
                let p = crate::sandbox::spawn_direct(&child, Some(thread), Some(self.harness()))?;
                Ok((p.io, warning))
            }
            Launcher::Shim {
                binary,
                systemd_scope,
                orphan_timeout,
            } => {
                let dir = self.config.run_dir.join("shims");
                ensure_private_dir(&dir)?;
                let socket = dir.join(format!("{thread}.sock"));
                let ours = self.shims.lock().contains_key(&thread);
                super::orphan::free_shim_socket(&socket, ours).await?;
                let mut launch = tandem_shim::ShimLaunch::new(binary, &socket, child);
                launch.systemd_scope = *systemd_scope;
                launch.orphan_timeout = *orphan_timeout;
                launch.log = Some(dir.join(format!("{thread}.log")));
                let warning = crate::sandbox::prepare_shim_launch(
                    &self.config.sandbox,
                    &mut launch,
                    crate::sandbox::LaunchRequest {
                        own: crate::sandbox::OwnLogin::Claude,
                        home: &spec.account.home,
                        cwd: Some(&plan.cwd),
                        readable: plan.mcp_file.iter().cloned().collect(),
                        account_wide: false,
                    },
                )
                .await?;
                crate::sandbox::start_shim(&launch, Some(thread), Some(self.harness())).await?;
                let attached = tandem_shim::attach(&socket, None).await?;
                crate::sandbox::register(
                    attached.hello.shim_pid,
                    crate::sandbox::SpawnKind::Shim,
                    Some(thread),
                    Some(self.harness()),
                );
                self.shims.lock().insert(
                    thread,
                    ShimSession {
                        socket,
                        offset,
                        session_id: plan.session_id.clone(),
                        shim_pid: attached.hello.shim_pid,
                        child_pid: attached.hello.child_pid,
                    },
                );
                Ok((attached.io, warning))
            }
        }
    }

    /// Re-attaches to a session whose shim outlived a daemon restart. `from` is the persisted
    /// offset ([`ShimSession::offset`]); the CLI re-answers `initialize` and replays prompts that
    /// were pending (`pending_permission_requests`).
    pub async fn reattach(
        &self,
        spec: SessionSpec,
        socket: &Path,
        session_id: String,
        from: Option<u64>,
        extras: OpenExtras,
    ) -> Result<SessionHandle, HarnessError> {
        let version = self.version().await.unwrap_or_default();
        let attached = tandem_shim::attach(socket, from).await?;
        crate::sandbox::register(
            attached.hello.shim_pid,
            crate::sandbox::SpawnKind::Shim,
            Some(spec.thread_id),
            Some(self.harness()),
        );
        let offset = Arc::new(AtomicU64::new(attached.io.stdout_offset));
        self.shims.lock().insert(
            spec.thread_id,
            ShimSession {
                socket: socket.to_path_buf(),
                offset: offset.clone(),
                session_id: session_id.clone(),
                shim_pid: attached.hello.shim_pid,
                child_pid: attached.hello.child_pid,
            },
        );
        let mut notices = Vec::new();
        let replay_gap = attached.hello.gap.is_some();
        if let Some(gap) = attached.hello.gap {
            notices.push((
                NoticeLevel::Warning,
                format!(
                    "{} bytes of Claude output were lost while the daemon was down",
                    gap.resume_at - gap.requested
                ),
            ));
        }
        // The MCP config written at launch (deterministic path) is deleted when this session
        // ends, as it would have been by the session that wrote it.
        let cleanup = Some(spawn::mcp_config_path(&self.config.run_dir, spec.thread_id))
            .filter(|p| p.exists())
            .into_iter()
            .collect();
        let mut handle = self.start_session(
            attached.io,
            &spec,
            session_id,
            version,
            offset,
            notices,
            cleanup,
            extras,
        );
        handle.replay_gap = replay_gap;
        Ok(handle)
    }

    /// Starts the session task over an already-running CLI.
    #[allow(clippy::too_many_arguments)]
    fn start_session(
        &self,
        io: ChildIo,
        spec: &SessionSpec,
        session_id: String,
        version: String,
        offset: Arc<AtomicU64>,
        notices: Vec<(NoticeLevel, String)>,
        cleanup: Vec<PathBuf>,
        extras: OpenExtras,
    ) -> SessionHandle {
        let caps = claude_caps();
        let (handle, end) = SessionHandle::pair(caps.clone());
        let catalog = self.catalog.clone();
        let account = spec.account.account_id;
        let shims = self.shims.clone();
        let thread = spec.thread_id;
        let mine = offset.clone();
        let init = session::SessionInit {
            session_id,
            model: spec.model.clone(),
            mode: spec.mode,
            interaction: spec.interaction,
            caps,
            ids: extras.ids.unwrap_or_else(Ids::random),
            tap: extras.tap,
            offset,
            on_started: Some(Box::new(
                move |models: &[ModelInfo], commands: &[CommandInfo]| {
                    catalog
                        .lock()
                        .insert((version, account), (models.to_vec(), commands.to_vec()));
                },
            )),
            cleanup,
            notices,
            user_settings: shared_user_settings(&spec.account.home),
        };
        let pid = io.control.pid();
        let opts = self.config.session.clone();
        tokio::spawn(async move {
            session::run(io, end, init, opts).await;
            // The session is over: its shim is no longer ours (review A7). A newer session of
            // the thread may already have replaced the entry; leave that one.
            let mut map = shims.lock();
            if map
                .get(&thread)
                .is_some_and(|s| Arc::ptr_eq(&s.offset, &mine))
            {
                map.remove(&thread);
            }
        });
        handle.with_pid(pid)
    }

    /// Commands (skills, slash commands) cached from this account's last session of the
    /// installed CLI version.
    pub async fn cached_commands(&self, account: tandem_proto::AccountId) -> Vec<CommandInfo> {
        self.catalog_for(account)
            .await
            .map(|(_, c)| c)
            .unwrap_or_default()
    }
}

impl Harness for ClaudeHarness {
    fn harness(&self) -> HarnessRef {
        HarnessRef {
            kind: HarnessKind::Claude,
            agent: None,
        }
    }

    fn capabilities(&self, _account: &AccountInfo) -> Caps {
        claude_caps()
    }

    /// Confirms the kept turn is in the session's transcript ([`rollback::check`]).
    fn check_rollback(
        &self,
        account: AccountEnv,
        plan: crate::harness::RollbackPlan,
    ) -> BoxFuture<'_, Result<(), HarnessError>> {
        let config = rollback::config_dir(&self.aux_env(&account));
        Box::pin(async move {
            let config = config.ok_or_else(|| {
                HarnessError::Protocol("Claude's config directory is unknown".into())
            })?;
            tokio::task::spawn_blocking(move || rollback::check(&config, &plan))
                .await
                .map_err(|e| HarnessError::Protocol(e.to_string()))?
        })
    }

    fn open(&self, spec: SessionSpec) -> BoxFuture<'_, Result<SessionHandle, HarnessError>> {
        Box::pin(self.open_with(spec, OpenExtras::default()))
    }

    fn open_ephemeral(
        &self,
        spec: SessionSpec,
    ) -> BoxFuture<'_, Result<SessionHandle, HarnessError>> {
        let extras = OpenExtras {
            ephemeral: true,
            ..OpenExtras::default()
        };
        Box::pin(self.open_with(spec, extras))
    }

    fn auth_status(
        &self,
        account: &AccountInfo,
    ) -> BoxFuture<'_, Result<AuthStatus, HarnessError>> {
        let resolve = (self.config.accounts)(account);
        let binary = self.config.binary.clone();
        Box::pin(async move {
            let mut env = self.aux_env(&resolve.await?);
            crate::accounts::env::resolve_refs_os(&mut env)
                .map_err(|e| HarnessError::Unavailable(format!("reading account secrets: {e}")))?;
            // No API call; never killed early (R2 C.5.1(c)), so the deadline is generous.
            let out = run_aux(
                &binary,
                &["auth", "status", "--json"],
                &env,
                Duration::from_secs(60),
            )
            .await
            .map_err(|e| HarnessError::Unavailable(format!("claude auth status: {e}")))?;
            let json: Value = serde_json::from_str(out.trim())
                .map_err(|e| HarnessError::Protocol(format!("claude auth status: {e}")))?;
            Ok(parse_auth_status(&json))
        })
    }

    fn shim_info(&self, thread: ThreadId) -> Option<super::ShimInfo> {
        let s = self.shims.lock().get(&thread).cloned()?;
        let (offset, session_id) = (s.offset.clone(), s.session_id.clone());
        Some(super::ShimInfo {
            socket: s.socket,
            shim_pid: s.shim_pid,
            child_pid: s.child_pid,
            snapshot: Arc::new(move || super::ShimSnapshot {
                offset: offset.load(std::sync::atomic::Ordering::Acquire),
                native_session_id: Some(session_id.clone()),
                driver: Value::Null,
            }),
        })
    }

    fn reattach(
        &self,
        spec: SessionSpec,
        from: super::ShimResume,
    ) -> BoxFuture<'_, Result<SessionHandle, HarnessError>> {
        Box::pin(async move {
            let session_id = from
                .native_session_id
                .clone()
                .unwrap_or_else(|| spawn::session_id_for(spec.thread_id));
            ClaudeHarness::reattach(
                self,
                spec,
                &from.socket,
                session_id,
                Some(from.offset),
                OpenExtras::default(),
            )
            .await
        })
    }

    /// Commands cached from the account's last session of this CLI version.
    fn commands(
        &self,
        account: AccountEnv,
        _cwd: std::path::PathBuf,
    ) -> BoxFuture<'_, Result<Vec<CommandInfo>, HarnessError>> {
        Box::pin(async move { Ok(self.cached_commands(account.account_id).await) })
    }

    fn models(&self, account: &AccountInfo) -> BoxFuture<'_, Result<Vec<ModelInfo>, HarnessError>> {
        let id = account.account_id;
        Box::pin(async move {
            Ok(self
                .catalog_for(id)
                .await
                .map(|(m, _)| m)
                .filter(|m| !m.is_empty())
                .unwrap_or_else(fallback_models))
        })
    }
}

/// Current Claude models, offered until a session's `initialize` reports the real catalog
/// (a fresh install, or an account that has not run a turn yet). `--model` takes these ids.
fn fallback_models() -> Vec<ModelInfo> {
    use tandem_proto::Effort::*;
    let m = |id: &str, label: &str, efforts: Vec<tandem_proto::Effort>| ModelInfo {
        id: id.into(),
        label: label.into(),
        efforts,
        default_effort: None,
        images: true,
    };
    vec![
        m("claude-fable-5-2", "Fable 5.2", vec![Low, Medium, High]),
        m("claude-opus-5-5", "Opus 5.5", vec![Low, Medium, High]),
        m("claude-sonnet-5-5", "Sonnet 5.5", vec![Low, Medium, High]),
        m("claude-haiku-5-5", "Haiku 5.5", vec![]),
    ]
}

pub(crate) fn ensure_private_dir(dir: &Path) -> std::io::Result<()> {
    use std::os::unix::fs::PermissionsExt;
    std::fs::create_dir_all(dir)?;
    let mode = std::fs::metadata(dir)?.permissions().mode();
    if mode & 0o077 != 0 {
        std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o700))?;
    }
    Ok(())
}

/// Runs a short auxiliary `claude` command and returns its stdout.
async fn run_aux(
    binary: &Path,
    args: &[&str],
    env: &[(std::ffi::OsString, std::ffi::OsString)],
    limit: Duration,
) -> std::io::Result<String> {
    let mut cmd = tokio::process::Command::new(binary);
    cmd.args(args)
        .env_clear()
        .envs(env.iter().map(|(k, v)| (k, v)))
        .stdin(std::process::Stdio::null())
        .kill_on_drop(true);
    let out = tokio::time::timeout(limit, cmd.output())
        .await
        .map_err(|_| std::io::Error::new(std::io::ErrorKind::TimedOut, "timed out"))??;
    let stdout = String::from_utf8_lossy(&out.stdout).into_owned();
    if !out.status.success() && stdout.trim().is_empty() {
        let err = String::from_utf8_lossy(&out.stderr);
        return Err(std::io::Error::other(
            err.lines().last().unwrap_or("failed").to_string(),
        ));
    }
    Ok(stdout)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn versions() {
        assert_eq!(parse_version("2.1.332 (Claude Code)"), Some((2, 1, 332)));
        assert_eq!(parse_version("2.2.0-beta.1"), Some((2, 2, 0)));
        assert_eq!(parse_version("nope"), None);
        assert!(parse_version("2.1.299").unwrap() < MIN_VERSION);
    }

    #[test]
    fn auth_status_parsing() {
        let s = parse_auth_status(&json!({"loggedIn": true, "authMethod": "claude.ai",
            "email": "user@example.com", "orgName": "Example"}));
        assert_eq!(s.state, AuthState::SignedIn);
        assert_eq!(s.identity.as_deref(), Some("user@example.com"));
        let s = parse_auth_status(&json!({"loggedIn": false, "email": "x@y.z"}));
        assert_eq!(s.state, AuthState::SignedOut);
        assert_eq!(s.identity, None);
        let s = parse_auth_status(&json!({"loggedIn": true, "orgName": "Org"}));
        assert_eq!(s.identity.as_deref(), Some("Org"));
    }

    fn fake_claude(dir: &Path, version: &str, mtime_secs: u64) -> PathBuf {
        use std::os::unix::fs::PermissionsExt;
        let bin = dir.join("claude");
        std::fs::write(&bin, format!("#!/bin/sh\necho '{version} (Claude Code)'\n")).unwrap();
        std::fs::set_permissions(&bin, std::fs::Permissions::from_mode(0o755)).unwrap();
        let t = std::time::UNIX_EPOCH + Duration::from_secs(mtime_secs);
        std::fs::File::options()
            .write(true)
            .open(&bin)
            .unwrap()
            .set_modified(t)
            .unwrap();
        bin
    }

    fn account(id: tandem_proto::AccountId) -> AccountInfo {
        AccountInfo {
            account_id: id,
            ..crate::actor::task::default_account(&HarnessRef {
                kind: HarnessKind::Claude,
                agent: None,
            })
        }
    }

    /// An upgraded CLI (new mtime) is re-read, and catalogs of the old version are dropped.
    #[tokio::test]
    async fn catalog_follows_the_installed_version() {
        let dir = tempfile::tempdir().unwrap();
        let mut config = ClaudeConfig::new(dir.path().join("run"));
        config.binary = fake_claude(dir.path(), "2.1.400", 1_000);
        let h = ClaudeHarness::new(config);
        let id = tandem_proto::AccountId::from_parts(0, [1; 10]);
        assert_eq!(h.version().await.unwrap(), "2.1.400");
        let model = |name: &str| ModelInfo {
            id: name.into(),
            label: name.into(),
            efforts: vec![],
            default_effort: None,
            images: false,
        };
        h.catalog
            .lock()
            .insert(("2.1.400".into(), id), (vec![model("old")], vec![]));
        assert_eq!(h.models(&account(id)).await.unwrap()[0].id, "old");
        fake_claude(dir.path(), "2.1.500", 2_000);
        assert_eq!(h.version().await.unwrap(), "2.1.500");
        // No catalog for this version yet: the CLI's aliases stand in.
        assert_eq!(h.models(&account(id)).await.unwrap(), fallback_models());
        assert!(h.catalog.lock().is_empty(), "stale versions are dropped");
        h.catalog
            .lock()
            .insert(("2.1.500".into(), id), (vec![model("new")], vec![]));
        assert_eq!(h.models(&account(id)).await.unwrap()[0].id, "new");
    }

    /// A launch that fails after the MCP config (with bearer tokens) was written deletes it.
    #[tokio::test]
    async fn failed_launch_removes_the_mcp_config() {
        let dir = tempfile::tempdir().unwrap();
        let run = dir.path().join("run");
        let mut config = ClaudeConfig::new(&run);
        config.binary = fake_claude(dir.path(), "2.1.400", 1_000);
        config.launcher = Launcher::Shim {
            binary: dir.path().join("no-such-shim"),
            systemd_scope: false,
            orphan_timeout: Duration::from_secs(1),
        };
        let h = ClaudeHarness::new(config);
        let thread = ThreadId::new();
        let spec = SessionSpec {
            thread_id: thread,
            account: AccountEnv {
                account_id: tandem_proto::AccountId::from_parts(0, [1; 10]),
                home: AccountHome::Default,
                env: vec![],
            },
            cwd: dir.path().to_path_buf(),
            model: None,
            effort: None,
            mode: RuntimeMode::ApprovalRequired,
            interaction: Default::default(),
            mcp: vec![crate::harness::McpEndpoint {
                name: "tandem".into(),
                url: "http://127.0.0.1:1/mcp".into(),
                token_file: dir.path().join("token"),
            }],
            sandbox: Default::default(),
            resume: None,
            fork_at: None,
        };
        assert!(h.open_with(spec, OpenExtras::default()).await.is_err());
        assert!(!spawn::mcp_config_path(&run, thread).exists());
    }

    /// A shim whose buffer overflowed while no daemon was attached resumes past the persisted
    /// offset: the handle says so, so the actor does not cut new text by persisted length.
    #[tokio::test]
    async fn reattach_past_an_overflowed_buffer_reports_the_gap() {
        let dir = tempfile::tempdir().unwrap();
        let socket = dir.path().join("c.sock");
        let child = jsonl_rpc::ChildSpec {
            program: "sh".into(),
            args: vec![
                "-c".into(),
                "i=0; while [ $i -lt 64 ]; do echo '{\"type\":\"noise\"}'; i=$((i+1)); done; sleep 30"
                    .into(),
            ],
            env: vec![],
            cwd: None,
            parent_death_signal: None,
            fd_files: Vec::new(),
        };
        let mut launch = tandem_shim::ShimLaunch::new(
            crate::harness::orphan::tests::shim_binary(),
            &socket,
            child,
        );
        launch.systemd_scope = false;
        launch.replay_bytes = 256;
        launch.start().await.unwrap();
        // Let the child overflow the 256-byte ring.
        tokio::time::sleep(Duration::from_millis(500)).await;
        let h = ClaudeHarness::new(ClaudeConfig::new(dir.path().join("run")));
        let spec = SessionSpec {
            thread_id: ThreadId::new(),
            account: AccountEnv {
                account_id: tandem_proto::AccountId::from_parts(0, [1; 10]),
                home: AccountHome::Default,
                env: vec![],
            },
            cwd: dir.path().to_path_buf(),
            model: None,
            effort: None,
            mode: RuntimeMode::ApprovalRequired,
            interaction: Default::default(),
            mcp: vec![],
            sandbox: Default::default(),
            resume: Some("sid".into()),
            fork_at: None,
        };
        let handle = h
            .reattach(spec, &socket, "sid".into(), Some(0), OpenExtras::default())
            .await
            .unwrap();
        assert!(handle.replay_gap);
        drop(handle);
        crate::harness::orphan::free_shim_socket(&socket, false)
            .await
            .unwrap();
    }

    #[test]
    fn shadow_homes_save_user_rules_through_the_settings_link() {
        let dir = tempfile::tempdir().unwrap();
        let shared = dir.path().join("shared-settings.json");
        std::fs::write(&shared, "{}").unwrap();
        let shadow = dir.path().join("shadow");
        std::fs::create_dir_all(&shadow).unwrap();
        std::os::unix::fs::symlink(&shared, shadow.join("settings.json")).unwrap();
        assert_eq!(
            shared_user_settings(&AccountHome::Shadow(shadow.clone())),
            Some(shared)
        );
        assert_eq!(shared_user_settings(&AccountHome::Default), None);
        let plain = dir.path().join("plain");
        std::fs::create_dir_all(&plain).unwrap();
        std::fs::write(plain.join("settings.json"), "{}").unwrap();
        assert_eq!(shared_user_settings(&AccountHome::Shadow(plain)), None);
    }

    #[test]
    fn caps_claim_only_what_the_driver_does() {
        let c = claude_caps();
        assert!(c.steer && c.stop_task && c.plan_mode && c.set_model_mid_session);
        assert!(c.rollback && c.rollback_by_fork);
        assert!(!c.fork && !c.native_cross_account_resume);
        assert_eq!(c.effective_mode(RuntimeMode::Auto), RuntimeMode::Auto);
    }
}
