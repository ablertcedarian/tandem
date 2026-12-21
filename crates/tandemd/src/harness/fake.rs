//! A scripted harness for actor tests, the replay bench and UI development without accounts.
//! Each `send_turn` plays the next [`FakeTurn`]; the script also says how the fake reacts to
//! interrupts and answers so turn-semantics tests (stop gating, request settlement) run
//! deterministically.

use std::sync::Arc;
use std::time::Duration;

use futures::future::BoxFuture;
use tandem_proto::{AccountInfo, HarnessKind, HarnessRef};

use super::*;

#[derive(Debug, Clone, PartialEq)]
pub struct FakeTurn {
    /// Emitted in order after `SendTurn`, each after its delay.
    pub events: Vec<(Duration, AdapterEvent)>,
}

#[derive(Debug, Clone)]
pub struct FakeHarness {
    caps: Caps,
    turns: Arc<Vec<FakeTurn>>,
    log: Option<Arc<std::sync::Mutex<Vec<SessionCommand>>>>,
    /// Sessionless `commands` lookups: how long each takes, what it returns, how many ran.
    commands_delay: Duration,
    commands_empty: bool,
    commands_calls: Arc<std::sync::atomic::AtomicUsize>,
}

impl FakeHarness {
    pub fn new(caps: Caps, turns: Vec<FakeTurn>) -> Self {
        Self {
            caps,
            turns: Arc::new(turns),
            log: None,
            commands_delay: Duration::ZERO,
            commands_empty: false,
            commands_calls: Arc::default(),
        }
    }

    /// Makes the sessionless `commands` lookup take `delay` and (when `empty`) find nothing;
    /// `calls` counts the lookups.
    pub fn with_slow_commands(
        mut self,
        delay: Duration,
        empty: bool,
        calls: Arc<std::sync::atomic::AtomicUsize>,
    ) -> Self {
        self.commands_delay = delay;
        self.commands_empty = empty;
        self.commands_calls = calls;
        self
    }

    /// Records every command the sessions receive into `log`.
    pub fn with_log(mut self, log: Arc<std::sync::Mutex<Vec<SessionCommand>>>) -> Self {
        self.log = Some(log);
        self
    }

    /// One turn that streams `text` as an assistant message in `chunks` pieces.
    pub fn streaming_text(text: &str, chunks: usize, delay: Duration) -> FakeTurn {
        let key = NativeKey("msg-1".into());
        let mut events = vec![
            (
                Duration::ZERO,
                AdapterEvent::TurnStarted {
                    native_turn_id: None,
                },
            ),
            (
                Duration::ZERO,
                AdapterEvent::ItemStarted {
                    key: key.clone(),
                    kind: ItemKind::AssistantMessage,
                    meta: ItemMeta::default(),
                    parent: None,
                    raw: None,
                },
            ),
        ];
        let chars: Vec<char> = text.chars().collect();
        let size = chars.len().div_ceil(chunks.max(1)).max(1);
        for piece in chars.chunks(size) {
            events.push((
                delay,
                AdapterEvent::TextDelta {
                    key: key.clone(),
                    text: piece.iter().collect(),
                },
            ));
        }
        events.push((
            Duration::ZERO,
            AdapterEvent::ItemCompleted {
                key,
                status: ItemStatus::Completed,
                final_text: None,
                raw: None,
            },
        ));
        events.push((
            Duration::ZERO,
            AdapterEvent::TurnCompleted {
                outcome: TurnOutcome::Completed,
            },
        ));
        FakeTurn { events }
    }
}

impl Harness for FakeHarness {
    fn harness(&self) -> HarnessRef {
        HarnessRef {
            kind: HarnessKind::Acp,
            agent: Some("fake".into()),
        }
    }

    fn capabilities(&self, _account: &AccountInfo) -> Caps {
        self.caps.clone()
    }

    fn commands(
        &self,
        _account: AccountEnv,
        _cwd: std::path::PathBuf,
    ) -> BoxFuture<'_, Result<Vec<tandem_proto::CommandInfo>, HarnessError>> {
        self.commands_calls
            .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        let (delay, empty) = (self.commands_delay, self.commands_empty);
        Box::pin(async move {
            tokio::time::sleep(delay).await;
            Ok(if empty { Vec::new() } else { commands() })
        })
    }

    fn open(&self, spec: SessionSpec) -> BoxFuture<'_, Result<SessionHandle, HarnessError>> {
        let caps = self.caps.clone();
        let turns = self.turns.clone();
        let log = self.log.clone();
        Box::pin(async move {
            let (handle, end) = SessionHandle::pair(caps.clone());
            let session_id = spec
                .resume
                .unwrap_or_else(|| format!("fake-{}", spec.thread_id));
            tokio::spawn(run(end, turns, session_id, caps, log));
            Ok(handle)
        })
    }
}

/// The fake's one `/`-command, with or without a session.
fn commands() -> Vec<tandem_proto::CommandInfo> {
    vec![tandem_proto::CommandInfo {
        name: "compact".into(),
        description: Some("Summarize the conversation so far".into()),
        argument_hint: None,
        skill: false,
    }]
}

async fn run(
    mut end: SessionEnd,
    turns: Arc<Vec<FakeTurn>>,
    session_id: String,
    caps: Caps,
    log: Option<Arc<std::sync::Mutex<Vec<SessionCommand>>>>,
) {
    let started = AdapterEvent::SessionStarted {
        native_session_id: session_id,
        model: None,
        caps,
        models: Vec::new(),
        commands: commands(),
    };
    if end.events.send(started).await.is_err() {
        return;
    }
    let mut next = 0;
    while let Some(cmd) = end.commands.recv().await {
        if let Some(log) = &log {
            log.lock().unwrap().push(cmd.clone());
        }
        match cmd {
            SessionCommand::SendTurn(_) => {
                let Some(turn) = turns.get(next) else {
                    let failed = TurnOutcome::Failed {
                        message: "fake script exhausted".into(),
                    };
                    let _ = end
                        .events
                        .send(AdapterEvent::TurnCompleted { outcome: failed })
                        .await;
                    continue;
                };
                next += 1;
                if !play(&mut end, turn).await {
                    return;
                }
            }
            SessionCommand::Close => break,
            // Outside a turn these are no-ops for the fake.
            _ => {}
        }
    }
    let _ = end
        .events
        .send(AdapterEvent::Exited {
            code: Some(0),
            signal: None,
        })
        .await;
}

/// Plays one turn; an interrupt cuts it short with `TurnCompleted { Interrupted }`. Returns
/// false when the session should end.
async fn play(end: &mut SessionEnd, turn: &FakeTurn) -> bool {
    for (delay, event) in &turn.events {
        if !delay.is_zero() {
            tokio::select! {
                () = tokio::time::sleep(*delay) => {}
                cmd = end.commands.recv() => match cmd {
                    Some(SessionCommand::Interrupt { .. }) => {
                        let outcome = TurnOutcome::Interrupted;
                        return end.events.send(AdapterEvent::TurnCompleted { outcome }).await.is_ok();
                    }
                    Some(SessionCommand::Close) | None => return false,
                    Some(_) => {}
                },
            }
        }
        if end.events.send(event.clone()).await.is_err() {
            return false;
        }
    }
    true
}

#[cfg(test)]
mod tests {
    use super::*;
    use tandem_proto::{AccountId, PrincipalId};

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
            resume: Some("sess-1".into()),
            fork_at: None,
        }
    }

    fn turn() -> TurnSpec {
        TurnSpec {
            text: "hi".into(),
            attachments: vec![],
            author: Author {
                principal: PrincipalId::new(),
                kind: tandem_proto::AuthorKind::Human,
                name: None,
            },
            cap: RuntimeMode::ApprovalRequired,
            interaction: InteractionMode::Default,
            turn_cap: None,
        }
    }

    #[tokio::test]
    async fn plays_a_streaming_turn() {
        let fake = FakeHarness::new(
            Caps::default(),
            vec![FakeHarness::streaming_text(
                "hello world",
                3,
                Duration::ZERO,
            )],
        );
        let mut s = fake.open(spec()).await.unwrap();
        assert!(
            matches!(s.next_event().await, Some(AdapterEvent::SessionStarted { ref native_session_id, .. }) if native_session_id == "sess-1")
        );
        s.send_turn(turn()).await.unwrap();
        let mut text = String::new();
        loop {
            match s.next_event().await.unwrap() {
                AdapterEvent::TextDelta { text: t, .. } => text.push_str(&t),
                AdapterEvent::TurnCompleted { outcome } => {
                    assert_eq!(outcome, TurnOutcome::Completed);
                    break;
                }
                _ => {}
            }
        }
        assert_eq!(text, "hello world");
        s.close().await.unwrap();
        assert_eq!(
            s.next_event().await,
            Some(AdapterEvent::Exited {
                code: Some(0),
                signal: None
            })
        );
    }

    #[tokio::test(start_paused = true)]
    async fn interrupt_cuts_the_turn_short() {
        let fake = FakeHarness::new(
            Caps::default(),
            vec![FakeHarness::streaming_text(
                "abcdef",
                6,
                Duration::from_secs(1),
            )],
        );
        let mut s = fake.open(spec()).await.unwrap();
        s.send_turn(turn()).await.unwrap();
        // SessionStarted, TurnStarted, ItemStarted arrive before the first delay.
        for _ in 0..3 {
            s.next_event().await.unwrap();
        }
        s.interrupt(false).await.unwrap();
        let mut last = None;
        while let Some(ev) = s.next_event().await {
            let done = matches!(ev, AdapterEvent::TurnCompleted { .. });
            last = Some(ev);
            if done {
                break;
            }
        }
        assert_eq!(
            last,
            Some(AdapterEvent::TurnCompleted {
                outcome: TurnOutcome::Interrupted
            })
        );
    }
}
