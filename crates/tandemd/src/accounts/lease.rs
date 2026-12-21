//! Single-writer leases on native session ids (SPEC §6, R2 C.5.3). With `projects/` shared
//! between shadow homes, Claude's own guard against two processes resuming one session (its
//! private `sessions/` registry) is blind across accounts, so tandemd allows one live process
//! per session id, across every account. A lease is held by one session of one thread and
//! released when that process is gone (not merely asked to close).

use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use tandem_proto::ThreadId;
use tokio::sync::Notify;

#[derive(Debug, Default)]
pub struct Leases {
    held: Mutex<HashMap<String, (u64, ThreadId)>>,
    released: Notify,
    next: AtomicU64,
}

/// Releases its lease on drop.
#[derive(Debug)]
pub struct LeaseGuard {
    leases: Arc<Leases>,
    key: String,
    id: u64,
}

impl LeaseGuard {
    pub fn key(&self) -> &str {
        &self.key
    }
}

impl Drop for LeaseGuard {
    fn drop(&mut self) {
        let mut held = self
            .leases
            .held
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        if held.get(&self.key).is_some_and(|(id, _)| *id == self.id) {
            held.remove(&self.key);
        }
        drop(held);
        self.leases.released.notify_waiters();
    }
}

impl Leases {
    /// Takes the lease on `key` for `thread_id`, or names the thread holding it.
    pub fn try_acquire(
        self: &Arc<Self>,
        key: &str,
        thread_id: ThreadId,
    ) -> Result<LeaseGuard, ThreadId> {
        let mut held = self.held.lock().unwrap_or_else(PoisonError::into_inner);
        if let Some((_, holder)) = held.get(key) {
            return Err(*holder);
        }
        let id = self.next.fetch_add(1, Ordering::Relaxed);
        held.insert(key.to_owned(), (id, thread_id));
        Ok(LeaseGuard {
            leases: self.clone(),
            key: key.to_owned(),
            id,
        })
    }

    /// Like [`Self::try_acquire`], waiting up to `timeout` for the holder to let go (a session
    /// of the same thread that is still closing, typically).
    pub async fn acquire(
        self: &Arc<Self>,
        key: &str,
        thread_id: ThreadId,
        timeout: Duration,
    ) -> Result<LeaseGuard, ThreadId> {
        let deadline = tokio::time::Instant::now() + timeout;
        loop {
            let released = self.released.notified();
            tokio::pin!(released);
            released.as_mut().enable();
            match self.try_acquire(key, thread_id) {
                Ok(g) => return Ok(g),
                Err(holder) => {
                    if tokio::time::timeout_at(deadline, released).await.is_err() {
                        return Err(holder);
                    }
                }
            }
        }
    }

    pub fn holder(&self, key: &str) -> Option<ThreadId> {
        self.held
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .get(key)
            .map(|(_, t)| *t)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn one_holder_per_session_and_release_on_drop() {
        let leases = Arc::new(Leases::default());
        let (a, b) = (ThreadId::new(), ThreadId::new());
        let g = leases.try_acquire("claude:s1", a).unwrap();
        assert_eq!(leases.try_acquire("claude:s1", b).unwrap_err(), a);
        // Same thread, second process: also refused (one live process per session id).
        assert_eq!(leases.try_acquire("claude:s1", a).unwrap_err(), a);
        let other = leases.try_acquire("claude:s2", b).unwrap();
        assert_eq!(other.key(), "claude:s2");
        drop(g);
        assert_eq!(leases.holder("claude:s1"), None);
        assert!(leases.try_acquire("claude:s1", b).is_ok());
    }

    #[tokio::test]
    async fn acquire_waits_for_release_or_times_out() {
        let leases = Arc::new(Leases::default());
        let (a, b) = (ThreadId::new(), ThreadId::new());
        let g = leases.try_acquire("k", a).unwrap();
        assert_eq!(
            leases
                .acquire("k", b, Duration::from_millis(20))
                .await
                .unwrap_err(),
            a
        );
        let waiter = {
            let leases = leases.clone();
            tokio::spawn(async move { leases.acquire("k", b, Duration::from_secs(5)).await })
        };
        tokio::time::sleep(Duration::from_millis(20)).await;
        drop(g);
        let got = waiter.await.unwrap().unwrap();
        assert_eq!(leases.holder(got.key()), Some(b));
    }
}
