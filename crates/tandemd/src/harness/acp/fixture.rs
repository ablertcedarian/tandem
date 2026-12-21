//! Replay fixtures for the ACP driver: real agent sessions recorded through the driver's tap,
//! scrubbed and committed as NDJSON (`fixtures/acp/*.ndjson`, protocol `acp.jsonrpc`). Replay
//! uses the same fake process as the Codex fixtures ([`crate::harness::codex::fixture`]) and
//! the shared script driver from the Claude fixtures.

use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use parking_lot::Mutex;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};
use tandem_fixtures::{Entry, Transcript};
use tandem_proto::{AccountId, InteractionMode, RuntimeMode, ThreadId};

use super::{AcpConfig, AcpHarness, AgentSpec};
use crate::harness::claude::fixture::{self as shared, ScriptStep, Scrub};
use crate::harness::codex::fixture::{ReplayOutcome, fake_server};
use crate::harness::{AccountEnv, AccountHome, SandboxProfile, SessionSpec};
use crate::pty::PtyManager;

pub const PROTOCOL: &str = "acp.jsonrpc";

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SessionMeta {
    pub thread: ThreadId,
    /// Agent id (quirk lookup).
    pub agent: String,
    #[serde(default)]
    pub model: Option<String>,
    pub mode: RuntimeMode,
    #[serde(default)]
    pub interaction: InteractionMode,
}

impl SessionMeta {
    pub fn spec(&self, cwd: PathBuf) -> SessionSpec {
        SessionSpec {
            thread_id: self.thread,
            account: AccountEnv {
                account_id: AccountId::from_parts(0, [0; 10]),
                home: AccountHome::Default,
                env: vec![],
            },
            cwd,
            model: self.model.clone(),
            effort: None,
            mode: self.mode,
            interaction: self.interaction,
            mcp: vec![],
            sandbox: SandboxProfile::default(),
            resume: None,
            fork_at: None,
        }
    }
}

/// Builds a committed transcript. The client version and the session cwd become wildcards (a
/// replay runs in a fresh temporary worktree).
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
            Entry::EmitInbound { frame, .. } => shared::scrub(frame, s),
            Entry::ExpectOutbound { frame, .. } => {
                shared::scrub(frame, s);
                match frame.get("method").and_then(Value::as_str) {
                    Some("initialize") => {
                        for k in ["clientInfo", "info"] {
                            if frame["params"].get(k).is_some() {
                                frame["params"][k]["version"] = json!("$any");
                            }
                        }
                    }
                    Some("session/new" | "session/load" | "session/resume") => {
                        frame["params"]["cwd"] = json!("$any");
                    }
                    _ => {}
                }
            }
            Entry::Exit { .. } => {}
        }
    }
    let mut meta = Map::new();
    meta.insert(
        "session".into(),
        serde_json::to_value(session).unwrap_or(Value::Null),
    );
    let mut script = serde_json::to_value(script).unwrap_or(Value::Null);
    shared::scrub(&mut script, s);
    meta.insert("script".into(), script);
    meta.insert(
        "recorded".into(),
        json!("live ACP agent session through tandemd's driver; scrubbed paths"),
    );
    Transcript {
        harness: "acp".into(),
        protocol: PROTOCOL.into(),
        version: version.into(),
        scenario: scenario.into(),
        metadata: Some(Value::Object(meta)),
        entries,
    }
}

/// Replays `t` against a fresh driver in a temporary worktree. Never touches the network.
pub async fn replay(t: &Transcript) -> Result<ReplayOutcome, String> {
    if t.protocol != PROTOCOL {
        return Err(format!("protocol {} is not {PROTOCOL}", t.protocol));
    }
    let meta = t.metadata.clone().unwrap_or(Value::Null);
    let session: SessionMeta = serde_json::from_value(meta["session"].clone())
        .map_err(|e| format!("metadata.session: {e}"))?;
    let script: Vec<ScriptStep> = serde_json::from_value(meta["script"].clone())
        .map_err(|e| format!("metadata.script: {e}"))?;
    let work = ReplayDir::new().map_err(|e| e.to_string())?;
    let (io, fake) = fake_server(t.clone());
    let slot = Arc::new(Mutex::new(Some(io)));
    let agent = AgentSpec {
        id: session.agent.clone(),
        command: "replay".into(),
        args: vec![],
        env: vec![],
    };
    let mut config = AcpConfig::new(agent, Arc::new(PtyManager::default()));
    config.io_factory = Some(Arc::new(move |_spec| {
        slot.lock()
            .take()
            .ok_or_else(|| std::io::Error::other("replay agent already started"))
    }));
    config.session.grace = jsonl_rpc::Grace {
        after_eof: Duration::from_secs(2),
        after_term: Duration::from_secs(1),
    };
    let harness = AcpHarness::new(config);
    let mut handle = harness
        .open_session(session.spec(work.0.clone()))
        .await
        .map_err(|e| format!("open: {e}"))?;
    let (events, timing) =
        shared::drive_timed(&mut handle, script, Duration::from_secs(60)).await?;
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

/// A private scratch worktree for one replay, removed afterwards.
struct ReplayDir(PathBuf);

impl ReplayDir {
    fn new() -> std::io::Result<Self> {
        let p = std::env::temp_dir().join(format!(
            "tandem-acp-replay-{}-{}",
            std::process::id(),
            tandem_proto::ThreadId::new()
        ));
        std::fs::create_dir_all(&p)?;
        Ok(Self(p))
    }
}

impl Drop for ReplayDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}
