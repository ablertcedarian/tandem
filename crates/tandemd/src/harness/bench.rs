//! `serve --bench-harness`: a fake agent for the UI benches (bench/ui, SPEC §13), registered as
//! the ACP agent `bench`. Each turn's prompt picks what it plays:
//!
//! - `stream <tokens> <per_sec>`: one assistant message of `<tokens>` tokens at `<per_sec>`
//!   tokens a second. Every token carries the wall-clock time it was emitted, `~T<epoch µs>~`,
//!   so a page can measure harness token → pixels and frame → paint without any daemon change.
//! - `items <n>`: `<n>` completed assistant messages (a short markdown paragraph each), as
//!   fast as the daemon takes them: a long thread for heap and thread-switch numbers.
//! - anything else: one short reply.
//!
//! Never registered unless asked for; it spawns nothing.

use std::time::{Duration, SystemTime, UNIX_EPOCH};

use futures::future::BoxFuture;
use tandem_proto::{AccountInfo, HarnessKind, HarnessRef};

use super::*;

/// The agent name the bench harness registers under (`acp` kind).
pub const BENCH_AGENT: &str = "bench";

/// What one turn plays, parsed from its prompt.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BenchTurn {
    Stream { tokens: usize, per_sec: u32 },
    Items { n: usize },
    Reply,
}

impl BenchTurn {
    pub fn parse(prompt: &str) -> Self {
        let words: Vec<&str> = prompt.split_whitespace().collect();
        match words.as_slice() {
            ["stream", t, r] => match (t.parse(), r.parse()) {
                (Ok(tokens), Ok(per_sec)) if per_sec > 0 => Self::Stream { tokens, per_sec },
                _ => Self::Reply,
            },
            ["items", n] => n.parse().map_or(Self::Reply, |n| Self::Items { n }),
            _ => Self::Reply,
        }
    }
}

/// `~T<epoch µs>~`: the stamp a streamed token carries.
pub fn stamp_now() -> String {
    let us = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_micros();
    format!("~T{us}~")
}

#[derive(Debug, Clone, Default)]
pub struct BenchHarness;

fn caps() -> Caps {
    Caps {
        modes: vec![RuntimeMode::ApprovalRequired, RuntimeMode::FullAccess],
        ..Caps::default()
    }
}

impl Harness for BenchHarness {
    fn harness(&self) -> HarnessRef {
        HarnessRef {
            kind: HarnessKind::Acp,
            agent: Some(BENCH_AGENT.into()),
        }
    }

    fn capabilities(&self, _account: &AccountInfo) -> Caps {
        caps()
    }

    fn open(&self, spec: SessionSpec) -> BoxFuture<'_, Result<SessionHandle, HarnessError>> {
        Box::pin(async move {
            let (handle, end) = SessionHandle::pair(caps());
            let session_id = spec
                .resume
                .unwrap_or_else(|| format!("bench-{}", spec.thread_id));
            tokio::spawn(run(end, session_id));
            Ok(handle)
        })
    }
}

async fn run(mut end: SessionEnd, session_id: String) {
    let started = AdapterEvent::SessionStarted {
        native_session_id: session_id,
        model: None,
        caps: caps(),
        models: Vec::new(),
        commands: Vec::new(),
    };
    if end.events.send(started).await.is_err() {
        return;
    }
    let mut turn_no = 0u64;
    while let Some(cmd) = end.commands.recv().await {
        match cmd {
            SessionCommand::SendTurn(turn) => {
                turn_no += 1;
                if !play(&mut end, turn_no, BenchTurn::parse(&turn.text)).await {
                    return;
                }
            }
            SessionCommand::Close => break,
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

async fn send(end: &mut SessionEnd, ev: AdapterEvent) -> bool {
    end.events.send(ev).await.is_ok()
}

fn started(key: &NativeKey) -> AdapterEvent {
    AdapterEvent::ItemStarted {
        key: key.clone(),
        kind: ItemKind::AssistantMessage,
        meta: ItemMeta::default(),
        parent: None,
        raw: None,
    }
}

fn completed(key: NativeKey) -> AdapterEvent {
    AdapterEvent::ItemCompleted {
        key,
        status: ItemStatus::Completed,
        final_text: None,
        raw: None,
    }
}

/// Plays one turn. An interrupt ends it early; returns false when the session should end.
async fn play(end: &mut SessionEnd, turn_no: u64, turn: BenchTurn) -> bool {
    if !send(
        end,
        AdapterEvent::TurnStarted {
            native_turn_id: None,
        },
    )
    .await
    {
        return false;
    }
    match turn {
        BenchTurn::Reply => {
            let key = NativeKey(format!("t{turn_no}-reply"));
            for ev in [
                started(&key),
                AdapterEvent::TextDelta {
                    key: key.clone(),
                    text: "Done.".into(),
                },
                completed(key),
            ] {
                if !send(end, ev).await {
                    return false;
                }
            }
        }
        BenchTurn::Items { n } => {
            for i in 0..n {
                let key = NativeKey(format!("t{turn_no}-i{i}"));
                let text = format!(
                    "### Step {i}\n\nChecked `src/module_{m}.rs` and the tests around it: \
                     nothing to change in this part, moving on to the next file.",
                    m = i % 97
                );
                for ev in [
                    started(&key),
                    AdapterEvent::TextDelta {
                        key: key.clone(),
                        text,
                    },
                    completed(key),
                ] {
                    if !send(end, ev).await {
                        return false;
                    }
                }
            }
        }
        BenchTurn::Stream { tokens, per_sec } => {
            let key = NativeKey(format!("t{turn_no}-stream"));
            if !send(end, started(&key)).await {
                return false;
            }
            let gap = Duration::from_secs_f64(1.0 / f64::from(per_sec));
            let mut tick = tokio::time::interval(gap);
            tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Burst);
            for i in 0..tokens {
                tokio::select! {
                    _ = tick.tick() => {}
                    cmd = end.commands.recv() => match cmd {
                        Some(SessionCommand::Interrupt { .. }) => {
                            return send(end, AdapterEvent::TurnCompleted {
                                outcome: TurnOutcome::Interrupted,
                            }).await;
                        }
                        Some(SessionCommand::Close) | None => return false,
                        Some(_) => {}
                    },
                }
                let text = format!("w{i}{} ", stamp_now());
                if !send(
                    end,
                    AdapterEvent::TextDelta {
                        key: key.clone(),
                        text,
                    },
                )
                .await
                {
                    return false;
                }
            }
            if !send(end, completed(key)).await {
                return false;
            }
        }
    }
    send(
        end,
        AdapterEvent::TurnCompleted {
            outcome: TurnOutcome::Completed,
        },
    )
    .await
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn prompts_pick_the_turn() {
        assert_eq!(
            BenchTurn::parse("stream 200 100"),
            BenchTurn::Stream {
                tokens: 200,
                per_sec: 100
            }
        );
        assert_eq!(
            BenchTurn::parse(" items  10000 "),
            BenchTurn::Items { n: 10_000 }
        );
        assert_eq!(BenchTurn::parse("stream 5 0"), BenchTurn::Reply);
        assert_eq!(BenchTurn::parse("hello"), BenchTurn::Reply);
        let s = stamp_now();
        assert!(
            s.starts_with("~T") && s.ends_with('~') && s.len() > 18,
            "{s}"
        );
    }

    #[tokio::test]
    async fn stream_turn_stamps_every_token() {
        let (mut handle, end) = SessionHandle::pair(caps());
        tokio::spawn(run(end, "s".into()));
        handle
            .send_turn(TurnSpec {
                text: "stream 5 1000".into(),
                attachments: Vec::new(),
                author: Author {
                    principal: tandem_proto::PrincipalId::new(),
                    kind: tandem_proto::AuthorKind::Human,
                    name: None,
                },
                cap: RuntimeMode::FullAccess,
                interaction: InteractionMode::Default,
                turn_cap: None,
            })
            .await
            .unwrap();
        let mut stamps = 0;
        loop {
            match handle.next_event().await.unwrap() {
                AdapterEvent::TextDelta { text, .. } => {
                    assert!(text.contains("~T"), "{text}");
                    stamps += 1;
                }
                AdapterEvent::TurnCompleted { .. } => break,
                _ => {}
            }
        }
        assert_eq!(stamps, 5);
    }
}
