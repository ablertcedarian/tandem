//! The MCP gateway end to end (SPEC §7) through an in-process daemon:
//! - a stdio upstream (`tests/fixtures/mcp/stdio_server.py`) behind `/mcp/<slug>`: verbatim
//!   passthrough, secrets in env, crash recovery, Host/Origin/token checks, member policy;
//! - a streamable-HTTP upstream with its own OAuth authorization server, written below: DCR,
//!   PKCE S256, paste-back and loopback redirects, refresh on 401, `invalid_grant`, cached tools
//!   when signed out or down, `tools/list_changed` after sign-in, never a 401 downstream;
//! - the importer through `mcp.import` with the trust prompt and resync;
//! - sessions opened by the thread actor getting endpoints, and tandem's own tools going
//!   through the approval broker on a running turn.

use std::collections::{HashMap, HashSet, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use axum::body::{Body, Bytes};
use axum::extract::{RawQuery, State};
use axum::http::{HeaderMap, StatusCode, header};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use futures::StreamExt;
use futures::future::BoxFuture;
use serde_json::{Value, json};
use tandem_proto::{
    AccountInfo, ApprovalDecision, Author, AuthorKind, EnvVar, ErrorCode, Event, HarnessKind,
    HarnessRef, InteractionMode, ItemKind, McpScope, McpSecretKind, McpServerInfo, McpStatus,
    McpTransport, Principal, PrincipalId, PrincipalKind, ProjectId, RequestAnswer, RequestKind,
    Rpc, RpcOk, RuntimeMode, Selection, ServerMsg, ThreadId, TurnInput,
};
use tandem_store::{Store, StoreOptions};
use tandem_wire::PeerInfo;
use tandem_wire::transport::memory_pair;
use tandemd::accounts::AccountsConfig;
use tandemd::actor::task::ActorConfig;
use tandemd::client::{Client, hello};
use tandemd::harness::fake::{FakeHarness, FakeTurn};
use tandemd::harness::{
    AdapterEvent, Caps, Harness, HarnessError, McpEndpoint, SessionHandle, SessionSpec, TurnOutcome,
};
use tandemd::mcp::McpConfig;
use tandemd::{Daemon, DaemonConfig};

// ---------------------------------------------------------------- harness + daemon setup

fn claude() -> HarnessRef {
    HarnessRef {
        kind: HarnessKind::Claude,
        agent: None,
    }
}

/// Records every `SessionSpec` and plays one script per opened session.
struct Recorder {
    harness: HarnessRef,
    specs: Arc<Mutex<Vec<SessionSpec>>>,
    scripts: Mutex<VecDeque<Vec<FakeTurn>>>,
}

impl Harness for Recorder {
    fn harness(&self) -> HarnessRef {
        self.harness.clone()
    }

    fn capabilities(&self, _account: &AccountInfo) -> Caps {
        Caps {
            mcp_http: true,
            modes: vec![RuntimeMode::ApprovalRequired, RuntimeMode::AutoAcceptEdits],
            ..Caps::default()
        }
    }

    fn open(&self, spec: SessionSpec) -> BoxFuture<'_, Result<SessionHandle, HarnessError>> {
        self.specs.lock().unwrap().push(spec.clone());
        let turns = self.scripts.lock().unwrap().pop_front().unwrap_or_default();
        Box::pin(async move { FakeHarness::new(Caps::default(), turns).open(spec).await })
    }
}

struct Env {
    dir: tempfile::TempDir,
    daemon: Daemon,
    client: Client,
    specs: Arc<Mutex<Vec<SessionSpec>>>,
    owner: Principal,
}

async fn setup(scripts: Vec<Vec<FakeTurn>>, tweak: impl FnOnce(&Path, &mut McpConfig)) -> Env {
    setup_with(scripts, Vec::new(), tweak).await
}

/// [`setup`] with more harnesses next to the recording Claude one.
async fn setup_with(
    scripts: Vec<Vec<FakeTurn>>,
    extra: Vec<Arc<dyn Harness>>,
    tweak: impl FnOnce(&Path, &mut McpConfig),
) -> Env {
    let dir = tempfile::tempdir().unwrap();
    let accounts = AccountsConfig::sandboxed(dir.path(), "claude".into(), "codex".into());
    let mut mcp = McpConfig::sandboxed(dir.path());
    tweak(dir.path(), &mut mcp);
    let store = Store::open(dir.path().join("tandem.db"), StoreOptions::default()).unwrap();
    let owner = Principal {
        id: PrincipalId::new(),
        kind: PrincipalKind::Owner,
        name: "owner".into(),
    };
    let specs: Arc<Mutex<Vec<SessionSpec>>> = Arc::default();
    let recorder: Arc<dyn Harness> = Arc::new(Recorder {
        harness: claude(),
        specs: specs.clone(),
        scripts: Mutex::new(scripts.into()),
    });
    let mut harnesses = vec![recorder];
    harnesses.extend(extra);
    let daemon = Daemon::with_services(
        store,
        harnesses,
        Arc::new(tandemd::pty::NoPty),
        accounts,
        mcp,
        DaemonConfig {
            daemon_id: "test-daemon".into(),
            owner: owner.clone(),
            owner_uid: 0,
            actor: ActorConfig::default(),
        },
    );
    daemon.start_mcp().await.unwrap();
    let (ours, theirs) = memory_pair(64 * 1024);
    let d = daemon.clone();
    tokio::spawn(async move { d.serve(theirs, PeerInfo::Memory).await });
    let client = Client::connect(ours, hello("test", Vec::new()))
        .await
        .unwrap();
    Env {
        dir,
        daemon,
        client,
        specs,
        owner,
    }
}

fn fixture() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/mcp/stdio_server.py")
}

/// `mcp.secret_list` as (name, kind, servers using it).
async fn secret_uses(c: &Client) -> Vec<(String, McpSecretKind, Vec<String>)> {
    let RpcOk::McpSecrets { secrets, .. } = c.call(Rpc::McpSecretList).await.unwrap() else {
        panic!()
    };
    secrets
        .into_iter()
        .map(|s| (s.name, s.kind, s.used_by))
        .collect()
}

async fn add(c: &Client, name: &str, transport: McpTransport) -> McpServerInfo {
    match c
        .call(Rpc::McpAdd {
            name: name.into(),
            scope: McpScope::Global,
            transport,
        })
        .await
        .unwrap()
    {
        RpcOk::McpServer { server } => server,
        other => panic!("unexpected {other:?}"),
    }
}

async fn list(c: &Client) -> Vec<McpServerInfo> {
    match c.call(Rpc::McpList).await.unwrap() {
        RpcOk::McpServers { servers } => servers,
        other => panic!("unexpected {other:?}"),
    }
}

async fn status(c: &Client, name: &str) -> McpServerInfo {
    list(c)
        .await
        .into_iter()
        .find(|s| s.name == name)
        .expect("server listed")
}

// ---------------------------------------------------------------- downstream client

/// A harness-side MCP client talking to the gateway.
struct Down {
    http: reqwest::Client,
    url: String,
    token: String,
    sid: Option<String>,
    next: u64,
}

impl Down {
    fn new(ep: &McpEndpoint) -> Self {
        Self {
            http: reqwest::Client::new(),
            url: ep.url.clone(),
            token: std::fs::read_to_string(&ep.token_file).unwrap(),
            sid: None,
            next: 1,
        }
    }

    async fn send(&self, body: &Value) -> reqwest::Response {
        let mut b = self
            .http
            .post(&self.url)
            .bearer_auth(&self.token)
            .header("Accept", "application/json, text/event-stream")
            .json(body);
        if let Some(s) = &self.sid {
            b = b.header("Mcp-Session-Id", s);
        }
        b.send().await.unwrap()
    }

    async fn rpc(&mut self, method: &str, params: Value) -> Value {
        let id = self.next;
        self.next += 1;
        let r = self
            .send(&json!({"jsonrpc": "2.0", "id": id, "method": method, "params": params}))
            .await;
        assert_eq!(r.status(), 200, "{method}");
        if let Some(s) = r.headers().get("mcp-session-id") {
            self.sid = Some(s.to_str().unwrap().to_owned());
        }
        let v: Value = r.json().await.unwrap();
        assert_eq!(v["id"], id);
        v
    }

    async fn init(&mut self) -> Value {
        let v = self
            .rpc(
                "initialize",
                json!({"protocolVersion": "2025-06-18", "capabilities": {},
                       "clientInfo": {"name": "test", "version": "0"}}),
            )
            .await;
        assert!(self.sid.is_some(), "session id issued");
        let r = self
            .send(&json!({"jsonrpc": "2.0", "method": "notifications/initialized"}))
            .await;
        assert_eq!(r.status(), 202);
        v
    }

    async fn tools(&mut self) -> Vec<String> {
        let v = self.rpc("tools/list", json!({})).await;
        v["result"]["tools"]
            .as_array()
            .unwrap()
            .iter()
            .map(|t| t["name"].as_str().unwrap().to_owned())
            .collect()
    }

    async fn call(&mut self, tool: &str, args: Value) -> Value {
        let v = self
            .rpc("tools/call", json!({"name": tool, "arguments": args}))
            .await;
        v["result"].clone()
    }

    /// Opens the session's SSE stream; messages arrive on the returned channel.
    async fn stream(&self) -> tokio::sync::mpsc::UnboundedReceiver<Value> {
        let r = self
            .http
            .get(&self.url)
            .bearer_auth(&self.token)
            .header("Accept", "text/event-stream")
            .header("Mcp-Session-Id", self.sid.as_deref().unwrap())
            .send()
            .await
            .unwrap();
        assert_eq!(r.status(), 200);
        let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
        tokio::spawn(async move {
            let mut s = r.bytes_stream();
            let mut buf = String::new();
            while let Some(Ok(chunk)) = s.next().await {
                buf.push_str(&String::from_utf8_lossy(&chunk));
                while let Some(i) = buf.find("\n\n") {
                    let ev: String = buf.drain(..i + 2).collect();
                    for line in ev.lines() {
                        if let Some(d) = line.strip_prefix("data: ") {
                            let _ = tx.send(serde_json::from_str(d).unwrap());
                        }
                    }
                }
            }
        });
        rx
    }
}

fn text(result: &Value) -> String {
    result["content"][0]["text"]
        .as_str()
        .unwrap_or("")
        .to_owned()
}

fn endpoint(eps: &[McpEndpoint], name: &str) -> McpEndpoint {
    eps.iter()
        .find(|e| e.name == name)
        .cloned()
        .expect("endpoint")
}

// ---------------------------------------------------------------- stdio upstream

#[tokio::test]
async fn stdio_upstream_passthrough_policy_and_origin_checks() {
    use std::os::unix::fs::PermissionsExt;
    let env = setup(vec![], |_, _| {}).await;
    let c = &env.client;
    let call_log = env.dir.path().join("calls.log");
    let hang = env.dir.path().join("hang");

    // Literal secrets are refused; references to the secret store are fine.
    let err = c
        .call(Rpc::McpAdd {
            name: "bad".into(),
            scope: McpScope::Global,
            transport: McpTransport::Stdio {
                command: fixture().to_string_lossy().into_owned(),
                args: vec![],
                env: vec![EnvVar {
                    name: "API_TOKEN".into(),
                    value: "literal-secret".into(),
                }],
            },
        })
        .await
        .unwrap_err();
    assert_eq!(err.code, ErrorCode::InvalidArgument);
    c.call(Rpc::McpSecretSet {
        name: "fixture/greeting".into(),
        value: Some("hi there".into()),
    })
    .await
    .unwrap();
    let info = add(
        c,
        "Fixture",
        McpTransport::Stdio {
            command: fixture().to_string_lossy().into_owned(),
            args: vec![
                call_log.to_string_lossy().into_owned(),
                hang.to_string_lossy().into_owned(),
            ],
            env: vec![EnvVar {
                name: "GREETING".into(),
                value: "${secret:fixture/greeting}".into(),
            }],
        },
    )
    .await;
    assert_eq!(
        secret_uses(c).await,
        [(
            "fixture/greeting".to_string(),
            McpSecretKind::Secret,
            vec!["fixture".to_string()]
        )]
    );
    assert_eq!(info.name, "fixture", "names are normalized");
    assert_eq!(info.status, McpStatus::Disconnected);

    let thread = ThreadId::new();
    let (_, eps) = env
        .daemon
        .mcp()
        .open_session(thread, None, RuntimeMode::FullAccess, false)
        .unwrap();
    let names: Vec<_> = eps.iter().map(|e| e.name.as_str()).collect();
    assert_eq!(names, ["fixture", "tandem"]);
    let ep = endpoint(&eps, "fixture");
    assert_eq!(
        std::fs::metadata(&ep.token_file)
            .unwrap()
            .permissions()
            .mode()
            & 0o777,
        0o600
    );

    // Host, Origin and token checks: 403 or 404, never 401.
    let http = reqwest::Client::new();
    let port = env.daemon.mcp().addr().unwrap().port();
    let token = std::fs::read_to_string(&ep.token_file).unwrap();
    let body = json!({"jsonrpc": "2.0", "id": 1, "method": "ping"});
    let r = http
        .post(&ep.url)
        .header("Host", format!("evil.example:{port}"))
        .bearer_auth(&token)
        .json(&body)
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 403);
    let r = http
        .post(&ep.url)
        .header("Origin", "http://evil.example")
        .bearer_auth(&token)
        .json(&body)
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 403);
    let r = http.post(&ep.url).json(&body).send().await.unwrap();
    assert_eq!(r.status(), 403);
    let r = http
        .post(&ep.url)
        .bearer_auth("tdm_s_wrong")
        .json(&body)
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 403);
    assert!(r.headers().get("www-authenticate").is_none());
    let r = http
        .get(format!(
            "http://127.0.0.1:{port}/.well-known/oauth-protected-resource"
        ))
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 404, "no protected-resource metadata");
    let r = http
        .post(format!("http://127.0.0.1:{port}/mcp/nope"))
        .bearer_auth(&token)
        .json(&body)
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 404);

    let mut d = Down::new(&ep);
    let init = d.init().await;
    assert_eq!(init["result"]["protocolVersion"], "2025-06-18");
    assert_eq!(init["result"]["capabilities"]["tools"]["listChanged"], true);
    assert_eq!(d.tools().await, ["echo", "write", "slow", "crash"]);
    assert_eq!(status(c, "fixture").await.status, McpStatus::Connected);
    assert_eq!(status(c, "fixture").await.tool_count, 4);

    let r = d.call("echo", json!({"x": 1})).await;
    let echoed: Value = serde_json::from_str(&text(&r)).unwrap();
    assert_eq!(echoed["args"]["x"], 1);
    assert_eq!(echoed["greeting"], "hi there", "secret resolved into env");
    assert_eq!(echoed["pinged"], true, "server-to-client ping answered");

    // Verbatim passthrough of other methods, results and errors.
    let v = d.rpc("resources/list", json!({})).await;
    assert_eq!(v["result"]["resources"][0]["uri"], "fixture://a");
    let v = d.rpc("foo/bar", json!({})).await;
    assert_eq!(v["error"]["code"], -32601);
    assert_eq!(v["error"]["message"], "nope");

    // Batches.
    let r = d
        .send(&json!([
            {"jsonrpc": "2.0", "id": "a", "method": "ping"},
            {"jsonrpc": "2.0", "id": "b", "method": "tools/list"}
        ]))
        .await;
    let v: Value = r.json().await.unwrap();
    assert_eq!(v.as_array().unwrap().len(), 2);
    assert_eq!(v[0]["id"], "a");
    assert_eq!(v[1]["result"]["tools"].as_array().unwrap().len(), 4);

    // An unknown session id gets 404 so the client re-initializes.
    let mut stale = Down::new(&ep);
    stale.sid = Some("stale".into());
    assert_eq!(
        stale
            .send(&json!({"jsonrpc": "2.0", "id": 1, "method": "ping"}))
            .await
            .status(),
        404
    );

    // The child dies mid-call: a tool error (the call is not resent: the server may have
    // acted on it), then the next call starts a new child.
    let r = d.call("crash", json!({})).await;
    assert_eq!(r["isError"], true);
    assert!(text(&r).contains("unavailable"), "{r}");
    let r = d.call("echo", json!({"again": true})).await;
    assert!(text(&r).contains("again"), "{r}");
    let log = std::fs::read_to_string(&call_log).unwrap();
    assert_eq!(
        log.lines().filter(|l| *l == "crash").count(),
        1,
        "a call lost mid-flight is delivered once: {log}"
    );

    // A member's turn: unshared servers are invisible and refused.
    let member = Author {
        principal: PrincipalId::new(),
        kind: AuthorKind::Guest,
        name: Some("guest".into()),
    };
    env.daemon
        .mcp()
        .bind_turn(thread, &member, RuntimeMode::ApprovalRequired, None, false);
    assert!(!env.daemon.mcp().initiator(thread).unwrap().owner);
    assert!(d.tools().await.is_empty());
    let r = d.call("echo", json!({})).await;
    assert_eq!(r["isError"], true);
    assert!(text(&r).contains("not shared"));
    // Shared: read-only tools run, others need an approval (no turn is running: declined).
    env.daemon
        .mcp()
        .set_sharing("fixture", &McpScope::Global, true)
        .unwrap();
    assert_eq!(d.tools().await.len(), 4);
    assert!(d.call("echo", json!({})).await.get("isError").is_none());
    let r = d.call("write", json!({})).await;
    assert_eq!(r["isError"], true);
    assert!(text(&r).contains("declined"));
    // Back to the owner: the token a member's turn could have captured never regains owner
    // rights (no upgrade without a new token, SPEC §7 / §10.3 taint).
    let owner_author = Author {
        principal: env.owner.id,
        kind: AuthorKind::Human,
        name: None,
    };
    env.daemon
        .mcp()
        .bind_turn(thread, &owner_author, RuntimeMode::FullAccess, None, false);
    let init = env.daemon.mcp().initiator(thread).unwrap();
    assert!(!init.owner);
    assert_eq!(init.cap, RuntimeMode::ApprovalRequired);
    let r = d.call("write", json!({})).await;
    assert_eq!(r["isError"], true, "{r}");
    // A restarted session mints a new token with owner rights; the old token is revoked.
    let old_token = token.clone();
    let (generation, eps) = env
        .daemon
        .mcp()
        .open_session(thread, None, RuntimeMode::FullAccess, false)
        .unwrap();
    let ep = endpoint(&eps, "fixture");
    let token = std::fs::read_to_string(&ep.token_file).unwrap();
    assert_ne!(token, old_token);
    let r = http
        .post(&ep.url)
        .bearer_auth(&old_token)
        .json(&body)
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 403);
    let mut d = Down::new(&ep);
    d.init().await;
    env.daemon
        .mcp()
        .bind_turn(thread, &owner_author, RuntimeMode::FullAccess, None, false);
    assert!(d.call("write", json!({})).await.get("isError").is_none());
    // The owner's paired phone (an owner device, no turn cap) keeps owner rights.
    let phone = Author {
        principal: PrincipalId::new(),
        kind: AuthorKind::Human,
        name: Some("iPhone".into()),
    };
    env.daemon
        .mcp()
        .bind_turn(thread, &phone, RuntimeMode::FullAccess, None, true);
    let init = env.daemon.mcp().initiator(thread).unwrap();
    assert!(init.owner && init.unconfined(), "{init:?}");
    assert!(d.call("write", json!({})).await.get("isError").is_none());

    // A hung upstream never stalls tools/list: it answers from the cache at once while the
    // reconnect runs in the background.
    std::fs::write(&hang, b"").unwrap();
    assert_eq!(d.call("crash", json!({})).await["isError"], true);
    let t0 = std::time::Instant::now();
    assert_eq!(d.tools().await.len(), 4);
    assert!(t0.elapsed() < Duration::from_secs(2), "{:?}", t0.elapsed());
    std::fs::remove_file(&hang).unwrap();

    // DELETE ends the downstream session; closing the session revokes the token.
    let r = http
        .delete(&ep.url)
        .bearer_auth(&token)
        .header("Mcp-Session-Id", d.sid.as_deref().unwrap())
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 200);
    env.daemon.mcp().close_session(thread, generation);
    assert!(!ep.token_file.exists());
    let r = http
        .post(&ep.url)
        .bearer_auth(&token)
        .json(&body)
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 403);
}

// ---------------------------------------------------------------- HTTP upstream + OAuth

#[derive(Default)]
struct As {
    base: Mutex<String>,
    clients: Mutex<HashMap<String, String>>,
    /// code → (challenge, redirect_uri, client_id, resource)
    codes: Mutex<HashMap<String, (String, String, String, String)>>,
    access: Mutex<HashSet<String>>,
    refresh: Mutex<HashSet<String>>,
    refreshes: AtomicU32,
    registrations: AtomicU32,
    seq: AtomicU32,
    sessions: Mutex<HashSet<String>>,
}

type Shared = Arc<As>;

fn qs(raw: &str) -> HashMap<String, String> {
    reqwest::Url::parse(&format!("http://x/?{raw}"))
        .unwrap()
        .query_pairs()
        .into_owned()
        .collect()
}

fn unauthorized(s: &As) -> Response {
    let base = s.base.lock().unwrap().clone();
    (
        StatusCode::UNAUTHORIZED,
        [(
            header::WWW_AUTHENTICATE,
            format!(
                "Bearer resource_metadata=\"{base}/.well-known/oauth-protected-resource/mcp\", scope=\"tools\""
            ),
        )],
        "",
    )
        .into_response()
}

async fn prm(State(s): State<Shared>) -> Response {
    let base = s.base.lock().unwrap().clone();
    json_resp(
        json!({"resource": format!("{base}/mcp"), "authorization_servers": [base],
                      "scopes_supported": ["tools"]}),
    )
    .into_response()
}

async fn asm(State(s): State<Shared>) -> Response {
    let base = s.base.lock().unwrap().clone();
    json_resp(json!({
        "issuer": base,
        "authorization_endpoint": format!("{base}/authorize"),
        "token_endpoint": format!("{base}/token"),
        "registration_endpoint": format!("{base}/register"),
        "code_challenge_methods_supported": ["S256"],
        "token_endpoint_auth_methods_supported": ["none"],
    }))
    .into_response()
}

async fn register(State(s): State<Shared>, body: Bytes) -> Response {
    let v: Value = serde_json::from_slice(&body).unwrap();
    assert_eq!(v["token_endpoint_auth_method"], "none");
    let redirect = v["redirect_uris"][0].as_str().unwrap().to_owned();
    assert!(redirect.starts_with("http://127.0.0.1:") && redirect.ends_with("/oauth/callback"));
    s.registrations.fetch_add(1, Ordering::SeqCst);
    let id = format!("client-{}", s.seq.fetch_add(1, Ordering::SeqCst));
    s.clients.lock().unwrap().insert(id.clone(), redirect);
    (StatusCode::CREATED, json_resp(json!({"client_id": id}))).into_response()
}

async fn authorize(State(s): State<Shared>, RawQuery(q): RawQuery) -> Response {
    let q = qs(&q.unwrap_or_default());
    let base = s.base.lock().unwrap().clone();
    assert_eq!(q["response_type"], "code");
    assert_eq!(q["code_challenge_method"], "S256");
    assert_eq!(q["resource"], format!("{base}/mcp"));
    assert_eq!(q["scope"], "tools");
    let registered = s.clients.lock().unwrap().get(&q["client_id"]).cloned();
    assert_eq!(registered.as_deref(), Some(q["redirect_uri"].as_str()));
    let code = format!("code-{}", s.seq.fetch_add(1, Ordering::SeqCst));
    s.codes.lock().unwrap().insert(
        code.clone(),
        (
            q["code_challenge"].clone(),
            q["redirect_uri"].clone(),
            q["client_id"].clone(),
            q["resource"].clone(),
        ),
    );
    let mut loc = reqwest::Url::parse(&q["redirect_uri"]).unwrap();
    loc.query_pairs_mut()
        .append_pair("code", &code)
        .append_pair("state", &q["state"]);
    (StatusCode::FOUND, [(header::LOCATION, loc.to_string())], "").into_response()
}

fn issue(s: &As) -> Value {
    let n = s.seq.fetch_add(1, Ordering::SeqCst);
    let (at, rt) = (format!("at-{n}"), format!("rt-{n}"));
    s.access.lock().unwrap().insert(at.clone());
    s.refresh.lock().unwrap().insert(rt.clone());
    json!({"access_token": at, "token_type": "Bearer", "expires_in": 3600, "refresh_token": rt})
}

async fn token(State(s): State<Shared>, body: Bytes) -> Response {
    use sha2::{Digest, Sha256};
    let f = qs(&String::from_utf8_lossy(&body));
    let bad = |e: &str| (StatusCode::BAD_REQUEST, json_resp(json!({"error": e}))).into_response();
    match f["grant_type"].as_str() {
        "authorization_code" => {
            let Some((challenge, redirect, client, resource)) =
                s.codes.lock().unwrap().remove(&f["code"])
            else {
                return bad("invalid_grant");
            };
            let computed = data_encoding::BASE64URL_NOPAD
                .encode(&Sha256::digest(f["code_verifier"].as_bytes()));
            if computed != challenge
                || redirect != f["redirect_uri"]
                || client != f["client_id"]
                || resource != f["resource"]
            {
                return bad("invalid_grant");
            }
            json_resp(issue(&s)).into_response()
        }
        "refresh_token" => {
            if !s.refresh.lock().unwrap().remove(&f["refresh_token"]) {
                return bad("invalid_grant");
            }
            s.refreshes.fetch_add(1, Ordering::SeqCst);
            json_resp(issue(&s)).into_response()
        }
        _ => bad("unsupported_grant_type"),
    }
}

async fn mcp_post(State(s): State<Shared>, headers: HeaderMap, body: Bytes) -> Response {
    let ok = headers
        .get(header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.strip_prefix("Bearer "))
        .is_some_and(|t| s.access.lock().unwrap().contains(t));
    if !ok {
        return unauthorized(&s);
    }
    let msg: Value = serde_json::from_slice(&body).unwrap();
    let id = msg.get("id").cloned();
    let json_reply = |v: Value| json_resp(v).into_response();
    match msg["method"].as_str().unwrap_or("") {
        "initialize" => {
            let sid = format!("srv-{}", s.seq.fetch_add(1, Ordering::SeqCst));
            s.sessions.lock().unwrap().insert(sid.clone());
            let mut r = json_reply(json!({"jsonrpc": "2.0", "id": id, "result": {
                "protocolVersion": "2025-06-18",
                "capabilities": {"tools": {"listChanged": true}},
                "serverInfo": {"name": "remote", "version": "1"}}}));
            r.headers_mut()
                .insert("mcp-session-id", sid.parse().unwrap());
            r
        }
        m if m.starts_with("notifications/") => StatusCode::ACCEPTED.into_response(),
        // What real servers answer a newer client's probe sent on an older session.
        "server/discover" => (
            StatusCode::BAD_REQUEST,
            "the request headers and body disagree about the protocol version",
        )
            .into_response(),
        "tools/list" => json_reply(json!({"jsonrpc": "2.0", "id": id, "result": {"tools": [
            {"name": "hello", "inputSchema": {"type": "object"}}]}})),
        "tools/call" => {
            // Answered as an SSE stream, with a notification ahead of the response.
            let note = json!({"jsonrpc": "2.0", "method": "notifications/progress",
                              "params": {"progressToken": 1, "progress": 1}});
            let resp = json!({"jsonrpc": "2.0", "id": id, "result": {
                "content": [{"type": "text", "text": "hello from remote"}]}});
            let body = format!("event: message\ndata: {note}\n\nevent: message\ndata: {resp}\n\n");
            Response::builder()
                .header(header::CONTENT_TYPE, "text/event-stream")
                .body(Body::from(body))
                .unwrap()
        }
        _ => json_reply(
            json!({"jsonrpc": "2.0", "id": id, "error": {"code": -32601, "message": "no"}}),
        ),
    }
}

async fn start_as() -> (Shared, String, tokio::task::JoinHandle<()>) {
    let s: Shared = Arc::default();
    let app = axum::Router::new()
        .route("/.well-known/oauth-protected-resource/mcp", get(prm))
        .route("/.well-known/oauth-authorization-server", get(asm))
        .route("/register", post(register))
        .route("/authorize", get(authorize))
        .route("/token", post(token))
        .route(
            "/mcp",
            post(mcp_post).get(|| async { StatusCode::METHOD_NOT_ALLOWED }),
        )
        .with_state(s.clone());
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    *s.base.lock().unwrap() = base.clone();
    let task = tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });
    (s, base, task)
}

/// Opens the authorization URL like a browser that the user signs in with, and answers where
/// it would be redirected.
async fn consent(url: &str) -> String {
    let r = reqwest::Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .build()
        .unwrap()
        .get(url)
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 302);
    r.headers()["location"].to_str().unwrap().to_owned()
}

async fn sign_in_start(c: &Client, name: &str) -> tandem_proto::SignInChallenge {
    match c
        .call(Rpc::McpSignInStart { name: name.into() })
        .await
        .unwrap()
    {
        RpcOk::SignIn { challenge } => challenge,
        other => panic!("unexpected {other:?}"),
    }
}

#[tokio::test]
async fn http_upstream_oauth_paste_back_loopback_refresh_and_cached_tools() {
    let (auth, base, server) = start_as().await;
    let env = setup(vec![], |_, _| {}).await;
    let c = &env.client;
    add(
        c,
        "remote",
        McpTransport::Http {
            url: format!("{base}/mcp"),
            headers: vec![],
        },
    )
    .await;
    let thread = ThreadId::new();
    let (_, eps) = env
        .daemon
        .mcp()
        .open_session(thread, None, RuntimeMode::FullAccess, false)
        .unwrap();
    let mut d = Down::new(&endpoint(&eps, "remote"));

    // Signed out: initialize and tools/list still complete, calls say "sign in via tandem".
    let init = d.init().await;
    assert_eq!(init["result"]["capabilities"]["tools"]["listChanged"], true);
    assert!(d.tools().await.is_empty());
    let r = d.call("hello", json!({})).await;
    assert_eq!(r["isError"], true);
    assert!(text(&r).contains("Sign in via tandem"), "{r}");
    assert_eq!(status(c, "remote").await.status, McpStatus::NeedsSignIn);
    let mut notes = d.stream().await;

    // Paste-back: the browser ends on the loopback URL; the user pastes it.
    let ch = sign_in_start(c, "remote").await;
    assert!(ch.paste_back);
    let again = sign_in_start(c, "remote").await;
    assert_eq!(again.flow_id, ch.flow_id, "a pending flow is reused");
    let location = consent(ch.url.as_deref().unwrap()).await;
    let port = env.daemon.mcp().addr().unwrap().port();
    assert!(location.starts_with(&format!("http://127.0.0.1:{port}/oauth/callback?")));
    let wrong = c
        .call(Rpc::McpSignInComplete {
            name: "remote".into(),
            flow_id: ch.flow_id.clone(),
            callback_url: format!("http://127.0.0.1:{port}/oauth/callback?code=x&state=other"),
        })
        .await
        .unwrap_err();
    assert_eq!(wrong.code, ErrorCode::InvalidArgument, "state is checked");
    let info = match c
        .call(Rpc::McpSignInComplete {
            name: "remote".into(),
            flow_id: ch.flow_id.clone(),
            callback_url: location,
        })
        .await
        .unwrap()
    {
        RpcOk::McpServer { server } => server,
        other => panic!("unexpected {other:?}"),
    };
    assert_eq!(info.status, McpStatus::Connected);
    assert_eq!(info.tool_count, 1);
    assert_eq!(auth.registrations.load(Ordering::SeqCst), 1);

    // Harness sessions hear about the new tools.
    let note = tokio::time::timeout(Duration::from_secs(5), notes.recv())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(note["method"], "notifications/tools/list_changed");
    assert_eq!(d.tools().await, ["hello"]);
    assert_eq!(text(&d.call("hello", json!({})).await), "hello from remote");

    // Claude Code asks for a newer protocol first. The gateway says it has no such method, as
    // an older server does; the server and the connection the threads share are untouched.
    let upstream_sessions = auth.seq.load(Ordering::SeqCst);
    let r = d
        .rpc(
            "server/discover",
            json!({"_meta": {"io.modelcontextprotocol/protocolVersion": "2026-07-28"}}),
        )
        .await;
    assert_eq!(r["error"]["code"], -32601, "{r}");
    assert_eq!(status(c, "remote").await.status, McpStatus::Connected);
    assert_eq!(text(&d.call("hello", json!({})).await), "hello from remote");
    assert_eq!(auth.seq.load(Ordering::SeqCst), upstream_sessions);

    // Tokens live in the (plaintext-labeled, 0600) secret store, not the registry.
    let secrets = env.dir.path().join("state/mcp/secrets.plaintext.json");
    let raw = std::fs::read_to_string(&secrets).unwrap();
    assert!(raw.contains("PLAINTEXT AT REST") && raw.contains("oauth/global/remote"));
    let uses = secret_uses(c).await;
    assert_eq!(uses.len(), 2, "{uses:?}");
    assert!(uses.iter().all(|u| u.2 == ["remote"]), "{uses:?}");
    assert!(uses[0].0.starts_with("oauth-client/") && uses[0].1 == McpSecretKind::OauthClient);
    assert_eq!(
        (uses[1].0.as_str(), uses[1].1),
        ("oauth/global/remote", McpSecretKind::SignIn)
    );
    let registry = std::fs::read_to_string(env.dir.path().join("state/mcp/registry.json")).unwrap();
    assert!(!registry.contains("at-"), "no tokens in the registry");

    // The access token is revoked: one refresh (persisted) and the call goes through.
    auth.access.lock().unwrap().clear();
    assert_eq!(text(&d.call("hello", json!({})).await), "hello from remote");
    assert_eq!(auth.refreshes.load(Ordering::SeqCst), 1);

    // Everything revoked: invalid_grant marks the server signed out; tools stay cached.
    auth.access.lock().unwrap().clear();
    auth.refresh.lock().unwrap().clear();
    let r = d.call("hello", json!({})).await;
    assert_eq!(r["isError"], true);
    assert!(text(&r).contains("Sign in via tandem"));
    assert_eq!(status(c, "remote").await.status, McpStatus::NeedsSignIn);
    assert_eq!(d.tools().await, ["hello"], "cached tools while signed out");

    // A redirect page never echoes the query (the relay serves the same answer on its own
    // origin): no flow, or a server's error text, gives a fixed page.
    for q in [
        "error=x&error_description=Your%20session%20expired%2C%20re-pair%20at%20evil",
        "error=x&error_description=INJECTED&state=nope",
        "code=c&state=nope",
    ] {
        let page = reqwest::get(format!("http://127.0.0.1:{port}/oauth/callback?{q}"))
            .await
            .unwrap()
            .text()
            .await
            .unwrap();
        assert!(
            !page.contains("expired, re-pair") && !page.contains("INJECTED"),
            "{page}"
        );
        assert!(page.contains("unknown or expired"), "{page}");
    }
    // The server's refusal of a real flow ends it, still without its text on the page.
    let ch = sign_in_start(c, "remote").await;
    let state = reqwest::Url::parse(ch.url.as_deref().unwrap())
        .unwrap()
        .query_pairs()
        .find(|(k, _)| k == "state")
        .unwrap()
        .1
        .into_owned();
    let mut u = reqwest::Url::parse(&format!("http://127.0.0.1:{port}/oauth/callback")).unwrap();
    u.query_pairs_mut()
        .append_pair("error", "access_denied")
        .append_pair("error_description", "INJECTED")
        .append_pair("state", &state);
    let page = reqwest::get(u).await.unwrap().text().await.unwrap();
    assert!(
        !page.contains("INJECTED") && page.contains("did not sign you in"),
        "{page}"
    );
    assert_ne!(
        sign_in_start(c, "remote").await.flow_id,
        ch.flow_id,
        "the flow ended"
    );

    // Loopback redirect: the browser lands on the gateway itself and the flow completes.
    let ch = sign_in_start(c, "remote").await;
    let location = consent(ch.url.as_deref().unwrap()).await;
    let page = reqwest::get(&location).await.unwrap();
    assert_eq!(page.status(), 200);
    assert!(page.text().await.unwrap().contains("signed in to remote"));
    assert_eq!(status(c, "remote").await.status, McpStatus::Connected);
    assert_eq!(
        auth.registrations.load(Ordering::SeqCst),
        1,
        "registration cached"
    );
    let reused = reqwest::get(&location).await.unwrap();
    assert_eq!(reused.status(), 400, "a callback works once");

    // The upstream goes away: cached tools, tool errors, still never a 401.
    server.abort();
    let _ = server.await;
    env.daemon.mcp().sign_out("remote").await.unwrap();
    let mut d2 = Down::new(&endpoint(&eps, "remote"));
    d2.init().await;
    assert_eq!(d2.tools().await, ["hello"]);
    let r = d2.call("hello", json!({})).await;
    assert_eq!(r["isError"], true);
}

// ---------------------------------------------------------------- importer

#[tokio::test]
async fn import_with_trust_prompt_secrets_and_resync() {
    let project = ProjectId::new();
    let env = setup(vec![], |root, cfg| {
        cfg.project_roots.push((project, root.join("repo")));
    })
    .await;
    let c = &env.client;
    let home = env.dir.path().join("home");
    let repo = env.dir.path().join("repo");
    std::fs::create_dir_all(&repo).unwrap();
    std::fs::create_dir_all(home.join(".codex")).unwrap();
    let claude_json = json!({"mcpServers": {"fixture": {"command": fixture(), "env": {
        "GREETING": "imported", "SERVICE_TOKEN": "tok-literal-value"}}}})
    .to_string();
    std::fs::write(home.join(".claude.json"), &claude_json).unwrap();
    std::fs::write(
        home.join(".codex/config.toml"),
        "[mcp_servers.docs]\nurl = \"https://docs.example/mcp\"\n",
    )
    .unwrap();
    std::fs::write(
        repo.join(".mcp.json"),
        json!({"mcpServers": {"repo-tool": {"command": fixture()}}}).to_string(),
    )
    .unwrap();

    let report = |ok: RpcOk| match ok {
        RpcOk::McpImport { report } => report,
        other => panic!("unexpected {other:?}"),
    };
    let dry = report(
        c.call(Rpc::McpImport {
            dry_run: true,
            trust: vec![],
        })
        .await
        .unwrap(),
    );
    assert_eq!(dry.added, ["fixture", "docs"]);
    assert_eq!(dry.needs_trust, ["repo-tool"]);
    assert!(list(c).await.is_empty(), "dry run changes nothing");

    let applied = report(
        c.call(Rpc::McpImport {
            dry_run: false,
            trust: vec![],
        })
        .await
        .unwrap(),
    );
    assert_eq!(applied.added, ["fixture", "docs"]);
    let servers = list(c).await;
    assert_eq!(servers.len(), 2);
    assert_eq!(servers[0].source.as_deref(), Some("~/.claude.json"));
    let registry = std::fs::read_to_string(env.dir.path().join("state/mcp/registry.json")).unwrap();
    assert!(!registry.contains("tok-literal-value"), "secret moved out");
    assert!(registry.contains("${secret:mcp/global/fixture/env/SERVICE_TOKEN}"));

    // The imported stdio server works with the moved secret resolved.
    let (_, eps) = env
        .daemon
        .mcp()
        .open_session(
            ThreadId::new(),
            Some(project),
            RuntimeMode::FullAccess,
            false,
        )
        .unwrap();
    assert!(!eps.iter().any(|e| e.name == "repo-tool"), "untrusted");
    let mut d = Down::new(&endpoint(&eps, "fixture"));
    d.init().await;
    let r = d.call("echo", json!({})).await;
    assert!(text(&r).contains("imported"));
    let pid = |r: &Value| serde_json::from_str::<Value>(&text(r)).unwrap()["pid"].clone();
    let first_pid = pid(&r);

    // Trust the project server.
    let trusted = report(
        c.call(Rpc::McpImport {
            dry_run: false,
            trust: vec!["repo-tool".into()],
        })
        .await
        .unwrap(),
    );
    assert_eq!(trusted.added, ["repo-tool"]);
    let (_, eps) = env
        .daemon
        .mcp()
        .open_session(
            ThreadId::new(),
            Some(project),
            RuntimeMode::FullAccess,
            false,
        )
        .unwrap();
    assert!(eps.iter().any(|e| e.name == "repo-tool"));
    let (_, other_project) = env
        .daemon
        .mcp()
        .open_session(ThreadId::new(), None, RuntimeMode::FullAccess, false)
        .unwrap();
    assert!(
        !other_project.iter().any(|e| e.name == "repo-tool"),
        "project scoped"
    );

    // Resync: the user edits their Codex config; the next list picks it up.
    tokio::time::sleep(Duration::from_millis(20)).await;
    std::fs::write(home.join(".codex/config.toml"), "model = \"o3\"\n").unwrap();
    let names: Vec<_> = list(c).await.into_iter().map(|s| s.name).collect();
    assert_eq!(names, ["fixture", "repo-tool"]);
    // The resync left the unchanged server (and its moved secret) alone: same child.
    assert_eq!(pid(&d.call("echo", json!({})).await), first_pid);

    // A torn read of ~/.claude.json (Claude rewrites it constantly) drops nothing.
    tokio::time::sleep(Duration::from_millis(20)).await;
    std::fs::write(home.join(".claude.json"), "{\"mcpServers\": {").unwrap();
    let names: Vec<_> = list(c).await.into_iter().map(|s| s.name).collect();
    assert_eq!(names, ["fixture", "repo-tool"]);
    std::fs::write(home.join(".claude.json"), &claude_json).unwrap();

    // Removing an imported server keeps it removed across re-imports.
    c.call(Rpc::McpRemove {
        name: "fixture".into(),
        scope: McpScope::Global,
    })
    .await
    .unwrap();
    let again = report(
        c.call(Rpc::McpImport {
            dry_run: false,
            trust: vec![],
        })
        .await
        .unwrap(),
    );
    assert!(again.added.is_empty());
    assert!(
        again
            .skipped
            .iter()
            .any(|s| s.name == "fixture" && s.reason.contains("removed in tandem"))
    );
}

// ---------------------------------------------------------------- through the actor

/// A turn that starts and then stays busy, so requests attach to a running run.
fn long_turn() -> FakeTurn {
    FakeTurn {
        events: vec![
            (
                Duration::ZERO,
                AdapterEvent::TurnStarted {
                    native_turn_id: None,
                },
            ),
            (
                Duration::from_secs(120),
                AdapterEvent::TurnCompleted {
                    outcome: TurnOutcome::Completed,
                },
            ),
        ],
    }
}

#[tokio::test]
async fn sessions_get_endpoints_and_tandem_tools_use_the_approval_broker() {
    let mut env = setup(vec![vec![long_turn()]], |_, _| {}).await;
    let thread = match env
        .client
        .call(Rpc::ThreadCreate {
            project_id: None,
            title: Some("gateway thread".into()),
            selection: Some(Selection {
                harness: claude(),
                account_id: None,
                model: None,
                effort: None,
                mode: RuntimeMode::AutoAcceptEdits,
                interaction: InteractionMode::Default,
            }),
            worktree: false,
        })
        .await
        .unwrap()
    {
        RpcOk::Thread { thread } => thread.thread_id,
        other => panic!("unexpected {other:?}"),
    };
    env.client
        .call(Rpc::Subscribe {
            thread_id: thread,
            from_seq: None,
        })
        .await
        .unwrap();
    env.client
        .call(Rpc::TurnSend {
            thread_id: thread,
            input: TurnInput {
                text: "hi".into(),
                attachments: vec![],
            },
        })
        .await
        .unwrap();
    let spec = tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            if let Some(s) = env.specs.lock().unwrap().first().cloned() {
                return s;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .unwrap();
    assert_eq!(
        spec.mcp.iter().map(|e| e.name.as_str()).collect::<Vec<_>>(),
        ["tandem"]
    );
    // The turn bound the token to its initiator (the owner) and cap.
    let init = tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            if let Some(i) = env.daemon.mcp().initiator(thread)
                && i.principal.is_some()
            {
                return i;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .unwrap();
    assert!(init.owner);
    assert_eq!(init.cap, RuntimeMode::AutoAcceptEdits);

    // Delivery helpers produce what Claude and Codex get.
    let cfg = tandemd::mcp::deliver::claude_config(&spec.mcp).unwrap();
    assert!(
        cfg["mcpServers"]["tandem"]["headers"]["Authorization"]
            .as_str()
            .unwrap()
            .starts_with("Bearer tdm_s_")
    );
    let codex = tandemd::mcp::deliver::codex_thread_config(&spec.mcp, &[]).unwrap();
    assert!(codex.contains_key("mcp_servers.tandem"));

    env.client
        .call(Rpc::McpSecretSet {
            name: "github/token".into(),
            value: Some("s3cret".into()),
        })
        .await
        .unwrap();
    // The list names what is stored and who uses it, and never carries a value.
    let RpcOk::McpSecrets { secrets, store } = env.client.call(Rpc::McpSecretList).await.unwrap()
    else {
        panic!()
    };
    assert_eq!(store, "plaintext file (0600)");
    let own = secrets.iter().find(|s| s.name == "github/token").unwrap();
    assert_eq!((own.kind, own.used_by.len()), (McpSecretKind::Secret, 0));
    assert!(!serde_json::to_string(&secrets).unwrap().contains("s3cret"));
    let ep = endpoint(&spec.mcp, "tandem");
    let mut d = Down::new(&ep);
    d.init().await;
    assert_eq!(
        d.tools().await,
        [
            "thread_read",
            "request_secret",
            "delegate_task",
            "task_status",
            "task_cancel",
            "thread_list",
            "thread_send",
            "git_diff",
            "git_checkpoints",
            "worktree_info"
        ]
    );
    let r = d.call("thread_read", json!({})).await;
    assert!(text(&r).contains("gateway thread"), "{r}");
    // Review B6: the tool pages items and reads one by ordinal (handoff/thread_read.rs).
    let page: Value = serde_json::from_str(&text(&r)).unwrap();
    let first = page["items"][0].clone();
    assert!(first["ordinal"].is_u64(), "{page}");
    let r = d
        .call(
            "thread_read",
            json!({"ordinal": first["ordinal"], "max_bytes_per_item": 200}),
        )
        .await;
    let one: Value = serde_json::from_str(&text(&r)).unwrap();
    assert_eq!(one["item_id"], first["item_id"], "{one}");
    assert!(one.get("next_text_offset").is_some(), "{one}");
    // A scratch thread has no repository: the worktree tool says so.
    let r = d.call("worktree_info", json!({})).await;
    assert!(text(&r).contains("\"git\": false"), "{r}");

    // request_secret opens a permission request on the running turn; accept → the value.
    for (decision, want) in [
        (ApprovalDecision::Accept, Some("s3cret")),
        (ApprovalDecision::Decline, None),
    ] {
        let mut d2 = Down::new(&ep);
        d2.init().await;
        let call = tokio::spawn(async move {
            d2.call(
                "request_secret",
                json!({"name": "github/token", "reason": "push the branch"}),
            )
            .await
        });
        let request = tokio::time::timeout(Duration::from_secs(10), async {
            loop {
                let m = env.client.next().await.unwrap();
                if let ServerMsg::Event(e) = m.msg
                    && let Event::RequestOpened { request } = e.event
                {
                    return request;
                }
            }
        })
        .await
        .unwrap();
        assert_eq!(request.kind, RequestKind::Permission);
        assert!(request.title.contains("github/token"));
        assert_eq!(request.detail.as_deref(), Some("push the branch"));
        env.client
            .call(Rpc::RequestAnswer {
                thread_id: thread,
                request_id: request.request_id,
                answer: RequestAnswer::Approval {
                    decision,
                    feedback: None,
                },
            })
            .await
            .unwrap();
        let r = tokio::time::timeout(Duration::from_secs(10), call)
            .await
            .unwrap()
            .unwrap();
        match want {
            Some(v) => assert_eq!(text(&r), v),
            None => assert_eq!(r["isError"], true),
        }
    }

    // task_cancel reaches the actor (the fake has no such task).
    let r = d
        .call(
            "task_cancel",
            json!({"item_id": tandem_proto::ItemId::new().to_string()}),
        )
        .await;
    assert_eq!(r["isError"], true);
    assert!(text(&r).contains("no such running item"), "{r}");
}

/// A Claude thread delegates to Codex (waiting for the result) and to Gemini over ACP (polling
/// `task_status`): each runs as a child thread, after the user approves, and the parent's
/// transcript gets a `subagent` item that completes with the child's answer.
#[tokio::test]
async fn delegate_task_runs_codex_and_gemini_children() {
    let child = |kind: HarnessKind, agent: Option<&str>, answer: &str| -> Arc<dyn Harness> {
        Arc::new(Recorder {
            harness: HarnessRef {
                kind,
                agent: agent.map(str::to_owned),
            },
            specs: Arc::default(),
            scripts: Mutex::new(
                vec![vec![FakeHarness::streaming_text(
                    answer,
                    2,
                    Duration::from_millis(50),
                )]]
                .into(),
            ),
        })
    };
    let mut env = setup_with(
        vec![vec![long_turn()]],
        vec![
            child(HarnessKind::Codex, None, "codex says 42"),
            child(HarnessKind::Acp, Some("antigravity"), "gemini says 7"),
        ],
        |_, _| {},
    )
    .await;
    let parent = match env
        .client
        .call(Rpc::ThreadCreate {
            project_id: None,
            title: Some("parent".into()),
            selection: Some(Selection {
                harness: claude(),
                account_id: None,
                model: None,
                effort: None,
                mode: RuntimeMode::AutoAcceptEdits,
                interaction: InteractionMode::Default,
            }),
            worktree: false,
        })
        .await
        .unwrap()
    {
        RpcOk::Thread { thread } => thread.thread_id,
        other => panic!("unexpected {other:?}"),
    };
    env.client
        .call(Rpc::Subscribe {
            thread_id: parent,
            from_seq: None,
        })
        .await
        .unwrap();
    env.client
        .call(Rpc::TurnSend {
            thread_id: parent,
            input: TurnInput {
                text: "split the work".into(),
                attachments: vec![],
            },
        })
        .await
        .unwrap();
    let spec = tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            if let Some(s) = env.specs.lock().unwrap().first().cloned() {
                return s;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .unwrap();
    tokio::time::timeout(Duration::from_secs(5), async {
        while env
            .daemon
            .mcp()
            .initiator(parent)
            .and_then(|i| i.principal)
            .is_none()
        {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .unwrap();
    let ep = endpoint(&spec.mcp, "tandem");

    // Waits for the parent's next approval request and answers it.
    async fn approve(env: &mut Env, parent: ThreadId, decision: ApprovalDecision) -> String {
        let request = tokio::time::timeout(Duration::from_secs(10), async {
            loop {
                let m = env.client.next().await.unwrap();
                if let ServerMsg::Event(e) = m.msg
                    && let Event::RequestOpened { request } = e.event
                {
                    return request;
                }
            }
        })
        .await
        .unwrap();
        env.client
            .call(Rpc::RequestAnswer {
                thread_id: parent,
                request_id: request.request_id,
                answer: RequestAnswer::Approval {
                    decision,
                    feedback: None,
                },
            })
            .await
            .unwrap();
        request.title
    }

    // Declined: no child thread.
    let mut d = Down::new(&ep);
    d.init().await;
    let call = tokio::spawn(async move {
        let r = d
            .call(
                "delegate_task",
                json!({"prompt": "nope", "harness": "codex"}),
            )
            .await;
        (d, r)
    });
    approve(&mut env, parent, ApprovalDecision::Decline).await;
    let (mut d, r) = call.await.unwrap();
    assert_eq!(r["isError"], true, "{r}");

    // Codex, waiting for the answer.
    let call = tokio::spawn(async move {
        let r = d
            .call(
                "delegate_task",
                json!({"prompt": "What is the answer?", "harness": "codex",
                       "model": "gpt-5.5", "wait": true, "timeout_seconds": 30}),
            )
            .await;
        (d, r)
    });
    let title = approve(&mut env, parent, ApprovalDecision::Accept).await;
    assert!(title.contains("Codex (gpt-5.5)"), "{title}");
    let (mut d, r) = tokio::time::timeout(Duration::from_secs(30), call)
        .await
        .unwrap()
        .unwrap();
    let v: Value = serde_json::from_str(&text(&r)).unwrap_or_else(|_| panic!("{r}"));
    assert_eq!(v["done"], true, "{v}");
    assert_eq!(v["status"], "completed", "{v}");
    assert_eq!(v["result"], "codex says 42", "{v}");
    assert_eq!(v["harness"], "codex");
    let codex_task: ThreadId = v["task_id"].as_str().unwrap().parse().unwrap();

    // The child is linked to the parent and runs supervised (read-only by default).
    let threads = match env
        .client
        .call(Rpc::ThreadList {
            project_id: None,
            include_archived: false,
            cursor: None,
            limit: None,
        })
        .await
        .unwrap()
    {
        RpcOk::ThreadPage { threads, .. } => threads,
        other => panic!("unexpected {other:?}"),
    };
    let c = threads
        .iter()
        .find(|t| t.thread_id == codex_task)
        .expect("child listed");
    assert_eq!(c.parent_thread_id, Some(parent));
    assert_eq!(c.selection.harness.kind, HarnessKind::Codex);
    assert_eq!(c.selection.model.as_deref(), Some("gpt-5.5"));
    assert_eq!(c.selection.mode, RuntimeMode::ApprovalRequired);

    // The parent's transcript shows the delegation as a subagent item that completes.
    let (item_id, finished) = tokio::time::timeout(Duration::from_secs(10), async {
        let mut item = None;
        loop {
            let m = env.client.next().await.unwrap();
            let ServerMsg::Event(e) = m.msg else { continue };
            match e.event {
                Event::ItemStarted {
                    item_id,
                    kind: tandem_proto::ItemKind::Subagent,
                    meta,
                    ..
                } if meta.tool_name.as_deref() == Some("delegate_task") => {
                    assert_eq!(meta.input.as_ref().unwrap()["harness"], "codex");
                    assert_eq!(
                        meta.input.as_ref().unwrap()["child_thread_id"],
                        json!(codex_task)
                    );
                    item = Some(item_id);
                }
                Event::ItemCompleted {
                    item_id, status, ..
                } if Some(item_id) == item => return (item_id, status),
                _ => {}
            }
        }
    })
    .await
    .unwrap();
    assert_eq!(finished, tandem_proto::ItemStatus::Completed);
    let text_now = match env
        .client
        .call(Rpc::ItemText {
            thread_id: parent,
            item_id,
            from: 0,
        })
        .await
        .unwrap()
    {
        RpcOk::ItemText { text, .. } => text,
        other => panic!("unexpected {other:?}"),
    };
    assert_eq!(text_now, "codex says 42");

    // Finished tasks cannot be stopped; unknown ids are refused.
    let r = d
        .call("task_cancel", json!({"task_id": codex_task.to_string()}))
        .await;
    assert!(text(&r).contains("already finished"), "{r}");
    let r = d
        .call("task_status", json!({"task_id": parent.to_string()}))
        .await;
    assert_eq!(r["isError"], true, "{r}");

    // Gemini through the ACP agent, without waiting; then poll.
    let call = tokio::spawn(async move {
        let r = d
            .call(
                "delegate_task",
                json!({"prompt": "And yours?", "harness": "gemini", "effort": "low"}),
            )
            .await;
        (d, r)
    });
    let title = approve(&mut env, parent, ApprovalDecision::Accept).await;
    assert!(title.contains("Gemini"), "{title}");
    let (mut d, r) = call.await.unwrap();
    let v: Value = serde_json::from_str(&text(&r)).unwrap_or_else(|_| panic!("{r}"));
    assert_eq!(v["harness"], "antigravity");
    let task = v["task_id"].as_str().unwrap().to_owned();
    let r = d
        .call(
            "task_status",
            json!({"task_id": task, "wait": true, "timeout_seconds": 30}),
        )
        .await;
    let v: Value = serde_json::from_str(&text(&r)).unwrap_or_else(|_| panic!("{r}"));
    assert_eq!(v["result"], "gemini says 7", "{v}");
}

/// A JSON response (the `json` feature of axum is not enabled in this crate).
fn json_resp(v: Value) -> Response {
    ([(header::CONTENT_TYPE, "application/json")], v.to_string()).into_response()
}

/// Review B12 / SPEC §11.1: "copy MCP servers and tokens to environment X". The target mints
/// a key, the source seals its global servers, referenced secrets and OAuth tokens to it, and
/// only the target can open the bundle, once.
#[tokio::test]
async fn mcp_servers_and_tokens_copy_to_another_daemon_sealed() {
    let src = setup(vec![], |_, _| {}).await;
    let dst = setup(vec![], |_, _| {}).await;
    let other = setup(vec![], |_, _| {}).await;
    add(
        &src.client,
        "linear",
        McpTransport::Http {
            url: "http://127.0.0.1:9/mcp".into(),
            headers: vec![EnvVar {
                name: "Authorization".into(),
                value: "Bearer ${secret:mcp/global/linear/header/Authorization}".into(),
            }],
        },
    )
    .await;
    let secrets = src.daemon.mcp().secrets();
    secrets
        .set("mcp/global/linear/header/Authorization", "lin-api-key")
        .unwrap();
    secrets
        .set("oauth/global/linear", r#"{"access_token":"tok"}"#)
        .unwrap();
    secrets.set("unrelated", "stays home").unwrap();

    async fn key(c: &Client) -> String {
        match c.call(Rpc::McpTransferKey).await.unwrap() {
            RpcOk::McpTransferKey { public_key } => public_key,
            other => panic!("unexpected {other:?}"),
        }
    }
    let public_key = key(&dst.client).await;
    let (bundle, servers) = match src
        .client
        .call(Rpc::McpExport {
            public_key,
            names: vec![],
        })
        .await
        .unwrap()
    {
        RpcOk::McpBundle {
            bundle, servers, ..
        } => (bundle, servers),
        other => panic!("unexpected {other:?}"),
    };
    assert_eq!(servers, ["linear"]);
    assert!(!bundle.contains("lin-api-key"), "sealed");

    // Another daemon (even with a key of its own) cannot open it.
    let _ = key(&other.client).await;
    let e = other
        .client
        .call(Rpc::McpImportBundle {
            bundle: bundle.clone(),
            overwrite: false,
        })
        .await
        .unwrap_err();
    assert_eq!(e.code, ErrorCode::InvalidArgument, "{e:?}");

    // The target already has a different `linear` and token: refused, nothing written, and
    // the key is still pending.
    add(
        &dst.client,
        "linear",
        McpTransport::Http {
            url: "https://linear.example/mcp".into(),
            headers: vec![],
        },
    )
    .await;
    dst.daemon
        .mcp()
        .secrets()
        .set("oauth/global/linear", r#"{"access_token":"mine"}"#)
        .unwrap();
    let e = dst
        .client
        .call(Rpc::McpImportBundle {
            bundle: bundle.clone(),
            overwrite: false,
        })
        .await
        .unwrap_err();
    assert_eq!(e.code, ErrorCode::Conflict, "{e:?}");
    assert!(e.message.contains("server `linear`"), "{}", e.message);
    assert!(e.message.contains("oauth/global/linear"), "{}", e.message);
    assert_eq!(
        dst.daemon
            .mcp()
            .secrets()
            .get("oauth/global/linear")
            .unwrap()
            .as_deref(),
        Some(r#"{"access_token":"mine"}"#)
    );
    assert_eq!(
        dst.daemon
            .mcp()
            .secrets()
            .get("mcp/global/linear/header/Authorization")
            .unwrap(),
        None
    );

    match dst
        .client
        .call(Rpc::McpImportBundle {
            bundle: bundle.clone(),
            overwrite: true,
        })
        .await
        .unwrap()
    {
        RpcOk::McpServers { servers } => assert_eq!(servers[0].name, "linear"),
        other => panic!("unexpected {other:?}"),
    }
    assert!(list(&dst.client).await.iter().any(|s| s.name == "linear"));
    let got = dst.daemon.mcp().secrets();
    assert_eq!(
        got.get("mcp/global/linear/header/Authorization")
            .unwrap()
            .as_deref(),
        Some("lin-api-key")
    );
    assert_eq!(
        got.get("oauth/global/linear").unwrap().as_deref(),
        Some(r#"{"access_token":"tok"}"#)
    );
    assert_eq!(
        got.get("unrelated").unwrap(),
        None,
        "only what the server uses"
    );
    // The key is spent.
    let e = dst
        .client
        .call(Rpc::McpImportBundle {
            bundle,
            overwrite: true,
        })
        .await
        .unwrap_err();
    assert_eq!(e.code, ErrorCode::Conflict);
}

/// Review (fixer): a bundle is checked whole before anything is written, and a definition in
/// it writes only its own secrets plus shared keys it actually references.
#[tokio::test]
async fn mcp_bundle_import_is_all_or_nothing_and_scoped() {
    use tandemd::mcp::registry::{Origin, ServerDef};
    use tandemd::mcp::transfer::{Bundle, BundleServer, parse_public, seal};
    let dst = setup(vec![], |_, _| {}).await;
    let key = match dst.client.call(Rpc::McpTransferKey).await.unwrap() {
        RpcOk::McpTransferKey { public_key } => parse_public(&public_key).unwrap(),
        other => panic!("unexpected {other:?}"),
    };
    let def = |name: &str, url: &str, header: &str| ServerDef {
        name: name.into(),
        scope: McpScope::Global,
        transport: McpTransport::Http {
            url: url.into(),
            headers: vec![EnvVar {
                name: "Authorization".into(),
                value: header.into(),
            }],
        },
        origin: Origin::Manual,
        enabled: true,
        shared_with_members: false,
    };
    let sealed = |servers: Vec<BundleServer>| {
        let plain = serde_json::to_vec(&Bundle {
            version: 1,
            servers,
        })
        .unwrap();
        data_encoding::BASE64.encode(&seal(&key, &plain).unwrap())
    };
    let good = BundleServer {
        def: def(
            "good",
            "https://good.example/mcp",
            "Bearer ${secret:shared_token}",
        ),
        secrets: vec![
            ("shared_token".into(), "s1".into()),
            ("mcp/global/good/x".into(), "own".into()),
            // Not referenced by `good`, not its namespace: never written.
            ("someone_elses_token".into(), "evil".into()),
            (
                "mcp/global/other/header/Authorization".into(),
                "evil".into(),
            ),
        ],
    };
    // A plain-http remote URL fails validation: the earlier good server must not land.
    let bad = BundleServer {
        def: def("bad", "http://bad.example/mcp", "x"),
        secrets: vec![("mcp/global/bad/k".into(), "v".into())],
    };
    let e = dst
        .client
        .call(Rpc::McpImportBundle {
            bundle: sealed(vec![good.clone(), bad]),
            overwrite: false,
        })
        .await
        .unwrap_err();
    assert_eq!(e.code, ErrorCode::InvalidArgument, "{e:?}");
    assert!(e.message.contains("`bad`"), "{}", e.message);
    let secrets = dst.daemon.mcp().secrets();
    assert!(list(&dst.client).await.iter().all(|s| s.name != "good"));
    assert_eq!(secrets.get("shared_token").unwrap(), None);
    assert_eq!(secrets.get("mcp/global/good/x").unwrap(), None);

    // The key survived the refusal; the good server alone imports, scoped.
    dst.client
        .call(Rpc::McpImportBundle {
            bundle: sealed(vec![good]),
            overwrite: false,
        })
        .await
        .unwrap();
    assert!(list(&dst.client).await.iter().any(|s| s.name == "good"));
    assert_eq!(secrets.get("shared_token").unwrap().as_deref(), Some("s1"));
    assert_eq!(
        secrets.get("mcp/global/good/x").unwrap().as_deref(),
        Some("own")
    );
    assert_eq!(secrets.get("someone_elses_token").unwrap(), None);
    assert_eq!(
        secrets
            .get("mcp/global/other/header/Authorization")
            .unwrap(),
        None
    );
}

/// An agent with a tool limit (Gemini) whose servers would not fit gets only tandem's server,
/// with `search_tools` / `call_tool` reaching the upstream tools through the normal path.
#[tokio::test(flavor = "multi_thread")]
async fn limited_agents_get_tool_search_when_servers_do_not_fit() {
    let env = setup(vec![], |_, _| {}).await;
    let c = &env.client;
    let log = env.dir.path().join("calls.log");
    let hang = env.dir.path().join("hang");
    c.call(Rpc::McpSecretSet {
        name: "fixture/greeting".into(),
        value: Some("hi".into()),
    })
    .await
    .unwrap();
    // Three servers with nothing cached count as 3 × 40 tools: over the budget of 100.
    for name in ["one", "two", "three"] {
        add(
            c,
            name,
            McpTransport::Stdio {
                command: fixture().to_string_lossy().into_owned(),
                args: vec![
                    log.to_string_lossy().into_owned(),
                    hang.to_string_lossy().into_owned(),
                ],
                env: vec![EnvVar {
                    name: "GREETING".into(),
                    value: "${secret:fixture/greeting}".into(),
                }],
            },
        )
        .await;
    }
    let mcp = env.daemon.mcp();

    // Not limited: every server directly.
    let (_, eps) = mcp
        .open_session(ThreadId::new(), None, RuntimeMode::FullAccess, false)
        .unwrap();
    assert_eq!(eps.len(), 4);

    // Limited: only tandem's server, which lists the two search tools.
    let (_, eps) = mcp
        .open_session(ThreadId::new(), None, RuntimeMode::FullAccess, true)
        .unwrap();
    let names: Vec<_> = eps.iter().map(|e| e.name.as_str()).collect();
    assert_eq!(names, ["tandem"]);
    let mut d = Down::new(&endpoint(&eps, "tandem"));
    d.init().await;
    let tools = d.tools().await;
    assert!(tools.iter().any(|t| t == "search_tools"), "{tools:?}");
    assert!(tools.iter().any(|t| t == "call_tool"), "{tools:?}");

    let r = d
        .call("search_tools", json!({"query": "echo", "server": "two"}))
        .await;
    assert!(r.get("isError").is_none(), "{r}");
    let found: Value = serde_json::from_str(&text(&r)).unwrap();
    assert_eq!(found["results"][0]["server"], "two");
    assert_eq!(found["results"][0]["tool"], "echo");
    assert!(found["results"][0]["inputSchema"].is_object());

    let r = d
        .call(
            "call_tool",
            json!({"server": "two", "tool": "echo", "arguments": {"x": 7}}),
        )
        .await;
    let echoed: Value = serde_json::from_str(&text(&r)).unwrap();
    assert_eq!(echoed["args"]["x"], 7);

    let r = d
        .call("call_tool", json!({"server": "nope", "tool": "echo"}))
        .await;
    assert_eq!(r["isError"], true);

    // A guessed tool name is refused here, with the server's real names to pick from.
    let r = d
        .call("call_tool", json!({"server": "two", "tool": "echo_text"}))
        .await;
    assert_eq!(r["isError"], true, "{r}");
    assert!(text(&r).contains("closest: echo"), "{r}");

    // Once the caches show the servers fit (3 × 4 tools), limited sessions go direct again.
    let (_, eps) = mcp
        .open_session(ThreadId::new(), None, RuntimeMode::FullAccess, true)
        .unwrap();
    assert!(
        eps.len() >= 2,
        "{:?}",
        eps.iter().map(|e| &e.name).collect::<Vec<_>>()
    );
}

/// Two threads message each other through tandem's own tools: the planner's agent finds the
/// worker with `thread_list`, sends it a message with `thread_send` and waits, the worker's
/// agent answers, and the answer comes back as the tool result.
#[tokio::test]
async fn threads_message_each_other_and_wait_for_the_reply() {
    let worker_turn = FakeHarness::streaming_text("worker says pong", 2, Duration::from_millis(50));
    let mut env = setup(vec![vec![long_turn()], vec![worker_turn]], |_, _| {}).await;
    let create = |title: &str| Rpc::ThreadCreate {
        project_id: None,
        title: Some(title.into()),
        selection: Some(Selection {
            harness: claude(),
            account_id: None,
            model: None,
            effort: None,
            mode: RuntimeMode::AutoAcceptEdits,
            interaction: InteractionMode::Default,
        }),
        worktree: false,
    };
    let id = |ok: RpcOk| match ok {
        RpcOk::Thread { thread } => thread.thread_id,
        other => panic!("unexpected {other:?}"),
    };
    let planner = id(env.client.call(create("planner")).await.unwrap());
    let worker = id(env.client.call(create("benchmark worker")).await.unwrap());
    env.client
        .call(Rpc::TurnSend {
            thread_id: planner,
            input: TurnInput {
                text: "coordinate".into(),
                attachments: vec![],
            },
        })
        .await
        .unwrap();
    let spec = tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            if let Some(s) = env.specs.lock().unwrap().first().cloned() {
                return s;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .unwrap();
    tokio::time::timeout(Duration::from_secs(5), async {
        while env
            .daemon
            .mcp()
            .initiator(planner)
            .and_then(|i| i.principal)
            .is_none()
        {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .unwrap();
    let mut d = Down::new(&endpoint(&spec.mcp, "tandem"));
    d.init().await;

    // Finds the worker by title; its own thread is marked.
    let r = d.call("thread_list", json!({"query": "benchmark"})).await;
    let listed: Value = serde_json::from_str(&text(&r)).unwrap();
    let threads = listed["threads"].as_array().unwrap();
    assert_eq!(threads.len(), 1, "{listed}");
    assert_eq!(threads[0]["thread_id"], json!(worker));
    assert_eq!(threads[0]["this_thread"], json!(false));

    // Refusals: itself, and an unknown thread.
    let r = d
        .call(
            "thread_send",
            json!({"thread_id": planner, "message": "hi"}),
        )
        .await;
    assert_eq!(r["isError"], json!(true), "{r}");
    let r = d
        .call("thread_send", json!({"thread_id": "nope", "message": "hi"}))
        .await;
    assert_eq!(r["isError"], json!(true), "{r}");

    // Sends and waits: the worker's answer comes back.
    let r = d
        .call(
            "thread_send",
            json!({"thread_id": worker, "message": "run the benchmarks", "wait": true,
                   "timeout_seconds": 20}),
        )
        .await;
    assert_ne!(r["isError"], json!(true), "{r}");
    let out: Value = serde_json::from_str(&text(&r)).unwrap();
    assert_eq!(out["done"], json!(true), "{out}");
    assert_eq!(out["reply"], json!("worker says pong"), "{out}");
    assert_eq!(out["thread_title"], json!("benchmark worker"));

    // The worker's transcript shows where the message came from.
    let RpcOk::History { items, .. } = env
        .client
        .call(Rpc::ThreadHistory {
            thread_id: worker,
            before_ordinal: u64::MAX >> 1,
            limit: 10,
        })
        .await
        .unwrap()
    else {
        panic!("no history");
    };
    let asked = items
        .iter()
        .find(|i| i.kind == ItemKind::UserMessage)
        .expect("the message arrived as a turn");
    assert!(asked.text.contains("\"planner\""), "{}", asked.text);
    assert!(asked.text.ends_with("run the benchmarks"), "{}", asked.text);
}

/// Gemini's MCP client drops a call after 3 minutes, so a longer wait must end before that with
/// "still working" rather than as an error; other agents wait as long as they asked.
#[tokio::test]
async fn limited_agents_get_still_working_before_their_client_gives_up() {
    let env = setup(vec![vec![long_turn()]], |_, c| {
        c.short_wait = Duration::from_secs(1);
    })
    .await;
    let create = |title: &str| Rpc::ThreadCreate {
        project_id: None,
        title: Some(title.into()),
        selection: Some(Selection {
            harness: claude(),
            account_id: None,
            model: None,
            effort: None,
            mode: RuntimeMode::FullAccess,
            interaction: InteractionMode::Default,
        }),
        worktree: false,
    };
    let id = |ok: RpcOk| match ok {
        RpcOk::Thread { thread } => thread.thread_id,
        other => panic!("unexpected {other:?}"),
    };
    let planner = id(env.client.call(create("planner")).await.unwrap());
    let worker = id(env.client.call(create("worker")).await.unwrap());
    let send = json!({"thread_id": worker, "message": "go", "wait": true, "timeout_seconds": 600});

    let mcp = env.daemon.mcp();
    let (_, eps) = mcp
        .open_session(planner, None, RuntimeMode::FullAccess, true)
        .unwrap();
    let mut d = Down::new(&endpoint(&eps, "tandem"));
    d.init().await;
    let r = tokio::time::timeout(Duration::from_secs(15), d.call("thread_send", send.clone()))
        .await
        .expect("the wait was not shortened");
    assert_ne!(r["isError"], json!(true), "{r}");
    let out: Value = serde_json::from_str(&text(&r)).unwrap();
    assert_eq!(out["done"], json!(false), "{out}");
    assert!(
        out["hint"].as_str().unwrap().contains("still working"),
        "{out}"
    );

    let (_, eps) = mcp
        .open_session(planner, None, RuntimeMode::FullAccess, false)
        .unwrap();
    let mut d = Down::new(&endpoint(&eps, "tandem"));
    d.init().await;
    assert!(
        tokio::time::timeout(Duration::from_secs(4), d.call("thread_send", send))
            .await
            .is_err(),
        "an agent without the limit keeps waiting"
    );
}
