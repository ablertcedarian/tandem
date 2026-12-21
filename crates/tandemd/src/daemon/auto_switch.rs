//! `accounts.auto_switch`: use subscriptions up one at a time. When a run ends at a usage limit
//! the thread continues on the next account of its harness that can still run (the same path as
//! the banner's "Continue on account B": select the account, then a turn that carries a portable
//! handoff of the history). A thread still selected on a limited account switches before the
//! next prompt goes out, so the prompt does not fail first. Order: [`crate::accounts::rotation`].

use std::sync::Weak;

use tandem_proto::{AccountId, OpId, Rpc, ThreadId, UsageLimitAction};
use tandem_store::SnapshotWindow;

use super::{Daemon, Inner, daemon_bool};
use crate::accounts::effective_account;

pub(super) const KEY: &str = "accounts.auto_switch";

/// Listens for usage limits the accounts service reports and switches those threads.
pub(super) fn start(inner: &std::sync::Arc<Inner>) {
    let Ok(rt) = tokio::runtime::Handle::try_current() else {
        return;
    };
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<(ThreadId, AccountId)>();
    inner.ctx.accounts.on_limit(tx);
    let weak: Weak<Inner> = std::sync::Arc::downgrade(inner);
    rt.spawn(async move {
        while let Some((thread_id, limited)) = rx.recv().await {
            let Some(inner) = weak.upgrade() else { return };
            let d = Daemon { inner };
            // After the actor has settled the run: the turn below must not race its end.
            let d2 = d.clone();
            tokio::spawn(async move {
                tokio::time::sleep(std::time::Duration::from_millis(300)).await;
                d2.switch_after_limit(thread_id, limited).await;
            });
        }
    });
}

impl Daemon {
    async fn auto_switch_on(&self) -> bool {
        daemon_bool(&self.inner.ctx.store, KEY).await
    }

    /// The thread's harness and effective account, if the thread exists.
    async fn thread_account(
        &self,
        thread_id: ThreadId,
    ) -> Option<(tandem_proto::HarnessRef, AccountId)> {
        let snap = self
            .inner
            .ctx
            .store
            .snapshot(
                thread_id,
                SnapshotWindow {
                    max_items: 1,
                    max_bytes: 0,
                },
            )
            .await
            .ok()??;
        let sel = snap.thread.selection;
        let current = effective_account(sel.account_id, &sel.harness);
        Some((sel.harness, current))
    }

    async fn switch_after_limit(&self, thread_id: ThreadId, limited: AccountId) {
        if !self.auto_switch_on().await {
            return;
        }
        let Some((harness, current)) = self.thread_account(thread_id).await else {
            return;
        };
        if current != limited {
            return; // switched meanwhile (by hand, or by another path)
        }
        let Some(next) = self
            .inner
            .ctx
            .accounts
            .next_account(&harness, current)
            .await
        else {
            tracing::info!(%thread_id, "usage limit: no other account to continue on");
            return;
        };
        tracing::info!(%thread_id, from = %current, to = %next, "usage limit: continuing on the next account");
        if let Err(e) = self
            .usage_limit_action(
                self.inner.config.owner.clone(),
                Some(OpId::new()),
                thread_id,
                UsageLimitAction::ContinueOnAccount { account_id: next },
            )
            .await
        {
            tracing::warn!(%thread_id, error = %e.message, "auto-switch failed");
        }
    }

    /// Before an owner's prompt: a thread still on a limited account moves to the next one, so
    /// the prompt runs there (the switch makes its first turn carry the handoff).
    pub(super) async fn switch_before_send(&self, thread_id: ThreadId) {
        let accounts = &self.inner.ctx.accounts;
        if !accounts.any_limited() || !self.auto_switch_on().await {
            return;
        }
        let Some((harness, current)) = self.thread_account(thread_id).await else {
            return;
        };
        if accounts.account_limited(current).is_none() {
            return;
        }
        let Some(next) = accounts.next_account(&harness, current).await else {
            return;
        };
        accounts.cancel_resume(thread_id);
        if let Err(e) = self
            .actor_call(
                self.inner.config.owner.clone(),
                Some(OpId::new()),
                thread_id,
                Rpc::SelectAccount {
                    thread_id,
                    account_id: next,
                },
            )
            .await
        {
            tracing::warn!(%thread_id, error = %e.message, "auto-switch before send failed");
        } else {
            tracing::info!(%thread_id, from = %current, to = %next, "account limited: switched before sending");
        }
    }
}
