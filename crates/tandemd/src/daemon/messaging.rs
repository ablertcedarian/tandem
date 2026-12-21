//! Threads messaging each other (tandem's `thread_list` / `thread_send` tools): an agent finds
//! the owner's other threads and posts a message into one as a new turn, optionally waiting for
//! that thread's answer. Only turns the owner started may do this (the gateway's policy refuses
//! capped turns; [`Daemon::thread_send`] checks again).
//!
//! The message arrives as a user turn authored by the owner, headed with where it came from, so
//! the receiving agent (and anyone reading the thread) can tell it from the user's own words.
//! A busy thread queues it like any prompt.

use std::sync::Weak;
use std::time::{Duration, Instant};

use serde_json::{Value, json};
use tandem_proto::{ItemId, ItemKind, OpId, Rpc, RpcOk, ThreadId, ThreadStatus, TurnInput};
use tandem_store::ThreadListQuery;

use super::delegate::{MAX_RESULT_BYTES, POLL, busy, cut, harness_label, status_name, summary_of};
use super::{Daemon, Inner};
use crate::mcp::policy::Initiator;

/// Longest message one `thread_send` carries.
pub const MAX_MESSAGE_BYTES: usize = 100_000;

/// The text the receiving thread sees.
pub fn incoming(from_title: &str, from: ThreadId, message: &str, waiting: bool) -> String {
    let reply = if waiting {
        "The sender is waiting: your final answer to this turn is returned to it, so make it a \
         complete reply."
    } else {
        "The sender is not waiting for an answer; to reply, call tandem's `thread_send` with this \
         thread_id."
    };
    format!(
        "[Message from another tandem thread, \"{from_title}\" (thread_id {from}), sent by its \
         agent on the user's behalf. {reply}]\n\n{message}"
    )
}

impl Daemon {
    /// The owner's threads, newest first, for an agent looking for one to message.
    pub(super) async fn agent_thread_list(
        &self,
        own: ThreadId,
        query: Option<String>,
        limit: usize,
    ) -> Result<Value, String> {
        let page = self
            .inner
            .ctx
            .store
            .thread_list(ThreadListQuery {
                project_id: None,
                include_archived: false,
                cursor: None,
                limit: 500,
            })
            .await
            .map_err(|e| e.to_string())?;
        let projects = self
            .inner
            .ctx
            .store
            .projects()
            .await
            .map_err(|e| e.to_string())?;
        let words: Vec<String> = query
            .unwrap_or_default()
            .split_whitespace()
            .map(str::to_lowercase)
            .collect();
        let mut threads = page.threads;
        threads.sort_by_key(|t| std::cmp::Reverse(t.updated_ms));
        let out: Vec<Value> = threads
            .iter()
            .filter(|t| {
                let title = t.title.to_lowercase();
                words.iter().all(|w| title.contains(w.as_str()))
            })
            .take(limit)
            .map(|t| {
                json!({
                    "thread_id": t.thread_id,
                    "title": t.title,
                    "status": status_name(t.status),
                    "harness": harness_label(&t.selection.harness),
                    "model": t.selection.model,
                    "project": t.project_id.and_then(|p| projects.iter().find(|x| x.project_id == p)).map(|p| p.name.clone()),
                    "this_thread": t.thread_id == own,
                    "updated_ms": t.updated_ms,
                })
            })
            .collect();
        Ok(json!({ "threads": out }))
    }

    /// Posts `message` into `to` as a turn; with `wait`, returns `to`'s answer once it settles.
    pub(super) async fn thread_send(
        &self,
        from: ThreadId,
        to: ThreadId,
        message: String,
        wait: Option<Duration>,
        initiator: Initiator,
    ) -> Result<Value, String> {
        if !initiator.unconfined() {
            return Err("only turns the owner started can message other threads".into());
        }
        if to == from {
            return Err("that is this thread; message another one".into());
        }
        if message.trim().is_empty() {
            return Err("`message` is empty".into());
        }
        if message.len() > MAX_MESSAGE_BYTES {
            return Err(format!("`message` is over {MAX_MESSAGE_BYTES} bytes"));
        }
        let sender = summary_of(&self.inner, from).await?;
        let target = summary_of(&self.inner, to)
            .await
            .map_err(|_| "no such thread (see thread_list)".to_owned())?;
        if target.archived_ms.is_some() {
            return Err("that thread is archived".into());
        }
        let ok = self
            .actor_call(
                self.inner.config.owner.clone(),
                Some(OpId::new()),
                to,
                Rpc::TurnSend {
                    thread_id: to,
                    input: TurnInput {
                        text: incoming(&sender.title, from, &message, wait.is_some()),
                        attachments: Vec::new(),
                    },
                },
            )
            .await
            .map_err(|e| format!("the message was not delivered: {}", e.message))?;
        let RpcOk::TurnAccepted { item_id, queued } = ok else {
            return Err("unexpected reply from the thread".into());
        };
        let sent = json!({
            "thread_id": to,
            "thread_title": target.title,
            "message_item_id": item_id,
            "queued": queued,
        });
        let Some(wait) = wait else {
            let mut out = sent;
            out["delivered"] = json!(true);
            out["hint"] = json!(
                "the thread is working on it; call thread_send again with wait, or read its \
                 answer later with thread_read"
            );
            return Ok(out);
        };
        let mut out = wait_reply(std::sync::Arc::downgrade(&self.inner), to, item_id, wait).await?;
        if let (Value::Object(o), Value::Object(s)) = (&mut out, sent) {
            for (k, v) in s {
                o.entry(k).or_insert(v);
            }
        }
        Ok(out)
    }
}

/// The reply to one message, once the thread has run it: the newest top-level assistant message
/// after it. `done: false` when `wait` ran out first.
async fn reply_to(inner: &Inner, to: ThreadId, item: ItemId) -> Result<Value, String> {
    let summary = summary_of(inner, to).await?;
    let (items, _) = inner
        .ctx
        .store
        .history(to, i64::MAX as u64, 200)
        .await
        .map_err(|e| e.to_string())?;
    let Some(mine) = items.iter().find(|i| i.item_id == item) else {
        // Still queued behind the thread's current turn.
        return Ok(json!({ "done": false, "status": "queued" }));
    };
    if busy(summary.status) {
        let mut v = json!({ "done": false, "status": status_name(summary.status) });
        if matches!(
            summary.status,
            ThreadStatus::WaitingForApproval | ThreadStatus::WaitingForInput
        ) {
            v["note"] = json!("the thread is waiting for the user to answer in tandem");
        }
        return Ok(v);
    }
    let after = |k: ItemKind| {
        items
            .iter()
            .rev()
            .take_while(|i| i.ordinal > mine.ordinal)
            .find(|i| i.kind == k && i.meta.parent_item_id.is_none())
    };
    let mut out = json!({ "done": true, "status": status_name(summary.status) });
    if let Some(a) = after(ItemKind::AssistantMessage) {
        let mut text = a.text.clone();
        if a.text_len as usize > a.text.len() {
            text.push_str("\n[truncated]");
        }
        out["reply"] = json!(cut(text, MAX_RESULT_BYTES));
    }
    if let Some(e) = after(ItemKind::Error) {
        out["error"] = json!(cut(e.text.clone(), 4_000));
    }
    Ok(out)
}

async fn wait_reply(
    daemon: Weak<Inner>,
    to: ThreadId,
    item: ItemId,
    wait: Duration,
) -> Result<Value, String> {
    let deadline = Instant::now() + wait;
    loop {
        let inner = daemon
            .upgrade()
            .ok_or_else(|| "the daemon is shutting down".to_owned())?;
        let r = reply_to(&inner, to, item).await?;
        drop(inner);
        if r["done"] == true {
            return Ok(r);
        }
        if Instant::now() >= deadline {
            let mut r = r;
            r["hint"] =
                json!("still working; read its answer later with thread_read on this thread_id");
            return Ok(r);
        }
        tokio::time::sleep(POLL).await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn incoming_names_the_sender_and_how_to_reply() {
        let from = ThreadId::from_parts(1, [1; 10]);
        let waiting = incoming("Planner", from, "Run the benchmarks", true);
        assert!(waiting.contains("\"Planner\""));
        assert!(waiting.contains(&from.to_string()));
        assert!(waiting.contains("returned to it"));
        assert!(waiting.ends_with("Run the benchmarks"));
        assert!(incoming("Planner", from, "hi", false).contains("call tandem's `thread_send`"));
    }
}
