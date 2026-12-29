//! `thread.fork` and `thread.aside` (SPEC M6 P1 fork/rewind).
//!
//! **Fork** makes a new thread with the parent's project, harness and account, linked back by
//! `parent_thread_id`. It copies the parent's finished items up to the cut (renumbered, so the
//! fork's ordinals stay dense) and continues the conversation one of two ways:
//! - natively, when the harness forks sessions at a turn (`Caps::rollback_by_fork`, Claude):
//!   the fork's first session opens as `--resume S --resume-session-at U --fork-session` from
//!   the last kept run's place in its conversation (store `runs.native_session/native_turn`,
//!   recorded from `TurnIdentified`), after the harness confirms that cut exists;
//! - otherwise by a portable handoff of the copied items on the fork's first turn (SPEC §5),
//!   the same path a harness switch takes.
//!
//! The cut is always between runs: a user message that starts a run is cut before (the client
//! offers its text as the fork's first prompt), anything else keeps the whole run it belongs to.
//!
//! **Aside** asks one read-only question on a throwaway fork of the thread's session (see
//! [`crate::harness::aside`]); nothing is written to the thread.

use std::path::Path;

use tandem_proto::{
    ErrorCode, Event, EventEnvelope, ItemId, ItemKind, OpId, Principal, RpcError, RpcOk, Seq,
    ThreadId, ThreadStatus, ThreadSummary,
};
use tandem_store::{CommitBatch, ItemRow, ProjectionOp, RunNativeRow, SnapshotWindow, StoredItem};

use super::{Daemon, internal, now_ms};
use crate::actor::MAX_TITLE;
use crate::harness::aside;
use crate::harness::{KeptTurn, RollbackPlan};

/// Where a fork cuts the parent's timeline: items below `before` are kept.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Cut {
    pub before: u64,
    /// Cut before this run-starting user message (offered as the fork's first prompt).
    pub prompt: Option<ItemId>,
}

/// Finds the cut for forking at `item_id` (`None`: everything finished). `items` are the
/// parent's finished items and `runs` its runs, both oldest first.
pub(crate) fn cut_for(
    items: &[StoredItem],
    runs: &[RunNativeRow],
    item_id: Option<ItemId>,
) -> Result<Cut, RpcError> {
    let Some(id) = item_id else {
        // A run still going is left out: its turn has no end to fork after yet.
        let before = runs
            .iter()
            .find(|r| r.running)
            .map_or(u64::MAX, |r| r.ordinal);
        return Ok(Cut {
            before,
            prompt: None,
        });
    };
    let item = items
        .iter()
        .find(|i| i.item.item_id == id)
        .map(|i| &i.item)
        .ok_or_else(|| {
            RpcError::new(
                ErrorCode::NotFound,
                format!("no finished item {id} in this thread"),
            )
        })?;
    if item.kind == ItemKind::UserMessage && runs.iter().any(|r| r.ordinal == item.ordinal) {
        return Ok(Cut {
            before: item.ordinal,
            prompt: Some(item.item_id),
        });
    }
    if runs
        .iter()
        .rev()
        .find(|r| r.ordinal <= item.ordinal)
        .is_some_and(|r| r.running)
    {
        return Err(RpcError::new(
            ErrorCode::Conflict,
            "that turn is still running; fork from it once it ends",
        ));
    }
    let before = runs
        .iter()
        .find(|r| r.ordinal > item.ordinal)
        .map_or(u64::MAX, |r| r.ordinal);
    Ok(Cut {
        before,
        prompt: None,
    })
}

/// The fork's title: the parent's, marked, within [`MAX_TITLE`].
pub(crate) fn fork_title(parent: &str) -> String {
    const MARK: &str = " (fork)";
    // A fork of a fork is marked once.
    let mut base = parent.trim().trim_end_matches(MARK).trim_end().to_owned();
    if base.len() + MARK.len() > MAX_TITLE {
        let mut end = MAX_TITLE - MARK.len();
        while !base.is_char_boundary(end) {
            end -= 1;
        }
        base.truncate(end);
    }
    format!("{base}{MARK}")
}

impl Daemon {
    async fn thread_summary(&self, thread_id: ThreadId) -> Result<ThreadSummary, RpcError> {
        self.inner
            .ctx
            .store
            .snapshot(
                thread_id,
                SnapshotWindow {
                    max_items: 0,
                    max_bytes: 0,
                },
            )
            .await
            .map_err(internal)?
            .map(|s| s.thread)
            .ok_or_else(|| RpcError::new(ErrorCode::NotFound, format!("no thread {thread_id}")))
    }

    /// The (session, turn) a native fork of `selection`'s harness continues from after `run`,
    /// when the harness forks at turns and confirms the cut still exists.
    async fn native_cut(
        &self,
        selection: &tandem_proto::Selection,
        run: Option<&RunNativeRow>,
    ) -> Option<(String, String)> {
        let run = run?;
        let (session, turn) = (run.native_session.clone()?, run.native_turn.clone()?);
        let ctx = &self.inner.ctx;
        let caps = crate::actor::task::selected_caps(ctx, selection).await;
        if !caps.rollback_by_fork {
            return None;
        }
        let harness = ctx.harness_for(&selection.harness)?;
        let account = ctx
            .accounts
            .thread_env(selection.account_id, &selection.harness)
            .await
            .ok()?;
        let plan = RollbackPlan {
            session: session.clone(),
            turns: 0,
            drop_turns: Vec::new(),
            keep: KeptTurn::Turn(turn.clone()),
        };
        match harness.check_rollback(account, plan).await {
            Ok(()) => Some((session, turn)),
            Err(e) => {
                tracing::info!(error = %e, "a native fork is not possible; using a handoff");
                None
            }
        }
    }

    pub(super) async fn fork_thread(
        &self,
        principal: Principal,
        op_id: Option<OpId>,
        parent_id: ThreadId,
        item_id: Option<ItemId>,
    ) -> Result<RpcOk, RpcError> {
        if let Some(r) = self.existing_receipt(&principal, op_id).await? {
            return r;
        }
        let ctx = &self.inner.ctx;
        let parent = self.thread_summary(parent_id).await?;
        let (items, runs) = tokio::try_join!(
            ctx.store.fork_items(parent_id, u64::MAX),
            ctx.store.run_natives(parent_id)
        )
        .map_err(internal)?;
        let cut = cut_for(&items, &runs, item_id)?;
        let prompt = match cut
            .prompt
            .and_then(|id| items.iter().find(|i| i.item.item_id == id))
        {
            Some(i) if i.body_blob.is_none() => Some(i.item.text.clone()),
            Some(i) => ctx
                .store
                .item_text(i.item.item_id, 0)
                .await
                .map_err(internal)?
                .map(|t| t.text),
            None => None,
        };
        let kept: Vec<StoredItem> = items
            .into_iter()
            .filter(|i| i.item.ordinal < cut.before)
            .collect();
        let last_run = runs.iter().rev().find(|r| r.ordinal < cut.before);
        let native = self.native_cut(&parent.selection, last_run).await;

        let title = fork_title(&parent.title);
        let now = now_ms();
        let thread_id = ThreadId::new();
        let made = match (&parent.worktree, parent.project_id) {
            // Its own worktree, branched from where the parent's branch is now.
            (Some(w), Some(p)) => Some(
                ctx.make_worktree(thread_id, &title, p, None, Some(&w.branch))
                    .await?,
            ),
            _ => None,
        };
        let worktree = made.as_ref().map(|(w, _)| w.clone());
        let mut events = vec![Event::ThreadCreated {
            project_id: parent.project_id,
            title: title.clone(),
            selection: parent.selection.clone(),
            parent_thread_id: Some(parent_id),
        }];
        if let Some(w) = &worktree {
            events.push(Event::ThreadWorktree {
                worktree: w.clone(),
            });
        }
        let head = Seq(events.len() as u64);
        let summary = ThreadSummary {
            thread_id,
            project_id: parent.project_id,
            title,
            status: ThreadStatus::Idle,
            selection: parent.selection.clone(),
            head_seq: head,
            created_ms: now,
            updated_ms: now,
            pinned_ms: None,
            archived_ms: None,
            worktree,
            parent_thread_id: Some(parent_id),
            // What the parent's history carries, the fork carries too (M5 §6).
            tainted: parent.tainted,
            watchers: 0,
            taint_cap: parent.taint_cap,
            recap: None,
        };
        let mut ops = vec![ProjectionOp::UpsertThread(summary.clone())];
        let had_turns = last_run.is_some();
        ops.extend(kept.into_iter().enumerate().map(|(i, s)| {
            let mut item = s.item;
            item.item_id = ItemId::new();
            item.ordinal = i as u64;
            // The parent's runs are not the fork's.
            item.run_id = None;
            ProjectionOp::PutItem(ItemRow {
                thread_id,
                item,
                last_seq: head,
                body_blob: s.body_blob,
            })
        }));
        let key_account = crate::accounts::effective_account(
            parent.selection.account_id,
            &parent.selection.harness,
        );
        match native {
            Some((session, turn)) => ops.push(ProjectionOp::SetNativeSession {
                thread_id,
                harness: parent.selection.harness.clone(),
                account_id: key_account,
                native_session_id: Some(session),
                fork_at: Some(turn),
                at_ms: now,
            }),
            None if had_turns => ops.push(ProjectionOp::SetHandoff {
                thread_id,
                handoff_from: Some(format!(
                    "a fork of thread {parent_id} (\"{}\")",
                    parent.title
                )),
                at_ms: now,
            }),
            None => {}
        }
        let events = events
            .into_iter()
            .zip(1..)
            .map(|(event, seq)| EventEnvelope {
                thread_id,
                seq: Seq(seq),
                at_ms: now,
                author: Some(principal.author()),
                op_id,
                event,
            })
            .collect();
        let batch = CommitBatch {
            thread_id: Some(thread_id),
            events,
            projection_ops: ops,
            ..CommitBatch::default()
        };
        let reply = Ok(RpcOk::Forked {
            thread: summary.clone(),
            prompt,
        });
        let r = self
            .commit_with_receipt(batch, &principal, op_id, reply)
            .await;
        let created =
            matches!(&r, Ok(RpcOk::Forked { thread, .. }) if thread.thread_id == thread_id);
        if created {
            ctx.shell.upsert(summary);
        } else if let Some((w, project)) = made {
            crate::git::worktree::remove(ctx.git.git(), &project, Path::new(&w.path)).await;
        }
        r
    }

    pub(super) async fn thread_aside(
        &self,
        thread_id: ThreadId,
        question: String,
    ) -> Result<RpcOk, RpcError> {
        if question.trim().is_empty() {
            return Err(RpcError::new(
                ErrorCode::InvalidArgument,
                "a side question needs text",
            ));
        }
        if question.len() > aside::MAX_QUESTION {
            return Err(RpcError::new(
                ErrorCode::InvalidArgument,
                format!(
                    "a side question is at most {} bytes; this one has {}",
                    aside::MAX_QUESTION,
                    question.len()
                ),
            ));
        }
        let ctx = &self.inner.ctx;
        let thread = self.thread_summary(thread_id).await?;
        let sel = thread.selection.clone();
        let harness = ctx.harness_for(&sel.harness).ok_or_else(|| {
            RpcError::new(
                ErrorCode::Unavailable,
                format!(
                    "{} is not set up on this machine, so it cannot answer side questions",
                    crate::harness::agent_name(&sel.harness)
                ),
            )
        })?;
        let runs = ctx.store.run_natives(thread_id).await.map_err(internal)?;
        // The newest run that has ended natively: a run in progress has no turn to cut after
        // yet, so the aside sees the conversation as of the last finished turn.
        let last = runs
            .iter()
            .rev()
            .find(|r| r.native_turn.is_some() && !r.running)
            .or_else(|| runs.iter().rev().find(|r| r.native_turn.is_some()));
        let native = self.native_cut(&sel, last).await;
        let prompt = aside::prompt(&question);
        let (context, text) = match native {
            Some((session, turn)) => (aside::Context::Fork { session, turn }, prompt),
            None => {
                let before = runs
                    .iter()
                    .find(|r| r.running)
                    .map_or(u64::MAX, |r| r.ordinal);
                let text = self.aside_handoff(thread_id, before, &prompt).await;
                (aside::Context::Fresh, text)
            }
        };
        let account = ctx
            .accounts
            .thread_env(sel.account_id, &sel.harness)
            .await
            .map_err(|e| RpcError::new(ErrorCode::Unavailable, e.to_string()))?;
        let req = aside::AsideRequest {
            account,
            cwd: ctx.thread_cwd(&thread).await,
            model: sel.model.clone(),
            effort: sel.effort,
            context: context.clone(),
            text,
            timeout: aside::ASIDE_TIMEOUT,
        };
        let native = matches!(context, aside::Context::Fork { .. });
        match aside::ask(&*harness, req).await {
            Ok(text) => Ok(RpcOk::Aside { text, native }),
            Err(e) => Err(RpcError::new(ErrorCode::Unavailable, e.to_string())),
        }
    }

    /// The aside prompt behind a portable handoff of the thread's history before `before`.
    async fn aside_handoff(&self, thread_id: ThreadId, before: u64, prompt: &str) -> String {
        use crate::harness::handoff;
        let req = handoff::HandoffRequest {
            coverage: handoff::Coverage {
                thread: thread_id,
                transition: "a side question beside the thread".into(),
            },
            since_ordinal: 0,
            before_ordinal: before,
            token_cap: handoff::DEFAULT_TOKEN_CAP,
            target: handoff::TargetContext::default(),
        };
        match handoff::prepare(&self.inner.ctx.store, &req, prompt, &[]).await {
            Ok(h) if !h.selection.messages.is_empty() || !h.selection.omitted.is_empty() => h.text,
            Ok(_) => prompt.to_owned(),
            Err(e) => {
                tracing::warn!(error = %e, "reading history for a side question failed");
                prompt.to_owned()
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use tandem_proto::{ItemMeta, ItemSnapshot, ItemStatus, RunId};

    use super::*;

    fn item(ordinal: u64, kind: ItemKind) -> StoredItem {
        StoredItem {
            item: ItemSnapshot {
                item_id: ItemId::new(),
                run_id: None,
                ordinal,
                kind,
                status: ItemStatus::Completed,
                author: None,
                meta: ItemMeta::default(),
                text: String::new(),
                text_len: 0,
            },
            body_blob: None,
        }
    }

    fn run(ordinal: u64, running: bool) -> RunNativeRow {
        RunNativeRow {
            run_id: RunId::new(),
            ordinal,
            running,
            native_session: Some("s".into()),
            native_turn: Some(format!("t{ordinal}")),
            turn_log: None,
        }
    }

    /// Two turns: user 0, assistant 1, user 2 (a steer at 3), assistant 4.
    fn timeline() -> (Vec<StoredItem>, Vec<RunNativeRow>) {
        let items = vec![
            item(0, ItemKind::UserMessage),
            item(1, ItemKind::AssistantMessage),
            item(2, ItemKind::UserMessage),
            item(3, ItemKind::UserMessage),
            item(4, ItemKind::AssistantMessage),
        ];
        (items, vec![run(0, false), run(2, false)])
    }

    #[test]
    fn a_reply_keeps_its_whole_turn() {
        let (items, runs) = timeline();
        let at = Some(items[1].item.item_id);
        assert_eq!(cut_for(&items, &runs, at).unwrap().before, 2);
        let at = Some(items[4].item.item_id);
        assert_eq!(cut_for(&items, &runs, at).unwrap().before, u64::MAX);
    }

    #[test]
    fn a_prompt_is_cut_before_and_a_steer_keeps_its_turn() {
        let (items, runs) = timeline();
        let at = Some(items[2].item.item_id);
        assert_eq!(
            cut_for(&items, &runs, at).unwrap(),
            Cut {
                before: 2,
                prompt: at
            }
        );
        let at = Some(items[3].item.item_id);
        assert_eq!(
            cut_for(&items, &runs, at).unwrap(),
            Cut {
                before: u64::MAX,
                prompt: None
            }
        );
    }

    #[test]
    fn a_running_turn_cannot_be_forked_after() {
        let (items, mut runs) = timeline();
        runs[1].running = true;
        let at = Some(items[4].item.item_id);
        let err = cut_for(&items, &runs, at).unwrap_err();
        assert_eq!(err.code, ErrorCode::Conflict);
        // The whole thread forks without it.
        assert_eq!(cut_for(&items, &runs, None).unwrap().before, 2);
        // An unknown item is not found.
        let err = cut_for(&items, &runs, Some(ItemId::new())).unwrap_err();
        assert_eq!(err.code, ErrorCode::NotFound);
    }

    #[test]
    fn fork_titles_fit() {
        assert_eq!(fork_title("Fix login"), "Fix login (fork)");
        assert_eq!(fork_title("Fix login (fork)"), "Fix login (fork)");
        let long = "é".repeat(150);
        let t = fork_title(&long);
        assert!(t.len() <= MAX_TITLE && t.ends_with(" (fork)"), "{t}");
    }
}
