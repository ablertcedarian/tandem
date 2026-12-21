//! Replay fixtures for the Codex driver (SPEC §5, R3 §6.8): real `codex app-server` sessions
//! recorded through [`super::tap_io`], scrubbed and committed as NDJSON transcripts
//! (`fixtures/codex/*.ndjson`). A replay feeds the recorded server output to a fresh
//! [`CodexHarness`], checks every frame the driver writes against the recording, and drives the
//! same command script. CI runs it with no network or account.
//!
//! The script format and driving loop are shared with the Claude fixtures
//! ([`crate::harness::claude::fixture`]).

use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use jsonl_rpc::process::{ExitInfo, ExitWatch, ProcessControl};
use jsonl_rpc::{ChildIo, Signal, StderrTail};
use parking_lot::Mutex;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};
use tandem_fixtures::{Entry, ExitStatus, Replayer, Step, Transcript};
use tandem_proto::{AccountId, Effort, InteractionMode, RuntimeMode, ThreadId};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};

use super::{CodexConfig, CodexHarness};
use crate::harness::claude::fixture::{self as shared, ScriptStep, Scrub};
use crate::harness::{AccountEnv, AccountHome, AdapterEvent, SandboxProfile, SessionSpec};

pub const PROTOCOL: &str = "codex.app-server";

/// Session parameters stored in `metadata.session`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SessionMeta {
    /// tandem thread id (it appears in the per-thread config).
    pub thread: ThreadId,
    pub cwd: PathBuf,
    #[serde(default)]
    pub model: Option<String>,
    #[serde(default)]
    pub effort: Option<Effort>,
    pub mode: RuntimeMode,
    #[serde(default)]
    pub interaction: InteractionMode,
    #[serde(default)]
    pub resume: Option<String>,
}

impl SessionMeta {
    pub fn spec(&self, home: AccountHome) -> SessionSpec {
        SessionSpec {
            thread_id: self.thread,
            account: AccountEnv {
                account_id: AccountId::from_parts(0, [0; 10]),
                home,
                env: vec![],
            },
            cwd: self.cwd.clone(),
            model: self.model.clone(),
            effort: self.effort,
            mode: self.mode,
            interaction: self.interaction,
            mcp: vec![],
            sandbox: SandboxProfile::default(),
            resume: self.resume.clone(),
            fork_at: None,
        }
    }
}

/// Codex identity fields beyond the shared list.
const CODEX_IDENTITY: &[(&str, &str)] = &[
    ("accountId", "00000000-0000-0000-0000-000000000000"),
    ("chatgptAccountId", "00000000-0000-0000-0000-000000000000"),
    ("userId", "user-00000000"),
    ("workspaceName", "Example Workspace"),
    ("installationId", "00000000-0000-0000-0000-000000000000"),
    // The account's plan (rate-limit snapshots and account reads).
    ("planType", "plus"),
];

/// The recording machine's host name, which `remoteControl/status/changed` reports.
const SERVER_NAME: &str = "devbox";

/// Scrubs one frame in place (shared identity/path/secret rules plus Codex's own keys).
pub fn scrub(v: &mut Value, s: &Scrub) {
    fn walk(v: &mut Value) {
        match v {
            Value::Object(map) => {
                for (k, val) in map.iter_mut() {
                    if let Some((_, p)) = CODEX_IDENTITY.iter().find(|(key, _)| key == k) {
                        if val.is_string() {
                            *val = json!(p);
                        }
                        continue;
                    }
                    walk(val);
                }
            }
            Value::Array(a) => a.iter_mut().for_each(walk),
            _ => {}
        }
    }
    walk(v);
    // `serverName` also names MCP servers (elicitations), so only the remote-control status
    // frame's host name is replaced.
    if v.get("method").and_then(Value::as_str) == Some("remoteControl/status/changed") {
        if let Some(name) = v.pointer_mut("/params/serverName").filter(|n| n.is_string()) {
            *name = json!(SERVER_NAME);
        }
    }
    shared::scrub(v, s);
}

/// Builds a committed transcript from a recording. The client version in `initialize` becomes
/// a wildcard so fixtures survive version bumps.
pub fn transcript(
    scenario: &str,
    version: &str,
    session: &SessionMeta,
    script: &[ScriptStep],
    entries: Vec<Entry>,
    s: &Scrub,
) -> Transcript {
    let mut entries = entries;
    for e in &mut entries {
        match e {
            Entry::EmitInbound { frame, .. } => scrub(frame, s),
            Entry::ExpectOutbound { frame, .. } => {
                scrub(frame, s);
                if frame.get("method").and_then(Value::as_str) == Some("initialize") {
                    frame["params"]["clientInfo"]["version"] = json!("$any");
                }
            }
            Entry::Exit { .. } => {}
        }
    }
    let mut meta = Map::new();
    let mut session = serde_json::to_value(session).unwrap_or(Value::Null);
    scrub(&mut session, s);
    meta.insert("session".into(), session);
    let mut script = serde_json::to_value(script).unwrap_or(Value::Null);
    scrub(&mut script, s);
    meta.insert("script".into(), script);
    meta.insert(
        "recorded".into(),
        json!("live codex app-server session through tandemd's driver; scrubbed (identity, paths, catalogs)"),
    );
    Transcript {
        harness: "codex".into(),
        protocol: PROTOCOL.into(),
        version: version.into(),
        scenario: scenario.into(),
        metadata: Some(Value::Object(meta)),
        entries,
    }
}

#[derive(Debug, Default)]
struct FakeControl {
    signals: Mutex<Vec<Signal>>,
}

impl ProcessControl for FakeControl {
    fn signal(&self, sig: Signal) -> std::io::Result<bool> {
        self.signals.lock().push(sig);
        Ok(true)
    }
    fn close_stdin(&self) {}
    fn pid(&self) -> Option<u32> {
        None
    }
}

/// Result of a replay.
#[derive(Debug)]
pub struct ReplayOutcome {
    pub events: Vec<AdapterEvent>,
    /// First fixture mismatch, if any.
    pub error: Option<String>,
    /// When the session started and settled (bench/replay `--target drivers`).
    pub timing: crate::harness::claude::fixture::DriveTiming,
}

/// A fake app-server that plays `t` against whatever connects to the returned [`ChildIo`].
pub fn fake_server(t: Transcript) -> (ChildIo, tokio::task::JoinHandle<Result<(), String>>) {
    let (driver_out, fake_out) = tokio::io::duplex(1 << 20);
    let (fake_in, driver_in) = tokio::io::duplex(1 << 20);
    let (exit_tx, exit) = ExitWatch::channel();
    let io = ChildIo {
        stdout: Box::pin(driver_out),
        stdin: Box::pin(driver_in),
        stderr: StderrTail::default(),
        exit,
        control: Arc::new(FakeControl::default()),
        stdout_offset: 0,
    };
    let task = tokio::spawn(async move {
        let mut replayer = Replayer::new(t);
        let mut out = fake_out;
        let mut input = BufReader::new(fake_in);
        let mut line = String::new();
        let result: Result<(), String> = loop {
            match replayer.next_step() {
                // The recording is played out: like the real process, stay up until the
                // driver closes stdin, so a late exit cannot overtake the last replies.
                None => {
                    line.clear();
                    match tokio::time::timeout(Duration::from_secs(10), input.read_line(&mut line))
                        .await
                    {
                        Ok(Ok(0)) | Ok(Err(_)) => break Ok(()),
                        Ok(Ok(_)) => {
                            break Err(format!(
                                "driver wrote past the end of the recording: {}",
                                line.trim_end()
                            ));
                        }
                        Err(_) => break Err("driver never closed stdin".into()),
                    }
                }
                Some(Step::Emit { frame, .. }) => {
                    let mut bytes = serde_json::to_vec(&frame).unwrap_or_default();
                    bytes.push(b'\n');
                    if out.write_all(&bytes).await.is_err() {
                        break Err("driver stopped reading".into());
                    }
                }
                Some(Step::AwaitOutbound) => {
                    line.clear();
                    match tokio::time::timeout(Duration::from_secs(10), input.read_line(&mut line))
                        .await
                    {
                        Ok(Ok(0)) => break replayer.finish().map_err(|e| e.to_string()),
                        Ok(Ok(_)) => {
                            let v: Value = match serde_json::from_str(line.trim_end()) {
                                Ok(v) => v,
                                Err(e) => break Err(format!("driver wrote non-JSON: {e}")),
                            };
                            if let Err(e) = replayer.outbound(&v) {
                                break Err(e.to_string());
                            }
                        }
                        Ok(Err(e)) => break Err(e.to_string()),
                        Err(_) => {
                            break Err(format!(
                                "driver wrote nothing for 10 s; {}",
                                replayer
                                    .finish()
                                    .err()
                                    .map(|e| e.to_string())
                                    .unwrap_or_default()
                            ));
                        }
                    }
                }
                Some(Step::Exit { status, .. }) => {
                    let info = match status {
                        ExitStatus::Success => ExitInfo {
                            code: Some(0),
                            signal: None,
                        },
                        ExitStatus::Error => ExitInfo {
                            code: Some(1),
                            signal: None,
                        },
                        ExitStatus::Cancelled => ExitInfo {
                            code: None,
                            signal: Some(15),
                        },
                    };
                    let _ = exit_tx.send(Some(info));
                    break Ok(());
                }
            }
        };
        drop(out);
        if exit_tx.borrow().is_none() {
            let _ = exit_tx.send(Some(ExitInfo {
                code: Some(0),
                signal: None,
            }));
        }
        result
    });
    (io, task)
}

/// Replays `t` against a fresh harness. Never touches the network.
pub async fn replay(t: &Transcript) -> Result<ReplayOutcome, String> {
    if t.protocol != PROTOCOL {
        return Err(format!("protocol {} is not {PROTOCOL}", t.protocol));
    }
    let meta = t.metadata.clone().unwrap_or(Value::Null);
    let session: SessionMeta = serde_json::from_value(meta["session"].clone())
        .map_err(|e| format!("metadata.session: {e}"))?;
    let script: Vec<ScriptStep> = serde_json::from_value(meta["script"].clone())
        .map_err(|e| format!("metadata.script: {e}"))?;

    let (io, fake) = fake_server(t.clone());
    let slot = Arc::new(Mutex::new(Some(io)));
    let mut config = CodexConfig::new(std::env::temp_dir());
    config.io_factory = Some(Arc::new(move |_spec| {
        slot.lock()
            .take()
            .ok_or_else(|| std::io::Error::other("replay app-server already started"))
    }));
    config.server.grace = jsonl_rpc::Grace {
        after_eof: Duration::from_secs(2),
        after_term: Duration::from_secs(1),
    };
    let harness = CodexHarness::new(config);
    let mut handle = harness
        .open_session(session.spec(AccountHome::Default))
        .await
        .map_err(|e| format!("open: {e}"))?;
    let (events, timing) =
        shared::drive_timed(&mut handle, script, Duration::from_secs(60)).await?;
    harness.shutdown().await;
    let error = match fake.await {
        Ok(Ok(())) => None,
        Ok(Err(e)) => Some(e),
        Err(e) => Some(e.to_string()),
    };
    Ok(ReplayOutcome {
        events,
        error,
        timing,
    })
}

/// Merges consecutive text deltas for the same item: how many deltas Codex's stream splits
/// into depends on timing (the inbox coalesces a backlog), the appended text does not.
pub fn normalize(events: &[AdapterEvent]) -> Vec<AdapterEvent> {
    let mut out: Vec<AdapterEvent> = Vec::new();
    for ev in events {
        if let AdapterEvent::TextDelta { key, text } = ev
            && let Some(AdapterEvent::TextDelta { key: k, text: tail }) = out.last_mut()
            && k == key
        {
            tail.push_str(text);
            continue;
        }
        out.push(ev.clone());
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn scrubs_codex_identity_keys() {
        let s = Scrub {
            replace: vec![("/home/alice".into(), "/home/user".into())],
            max_list: 3,
        };
        let mut v = json!({"result": {"accountId": "a3c3", "userId": "u-1",
            "account": {"email": "alice@corp.com", "type": "chatgpt", "planType": "enterprise"},
            "codexHome": "/home/alice/.codex"}});
        scrub(&mut v, &s);
        assert_eq!(
            v["result"]["accountId"],
            json!("00000000-0000-0000-0000-000000000000")
        );
        assert_eq!(v["result"]["userId"], json!("user-00000000"));
        assert_eq!(v["result"]["account"]["email"], json!("user@example.com"));
        assert_eq!(v["result"]["codexHome"], json!("/home/user/.codex"));
        assert_eq!(v["result"]["account"]["planType"], json!("plus"));

        let mut status = json!({"method": "remoteControl/status/changed",
            "params": {"serverName": "alice-laptop", "status": "disabled"}});
        scrub(&mut status, &s);
        assert_eq!(status["params"]["serverName"], json!("devbox"));
        let mut elicit = json!({"method": "mcpServer/elicitation/request",
            "params": {"serverName": "browser"}});
        scrub(&mut elicit, &s);
        assert_eq!(elicit["params"]["serverName"], json!("browser"));
    }

    #[test]
    fn normalize_merges_adjacent_deltas_per_item() {
        let k = |s: &str| crate::harness::NativeKey(s.into());
        let d = |key: &str, t: &str| AdapterEvent::TextDelta {
            key: k(key),
            text: t.into(),
        };
        let n = normalize(&[d("a", "1"), d("a", "2"), d("b", "x"), d("a", "3")]);
        assert_eq!(n, vec![d("a", "12"), d("b", "x"), d("a", "3")]);
    }
}
