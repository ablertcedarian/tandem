//! Presence (SPEC §10.4): who is viewing or typing in a session. Ephemeral: clients send
//! `presence.update` at least every 10 s; an entry not refreshed for
//! [`EXPIRY_MS`] disappears. Every change sends the full (small) peer list to the session's
//! subscribers as `ServerMsg::Presence`.

use std::collections::HashMap;

use parking_lot::Mutex;
use tandem_proto::{PresencePeer, PrincipalId, ThreadId};

pub const EXPIRY_MS: u64 = 30_000;

/// A session's peers and when each last refreshed.
type Peers = HashMap<PrincipalId, (PresencePeer, u64)>;

#[derive(Debug, Default)]
pub struct Presence {
    threads: Mutex<HashMap<ThreadId, Peers>>,
    pub(crate) ticker: std::sync::atomic::AtomicBool,
}

fn list(m: &HashMap<PrincipalId, (PresencePeer, u64)>) -> Vec<PresencePeer> {
    let mut v: Vec<_> = m.values().map(|(p, _)| p.clone()).collect();
    v.sort_by_key(|p| p.principal_id);
    v
}

impl Presence {
    /// Records `peer` on `thread` at `now`; returns the thread's peer list.
    pub fn update(&self, thread: ThreadId, peer: PresencePeer, now: u64) -> Vec<PresencePeer> {
        let mut t = self.threads.lock();
        let m = t.entry(thread).or_default();
        m.insert(peer.principal_id, (peer, now));
        list(m)
    }

    /// Drops entries older than [`EXPIRY_MS`]; returns the threads whose list changed.
    pub fn prune(&self, now: u64) -> Vec<(ThreadId, Vec<PresencePeer>)> {
        let mut t = self.threads.lock();
        let mut changed = Vec::new();
        t.retain(|thread, m| {
            let before = m.len();
            m.retain(|_, (_, at)| *at + EXPIRY_MS > now);
            if m.len() != before {
                changed.push((*thread, list(m)));
            }
            !m.is_empty()
        });
        changed
    }

    /// Removes `principal` everywhere (left the session, connection revoked).
    pub fn remove(&self, principal: PrincipalId) -> Vec<(ThreadId, Vec<PresencePeer>)> {
        let mut t = self.threads.lock();
        let mut changed = Vec::new();
        for (thread, m) in t.iter_mut() {
            if m.remove(&principal).is_some() {
                changed.push((*thread, list(m)));
            }
        }
        t.retain(|_, m| !m.is_empty());
        changed
    }

    pub fn is_empty(&self) -> bool {
        self.threads.lock().is_empty()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tandem_proto::ClientKind;

    #[test]
    fn entries_expire_and_lists_are_full() {
        let p = Presence::default();
        let t = ThreadId::new();
        let peer = |name: &str| PresencePeer {
            principal_id: PrincipalId::new(),
            name: name.into(),
            client: ClientKind::Web,
            viewing_item: None,
            typing: false,
            idle_since_ms: None,
        };
        let a = peer("a");
        assert_eq!(p.update(t, a.clone(), 0).len(), 1);
        assert_eq!(p.update(t, peer("b"), 20_000).len(), 2);
        assert!(p.prune(25_000).is_empty());
        let changed = p.prune(31_000);
        assert_eq!(changed.len(), 1);
        assert_eq!(changed[0].1.len(), 1, "a expired, b stays");
        assert_eq!(p.remove(changed[0].1[0].principal_id).len(), 1);
        assert!(p.is_empty());
        assert!(p.remove(a.principal_id).is_empty());
    }
}
