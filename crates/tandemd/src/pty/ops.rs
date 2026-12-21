//! Dedup of `pty.*` mutations by `op_id` (SPEC §3: a client re-sends an unanswered mutation
//! with the same op_id after a reconnect, and the daemon must not run it twice).
//!
//! Thread mutations keep their receipts in the store; terminals do not survive the daemon, so
//! their receipts live in memory with the same 24 h window, and a keystroke never costs a
//! store commit.

use std::collections::{HashMap, VecDeque};
use std::time::{Duration, Instant};

use tandem_proto::{OpId, PrincipalId, PtyId, RpcError, RpcOk};

/// The dedup window (as `RECEIPT_TTL` for stored receipts).
pub const TTL: Duration = Duration::from_secs(24 * 60 * 60);
/// Receipts kept at most; the oldest go first.
pub const CAP: usize = 4096;

/// What an op already did.
#[derive(Debug, Clone, PartialEq)]
pub enum Done {
    /// `pty.open` spawned this PTY; a re-send attaches the new connection to it.
    Opened(PtyId),
    /// Any other `pty.*` mutation: its reply.
    Reply(Box<Result<RpcOk, RpcError>>),
}

type Key = (PrincipalId, OpId);

#[derive(Debug, Default)]
pub struct OpCache {
    done: HashMap<Key, (Instant, Done)>,
    order: VecDeque<(Key, Instant)>,
}

impl OpCache {
    pub fn get(&mut self, principal: PrincipalId, op_id: OpId, now: Instant) -> Option<Done> {
        self.prune(now);
        self.done.get(&(principal, op_id)).map(|(_, d)| d.clone())
    }

    pub fn put(&mut self, principal: PrincipalId, op_id: OpId, done: Done, now: Instant) {
        let key = (principal, op_id);
        if self.done.insert(key, (now, done)).is_none() {
            self.order.push_back((key, now));
        }
        self.prune(now);
    }

    pub fn len(&self) -> usize {
        self.done.len()
    }

    pub fn is_empty(&self) -> bool {
        self.done.is_empty()
    }

    fn prune(&mut self, now: Instant) {
        while let Some((key, at)) = self.order.front().copied() {
            if self.order.len() <= CAP && now.duration_since(at) < TTL {
                break;
            }
            self.order.pop_front();
            self.done.remove(&key);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn remembers_per_principal_until_the_window_or_cap() {
        let mut c = OpCache::default();
        let (a, b) = (PrincipalId::new(), PrincipalId::new());
        let op = OpId::new();
        let t0 = Instant::now();
        let pty = PtyId::new();
        c.put(a, op, Done::Opened(pty), t0);
        assert_eq!(c.get(a, op, t0), Some(Done::Opened(pty)));
        assert_eq!(c.get(b, op, t0), None, "op ids are per principal");
        assert_eq!(c.get(a, op, t0 + TTL), None, "expired");
        assert!(c.is_empty());

        for _ in 0..CAP + 10 {
            c.put(
                a,
                OpId::new(),
                Done::Reply(Box::new(Ok(RpcOk::Ack { seq: None }))),
                t0,
            );
        }
        assert_eq!(c.len(), CAP);
    }
}
