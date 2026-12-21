//! Per-thread inbox between the app-server's reader and a thread's session task.
//!
//! The reader must never block (R3 §2.5, §5 #11: a blocked reader also stalls every reply on
//! the shared connection), so pushes never wait. Memory stays bounded where it matters: a text
//! delta that follows a delta for the same item and stream is appended to it instead of queued
//! (R3 §4.1 "coalesce deltas instead of dropping them"), so a session that falls behind a fast
//! stream holds one growing string per item, not one entry per token.

use std::collections::VecDeque;

use jsonl_rpc::ErrorObject;
use jsonl_rpc::Id;
use parking_lot::Mutex;
use serde_json::Value;
use tokio::sync::{Notify, oneshot};

/// Which delta stream a text delta belongs to.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Stream {
    Agent,
    ReasoningSummary(i64),
    ReasoningText(i64),
    Plan,
    CommandOutput,
    FileChangeOutput,
}

impl Stream {
    /// The delta notification for `method`, if it is one.
    pub fn for_method(method: &str, params: &Value) -> Option<Self> {
        let idx = |k: &str| params.get(k).and_then(Value::as_i64).unwrap_or(0);
        Some(match method {
            "item/agentMessage/delta" => Self::Agent,
            "item/reasoning/summaryTextDelta" => Self::ReasoningSummary(idx("summaryIndex")),
            "item/reasoning/textDelta" => Self::ReasoningText(idx("contentIndex")),
            "item/plan/delta" => Self::Plan,
            "item/commandExecution/outputDelta" => Self::CommandOutput,
            "item/fileChange/outputDelta" => Self::FileChangeOutput,
            _ => return None,
        })
    }
}

/// What a session task receives.
#[derive(Debug)]
pub enum Inbound {
    /// A notification for this thread (or one of its sub-agent threads).
    Note { method: String, params: Value },
    /// A text delta, possibly several coalesced.
    Delta {
        thread_id: String,
        item_id: String,
        stream: Stream,
        text: String,
    },
    /// A server→client request; the session answers through `reply`.
    Request {
        id: Id,
        method: String,
        params: Value,
        reply: oneshot::Sender<Result<Value, ErrorObject>>,
    },
    /// The reply to a request the session sent, tagged by the session.
    Reply {
        tag: u64,
        result: Result<Value, jsonl_rpc::RpcError>,
    },
    /// A deadline the session armed fired.
    Timer { tag: u64 },
    /// The app-server is gone.
    ServerExited(jsonl_rpc::ExitInfo),
}

#[derive(Debug, Default)]
pub struct Inbox {
    queue: Mutex<VecDeque<Inbound>>,
    notify: Notify,
}

impl Inbox {
    pub fn push(&self, ev: Inbound) {
        {
            let mut q = self.queue.lock();
            if let Inbound::Delta {
                thread_id,
                item_id,
                stream,
                text,
            } = &ev
                && let Some(Inbound::Delta {
                    thread_id: t,
                    item_id: i,
                    stream: s,
                    text: tail,
                }) = q.back_mut()
                && t == thread_id
                && i == item_id
                && s == stream
            {
                tail.push_str(text);
                drop(q);
                self.notify.notify_one();
                return;
            }
            q.push_back(ev);
        }
        self.notify.notify_one();
    }

    /// The next entry, waiting if there is none.
    pub async fn next(&self) -> Inbound {
        loop {
            if let Some(ev) = self.queue.lock().pop_front() {
                return ev;
            }
            self.notify.notified().await;
        }
    }

    pub fn try_next(&self) -> Option<Inbound> {
        self.queue.lock().pop_front()
    }

    pub fn len(&self) -> usize {
        self.queue.lock().len()
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn delta(item: &str, stream: Stream, text: &str) -> Inbound {
        Inbound::Delta {
            thread_id: "t".into(),
            item_id: item.into(),
            stream,
            text: text.into(),
        }
    }

    /// R3 §5 #9 and §4.1: deltas stay appends, and a backlog coalesces per item and stream
    /// without reordering anything.
    #[tokio::test]
    async fn deltas_coalesce_only_with_the_tail() {
        let inbox = Inbox::default();
        for t in ["a", "b", "c"] {
            inbox.push(delta("i1", Stream::Agent, t));
        }
        inbox.push(delta("i1", Stream::ReasoningSummary(0), "r"));
        inbox.push(delta("i1", Stream::Agent, "d"));
        inbox.push(Inbound::Note {
            method: "x".into(),
            params: Value::Null,
        });
        inbox.push(delta("i1", Stream::Agent, "e"));
        inbox.push(delta("i2", Stream::Agent, "f"));
        assert_eq!(inbox.len(), 6);
        let texts: Vec<String> = std::iter::from_fn(|| inbox.try_next())
            .map(|e| match e {
                Inbound::Delta { item_id, text, .. } => format!("{item_id}:{text}"),
                Inbound::Note { method, .. } => method,
                other => format!("{other:?}"),
            })
            .collect();
        assert_eq!(texts, ["i1:abc", "i1:r", "i1:d", "x", "i1:e", "i2:f"]);
    }

    #[tokio::test]
    async fn next_wakes_on_push() {
        let inbox = std::sync::Arc::new(Inbox::default());
        let i2 = inbox.clone();
        let waiter = tokio::spawn(async move { i2.next().await });
        tokio::task::yield_now().await;
        inbox.push(Inbound::Timer { tag: 7 });
        assert!(matches!(waiter.await.unwrap(), Inbound::Timer { tag: 7 }));
    }
}
