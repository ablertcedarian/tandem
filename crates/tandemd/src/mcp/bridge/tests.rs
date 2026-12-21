//! The stdio ⇄ streamable-HTTP proxy against a scripted server.

use std::sync::{Arc, Mutex};
use std::time::Duration;

use axum::Router;
use axum::body::Body;
use axum::extract::State;
use axum::http::{HeaderMap, StatusCode, header};
use axum::response::{IntoResponse, Response};
use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};

use super::*;

/// One request the server saw: method, Authorization, Mcp-Session-Id, MCP-Protocol-Version,
/// body.
type Call = (
    String,
    Option<String>,
    Option<String>,
    Option<String>,
    Value,
);

#[derive(Default)]
struct Seen {
    calls: Mutex<Vec<Call>>,
}

fn h(headers: &HeaderMap, name: &str) -> Option<String> {
    headers
        .get(name)
        .and_then(|v| v.to_str().ok())
        .map(str::to_owned)
}

async fn post(State(seen): State<Arc<Seen>>, headers: HeaderMap, body: String) -> Response {
    let msg: Value = serde_json::from_str(&body).unwrap();
    seen.calls.lock().unwrap().push((
        "POST".into(),
        h(&headers, "authorization"),
        h(&headers, "mcp-session-id"),
        h(&headers, "mcp-protocol-version"),
        msg.clone(),
    ));
    if h(&headers, "authorization").as_deref() != Some("Bearer s3cret") {
        return (StatusCode::UNAUTHORIZED, "no").into_response();
    }
    let id = msg["id"].clone();
    match msg["method"].as_str() {
        Some("initialize") => Response::builder()
            .header(header::CONTENT_TYPE, "application/json")
            .header("Mcp-Session-Id", "sid-1")
            .body(Body::from(
                json!({"jsonrpc": "2.0", "id": id, "result": {"protocolVersion": "2025-06-18",
                    "capabilities": {"tools": {}}, "serverInfo": {"name": "tandem"}}})
                .to_string(),
            ))
            .unwrap(),
        Some("tools/list") => Response::builder()
            .header(header::CONTENT_TYPE, "application/json")
            .body(Body::from(
                json!({"jsonrpc": "2.0", "id": id, "result": {"tools": [{"name": "echo"}]}})
                    .to_string(),
            ))
            .unwrap(),
        // An SSE reply: a server request and a notification before the answer.
        Some("tools/call") => {
            let events = [
                json!({"jsonrpc": "2.0", "id": "srv-1", "method": "roots/list"}),
                json!({"jsonrpc": "2.0", "method": "notifications/progress",
                    "params": {"progress": 1}}),
                json!({"jsonrpc": "2.0", "id": id, "result": {"content": [
                    {"type": "text", "text": "hi"}]}}),
            ];
            let body: String = events
                .iter()
                .map(|e| format!("event: message\ndata: {e}\n\n"))
                .collect();
            Response::builder()
                .header(header::CONTENT_TYPE, "text/event-stream")
                .body(Body::from(body))
                .unwrap()
        }
        Some("boom") => (
            StatusCode::BAD_REQUEST,
            json!({"jsonrpc": "2.0", "id": id, "error": {"code": -32602, "message": "bad"}})
                .to_string(),
        )
            .into_response(),
        // Notifications and replies to server requests.
        _ => StatusCode::ACCEPTED.into_response(),
    }
}

async fn other(
    State(seen): State<Arc<Seen>>,
    method: axum::http::Method,
    headers: HeaderMap,
) -> StatusCode {
    seen.calls.lock().unwrap().push((
        method.to_string(),
        h(&headers, "authorization"),
        h(&headers, "mcp-session-id"),
        None,
        Value::Null,
    ));
    if method == axum::http::Method::GET {
        StatusCode::METHOD_NOT_ALLOWED
    } else {
        StatusCode::OK
    }
}

async fn server() -> (String, Arc<Seen>) {
    let seen = Arc::new(Seen::default());
    let app = Router::new()
        .route(
            "/mcp/tandem",
            axum::routing::post(post).get(other).delete(other),
        )
        .with_state(seen.clone());
    let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0))
        .await
        .unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    (format!("http://{addr}/mcp/tandem"), seen)
}

struct Agent {
    to: tokio::io::DuplexStream,
    from: tokio::io::Lines<BufReader<tokio::io::DuplexStream>>,
    done: tokio::task::JoinHandle<std::io::Result<()>>,
}

impl Agent {
    fn start(cfg: BridgeConfig) -> Self {
        let (to, bridge_in) = tokio::io::duplex(1 << 16);
        let (bridge_out, from) = tokio::io::duplex(1 << 16);
        let done = tokio::spawn(run(cfg, bridge_in, bridge_out));
        Self {
            to,
            from: BufReader::new(from).lines(),
            done,
        }
    }

    async fn send(&mut self, v: Value) {
        self.to
            .write_all(format!("{v}\n").as_bytes())
            .await
            .unwrap();
    }

    async fn recv(&mut self) -> Value {
        let line = tokio::time::timeout(Duration::from_secs(5), self.from.next_line())
            .await
            .expect("bridge wrote nothing for 5 s")
            .unwrap()
            .expect("bridge closed stdout");
        serde_json::from_str(&line).unwrap()
    }
}

#[tokio::test]
async fn proxies_json_sse_server_requests_and_the_session() {
    let (url, seen) = server().await;
    let mut a = Agent::start(BridgeConfig::new(&url, Some("s3cret\n".into())).unwrap());

    a.send(json!({"jsonrpc": "2.0", "id": 1, "method": "initialize", "params": {}}))
        .await;
    let init = a.recv().await;
    assert_eq!(init["id"], 1);
    assert_eq!(init["result"]["serverInfo"]["name"], "tandem");
    a.send(json!({"jsonrpc": "2.0", "method": "notifications/initialized"}))
        .await;
    a.send(json!({"jsonrpc": "2.0", "id": 2, "method": "tools/list"}))
        .await;
    assert_eq!(a.recv().await["result"]["tools"][0]["name"], "echo");

    // SSE: everything the server streams reaches the agent, ids untouched.
    a.send(
        json!({"jsonrpc": "2.0", "id": "c-3", "method": "tools/call",
        "params": {"name": "echo"}}),
    )
    .await;
    let srv = a.recv().await;
    assert_eq!(srv["method"], "roots/list");
    assert_eq!(srv["id"], "srv-1");
    assert_eq!(a.recv().await["method"], "notifications/progress");
    let done = a.recv().await;
    assert_eq!(done["id"], "c-3");
    assert_eq!(done["result"]["content"][0]["text"], "hi");
    // The agent's answer to the server request goes back up.
    a.send(json!({"jsonrpc": "2.0", "id": "srv-1", "result": {"roots": []}}))
        .await;
    // A JSON-RPC error with an HTTP error status is still the server's answer.
    a.send(json!({"jsonrpc": "2.0", "id": 4, "method": "boom"}))
        .await;
    assert_eq!(a.recv().await["error"]["message"], "bad");

    drop(a.to);
    a.done.await.unwrap().unwrap();
    let calls = seen.calls.lock().unwrap();
    let posts: Vec<_> = calls.iter().filter(|c| c.0 == "POST").collect();
    // Every POST carries the bearer; after initialize, the session and protocol version.
    assert!(
        posts
            .iter()
            .all(|c| c.1.as_deref() == Some("Bearer s3cret"))
    );
    assert_eq!(posts[0].2, None);
    for c in &posts[1..] {
        assert_eq!(c.2.as_deref(), Some("sid-1"), "{:?}", c.4);
        assert_eq!(c.3.as_deref(), Some("2025-06-18"));
    }
    assert!(
        posts
            .iter()
            .any(|c| c.4["id"] == "srv-1" && c.4["result"]["roots"] == json!([])),
        "the agent's reply reached the server"
    );
    // The GET stream was tried (405: none offered) and the session ended with DELETE.
    assert!(calls.iter().any(|c| c.0 == "GET"));
    let del = calls.iter().find(|c| c.0 == "DELETE").expect("DELETE");
    assert_eq!(del.2.as_deref(), Some("sid-1"));
}

#[tokio::test]
async fn failures_answer_the_request_instead_of_hanging() {
    // Nothing listens on port 9 of loopback.
    let mut a = Agent::start(BridgeConfig::new("http://127.0.0.1:9/mcp/x", None).unwrap());
    a.send(json!({"jsonrpc": "2.0", "id": 7, "method": "tools/list"}))
        .await;
    let r = a.recv().await;
    assert_eq!(r["id"], 7);
    assert_eq!(r["error"]["code"], -32603);
    // A notification gets no answer; a bad line gets a parse error.
    a.send(json!({"jsonrpc": "2.0", "method": "notifications/x"}))
        .await;
    a.to.write_all(b"not json\n").await.unwrap();
    assert_eq!(a.recv().await["error"]["code"], -32700);

    // A wrong bearer: the 401 becomes an error answer.
    let (url, _) = server().await;
    let mut a = Agent::start(BridgeConfig::new(&url, Some("wrong".into())).unwrap());
    a.send(json!({"jsonrpc": "2.0", "id": 1, "method": "initialize"}))
        .await;
    let r = a.recv().await;
    assert!(
        r["error"]["message"].as_str().unwrap().contains("401"),
        "{r}"
    );
}

#[test]
fn the_bearer_only_travels_to_loopback_or_tls() {
    assert!(BridgeConfig::new("http://127.0.0.1:4100/mcp/a", None).is_ok());
    assert!(BridgeConfig::new("http://localhost:4100/mcp/a", None).is_ok());
    assert!(BridgeConfig::new("https://mcp.example.com/a", None).is_ok());
    assert!(BridgeConfig::new("http://10.0.0.5:4100/mcp/a", None).is_err());
    assert!(BridgeConfig::new("file:///etc/passwd", None).is_err());
    assert_eq!(
        BridgeConfig::new("http://127.0.0.1:1/x", Some("  ".into()))
            .unwrap()
            .token,
        None
    );
}
