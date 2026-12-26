//! Gemini on a Google AI subscription (Pro / Ultra), through Antigravity (SPEC §5).
//!
//! Antigravity's CLI, `agy`, is the supported way to run Google's agent on a personal
//! subscription outside the IDE: `agy acp` is an Agent Client Protocol server over stdio
//! (protocol v1), and the subscription's quota and models ("Gemini 4 Neon", ...) come with
//! it. Reusing Antigravity's OAuth tokens against the backend directly is not allowed, so
//! tandem drives the unmodified binary. The Gemini CLI (`gemini --acp`) would also speak ACP,
//! but its Google sign-in is a separate login; the generic ACP driver can still run it as an
//! `acp` agent.
//!
//! This driver is the ACP driver ([`AcpHarness`]) registered as [`HarnessKind::Gemini`],
//! plus what ACP lacks: an auth check and a model catalog before any session exists
//! ([`probe`]). Sign-in is `agy acp --login` (the accounts service runs it: a URL to open and
//! a code to paste back). Credentials live in the OS keychain and `agy` has no config-dir
//! variable, so Gemini has one account per machine: account 0, on the user's own login.

pub mod probe;

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, Instant};

use futures::future::BoxFuture;
use parking_lot::Mutex;
use tandem_proto::{
    AccountId, AccountInfo, AuthState, HarnessKind, HarnessRef, ModelInfo, ThreadId,
};

use super::acp::{AcpConfig, AcpHarness, AgentSpec, acp_caps, agent_env};
use crate::harness::{
    AccountResolver, AuthStatus, Caps, Harness, HarnessError, SessionHandle, SessionSpec, ShimInfo,
    ShimResume, default_resolver,
};
use crate::pty::PtyService;

/// Agent id for the quirk table (`harness::acp::quirks`: "antigravity").
pub const AGENT_ID: &str = "antigravity";

/// How long a finished probe answers later callers instead of a fresh `agy` (the accounts
/// page asks for status and models together, and several threads open at once).
const PROBE_REUSE: Duration = Duration::from_secs(30);

/// How long a probed catalog is offered before `model.list` probes again.
const CATALOG_TTL: Duration = Duration::from_secs(10 * 60);

/// The ACP agent behind the Gemini harness: `<agy> acp`.
pub fn agent_spec(binary: PathBuf) -> AgentSpec {
    AgentSpec {
        id: AGENT_ID.into(),
        command: binary,
        args: vec!["acp".into()],
        env: Vec::new(),
    }
}

/// What a Gemini session can do before `agy` has answered (its `SessionStarted` refines it).
pub fn gemini_caps() -> Caps {
    Caps {
        effort: true,
        ..acp_caps()
    }
}

/// The Gemini harness's ref (no agent id: it is a kind of its own).
pub fn harness_ref() -> HarnessRef {
    HarnessRef {
        kind: HarnessKind::Gemini,
        agent: None,
    }
}

#[derive(Clone)]
pub struct GeminiConfig {
    /// The ACP driver's config; `kind` is forced to Gemini.
    pub acp: AcpConfig,
    /// Account → home and env, outside sessions (probes).
    pub accounts: AccountResolver,
    /// Empty directory the probe's throwaway session runs in.
    pub probe_dir: PathBuf,
    pub probe_timeout: Duration,
}

impl std::fmt::Debug for GeminiConfig {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("GeminiConfig")
            .field("acp", &self.acp)
            .field("probe_dir", &self.probe_dir)
            .finish_non_exhaustive()
    }
}

impl GeminiConfig {
    pub fn new(binary: PathBuf, pty: Arc<dyn PtyService>, run_dir: PathBuf) -> Self {
        let mut acp = AcpConfig::new(agent_spec(binary), pty);
        acp.run_dir = run_dir.clone();
        Self {
            acp,
            accounts: default_resolver(),
            probe_dir: run_dir.join("probe"),
            probe_timeout: Duration::from_secs(25),
        }
    }
}

pub struct GeminiHarness {
    inner: AcpHarness,
    config: GeminiConfig,
    /// Probed catalogs per account.
    catalog: Mutex<HashMap<AccountId, (Instant, Vec<ModelInfo>)>>,
    /// One probe at a time, and its result for [`PROBE_REUSE`]. Two `agy` processes started
    /// together both refresh an expired Google token and write the shared token file at once;
    /// agy 1.5.25 then reads it back as corrupt ("invalid character '}' after top-level
    /// value") and is signed out until the user signs in again.
    last_probe: tokio::sync::Mutex<HashMap<AccountId, (Instant, probe::Probe)>>,
}

impl std::fmt::Debug for GeminiHarness {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("GeminiHarness")
            .field("config", &self.config)
            .finish_non_exhaustive()
    }
}

impl GeminiHarness {
    pub fn new(mut config: GeminiConfig) -> Self {
        config.acp.kind = HarnessKind::Gemini;
        Self {
            inner: AcpHarness::new(config.acp.clone()),
            config,
            catalog: Mutex::default(),
            last_probe: tokio::sync::Mutex::default(),
        }
    }

    /// The ACP driver underneath (tests, re-attach plumbing).
    pub fn acp(&self) -> &AcpHarness {
        &self.inner
    }

    /// Runs a probe for `account`, recording its catalog when signed in.
    pub async fn probe(&self, account: &AccountInfo) -> Result<probe::Probe, HarnessError> {
        let mut last = self.last_probe.lock().await;
        if let Some((at, p)) = last.get(&account.account_id)
            && at.elapsed() < PROBE_REUSE
        {
            return Ok(p.clone());
        }
        let p = self.probe_now(account).await?;
        // Only a signed-in answer is reused: one taken just before the user signs in must not
        // hide the sign-in. Signed-out probes still run one at a time under the lock. Nor is an
        // empty catalog reused: agy opens a session without models when it cannot reach Google.
        if p.status.state == AuthState::SignedIn && !p.models.is_empty() {
            last.insert(account.account_id, (Instant::now(), p.clone()));
        } else {
            last.remove(&account.account_id);
        }
        Ok(p)
    }

    async fn probe_now(&self, account: &AccountInfo) -> Result<probe::Probe, HarnessError> {
        let env = (self.config.accounts)(account).await?;
        let inherited = crate::user_path::agent_inherited();
        let mut vars = agent_env(&self.config.acp.agent, &env.home, &env.env, &inherited)?;
        crate::accounts::env::resolve_refs(&mut vars)
            .map_err(|e| HarnessError::Unavailable(format!("reading account secrets: {e}")))?;
        let agent = &self.config.acp.agent;
        let p = probe::run(
            &agent.command,
            &agent.args,
            &vars,
            &self.config.probe_dir,
            self.config.probe_timeout,
        )
        .await
        .map_err(HarnessError::Unavailable)?;
        if p.status.state == AuthState::SignedIn && !p.models.is_empty() {
            self.catalog
                .lock()
                .insert(account.account_id, (Instant::now(), p.models.clone()));
        } else if p.status.state == AuthState::SignedOut {
            // The next sign-in may be another Google account.
            self.catalog.lock().remove(&account.account_id);
        }
        Ok(p)
    }

    fn cached(&self, id: AccountId) -> Option<Vec<ModelInfo>> {
        let c = self.catalog.lock();
        c.get(&id)
            .filter(|(at, _)| at.elapsed() < CATALOG_TTL)
            .map(|(_, m)| m.clone())
    }

    /// The last catalog read, however old.
    fn last_known(&self, id: AccountId) -> Option<Vec<ModelInfo>> {
        self.catalog.lock().get(&id).map(|(_, m)| m.clone())
    }
}

impl Harness for GeminiHarness {
    fn harness(&self) -> HarnessRef {
        harness_ref()
    }

    /// ACP's caps, plus effort: `agy acp` always offers a "Thinking Level" config option
    /// (low / medium / high / xhigh on 1.5.25), which the session sets from the selection.
    fn capabilities(&self, _account: &AccountInfo) -> Caps {
        gemini_caps()
    }

    /// `agy` resolved to a file (the accounts config resolves bare names on the user's PATH;
    /// an unresolved bare name means it was not found).
    fn installed(&self) -> bool {
        let bin = &self.config.acp.agent.command;
        bin.is_absolute() && bin.is_file()
    }

    fn open(&self, spec: SessionSpec) -> BoxFuture<'_, Result<SessionHandle, HarnessError>> {
        self.inner.open(spec)
    }

    fn auth_status(
        &self,
        account: &AccountInfo,
    ) -> BoxFuture<'_, Result<AuthStatus, HarnessError>> {
        let account = account.clone();
        Box::pin(async move { Ok(self.probe(&account).await?.status) })
    }

    /// The account's catalog from a probe (cached for [`CATALOG_TTL`]). Signed out, or
    /// `agy` missing, there is nothing to offer: the model ids are the account's, not ours to
    /// guess, and a running session reports them in `SessionStarted` anyway. Signed in but
    /// without models (agy could not reach Google), the last known catalog stands in.
    fn models(&self, account: &AccountInfo) -> BoxFuture<'_, Result<Vec<ModelInfo>, HarnessError>> {
        let account = account.clone();
        Box::pin(async move {
            if let Some(m) = self.cached(account.account_id) {
                return Ok(m);
            }
            let p = self.probe(&account).await?;
            if p.models.is_empty() && p.status.state == AuthState::SignedIn {
                return Ok(self.last_known(account.account_id).unwrap_or_default());
            }
            Ok(p.models)
        })
    }

    fn shim_info(&self, thread: ThreadId) -> Option<ShimInfo> {
        self.inner.shim_info(thread)
    }

    fn reattach(
        &self,
        spec: SessionSpec,
        from: ShimResume,
    ) -> BoxFuture<'_, Result<SessionHandle, HarnessError>> {
        Harness::reattach(&self.inner, spec, from)
    }
}

#[cfg(test)]
mod tests;
