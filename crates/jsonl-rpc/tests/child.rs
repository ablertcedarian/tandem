//! Real child processes: process groups, exit handling, server requests, stderr excerpts.

use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use futures::future::BoxFuture;
use jsonl_rpc::rpc::{NotificationSink, RequestHandler};
use jsonl_rpc::{ChildSpec, ErrorObject, ExitInfo, Grace, RpcConn, RpcError, RpcOptions, spawn};
use parking_lot::Mutex;
use serde_json::{Value, json};

/// A JSON-RPC peer in Python: answers `echo`, `slow`, `ask` (sends a request back and returns
/// what the client answered), `die` (writes to stderr and exits 3), `spawn_grandchild`.
const PEER: &str = r#"
import json, sys, os, subprocess, time
pending = {}
def send(o):
    sys.stdout.write(json.dumps(o) + "\n"); sys.stdout.flush()
next_id = [100]
for line in sys.stdin:
    m = json.loads(line)
    if "method" in m and "id" in m:
        meth, p = m["method"], m.get("params")
        if meth == "echo":
            send({"id": m["id"], "result": p})
        elif meth == "fail":
            send({"id": m["id"], "error": {"code": -32602, "message": "bad params"}})
        elif meth == "notify_me":
            for i in range(3):
                send({"method": "tick", "params": {"i": i}})
            send({"id": m["id"], "result": "done"})
        elif meth == "ask":
            rid = next_id[0]; next_id[0] += 1
            pending[rid] = m["id"]
            send({"id": rid, "method": p["method"], "params": p.get("params")})
        elif meth == "flood":
            for i in range(p["n"]):
                send({"id": 1000 + i, "method": p.get("method", "slow_req"), "params": {}})
            pending["flood"] = (m["id"], p["n"], [])
        elif meth == "die":
            sys.stderr.write("starting\nerror: something broke badly\n"); sys.stderr.flush()
            sys.exit(3)
        elif meth == "spawn_grandchild":
            c = subprocess.Popen(["sleep", "300"])
            send({"id": m["id"], "result": c.pid})
    elif "id" in m and ("result" in m or "error" in m):
        if m["id"] in pending:
            orig = pending.pop(m["id"])
            send({"id": orig, "result": m.get("result", m.get("error"))})
        elif "flood" in pending:
            orig, n, got = pending["flood"]
            got.append(m.get("error", {}).get("code", 0) if "error" in m else 0)
            if len(got) == n:
                del pending["flood"]
                send({"id": orig, "result": got})
"#;

fn peer(jsonrpc_member: bool) -> (RpcConn, Arc<Notes>, u32) {
    let spec = ChildSpec::new("python3")
        .args(["-u", "-c", PEER])
        .env("PATH", std::env::var_os("PATH").unwrap_or_default());
    let proc = spawn(&spec).expect("spawn python3");
    let notes = Arc::new(Notes::default());
    let conn = RpcConn::start(
        proc.io,
        Arc::new(Handler),
        notes.clone(),
        RpcOptions {
            jsonrpc_member,
            request_timeout: Some(Duration::from_secs(20)),
            max_server_requests: 2,
            ..RpcOptions::default()
        },
    );
    (conn, notes, proc.pid)
}

#[derive(Default)]
struct Notes {
    seen: Mutex<Vec<(String, Option<Value>)>>,
    closed: Mutex<Option<ExitInfo>>,
}

impl NotificationSink for Notes {
    fn notify(&self, method: String, params: Option<Value>, _raw: Value) {
        self.seen.lock().push((method, params));
    }
    fn closed(&self, exit: ExitInfo) {
        *self.closed.lock() = Some(exit);
    }
}

static SLOW_RUNNING: AtomicUsize = AtomicUsize::new(0);

struct Handler;

impl RequestHandler for Handler {
    fn handle(
        &self,
        method: String,
        params: Option<Value>,
    ) -> BoxFuture<'static, Result<Value, ErrorObject>> {
        Box::pin(async move {
            match method.as_str() {
                "approve" => Ok(json!({"decision": "accept", "echo": params})),
                "explode" => panic!("handler bug"),
                "parked_req" => {
                    tokio::time::sleep(Duration::from_millis(300)).await;
                    Ok(json!("ok"))
                }
                "slow_req" => {
                    SLOW_RUNNING.fetch_add(1, Ordering::SeqCst);
                    tokio::time::sleep(Duration::from_millis(300)).await;
                    Ok(json!("ok"))
                }
                other => Err(ErrorObject::method_not_found(other)),
            }
        })
    }

    fn handle_request(
        &self,
        id: &jsonl_rpc::Id,
        method: String,
        params: Option<Value>,
    ) -> BoxFuture<'static, Result<Value, ErrorObject>> {
        if method == "whoami" {
            let id = serde_json::to_value(id).unwrap_or(Value::Null);
            return Box::pin(async move { Ok(json!({"id": id})) });
        }
        self.handle(method, params)
    }

    fn parks(&self, method: &str) -> bool {
        method == "parked_req"
    }
}

#[tokio::test]
async fn request_response_errors_and_notifications() {
    let (conn, notes, _) = peer(false);
    assert_eq!(
        conn.request("echo", Some(json!({"x": 1}))).await.unwrap(),
        json!({"x": 1})
    );
    match conn.request("fail", None).await {
        Err(RpcError::Remote(e)) => assert_eq!(e.code, -32602),
        other => panic!("{other:?}"),
    }
    assert_eq!(
        conn.request("notify_me", None).await.unwrap(),
        json!("done")
    );
    let seen = notes.seen.lock().clone();
    assert_eq!(seen.len(), 3);
    assert_eq!(seen[2], ("tick".into(), Some(json!({"i": 2}))));
}

#[tokio::test]
async fn server_requests_are_always_answered() {
    let (conn, _, _) = peer(true);
    let ok = conn
        .request(
            "ask",
            Some(json!({"method": "approve", "params": {"cmd": "ls"}})),
        )
        .await
        .unwrap();
    assert_eq!(ok, json!({"decision": "accept", "echo": {"cmd": "ls"}}));
    // Unknown method: answered with -32601, not left hanging.
    let unknown = conn
        .request("ask", Some(json!({"method": "nope"})))
        .await
        .unwrap();
    assert_eq!(unknown["code"], json!(-32601));
    // A panicking handler still produces an answer.
    let panicked = conn
        .request("ask", Some(json!({"method": "explode"})))
        .await
        .unwrap();
    assert_eq!(panicked["code"], json!(-32603));
}

#[tokio::test]
async fn in_flight_cap_answers_overloaded() {
    let (conn, _, _) = peer(true);
    // 5 concurrent slow requests with a cap of 2: 3 get -32001 at once.
    let codes = conn.request("flood", Some(json!({"n": 5}))).await.unwrap();
    let codes: Vec<i64> = serde_json::from_value(codes).unwrap();
    assert_eq!(
        codes.iter().filter(|c| **c == -32001).count(),
        3,
        "{codes:?}"
    );
    assert_eq!(codes.iter().filter(|c| **c == 0).count(), 2, "{codes:?}");
}

/// Requests that wait on a person use the parked cap, so they never trip the flood cap.
#[tokio::test]
async fn parked_requests_do_not_count_toward_the_cap() {
    let (conn, _, _) = peer(true);
    let codes = conn
        .request("flood", Some(json!({"n": 40, "method": "parked_req"})))
        .await
        .unwrap();
    let codes: Vec<i64> = serde_json::from_value(codes).unwrap();
    assert_eq!(codes, vec![0; 40]);
}

/// An oversize request from the child is still answered, with -32600.
#[tokio::test]
async fn oversize_server_request_is_answered() {
    let spec = ChildSpec::new("python3")
        .args(["-u", "-c", PEER])
        .env("PATH", std::env::var_os("PATH").unwrap_or_default());
    let proc = spawn(&spec).expect("spawn python3");
    let conn = RpcConn::start(
        proc.io,
        Arc::new(Handler),
        Arc::new(Notes::default()),
        RpcOptions {
            max_line: 256,
            request_timeout: Some(Duration::from_secs(20)),
            ..RpcOptions::default()
        },
    );
    let big = "x".repeat(1024);
    let got = conn
        .request(
            "ask",
            Some(json!({"method": "approve", "params": {"blob": big}})),
        )
        .await
        .unwrap();
    assert_eq!(got["code"], json!(-32600), "{got}");
    assert_eq!(got["message"], json!("request too large"));
}

#[tokio::test]
async fn exit_fails_pending_with_status_and_stderr() {
    let (conn, notes, _) = peer(false);
    let err = conn.request("die", None).await.unwrap_err();
    match err {
        RpcError::ProcessExited { exit, stderr } => {
            assert_eq!(exit.code, Some(3));
            assert_eq!(stderr, "error: something broke badly");
        }
        other => panic!("{other:?}"),
    }
    assert_eq!(conn.closed().await.code, Some(3));
    assert_eq!(notes.closed.lock().unwrap().code, Some(3));
    // Writing after exit reports the exit, not a write error.
    assert!(matches!(
        conn.request("echo", None).await,
        Err(RpcError::ProcessExited { .. })
    ));
}

#[tokio::test]
async fn shutdown_reaps_the_whole_process_group() {
    let (conn, _, pid) = peer(true);
    let grandchild = conn
        .request("spawn_grandchild", None)
        .await
        .unwrap()
        .as_u64()
        .unwrap() as u32;
    assert!(jsonl_rpc::process::pid_alive(grandchild));
    let exit = conn
        .shutdown(Grace {
            after_eof: Duration::from_secs(5),
            after_term: Duration::from_secs(2),
        })
        .await;
    // stdin EOF ends the python loop cleanly.
    assert_eq!(exit.code, Some(0), "{exit:?}");
    assert!(!jsonl_rpc::process::pid_alive(pid));
    // `sleep 300` was in the same group and got the group TERM. It is our grandchild, so it
    // may linger as a zombie until init reaps it; check its state rather than existence.
    for _ in 0..50 {
        if !alive_not_zombie(grandchild) {
            return;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    panic!("grandchild {grandchild} survived group teardown");
}

fn alive_not_zombie(pid: u32) -> bool {
    match std::fs::read_to_string(format!("/proc/{pid}/stat")) {
        Ok(stat) => !stat
            .rsplit(')')
            .next()
            .is_some_and(|rest| rest.trim_start().starts_with('Z')),
        Err(_) => jsonl_rpc::process::pid_alive(pid) && !cfg!(target_os = "linux"),
    }
}

#[tokio::test]
async fn environment_is_exactly_what_the_spec_says() {
    let spec = ChildSpec::new("/usr/bin/env").env("ONLY_THIS", "1");
    let mut proc = spawn(&spec).unwrap();
    let mut out = String::new();
    tokio::io::AsyncReadExt::read_to_string(&mut proc.io.stdout, &mut out)
        .await
        .unwrap();
    assert_eq!(out, "ONLY_THIS=1\n");
    assert_eq!(proc.io.exit.wait().await.code, Some(0));
}

#[tokio::test]
async fn send_request_writes_in_order_and_replies_resolve_later() {
    let (conn, _, _) = peer(false);
    let a = conn
        .send_request("echo", Some(json!(1)), None)
        .await
        .unwrap();
    let b = conn
        .send_request("echo", Some(json!(2)), Some(Duration::from_secs(5)))
        .await
        .unwrap();
    // Both are on the wire before either reply is awaited; await them out of order.
    assert_eq!(b.await.unwrap(), json!(2));
    assert_eq!(a.await.unwrap(), json!(1));
    assert_eq!(conn.default_timeout(), Some(Duration::from_secs(20)));
}

#[tokio::test]
async fn handle_request_sees_the_server_request_id() {
    let (conn, _, _) = peer(false);
    // The peer numbers its own requests from 100.
    let r = conn
        .request("ask", Some(json!({"method": "whoami"})))
        .await
        .unwrap();
    assert_eq!(r, json!({"id": 100}));
}

/// SPEC §4.4: PDEATHSIG children are forked by the long-lived spawner thread, so the thread
/// that asked for the spawn may exit without taking the child with it.
#[tokio::test]
async fn pdeathsig_child_outlives_the_thread_that_spawned_it() {
    let handle = tokio::runtime::Handle::current();
    let proc = std::thread::spawn(move || {
        let _g = handle.enter();
        let mut spec = ChildSpec::new("/bin/sleep").args(["30"]);
        spec.parent_death_signal = Some(jsonl_rpc::Signal::Terminate.raw());
        spawn(&spec).expect("spawn sleep")
    })
    .join()
    .unwrap();
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert!(
        proc.io.exit.get().is_none(),
        "child died with its spawning thread"
    );
    proc.io.control.signal(jsonl_rpc::Signal::Kill).unwrap();
    let mut exit = proc.io.exit.clone();
    tokio::time::timeout(Duration::from_secs(5), exit.wait())
        .await
        .unwrap();
}
