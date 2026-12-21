//! ACP driver (SPEC §5, R3 §3): any Agent Client Protocol agent over stdio, one process per
//! session. Wire types are declared locally in `types`; the JSON-RPC loop is `jsonl-rpc`.
//! Client `fs/*` is confined to the worktree ([`fs`]) and `terminal/*` runs on the daemon's
//! [`PtyService`] ([`terminal`]). Agent differences live in the audited [`quirks`] table.

pub mod fixture;
pub mod fs;
pub mod quirks;
pub mod session;
pub mod terminal;
pub mod types;

use std::collections::HashMap;
use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use futures::future::BoxFuture;
use jsonl_rpc::{ChildIo, ChildSpec, Signal};
use parking_lot::Mutex;
use tandem_proto::{AccountInfo, HarnessKind, HarnessRef, RuntimeMode, ThreadId};

use self::session::{Persisted, PersistedState, Reattach, SessionInit, SessionOptions};
pub use super::claude::Launcher;
use super::claude::session::Tap;
use super::claude::spawn::ENV_ALLOWLIST;
use super::codex::tap_io;
use crate::harness::{
    AccountHome, Caps, Harness, HarnessError, SessionEnd, SessionHandle, SessionSpec,
};
use crate::pty::PtyService;

/// How to start one ACP agent.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AgentSpec {
    /// Agent id (`HarnessRef.agent`, quirk lookup).
    pub id: String,
    pub command: PathBuf,
    pub args: Vec<String>,
    /// Extra environment (API-key variables etc. come from the account, not here).
    pub env: Vec<(String, String)>,
}

pub type IoFactory = Arc<dyn Fn(&ChildSpec) -> std::io::Result<ChildIo> + Send + Sync>;

#[derive(Clone)]
pub struct AcpConfig {
    pub agent: AgentSpec,
    pub pty: Arc<dyn PtyService>,
    /// Direct child (dies with the daemon) or under `tandem-shim` (survives restarts,
    /// SPEC §4.4), as for Claude and Codex.
    pub launcher: Launcher,
    /// 0700 directory for shim sockets and logs.
    pub run_dir: PathBuf,
    pub session: SessionOptions,
    /// Tests and replay: produce the agent's I/O instead of spawning it.
    pub io_factory: Option<IoFactory>,
    /// Records every frame (fixtures).
    pub tap: Option<Arc<dyn Tap>>,
    /// The OS sandbox agents launch in (SPEC §10.6); `None` launches unsandboxed.
    pub sandbox: crate::sandbox::SandboxHook,
    /// What the driver registers as: `Acp` + the agent id, or a first-class kind that runs on
    /// this driver (Gemini through `agy acp`), which carries no agent id.
    pub kind: HarnessKind,
}

impl std::fmt::Debug for AcpConfig {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("AcpConfig")
            .field("agent", &self.agent)
            .field("session", &self.session)
            .finish_non_exhaustive()
    }
}

impl AcpConfig {
    pub fn new(agent: AgentSpec, pty: Arc<dyn PtyService>) -> Self {
        Self {
            agent,
            pty,
            launcher: Launcher::Direct,
            run_dir: std::env::temp_dir().join("tandem-acp"),
            session: SessionOptions::default(),
            io_factory: None,
            tap: None,
            sandbox: None,
            kind: HarnessKind::Acp,
        }
    }

    /// The `HarnessRef` sessions, accounts and spawns of this driver carry.
    pub fn harness_ref(&self) -> HarnessRef {
        HarnessRef {
            kind: self.kind,
            agent: (self.kind == HarnessKind::Acp).then(|| self.agent.id.clone()),
        }
    }
}

/// What an ACP agent can do before we have talked to it. `steer` is the driver's cancel +
/// re-prompt (ACP has no native steer).
/// `SessionStarted` refines `images`,
/// `mcp_http` and `plan_mode` from the agent's `initialize`. Modes are all enforceable because
/// tandem itself gates permissions, `fs/*` and `terminal/*` by the turn cap.
pub fn acp_caps() -> Caps {
    Caps {
        fork: false,
        rollback: false,
        steer: true,
        plan_mode: false,
        images: false,
        mcp_http: false,
        native_cross_account_resume: false,
        set_model_mid_session: true,
        effort: false,
        stop_task: false,
        rollback_by_fork: false,
        modes: RuntimeMode::ALL.to_vec(),
    }
}

/// Adds `TANDEM_THREAD_ID`, by which port detection (SPEC §8) maps a listening process to its
/// thread.
fn with_thread_id(mut env: Vec<(String, String)>, thread: ThreadId) -> Vec<(String, String)> {
    let key = crate::pty::manager::ENV_THREAD_ID;
    env.retain(|(k, _)| k != key);
    env.push((key.to_owned(), thread.to_string()));
    env
}

/// The environment an agent (and its terminals) inherit: the shared allowlist, the agent's own
/// variables, and the shadow home's config-dir variable from the quirk table.
pub fn agent_env(
    agent: &AgentSpec,
    home: &AccountHome,
    account_env: &[(String, String)],
    inherited: &[(OsString, OsString)],
) -> Result<Vec<(String, String)>, HarnessError> {
    let mut env: Vec<(String, String)> = inherited
        .iter()
        .filter_map(|(k, v)| Some((k.to_str()?.to_owned(), v.to_str()?.to_owned())))
        .filter(|(k, _)| ENV_ALLOWLIST.contains(&k.as_str()) || k.starts_with("LC_"))
        .collect();
    let mut set = |k: &str, v: &str| {
        env.retain(|(ek, _)| ek != k);
        env.push((k.to_owned(), v.to_owned()));
    };
    for (k, v) in agent.env.iter().chain(account_env) {
        set(k, v);
    }
    if let AccountHome::Shadow(dir) = home {
        let q = quirks::lookup(&agent.id);
        let Some(var) = q.home_env else {
            return Err(HarnessError::Unsupported(
                "this ACP agent has no config-dir variable in the quirk table, so it cannot use a shadow home",
            ));
        };
        set(var, &dir.display().to_string());
    }
    Ok(env)
}

pub struct AcpHarness {
    config: AcpConfig,
    /// Live shim-held sessions; an entry goes when its session task ends (review A7).
    shims: Arc<Mutex<HashMap<ThreadId, AcpShimSession>>>,
}

/// A shim-run agent session: what to persist to re-attach after a daemon restart.
#[derive(Debug, Clone)]
pub struct AcpShimSession {
    pub socket: PathBuf,
    state: PersistedState,
    pub shim_pid: u32,
    pub child_pid: u32,
}

impl AcpShimSession {
    /// Session id, `initialize` result and stdout offset as of now.
    pub fn snapshot(&self) -> Persisted {
        self.state.lock().clone()
    }
}

impl std::fmt::Debug for AcpHarness {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("AcpHarness")
            .field("agent", &self.config.agent)
            .finish_non_exhaustive()
    }
}

/// The sandbox side of a session start: the spec its terminals run in and the warning to show
/// when the agent runs without one.
#[derive(Debug, Default)]
struct StartSandbox {
    terminals: Option<Arc<crate::sandbox::TerminalSandbox>>,
    warning: Option<String>,
}

impl AcpHarness {
    pub fn new(config: AcpConfig) -> Self {
        Self {
            config,
            shims: Arc::default(),
        }
    }

    /// Shim state of a live session (persist [`AcpShimSession::snapshot`] and the socket).
    pub fn shim_session(&self, thread: ThreadId) -> Option<AcpShimSession> {
        self.shims.lock().get(&thread).cloned()
    }

    /// Re-attaches to an agent whose shim outlived a daemon restart, from a persisted
    /// [`Persisted`] snapshot. The agent keeps its connection and session; a turn that was
    /// running is cancelled (see `session::Session::reattached`).
    pub async fn reattach(
        &self,
        spec: SessionSpec,
        socket: &Path,
        persisted: Persisted,
    ) -> Result<SessionHandle, HarnessError> {
        let (Some(session_id), Some(initialize)) =
            (persisted.session_id.clone(), persisted.initialize.clone())
        else {
            return Err(HarnessError::Protocol(
                "the agent session never started; nothing to re-attach".into(),
            ));
        };
        let attached = tandem_shim::attach(socket, Some(persisted.offset)).await?;
        crate::sandbox::register(
            attached.hello.shim_pid,
            crate::sandbox::SpawnKind::Shim,
            Some(spec.thread_id),
            Some(self.harness_ref()),
        );
        let replay_gap = attached.hello.gap.is_some();
        let state: PersistedState = Arc::new(Mutex::new(Persisted {
            offset: attached.io.stdout_offset,
            ..persisted
        }));
        self.shims.lock().insert(
            spec.thread_id,
            AcpShimSession {
                socket: socket.to_path_buf(),
                state: state.clone(),
                shim_pid: attached.hello.shim_pid,
                child_pid: attached.hello.child_pid,
            },
        );
        let reattach = Reattach {
            session_id,
            initialize,
        };
        // The agent kept the spec it was started with; its terminals get the same one.
        let terminals = match &self.config.launcher {
            Launcher::Shim { binary, .. } => {
                crate::sandbox::TerminalSandbox::for_socket(socket, binary).map(Arc::new)
            }
            Launcher::Direct => None,
        };
        let mut handle = self.start_sandboxed(
            spec,
            attached.io,
            Some(state),
            Some(reattach),
            StartSandbox {
                terminals,
                warning: None,
            },
        )?;
        handle.replay_gap = replay_gap;
        Ok(handle)
    }

    /// Runs a re-attached session over `io` (tests drive this with in-memory I/O).
    pub fn reattach_io(
        &self,
        spec: SessionSpec,
        io: ChildIo,
        reattach: Reattach,
    ) -> Result<SessionHandle, HarnessError> {
        self.start(spec, io, None, Some(reattach))
    }

    fn harness_ref(&self) -> HarnessRef {
        self.config.harness_ref()
    }

    pub async fn open_session(&self, spec: SessionSpec) -> Result<SessionHandle, HarnessError> {
        let inherited = crate::user_path::agent_inherited();
        let env = agent_env(
            &self.config.agent,
            &spec.account.home,
            &spec.account.env,
            &inherited,
        )?;
        let env = with_thread_id(env, spec.thread_id);
        // Secret references resolve for the agent process only, never for its terminals.
        let mut child_env = env.clone();
        crate::accounts::env::resolve_refs(&mut child_env)
            .map_err(|e| HarnessError::Unavailable(format!("reading account secrets: {e}")))?;
        let child = ChildSpec {
            program: self.config.agent.command.clone().into_os_string(),
            args: self.config.agent.args.iter().map(Into::into).collect(),
            env: child_env
                .iter()
                .map(|(k, v)| (k.into(), v.into()))
                .collect(),
            cwd: Some(spec.cwd.clone()),
            parent_death_signal: None,
            fd_files: Vec::new(),
        };
        let mut persist = None;
        let mut terminal_sandbox = None;
        let mut sandbox_warning = None;
        let io = match (&self.config.io_factory, &self.config.launcher) {
            (Some(f), _) => f(&child)?,
            (None, Launcher::Direct) => {
                sandbox_warning = crate::sandbox::check_direct_launch(&self.config.sandbox).await?;
                let mut child = child;
                child.parent_death_signal = Some(Signal::Terminate.raw());
                let p = crate::sandbox::spawn_direct(
                    &child,
                    Some(spec.thread_id),
                    Some(self.harness_ref()),
                )?;
                p.io
            }
            (
                None,
                Launcher::Shim {
                    binary,
                    systemd_scope,
                    orphan_timeout,
                },
            ) => {
                let dir = self.config.run_dir.join("shims");
                super::claude::ensure_private_dir(&dir)?;
                let socket = dir.join(format!("acp-{}.sock", spec.thread_id));
                let ours = self.shims.lock().contains_key(&spec.thread_id);
                super::orphan::free_shim_socket(&socket, ours).await?;
                let mut launch = tandem_shim::ShimLaunch::new(binary, &socket, child);
                launch.systemd_scope = *systemd_scope;
                launch.orphan_timeout = *orphan_timeout;
                launch.log = Some(dir.join(format!("acp-{}.log", spec.thread_id)));
                // The agent's own login: Claude Code ACP and Codex ACP read the default homes'.
                let own = match quirks::lookup(&self.config.agent.id).home_env {
                    Some("CLAUDE_CONFIG_DIR") => crate::sandbox::OwnLogin::Claude,
                    Some("CODEX_HOME") => crate::sandbox::OwnLogin::Codex,
                    _ => crate::sandbox::OwnLogin::Neither,
                };
                sandbox_warning = crate::sandbox::prepare_shim_launch(
                    &self.config.sandbox,
                    &mut launch,
                    crate::sandbox::LaunchRequest {
                        own,
                        home: &spec.account.home,
                        cwd: Some(&spec.cwd),
                        readable: Vec::new(),
                        account_wide: false,
                    },
                )
                .await?;
                terminal_sandbox =
                    crate::sandbox::TerminalSandbox::for_launch(&launch, binary).map(Arc::new);
                crate::sandbox::start_shim(&launch, Some(spec.thread_id), Some(self.harness_ref()))
                    .await?;
                let attached = tandem_shim::attach(&socket, None).await?;
                crate::sandbox::register(
                    attached.hello.shim_pid,
                    crate::sandbox::SpawnKind::Shim,
                    Some(spec.thread_id),
                    Some(self.harness_ref()),
                );
                let state: PersistedState = Arc::default();
                self.shims.lock().insert(
                    spec.thread_id,
                    AcpShimSession {
                        socket,
                        state: state.clone(),
                        shim_pid: attached.hello.shim_pid,
                        child_pid: attached.hello.child_pid,
                    },
                );
                persist = Some(state);
                attached.io
            }
        };
        let sandbox = StartSandbox {
            terminals: terminal_sandbox,
            warning: sandbox_warning,
        };
        self.start_with_env(spec, io, persist, None, env, sandbox)
    }

    fn start(
        &self,
        spec: SessionSpec,
        io: ChildIo,
        persist: Option<PersistedState>,
        reattach: Option<Reattach>,
    ) -> Result<SessionHandle, HarnessError> {
        self.start_sandboxed(spec, io, persist, reattach, StartSandbox::default())
    }

    fn start_sandboxed(
        &self,
        spec: SessionSpec,
        io: ChildIo,
        persist: Option<PersistedState>,
        reattach: Option<Reattach>,
        sandbox: StartSandbox,
    ) -> Result<SessionHandle, HarnessError> {
        let inherited = crate::user_path::agent_inherited();
        let env = agent_env(
            &self.config.agent,
            &spec.account.home,
            &spec.account.env,
            &inherited,
        )?;
        let env = with_thread_id(env, spec.thread_id);
        self.start_with_env(spec, io, persist, reattach, env, sandbox)
    }

    fn start_with_env(
        &self,
        spec: SessionSpec,
        io: ChildIo,
        persist: Option<PersistedState>,
        reattach: Option<Reattach>,
        env: Vec<(String, String)>,
        sandbox: StartSandbox,
    ) -> Result<SessionHandle, HarnessError> {
        let io = match &self.config.tap {
            Some(tap) => tap_io(io, tap.clone()),
            None => io,
        };
        let caps = acp_caps();
        let (handle, end): (SessionHandle, SessionEnd) = SessionHandle::pair(caps.clone());
        if let Some(message) = sandbox.warning {
            // SPEC §10.6: running unsandboxed is never silent.
            let _ = end.events.try_send(super::AdapterEvent::Notice {
                level: tandem_proto::NoticeLevel::Warning,
                message,
            });
        }
        let init = SessionInit {
            thread: spec.thread_id,
            agent: self.config.agent.id.clone(),
            cwd: spec.cwd.clone(),
            model: spec.model.clone(),
            effort: spec.effort,
            mode: spec.mode,
            interaction: spec.interaction,
            mcp: spec.mcp.clone(),
            resume: spec.resume.clone(),
            pty: self.config.pty.clone(),
            // Terminals get the agent's environment minus secret references (review A4); the
            // PTY layer filters again.
            terminal_env: env
                .into_iter()
                .filter(|(k, _)| !k.starts_with("TANDEM_SECRET_"))
                .collect(),
            terminal_sandbox: sandbox.terminals,
            caps,
            persist,
            reattach,
        };
        let pid = io.control.pid();
        let opts = self.config.session.clone();
        let shims = self.shims.clone();
        let thread = spec.thread_id;
        let mine = init.persist.clone();
        tokio::spawn(async move {
            session::run(io, end, init, opts).await;
            // The session is over: its shim is no longer ours (review A7).
            if let Some(mine) = mine {
                let mut map = shims.lock();
                if map
                    .get(&thread)
                    .is_some_and(|s| Arc::ptr_eq(&s.state, &mine))
                {
                    map.remove(&thread);
                }
            }
        });
        Ok(handle.with_pid(pid))
    }
}

impl Harness for AcpHarness {
    fn harness(&self) -> HarnessRef {
        self.config.harness_ref()
    }

    fn capabilities(&self, _account: &AccountInfo) -> Caps {
        acp_caps()
    }

    fn open(&self, spec: SessionSpec) -> BoxFuture<'_, Result<SessionHandle, HarnessError>> {
        Box::pin(self.open_session(spec))
    }

    /// The persisted offset is the connection reader's position when the driver took its
    /// latest message, which can run ahead of the messages it has handled (see the
    /// Integration notes in M0-INTERFACES.md).
    fn shim_info(&self, thread: ThreadId) -> Option<crate::harness::ShimInfo> {
        let s = self.shims.lock().get(&thread).cloned()?;
        let state = s.state.clone();
        Some(crate::harness::ShimInfo {
            socket: s.socket,
            shim_pid: s.shim_pid,
            child_pid: s.child_pid,
            snapshot: Arc::new(move || {
                let p = state.lock().clone();
                crate::harness::ShimSnapshot {
                    offset: p.offset,
                    native_session_id: p.session_id.clone(),
                    driver: serde_json::json!({ "initialize": p.initialize }),
                }
            }),
        })
    }

    fn reattach(
        &self,
        spec: SessionSpec,
        from: crate::harness::ShimResume,
    ) -> BoxFuture<'_, Result<SessionHandle, HarnessError>> {
        Box::pin(async move {
            let persisted = Persisted {
                session_id: from.native_session_id.clone(),
                initialize: from
                    .driver
                    .get("initialize")
                    .filter(|v| !v.is_null())
                    .cloned(),
                offset: from.offset,
            };
            AcpHarness::reattach(self, spec, &from.socket, persisted).await
        })
    }
}

#[cfg(test)]
mod tests;
