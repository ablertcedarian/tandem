//! Replay fixtures for the Claude driver (SPEC §5, R3 §6.8): real `claude -p` sessions
//! recorded through the driver's [`Tap`], scrubbed, and committed as NDJSON transcripts
//! (`fixtures/claude/*.ndjson`). Replaying one feeds the recorded CLI output to a fresh driver,
//! checks every frame the driver writes against the recording, and drives the same command
//! script the live recording used. CI runs this with no network or account.
//!
//! The script lives in the transcript's `metadata.script`: each step sends one
//! [`SessionCommand`] after the `nth` adapter event of type `wait_for` (or at once).

use std::sync::Arc;
use std::sync::atomic::AtomicU64;
use std::time::{Duration, Instant};

use jsonl_rpc::process::{ExitInfo, ExitWatch, ProcessControl};
use jsonl_rpc::{ChildIo, Signal, StderrTail};
use parking_lot::Mutex;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};
use tandem_fixtures::{Entry, ExitStatus, Replayer, Step, Transcript};
use tandem_proto::{InteractionMode, RuntimeMode};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};

use super::claude_caps;
use super::session::{self, Ids, SessionInit, SessionOptions, Tap};
use crate::harness::{AdapterEvent, SessionCommand, SessionHandle};

pub const PROTOCOL: &str = "claude.stream-json";
/// Id prefix the scrubber writes and replays use.
pub const FIXED_PREFIX: &str = "00000000";

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ScriptStep {
    /// Adapter event type (`turn_started`, `request_opened`, ...); `None` sends at once.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub wait_for: Option<String>,
    /// Which occurrence of `wait_for` (1-based).
    #[serde(default = "one")]
    pub nth: usize,
    pub command: SessionCommand,
}

fn one() -> usize {
    1
}

/// Session parameters stored in `metadata.session` so a replay starts the driver the same way.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SessionMeta {
    pub session_id: String,
    #[serde(default)]
    pub model: Option<String>,
    pub mode: RuntimeMode,
    #[serde(default)]
    pub interaction: InteractionMode,
    #[serde(default = "yes")]
    pub fetch_usage: bool,
}

fn yes() -> bool {
    true
}

/// Records both directions with timing.
#[derive(Debug)]
pub struct Recorder {
    last: Mutex<Instant>,
    entries: Mutex<Vec<Entry>>,
}

impl Default for Recorder {
    fn default() -> Self {
        Self {
            last: Mutex::new(Instant::now()),
            entries: Mutex::new(Vec::new()),
        }
    }
}

impl Recorder {
    fn since_last(&self) -> u64 {
        let mut last = self.last.lock();
        let ms = last.elapsed().as_millis() as u64;
        *last = Instant::now();
        ms
    }

    pub fn entries(&self) -> Vec<Entry> {
        self.entries.lock().clone()
    }

    pub fn push_exit(&self, exit: ExitInfo) {
        let status = match (exit.code, exit.signal) {
            (Some(0), _) => ExitStatus::Success,
            (None, Some(_)) => ExitStatus::Cancelled,
            _ => ExitStatus::Error,
        };
        self.entries.lock().push(Entry::Exit {
            status,
            error: None,
        });
    }
}

impl Tap for Recorder {
    fn inbound(&self, line: &[u8]) {
        let frame = serde_json::from_slice(line)
            .unwrap_or_else(|_| Value::String(String::from_utf8_lossy(line).into_owned()));
        let after_ms = Some(self.since_last());
        self.entries.lock().push(Entry::EmitInbound {
            label: None,
            frame,
            after_ms,
        });
    }

    fn outbound(&self, frame: &Value) {
        self.since_last();
        self.entries.lock().push(Entry::ExpectOutbound {
            label: None,
            frame: frame.clone(),
        });
    }
}

/// What to remove from a recording before it is committed.
#[derive(Debug, Clone)]
pub struct Scrub {
    /// Substring replacements applied to every string (paths, the session's id prefix).
    pub replace: Vec<(String, String)>,
    /// Long catalog lists (commands, skills, tools, ...) are cut to this many entries.
    pub max_list: usize,
}

const IDENTITY_KEYS: &[(&str, &str)] = &[
    ("email", "user@example.com"),
    ("userEmail", "user@example.com"),
    ("organization", "Example Org"),
    ("orgName", "Example Org"),
    ("orgId", "00000000-0000-0000-0000-000000000000"),
    ("organizationUuid", "00000000-0000-0000-0000-000000000000"),
    ("organization_uuid", "00000000-0000-0000-0000-000000000000"),
    ("accountUuid", "00000000-0000-0000-0000-000000000000"),
    ("account_uuid", "00000000-0000-0000-0000-000000000000"),
    ("user_id", "user"),
    ("subscriptionType", "Claude Pro"),
];

const CATALOG_KEYS: &[&str] = &[
    "commands",
    "slash_commands",
    "terminal_slash_commands",
    "skills",
    "agents",
    "plugins",
    "tools",
    "available_output_styles",
];

/// Scrubs one frame in place.
pub fn scrub(v: &mut Value, s: &Scrub) {
    match v {
        Value::Object(map) => {
            for (k, val) in map.iter_mut() {
                if let Some((_, placeholder)) = IDENTITY_KEYS.iter().find(|(key, _)| key == k) {
                    if val.is_string() {
                        *val = json!(placeholder);
                    }
                    continue;
                }
                match k.as_str() {
                    "credential_expires_at" | "loginExpiresAt" => *val = Value::Null,
                    "pid" if val.is_number() => *val = json!(0),
                    // get_usage lists every window the server knows, mostly null; keep the
                    // ones that carry data.
                    "rate_limits" => {
                        if let Value::Object(windows) = val {
                            windows.retain(|_, w| !w.is_null());
                        }
                        scrub(val, s);
                    }
                    k if CATALOG_KEYS.contains(&k) => {
                        if let Value::Array(items) = val {
                            items.truncate(s.max_list);
                        }
                        scrub(val, s);
                    }
                    _ => scrub(val, s),
                }
            }
        }
        Value::Array(items) => items.iter_mut().for_each(|i| scrub(i, s)),
        Value::String(text) => *text = scrub_text(text, s),
        _ => {}
    }
}

fn scrub_text(text: &str, s: &Scrub) -> String {
    let mut out = text.to_string();
    for (from, to) in &s.replace {
        if !from.is_empty() {
            out = out.replace(from, to);
        }
    }
    if out.contains("sk-ant-") {
        return "<redacted>".into();
    }
    // Email-looking words.
    if out.contains('@') {
        out = out
            .split(' ')
            .map(|w| {
                let core = w.trim_matches(|c: char| !c.is_alphanumeric());
                match core.split_once('@') {
                    Some((user, host))
                        if !user.is_empty()
                            && host.contains('.')
                            && !host.starts_with('.')
                            && core != "user@example.com" =>
                    {
                        w.replace(core, "user@example.com")
                    }
                    _ => w.to_string(),
                }
            })
            .collect::<Vec<_>>()
            .join(" ");
    }
    out
}

/// Builds a committed transcript from a recording.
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
            Entry::EmitInbound { frame, .. } | Entry::ExpectOutbound { frame, .. } => {
                scrub(frame, s)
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
        json!(
            "live claude -p session through tandemd's driver; scrubbed (identity, paths, catalogs)"
        ),
    );
    Transcript {
        harness: "claude".into(),
        protocol: PROTOCOL.into(),
        version: version.into(),
        scenario: scenario.into(),
        metadata: Some(Value::Object(meta)),
        entries,
    }
}

#[derive(Debug)]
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

/// Placeholder for the key of the most recent `request_opened` in a scripted `answer`.
pub const LAST_REQUEST: &str = "$last_request";
/// Placeholder for the first question id of the most recent `request_opened` (Claude keys
/// questions by their text, which is only known once asked).
pub const FIRST_QUESTION: &str = "$first_question";

/// Runs `script` against a live or replayed session and collects every event up to `Exited`.
pub async fn drive(
    handle: &mut SessionHandle,
    script: Vec<ScriptStep>,
    limit: Duration,
) -> Result<Vec<AdapterEvent>, String> {
    drive_timed(handle, script, limit).await.map(|(e, _)| e)
}

/// When a driven session reached its milestones (bench/replay `--target drivers`).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct DriveTiming {
    /// `SessionStarted` arrived: handshake done (for ACP agents that never send
    /// `available_commands_update`, after the driver's `commands_wait`).
    pub started: Option<std::time::Instant>,
    /// The last event before `Exited`: the end of the session's real work, before any
    /// shutdown grace.
    pub settled: Option<std::time::Instant>,
}

/// [`drive`], also returning when the session started and when its work ended.
pub async fn drive_timed(
    handle: &mut SessionHandle,
    script: Vec<ScriptStep>,
    limit: Duration,
) -> Result<(Vec<AdapterEvent>, DriveTiming), String> {
    let mut timing = DriveTiming::default();
    let mut events = Vec::new();
    let mut counts: std::collections::HashMap<String, usize> = Default::default();
    let mut steps = script.into_iter().peekable();
    let mut last_request: Option<(crate::harness::NativeKey, Option<String>)> = None;
    let mut turn_ids: Vec<String> = Vec::new();
    let deadline = tokio::time::Instant::now() + limit;
    loop {
        while let Some(step) = steps.peek() {
            let due = match &step.wait_for {
                None => true,
                Some(ty) => counts.get(ty).copied().unwrap_or(0) >= step.nth,
            };
            if !due {
                break;
            }
            let Some(step) = steps.next() else { break };
            let cmd = substitute(step.command, last_request.as_ref(), &turn_ids);
            let _ = handle.send_command(cmd).await;
        }
        let ev = match tokio::time::timeout_at(deadline, handle.next_event()).await {
            Ok(Some(ev)) => ev,
            Ok(None) => break,
            Err(_) => return Err(format!("session timed out; events so far: {events:#?}")),
        };
        if let AdapterEvent::RequestOpened { key, questions, .. } = &ev {
            last_request = Some((key.clone(), questions.first().map(|q| q.id.clone())));
        }
        if let AdapterEvent::TurnStarted {
            native_turn_id: Some(id),
        } = &ev
        {
            turn_ids.push(id.clone());
        }
        let ty = serde_json::to_value(&ev)
            .ok()
            .and_then(|v| v.get("type").and_then(Value::as_str).map(str::to_owned))
            .unwrap_or_default();
        *counts.entry(ty).or_default() += 1;
        let done = matches!(ev, AdapterEvent::Exited { .. });
        let now = std::time::Instant::now();
        if !done {
            timing.settled = Some(now);
        }
        if timing.started.is_none() && matches!(ev, AdapterEvent::SessionStarted { .. }) {
            timing.started = Some(now);
        }
        events.push(ev);
        if done {
            break;
        }
    }
    Ok((events, timing))
}

/// `Rollback::before_turn_id` placeholder: `$turn:N` is the id of the Nth turn the session
/// reported started (1-based), which a script cannot know before recording.
pub const TURN_PLACEHOLDER: &str = "$turn:";

fn substitute(
    cmd: SessionCommand,
    last: Option<&(crate::harness::NativeKey, Option<String>)>,
    turn_ids: &[String],
) -> SessionCommand {
    use tandem_proto::RequestAnswer;
    match cmd {
        SessionCommand::Rollback {
            turns,
            before_turn_id: Some(id),
        } => {
            let before_turn_id = id
                .strip_prefix(TURN_PLACEHOLDER)
                .and_then(|n| n.parse::<usize>().ok())
                .and_then(|n| turn_ids.get(n.wrapping_sub(1)).cloned())
                .unwrap_or(id);
            SessionCommand::Rollback {
                turns,
                before_turn_id: Some(before_turn_id),
            }
        }
        SessionCommand::Answer { key, answer } => {
            let key = match last {
                Some((k, _)) if key.0 == LAST_REQUEST => k.clone(),
                _ => key,
            };
            let answer = match (answer, last.and_then(|(_, q)| q.clone())) {
                (
                    RequestAnswer::Input {
                        mut answers,
                        attachments,
                    },
                    Some(q),
                ) => {
                    if let Some(v) = answers.remove(FIRST_QUESTION) {
                        answers.insert(q, v);
                    }
                    RequestAnswer::Input {
                        answers,
                        attachments,
                    }
                }
                (a, _) => a,
            };
            SessionCommand::Answer { key, answer }
        }
        other => other,
    }
}

/// Result of a replay.
#[derive(Debug)]
pub struct ReplayOutcome {
    pub events: Vec<AdapterEvent>,
    /// First fixture mismatch, if any.
    pub error: Option<String>,
    /// When the session started and settled (see [`drive_timed`]).
    pub timing: DriveTiming,
}

/// Replays `t` against a fresh driver. Never touches the network.
pub async fn replay(t: &Transcript) -> Result<ReplayOutcome, String> {
    if t.protocol != PROTOCOL {
        return Err(format!("protocol {} is not {PROTOCOL}", t.protocol));
    }
    let meta = t.metadata.clone().unwrap_or(Value::Null);
    let session: SessionMeta = serde_json::from_value(meta["session"].clone())
        .map_err(|e| format!("metadata.session: {e}"))?;
    let script: Vec<ScriptStep> = serde_json::from_value(meta["script"].clone())
        .map_err(|e| format!("metadata.script: {e}"))?;

    let (driver_out, fake_out) = tokio::io::duplex(1 << 20);
    let (fake_in, driver_in) = tokio::io::duplex(1 << 20);
    let (exit_tx, exit) = ExitWatch::channel();
    let control = Arc::new(FakeControl {
        signals: Mutex::new(Vec::new()),
    });
    let io = ChildIo {
        stdout: Box::pin(driver_out),
        stdin: Box::pin(driver_in),
        stderr: StderrTail::default(),
        exit,
        control,
        stdout_offset: 0,
    };
    let (mut handle, end) = SessionHandle::pair(claude_caps());
    let init = SessionInit {
        session_id: session.session_id.clone(),
        model: session.model.clone(),
        mode: session.mode,
        interaction: session.interaction,
        caps: claude_caps(),
        ids: Ids::fixed(FIXED_PREFIX),
        tap: None,
        offset: Arc::new(AtomicU64::new(0)),
        on_started: None,
        cleanup: vec![],
        notices: vec![],
        user_settings: None,
    };
    let opts = SessionOptions {
        fetch_usage: session.fetch_usage,
        grace: jsonl_rpc::Grace {
            after_eof: Duration::from_secs(5),
            after_term: Duration::from_secs(1),
        },
        ..SessionOptions::default()
    };
    tokio::spawn(session::run(io, end, init, opts));

    // The fake CLI.
    let replayer = Replayer::new(t.clone());
    let fake = tokio::spawn(async move {
        let mut replayer = replayer;
        let mut out = fake_out;
        let mut input = BufReader::new(fake_in);
        let mut line = String::new();
        let result: Result<(), String> = loop {
            match replayer.next_step() {
                None => break Ok(()),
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
        // EOF on the driver's stdout either way.
        drop(out);
        if exit_tx.borrow().is_none() {
            let _ = exit_tx.send(Some(ExitInfo {
                code: Some(0),
                signal: None,
            }));
        }
        result
    });

    let (events, timing) = drive_timed(&mut handle, script, Duration::from_secs(60)).await?;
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn scrubs_identity_paths_secrets_and_catalogs() {
        let s = Scrub {
            replace: vec![
                ("/home/alice".into(), "/home/user".into()),
                ("ab12cd34".into(), FIXED_PREFIX.into()),
            ],
            max_list: 2,
        };
        let mut v = json!({
            "account": {"email": "alice@corp.com", "organization": "Corp", "subscriptionType": "max"},
            "commands": [1, 2, 3, 4],
            "cwd": "/home/alice/repo",
            "request_id": "tdm-ab12cd34-3",
            "text": "mail alice@corp.com now",
            "key": "sk-ant-oat01-xyz",
            "credential_expires_at": 123,
            "pid": 4242
        });
        scrub(&mut v, &s);
        assert_eq!(
            v,
            json!({
                "account": {"email": "user@example.com", "organization": "Example Org", "subscriptionType": "Claude Pro"},
                "commands": [1, 2],
                "cwd": "/home/user/repo",
                "request_id": "tdm-00000000-3",
                "text": "mail user@example.com now",
                "key": "<redacted>",
                "credential_expires_at": null,
                "pid": 0
            })
        );
    }
}
