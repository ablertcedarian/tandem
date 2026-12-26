//! The account manager: accounts persisted in the store (plus a synthesized account 0 per
//! harness), the environment each session spawns with, sign-in flows any client can answer,
//! identity checks, usage meters and single-writer session leases (SPEC §6).
//!
//! Locking: one std mutex over in-memory state, never held across an await. Slow work (login
//! CLIs, status checks, materialization) runs outside it.

use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::sync::{Arc, Mutex, OnceLock, PoisonError};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use tandem_proto::{
    AccountId, AccountInfo, AccountKind, AuthState, ErrorCode, HarnessKind, HarnessRef, RpcError,
    ShellChange, SignInChallenge, SignInMethod, SignInState, ThreadId, UsageSnapshot,
};
use tandem_store::{AccountRow, CommitBatch, ProjectionOp, Store};
use tokio::sync::{mpsc, oneshot, watch};

use super::env::{resolve, secret_fd_entry};
use super::lease::{LeaseGuard, Leases};
use super::links::{Report, mkdir_private, summary};
use super::signin::{LoginKind, LoginProcess, RunEnd, codex_api_key_login};
use super::usage::Meter;
use super::watch::HomeWatcher;
use super::{
    AccountsConfig, claude_home, codex_home, default_account_id, identity, is_default_alias,
};
use crate::harness::{
    AccountEnv, AccountHome, AdapterEvent, AuthStatus, HarnessError, TurnOutcome,
};
use crate::hub::ShellHub;

const MAX_LABEL: usize = 64;
/// How long `sign_in_complete` waits for the CLI after a pasted code.
const PASTE_WAIT: Duration = Duration::from_secs(60);
/// How long `sign_in_complete` waits on a device-code flow the user says they finished.
const DEVICE_WAIT: Duration = Duration::from_secs(30);

fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_millis() as u64)
}

fn err(code: ErrorCode, message: impl Into<String>) -> RpcError {
    RpcError::new(code, message)
}

fn internal(e: impl std::fmt::Display) -> RpcError {
    err(ErrorCode::Internal, crate::daemon::internal_message(e))
}

/// What a session spawns with: the account's environment and, when it resumes a native
/// session, the lease on that session id (hold it until the process is gone).
#[derive(Debug)]
pub struct SessionAccount {
    pub env: AccountEnv,
    pub lease: Option<LeaseGuard>,
}

#[derive(Debug, Clone)]
struct Record {
    row: AccountRow,
    /// Has a row in the store (account 0 has none until something about it changes).
    stored: bool,
    checked_ms: Option<u64>,
}

#[derive(Debug)]
struct Flow {
    challenge: SignInChallenge,
    method: SignInMethod,
    state: SignInState,
    codes: Option<mpsc::Sender<String>>,
    cancel: Option<oneshot::Sender<()>>,
    done: watch::Sender<Option<SignInState>>,
}

#[derive(Debug, Default)]
struct State {
    records: Vec<Record>,
    flows: HashMap<AccountId, Flow>,
    meters: HashMap<AccountId, Meter>,
    /// The last run of a thread hit a usage limit on this account.
    thread_limits: HashMap<ThreadId, (AccountId, Option<u64>)>,
    resumes: HashMap<ThreadId, (u64, tokio::task::AbortHandle)>,
    /// Threads with a live (or opening) session, by account.
    live: HashMap<ThreadId, AccountId>,
    refreshing: HashSet<AccountId>,
}

impl State {
    fn record(&self, id: AccountId) -> Option<&Record> {
        self.records.iter().find(|r| r.row.info.account_id == id)
    }

    fn record_mut(&mut self, id: AccountId) -> Option<&mut Record> {
        self.records
            .iter_mut()
            .find(|r| r.row.info.account_id == id)
    }
}

pub struct Accounts {
    cfg: AccountsConfig,
    store: Store,
    shell: Arc<ShellHub>,
    harnesses: Vec<HarnessRef>,
    loaded: tokio::sync::OnceCell<()>,
    state: Mutex<State>,
    leases: Arc<Leases>,
    watcher: OnceLock<Option<HomeWatcher>>,
    signin_lock: tokio::sync::Mutex<()>,
    /// Account secrets at rest (opened with the accounts, [`Accounts::ensure_loaded`]).
    vault: OnceLock<Arc<super::vault::Vault>>,
    /// Told when a thread's run ends at a usage limit (the daemon's auto-switch).
    limit_hook: OnceLock<tokio::sync::mpsc::UnboundedSender<(ThreadId, AccountId)>>,
}

impl std::fmt::Debug for Accounts {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Accounts")
            .field("state_root", &self.cfg.state_root)
            .finish_non_exhaustive()
    }
}

impl Accounts {
    /// `harnesses`: the drivers registered on this daemon; Claude and Codex always get an
    /// account 0 as well.
    pub fn new(
        cfg: AccountsConfig,
        store: Store,
        shell: Arc<ShellHub>,
        harnesses: Vec<HarnessRef>,
    ) -> Arc<Self> {
        Arc::new(Self {
            cfg,
            store,
            shell,
            harnesses,
            loaded: tokio::sync::OnceCell::new(),
            state: Mutex::default(),
            leases: Arc::default(),
            watcher: OnceLock::new(),
            signin_lock: tokio::sync::Mutex::new(()),
            vault: OnceLock::new(),
            limit_hook: OnceLock::new(),
        })
    }

    pub fn config(&self) -> &AccountsConfig {
        &self.cfg
    }

    pub fn leases(&self) -> &Arc<Leases> {
        &self.leases
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    async fn ensure_loaded(&self) -> Result<(), RpcError> {
        self.loaded
            .get_or_try_init(|| async {
                let rows = self.store.accounts().await.map_err(internal)?;
                // SPEC §10.6: account secrets live in the Secret Service when one answers.
                let wanted: Vec<(AccountId, &'static str)> = rows
                    .iter()
                    .filter(|r| r.info.harness.kind == HarnessKind::Claude)
                    .flat_map(|r| secret_names().map(|n| (r.info.account_id, n)))
                    .collect();
                let (backend, root, env) = (
                    self.cfg.secret_backend.clone(),
                    self.cfg.state_root.clone(),
                    self.cfg.base_env.clone(),
                );
                let vault = tokio::task::spawn_blocking(move || {
                    let v = super::vault::Vault::open(&backend, &root, &env);
                    v.load(&wanted);
                    v
                })
                .await
                .map_err(internal)?;
                tracing::debug!(backend = vault.label(), "account secrets");
                let _ = self.vault.set(Arc::new(vault));
                let mut records: Vec<Record> = rows
                    .into_iter()
                    .map(|row| Record {
                        row,
                        stored: true,
                        checked_ms: None,
                    })
                    .collect();
                let mut harnesses = vec![
                    HarnessRef {
                        kind: HarnessKind::Claude,
                        agent: None,
                    },
                    HarnessRef {
                        kind: HarnessKind::Codex,
                        agent: None,
                    },
                ];
                for h in &self.harnesses {
                    if !harnesses.contains(h) {
                        harnesses.push(h.clone());
                    }
                }
                for (i, h) in harnesses.into_iter().enumerate() {
                    let id = default_account_id(&h);
                    if records.iter().any(|r| r.row.info.account_id == id) {
                        continue;
                    }
                    records.insert(
                        i.min(records.len()),
                        Record {
                            row: AccountRow {
                                info: AccountInfo {
                                    account_id: id,
                                    harness: h,
                                    label: "default".into(),
                                    kind: AccountKind::Subscription,
                                    auth: AuthState::Unknown,
                                    identity: None,
                                    is_default: true,
                                },
                                home: None,
                                created_ms: 0,
                            },
                            stored: false,
                            checked_ms: None,
                        },
                    );
                }
                self.lock().records = records;
                Ok::<(), RpcError>(())
            })
            .await
            .map(|_| ())
    }

    fn row(&self, id: AccountId) -> Result<AccountRow, RpcError> {
        self.lock()
            .record(id)
            .map(|r| r.row.clone())
            .ok_or_else(|| err(ErrorCode::NotFound, "no such account"))
    }

    /// The stored or synthesized info of `id`, once loaded. The zero id is the default
    /// account of `harness`, or of the first registered harness when none is given.
    pub async fn info(&self, id: AccountId) -> Result<AccountInfo, RpcError> {
        self.info_for(id, None).await
    }

    /// [`Self::info`] with the harness the zero-id alias resolves against.
    pub async fn info_for(
        &self,
        id: AccountId,
        harness: Option<&HarnessRef>,
    ) -> Result<AccountInfo, RpcError> {
        self.ensure_loaded().await?;
        let id = match harness.or(self.harnesses.first()) {
            Some(h) if is_default_alias(id) => default_account_id(h),
            _ => id,
        };
        Ok(self.row(id)?.info)
    }

    async fn persist(&self, row: AccountRow) -> Result<(), RpcError> {
        self.store
            .commit(CommitBatch {
                projection_ops: vec![ProjectionOp::UpsertAccount(row.clone())],
                ..CommitBatch::default()
            })
            .await
            .map_err(|_| err(ErrorCode::Unavailable, "store writer stopped"))?
            .map_err(internal)?;
        if let Some(r) = self.lock().record_mut(row.info.account_id) {
            r.stored = true;
        }
        self.shell
            .publish(ShellChange::AccountUpsert { account: row.info });
        Ok(())
    }

    /// Applies an auth/identity change in memory and persists it when it changed.
    async fn set_auth(
        &self,
        id: AccountId,
        auth: AuthState,
        identity: Option<Option<String>>,
    ) -> Result<AccountInfo, RpcError> {
        let changed = {
            let mut st = self.lock();
            let r = st
                .record_mut(id)
                .ok_or_else(|| err(ErrorCode::NotFound, "no such account"))?;
            r.checked_ms = Some(now_ms());
            let before = r.row.info.clone();
            r.row.info.auth = auth;
            if let Some(identity) = identity {
                r.row.info.identity = identity;
            }
            (r.row.info != before).then(|| r.row.clone())
        };
        match changed {
            Some(row) => {
                let info = row.info.clone();
                self.persist(row).await?;
                Ok(info)
            }
            None => Ok(self.row(id)?.info),
        }
    }

    // ---- RPCs

    pub async fn list(self: &Arc<Self>) -> Result<Vec<AccountInfo>, RpcError> {
        self.ensure_loaded().await?;
        let (infos, stale) = {
            let st = self.lock();
            let now = now_ms();
            let stale: Vec<AccountId> = match self.cfg.auto_refresh {
                Some(ttl) => st
                    .records
                    .iter()
                    .filter(|r| {
                        r.checked_ms
                            .is_none_or(|t| now.saturating_sub(t) > ttl.as_millis() as u64)
                    })
                    .map(|r| r.row.info.account_id)
                    .collect(),
                None => Vec::new(),
            };
            (
                st.records.iter().map(|r| r.row.info.clone()).collect(),
                stale,
            )
        };
        for id in stale {
            let this = self.clone();
            tokio::spawn(async move {
                if let Err(e) = this.refresh(id).await {
                    tracing::debug!(account = %id, error = %e.message, "auth status check failed");
                }
            });
        }
        Ok(infos)
    }

    pub async fn add(
        self: &Arc<Self>,
        harness: HarnessRef,
        label: String,
        kind: AccountKind,
    ) -> Result<AccountInfo, RpcError> {
        self.ensure_loaded().await?;
        let label = label.trim().to_owned();
        if label.is_empty()
            || label.chars().count() > MAX_LABEL
            || label.chars().any(char::is_control)
        {
            return Err(err(
                ErrorCode::InvalidArgument,
                format!("label must be 1-{MAX_LABEL} printable characters"),
            ));
        }
        match (harness.kind, kind) {
            (HarnessKind::Acp, _) if harness.agent.is_none() => {
                return Err(err(
                    ErrorCode::InvalidArgument,
                    "ACP accounts name an agent",
                ));
            }
            // The quirk table has a config-dir variable for only two agents; for any other a
            // second ACP account would silently run on account 0's login, and ACP has no
            // identity check to catch it.
            (HarnessKind::Acp, _) if !self.cfg.extra_acp_accounts => {
                return Err(err(
                    ErrorCode::Unimplemented,
                    "extra ACP agent accounts are not supported yet; ACP agents run on their \
                     own login (account 0)",
                ));
            }
            // `agy` keeps one Google login in the OS keychain and has no config-dir variable,
            // so a second Gemini account would silently share account 0's.
            (HarnessKind::Gemini, _) if !self.cfg.extra_acp_accounts => {
                return Err(err(
                    ErrorCode::Unimplemented,
                    "Gemini runs on this machine's Antigravity sign-in (the default account); \
                     a second Gemini account is not supported",
                ));
            }
            (HarnessKind::Gemini, k) if k != AccountKind::Subscription => {
                return Err(err(
                    ErrorCode::Unsupported,
                    "Gemini accounts are Google AI subscriptions signed in through Antigravity",
                ));
            }
            (_, AccountKind::Gateway) => {
                return Err(err(
                    ErrorCode::Unimplemented,
                    "gateway accounts are not implemented yet",
                ));
            }
            (h, AccountKind::HeadlessToken) if h != HarnessKind::Claude => {
                return Err(err(
                    ErrorCode::Unsupported,
                    "headless tokens exist for Claude only (claude setup-token)",
                ));
            }
            _ => {}
        }
        if self
            .lock()
            .records
            .iter()
            .any(|r| r.row.info.harness == harness && r.row.info.label == label)
        {
            return Err(err(
                ErrorCode::Conflict,
                "an account with this label already exists for that agent",
            ));
        }
        let account_id = AccountId::new();
        let harness_kind = harness.kind;
        let home = self.cfg.shadow_home(harness.kind, account_id);
        if let Some(home) = &home {
            self.materialize(harness.kind, home.clone())
                .await
                .map_err(|e| internal(format!("creating the account home failed: {e}")))?;
        }
        let row = AccountRow {
            info: AccountInfo {
                account_id,
                harness,
                label,
                kind,
                // tandem cannot check ACP agents' logins yet.
                auth: if harness_kind == HarnessKind::Acp {
                    AuthState::Unknown
                } else {
                    AuthState::SignedOut
                },
                identity: None,
                is_default: false,
            },
            home: home.map(|p| p.to_string_lossy().into_owned()),
            created_ms: now_ms(),
        };
        self.lock().records.push(Record {
            row: row.clone(),
            stored: false,
            checked_ms: None,
        });
        if let Err(e) = self.persist(row.clone()).await {
            self.lock()
                .records
                .retain(|r| r.row.info.account_id != account_id);
            return Err(e);
        }
        Ok(row.info)
    }

    pub async fn remove(&self, id: AccountId) -> Result<(), RpcError> {
        self.ensure_loaded().await?;
        let (row, flow_cancel) = {
            let mut st = self.lock();
            let row = st
                .record(id)
                .ok_or_else(|| err(ErrorCode::NotFound, "no such account"))?
                .row
                .clone();
            if row.info.is_default {
                return Err(err(
                    ErrorCode::Conflict,
                    "this is the agent's own login on this machine and cannot be removed",
                ));
            }
            if st.live.values().any(|a| *a == id) {
                return Err(err(
                    ErrorCode::Conflict,
                    "the account has a live session; stop its threads first",
                ));
            }
            let cancel = st.flows.remove(&id).and_then(|mut f| f.cancel.take());
            (row, cancel)
        };
        if let Some(c) = flow_cancel {
            let _ = c.send(());
        }
        self.store
            .commit(CommitBatch {
                projection_ops: vec![ProjectionOp::RemoveAccount { account_id: id }],
                ..CommitBatch::default()
            })
            .await
            .map_err(|_| err(ErrorCode::Unavailable, "store writer stopped"))?
            .map_err(internal)?;
        {
            let mut st = self.lock();
            st.records.retain(|r| r.row.info.account_id != id);
            st.meters.remove(&id);
            st.thread_limits.retain(|_, (a, _)| *a != id);
        }
        if let Some(home) = row.home.map(PathBuf::from) {
            if let Some(Some(w)) = self.watcher.get() {
                w.unwatch(&home);
            }
            // Removes links themselves, never their targets.
            let _ = tokio::task::spawn_blocking(move || std::fs::remove_dir_all(home)).await;
        }
        let files: Vec<(&'static str, PathBuf)> = secret_names()
            .into_iter()
            .map(|n| (n, self.secret_path(id, n)))
            .collect();
        match self.vault.get().cloned() {
            Some(v) => {
                let _ = tokio::task::spawn_blocking(move || {
                    for (name, file) in files {
                        v.remove(id, name, &file);
                    }
                })
                .await;
            }
            None => {
                for (_, file) in files {
                    let _ = std::fs::remove_file(file);
                }
            }
        }
        self.shell
            .publish(ShellChange::AccountRemoved { account_id: id });
        Ok(())
    }

    pub async fn usage(&self, id: AccountId) -> Result<UsageSnapshot, RpcError> {
        self.ensure_loaded().await?;
        let st = self.lock();
        if st.record(id).is_none() {
            return Err(err(ErrorCode::NotFound, "no such account"));
        }
        Ok(st.meters.get(&id).cloned().unwrap_or_default().snapshot(id))
    }

    // ---- environment

    fn secret_path(&self, id: AccountId, name: &str) -> PathBuf {
        self.cfg.secrets_dir().join(format!("{id}.{name}"))
    }

    /// Where a launch reads an account secret from: its 0600 file, or the keyring copy the
    /// vault holds ([`super::vault::Vault::reference`]).
    fn secret_ref(&self, id: AccountId, name: &str) -> Option<PathBuf> {
        let f = self.secret_path(id, name);
        match self.vault.get() {
            Some(v) => v.reference(id, name, &f),
            None => f.exists().then_some(f),
        }
    }

    /// Where account secrets are kept (`doctor`): `None` until the accounts loaded.
    pub fn secret_storage(&self) -> Option<&'static str> {
        self.vault.get().map(|v| v.label())
    }

    /// The account's environment entries (no inherited base), with secrets as file refs.
    fn account_env(&self, row: &AccountRow) -> AccountEnv {
        let home = match &row.home {
            Some(p) => AccountHome::Shadow(PathBuf::from(p)),
            None => AccountHome::Default,
        };
        let mut env = match row.info.harness.kind {
            HarnessKind::Claude => claude_home::env(&home),
            HarnessKind::Codex => codex_home::env(&home, &self.cfg.codex_shared, &self.cfg.codex),
            HarnessKind::Acp | HarnessKind::Gemini => Vec::new(),
        };
        let id = row.info.account_id;
        match (row.info.harness.kind, row.info.kind) {
            (HarnessKind::Claude, AccountKind::ApiKey) => {
                if let Some(f) = self.secret_ref(id, SECRET_API_KEY) {
                    // On a descriptor, like the OAuth token: tool commands never inherit it.
                    env.push(secret_fd_entry("ANTHROPIC_API_KEY", &f));
                }
            }
            (HarnessKind::Claude, AccountKind::HeadlessToken) => {
                if let Some(f) = self.secret_ref(id, SECRET_OAUTH_TOKEN) {
                    env.push(secret_fd_entry("CLAUDE_CODE_OAUTH_TOKEN", &f));
                }
            }
            _ => {}
        }
        AccountEnv {
            account_id: id,
            home,
            env,
        }
    }

    fn watcher(&self) -> Option<&HomeWatcher> {
        self.watcher
            .get_or_init(|| {
                if !self.cfg.watch {
                    return None;
                }
                let (claude_root, codex_root) =
                    (self.cfg.state_root.join("claude"), self.cfg.state_root.join("codex"));
                let (claude_shared, codex_shared) =
                    (self.cfg.claude_shared.clone(), self.cfg.codex_shared.clone());
                let cr = claude_root.clone();
                let managed = move |home: &std::path::Path, name: &str| {
                    if home.starts_with(&cr) {
                        claude_home::managed(name)
                    } else {
                        codex_home::managed(name)
                    }
                };
                let repair = move |home: &std::path::Path| {
                    let res = if home.starts_with(&claude_root) {
                        claude_home::materialize(&claude_shared, home)
                    } else if home.starts_with(&codex_root) {
                        codex_home::materialize(&codex_shared, home)
                    } else {
                        return;
                    };
                    log_report(home, res);
                };
                match HomeWatcher::new(managed, repair) {
                    Ok(w) => Some(w),
                    Err(e) => {
                        tracing::warn!(error = %e, "shadow-home watcher unavailable; repairing before spawns only");
                        None
                    }
                }
            })
            .as_ref()
    }

    /// Creates or repairs a shadow home, then watches it.
    async fn materialize(&self, kind: HarnessKind, home: PathBuf) -> std::io::Result<Report> {
        let shared = match kind {
            HarnessKind::Claude => self.cfg.claude_shared.clone(),
            HarnessKind::Codex => self.cfg.codex_shared.clone(),
            HarnessKind::Acp | HarnessKind::Gemini => return Ok(Report::default()),
        };
        let h = home.clone();
        let report = tokio::task::spawn_blocking(move || match kind {
            HarnessKind::Codex => codex_home::materialize(&shared, &h),
            _ => claude_home::materialize(&shared, &h),
        })
        .await
        .map_err(std::io::Error::other)??;
        if report.changed() {
            log_report(&home, Ok(report.clone()));
        }
        if let Some(w) = self.watcher()
            && let Err(e) = w.watch(&home)
        {
            tracing::warn!(home = %home.display(), error = %e, "could not watch shadow home");
        }
        Ok(report)
    }

    /// The environment the harness runs with for `account`, outside any session: the drivers'
    /// account resolver (`model.list`, auth checks, Codex pre-warm). Materializes the shadow
    /// home first. Fails rather than fall back to account 0: a non-default account must never
    /// run on the default login (review A1).
    pub async fn env_for(&self, account: &AccountInfo) -> Result<AccountEnv, HarnessError> {
        self.ensure_loaded()
            .await
            .map_err(|e| HarnessError::Unavailable(e.message))?;
        let id = if is_default_alias(account.account_id) {
            default_account_id(&account.harness)
        } else {
            account.account_id
        };
        let row = self
            .row(id)
            .map_err(|_| HarnessError::Unavailable("no such account".into()))?;
        if row.info.harness != account.harness {
            return Err(HarnessError::Unavailable(
                "the account belongs to another agent".into(),
            ));
        }
        let env = self.account_env(&row);
        if let AccountHome::Shadow(home) = &env.home {
            self.materialize(row.info.harness.kind, home.clone())
                .await?;
        }
        Ok(env)
    }

    /// Every known account (stored and account 0s), without status checks.
    pub async fn infos(&self) -> Result<Vec<AccountInfo>, RpcError> {
        self.ensure_loaded().await?;
        Ok(self
            .lock()
            .records
            .iter()
            .map(|r| r.row.info.clone())
            .collect())
    }

    /// The environment `harness` runs with on `account_id` (account 0 when `None`), for work
    /// outside a thread's session (rollback checks, title turns). Materializes the shadow home
    /// first; takes no lease and marks no session live.
    pub async fn thread_env(
        &self,
        account_id: Option<AccountId>,
        harness: &HarnessRef,
    ) -> Result<AccountEnv, HarnessError> {
        self.ensure_loaded()
            .await
            .map_err(|e| HarnessError::Unavailable(e.message))?;
        let id = account_id
            .filter(|id| !is_default_alias(*id))
            .unwrap_or_else(|| default_account_id(harness));
        let row = self.row(id).map_err(|_| {
            HarnessError::Unavailable("the thread's account no longer exists".into())
        })?;
        if row.info.harness != *harness {
            return Err(HarnessError::Unavailable(
                "the thread's account belongs to another agent".into(),
            ));
        }
        let env = self.account_env(&row);
        if let AccountHome::Shadow(home) = &env.home {
            self.materialize(harness.kind, home.clone()).await?;
        }
        Ok(env)
    }

    /// The environment a session of `harness` on `account_id` (account 0 when `None`) spawns
    /// with. Materializes the shadow home first, and takes the lease on `resume`.
    pub async fn session_env(
        &self,
        account_id: Option<AccountId>,
        harness: &HarnessRef,
        thread_id: ThreadId,
        resume: Option<&str>,
    ) -> Result<SessionAccount, HarnessError> {
        self.ensure_loaded()
            .await
            .map_err(|e| HarnessError::Unavailable(e.message))?;
        let id = account_id
            .filter(|id| !is_default_alias(*id))
            .unwrap_or_else(|| default_account_id(harness));
        let row = self.row(id).map_err(|_| {
            HarnessError::Unavailable("the thread's account no longer exists".into())
        })?;
        if row.info.harness != *harness {
            return Err(HarnessError::Unavailable(
                "the thread's account belongs to another agent".into(),
            ));
        }
        let env = self.account_env(&row);
        if let AccountHome::Shadow(home) = &env.home {
            self.materialize(harness.kind, home.clone()).await?;
        }
        let lease = match resume {
            Some(native) => Some(
                self.leases
                    .acquire(&lease_key(harness, native), thread_id, self.cfg.lease_wait)
                    .await
                    .map_err(|holder| {
                        HarnessError::Unavailable(format!(
                            "session {native} is still open in thread {holder}"
                        ))
                    })?,
            ),
            None => None,
        };
        self.lock().live.insert(thread_id, id);
        Ok(SessionAccount { env, lease })
    }

    /// Feeds one adapter event of a session of `thread_id` on `account_id`. Returns the lease
    /// on a newly started session's id, which the caller holds until the process is gone.
    pub fn observe(
        self: &Arc<Self>,
        thread_id: ThreadId,
        account_id: AccountId,
        harness: &HarnessRef,
        ev: &AdapterEvent,
    ) -> Option<LeaseGuard> {
        let now = now_ms();
        let publish = |st: &State| {
            if let Some(m) = st.meters.get(&account_id) {
                self.shell.publish(ShellChange::Usage {
                    usage: m.snapshot(account_id),
                });
            }
        };
        match ev {
            AdapterEvent::SessionStarted {
                native_session_id, ..
            } => match self
                .leases
                .try_acquire(&lease_key(harness, native_session_id), thread_id)
            {
                Ok(g) => return Some(g),
                Err(holder) if holder == thread_id => {}
                Err(holder) => tracing::warn!(
                    %thread_id, %holder,
                    "a session started on an id another thread holds"
                ),
            },
            AdapterEvent::RateLimits { windows } => {
                let mut st = self.lock();
                if st
                    .meters
                    .entry(account_id)
                    .or_default()
                    .apply_windows(windows, now)
                {
                    publish(&st);
                }
            }
            AdapterEvent::Usage { usage } => {
                let mut st = self.lock();
                if st
                    .meters
                    .entry(account_id)
                    .or_default()
                    .apply_tokens(usage, now)
                {
                    publish(&st);
                }
            }
            AdapterEvent::TurnCompleted { outcome } => {
                let mut st = self.lock();
                match outcome {
                    TurnOutcome::UsageLimit { reset_ms } => {
                        st.thread_limits.insert(thread_id, (account_id, *reset_ms));
                        if let Some(tx) = self.limit_hook.get() {
                            let _ = tx.send((thread_id, account_id));
                        }
                        if st
                            .meters
                            .entry(account_id)
                            .or_default()
                            .mark_limited(*reset_ms, now)
                        {
                            publish(&st);
                        }
                    }
                    _ => {
                        st.thread_limits.remove(&thread_id);
                    }
                }
            }
            AdapterEvent::Error { message, .. } if looks_signed_out(message) => {
                let this = self.clone();
                tokio::spawn(async move {
                    let current = this.lock().record(account_id).map(|r| r.row.info.auth);
                    let next = match current {
                        Some(AuthState::SignedIn) => AuthState::Expired,
                        _ => AuthState::SignedOut,
                    };
                    let _ = this.set_auth(account_id, next, None).await;
                });
            }
            AdapterEvent::Exited { .. } => {
                self.lock().live.remove(&thread_id);
            }
            _ => {}
        }
        None
    }

    /// The thread's session is gone (closed, detached or failed to open).
    pub fn session_ended(&self, thread_id: ThreadId) {
        self.lock().live.remove(&thread_id);
    }

    // ---- usage-limit actions (driven by the daemon, which owns the actors)

    /// The account and reset time of the thread's last usage-limited run, if its last run was.
    pub fn thread_limit(&self, thread_id: ThreadId) -> Option<(AccountId, Option<u64>)> {
        let st = self.lock();
        let (account, reset) = *st.thread_limits.get(&thread_id)?;
        // A later report from the account may know the reset better.
        let reset = reset.or_else(|| st.meters.get(&account)?.limited(now_ms()).flatten());
        Some((account, reset))
    }

    /// Where runs that end at a usage limit are reported (set once, by the daemon).
    pub fn on_limit(&self, tx: tokio::sync::mpsc::UnboundedSender<(ThreadId, AccountId)>) {
        let _ = self.limit_hook.set(tx);
    }

    /// Whether any account is known to be at its limit now (a cheap check before the rest).
    pub fn any_limited(&self) -> bool {
        let now = now_ms();
        self.lock()
            .meters
            .values()
            .any(|m| m.limited(now).is_some())
    }

    /// The account a thread on `current` should continue on (`accounts.auto_switch`).
    pub async fn next_account(
        &self,
        harness: &HarnessRef,
        current: AccountId,
    ) -> Option<AccountId> {
        let infos = self.infos().await.ok()?;
        let own_last = self.own_login_last().await;
        super::rotation::next_in_line(&infos, harness, current, own_last, |a| {
            self.account_limited(a).is_some()
        })
    }

    async fn own_login_last(&self) -> bool {
        crate::daemon::daemon_bool(&self.store, "accounts.own_login_last").await
    }

    /// The account a thread that names none should start on: an added one under
    /// `accounts.own_login_last`, else `None` (the harness's own login).
    pub async fn preferred_account(&self, harness: &HarnessRef) -> Option<AccountId> {
        if !self.own_login_last().await {
            return None;
        }
        let infos = self.infos().await.ok()?;
        super::rotation::first_added(&infos, harness, |a| self.account_limited(a).is_some())
    }

    /// When the account is known to be limited: `Some(None)` with no known reset.
    pub fn account_limited(&self, id: AccountId) -> Option<Option<u64>> {
        self.lock().meters.get(&id)?.limited(now_ms())
    }

    /// Remembers an armed "resume at reset" (replacing and aborting an older one).
    pub fn arm_resume(&self, thread_id: ThreadId, at_ms: u64, task: tokio::task::AbortHandle) {
        if let Some((_, old)) = self.lock().resumes.insert(thread_id, (at_ms, task)) {
            old.abort();
        }
    }

    /// Withdraws an armed resume; returns whether there was one.
    pub fn cancel_resume(&self, thread_id: ThreadId) -> bool {
        match self.lock().resumes.remove(&thread_id) {
            Some((_, task)) => {
                task.abort();
                true
            }
            None => false,
        }
    }

    /// Called by a resume task as it fires, so it is no longer reported as armed.
    pub fn resume_fired(&self, thread_id: ThreadId, at_ms: u64) {
        let mut st = self.lock();
        if st
            .resumes
            .get(&thread_id)
            .is_some_and(|(at, _)| *at == at_ms)
        {
            st.resumes.remove(&thread_id);
        }
        st.thread_limits.remove(&thread_id);
    }

    pub fn armed_resume(&self, thread_id: ThreadId) -> Option<u64> {
        self.lock().resumes.get(&thread_id).map(|(at, _)| *at)
    }

    // ---- status checks

    /// Runs the harness's status check for `id` and records the result.
    pub async fn refresh(self: &Arc<Self>, id: AccountId) -> Result<AccountInfo, RpcError> {
        self.ensure_loaded().await?;
        {
            let mut st = self.lock();
            let live = st.live.values().any(|a| *a == id);
            let row = st
                .record(id)
                .ok_or_else(|| err(ErrorCode::NotFound, "no such account"))?;
            // Single refresher: a live session owns the account's tokens (SPEC §6), so no
            // harness is probed while one runs; the session's own auth events keep the state.
            if live {
                return Ok(row.row.info.clone());
            }
            let info = row.row.info.clone();
            if !st.refreshing.insert(id) {
                return Ok(info);
            }
        }
        let status = self.probe(id).await;
        self.lock().refreshing.remove(&id);
        let status = status.map_err(|e| err(ErrorCode::Unavailable, e))?;
        let identity = (status.state == AuthState::SignedIn).then_some(status.identity);
        self.set_auth(id, status.state, identity).await
    }

    async fn probe(&self, id: AccountId) -> Result<AuthStatus, String> {
        let row = self.row(id).map_err(|e| e.message)?;
        let account = self.account_env(&row);
        if let AccountHome::Shadow(home) = &account.home {
            self.materialize(row.info.harness.kind, home.clone())
                .await
                .map_err(|e| e.to_string())?;
        }
        let env = resolve(&self.cfg.base_env, &account).map_err(|e| e.to_string())?;
        match row.info.harness.kind {
            HarnessKind::Claude => {
                identity::claude_status(&self.cfg.claude_bin, &env, self.cfg.status_timeout).await
            }
            HarnessKind::Codex => {
                identity::codex_status(&self.cfg.codex_bin, &env, self.cfg.status_timeout).await
            }
            HarnessKind::Acp => Ok(AuthStatus::default()),
            HarnessKind::Gemini => crate::harness::gemini::probe::run(
                &self.cfg.gemini_bin,
                &["acp".to_owned()],
                &env,
                &self.cfg.state_root.join("gemini").join("probe"),
                self.cfg.status_timeout,
            )
            .await
            .map(|p| p.status),
        }
    }

    /// After a login: the account must report signed in, under an identity no other account
    /// of the same harness has (a shared keyring must not point two accounts at one login).
    async fn verify(&self, id: AccountId) -> SignInState {
        let status = match self.probe(id).await {
            Ok(s) => s,
            Err(e) => {
                return SignInState::Failed {
                    message: format!("the login finished but the status check failed: {e}"),
                };
            }
        };
        if status.state != AuthState::SignedIn {
            let _ = self.set_auth(id, status.state, Some(None)).await;
            return SignInState::Failed {
                message: "the login finished but the account still reports signed out".into(),
            };
        }
        // Same-harness subscription accounts never probed yet (account 0 until the first
        // background refresh, e.g. a `tandem account login` right after start) are checked
        // now, so a login that duplicates them is caught. Accounts with a live session are
        // left alone (single refresher, SPEC §6).
        if status
            .identity
            .as_deref()
            .is_some_and(identity::is_account_identity)
        {
            let unknown: Vec<AccountId> = {
                let st = self.lock();
                let harness = st.record(id).map(|r| r.row.info.harness.clone());
                st.records
                    .iter()
                    .map(|r| &r.row.info)
                    .filter(|i| {
                        i.account_id != id
                            && Some(&i.harness) == harness.as_ref()
                            && i.identity.is_none()
                            && i.kind == AccountKind::Subscription
                            && !st.live.values().any(|a| *a == i.account_id)
                    })
                    .map(|i| i.account_id)
                    .collect()
            };
            for other in unknown {
                if let Ok(s) = self.probe(other).await
                    && s.state == AuthState::SignedIn
                {
                    let _ = self
                        .set_auth(other, AuthState::SignedIn, Some(s.identity))
                        .await;
                }
            }
        }
        let duplicate = {
            let st = self.lock();
            let harness = st.record(id).map(|r| r.row.info.harness.clone());
            // API keys and headless tokens carry no account identity (every Codex key reads
            // "API key"; Claude keys report only the method): two of them are distinct
            // logins even when the identities match.
            let keyed = st.record(id).is_some_and(|r| {
                matches!(
                    r.row.info.kind,
                    AccountKind::ApiKey | AccountKind::HeadlessToken
                )
            });
            status
                .identity
                .as_ref()
                .filter(|i| !keyed && identity::is_account_identity(i))
                .and_then(|ident| {
                    st.records
                        .iter()
                        .find(|r| {
                            r.row.info.account_id != id
                                && Some(&r.row.info.harness) == harness.as_ref()
                                && r.row.info.identity.as_ref() == Some(ident)
                        })
                        .map(|r| r.row.info.label.clone())
                })
        };
        if let Some(label) = duplicate {
            let _ = self.set_auth(id, AuthState::Unknown, Some(None)).await;
            return SignInState::Failed {
                message: format!(
                    "this login is already used by account \"{label}\"; sign in with a different \
                     subscription"
                ),
            };
        }
        match self
            .set_auth(id, AuthState::SignedIn, Some(status.identity.clone()))
            .await
        {
            Ok(_) => SignInState::Completed {
                identity: status.identity,
            },
            Err(e) => SignInState::Failed { message: e.message },
        }
    }

    // ---- sign-in flows

    fn publish_flow(&self, id: AccountId) {
        let st = self.lock();
        if let Some(f) = st.flows.get(&id) {
            self.shell.publish(ShellChange::SignIn {
                account_id: id,
                challenge: f.challenge.clone(),
                state: f.state.clone(),
            });
        }
    }

    fn finish_flow(&self, id: AccountId, flow_id: &str, state: SignInState) {
        {
            let mut st = self.lock();
            let Some(f) = st.flows.get_mut(&id) else {
                return;
            };
            if f.challenge.flow_id != flow_id {
                return;
            }
            f.state = state.clone();
            f.codes = None;
            f.cancel = None;
            f.done.send_replace(Some(state));
        }
        self.publish_flow(id);
    }

    /// Starts a sign-in for `id`, or returns the one already waiting (any client may ask).
    pub async fn sign_in_start(
        self: &Arc<Self>,
        id: AccountId,
        method: SignInMethod,
    ) -> Result<SignInChallenge, RpcError> {
        self.ensure_loaded().await?;
        let _serial = self.signin_lock.lock().await;
        let row = self.row(id)?;
        {
            let st = self.lock();
            if let Some(f) = st.flows.get(&id)
                && f.state == SignInState::Pending
                && f.challenge.expires_ms > now_ms()
            {
                return Ok(f.challenge.clone());
            }
        }
        let info = &row.info;
        let flow_id = AccountId::new().to_string();
        let process = match (info.harness.kind, info.kind, method) {
            (HarnessKind::Claude, AccountKind::Subscription, SignInMethod::Browser) => {
                Some(LoginKind::Claude { console: false })
            }
            (HarnessKind::Claude, AccountKind::ApiKey, SignInMethod::Browser) => {
                Some(LoginKind::Claude { console: true })
            }
            (HarnessKind::Codex, AccountKind::Subscription, SignInMethod::DeviceCode)
            | (HarnessKind::Codex, AccountKind::Subscription, SignInMethod::Browser) => {
                Some(LoginKind::CodexDevice)
            }
            (HarnessKind::Gemini, AccountKind::Subscription, SignInMethod::Browser) => {
                Some(LoginKind::Antigravity)
            }
            (
                HarnessKind::Claude,
                AccountKind::ApiKey | AccountKind::HeadlessToken,
                SignInMethod::ApiKey,
            )
            | (HarnessKind::Codex, AccountKind::ApiKey, SignInMethod::ApiKey) => None,
            (HarnessKind::Acp, _, _) => {
                return Err(err(
                    ErrorCode::Unimplemented,
                    "ACP agent sign-in is not implemented yet",
                ));
            }
            _ => {
                return Err(err(
                    ErrorCode::Unsupported,
                    format!(
                        "{:?} sign-in does not apply to a {:?} {:?} account",
                        method, info.harness.kind, info.kind
                    ),
                ));
            }
        };
        let (challenge, codes, cancel, proc) = match process {
            Some(kind) => {
                let account = self.account_env(&row);
                if let AccountHome::Shadow(home) = &account.home {
                    self.materialize(info.harness.kind, home.clone())
                        .await
                        .map_err(internal)?;
                }
                let env = resolve(&self.cfg.base_env, &account).map_err(internal)?;
                let bin = match info.harness.kind {
                    HarnessKind::Codex => &self.cfg.codex_bin,
                    HarnessKind::Gemini => &self.cfg.gemini_bin,
                    _ => &self.cfg.claude_bin,
                };
                let (prompt, proc) = LoginProcess::start(kind, bin, &env, self.cfg.start_timeout)
                    .await
                    .map_err(|e| err(ErrorCode::Unavailable, e))?;
                let ttl = prompt.expires_in.unwrap_or(self.cfg.sign_in_ttl);
                let challenge = SignInChallenge {
                    flow_id: flow_id.clone(),
                    url: prompt.url,
                    user_code: prompt.user_code,
                    paste_back: prompt.paste_back,
                    expires_ms: now_ms() + ttl.as_millis() as u64,
                };
                let (codes_tx, codes_rx) = mpsc::channel(4);
                let (cancel_tx, cancel_rx) = oneshot::channel();
                (
                    challenge,
                    Some(codes_tx),
                    Some(cancel_tx),
                    Some((proc, codes_rx, cancel_rx, ttl)),
                )
            }
            None => (
                SignInChallenge {
                    flow_id: flow_id.clone(),
                    url: None,
                    user_code: None,
                    paste_back: true,
                    expires_ms: now_ms() + self.cfg.sign_in_ttl.as_millis() as u64,
                },
                None,
                None,
                None,
            ),
        };
        let old = self.lock().flows.insert(
            id,
            Flow {
                challenge: challenge.clone(),
                method,
                state: SignInState::Pending,
                codes,
                cancel,
                done: watch::channel(None).0,
            },
        );
        if let Some(c) = old.and_then(|mut f| f.cancel.take()) {
            let _ = c.send(());
        }
        self.publish_flow(id);
        match proc {
            Some((proc, codes_rx, cancel_rx, ttl)) => {
                let this = self.clone();
                let fid = flow_id.clone();
                tokio::spawn(async move {
                    let end = proc.run(codes_rx, cancel_rx, ttl).await;
                    let state = match end {
                        Ok(()) => this.verify(id).await,
                        Err(RunEnd::Expired) => SignInState::Expired,
                        Err(RunEnd::Cancelled) => SignInState::Failed {
                            message: "sign-in cancelled".into(),
                        },
                        Err(RunEnd::Failed(message)) => SignInState::Failed { message },
                    };
                    this.finish_flow(id, &fid, state);
                });
            }
            None => {
                // A key-paste flow expires on its own.
                let this = self.clone();
                let fid = flow_id.clone();
                let ttl = self.cfg.sign_in_ttl;
                tokio::spawn(async move {
                    tokio::time::sleep(ttl).await;
                    let pending = this.lock().flows.get(&id).is_some_and(|f| {
                        f.challenge.flow_id == fid && f.state == SignInState::Pending
                    });
                    if pending {
                        this.finish_flow(id, &fid, SignInState::Expired);
                    }
                });
            }
        }
        Ok(challenge)
    }

    /// Answers a sign-in: the pasted code (Claude), the key or token (API-key flows), or
    /// nothing ("I finished the device-code step"). The first answer wins; the result also
    /// goes to every client on the shell stream.
    pub async fn sign_in_complete(
        self: &Arc<Self>,
        id: AccountId,
        flow_id: &str,
        secret: Option<String>,
    ) -> Result<AccountInfo, RpcError> {
        self.ensure_loaded().await?;
        let (method, codes, mut done) = {
            let st = self.lock();
            let f = st
                .flows
                .get(&id)
                .filter(|f| f.challenge.flow_id == flow_id)
                .ok_or_else(|| err(ErrorCode::NotFound, "no such sign-in"))?;
            if f.state != SignInState::Pending {
                return flow_result(&f.state).and_then(|()| {
                    st.record(id)
                        .map(|r| r.row.info.clone())
                        .ok_or_else(|| err(ErrorCode::NotFound, "no such account"))
                });
            }
            (f.method, f.codes.clone(), f.done.subscribe())
        };
        let wait = if method == SignInMethod::ApiKey {
            let secret = secret
                .filter(|s| !s.trim().is_empty())
                .ok_or_else(|| err(ErrorCode::InvalidArgument, "paste the key or token"))?;
            // Claim the flow so a second answer cannot race this one.
            {
                let mut st = self.lock();
                match st.flows.get_mut(&id) {
                    Some(f)
                        if f.challenge.flow_id == flow_id && f.state == SignInState::Pending =>
                    {
                        f.challenge.expires_ms = u64::MAX;
                    }
                    _ => return Err(err(ErrorCode::AlreadyResolved, "sign-in already answered")),
                }
            }
            let state = match self.store_key(id, secret.trim()).await {
                Ok(()) => self.verify(id).await,
                Err(message) => SignInState::Failed { message },
            };
            self.finish_flow(id, flow_id, state);
            Duration::ZERO
        } else {
            match secret {
                Some(code) if !code.trim().is_empty() => {
                    let codes = codes.ok_or_else(|| {
                        err(ErrorCode::AlreadyResolved, "sign-in already answered")
                    })?;
                    codes
                        .send(code)
                        .await
                        .map_err(|_| err(ErrorCode::AlreadyResolved, "sign-in already answered"))?;
                    PASTE_WAIT
                }
                _ => DEVICE_WAIT,
            }
        };
        let state = tokio::time::timeout(wait.max(Duration::from_millis(1)), async {
            loop {
                if let Some(s) = done.borrow_and_update().clone() {
                    return Some(s);
                }
                if done.changed().await.is_err() {
                    return None;
                }
            }
        })
        .await
        .ok()
        .flatten();
        match state {
            Some(s) => flow_result(&s).and_then(|()| self.info_sync(id)),
            None => Err(err(
                ErrorCode::Unavailable,
                "still waiting for the sign-in to finish; the result arrives on the shell stream",
            )),
        }
    }

    fn info_sync(&self, id: AccountId) -> Result<AccountInfo, RpcError> {
        self.row(id).map(|r| r.info)
    }

    /// Stores an API key or headless token for `id` (0600, never logged).
    async fn store_key(&self, id: AccountId, secret: &str) -> Result<(), String> {
        let row = self.row(id).map_err(|e| e.message)?;
        match (row.info.harness.kind, row.info.kind) {
            (HarnessKind::Codex, _) => {
                let account = self.account_env(&row);
                if let AccountHome::Shadow(home) = &account.home {
                    self.materialize(HarnessKind::Codex, home.clone())
                        .await
                        .map_err(|e| e.to_string())?;
                }
                let env = resolve(&self.cfg.base_env, &account).map_err(|e| e.to_string())?;
                codex_api_key_login(&self.cfg.codex_bin, &env, secret, self.cfg.status_timeout)
                    .await
            }
            (HarnessKind::Claude, kind) => {
                let name = if kind == AccountKind::HeadlessToken {
                    SECRET_OAUTH_TOKEN
                } else {
                    SECRET_API_KEY
                };
                let dir = self.cfg.secrets_dir();
                let path = self.secret_path(id, name);
                let secret = secret.to_owned();
                let vault = self.vault.get().cloned();
                tokio::task::spawn_blocking(move || match vault {
                    Some(v) => v.store(id, name, &path, &secret),
                    None => {
                        mkdir_private(&dir)?;
                        crate::serve::write_private(&path, secret.as_bytes())
                    }
                })
                .await
                .map_err(|e| e.to_string())?
                .map_err(|e| format!("storing the secret failed: {e}"))
            }
            (HarnessKind::Acp, _) => Err("ACP agent sign-in is not implemented yet".into()),
            (HarnessKind::Gemini, _) => {
                Err("Gemini signs in through Antigravity's Google sign-in, not a key".into())
            }
        }
    }

    /// Loads stored accounts now (normally lazy), for callers that need them before a call.
    pub async fn load(&self) -> Result<(), RpcError> {
        self.ensure_loaded().await
    }
}

const SECRET_API_KEY: &str = "anthropic-api-key";
const SECRET_OAUTH_TOKEN: &str = "claude-oauth-token";

fn secret_names() -> [&'static str; 2] {
    [SECRET_API_KEY, SECRET_OAUTH_TOKEN]
}

fn flow_result(state: &SignInState) -> Result<(), RpcError> {
    match state {
        SignInState::Completed { .. } => Ok(()),
        SignInState::Pending => Err(err(ErrorCode::Conflict, "sign-in still pending")),
        SignInState::Failed { message } => Err(err(ErrorCode::Conflict, message.clone())),
        SignInState::Expired => Err(err(ErrorCode::Conflict, "sign-in expired; start it again")),
    }
}

/// Lease key: one live process per native session id of a harness.
pub fn lease_key(harness: &HarnessRef, native_session_id: &str) -> String {
    let kind = match harness.kind {
        HarnessKind::Claude => "claude",
        HarnessKind::Codex => "codex",
        HarnessKind::Acp => "acp",
        HarnessKind::Gemini => "gemini",
    };
    format!(
        "{kind}:{}:{native_session_id}",
        harness.agent.as_deref().unwrap_or("")
    )
}

/// Error texts that mean the account's login is gone (R1 §7: `authentication_failed`).
fn looks_signed_out(message: &str) -> bool {
    let m = message.to_ascii_lowercase();
    m.contains("authentication_failed")
        || m.contains("not logged in")
        || m.contains("please run /login")
        || m.contains("invalid api key")
        || m.contains("oauth token has expired")
}

fn log_report(home: &std::path::Path, res: std::io::Result<Report>) {
    match res {
        Ok(r) if r.conflicts().next().is_some() => tracing::warn!(
            home = %home.display(), repairs = %summary(&r),
            "shadow home repaired with conflicts kept in .tandem-conflicts"
        ),
        Ok(r) if r.changed() => {
            tracing::info!(home = %home.display(), repairs = %summary(&r), "shadow home repaired")
        }
        Ok(_) => {}
        Err(e) => tracing::warn!(home = %home.display(), error = %e, "shadow home repair failed"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn signed_out_texts() {
        assert!(looks_signed_out("API Error: authentication_failed"));
        assert!(looks_signed_out("Not logged in · Please run /login"));
        assert!(!looks_signed_out("rate limited"));
    }

    #[test]
    fn lease_keys_separate_harnesses() {
        let c = HarnessRef {
            kind: HarnessKind::Claude,
            agent: None,
        };
        let a = HarnessRef {
            kind: HarnessKind::Acp,
            agent: Some("x".into()),
        };
        assert_ne!(lease_key(&c, "s"), lease_key(&a, "s"));
    }
}
