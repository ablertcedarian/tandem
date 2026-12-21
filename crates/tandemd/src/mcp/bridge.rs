//! `tandemd mcp-bridge`: one gateway server as a stdio MCP server, for agents that speak only
//! stdio MCP (ACP agents that do not advertise `mcpCapabilities.http`, e.g. Antigravity's `agy
//! acp`). The ACP driver lists it in `session/new.mcpServers` as
//! `{command: <tandemd>, args: ["mcp-bridge", "--url", <gateway url>], env: [TANDEM_MCP_TOKEN]}`.
//!
//! A transparent proxy: every JSON-RPC line on stdin is POSTed to the streamable-HTTP endpoint
//! (bearer, `Mcp-Session-Id`, `MCP-Protocol-Version`), and every message the server sends back
//! (a JSON body, a batch, or each event of an SSE reply, server requests included) is written
//! to stdout, one per line. Client replies to server requests travel the same way (the server
//! answers 202). Server notifications outside any request arrive on the optional GET stream.
//! Ids are never rewritten: the agent and the gateway see each other's.
//!
//! The bearer never goes on argv: it comes from an environment variable (default
//! `TANDEM_MCP_TOKEN`), which the agent sets for this process only. `http://` is accepted only
//! for loopback hosts, so the bearer cannot leave the machine in clear text.

use std::sync::{Arc, RwLock};
use std::time::Duration;

use futures::StreamExt;
use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt, AsyncRead, AsyncWrite, AsyncWriteExt, BufReader};
use tokio::sync::mpsc;
use tokio::task::JoinSet;

use super::upstream::{SseParser, is_loopback};

/// Environment variable the bearer comes from unless `--token-env` names another.
pub const TOKEN_ENV: &str = "TANDEM_MCP_TOKEN";

/// What one bridge talks to.
#[derive(Debug, Clone)]
pub struct BridgeConfig {
    pub url: reqwest::Url,
    pub token: Option<String>,
}

impl BridgeConfig {
    /// Checks the URL (https, or http to a loopback host) and takes the token.
    pub fn new(url: &str, token: Option<String>) -> Result<Self, String> {
        let url = reqwest::Url::parse(url).map_err(|e| format!("bad --url: {e}"))?;
        match url.scheme() {
            "https" => {}
            "http" if is_loopback(&url) => {}
            _ => return Err("--url must be https, or http to a loopback host".into()),
        }
        Ok(Self {
            url,
            token: token.filter(|t| !t.trim().is_empty()),
        })
    }
}

struct Conn {
    http: reqwest::Client,
    cfg: BridgeConfig,
    session: RwLock<Option<String>>,
    protocol: RwLock<Option<String>>,
    out: mpsc::UnboundedSender<Value>,
}

fn read<T: Clone>(l: &RwLock<Option<T>>) -> Option<T> {
    l.read()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .clone()
}

fn write<T>(l: &RwLock<Option<T>>, v: T) {
    *l.write().unwrap_or_else(std::sync::PoisonError::into_inner) = Some(v);
}

impl Conn {
    fn request(&self, method: reqwest::Method) -> reqwest::RequestBuilder {
        let mut b = self.http.request(method, self.cfg.url.clone());
        if let Some(t) = &self.cfg.token {
            b = b.bearer_auth(t.trim());
        }
        if let Some(s) = read(&self.session) {
            b = b.header("Mcp-Session-Id", s);
        }
        if let Some(p) = read(&self.protocol) {
            b = b.header("MCP-Protocol-Version", p);
        }
        b
    }

    /// Writes a message from the server to the agent, learning the protocol version from an
    /// `initialize` answer on the way.
    fn deliver(&self, msg: Value, initialize_id: Option<&Value>) {
        if let Some(id) = initialize_id
            && msg.get("id") == Some(id)
            && let Some(v) = msg["result"]["protocolVersion"].as_str()
        {
            write(&self.protocol, v.to_owned());
        }
        let _ = self.out.send(msg);
    }

    /// An error answer for a request the server never answered, so the agent never waits.
    fn fail(&self, msg: &Value, message: String) {
        if let Some(id) = msg.get("id").filter(|_| msg.get("method").is_some()) {
            let _ = self.out.send(json!({"jsonrpc": "2.0", "id": id,
                "error": {"code": -32603, "message": message}}));
        }
    }

    /// POSTs one message from the agent and relays whatever the server sends back.
    async fn post(&self, msg: Value) {
        let initialize = (msg["method"] == "initialize").then(|| msg["id"].clone());
        let resp = match self
            .request(reqwest::Method::POST)
            .header(
                reqwest::header::ACCEPT,
                "application/json, text/event-stream",
            )
            .json(&msg)
            .send()
            .await
        {
            Ok(r) => r,
            Err(e) => return self.fail(&msg, format!("tandem MCP gateway unreachable: {e}")),
        };
        if let Some(sid) = resp
            .headers()
            .get("mcp-session-id")
            .and_then(|v| v.to_str().ok())
        {
            write(&self.session, sid.to_owned());
        }
        let status = resp.status();
        if !status.is_success() {
            let body = resp.text().await.unwrap_or_default();
            // A JSON-RPC error body is the server's own answer: pass it on.
            if let Ok(v) = serde_json::from_str::<Value>(&body)
                && v.get("error").is_some()
                && v.get("id").is_some()
            {
                return self.deliver(v, None);
            }
            let snippet: String = body.chars().take(200).collect();
            return self.fail(
                &msg,
                format!("tandem MCP gateway: HTTP {status}: {snippet}"),
            );
        }
        if status.as_u16() == 202 {
            return;
        }
        let sse = resp
            .headers()
            .get(reqwest::header::CONTENT_TYPE)
            .and_then(|v| v.to_str().ok())
            .is_some_and(|t| t.starts_with("text/event-stream"));
        if !sse {
            let body = resp.bytes().await.unwrap_or_default();
            if body.iter().all(u8::is_ascii_whitespace) {
                return self.fail(&msg, "tandem MCP gateway sent an empty reply".into());
            }
            match serde_json::from_slice::<Value>(&body) {
                Ok(Value::Array(batch)) => {
                    for m in batch {
                        self.deliver(m, initialize.as_ref());
                    }
                }
                Ok(m) => self.deliver(m, initialize.as_ref()),
                Err(e) => self.fail(&msg, format!("tandem MCP gateway sent bad JSON: {e}")),
            }
            return;
        }
        let mut stream = resp.bytes_stream();
        let mut parser = SseParser::default();
        let mut answered = false;
        while let Some(chunk) = stream.next().await {
            let Ok(chunk) = chunk else { break };
            for data in parser.push(&chunk) {
                if let Ok(m) = serde_json::from_str::<Value>(&data) {
                    answered |= m.get("id") == msg.get("id") && m.get("method").is_none();
                    self.deliver(m, initialize.as_ref());
                }
            }
        }
        if !answered {
            self.fail(
                &msg,
                "tandem MCP gateway closed the stream without an answer".into(),
            );
        }
    }

    /// The GET stream for server messages outside any request; a 405/404/400 means the
    /// server offers none. Reconnects with backoff while the bridge runs.
    async fn listen(self: Arc<Self>) {
        let mut backoff = Duration::from_millis(500);
        loop {
            let resp = self
                .request(reqwest::Method::GET)
                .header(reqwest::header::ACCEPT, "text/event-stream")
                .send()
                .await;
            match resp {
                Ok(r) if r.status().is_success() => {
                    backoff = Duration::from_millis(500);
                    let mut stream = r.bytes_stream();
                    let mut parser = SseParser::default();
                    while let Some(Ok(chunk)) = stream.next().await {
                        for data in parser.push(&chunk) {
                            if let Ok(m) = serde_json::from_str::<Value>(&data) {
                                self.deliver(m, None);
                            }
                        }
                    }
                }
                Ok(r) if matches!(r.status().as_u16(), 400 | 404 | 405) => return,
                _ => {}
            }
            tokio::time::sleep(backoff).await;
            backoff = (backoff * 2).min(Duration::from_secs(30));
        }
    }
}

/// Runs the bridge until `input` closes: then in-flight requests get a moment to finish, the
/// HTTP session is ended (DELETE), and the bridge returns.
pub async fn run<R, W>(cfg: BridgeConfig, input: R, output: W) -> std::io::Result<()>
where
    R: AsyncRead + Unpin,
    W: AsyncWrite + Unpin + Send + 'static,
{
    let (tx, mut rx) = mpsc::unbounded_channel::<Value>();
    let writer = tokio::spawn(async move {
        let mut output = output;
        while let Some(m) = rx.recv().await {
            let mut line = serde_json::to_vec(&m).unwrap_or_default();
            line.push(b'\n');
            if output.write_all(&line).await.is_err() || output.flush().await.is_err() {
                break;
            }
        }
    });
    let conn = Arc::new(Conn {
        // No proxy: the gateway is on loopback, and a corporate proxy must never see the bearer.
        http: reqwest::Client::builder()
            .no_proxy()
            .build()
            .map_err(std::io::Error::other)?,
        cfg,
        session: RwLock::new(None),
        protocol: RwLock::new(None),
        out: tx,
    });
    let mut tasks = JoinSet::new();
    let mut listener = None;
    let mut lines = BufReader::new(input).lines();
    while let Some(line) = lines.next_line().await? {
        if line.trim().is_empty() {
            continue;
        }
        let msg: Value = match serde_json::from_str(&line) {
            Ok(m) => m,
            Err(e) => {
                let _ = conn.out.send(json!({"jsonrpc": "2.0", "id": null,
                    "error": {"code": -32700, "message": format!("parse error: {e}")}}));
                continue;
            }
        };
        if msg["method"] == "initialize" {
            // Inline: every later message needs the session id this answer carries.
            conn.post(msg).await;
            if listener.is_none() && read(&conn.session).is_some() {
                listener = Some(tokio::spawn(conn.clone().listen()));
            }
        } else {
            let c = conn.clone();
            tasks.spawn(async move { c.post(msg).await });
        }
    }
    let _ = tokio::time::timeout(Duration::from_secs(5), async {
        while tasks.join_next().await.is_some() {}
    })
    .await;
    tasks.abort_all();
    if let Some(l) = listener {
        l.abort();
    }
    if read(&conn.session).is_some() {
        let _ = tokio::time::timeout(
            Duration::from_secs(2),
            conn.request(reqwest::Method::DELETE).send(),
        )
        .await;
    }
    drop(tasks);
    drop(conn);
    // Every sender is gone once the aborted tasks are dropped; the writer drains and ends.
    let _ = tokio::time::timeout(Duration::from_secs(2), writer).await;
    Ok(())
}

#[cfg(test)]
mod tests;
