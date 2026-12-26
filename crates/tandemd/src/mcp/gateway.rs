//! The gateway itself (SPEC §7): registry and import, upstream connections and their cached
//! tool lists, OAuth sign-in flows, per-session bearer tokens and the downstream protocol.
//!
//! Never-401 contract towards harnesses: `initialize` and `tools/list` always complete (the
//! last known tools when the upstream is down or signed out), upstream auth failures become
//! tool errors saying "sign in via tandem", nothing serves protected-resource metadata, and a
//! sign-in ends with `notifications/tools/list_changed` on every open downstream session.

use std::collections::HashMap;
use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock, PoisonError};
use std::time::{Duration, SystemTime};

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use tandem_proto::{
    Author, ErrorCode, McpImportReport, McpImportSkip, McpScope, McpSecretInfo, McpSecretKind,
    McpServerInfo, McpStatus, McpTransport, PrincipalId, ProjectId, RpcError, RuntimeMode,
    ShellChange, SignInChallenge, ThreadId,
};
use tokio::sync::mpsc;
use tokio::task::JoinHandle;

use super::import;
use super::jsonrpc::{self, tool_error};
use super::oauth::{self, Callback, ClientCreds, ClientKind, OAuthError, Pkce, TokenSet};
use super::policy::{self, Decision, Initiator};
use super::registry::{Origin, Registry, ServerDef, looks_secret, resolve_value, secret_allowed};
use super::search;
use super::secrets::SecretStore;
use super::tools::{self, TandemBackend};
use super::upstream::{Target, Upstream, UpstreamError};
use super::{McpConfig, TANDEM_SERVER, normalize_name};
use crate::harness::McpEndpoint;
use crate::hub::ShellHub;

fn err(code: ErrorCode, m: impl Into<String>) -> RpcError {
    RpcError::new(code, m.into())
}

fn internal(e: impl std::fmt::Display) -> RpcError {
    err(ErrorCode::Internal, e.to_string())
}

/// How long a downstream `tools/list` waits for a live answer when nothing is cached yet.
const TOOLS_LIST_WAIT: Duration = Duration::from_secs(5);

fn lock<T>(m: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    m.lock().unwrap_or_else(PoisonError::into_inner)
}

/// A registry entry's identity: name plus scope.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ServerKey {
    pub name: String,
    pub scope: McpScope,
}

impl std::hash::Hash for ServerKey {
    fn hash<H: std::hash::Hasher>(&self, state: &mut H) {
        self.tag().hash(state);
    }
}

impl ServerKey {
    fn of(def: &ServerDef) -> Self {
        Self {
            name: def.name.clone(),
            scope: def.scope.clone(),
        }
    }

    fn tag(&self) -> String {
        match &self.scope {
            McpScope::Global => format!("global/{}", self.name),
            McpScope::Project { project_id } => format!("{project_id}/{}", self.name),
        }
    }

    /// Secret-store key of the server's OAuth tokens.
    fn token_key(&self) -> String {
        format!("oauth/{}", self.tag())
    }
}

/// Last known tools and capabilities, persisted so a restart while signed out still answers.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
struct ToolCache {
    #[serde(default)]
    tools: Vec<Value>,
    #[serde(default)]
    capabilities: Value,
    #[serde(default)]
    instructions: Option<String>,
    #[serde(default)]
    updated_ms: u64,
}

struct ServerState {
    conn: tokio::sync::Mutex<Option<Arc<Upstream>>>,
    refresh: tokio::sync::Mutex<()>,
    status: Mutex<McpStatus>,
    cache: Mutex<Option<ToolCache>>,
    /// `resource_metadata` and `scope` from the last 401.
    auth_hint: Mutex<(Option<String>, Option<String>)>,
    published: Mutex<Option<(McpStatus, u32, Option<String>)>>,
    /// The last connection failure, in the server's words (cleared on connect).
    last_error: Mutex<Option<String>>,
    /// A background `tools/list` refresh is running (single-flight).
    tools_refreshing: AtomicBool,
}

impl ServerState {
    fn new() -> Self {
        Self {
            conn: tokio::sync::Mutex::new(None),
            refresh: tokio::sync::Mutex::new(()),
            status: Mutex::new(McpStatus::Disconnected),
            cache: Mutex::new(None),
            auth_hint: Mutex::default(),
            published: Mutex::new(None),
            last_error: Mutex::new(None),
            tools_refreshing: AtomicBool::new(false),
        }
    }
}

#[derive(Debug, Clone)]
struct Binding {
    thread_id: ThreadId,
    project: Option<ProjectId>,
    initiator: Initiator,
    /// Set once a non-owner turn ran on this token: later turns never regain owner rights.
    tainted: Option<Initiator>,
    /// The session sees only tandem's server, with tool search over the upstream servers
    /// ([`super::search`]): its agent cannot load every tool.
    search: bool,
    /// The agent's MCP client cuts long calls, so `wait` is kept short
    /// ([`McpConfig::short_wait`]).
    short_waits: bool,
}

struct DownSession {
    slug: String,
    token: [u8; 32],
    sse: Option<mpsc::Sender<Value>>,
}

struct Flow {
    flow_id: String,
    key: ServerKey,
    state: String,
    pkce: Pkce,
    meta: oauth::AuthMeta,
    creds: ClientCreds,
    redirect_uri: String,
    challenge: SignInChallenge,
}

/// What the HTTP layer sends back for a POST.
#[derive(Debug)]
pub enum PostReply {
    Json {
        body: Value,
        session_id: Option<String>,
    },
    Accepted,
    /// Never 401 (SPEC §7).
    Status(u16, &'static str),
}

pub struct McpGateway {
    cfg: McpConfig,
    secrets: SecretStore,
    registry: Mutex<Registry>,
    shell: Arc<ShellHub>,
    owner: PrincipalId,
    daemon_tag: String,
    http: reqwest::Client,
    addr: OnceLock<SocketAddr>,
    backend: OnceLock<Arc<dyn TandemBackend>>,
    servers: Mutex<HashMap<ServerKey, Arc<ServerState>>>,
    bindings: Mutex<HashMap<[u8; 32], Binding>>,
    threads: Mutex<HashMap<ThreadId, (u64, [u8; 32])>>,
    sessions: Mutex<HashMap<String, DownSession>>,
    inflight: Mutex<HashMap<(String, String), (ServerKey, u64)>>,
    flows: Mutex<HashMap<String, Flow>>,
    source_stamp: Mutex<Vec<Option<SystemTime>>>,
    next_gen: AtomicU64,
    /// The single-use key a transfer bundle is sealed to ([`super::transfer`]).
    transfer_key: Mutex<Option<super::transfer::PendingKey>>,
}

impl std::fmt::Debug for McpGateway {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("McpGateway")
            .field("addr", &self.addr.get())
            .field("secrets", &self.secrets.label())
            .finish_non_exhaustive()
    }
}

fn now_ms() -> u64 {
    oauth::now_ms()
}

impl McpGateway {
    pub fn new(
        cfg: McpConfig,
        owner: PrincipalId,
        daemon_id: &str,
        shell: Arc<ShellHub>,
    ) -> Arc<Self> {
        let registry = Registry::load(&cfg.state_dir).unwrap_or_else(|e| {
            tracing::warn!(error = %e, "MCP registry unreadable; starting empty");
            Registry::load(std::path::Path::new("/nonexistent/tandem-mcp"))
                .expect("an absent registry loads empty")
        });
        let secrets = SecretStore::open(&cfg.secrets, &cfg.state_dir, &cfg.base_env);
        let http = reqwest::Client::builder()
            .connect_timeout(cfg.connect_timeout)
            .timeout(cfg.connect_timeout * 2)
            .build()
            .expect("building the OAuth HTTP client");
        let daemon_tag = data_encoding::HEXLOWER.encode(&super::sha256(daemon_id.as_bytes())[..4]);
        Arc::new(Self {
            cfg,
            secrets,
            registry: Mutex::new(registry),
            shell,
            owner,
            daemon_tag,
            http,
            addr: OnceLock::new(),
            backend: OnceLock::new(),
            servers: Mutex::default(),
            bindings: Mutex::default(),
            threads: Mutex::default(),
            sessions: Mutex::default(),
            inflight: Mutex::default(),
            flows: Mutex::default(),
            source_stamp: Mutex::default(),
            next_gen: AtomicU64::new(1),
            transfer_key: Mutex::default(),
        })
    }

    pub fn config(&self) -> &McpConfig {
        &self.cfg
    }

    pub fn secrets(&self) -> &SecretStore {
        &self.secrets
    }

    pub fn set_backend(&self, backend: Arc<dyn TandemBackend>) {
        let _ = self.backend.set(backend);
    }

    /// The loopback address once [`Self::start`] ran.
    pub fn addr(&self) -> Option<SocketAddr> {
        self.addr.get().copied()
    }

    pub fn redirect_uri(&self) -> Option<String> {
        self.addr()
            .map(|a| format!("http://127.0.0.1:{}/oauth/callback", a.port()))
    }

    /// Binds the loopback listener (preferred port, else any) and serves it.
    pub async fn start(self: &Arc<Self>) -> std::io::Result<SocketAddr> {
        if let Some(a) = self.addr() {
            return Ok(a);
        }
        let listener = match tokio::net::TcpListener::bind(("127.0.0.1", self.cfg.port)).await {
            Ok(l) => l,
            Err(e) if self.cfg.port != 0 => {
                tracing::warn!(port = self.cfg.port, error = %e, "MCP port busy; using any port");
                tokio::net::TcpListener::bind(("127.0.0.1", 0)).await?
            }
            Err(e) => return Err(e),
        };
        let addr = listener.local_addr()?;
        if self.addr.set(addr).is_err() {
            return Ok(self.addr().expect("set"));
        }
        let app = super::server::router(self.clone());
        tokio::spawn(async move {
            if let Err(e) = axum::serve(listener, app).await {
                tracing::error!(error = %e, "MCP gateway server stopped");
            }
        });
        tracing::info!(%addr, secrets = self.secrets.label(), "MCP gateway listening");
        Ok(addr)
    }

    fn state(&self, key: &ServerKey) -> Arc<ServerState> {
        lock(&self.servers)
            .entry(key.clone())
            .or_insert_with(|| Arc::new(ServerState::new()))
            .clone()
    }

    fn def(&self, key: &ServerKey) -> Option<ServerDef> {
        lock(&self.registry).get(&key.name, &key.scope).cloned()
    }

    fn cache_path(&self, key: &ServerKey) -> PathBuf {
        self.cfg
            .state_dir
            .join("tools")
            .join(format!("{}.json", key.tag().replace('/', "--")))
    }

    fn cache(&self, key: &ServerKey) -> Option<ToolCache> {
        let st = self.state(key);
        let mut c = lock(&st.cache);
        if c.is_none() {
            *c = std::fs::read(self.cache_path(key))
                .ok()
                .and_then(|b| serde_json::from_slice(&b).ok());
        }
        c.clone()
    }

    fn store_cache(&self, key: &ServerKey, cache: ToolCache) {
        if let Ok(b) = serde_json::to_vec(&cache)
            && let Err(e) = super::write_private(&self.cache_path(key), &b)
        {
            tracing::warn!(server = %key.name, error = %e, "saving the tool cache failed");
        }
        *lock(&self.state(key).cache) = Some(cache);
    }

    fn status(&self, key: &ServerKey) -> McpStatus {
        *lock(&self.state(key).status)
    }

    fn info(&self, def: &ServerDef) -> McpServerInfo {
        let key = ServerKey::of(def);
        let tools = self.cache(&key).map_or(0, |c| c.tools.len() as u32);
        let mut info = def.info(self.status(&key), tools);
        if info.status == McpStatus::Error {
            info.error = self.last_error(&key);
        }
        info
    }

    fn last_error(&self, key: &ServerKey) -> Option<String> {
        lock(&self.state(key).last_error).clone()
    }

    /// Records why `key` failed (logged once per distinct reason) and marks it `Error`.
    fn fail(&self, key: &ServerKey, why: String) {
        let st = self.state(key);
        let changed = {
            let mut last = lock(&st.last_error);
            let changed = last.as_deref() != Some(why.as_str());
            *last = Some(why.clone());
            changed
        };
        if changed {
            tracing::warn!(server = %key.name, error = %why, "MCP server unavailable");
        }
        self.set_status(key, McpStatus::Error);
    }

    /// Sets the status and pushes `McpUpsert` when what clients see changed (one notice per
    /// server, not per thread).
    fn set_status(&self, key: &ServerKey, status: McpStatus) {
        *lock(&self.state(key).status) = status;
        self.publish(key);
    }

    fn publish(&self, key: &ServerKey) {
        let Some(def) = self.def(key) else { return };
        let info = self.info(&def);
        let st = self.state(key);
        let mut last = lock(&st.published);
        let seen = (info.status, info.tool_count, info.error.clone());
        if last.as_ref() == Some(&seen) {
            return;
        }
        *last = Some(seen);
        drop(last);
        self.shell.publish(ShellChange::McpUpsert { server: info });
    }

    // ---- sessions

    /// Mints the session's bearer token (revoking the thread's previous one), writes it to a
    /// 0600 file and returns the endpoints the session sees. `None` until [`Self::start`].
    ///
    /// `limited`: the agent loads only so many tools (Gemini). When the visible servers would
    /// exceed [`search::TOOL_BUDGET`], the session gets only tandem's server, with tool search.
    /// Its waits are also kept short, since its client ends long calls itself.
    pub fn open_session(
        self: &Arc<Self>,
        thread_id: ThreadId,
        project: Option<ProjectId>,
        mode: RuntimeMode,
        limited: bool,
    ) -> Option<(u64, Vec<McpEndpoint>)> {
        let addr = self.addr()?;
        let this = self.clone();
        tokio::spawn(async move {
            this.resync_if_changed().await;
        });
        let token = format!("tdm_s_{}", super::random_token::<32>());
        let hash = super::sha256(token.as_bytes());
        let generation = self.next_gen.fetch_add(1, Ordering::Relaxed);
        let dir = self.cfg.session_dir.join(thread_id.to_string());
        let token_file = dir.join(format!("token-{generation}"));
        if let Err(e) = super::write_private(&token_file, token.as_bytes()) {
            tracing::error!(%thread_id, error = %e, "writing the MCP session token failed");
            return None;
        }
        if let Some((old_gen, old)) = lock(&self.threads).insert(thread_id, (generation, hash)) {
            self.revoke(thread_id, old_gen, old);
        }
        let defs: Vec<ServerDef> = lock(&self.registry)
            .visible(project)
            .into_iter()
            .filter(|d| d.name != TANDEM_SERVER)
            .cloned()
            .collect();
        let counts: Vec<Option<usize>> = defs
            .iter()
            .map(|d| self.cache(&ServerKey::of(d)).map(|c| c.tools.len()))
            .collect();
        let use_search = search::needs_search(limited, &counts);
        if use_search {
            tracing::info!(%thread_id, servers = defs.len(), "MCP tool search instead of direct endpoints");
        }
        lock(&self.bindings).insert(
            hash,
            Binding {
                thread_id,
                project,
                initiator: Initiator::owner(mode),
                tainted: None,
                search: use_search,
                short_waits: limited,
            },
        );
        let mut names: Vec<String> = if use_search {
            Vec::new()
        } else {
            defs.into_iter().map(|d| d.name).collect()
        };
        names.push(TANDEM_SERVER.into());
        let endpoints = names
            .into_iter()
            .map(|name| McpEndpoint {
                url: format!("http://127.0.0.1:{}/mcp/{name}", addr.port()),
                name,
                token_file: token_file.clone(),
            })
            .collect();
        Some((generation, endpoints))
    }

    /// Rebinds the thread's token to a new turn's initiator and cap (SPEC §7, §10.3).
    ///
    /// Deviation from SPEC §7 ("rotated when the initiator changes"): harnesses load the token
    /// once at spawn, so it cannot be rotated mid-session yet. To keep a process a member's
    /// turn started (a background job holding the token) from gaining the owner's rights on
    /// the next owner turn, a binding is never *upgraded*: once a non-owner turn ran on this
    /// token it stays non-owner, with the lowest cap seen, until the session restarts and a
    /// new token is minted (§10.3 taint). Downgrades apply immediately.
    pub fn bind_turn(
        &self,
        thread_id: ThreadId,
        author: &Author,
        cap: RuntimeMode,
        turn_cap: Option<tandem_proto::TurnCap>,
        owner_device: bool,
    ) {
        let Some((_, hash)) = lock(&self.threads).get(&thread_id).copied() else {
            return;
        };
        if let Some(b) = lock(&self.bindings).get_mut(&hash) {
            let mut next = Initiator::from_turn(author, self.owner, cap, turn_cap);
            // The owner's paired phone speaks for the owner (its turns carry no cap).
            next.owner |= owner_device && turn_cap.is_none();
            b.initiator = match b.tainted.take() {
                Some(t) => Initiator {
                    owner: false,
                    principal: if next.owner {
                        t.principal
                    } else {
                        next.principal
                    },
                    cap: t.cap.min(next.cap),
                    turn_cap: Some(match (t.turn_cap, next.turn_cap) {
                        (Some(a), Some(b)) => a.min(b),
                        (a, b) => a.or(b).unwrap_or(tandem_proto::TurnCap::NON_OWNER_DEFAULT),
                    }),
                },
                None => next,
            };
            if !b.initiator.owner || b.initiator.turn_cap.is_some() {
                b.tainted = Some(b.initiator.clone());
            }
        }
    }

    /// The session ended: its token stops working and its file goes away.
    pub fn close_session(&self, thread_id: ThreadId, generation: u64) {
        let mut threads = lock(&self.threads);
        if let Some((g, hash)) = threads.get(&thread_id).copied()
            && g == generation
        {
            threads.remove(&thread_id);
            drop(threads);
            self.revoke(thread_id, g, hash);
        }
    }

    fn revoke(&self, thread_id: ThreadId, generation: u64, hash: [u8; 32]) {
        lock(&self.bindings).remove(&hash);
        lock(&self.sessions).retain(|_, s| s.token != hash);
        let dir = self.cfg.session_dir.join(thread_id.to_string());
        let _ = std::fs::remove_file(dir.join(format!("token-{generation}")));
        let _ = std::fs::remove_dir(dir);
    }

    fn binding(&self, token: &str) -> Option<([u8; 32], Binding)> {
        let hash = super::sha256(token.as_bytes());
        let bindings = lock(&self.bindings);
        // Looked up by hash; the stored key is compared in constant time as well.
        let (k, b) = bindings.get_key_value(&hash)?;
        super::constant_time_eq(k, &hash).then(|| (hash, b.clone()))
    }

    /// The current initiator of a thread's session (tests and diagnostics).
    pub fn initiator(&self, thread_id: ThreadId) -> Option<Initiator> {
        let (_, hash) = lock(&self.threads).get(&thread_id).copied()?;
        lock(&self.bindings).get(&hash).map(|b| b.initiator.clone())
    }

    // ---- upstream connections

    fn target(&self, def: &ServerDef, bearer: Option<String>) -> Result<Target, String> {
        let env = &self.cfg.base_env;
        let allow = |k: &str| secret_allowed(def, k);
        let resolve_value =
            |v: &str, env: &[(String, String)], s: &SecretStore| resolve_value(v, env, s, &allow);
        match &def.transport {
            McpTransport::Stdio {
                command,
                args,
                env: vars,
            } => {
                let mut child_env = env.clone();
                for v in vars {
                    let value = resolve_value(&v.value, env, &self.secrets)?;
                    child_env.retain(|(k, _)| k != &v.name);
                    child_env.push((v.name.clone(), value));
                }
                Ok(Target::Stdio {
                    command: resolve_value(command, env, &self.secrets)?,
                    args: args
                        .iter()
                        .map(|a| resolve_value(a, env, &self.secrets))
                        .collect::<Result<_, _>>()?,
                    env: child_env,
                })
            }
            McpTransport::Http { url, headers } => {
                let mut hs = Vec::new();
                let mut static_auth = false;
                for h in headers {
                    static_auth |= h.name.eq_ignore_ascii_case("authorization");
                    hs.push((h.name.clone(), resolve_value(&h.value, env, &self.secrets)?));
                }
                Ok(Target::Http {
                    url: resolve_value(url, env, &self.secrets)?,
                    headers: hs,
                    bearer: if static_auth { None } else { bearer },
                    allow_insecure: self.cfg.allow_insecure_http,
                })
            }
        }
    }

    async fn load_tokens(&self, key: &ServerKey) -> Option<TokenSet> {
        let raw = self.secrets.get_async(&key.token_key()).await.ok()??;
        serde_json::from_str(&raw).ok()
    }

    /// The access token to send, refreshed first when it is about to expire. Refreshes are
    /// single-flight per server and persisted before the new token is used.
    async fn bearer(&self, key: &ServerKey, force_refresh: bool) -> Option<String> {
        let tokens = self.load_tokens(key).await?;
        if !force_refresh && !tokens.expiring(now_ms(), Duration::from_secs(60)) {
            return Some(tokens.access_token);
        }
        let st = self.state(key);
        let _g = st.refresh.lock().await;
        // Someone else may have refreshed while we waited.
        let tokens = self.load_tokens(key).await?;
        if !tokens.expiring(now_ms(), Duration::from_secs(60)) && !force_refresh {
            return Some(tokens.access_token);
        }
        match oauth::refresh(&self.http, &tokens).await {
            Ok(fresh) => {
                let raw = serde_json::to_string(&fresh).ok()?;
                if let Err(e) = self.secrets.set_async(&key.token_key(), &raw).await {
                    // A token we cannot persist must not be used: the old refresh token may
                    // already be spent, and the next start would be signed out anyway.
                    tracing::error!(server = %key.name, error = %e, "persisting refreshed tokens failed");
                    return None;
                }
                Some(fresh.access_token)
            }
            Err(OAuthError::InvalidGrant) => {
                let _ = self.secrets.delete_async(&key.token_key()).await;
                self.set_status(key, McpStatus::NeedsSignIn);
                None
            }
            Err(e) => {
                tracing::warn!(server = %key.name, error = %e, "token refresh failed; trying the old token");
                Some(tokens.access_token)
            }
        }
    }

    /// The live connection, connecting (single-flight) when needed.
    async fn upstream(self: &Arc<Self>, key: &ServerKey) -> Result<Arc<Upstream>, UpstreamError> {
        let st = self.state(key);
        let mut slot = st.conn.lock().await;
        if let Some(up) = slot.as_ref()
            && !up.is_closed()
        {
            return Ok(up.clone());
        }
        *slot = None;
        let def = self
            .def(key)
            .ok_or_else(|| UpstreamError::Unavailable("no such server".into()))?;
        if !def.enabled {
            return Err(UpstreamError::Unavailable("disabled".into()));
        }
        let bearer = if def.is_http() {
            self.bearer(key, false).await
        } else {
            None
        };
        let target = match self.target(&def, bearer) {
            Ok(t) => t,
            Err(e) => {
                self.fail(key, e.clone());
                return Err(UpstreamError::Unavailable(e));
            }
        };
        match Upstream::connect(target, self.cfg.connect_timeout, self.cfg.call_timeout).await {
            Ok(up) => {
                let up = Arc::new(up);
                *slot = Some(up.clone());
                drop(slot);
                *lock(&st.auth_hint) = (None, None);
                *lock(&st.last_error) = None;
                self.watch_notifications(key.clone(), &up);
                *lock(&st.status) = McpStatus::Connected;
                if let Err(e) = self.refresh_tools(key, &up).await {
                    tracing::debug!(server = %key.name, error = %e, "tools/list failed");
                }
                self.publish(key);
                Ok(up)
            }
            Err(e) => {
                self.note_failure(key, &e);
                Err(e)
            }
        }
    }

    fn note_failure(&self, key: &ServerKey, e: &UpstreamError) {
        match e {
            UpstreamError::Auth {
                resource_metadata,
                scope,
                ..
            } => {
                *lock(&self.state(key).auth_hint) = (resource_metadata.clone(), scope.clone());
                self.set_status(key, McpStatus::NeedsSignIn);
            }
            UpstreamError::Timeout
            | UpstreamError::Unavailable(_)
            | UpstreamError::NotSent(_)
            | UpstreamError::SessionExpired => self.fail(key, e.to_string()),
        }
    }

    async fn drop_conn(&self, key: &ServerKey) {
        let st = self.state(key);
        let old = st.conn.lock().await.take();
        if let Some(up) = old {
            up.close().await;
        }
    }

    /// Fetches every page of `tools/list` into the cache.
    async fn refresh_tools(&self, key: &ServerKey, up: &Upstream) -> Result<(), UpstreamError> {
        let mut tools = Vec::new();
        let mut cursor: Option<String> = None;
        for _ in 0..50 {
            let params = cursor.as_ref().map(|c| json!({"cursor": c}));
            let resp = up.call("tools/list", params).await?;
            let Some(result) = resp.get("result") else {
                return Err(UpstreamError::Unavailable(format!(
                    "tools/list failed: {}",
                    resp.get("error").unwrap_or(&Value::Null)
                )));
            };
            tools.extend(
                result
                    .get("tools")
                    .and_then(Value::as_array)
                    .cloned()
                    .unwrap_or_default(),
            );
            cursor = result
                .get("nextCursor")
                .and_then(Value::as_str)
                .map(str::to_owned);
            if cursor.is_none() {
                break;
            }
        }
        self.store_cache(
            key,
            ToolCache {
                tools,
                capabilities: up.init.get("capabilities").cloned().unwrap_or(json!({})),
                instructions: up
                    .init
                    .get("instructions")
                    .and_then(Value::as_str)
                    .map(str::to_owned),
                updated_ms: now_ms(),
            },
        );
        Ok(())
    }

    /// Refreshes the tool cache from the live upstream in its own task, so a caller can stop
    /// waiting without cancelling the connect. Single-flight per server; `None` when a
    /// refresh is already running. Downstream sessions get `tools/list_changed` when the set
    /// differs from what was cached before.
    fn spawn_tools_refresh(self: &Arc<Self>, key: &ServerKey) -> Option<JoinHandle<()>> {
        if self
            .state(key)
            .tools_refreshing
            .swap(true, Ordering::SeqCst)
        {
            return None;
        }
        let (this, key) = (self.clone(), key.clone());
        Some(tokio::spawn(async move {
            let before = this.cache(&key);
            let res = match this.upstream(&key).await {
                // A fresh connect has just listed the tools.
                Ok(_)
                    if this.cache(&key).map(|c| c.updated_ms)
                        != before.as_ref().map(|c| c.updated_ms) =>
                {
                    Ok(())
                }
                Ok(up) => this
                    .refresh_tools(&key, &up)
                    .await
                    .inspect_err(|e| this.note_failure(&key, e)),
                Err(e) => Err(e),
            };
            this.state(&key)
                .tools_refreshing
                .store(false, Ordering::SeqCst);
            match res {
                Ok(()) => {
                    this.publish(&key);
                    let after = this.cache(&key).map(|c| c.tools);
                    if before.map(|c| c.tools) != after {
                        this.notify_downstream(
                            &key.name,
                            &jsonrpc::notification("notifications/tools/list_changed", None),
                        );
                    }
                }
                Err(e) => {
                    tracing::debug!(server = %key.name, error = %e, "tools refresh failed; serving the cache");
                }
            }
        }))
    }

    /// With nothing cached yet, waits a short while for the first live `tools/list` (ours, or
    /// one another session started).
    async fn await_first_tools(&self, key: &ServerKey, task: Option<JoinHandle<()>>) {
        let deadline = tokio::time::Instant::now() + TOOLS_LIST_WAIT;
        if let Some(t) = task {
            let _ = tokio::time::timeout_at(deadline, t).await;
            return;
        }
        let st = self.state(key);
        while tokio::time::Instant::now() < deadline
            && st.tools_refreshing.load(Ordering::SeqCst)
            && self.cache(key).is_none()
        {
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    }

    fn watch_notifications(self: &Arc<Self>, key: ServerKey, up: &Arc<Upstream>) {
        let mut rx = up.notifications();
        let weak_up = Arc::downgrade(up);
        let this = Arc::downgrade(self);
        tokio::spawn(async move {
            while let Ok(note) = rx.recv().await {
                let (Some(gw), Some(up)) = (this.upgrade(), weak_up.upgrade()) else {
                    return;
                };
                if jsonrpc::method(&note) == Some("notifications/tools/list_changed") {
                    if gw.refresh_tools(&key, &up).await.is_ok() {
                        gw.publish(&key);
                    }
                    gw.notify_downstream(&key.name, &note);
                }
            }
        });
    }

    /// Sends `note` on the SSE stream of every downstream session of `slug`.
    fn notify_downstream(&self, slug: &str, note: &Value) {
        let senders: Vec<_> = lock(&self.sessions)
            .values()
            .filter(|s| s.slug == slug)
            .filter_map(|s| s.sse.clone())
            .collect();
        for tx in senders {
            let _ = tx.try_send(note.clone());
        }
    }

    /// Runs `f` on the upstream, recovering once from an expired session, a request that was
    /// never sent (dead child, refused connect) or an expired access token.
    async fn with_upstream<F, Fut>(
        self: &Arc<Self>,
        key: &ServerKey,
        f: F,
    ) -> Result<Value, UpstreamError>
    where
        F: Fn(Arc<Upstream>) -> Fut,
        Fut: std::future::Future<Output = Result<Value, UpstreamError>>,
    {
        if self.status(key) == McpStatus::NeedsSignIn
            && self.load_tokens(key).await.is_none()
            && self.def(key).is_some_and(|d| d.is_http())
        {
            return Err(UpstreamError::Auth {
                resource_metadata: None,
                scope: None,
                insufficient_scope: false,
            });
        }
        let mut retried = false;
        loop {
            let up = self.upstream(key).await?;
            match f(up.clone()).await {
                Err(UpstreamError::Auth { .. }) if !retried => {
                    retried = true;
                    // One refresh, then a fresh connection carrying the new token.
                    let fresh = self.bearer(key, true).await;
                    self.drop_conn(key).await;
                    if fresh.is_none() {
                        self.set_status(key, McpStatus::NeedsSignIn);
                        return Err(UpstreamError::Auth {
                            resource_metadata: None,
                            scope: None,
                            insufficient_scope: false,
                        });
                    }
                }
                Err(UpstreamError::SessionExpired) if !retried => {
                    retried = true;
                    self.drop_conn(key).await;
                }
                // Only a request that provably never reached the server is resent: a
                // connection lost after the write (`Unavailable`) may have run a
                // non-idempotent tool, so that error goes back to the caller (the model
                // decides whether to retry).
                Err(UpstreamError::NotSent(_)) if !retried => {
                    retried = true;
                    self.drop_conn(key).await;
                }
                Err(e) => {
                    self.note_failure(key, &e);
                    if !matches!(e, UpstreamError::Timeout) {
                        self.drop_conn(key).await;
                    }
                    return Err(e);
                }
                Ok(v) => return Ok(v),
            }
        }
    }

    // ---- downstream protocol

    /// One POST to `/mcp/<slug>`. `token` is the bearer, already checked for presence.
    pub async fn handle_post(
        self: &Arc<Self>,
        slug: &str,
        token: &str,
        session_id: Option<&str>,
        body: Value,
    ) -> PostReply {
        let Some((hash, binding)) = self.binding(token) else {
            return PostReply::Status(403, "unknown or revoked session token");
        };
        let key = if slug == TANDEM_SERVER {
            None
        } else {
            match lock(&self.registry).resolve(slug, binding.project) {
                Some(d) if d.enabled => Some(ServerKey::of(d)),
                _ => return PostReply::Status(404, "no such MCP server"),
            }
        };
        if let Some(sid) = session_id {
            let known = lock(&self.sessions)
                .get(sid)
                .is_some_and(|s| s.slug == slug && s.token == hash);
            if !known {
                // Spec: an unknown session id gets 404 and the client re-initializes.
                return PostReply::Status(404, "unknown MCP session");
            }
        }
        let (msgs, batch) = match body {
            Value::Array(a) if !a.is_empty() => (a, true),
            Value::Object(_) => (vec![body], false),
            _ => {
                return PostReply::Json {
                    body: jsonrpc::error(&Value::Null, jsonrpc::INVALID_REQUEST, "invalid request"),
                    session_id: None,
                };
            }
        };
        let mut out = Vec::new();
        let mut new_session = None;
        for msg in msgs {
            if jsonrpc::method(&msg) == Some("initialize") && jsonrpc::id(&msg).is_some() {
                let (resp, sid) = self.initialize(slug, key.as_ref(), hash, &msg);
                new_session = Some(sid);
                out.push(resp);
            } else if jsonrpc::is_request(&msg) {
                let sid = session_id.or(new_session.as_deref()).unwrap_or("");
                out.push(self.request(slug, key.as_ref(), &binding, sid, msg).await);
            } else if jsonrpc::is_notification(&msg) {
                let sid = session_id.unwrap_or("");
                self.client_notification(key.as_ref(), sid, msg).await;
            } else if !jsonrpc::is_response(&msg) {
                out.push(jsonrpc::error(
                    jsonrpc::id(&msg).unwrap_or(&Value::Null),
                    jsonrpc::INVALID_REQUEST,
                    "invalid request",
                ));
            }
        }
        if out.is_empty() {
            return PostReply::Accepted;
        }
        PostReply::Json {
            body: if batch {
                Value::Array(out)
            } else {
                out.remove(0)
            },
            session_id: new_session,
        }
    }

    fn initialize(
        self: &Arc<Self>,
        slug: &str,
        key: Option<&ServerKey>,
        token: [u8; 32],
        msg: &Value,
    ) -> (Value, String) {
        let id = jsonrpc::id(msg).cloned().unwrap_or(Value::Null);
        let wanted = msg
            .pointer("/params/protocolVersion")
            .and_then(Value::as_str);
        let sid = super::random_token::<16>();
        lock(&self.sessions).insert(
            sid.clone(),
            DownSession {
                slug: slug.to_owned(),
                token,
                sse: None,
            },
        );
        let (mut caps, instructions) = match key {
            None => (json!({}), None),
            Some(k) => {
                // Warm the upstream in the background so the first tools/list is live.
                let (this, k2) = (self.clone(), k.clone());
                tokio::spawn(async move {
                    if this.status(&k2) != McpStatus::NeedsSignIn {
                        let _ = this.upstream(&k2).await;
                    }
                });
                let c = self.cache(k).unwrap_or_default();
                (c.capabilities, c.instructions)
            }
        };
        if !caps.is_object() {
            caps = json!({});
        }
        // Tools always exist and can change (sign-in, upstream updates).
        caps["tools"] = json!({"listChanged": true});
        let mut result = json!({
            "protocolVersion": jsonrpc::negotiate(wanted),
            "capabilities": caps,
            "serverInfo": {"name": slug, "version": env!("CARGO_PKG_VERSION"), "title": format!("{slug} via tandem")},
        });
        if let Some(i) = instructions {
            result["instructions"] = Value::String(i);
        }
        (jsonrpc::result(&id, result), sid)
    }

    async fn client_notification(self: &Arc<Self>, key: Option<&ServerKey>, sid: &str, msg: Value) {
        let Some(key) = key else { return };
        match jsonrpc::method(&msg) {
            Some("notifications/initialized") => {}
            Some("notifications/cancelled") => {
                let down_id = msg
                    .pointer("/params/requestId")
                    .map(Value::to_string)
                    .unwrap_or_default();
                let found = lock(&self.inflight).remove(&(sid.to_owned(), down_id));
                if let Some((k, up_id)) = found {
                    let st = self.state(&k);
                    let conn = st.conn.lock().await.clone();
                    if let Some(up) = conn {
                        let mut m = msg.clone();
                        m["params"]["requestId"] = json!(up_id);
                        let _ = up.notify(m).await;
                    }
                }
            }
            _ => {
                let conn = self.state(key).conn.lock().await.clone();
                if let Some(up) = conn {
                    let _ = up.notify(msg).await;
                }
            }
        }
    }

    async fn request(
        self: &Arc<Self>,
        slug: &str,
        key: Option<&ServerKey>,
        binding: &Binding,
        sid: &str,
        msg: Value,
    ) -> Value {
        let id = jsonrpc::id(&msg).cloned().unwrap_or(Value::Null);
        let method = jsonrpc::method(&msg).unwrap_or("").to_owned();
        if method == "ping" {
            return jsonrpc::result(&id, json!({}));
        }
        // The probe of a client that also speaks 2026-07-28 (Claude Code), sent before it falls
        // back to `initialize`. The gateway's sessions are older, on both sides: forwarded, the
        // probe contradicts the upstream session's version, the server refuses it, and that
        // failure would drop the connection every thread shares.
        if method == "server/discover" {
            return jsonrpc::error(
                &id,
                jsonrpc::METHOD_NOT_FOUND,
                format!("no method {method}"),
            );
        }
        let Some(key) = key else {
            return Box::pin(self.tandem_request(binding, sid, &id, &method, &msg)).await;
        };
        let shared = self.def(key).is_some_and(|d| d.shared_with_members);
        let visible = policy::server_visible(&binding.initiator, shared);
        match method.as_str() {
            "tools/list" => {
                if !visible {
                    return jsonrpc::result(&id, json!({"tools": []}));
                }
                if msg.pointer("/params/cursor").is_some() {
                    // The gateway answers every page at once.
                    return jsonrpc::result(&id, json!({"tools": []}));
                }
                // SPEC §7: tools/list always completes from the cache. A refresh runs in the
                // background and sends `tools/list_changed` if the set moved; only with no
                // cache at all is the live answer awaited, briefly (harness MCP startup
                // timeouts are ~10 s, upstream connects can take 30 s).
                if self.status(key) != McpStatus::NeedsSignIn {
                    let cached = self.cache(key).is_some();
                    let task = self.spawn_tools_refresh(key);
                    if !cached {
                        self.await_first_tools(key, task).await;
                    }
                }
                let tools = self.cache(key).map(|c| c.tools).unwrap_or_default();
                jsonrpc::result(&id, json!({"tools": tools}))
            }
            "tools/call" => {
                let tool_name = msg
                    .pointer("/params/name")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_owned();
                let tool = self.cache(key).and_then(|c| {
                    c.tools
                        .into_iter()
                        .find(|t| t.get("name").and_then(Value::as_str) == Some(tool_name.as_str()))
                });
                match policy::upstream_call(
                    &binding.initiator,
                    shared,
                    slug,
                    &tool_name,
                    tool.as_ref(),
                ) {
                    Decision::Deny(why) => return jsonrpc::result(&id, tool_error(why)),
                    Decision::Ask(title) => {
                        let detail = msg
                            .pointer("/params/arguments")
                            .map(|a| a.to_string().chars().take(2000).collect());
                        if !self.approve(binding.thread_id, title, detail, false).await {
                            return jsonrpc::result(
                                &id,
                                tool_error("the user declined this tool call"),
                            );
                        }
                    }
                    Decision::Allow => {}
                }
                match self.forward(key, sid, msg).await {
                    Ok(resp) => resp,
                    Err(UpstreamError::Auth { .. }) => jsonrpc::result(
                        &id,
                        tool_error(format!(
                            "The `{slug}` MCP server needs sign-in. Sign in via tandem \
                             (Settings → MCP servers → {slug} → Sign in), then retry."
                        )),
                    ),
                    Err(e) => jsonrpc::result(
                        &id,
                        tool_error(format!("The `{slug}` MCP server is unavailable: {e}")),
                    ),
                }
            }
            _ if !visible => jsonrpc::error(
                &id,
                jsonrpc::POLICY_DENIED,
                format!("the owner has not shared `{slug}` with this turn"),
            ),
            _ => match self.forward(key, sid, msg).await {
                Ok(resp) => resp,
                Err(UpstreamError::Auth { .. }) => jsonrpc::error(
                    &id,
                    jsonrpc::UPSTREAM_UNAVAILABLE,
                    format!("`{slug}` needs sign-in: sign in via tandem"),
                ),
                Err(e) => jsonrpc::error(
                    &id,
                    jsonrpc::UPSTREAM_UNAVAILABLE,
                    format!("`{slug}` is unavailable: {e}"),
                ),
            },
        }
    }

    async fn forward(
        self: &Arc<Self>,
        key: &ServerKey,
        sid: &str,
        msg: Value,
    ) -> Result<Value, UpstreamError> {
        let down_id = jsonrpc::id(&msg).map(Value::to_string).unwrap_or_default();
        let ik = (sid.to_owned(), down_id);
        let r = self
            .with_upstream(key, |up| {
                let msg = msg.clone();
                let ik = ik.clone();
                let key = key.clone();
                async move {
                    up.forward(msg, |up_id| {
                        lock(&self.inflight).insert(ik, (key, up_id));
                    })
                    .await
                }
            })
            .await;
        lock(&self.inflight).remove(&ik);
        r
    }

    async fn approve(
        &self,
        thread_id: ThreadId,
        title: String,
        detail: Option<String>,
        owner_only: bool,
    ) -> bool {
        match self.backend.get() {
            Some(b) => b.approve(thread_id, title, detail, owner_only).await,
            None => false,
        }
    }

    async fn tandem_request(
        self: &Arc<Self>,
        binding: &Binding,
        sid: &str,
        id: &Value,
        method: &str,
        msg: &Value,
    ) -> Value {
        match method {
            "tools/list" => {
                let mut list = tools::list();
                if binding.search
                    && let Some(tools) = list.get_mut("tools").and_then(Value::as_array_mut)
                {
                    let servers = self
                        .searchable(binding)
                        .into_iter()
                        .map(|(_, d)| d.name)
                        .collect::<Vec<_>>();
                    tools.extend(search::definitions(&servers));
                }
                jsonrpc::result(id, list)
            }
            "tools/call" => {
                let name = msg
                    .pointer("/params/name")
                    .and_then(Value::as_str)
                    .unwrap_or("");
                let mut args = msg
                    .pointer("/params/arguments")
                    .cloned()
                    .unwrap_or(json!({}));
                if binding.search && name == search::SEARCH_TOOL {
                    return jsonrpc::result(id, self.search_tools(binding, &args).await);
                }
                if binding.search && name == search::CALL_TOOL {
                    return self.call_tool(binding, sid, id, &args).await;
                }
                let Some(backend) = self.backend.get() else {
                    return jsonrpc::result(id, tool_error("tandem's tools are not available yet"));
                };
                if binding.short_waits {
                    tools::shorten_wait(&mut args, self.cfg.short_wait);
                }
                let r = tools::call(
                    backend.as_ref(),
                    &self.secrets,
                    binding.thread_id,
                    &binding.initiator,
                    name,
                    &args,
                )
                .await;
                jsonrpc::result(id, r)
            }
            "resources/list" => jsonrpc::result(id, json!({"resources": []})),
            "prompts/list" => jsonrpc::result(id, json!({"prompts": []})),
            _ => jsonrpc::error(id, jsonrpc::METHOD_NOT_FOUND, format!("no method {method}")),
        }
    }

    /// The upstream servers a search-mode session may reach, with their keys.
    fn searchable(&self, binding: &Binding) -> Vec<(ServerKey, ServerDef)> {
        lock(&self.registry)
            .visible(binding.project)
            .into_iter()
            .filter(|d| d.name != TANDEM_SERVER)
            .filter(|d| policy::server_visible(&binding.initiator, d.shared_with_members))
            .map(|d| (ServerKey::of(d), d.clone()))
            .collect()
    }

    /// `search_tools`: ranks the tools of every reachable server, loading caches that are
    /// missing (each waits at most [`TOOLS_LIST_WAIT`], all at once).
    async fn search_tools(self: &Arc<Self>, binding: &Binding, args: &Value) -> Value {
        let args = match search::SearchArgs::parse(args) {
            Ok(a) => a,
            Err(e) => return tool_error(e),
        };
        let servers = self.searchable(binding);
        futures::future::join_all(servers.iter().map(|(key, _)| async move {
            if self.status(key) != McpStatus::NeedsSignIn {
                let cached = self.cache(key).is_some();
                let task = self.spawn_tools_refresh(key);
                if !cached {
                    self.await_first_tools(key, task).await;
                }
            }
        }))
        .await;
        let mut catalog = Vec::new();
        let mut unavailable = Vec::new();
        for (key, def) in &servers {
            match self.cache(key) {
                Some(c) if !c.tools.is_empty() => catalog.push((def.name.clone(), c.tools)),
                _ => unavailable.push(match (self.status(key), self.last_error(key)) {
                    (McpStatus::NeedsSignIn, _) => {
                        format!("{} (needs sign-in in tandem)", def.name)
                    }
                    (McpStatus::Error, Some(why)) => {
                        format!("{} (failing: {why}; the user must fix this)", def.name)
                    }
                    _ => format!("{} (not reachable yet)", def.name),
                }),
            }
        }
        if let Some(want) = &args.server
            && !servers.iter().any(|(_, d)| &d.name == want)
        {
            return tool_error(format!(
                "no MCP server `{want}`; servers: {}",
                servers
                    .iter()
                    .map(|(_, d)| d.name.as_str())
                    .collect::<Vec<_>>()
                    .join(", ")
            ));
        }
        let mut results = search::search(&args, &catalog);
        search::fit(&mut results, search::OUTPUT_BUDGET);
        let mut out = json!({ "results": results });
        if results_empty(&out) {
            out["note"] = json!("no tool matched; try other words or a `server` filter");
        }
        if !unavailable.is_empty() {
            out["unavailable"] = json!(unavailable);
        }
        jsonrpc::tool_text(serde_json::to_string(&out).unwrap_or_default())
    }

    /// `call_tool`: runs an upstream tool through the normal `tools/call` path (policy,
    /// approvals, sign-in errors), answering with that call's result.
    async fn call_tool(
        self: &Arc<Self>,
        binding: &Binding,
        sid: &str,
        id: &Value,
        args: &Value,
    ) -> Value {
        let server = args.get("server").and_then(Value::as_str).unwrap_or("");
        let tool = args.get("tool").and_then(Value::as_str).unwrap_or("");
        if server.is_empty() || tool.is_empty() {
            return jsonrpc::result(id, tool_error("`server` and `tool` are required"));
        }
        let Some((key, _)) = self
            .searchable(binding)
            .into_iter()
            .find(|(_, d)| d.name == server)
        else {
            return jsonrpc::result(
                id,
                tool_error(format!(
                    "no MCP server `{server}` is available to this thread"
                )),
            );
        };
        // A guessed name gets the real ones to pick from, not the server's bare "not found".
        if let Some(c) = self.cache(&key)
            && !c.tools.is_empty()
            && !c
                .tools
                .iter()
                .any(|t| t.get("name").and_then(Value::as_str) == Some(tool))
        {
            let query = search::SearchArgs {
                query: tool.replace(['_', '-'], " "),
                server: None,
                limit: 5,
            };
            let close: Vec<String> = search::search(&query, &[(server.to_owned(), c.tools)])
                .iter()
                .filter_map(|h| h.get("tool").and_then(Value::as_str).map(str::to_owned))
                .collect();
            let hint = if close.is_empty() {
                format!("use `{}` to find it", search::SEARCH_TOOL)
            } else {
                format!("closest: {}", close.join(", "))
            };
            return jsonrpc::result(
                id,
                tool_error(format!("`{server}` has no tool `{tool}`; {hint}")),
            );
        }
        let arguments = args.get("arguments").cloned().unwrap_or(json!({}));
        let msg = jsonrpc::request(
            id,
            "tools/call",
            Some(json!({"name": tool, "arguments": arguments})),
        );
        Box::pin(self.request(server, Some(&key), binding, sid, msg)).await
    }

    /// Opens the SSE stream of a downstream session.
    pub fn open_stream(
        &self,
        slug: &str,
        token: &str,
        session_id: &str,
    ) -> Result<mpsc::Receiver<Value>, (u16, &'static str)> {
        let Some((hash, _)) = self.binding(token) else {
            return Err((403, "unknown or revoked session token"));
        };
        let mut sessions = lock(&self.sessions);
        let Some(s) = sessions
            .get_mut(session_id)
            .filter(|s| s.slug == slug && s.token == hash)
        else {
            return Err((404, "unknown MCP session"));
        };
        let (tx, rx) = mpsc::channel(32);
        s.sse = Some(tx);
        Ok(rx)
    }

    pub fn end_session(&self, token: &str, session_id: &str) -> bool {
        let Some((hash, _)) = self.binding(token) else {
            return false;
        };
        let mut sessions = lock(&self.sessions);
        if sessions.get(session_id).is_some_and(|s| s.token == hash) {
            sessions.remove(session_id);
            return true;
        }
        false
    }

    // ---- RPCs

    fn find_by_name(&self, name: &str) -> Option<ServerDef> {
        let name = normalize_name(name);
        let reg = lock(&self.registry);
        reg.get(&name, &McpScope::Global)
            .or_else(|| reg.doc.servers.iter().find(|s| s.name == name))
            .cloned()
    }

    pub async fn list(self: &Arc<Self>) -> Vec<McpServerInfo> {
        self.resync_if_changed().await;
        let defs = lock(&self.registry).doc.servers.clone();
        let mut out = Vec::with_capacity(defs.len());
        for d in &defs {
            let mut info = self.info(d);
            // Servers connect lazily, so after a restart every one is `Disconnected`. An HTTP
            // server with no stored tokens and no static headers will ask for OAuth on first
            // use: say so now, so the UI offers Sign in only where it is needed.
            if info.status == McpStatus::Disconnected
                && matches!(&d.transport, McpTransport::Http { headers, .. } if headers.is_empty())
                && self.load_tokens(&ServerKey::of(d)).await.is_none()
            {
                info.status = McpStatus::NeedsSignIn;
            }
            out.push(info);
        }
        out
    }

    pub async fn add(
        self: &Arc<Self>,
        name: &str,
        scope: McpScope,
        transport: McpTransport,
    ) -> Result<McpServerInfo, RpcError> {
        let name = normalize_name(name);
        if name == TANDEM_SERVER {
            return Err(err(
                ErrorCode::InvalidArgument,
                "`tandem` is reserved for tandem's own tools",
            ));
        }
        validate_transport(&transport)?;
        let def = ServerDef {
            name: name.clone(),
            scope: scope.clone(),
            transport,
            origin: Origin::Manual,
            enabled: true,
            shared_with_members: lock(&self.registry)
                .get(&name, &scope)
                .is_some_and(|d| d.shared_with_members),
        };
        {
            let mut reg = lock(&self.registry);
            reg.upsert(def.clone());
            reg.save().map_err(internal)?;
        }
        let key = ServerKey::of(&def);
        self.drop_conn(&key).await;
        *lock(&self.state(&key).status) = McpStatus::Disconnected;
        let info = self.info(&def);
        self.shell.publish(ShellChange::McpUpsert {
            server: info.clone(),
        });
        Ok(info)
    }

    pub async fn remove(self: &Arc<Self>, name: &str, scope: McpScope) -> Result<(), RpcError> {
        let name = normalize_name(name);
        let removed = {
            let mut reg = lock(&self.registry);
            let removed = reg
                .remove(&name, &scope)
                .ok_or_else(|| err(ErrorCode::NotFound, format!("no MCP server `{name}`")))?;
            if let Origin::Imported { source, path, key } = &removed.origin {
                reg.doc
                    .removed
                    .insert(super::registry::origin_id(*source, path, key));
            }
            reg.save().map_err(internal)?;
            removed
        };
        let key = ServerKey::of(&removed);
        self.drop_conn(&key).await;
        let _ = self.secrets.delete_async(&key.token_key()).await;
        let _ = std::fs::remove_file(self.cache_path(&key));
        lock(&self.servers).remove(&key);
        let mut info = removed.info(McpStatus::Disabled, 0);
        info.status = McpStatus::Disabled;
        self.shell.publish(ShellChange::McpUpsert { server: info });
        Ok(())
    }

    /// `mcp.transfer_key`: a fresh single-use key for an incoming bundle (replaces any
    /// pending one).
    pub fn transfer_key(&self) -> Result<String, RpcError> {
        let key = super::transfer::PendingKey::generate().map_err(internal)?;
        let text = key.public_text();
        *lock(&self.transfer_key) = Some(key);
        Ok(text)
    }

    /// `mcp.export`: the global servers named (all when `names` is empty) with their
    /// secrets and OAuth tokens, sealed to `public_key`. Returns the base64 bundle, the
    /// servers in it and the ones left out.
    pub async fn export(
        self: &Arc<Self>,
        public_key: &str,
        names: &[String],
    ) -> Result<(String, Vec<String>, Vec<McpImportSkip>), RpcError> {
        use super::transfer::{Bundle, BundleServer, secret_refs};
        let recipient = super::transfer::parse_public(public_key)
            .map_err(|e| err(ErrorCode::InvalidArgument, e))?;
        let wanted: Vec<String> = names.iter().map(|n| normalize_name(n)).collect();
        let defs = lock(&self.registry).doc.servers.clone();
        let mut servers = Vec::new();
        let mut skipped = Vec::new();
        for def in defs {
            if !wanted.is_empty() && !wanted.contains(&def.name) {
                continue;
            }
            if def.scope != McpScope::Global {
                skipped.push(McpImportSkip {
                    name: def.name.clone(),
                    reason: "project-scoped servers stay on their daemon".into(),
                });
                continue;
            }
            let values: Vec<&str> = match &def.transport {
                McpTransport::Stdio { env, .. } => env.iter().map(|v| v.value.as_str()).collect(),
                McpTransport::Http { headers, .. } => {
                    headers.iter().map(|v| v.value.as_str()).collect()
                }
            };
            let mut keys: Vec<String> = values
                .iter()
                .flat_map(|v| secret_refs(v))
                .filter(|k| secret_allowed(&def, k))
                .collect();
            keys.push(ServerKey::of(&def).token_key());
            keys.sort();
            keys.dedup();
            let mut secrets = Vec::new();
            for k in keys {
                if let Some(v) = self.secrets.get_async(&k).await.map_err(internal)? {
                    secrets.push((k, v));
                }
            }
            servers.push(BundleServer { def, secrets });
        }
        for n in &wanted {
            if !servers.iter().any(|s| &s.def.name == n) && !skipped.iter().any(|s| &s.name == n) {
                return Err(err(ErrorCode::NotFound, format!("no MCP server `{n}`")));
            }
        }
        let names: Vec<String> = servers.iter().map(|s| s.def.name.clone()).collect();
        let plain = serde_json::to_vec(&Bundle {
            version: 1,
            servers,
        })
        .map_err(internal)?;
        let sealed = super::transfer::seal(&recipient, &plain).map_err(internal)?;
        Ok((data_encoding::BASE64.encode(&sealed), names, skipped))
    }

    /// `mcp.import_bundle`: opens a bundle sealed to the pending transfer key and adds its
    /// servers, secrets and tokens. The key is spent once a bundle opens.
    pub async fn import_bundle(
        self: &Arc<Self>,
        bundle: &str,
        overwrite: bool,
    ) -> Result<Vec<McpServerInfo>, RpcError> {
        use super::transfer::secret_refs;
        let sealed = data_encoding::BASE64
            .decode(bundle.trim().as_bytes())
            .map_err(|_| err(ErrorCode::InvalidArgument, "the bundle is not base64"))?;
        if sealed.len() > super::transfer::MAX_BUNDLE {
            return Err(err(ErrorCode::InvalidArgument, "bundle too large"));
        }
        // Opened without spending the key: a refused import (a conflict, a bad server) can be
        // retried with the same bundle.
        let plain = {
            let mut pending = lock(&self.transfer_key);
            let key = match pending.as_ref() {
                Some(k) if !k.expired() => k,
                _ => {
                    *pending = None;
                    return Err(err(
                        ErrorCode::Conflict,
                        "no transfer key is pending here (ask for mcp.transfer_key first; it \
                         expires after 10 minutes)",
                    ));
                }
            };
            key.open(&sealed)
                .map_err(|e| err(ErrorCode::InvalidArgument, e))?
        };
        let bundle: super::transfer::Bundle = serde_json::from_slice(&plain)
            .map_err(|e| err(ErrorCode::InvalidArgument, format!("bad bundle: {e}")))?;
        if bundle.version != 1 {
            return Err(err(
                ErrorCode::Unsupported,
                format!(
                    "bundle version {} is newer than this daemon",
                    bundle.version
                ),
            ));
        }
        // Plan everything before writing anything.
        struct Planned {
            name: String,
            transport: McpTransport,
            secrets: Vec<(String, String)>,
        }
        let mut plan: Vec<Planned> = Vec::new();
        let mut conflicts: Vec<String> = Vec::new();
        for s in bundle.servers {
            if s.def.scope != McpScope::Global {
                continue;
            }
            let name = normalize_name(&s.def.name);
            if name == TANDEM_SERVER {
                return Err(err(
                    ErrorCode::InvalidArgument,
                    "`tandem` is reserved for tandem's own tools",
                ));
            }
            if plan.iter().any(|p| p.name == name) {
                return Err(err(
                    ErrorCode::InvalidArgument,
                    format!("the bundle names `{name}` twice"),
                ));
            }
            validate_transport(&s.def.transport)
                .map_err(|e| err(e.code, format!("`{name}`: {}", e.message)))?;
            let def = ServerDef {
                name: name.clone(),
                scope: McpScope::Global,
                transport: s.def.transport.clone(),
                origin: Origin::Manual,
                enabled: true,
                shared_with_members: false,
            };
            let token_key = ServerKey::of(&def).token_key();
            let tag = format!("mcp/global/{name}/");
            let values: Vec<&str> = match &def.transport {
                McpTransport::Stdio { env, .. } => env.iter().map(|v| v.value.as_str()).collect(),
                McpTransport::Http { headers, .. } => {
                    headers.iter().map(|v| v.value.as_str()).collect()
                }
            };
            let referenced: Vec<String> = values.iter().flat_map(|v| secret_refs(v)).collect();
            let mut secrets = Vec::new();
            for (k, v) in s.secrets {
                // Its own namespace and token, and shared keys only when this definition
                // references them (and a manual definition may: `secret_allowed`).
                let own = k == token_key || k.starts_with(&tag);
                let shared = referenced.contains(&k) && secret_allowed(&def, &k);
                if !own && !shared {
                    continue;
                }
                let here = self.secrets.get_async(&k).await.map_err(internal)?;
                if here.as_ref().is_some_and(|h| h != &v) {
                    conflicts.push(format!("secret `{k}`"));
                }
                secrets.push((k, v));
            }
            if lock(&self.registry)
                .get(&name, &McpScope::Global)
                .is_some_and(|d| d.transport != def.transport)
            {
                conflicts.push(format!("server `{name}`"));
            }
            plan.push(Planned {
                name,
                transport: def.transport,
                secrets,
            });
        }
        if !conflicts.is_empty() && !overwrite {
            return Err(err(
                ErrorCode::Conflict,
                format!(
                    "already here with other content: {} (import with overwrite to replace \
                     them; nothing was changed)",
                    conflicts.join(", ")
                ),
            ));
        }
        // Spend the key, then apply: each server first, its secrets once it is in.
        *lock(&self.transfer_key) = None;
        let mut added = Vec::new();
        for p in plan {
            let info = self.add(&p.name, McpScope::Global, p.transport).await?;
            for (k, v) in &p.secrets {
                self.secrets.set_async(k, v).await.map_err(internal)?;
            }
            added.push(info);
        }
        Ok(added)
    }

    /// `mcp.import`: reads every source and applies (or reports) the changes.
    pub async fn import(
        self: &Arc<Self>,
        dry_run: bool,
        trust: &[String],
    ) -> Result<McpImportReport, RpcError> {
        let cfg = self.cfg.clone();
        let scan = tokio::task::spawn_blocking(move || import::scan(&cfg))
            .await
            .map_err(internal)?;
        let stamps = self.stamps();
        let plan = import::plan(&lock(&self.registry), scan, trust);
        if dry_run {
            return Ok(plan.report);
        }
        for f in &plan.upserts {
            for (k, v) in &f.secrets {
                self.secrets.set_async(k, v).await.map_err(internal)?;
            }
        }
        // Unchanged definitions: rewrite a moved secret (and reconnect) only when its value
        // actually changed, so a resync on every session open leaves live connections alone.
        let mut touched = Vec::new();
        for f in &plan.secret_checks {
            let mut changed = false;
            for (k, v) in &f.secrets {
                let stored = self.secrets.get_async(k).await.map_err(internal)?;
                if stored.as_deref() != Some(v.as_str()) {
                    self.secrets.set_async(k, v).await.map_err(internal)?;
                    changed = true;
                }
            }
            if changed {
                touched.push(ServerKey::of(&f.def));
            }
        }
        {
            let mut reg = lock(&self.registry);
            for f in &plan.upserts {
                touched.push(ServerKey::of(&f.def));
                reg.upsert(f.def.clone());
            }
            for (n, s) in &plan.removals {
                reg.remove(n, s);
            }
            reg.doc.trusted.extend(plan.trusted.iter().cloned());
            reg.doc.auto_sync = true;
            reg.save().map_err(internal)?;
        }
        *lock(&self.source_stamp) = stamps;
        for key in touched {
            self.drop_conn(&key).await;
            self.publish(&key);
        }
        for (n, s) in &plan.removals {
            let key = ServerKey {
                name: n.clone(),
                scope: s.clone(),
            };
            self.drop_conn(&key).await;
            lock(&self.servers).remove(&key);
            self.shell.publish(ShellChange::McpUpsert {
                server: McpServerInfo {
                    name: n.clone(),
                    scope: s.clone(),
                    transport: McpTransport::Stdio {
                        command: String::new(),
                        args: vec![],
                        env: vec![],
                    },
                    status: McpStatus::Disabled,
                    tool_count: 0,
                    source: None,
                    shared_with_members: false,
                    error: None,
                },
            });
        }
        Ok(plan.report)
    }

    fn stamps(&self) -> Vec<Option<SystemTime>> {
        import::source_files(&self.cfg)
            .iter()
            .map(|p| std::fs::metadata(p).and_then(|m| m.modified()).ok())
            .collect()
    }

    /// Keeps the registry in sync with the user's config once an import ran: re-imports when a
    /// source file changed. Project servers still need trust.
    pub async fn resync_if_changed(self: &Arc<Self>) {
        if !lock(&self.registry).doc.auto_sync {
            return;
        }
        let stamps = self.stamps();
        if *lock(&self.source_stamp) == stamps {
            return;
        }
        if let Err(e) = self.import(false, &[]).await {
            tracing::warn!(error = %e, "MCP config resync failed");
        }
    }

    /// `mcp.secret_list`: what the store holds and which servers use it. Names only. Account
    /// logins share the keyring (`accounts::vault`) and have their own page, so they are left
    /// out.
    pub async fn secret_list(&self) -> Result<Vec<McpSecretInfo>, RpcError> {
        let keys = self.secrets.keys_async().await.map_err(internal)?;
        let defs = lock(&self.registry).doc.servers.clone();
        // The sign-ins first: an app registration is stored under a hash, and only a sign-in
        // made with it says which server it is for.
        let mut sign_ins: HashMap<String, TokenSet> = HashMap::new();
        for k in keys.iter().filter(|k| k.starts_with("oauth/")) {
            let raw = self.secrets.get_async(k).await.map_err(internal)?;
            if let Some(t) = raw.and_then(|r| serde_json::from_str(&r).ok()) {
                sign_ins.insert(k.clone(), t);
            }
        }
        let mut out = Vec::new();
        for name in keys {
            if name.starts_with("account/") || name == "tandem-probe" {
                continue;
            }
            let client = |d: &ServerDef| {
                let base = format!("mcp/{}/client_", ServerKey::of(d).tag());
                matches!(name.strip_prefix(&base), Some("id" | "secret"))
            };
            let registration = if name.starts_with("oauth-client/") {
                let raw = self.secrets.get_async(&name).await.map_err(internal)?;
                raw.and_then(|r| serde_json::from_str::<ClientCreds>(&r).ok())
            } else {
                None
            };
            let registered = |d: &ServerDef| {
                registration.as_ref().is_some_and(|c| {
                    sign_ins
                        .get(&ServerKey::of(d).token_key())
                        .is_some_and(|t| t.client.client_id == c.client_id)
                })
            };
            let needle = format!("${{secret:{name}}}");
            let used_by: Vec<String> = defs
                .iter()
                .filter(|d| {
                    ServerKey::of(d).token_key() == name
                        || client(d)
                        || registered(d)
                        || (secret_allowed(d, &name)
                            && serde_json::to_string(&d.transport)
                                .is_ok_and(|s| s.contains(&needle)))
                })
                .map(|d| d.name.clone())
                .collect();
            let mut expires_ms = None;
            let kind = if name.starts_with("oauth/") {
                expires_ms = sign_ins
                    .get(&name)
                    .filter(|t| t.refresh_token.is_none())
                    .and_then(|t| t.expires_at_ms);
                McpSecretKind::SignIn
            } else if name.starts_with("oauth-client/")
                || (name.starts_with("mcp/")
                    && matches!(name.rsplit('/').next(), Some("client_id" | "client_secret")))
            {
                McpSecretKind::OauthClient
            } else {
                McpSecretKind::Secret
            };
            out.push(McpSecretInfo {
                name,
                kind,
                used_by,
                expires_ms,
            });
        }
        Ok(out)
    }

    /// `mcp.secret_set`: stores (or with `None` deletes) a secret referenced as
    /// `${secret:NAME}` or handed out by `request_secret`.
    pub async fn secret_set(
        self: &Arc<Self>,
        name: &str,
        value: Option<String>,
    ) -> Result<(), RpcError> {
        if !valid_secret_name(name) {
            return Err(err(
                ErrorCode::InvalidArgument,
                "secret names use letters, digits and `_-./`, and `oauth` names are reserved",
            ));
        }
        match value {
            Some(v) if !v.is_empty() => self.secrets.set_async(name, &v).await,
            _ => self.secrets.delete_async(name).await,
        }
        .map_err(internal)?;
        // Servers that reference the secret reconnect with the new value.
        let needle = format!("${{secret:{name}}}");
        let defs = lock(&self.registry).doc.servers.clone();
        for d in defs {
            if serde_json::to_string(&d.transport).is_ok_and(|s| s.contains(&needle))
                || name.starts_with(&format!("mcp/{}/client_", ServerKey::of(&d).tag()))
            {
                let key = ServerKey::of(&d);
                self.drop_conn(&key).await;
                self.set_status(&key, McpStatus::Disconnected);
            }
        }
        Ok(())
    }

    /// Probes the server without a token for its `WWW-Authenticate` challenge.
    async fn probe_auth(&self, url: &str) -> (Option<String>, Option<String>) {
        let r = self
            .http
            .post(url)
            .header(reqwest::header::ACCEPT, "application/json, text/event-stream")
            .json(&jsonrpc::request(
                &json!(0),
                "initialize",
                Some(json!({"protocolVersion": jsonrpc::PROTOCOL_VERSIONS[0], "capabilities": {},
                            "clientInfo": {"name": "tandem", "version": env!("CARGO_PKG_VERSION")}})),
            ))
            .send()
            .await;
        let Ok(r) = r else { return (None, None) };
        let p = r
            .headers()
            .get(reqwest::header::WWW_AUTHENTICATE)
            .and_then(|v| v.to_str().ok())
            .map(super::upstream::parse_www_authenticate)
            .unwrap_or_default();
        (p.get("resource_metadata").cloned(), p.get("scope").cloned())
    }

    async fn client_for(
        &self,
        key: &ServerKey,
        meta: &oauth::AuthMeta,
        redirect_uri: &str,
    ) -> Result<ClientCreds, RpcError> {
        let base = format!("mcp/{}", key.tag());
        // Trimmed: a pasted id or secret with a trailing newline is refused as a bad client.
        if let Some(id) = self
            .secrets
            .get_async(&format!("{base}/client_id"))
            .await
            .map_err(internal)?
            .map(|v| v.trim().to_owned())
            .filter(|v| !v.is_empty())
        {
            let secret = self
                .secrets
                .get_async(&format!("{base}/client_secret"))
                .await
                .map_err(internal)?
                .map(|v| v.trim().to_owned())
                .filter(|v| !v.is_empty());
            let auth_method = match &secret {
                Some(_)
                    if meta.auth_methods.iter().any(|m| m == "client_secret_basic")
                        || meta.auth_methods.is_empty() =>
                {
                    "client_secret_basic"
                }
                Some(_) => "client_secret_post",
                None => "none",
            };
            return Ok(ClientCreds {
                client_id: id,
                client_secret: secret,
                auth_method: auth_method.into(),
                kind: ClientKind::Manual,
            });
        }
        if meta.cimd_supported
            && let Some(url) = &self.cfg.cimd_url
        {
            return Ok(ClientCreds {
                client_id: url.clone(),
                client_secret: None,
                auth_method: "none".into(),
                kind: ClientKind::Cimd,
            });
        }
        let Some(reg_endpoint) = &meta.registration_endpoint else {
            return Err(err(
                ErrorCode::Unavailable,
                format!(
                    "this server needs a client id: store it as secret `{base}/client_id` \
                     (and `{base}/client_secret` if it has one), then sign in again"
                ),
            ));
        };
        // Registrations are cached per (issuer, redirect URI).
        let cache_key = format!(
            "oauth-client/{}",
            data_encoding::HEXLOWER.encode(
                &super::sha256(format!("{}\n{redirect_uri}", meta.issuer).as_bytes())[..12]
            )
        );
        if let Some(raw) = self.secrets.get_async(&cache_key).await.map_err(internal)?
            && let Ok(c) = serde_json::from_str::<ClientCreds>(&raw)
        {
            return Ok(c);
        }
        let creds = oauth::register(&self.http, reg_endpoint, redirect_uri)
            .await
            .map_err(|e| err(ErrorCode::Unavailable, e.to_string()))?;
        let raw = serde_json::to_string(&creds).map_err(internal)?;
        self.secrets
            .set_async(&cache_key, &raw)
            .await
            .map_err(internal)?;
        Ok(creds)
    }

    /// The redirect for a sign-in started by a caller that reached the daemon as `peer`
    /// (M5 §3.6): a client on the relay (`PeerInfo::Noise`) gets the relay's
    /// `https://<relay>/v1/oauth/cb/<daemon_id>` when the relay offered one, since the browser
    /// it opens cannot reach this machine's loopback; everyone else the loopback listener.
    pub fn redirect_for(
        &self,
        peer: &tandem_wire::PeerInfo,
        relay_redirect: Option<String>,
    ) -> Option<String> {
        match (peer, relay_redirect) {
            (tandem_wire::PeerInfo::Noise { .. }, Some(r)) => Some(r),
            _ => self.redirect_uri(),
        }
    }

    /// `mcp.sign_in_start`: discovery, client, PKCE; returns the URL to open. Asking again
    /// while a flow is pending returns that flow.
    pub async fn sign_in_start(self: &Arc<Self>, name: &str) -> Result<SignInChallenge, RpcError> {
        self.sign_in_start_with(name, None).await
    }

    /// [`Self::sign_in_start`] with the redirect [`Self::redirect_for`] chose (`None`: the
    /// loopback listener). A pending flow is reused only when it redirects to the same place.
    pub async fn sign_in_start_with(
        self: &Arc<Self>,
        name: &str,
        redirect: Option<String>,
    ) -> Result<SignInChallenge, RpcError> {
        let def = self
            .find_by_name(name)
            .ok_or_else(|| err(ErrorCode::NotFound, format!("no MCP server `{name}`")))?;
        let McpTransport::Http { url, headers } = &def.transport else {
            return Err(err(
                ErrorCode::InvalidArgument,
                "stdio servers take their credentials from their environment; set the secret \
                 their env refers to instead",
            ));
        };
        if headers
            .iter()
            .any(|h| h.name.eq_ignore_ascii_case("authorization"))
        {
            return Err(err(
                ErrorCode::InvalidArgument,
                "this server authenticates with a fixed Authorization header",
            ));
        }
        let key = ServerKey::of(&def);
        let now = now_ms();
        let redirect_uri = redirect
            .or_else(|| self.redirect_uri())
            .ok_or_else(|| err(ErrorCode::Unavailable, "the MCP gateway is not listening"))?;
        if let Some(f) = lock(&self.flows).values().find(|f| {
            f.key == key && f.challenge.expires_ms > now && f.redirect_uri == redirect_uri
        }) {
            return Ok(f.challenge.clone());
        }
        let url = resolve_value(url, &self.cfg.base_env, &self.secrets, &|k| {
            secret_allowed(&def, k)
        })
        .map_err(|e| err(ErrorCode::InvalidArgument, e))?;
        let (mut rm, mut scope) = lock(&self.state(&key).auth_hint).clone();
        if rm.is_none() {
            (rm, scope) = self.probe_auth(&url).await;
        }
        let meta = oauth::discover(&self.http, &url, rm.as_deref(), scope.as_deref())
            .await
            .map_err(|e| err(ErrorCode::Unavailable, e.to_string()))?;
        let creds = self.client_for(&key, &meta, &redirect_uri).await?;
        let pkce = Pkce::new();
        let state = format!("{}.{}", self.daemon_tag, super::random_token::<16>());
        let auth_url = oauth::authorize_url(&meta, &creds, &redirect_uri, &pkce, &state)
            .map_err(|e| err(ErrorCode::Unavailable, e.to_string()))?;
        let flow_id = format!("mcp_{}", super::random_token::<12>());
        let challenge = SignInChallenge {
            flow_id: flow_id.clone(),
            url: Some(auth_url),
            user_code: None,
            paste_back: true,
            expires_ms: now + self.cfg.sign_in_ttl.as_millis() as u64,
        };
        let mut flows = lock(&self.flows);
        flows.retain(|_, f| f.challenge.expires_ms > now);
        flows.insert(
            flow_id.clone(),
            Flow {
                flow_id,
                key,
                state,
                pkce,
                meta,
                creds,
                redirect_uri,
                challenge: challenge.clone(),
            },
        );
        Ok(challenge)
    }

    /// `mcp.sign_in_complete` (paste-back): `callback` is the URL the browser ended on, its
    /// query, or the bare code.
    pub async fn sign_in_complete(
        self: &Arc<Self>,
        name: &str,
        flow_id: &str,
        callback: &str,
    ) -> Result<McpServerInfo, RpcError> {
        let name = normalize_name(name);
        let flow = {
            let mut flows = lock(&self.flows);
            match flows.get(flow_id) {
                Some(f) if f.key.name == name => flows.remove(flow_id),
                Some(_) => None,
                None => None,
            }
        }
        .ok_or_else(|| {
            err(
                ErrorCode::NotFound,
                "no such sign-in (it finished or expired)",
            )
        })?;
        let r = self.finish(&flow, callback).await;
        if r.is_err() && flow.challenge.expires_ms > now_ms() {
            // A wrong paste does not burn the flow.
            lock(&self.flows).insert(flow.flow_id.clone(), flow);
        }
        r
    }

    /// A redirect (loopback, or relayed from the relay's `/v1/oauth/cb/<daemon_id>`): finds
    /// the flow by `state` and completes it. The answer becomes the page the browser shows on
    /// that origin, so nothing in it comes from the query: anyone can send a query (daemon ids
    /// are in every link). An authorization server's `error`/`error_description` is logged
    /// and ends the flow only when `state` matches a pending one; the page says something
    /// fixed either way.
    pub async fn oauth_callback(self: &Arc<Self>, query: &str) -> Result<String, String> {
        const UNKNOWN: &str = "this sign-in is unknown or expired; start it again in tandem";
        let cb = oauth::parse_callback(&format!("?{query}")).map_err(|_| UNKNOWN.to_owned())?;
        let state = reqwest::Url::parse(&format!("http://x/?{query}"))
            .ok()
            .and_then(|u| {
                u.query_pairs()
                    .find(|(k, _)| k == "state")
                    .map(|(_, v)| v.into_owned())
            });
        let Some(state) = state else {
            return Err(UNKNOWN.into());
        };
        let flow = {
            let mut flows = lock(&self.flows);
            let id = flows
                .values()
                .find(|f| super::constant_time_eq(f.state.as_bytes(), state.as_bytes()))
                .map(|f| f.flow_id.clone());
            id.and_then(|id| flows.remove(&id))
        }
        .ok_or(UNKNOWN)?;
        if let Callback::Error { error, description } = &cb {
            let said: String = format!(
                "{error}{}",
                description
                    .as_deref()
                    .map(|d| format!(": {d}"))
                    .unwrap_or_default()
            )
            .chars()
            .filter(|c| !c.is_control())
            .take(300)
            .collect();
            tracing::warn!(flow = %flow.flow_id, "MCP sign-in refused by the authorization server: {said}");
            return Err(
                "the authorization server did not sign you in; tandem has the details, start it again there"
                    .into(),
            );
        }
        match self.finish(&flow, &format!("?{query}")).await {
            Ok(info) => Ok(info.name),
            Err(e) => Err(e.message),
        }
    }

    async fn finish(
        self: &Arc<Self>,
        flow: &Flow,
        callback: &str,
    ) -> Result<McpServerInfo, RpcError> {
        if flow.challenge.expires_ms <= now_ms() {
            return Err(err(
                ErrorCode::Conflict,
                "the sign-in expired; start it again",
            ));
        }
        let (code, state) = match oauth::parse_callback(callback)
            .map_err(|e| err(ErrorCode::InvalidArgument, e))?
        {
            Callback::Code { code, state } => (code, state),
            Callback::Error { error, description } => {
                return Err(err(
                    ErrorCode::Conflict,
                    format!(
                        "the authorization server answered `{error}`{}",
                        description.map(|d| format!(": {d}")).unwrap_or_default()
                    ),
                ));
            }
        };
        if let Some(s) = state
            && !super::constant_time_eq(s.as_bytes(), flow.state.as_bytes())
        {
            return Err(err(
                ErrorCode::InvalidArgument,
                "that URL belongs to another sign-in",
            ));
        }
        let tokens = oauth::exchange(
            &self.http,
            &flow.meta,
            &flow.creds,
            &code,
            &flow.pkce.verifier,
            &flow.redirect_uri,
        )
        .await
        .map_err(|e| err(ErrorCode::Unavailable, e.to_string()))?;
        let raw = serde_json::to_string(&tokens).map_err(internal)?;
        self.secrets
            .set_async(&flow.key.token_key(), &raw)
            .await
            .map_err(internal)?;
        let key = flow.key.clone();
        self.drop_conn(&key).await;
        *lock(&self.state(&key).status) = McpStatus::Disconnected;
        if let Err(e) = self.upstream(&key).await {
            tracing::warn!(server = %key.name, error = %e, "connecting after sign-in failed");
        }
        // Harnesses re-list tools now instead of keeping the empty or stale list.
        self.notify_downstream(
            &key.name,
            &jsonrpc::notification("notifications/tools/list_changed", None),
        );
        self.publish(&key);
        let def = self
            .def(&key)
            .ok_or_else(|| err(ErrorCode::NotFound, "the server was removed"))?;
        Ok(self.info(&def))
    }

    /// Shares a server with turns non-owners start (SPEC §7, default off). M5 exposes this as
    /// `mcp.set_sharing`; the gateway enforces it already.
    pub fn set_sharing(
        &self,
        name: &str,
        scope: &McpScope,
        shared: bool,
    ) -> Result<McpServerInfo, RpcError> {
        let def = {
            let mut reg = lock(&self.registry);
            let mut def = reg
                .get(&normalize_name(name), scope)
                .cloned()
                .ok_or_else(|| err(ErrorCode::NotFound, format!("no MCP server `{name}`")))?;
            def.shared_with_members = shared;
            reg.upsert(def.clone());
            reg.save().map_err(internal)?;
            def
        };
        let info = self.info(&def);
        self.shell.publish(ShellChange::McpUpsert {
            server: info.clone(),
        });
        Ok(info)
    }

    /// Signs out of a server (drops its tokens).
    pub async fn sign_out(self: &Arc<Self>, name: &str) -> Result<(), RpcError> {
        let def = self
            .find_by_name(name)
            .ok_or_else(|| err(ErrorCode::NotFound, format!("no MCP server `{name}`")))?;
        let key = ServerKey::of(&def);
        self.secrets
            .delete_async(&key.token_key())
            .await
            .map_err(internal)?;
        self.drop_conn(&key).await;
        self.set_status(&key, McpStatus::NeedsSignIn);
        Ok(())
    }

    /// Connects to a server now (status refresh for the UI and tests).
    pub async fn connect(self: &Arc<Self>, name: &str) -> Result<McpServerInfo, RpcError> {
        let def = self
            .find_by_name(name)
            .ok_or_else(|| err(ErrorCode::NotFound, format!("no MCP server `{name}`")))?;
        let key = ServerKey::of(&def);
        let _ = self.upstream(&key).await;
        Ok(self.info(&def))
    }
}

fn valid_secret_name(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= 200
        && !name.starts_with("oauth")
        && name
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '-' | '.' | '/'))
}

fn validate_transport(t: &McpTransport) -> Result<(), RpcError> {
    let bad = |m: String| Err(err(ErrorCode::InvalidArgument, m));
    let vars = match t {
        McpTransport::Stdio { command, env, .. } => {
            if command.trim().is_empty() {
                return bad("a stdio server needs a command".into());
            }
            env.iter().map(|v| (v, false)).collect::<Vec<_>>()
        }
        McpTransport::Http { url, headers } => {
            match reqwest::Url::parse(url) {
                Ok(u) if u.scheme() == "https" => {}
                Ok(u)
                    if u.scheme() == "http"
                        && matches!(u.host_str(), Some("127.0.0.1" | "localhost" | "[::1]")) => {}
                Ok(_) => return bad("remote MCP servers must use https".into()),
                Err(e) => return bad(format!("bad url: {e}")),
            }
            headers.iter().map(|v| (v, true)).collect()
        }
    };
    for (v, header) in vars {
        if looks_secret(&v.name, &v.value, header) {
            return bad(format!(
                "`{}` looks like a secret: store it with mcp.secret_set and use \
                 ${{secret:NAME}} instead",
                v.name
            ));
        }
    }
    Ok(())
}

fn results_empty(v: &Value) -> bool {
    v.get("results")
        .and_then(Value::as_array)
        .is_none_or(Vec::is_empty)
}

#[cfg(test)]
mod tests {
    use super::*;
    use tandem_proto::EnvVar;

    #[test]
    fn transports_validate() {
        let http = |url: &str, headers: Vec<EnvVar>| McpTransport::Http {
            url: url.into(),
            headers,
        };
        assert!(validate_transport(&http("https://x/mcp", vec![])).is_ok());
        assert!(validate_transport(&http("http://127.0.0.1:3/mcp", vec![])).is_ok());
        assert!(validate_transport(&http("http://example.com/mcp", vec![])).is_err());
        let literal = EnvVar {
            name: "Authorization".into(),
            value: "Bearer abc".into(),
        };
        assert!(validate_transport(&http("https://x", vec![literal])).is_err());
        let reference = EnvVar {
            name: "Authorization".into(),
            value: "Bearer ${secret:x}".into(),
        };
        assert!(validate_transport(&http("https://x", vec![reference])).is_ok());
        assert!(
            validate_transport(&McpTransport::Stdio {
                command: " ".into(),
                args: vec![],
                env: vec![]
            })
            .is_err()
        );
        assert!(valid_secret_name("github/token"));
        assert!(!valid_secret_name("oauth/global/x"));
        assert!(!valid_secret_name("a b"));
    }
}
