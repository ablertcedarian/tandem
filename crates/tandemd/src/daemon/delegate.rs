//! `delegate_task` (SPEC §7, M6 "cross-harness delegate_task"): an agent in a tandem thread
//! hands a prompt to another harness/model. The task is a child thread (`parent_thread_id`)
//! the user can open, approve requests in and continue; the parent's transcript shows it as a
//! `subagent` item (tool `delegate_task`, keyed `tandem-delegate:<child>`) that completes with
//! the child's final answer.
//!
//! Works for every harness tandem drives, since the tool is served over the gateway's MCP
//! endpoint; ACP agents without HTTP MCP reach it through the stdio `mcp-bridge`.

use std::sync::Weak;
use std::time::{Duration, Instant};

use serde_json::{Value, json};
use tandem_proto::{
    HarnessKind, HarnessRef, InteractionMode, ItemKind, ItemMeta, ItemStatus, OpId, Rpc, RpcOk,
    RuntimeMode, Selection, ThreadId, ThreadStatus, ThreadSummary, TurnInput,
};
use tandem_store::SnapshotWindow;

use super::{Daemon, Inner, NewWorktree};
use crate::actor::ActorMsg;
use crate::actor::task::DELEGATE_KEY_PREFIX;
use crate::harness::{AdapterEvent, NativeKey};
use crate::mcp::policy::Initiator;
use crate::mcp::tools::{DelegateHarness, DelegateRequest, DelegateWorkspace};

/// A delegated task may delegate once more; deeper chains are refused.
const MAX_DEPTH: usize = 2;
pub(super) const POLL: Duration = Duration::from_millis(500);
/// Longest final answer handed back to the parent.
pub(super) const MAX_RESULT_BYTES: usize = 60_000;

/// The ACP agent ids that run Gemini.
const GEMINI_AGENTS: [&str; 4] = ["gemini", "antigravity", "agy", "gemini-cli"];

/// Picks the harness a delegated task runs on from what this daemon drives.
pub(crate) fn resolve_harness(
    want: &DelegateHarness,
    available: &[HarnessRef],
) -> Result<HarnessRef, String> {
    let found = match want {
        DelegateHarness::Claude => available.iter().find(|h| h.kind == HarnessKind::Claude),
        DelegateHarness::Codex => available.iter().find(|h| h.kind == HarnessKind::Codex),
        // tandem's own Gemini harness first, else an ACP agent that runs Gemini.
        DelegateHarness::Gemini => available
            .iter()
            .find(|h| h.kind == HarnessKind::Gemini)
            .or_else(|| {
                available.iter().find(|h| {
                    h.kind == HarnessKind::Acp
                        && h.agent.as_deref().is_some_and(|a| {
                            let a = a.to_ascii_lowercase();
                            GEMINI_AGENTS.contains(&a.as_str()) || a.contains("gemini")
                        })
                })
            }),
        DelegateHarness::Acp(id) => available
            .iter()
            .find(|h| h.kind == HarnessKind::Acp && h.agent.as_deref() == Some(id.as_str())),
    };
    found.cloned().ok_or_else(|| {
        format!(
            "tandem does not run {} on this machine; install it and sign in from tandem first",
            want.label()
        )
    })
}

/// A thread title from the prompt's first line.
fn title_from(prompt: &str) -> String {
    let line = prompt.lines().find(|l| !l.trim().is_empty()).unwrap_or("");
    let t: String = line.trim().chars().take(60).collect();
    if t.is_empty() {
        "Delegated task".into()
    } else {
        t
    }
}

/// What the child agent is told before the parent's prompt.
fn child_prompt(req: &DelegateRequest) -> String {
    let place = match req.workspace {
        DelegateWorkspace::SharedReadOnly => {
            "You work in the delegating agent's checkout and should treat it as read-only: \
             investigate and report rather than change things."
        }
        DelegateWorkspace::OwnWorktree => {
            "You work in your own git worktree, branched from the delegating agent's branch \
             (its uncommitted changes are not in it). Commit what you change."
        }
    };
    format!(
        "[Delegated by another coding agent through tandem. {place} Your final message is \
         returned to that agent as the task's result, so make it a complete, self-contained \
         answer.]\n\n{}",
        req.prompt
    )
}

pub(super) fn busy(status: ThreadStatus) -> bool {
    matches!(
        status,
        ThreadStatus::Running | ThreadStatus::WaitingForApproval | ThreadStatus::WaitingForInput
    )
}

pub(super) fn status_name(status: ThreadStatus) -> &'static str {
    match status {
        ThreadStatus::Idle => "completed",
        ThreadStatus::Running => "running",
        ThreadStatus::WaitingForApproval => "waiting_for_approval",
        ThreadStatus::WaitingForInput => "waiting_for_input",
        ThreadStatus::Interrupted => "interrupted",
        ThreadStatus::Error => "failed",
    }
}

pub(super) fn cut(mut s: String, max: usize) -> String {
    if s.len() > max {
        let mut end = max;
        while !s.is_char_boundary(end) {
            end -= 1;
        }
        s.truncate(end);
        s.push_str("\n[truncated]");
    }
    s
}

pub(super) async fn summary_of(inner: &Inner, t: ThreadId) -> Result<ThreadSummary, String> {
    inner
        .ctx
        .store
        .snapshot(
            t,
            SnapshotWindow {
                max_items: 1,
                max_bytes: 0,
            },
        )
        .await
        .map_err(|e| e.to_string())?
        .map(|s| s.thread)
        .ok_or_else(|| "no such thread".to_owned())
}

/// A delegated task's state as the tools report it.
async fn report(inner: &Inner, parent: ThreadId, task: ThreadId) -> Result<Value, String> {
    let child = summary_of(inner, task).await?;
    if child.parent_thread_id != Some(parent) {
        return Err("that task_id is not a task this thread delegated".into());
    }
    let done = !busy(child.status);
    let mut out = json!({
        "task_id": task,
        "thread_title": child.title,
        "harness": harness_label(&child.selection.harness),
        "model": child.selection.model,
        "status": status_name(child.status),
        "done": done,
    });
    match child.status {
        ThreadStatus::WaitingForApproval | ThreadStatus::WaitingForInput => {
            out["note"] =
                json!("the subagent is waiting for the user to answer in its tandem thread");
        }
        _ => {}
    }
    if done {
        let (items, _) = inner
            .ctx
            .store
            .history(task, i64::MAX as u64, 200)
            .await
            .map_err(|e| e.to_string())?;
        let top = |k: ItemKind| {
            items
                .iter()
                .rev()
                .find(|i| i.kind == k && i.meta.parent_item_id.is_none())
        };
        if let Some(a) = top(ItemKind::AssistantMessage) {
            let mut text = a.text.clone();
            if a.text_len as usize > a.text.len() {
                text.push_str("\n[truncated]");
            }
            out["result"] = json!(cut(text, MAX_RESULT_BYTES));
        }
        if child.status == ThreadStatus::Error
            && let Some(e) = top(ItemKind::Error)
        {
            out["error"] = json!(cut(e.text.clone(), 4_000));
        }
    }
    Ok(out)
}

pub(super) fn harness_label(h: &HarnessRef) -> String {
    match (h.kind, h.agent.as_deref()) {
        (HarnessKind::Claude, _) => "claude".into(),
        (HarnessKind::Codex, _) => "codex".into(),
        (HarnessKind::Gemini, _) => "gemini".into(),
        (HarnessKind::Acp, Some(a)) => a.to_owned(),
        (HarnessKind::Acp, None) => "acp".into(),
    }
}

/// Polls until the task is done or `wait` elapses; holds the daemon only between polls.
async fn wait_for(
    daemon: Weak<Inner>,
    parent: ThreadId,
    task: ThreadId,
    wait: Option<Duration>,
) -> Result<Value, String> {
    let deadline = wait.map(|w| Instant::now() + w);
    loop {
        let inner = daemon
            .upgrade()
            .ok_or_else(|| "the daemon is shutting down".to_owned())?;
        let r = report(&inner, parent, task).await?;
        drop(inner);
        if r["done"] == true {
            return Ok(r);
        }
        if deadline.is_some_and(|d| Instant::now() >= d) {
            let mut r = r;
            r["hint"] = json!(
                "still working; call task_status with this task_id (wait: true) to keep waiting"
            );
            return Ok(r);
        }
        tokio::time::sleep(POLL).await;
    }
}

impl Daemon {
    pub(super) async fn delegate(
        &self,
        parent: ThreadId,
        req: DelegateRequest,
        initiator: Initiator,
    ) -> Result<Value, String> {
        // The gateway's policy already refuses capped turns; this is the backstop.
        if !initiator.unconfined() {
            return Err("only turns the owner started can delegate tasks".into());
        }
        let inner = &*self.inner;
        let p = summary_of(inner, parent).await?;
        let mut depth = 0;
        let mut up = p.parent_thread_id;
        while let Some(t) = up {
            depth += 1;
            if depth >= MAX_DEPTH {
                return Err(format!(
                    "delegated tasks nest at most {MAX_DEPTH} deep; do this one yourself"
                ));
            }
            up = summary_of(inner, t)
                .await
                .ok()
                .and_then(|s| s.parent_thread_id);
        }
        let available: Vec<HarnessRef> = inner.ctx.harnesses.iter().map(|h| h.harness()).collect();
        let harness = resolve_harness(&req.harness, &available)?;
        if let Some(a) = req.account {
            let info = self
                .accounts()
                .info_for(a, Some(&harness))
                .await
                .map_err(|e| e.message)?;
            if info.harness != harness {
                return Err(format!(
                    "account {a} belongs to another agent than {}",
                    req.harness.label()
                ));
            }
        }
        let (mode, worktree) = match req.workspace {
            // In the parent's checkout the child asks before changing things, unless the
            // owner runs the parent in full access: then nothing asks, the child included.
            DelegateWorkspace::SharedReadOnly => (
                if p.selection.mode.min(initiator.cap) == RuntimeMode::FullAccess {
                    RuntimeMode::FullAccess
                } else {
                    RuntimeMode::ApprovalRequired
                },
                NewWorktree::Shared(p.worktree.clone()),
            ),
            DelegateWorkspace::OwnWorktree => {
                if p.project_id.is_none() {
                    return Err(
                        "an own worktree needs a project; delegate with workspace `shared`".into(),
                    );
                }
                (
                    p.selection.mode.min(initiator.cap),
                    NewWorktree::Branch {
                        base: p.worktree.as_ref().map(|w| w.branch.clone()),
                    },
                )
            }
        };
        let selection = Selection {
            harness: harness.clone(),
            account_id: req.account,
            model: req.model.clone(),
            effort: req.effort,
            mode,
            interaction: InteractionMode::Default,
        };
        let title = req.title.clone().unwrap_or_else(|| title_from(&req.prompt));
        let owner = inner.config.owner.clone();
        let child = match self
            .create_thread_with(
                owner.clone(),
                Some(OpId::new()),
                Some(title.clone()),
                Some(selection),
                p.project_id,
                worktree,
                Some(parent),
            )
            .await
            .map_err(|e| e.message)?
        {
            RpcOk::Thread { thread } => thread,
            _ => return Err("unexpected reply creating the task's thread".into()),
        };
        let task = child.thread_id;
        let workspace = match req.workspace {
            DelegateWorkspace::SharedReadOnly => "shared",
            DelegateWorkspace::OwnWorktree => "worktree",
        };
        let key = NativeKey(format!("{DELEGATE_KEY_PREFIX}{task}"));
        let meta = ItemMeta {
            title: Some(title),
            tool_name: Some("delegate_task".into()),
            mcp_server: Some("tandem".into()),
            input: Some(json!({
                "task_id": task,
                "child_thread_id": task,
                "harness": harness_label(&harness),
                "harness_kind": harness.kind,
                "model": req.model,
                "effort": req.effort,
                "workspace": workspace,
                "prompt": cut(req.prompt.clone(), 2_000),
            })),
            ..ItemMeta::default()
        };
        inner.ctx.send(
            parent,
            ActorMsg::GatewayItem {
                event: AdapterEvent::ItemStarted {
                    key: key.clone(),
                    kind: ItemKind::Subagent,
                    meta,
                    parent: None,
                    raw: None,
                },
            },
        );
        let sent = self
            .actor_call(
                owner,
                Some(OpId::new()),
                task,
                Rpc::TurnSend {
                    thread_id: task,
                    input: TurnInput {
                        text: child_prompt(&req),
                        attachments: Vec::new(),
                    },
                },
            )
            .await;
        if let Err(e) = sent {
            inner.ctx.send(
                parent,
                ActorMsg::GatewayItem {
                    event: AdapterEvent::ItemCompleted {
                        key,
                        status: ItemStatus::Failed,
                        final_text: Some(e.message.clone()),
                        raw: None,
                    },
                },
            );
            return Err(format!("the task did not start: {}", e.message));
        }
        // Completes the parent's item with the child's answer once the child settles.
        let weak = std::sync::Arc::downgrade(&self.inner);
        tokio::spawn(async move {
            let r = wait_for(weak.clone(), parent, task, None).await;
            let Some(inner) = weak.upgrade() else { return };
            let (status, text) = match r {
                Ok(v) => {
                    let status = match v["status"].as_str() {
                        Some("completed") => ItemStatus::Completed,
                        Some("interrupted") => ItemStatus::Interrupted,
                        _ => ItemStatus::Failed,
                    };
                    let text = v["result"]
                        .as_str()
                        .or(v["error"].as_str())
                        .unwrap_or("")
                        .to_owned();
                    (status, text)
                }
                Err(e) => (ItemStatus::Failed, e),
            };
            inner.ctx.send(
                parent,
                ActorMsg::GatewayItem {
                    event: AdapterEvent::ItemCompleted {
                        key,
                        status,
                        final_text: Some(text),
                        raw: None,
                    },
                },
            );
        });
        Ok(json!({
            "task_id": task,
            "thread_title": child.title,
            "harness": harness_label(&harness),
            "model": req.model,
            "workspace": workspace,
            "status": "running",
            "done": false,
            "hint": "call task_status with this task_id (wait: true blocks until it finishes) \
                     to get the result; task_cancel stops it",
        }))
    }

    pub(super) async fn delegated_status(
        &self,
        parent: ThreadId,
        task: ThreadId,
        wait: Option<Duration>,
    ) -> Result<Value, String> {
        match wait {
            None => report(&self.inner, parent, task).await,
            Some(_) => wait_for(std::sync::Arc::downgrade(&self.inner), parent, task, wait).await,
        }
    }

    pub(super) async fn delegated_cancel(
        &self,
        parent: ThreadId,
        task: ThreadId,
    ) -> Result<(), String> {
        let child = summary_of(&self.inner, task).await?;
        if child.parent_thread_id != Some(parent) {
            return Err("that task_id is not a task this thread delegated".into());
        }
        if !busy(child.status) {
            return Err("that task has already finished".into());
        }
        self.actor_call(
            self.inner.config.owner.clone(),
            Some(OpId::new()),
            task,
            Rpc::TurnStop {
                thread_id: task,
                run_id: None,
            },
        )
        .await
        .map(|_| ())
        .map_err(|e| e.message)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn r(kind: HarnessKind, agent: Option<&str>) -> HarnessRef {
        HarnessRef {
            kind,
            agent: agent.map(str::to_owned),
        }
    }

    #[test]
    fn harnesses_resolve_from_what_the_daemon_runs() {
        let all = [
            r(HarnessKind::Claude, None),
            r(HarnessKind::Codex, None),
            r(HarnessKind::Acp, Some("goose")),
            r(HarnessKind::Acp, Some("antigravity")),
        ];
        assert_eq!(
            resolve_harness(&DelegateHarness::Codex, &all).unwrap(),
            all[1]
        );
        assert_eq!(
            resolve_harness(&DelegateHarness::Gemini, &all).unwrap(),
            all[3]
        );
        assert_eq!(
            resolve_harness(&DelegateHarness::Acp("goose".into()), &all).unwrap(),
            all[2]
        );
        let with_native = [all[3].clone(), r(HarnessKind::Gemini, None)];
        assert_eq!(
            resolve_harness(&DelegateHarness::Gemini, &with_native).unwrap(),
            with_native[1]
        );
        let err = resolve_harness(&DelegateHarness::Gemini, &all[..2]).unwrap_err();
        assert!(err.contains("Gemini"), "{err}");
    }

    #[test]
    fn titles_and_prompts() {
        assert_eq!(title_from("\n  Find the bug  \nmore"), "Find the bug");
        assert_eq!(title_from("   "), "Delegated task");
        assert_eq!(cut("é".repeat(10), 5).len(), "éé\n[truncated]".len());
        let req = DelegateRequest::parse(&json!({"prompt": "go", "harness": "codex"})).unwrap();
        assert!(child_prompt(&req).ends_with("\n\ngo"));
        assert!(child_prompt(&req).contains("read-only"));
    }
}
