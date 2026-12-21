//! A [`Harness`] that replays a fixture instead of running a CLI (SPEC §5 "replay fixtures + a
//! fake harness drive CI without accounts or network"; R4 §8.8 item 1).
//!
//! Fixtures use the shared transcript format from `tandem-fixtures` with protocol
//! [`PROTOCOL`]: `emit_inbound` frames are serialized [`AdapterEvent`]s, `expect_outbound` frames
//! are serialized [`SessionCommand`]s, and `exit` ends the session. Driver fixtures (M1) record a
//! CLI's own protocol and exercise the driver; these exercise everything *above* the driver
//! (actor, hub, store, clients) and are what `bench/replay` streams through the daemon.
//!
//! Each `open` replays the transcript from the start. Emits are paced by `after_ms` scaled by a
//! [`Speed`]; the replay blocks at each `expect_outbound` until the actor sends the matching
//! command. Commands sent early wait in the command queue and are checked in order, so the
//! actor's timing never makes a fixture flaky, only its choices. A mismatch ends the session with
//! `Error` + `Exited { code: 1 }` and is kept in the harness's [`SessionReport`]s for the test to
//! assert on.

use std::path::Path;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, Instant};

use futures::future::BoxFuture;
use serde_json::Value;
use tandem_fixtures::{Entry, ExitStatus, FixtureError, Replayer, Step, Transcript};
use tandem_proto::{AccountInfo, HarnessKind, HarnessRef};
use tokio::sync::mpsc;

use super::*;

/// `protocol` of fixtures this harness replays.
pub const PROTOCOL: &str = "tandem.adapter.v1";

/// Playback speed: 1.0 replays the recorded cadence, 10.0 is ten times faster, and
/// [`Speed::INSTANT`] skips every delay (wire speed, for benches that measure the daemon rather
/// than the harness).
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Speed(pub f64);

impl Speed {
    pub const REALTIME: Self = Self(1.0);
    pub const INSTANT: Self = Self(f64::INFINITY);

    /// The real delay for a recorded `after_ms`, or `None` when there is nothing to wait for.
    pub fn delay(self, after_ms: Option<u64>) -> Option<Duration> {
        let ms = after_ms.filter(|ms| *ms > 0)? as f64;
        if !(self.0.is_finite() && self.0 > 0.0) {
            return None;
        }
        Some(Duration::from_secs_f64(ms / 1000.0 / self.0))
    }
}

impl Default for Speed {
    fn default() -> Self {
        Self::REALTIME
    }
}

/// The moment an event entered the session's event queue, so a bench can measure from
/// "adapter event in" rather than from when the fixture scheduled it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Emitted {
    /// Position among the transcript's `emit_inbound` entries.
    pub ordinal: usize,
    pub at: Instant,
}

#[derive(Debug, Clone, Default)]
pub struct ReplayOptions {
    pub speed: Speed,
    pub probe: Option<mpsc::UnboundedSender<Emitted>>,
}

/// What one `open` was asked for: the account it runs on and the session it resumes. Tests
/// assert on these (review B: account selection and resume were invisible to every test).
#[derive(Debug, Clone, PartialEq)]
pub struct OpenRecord {
    pub thread_id: tandem_proto::ThreadId,
    pub account: AccountEnv,
    pub resume: Option<String>,
}

/// Optional `metadata.expect_open` of a fixture: what every open must ask for. `resume` is the
/// expected id (`null` for a fresh session); `home` is `"default"` or `"shadow"`.
#[derive(Debug, Clone, Default, serde::Deserialize)]
struct ExpectOpen {
    #[serde(default, deserialize_with = "some")]
    resume: Option<Option<String>>,
    #[serde(default)]
    home: Option<String>,
}

fn some<'de, D: serde::Deserializer<'de>>(d: D) -> Result<Option<Option<String>>, D::Error> {
    serde::Deserialize::deserialize(d).map(Some)
}

/// How one session's replay went. Recorded before the final `Exited` is sent, so a consumer that
/// has seen `Exited` can read it.
#[derive(Debug, Default)]
pub struct SessionReport {
    pub emitted: usize,
    pub matched: usize,
    pub error: Option<FixtureError>,
    /// The open did not match the fixture's `metadata.expect_open`.
    pub open_mismatch: Option<String>,
}

#[derive(Debug)]
struct Script {
    transcript: Transcript,
    /// Decoded once up front so playback does no parsing and bad fixtures fail at load.
    events: Vec<AdapterEvent>,
    /// Some expected `send_turn` names `turn_cap` (recorded after M5's per-axis caps).
    knows_turn_cap: bool,
}

#[derive(Debug, Clone)]
pub struct ReplayHarness {
    script: Arc<Script>,
    caps: Caps,
    options: ReplayOptions,
    reports: Arc<Mutex<Vec<SessionReport>>>,
    opens: Arc<Mutex<Vec<OpenRecord>>>,
}

impl ReplayHarness {
    pub fn new(transcript: Transcript, options: ReplayOptions) -> Result<Self, HarnessError> {
        if transcript.protocol != PROTOCOL {
            return Err(HarnessError::Protocol(format!(
                "fixture protocol is {:?}, expected {PROTOCOL:?}",
                transcript.protocol
            )));
        }
        let mut events = Vec::new();
        for (index, entry) in transcript.entries.iter().enumerate() {
            match entry {
                Entry::EmitInbound { frame, .. } => {
                    events.push(decode::<AdapterEvent>(index, frame)?);
                }
                Entry::ExpectOutbound { frame, .. } => {
                    if !frame.get("type").is_some_and(Value::is_string) {
                        return Err(HarnessError::Protocol(format!(
                            "entry {index}: expected command has no \"type\""
                        )));
                    }
                }
                Entry::Exit { .. } => {}
            }
        }
        // Capabilities are whatever the fixture's session announces.
        let caps = events
            .iter()
            .find_map(|e| match e {
                AdapterEvent::SessionStarted { caps, .. } => Some(caps.clone()),
                _ => None,
            })
            .unwrap_or_default();
        Ok(Self {
            script: Arc::new(Script {
                knows_turn_cap: transcript.entries.iter().any(|e| {
                    matches!(e, Entry::ExpectOutbound { frame, .. } if frame.get("turn_cap").is_some())
                }),
                transcript,
                events,
            }),
            caps,
            options,
            reports: Arc::default(),
            opens: Arc::default(),
        })
    }

    pub fn from_file(path: impl AsRef<Path>, options: ReplayOptions) -> Result<Self, HarnessError> {
        let path = path.as_ref();
        let text = std::fs::read_to_string(path)?;
        let transcript = Transcript::from_json(&text)
            .map_err(|e| HarnessError::Protocol(format!("{}: {e}", path.display())))?;
        Self::new(transcript, options)
    }

    pub fn transcript(&self) -> &Transcript {
        &self.script.transcript
    }

    /// Every open so far (account and resume id), oldest first.
    pub fn opens(&self) -> Vec<OpenRecord> {
        self.opens
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }

    /// Checks an open against `metadata.expect_open`.
    fn check_open(&self, spec: &SessionSpec) -> Option<String> {
        let expect: ExpectOpen = self
            .script
            .transcript
            .metadata
            .as_ref()
            .and_then(|m| m.get("expect_open"))
            .and_then(|v| serde_json::from_value(v.clone()).ok())?;
        if let Some(want) = &expect.resume
            && *want != spec.resume
        {
            return Some(format!(
                "open resumed {:?}, fixture expects {want:?}",
                spec.resume
            ));
        }
        let home = match spec.account.home {
            AccountHome::Default => "default",
            AccountHome::Shadow(_) => "shadow",
        };
        if let Some(want) = &expect.home
            && want != home
        {
            return Some(format!(
                "open ran on the {home} home, fixture expects {want}"
            ));
        }
        None
    }

    /// Reports of sessions that have ended, oldest first; taking them clears the list.
    pub fn take_reports(&self) -> Vec<SessionReport> {
        std::mem::take(&mut *self.reports.lock().unwrap_or_else(PoisonError::into_inner))
    }
}

fn decode<T: serde::de::DeserializeOwned>(index: usize, frame: &Value) -> Result<T, HarnessError> {
    T::deserialize(frame).map_err(|e| HarnessError::Protocol(format!("entry {index}: {e}")))
}

impl Harness for ReplayHarness {
    fn harness(&self) -> HarnessRef {
        HarnessRef {
            kind: HarnessKind::Acp,
            agent: Some("replay".into()),
        }
    }

    fn capabilities(&self, _account: &AccountInfo) -> Caps {
        self.caps.clone()
    }

    /// The models the fixture's `session_started` reports, so pickers work before a session.
    fn models(
        &self,
        _account: &AccountInfo,
    ) -> BoxFuture<'_, Result<Vec<tandem_proto::ModelInfo>, HarnessError>> {
        let models = self
            .script
            .events
            .iter()
            .find_map(|e| match e {
                AdapterEvent::SessionStarted { models, .. } => Some(models.clone()),
                _ => None,
            })
            .unwrap_or_default();
        Box::pin(async move { Ok(models) })
    }

    /// Honours the spec like a real driver: a resumed session reports the id it resumed, and
    /// the account and resume id are recorded (and checked against `expect_open`).
    fn open(&self, spec: SessionSpec) -> BoxFuture<'_, Result<SessionHandle, HarnessError>> {
        self.opens
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push(OpenRecord {
                thread_id: spec.thread_id,
                account: spec.account.clone(),
                resume: spec.resume.clone(),
            });
        let mismatch = self.check_open(&spec);
        let (handle, end) = SessionHandle::pair(self.caps.clone());
        let session = Session {
            end,
            script: self.script.clone(),
            options: self.options.clone(),
            resume: spec.resume.clone(),
            mismatch,
        };
        let reports = self.reports.clone();
        Box::pin(async move {
            tokio::spawn(session.run(reports));
            Ok(handle)
        })
    }
}

struct Session {
    end: SessionEnd,
    script: Arc<Script>,
    options: ReplayOptions,
    resume: Option<String>,
    mismatch: Option<String>,
}

impl Session {
    async fn run(mut self, reports: Arc<Mutex<Vec<SessionReport>>>) {
        let mut report = SessionReport::default();
        let exit = match self.mismatch.clone() {
            Some(m) => {
                report.open_mismatch = Some(m);
                Some((ExitStatus::Error, None))
            }
            None => self.play(&mut report).await,
        };
        let failure = report
            .error
            .as_ref()
            .map(ToString::to_string)
            .or_else(|| report.open_mismatch.clone());
        reports
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push(report);
        let (message, code, signal) = match (failure, exit) {
            (Some(message), _) => (Some(message), Some(1), None),
            (None, Some((ExitStatus::Success, error))) => (error, Some(0), None),
            (None, Some((ExitStatus::Error, error))) => (error, Some(1), None),
            // A cancelled CLI was stopped by a signal, not by its own exit.
            (None, Some((ExitStatus::Cancelled, error))) => (error, None, Some(15)),
            // The actor went away; nobody is listening for an exit.
            (None, None) => return,
        };
        if let Some(message) = message {
            let error = AdapterEvent::Error {
                message,
                will_retry: false,
            };
            if self.end.events.send(error).await.is_err() {
                return;
            }
        }
        let _ = self
            .end
            .events
            .send(AdapterEvent::Exited { code, signal })
            .await;
    }

    /// Plays the transcript. Returns how the fake process exits, or `None` when the actor
    /// dropped its handle. Errors land in `report.error`.
    async fn play(&mut self, report: &mut SessionReport) -> Option<(ExitStatus, Option<String>)> {
        let mut replayer = Replayer::new(self.script.transcript.clone());
        let mut events = self.script.events.iter();
        loop {
            match replayer.next_step() {
                // Running off the end without an `exit` entry is a clean exit.
                None => return Some((ExitStatus::Success, None)),
                Some(Step::Emit { after_ms, .. }) => {
                    if let Some(delay) = self.options.speed.delay(after_ms) {
                        tokio::time::sleep(delay).await;
                    }
                    // `new` decoded exactly one event per emit entry.
                    let mut event = events.next()?.clone();
                    if let (
                        AdapterEvent::SessionStarted {
                            native_session_id, ..
                        },
                        Some(id),
                    ) = (&mut event, &self.resume)
                    {
                        // A resumed session keeps the id it resumed.
                        native_session_id.clone_from(id);
                    }
                    let ordinal = report.emitted;
                    if let Some(probe) = &self.options.probe {
                        let _ = probe.send(Emitted {
                            ordinal,
                            at: Instant::now(),
                        });
                    }
                    if self.end.events.send(event).await.is_err() {
                        report.error = replayer.finish().err();
                        return None;
                    }
                    report.emitted += 1;
                }
                Some(Step::AwaitOutbound) => {
                    let Some(command) = self.end.commands.recv().await else {
                        report.error = replayer.finish().err();
                        return None;
                    };
                    let mut frame = serde_json::to_value(&command).unwrap_or(Value::Null);
                    // M5: recordings made before per-axis turn caps have no `turn_cap` in
                    // their `send_turn`; a capped (non-owner) turn still replays against them.
                    if !self.script.knows_turn_cap
                        && let Some(o) = frame.as_object_mut()
                    {
                        o.remove("turn_cap");
                    }
                    if let Err(e) = replayer.outbound(&frame) {
                        report.error = Some(e);
                        return Some((ExitStatus::Error, None));
                    }
                    report.matched += 1;
                }
                Some(Step::Exit { status, error }) => {
                    // A command the fixture never expected must not pass silently.
                    if let Ok(command) = self.end.commands.try_recv() {
                        report.error = Some(FixtureError::Unexpected {
                            index: self.script.transcript.entries.len(),
                            actual: serde_json::to_value(&command).unwrap_or(Value::Null),
                        });
                    }
                    let error = error.map(|e| match e {
                        Value::String(s) => s,
                        other => other.to_string(),
                    });
                    return Some((status, error));
                }
            }
        }
    }
}

/// A headless stand-in for the actor: walks the same transcript from the consumer side, checks
/// every event against the fixture and sends the commands the fixture expects. Tests use it to
/// prove fixtures are self-consistent; `bench/replay` uses it for the harness-only baseline.
#[derive(Debug, Clone)]
pub struct Autopilot {
    /// Fills `"$any"` positions in expected commands: the value at the same path in this turn's
    /// serialized `send_turn` command (the author, attachments, ...).
    pub turn: TurnSpec,
}

/// What the autopilot saw, with receive times for latency measurement.
#[derive(Debug, Default)]
pub struct Flight {
    pub received: Vec<(AdapterEvent, Instant)>,
    pub sent: Vec<SessionCommand>,
}

#[derive(Debug, thiserror::Error)]
pub enum PilotError {
    #[error("entry {index}: session ended, expected {expected:?}")]
    Ended {
        index: usize,
        expected: Option<Box<AdapterEvent>>,
    },
    #[error("entry {index}: expected {expected:?}, got {actual:?}")]
    Diverged {
        index: usize,
        expected: Box<AdapterEvent>,
        actual: Box<AdapterEvent>,
    },
    #[error("entry {index}: no template value for \"$any\" at {path}")]
    NoTemplate { index: usize, path: String },
    #[error("entry {index}: {source}")]
    Command {
        index: usize,
        source: serde_json::Error,
    },
    #[error(transparent)]
    Harness(#[from] HarnessError),
}

impl Autopilot {
    pub async fn fly(
        &self,
        session: &mut SessionHandle,
        transcript: &Transcript,
    ) -> Result<Flight, PilotError> {
        let template = serde_json::to_value(SessionCommand::SendTurn(self.turn.clone()))
            .map_err(|source| PilotError::Command { index: 0, source })?;
        let mut flight = Flight::default();
        for (index, entry) in transcript.entries.iter().enumerate() {
            match entry {
                Entry::EmitInbound { frame, .. } => {
                    let expected: AdapterEvent = decode(index, frame)?;
                    let Some(actual) = session.next_event().await else {
                        let expected = Some(Box::new(expected));
                        return Err(PilotError::Ended { index, expected });
                    };
                    let at = Instant::now();
                    if actual != expected {
                        return Err(PilotError::Diverged {
                            index,
                            expected: Box::new(expected),
                            actual: Box::new(actual),
                        });
                    }
                    flight.received.push((actual, at));
                }
                Entry::ExpectOutbound { frame, .. } => {
                    let filled = fill_wildcards(frame, Some(&template), "$")
                        .map_err(|path| PilotError::NoTemplate { index, path })?;
                    let command: SessionCommand = serde_json::from_value(filled)
                        .map_err(|source| PilotError::Command { index, source })?;
                    session.send(command.clone()).await?;
                    flight.sent.push(command);
                }
                Entry::Exit { .. } => loop {
                    match session.next_event().await {
                        Some(event @ AdapterEvent::Exited { .. }) => {
                            flight.received.push((event, Instant::now()));
                            return Ok(flight);
                        }
                        Some(event) => flight.received.push((event, Instant::now())),
                        None => {
                            return Err(PilotError::Ended {
                                index,
                                expected: None,
                            });
                        }
                    }
                },
            }
        }
        Ok(flight)
    }
}

/// Replaces each `"$any"` in `expected` with the value at the same path in `template`. Errors
/// with the path when the template has nothing there.
pub fn fill_wildcards(
    expected: &Value,
    template: Option<&Value>,
    path: &str,
) -> Result<Value, String> {
    match expected {
        Value::String(s) if s == tandem_fixtures::ANY => template
            .filter(|t| !t.is_null())
            .cloned()
            .ok_or_else(|| path.to_owned()),
        Value::Object(map) => map
            .iter()
            .map(|(k, v)| {
                let sub = template.and_then(|t| t.get(k));
                Ok((k.clone(), fill_wildcards(v, sub, &format!("{path}.{k}"))?))
            })
            .collect::<Result<_, String>>()
            .map(Value::Object),
        Value::Array(items) => items
            .iter()
            .enumerate()
            .map(|(i, v)| {
                let sub = template.and_then(|t| t.get(i));
                fill_wildcards(v, sub, &format!("{path}[{i}]"))
            })
            .collect::<Result<_, String>>()
            .map(Value::Array),
        other => Ok(other.clone()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use tandem_proto::{AccountId, AuthorKind, PrincipalId};

    fn spec() -> SessionSpec {
        SessionSpec {
            thread_id: ThreadId::new(),
            account: AccountEnv {
                account_id: AccountId::new(),
                home: AccountHome::Default,
                env: vec![],
            },
            cwd: "/tmp".into(),
            model: None,
            effort: None,
            mode: RuntimeMode::ApprovalRequired,
            interaction: InteractionMode::Default,
            mcp: vec![],
            sandbox: SandboxProfile::default(),
            resume: None,
            fork_at: None,
        }
    }

    fn pilot() -> Autopilot {
        Autopilot {
            turn: TurnSpec {
                text: "unused: fixtures spell out the prompt".into(),
                attachments: vec![],
                author: Author {
                    principal: PrincipalId::new(),
                    kind: AuthorKind::Human,
                    name: None,
                },
                cap: RuntimeMode::ApprovalRequired,
                interaction: InteractionMode::Default,
                turn_cap: None,
            },
        }
    }

    fn fixture(name: &str) -> Transcript {
        let path = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../../fixtures")
            .join(name);
        Transcript::from_json(&std::fs::read_to_string(&path).unwrap()).unwrap()
    }

    const FIXTURES: [&str; 3] = [
        "short-chat.json",
        "long-tools-approval.json",
        "background-task.json",
    ];

    /// Sum of recorded delays: how long a realtime replay should take.
    fn nominal(t: &Transcript) -> Duration {
        let ms = t
            .entries
            .iter()
            .filter_map(|e| match e {
                Entry::EmitInbound { after_ms, .. } => *after_ms,
                _ => None,
            })
            .sum();
        Duration::from_millis(ms)
    }

    async fn fly(name: &str, speed: Speed) -> (Flight, Vec<SessionReport>, Duration) {
        let transcript = fixture(name);
        let options = ReplayOptions { speed, probe: None };
        let harness = ReplayHarness::new(transcript.clone(), options).unwrap();
        let mut session = harness.open(spec()).await.unwrap();
        let start = tokio::time::Instant::now();
        let flight = pilot().fly(&mut session, &transcript).await.unwrap();
        let elapsed = start.elapsed();
        assert_eq!(
            session.next_event().await,
            None,
            "{name}: events after exit"
        );
        (flight, harness.take_reports(), elapsed)
    }

    #[tokio::test(start_paused = true)]
    async fn every_fixture_replays_cleanly_at_recorded_cadence() {
        for name in FIXTURES {
            let (flight, reports, elapsed) = fly(name, Speed::REALTIME).await;
            let [report] = &reports[..] else {
                panic!("{name}: {reports:?}")
            };
            assert!(report.error.is_none(), "{name}: {:?}", report.error);
            assert_eq!(report.matched, flight.sent.len());
            assert!(matches!(
                flight.received.last(),
                Some((AdapterEvent::Exited { code: Some(0), .. }, _))
            ));
            // The paused clock only advances through the replay's own sleeps.
            assert_eq!(elapsed, nominal(&fixture(name)), "{name}");
        }
    }

    #[tokio::test(start_paused = true)]
    async fn speed_scales_every_delay() {
        let name = "long-tools-approval.json";
        let (_, _, fast) = fly(name, Speed(4.0)).await;
        // tokio's timer rounds each sleep up to a whole millisecond.
        let quarter = nominal(&fixture(name)) / 4;
        let delays = fixture(name).entries.len() as u32;
        assert!(fast >= quarter && fast <= quarter + Duration::from_millis(1) * delays);
        let (_, _, instant) = fly(name, Speed::INSTANT).await;
        assert_eq!(instant, Duration::ZERO);
    }

    #[test]
    fn fixtures_cover_the_scenarios_they_claim() {
        let kinds = |t: &Transcript| -> Vec<String> {
            t.entries
                .iter()
                .filter_map(|e| match e {
                    Entry::EmitInbound { frame, .. } | Entry::ExpectOutbound { frame, .. } => {
                        frame["type"].as_str().map(String::from)
                    }
                    Entry::Exit { .. } => None,
                })
                .collect()
        };
        let long = kinds(&fixture("long-tools-approval.json"));
        assert!(long.iter().filter(|k| *k == "text_delta").count() >= 50);
        for k in ["request_opened", "answer", "item_started"] {
            assert!(long.iter().any(|x| x == k), "missing {k}");
        }
        // The background task's item completes after the turn that started it.
        let bg = kinds(&fixture("background-task.json"));
        let turn_done = bg.iter().position(|k| k == "turn_completed").unwrap();
        let last_item_done = bg.iter().rposition(|k| k == "item_completed").unwrap();
        assert!(last_item_done > turn_done);
    }

    /// A non-owner's turn carries a per-axis `turn_cap` (M5); recordings made before that
    /// still replay it.
    #[tokio::test(start_paused = true)]
    async fn capped_turns_replay_against_older_recordings() {
        let transcript = fixture("short-chat.json");
        let harness = ReplayHarness::new(transcript.clone(), ReplayOptions::default()).unwrap();
        let mut session = harness.open(spec()).await.unwrap();
        assert!(matches!(
            session.next_event().await,
            Some(AdapterEvent::SessionStarted { .. })
        ));
        let Entry::ExpectOutbound { frame, .. } = &transcript.entries[1] else {
            panic!("the fixture prompts second")
        };
        let mut turn = pilot().turn;
        turn.text = frame["text"].as_str().unwrap().into();
        turn.cap = serde_json::from_value(frame["cap"].clone()).unwrap_or(turn.cap);
        turn.interaction =
            serde_json::from_value(frame["interaction"].clone()).unwrap_or(turn.interaction);
        turn.turn_cap = Some(tandem_proto::TurnCap::NON_OWNER_DEFAULT);
        session.send_turn(turn).await.unwrap();
        let next = session.next_event().await;
        assert!(
            matches!(next, Some(AdapterEvent::TurnStarted { .. })),
            "{next:?} {:?}",
            harness.take_reports()
        );
    }

    #[tokio::test(start_paused = true)]
    async fn wrong_command_ends_the_session_with_a_report() {
        let harness =
            ReplayHarness::new(fixture("short-chat.json"), ReplayOptions::default()).unwrap();
        let mut session = harness.open(spec()).await.unwrap();
        assert!(matches!(
            session.next_event().await,
            Some(AdapterEvent::SessionStarted { .. })
        ));
        session.interrupt(true).await.unwrap();
        let Some(AdapterEvent::Error { message, .. }) = session.next_event().await else {
            panic!("expected an error event")
        };
        assert!(message.contains("outbound frame mismatch"), "{message}");
        assert_eq!(
            session.next_event().await,
            Some(AdapterEvent::Exited {
                code: Some(1),
                signal: None
            })
        );
        let reports = harness.take_reports();
        assert!(matches!(
            reports[..],
            [SessionReport {
                emitted: 1,
                matched: 0,
                error: Some(FixtureError::Mismatch { .. }),
                ..
            }]
        ));
        assert!(harness.take_reports().is_empty());
    }

    #[tokio::test]
    async fn dropping_the_handle_reports_unmet_expectations() {
        let harness =
            ReplayHarness::new(fixture("short-chat.json"), ReplayOptions::default()).unwrap();
        drop(harness.open(spec()).await.unwrap());
        let report = loop {
            if let Some(r) = harness.take_reports().pop() {
                break r;
            }
            tokio::task::yield_now().await;
        };
        assert!(matches!(
            report.error,
            Some(FixtureError::Incomplete { .. })
        ));
    }

    #[tokio::test]
    async fn probe_stamps_each_emit_in_order() {
        let transcript = fixture("short-chat.json");
        let (tx, mut rx) = mpsc::unbounded_channel();
        let options = ReplayOptions {
            speed: Speed::INSTANT,
            probe: Some(tx),
        };
        let harness = ReplayHarness::new(transcript.clone(), options).unwrap();
        let mut session = harness.open(spec()).await.unwrap();
        let flight = pilot().fly(&mut session, &transcript).await.unwrap();
        let emits = transcript
            .entries
            .iter()
            .filter(|e| matches!(e, Entry::EmitInbound { .. }))
            .count();
        let mut stamps = vec![];
        while let Ok(e) = rx.try_recv() {
            stamps.push(e);
        }
        assert_eq!(stamps.len(), emits);
        assert!(stamps.iter().enumerate().all(|(i, e)| e.ordinal == i));
        for (stamp, (_, received)) in stamps.iter().zip(&flight.received) {
            assert!(*received >= stamp.at);
        }
    }

    #[test]
    fn rejects_foreign_or_malformed_fixtures() {
        let mut t = fixture("short-chat.json");
        t.protocol = "codex.app-server".into();
        assert!(matches!(
            ReplayHarness::new(t, ReplayOptions::default()),
            Err(HarnessError::Protocol(_))
        ));
        let mut t = fixture("short-chat.json");
        t.entries.insert(
            1,
            Entry::EmitInbound {
                label: None,
                frame: json!({"type": "text_delta", "key": "k"}),
                after_ms: None,
            },
        );
        let err = ReplayHarness::new(t, ReplayOptions::default()).unwrap_err();
        assert!(err.to_string().contains("entry 1"), "{err}");
    }

    #[test]
    fn caps_come_from_the_fixture_session() {
        let h = ReplayHarness::new(
            fixture("long-tools-approval.json"),
            ReplayOptions::default(),
        )
        .unwrap();
        assert!(h.caps.steer && h.caps.stop_task);
        assert!(h.caps.modes.contains(&RuntimeMode::FullAccess));
    }

    #[test]
    fn exit_status_maps_to_process_exit() {
        // A cancelled run looks like a signalled process; an error exit carries its message.
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_time()
            .build()
            .unwrap();
        for (status, error, expect_error, code, signal) in [
            (ExitStatus::Cancelled, None, false, None, Some(15)),
            (
                ExitStatus::Error,
                Some(json!({"why": "x"})),
                true,
                Some(1),
                None,
            ),
        ] {
            let mut t = fixture("short-chat.json");
            t.entries = vec![Entry::Exit { status, error }];
            let h = ReplayHarness::new(t, ReplayOptions::default()).unwrap();
            rt.block_on(async {
                let mut s = h.open(spec()).await.unwrap();
                if expect_error {
                    let Some(AdapterEvent::Error { message, .. }) = s.next_event().await else {
                        panic!()
                    };
                    assert_eq!(message, r#"{"why":"x"}"#);
                }
                assert_eq!(
                    s.next_event().await,
                    Some(AdapterEvent::Exited { code, signal })
                );
            });
        }
    }

    #[test]
    fn wildcards_fill_from_the_template() {
        let template = json!({"type": "send_turn", "author": {"principal": "P", "kind": "human"}});
        let expected = json!({"type": "send_turn", "author": "$any", "text": "hi", "x": ["$any"]});
        assert_eq!(
            fill_wildcards(&expected, Some(&template), "$"),
            Err("$.x[0]".into())
        );
        let expected = json!({"type": "send_turn", "author": "$any", "text": "hi"});
        assert_eq!(
            fill_wildcards(&expected, Some(&template), "$").unwrap(),
            json!({"type": "send_turn", "author": {"principal": "P", "kind": "human"}, "text": "hi"})
        );
    }

    #[test]
    fn commands_round_trip_through_fixture_frames() {
        let cmds = [
            SessionCommand::Interrupt {
                cancel_queued: true,
            },
            SessionCommand::SetModel {
                model: "m".into(),
                effort: None,
            },
            SessionCommand::StopTask {
                task_id: "t".into(),
            },
            SessionCommand::Close,
        ];
        for cmd in cmds {
            let v = serde_json::to_value(&cmd).unwrap();
            assert_eq!(serde_json::from_value::<SessionCommand>(v).unwrap(), cmd);
        }
        assert_eq!(
            serde_json::to_value(SessionCommand::Close).unwrap(),
            json!({"type": "close"})
        );
    }
}
