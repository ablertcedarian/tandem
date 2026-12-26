//! Hub and per-subscriber outboxes (SPEC §4.3). The actor never blocks on a subscriber: it
//! pushes into each subscriber's [`Outbox`] under a short lock and wakes the connection. Under
//! pressure the outbox merges consecutive deltas for the same item and collapses superseded
//! status frames; past its caps it drops the backlog and the subscriber gets `RESYNC{from_seq}`.
//! There is no `tokio::sync::broadcast`: a broadcast ring makes the slowest receiver either lag
//! everyone's memory or lose frames silently, while an outbox per subscriber lets a slow phone
//! fall back to a resync without the actor or other subscribers noticing.

use std::collections::{HashSet, VecDeque};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use bytes::Bytes;
use tandem_proto::{
    ItemId, Principal, Seq, ServerMsg, ShellChange, ThreadId, ThreadStatus, ThreadSummary, codec,
};
use tokio::sync::{Notify, watch};

pub const OUTBOX_MAX_FRAMES: usize = 2_000;
pub const OUTBOX_MAX_BYTES: usize = 8 * 1024 * 1024;
/// Envelope overhead charged per queued delta on top of its text, so a flood of tiny deltas
/// still reaches the byte cap in proportion to what it will cost on the wire.
const DELTA_OVERHEAD: usize = 96;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Pushed {
    Queued,
    /// Folded into an earlier queued frame.
    Merged,
    /// Backlog dropped; only a RESYNC is queued now.
    Resync,
    /// The outbox is waiting for its subscriber to resubscribe (or re-snapshot) and ignores
    /// everything until then.
    Dropped,
}

/// Frames that supersede earlier frames with the same key.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Collapse {
    Presence,
    ShellThread(ThreadId),
}

#[derive(Debug)]
enum Queued {
    /// Encoded once by the publisher and shared by every subscriber.
    Encoded {
        bytes: Bytes,
        seq: Option<Seq>,
        collapse: Option<Collapse>,
    },
    /// Kept unencoded so that consecutive deltas can merge while they wait.
    Delta {
        item_id: ItemId,
        offset: u64,
        text: String,
    },
}

impl Queued {
    fn size(&self) -> usize {
        match self {
            Self::Encoded { bytes, .. } => bytes.len(),
            Self::Delta { text, .. } => text.len() + DELTA_OVERHEAD,
        }
    }
}

/// What a backlog overflow turns into.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OutboxKind {
    /// RESYNC from the last seq the subscriber received.
    Thread(ThreadId),
    /// The sidebar stream: the connection re-sends a shell snapshot.
    Shell,
}

/// Daemon-wide counters (SPEC §4.3 "metrics count merges and resyncs").
#[derive(Debug, Default)]
pub struct HubMetrics {
    pub merges: AtomicU64,
    pub resyncs: AtomicU64,
    pub collapses: AtomicU64,
}

/// Queue between one publisher (thread actor or shell hub) and one subscriber.
#[derive(Debug)]
pub struct Outbox {
    kind: OutboxKind,
    frames: VecDeque<Queued>,
    bytes: usize,
    /// Last durable seq the subscriber has been handed; a RESYNC restarts from here.
    delivered: Seq,
    /// Set by an overflow; cleared only by replacing the outbox (resubscribe) or, for the shell,
    /// by [`Outbox::take_stale`].
    overflowed: bool,
    metrics: Arc<HubMetrics>,
}

impl Outbox {
    pub fn new(kind: OutboxKind, delivered: Seq, metrics: Arc<HubMetrics>) -> Self {
        Self {
            kind,
            frames: VecDeque::new(),
            bytes: 0,
            delivered,
            overflowed: false,
            metrics,
        }
    }

    fn admit(&mut self, size: usize) -> Option<Pushed> {
        if self.overflowed {
            return Some(Pushed::Dropped);
        }
        if self.frames.len() < OUTBOX_MAX_FRAMES && self.bytes + size <= OUTBOX_MAX_BYTES {
            return None;
        }
        self.resync();
        Some(Pushed::Resync)
    }

    /// Drops the backlog and queues only a RESYNC from the last seq handed out (a shell outbox
    /// just turns stale). Everything after is ignored until the subscriber starts over.
    pub fn resync(&mut self) {
        if self.overflowed {
            return;
        }
        self.frames.clear();
        self.bytes = 0;
        self.overflowed = true;
        self.metrics.resyncs.fetch_add(1, Ordering::Relaxed);
        if let OutboxKind::Thread(thread_id) = self.kind {
            let resync = ServerMsg::Resync {
                thread_id,
                from_seq: self.delivered,
            };
            let bytes = encode(&resync);
            self.bytes = bytes.len();
            self.frames.push_back(Queued::Encoded {
                bytes,
                seq: None,
                collapse: None,
            });
        }
    }

    /// Queues an encoded frame. `seq` marks durable events (for RESYNC bookkeeping); frames
    /// with a `collapse` key replace an older queued frame with the same key.
    pub fn push_encoded(
        &mut self,
        bytes: Bytes,
        seq: Option<Seq>,
        collapse: Option<Collapse>,
    ) -> Pushed {
        if let Some(p) = self.admit(bytes.len()) {
            return p;
        }
        let mut pushed = Pushed::Queued;
        if let Some(key) = collapse
            && let Some(pos) = self
                .frames
                .iter()
                .position(|f| matches!(f, Queued::Encoded { collapse: Some(k), .. } if *k == key))
        {
            // Removed rather than overwritten in place: a superseding frame must not jump
            // ahead of frames queued after the one it replaces (shell gseqs must stay ordered).
            if let Some(old) = self.frames.remove(pos) {
                self.bytes -= old.size();
            }
            self.metrics.collapses.fetch_add(1, Ordering::Relaxed);
            pushed = Pushed::Merged;
        }
        self.bytes += bytes.len();
        self.frames.push_back(Queued::Encoded {
            bytes,
            seq,
            collapse,
        });
        pushed
    }

    /// Puts `bytes` ahead of everything queued (a shell snapshot goes before the changes that
    /// queued while it was being read). Not subject to the caps: it replaces what it precedes.
    pub fn push_front(&mut self, bytes: Bytes) {
        self.bytes += bytes.len();
        self.frames.push_front(Queued::Encoded {
            bytes,
            seq: None,
            collapse: None,
        });
    }

    /// Queues live text. Merges into the previous frame when that is a still-queued delta of
    /// the same item ending exactly at `offset`, which is precisely the "under pressure" case:
    /// the subscriber has not taken the earlier delta yet.
    pub fn push_delta(&mut self, item_id: ItemId, offset: u64, text: &str) -> Pushed {
        if let Some(p) = self.admit(text.len() + DELTA_OVERHEAD) {
            return p;
        }
        if let Some(Queued::Delta {
            item_id: last,
            offset: last_offset,
            text: last_text,
        }) = self.frames.back_mut()
            && *last == item_id
            && *last_offset + last_text.len() as u64 == offset
        {
            last_text.push_str(text);
            self.bytes += text.len();
            self.metrics.merges.fetch_add(1, Ordering::Relaxed);
            return Pushed::Merged;
        }
        self.bytes += text.len() + DELTA_OVERHEAD;
        self.frames.push_back(Queued::Delta {
            item_id,
            offset,
            text: text.to_owned(),
        });
        Pushed::Queued
    }

    /// Next encoded L3 payload for the wire.
    pub fn pop(&mut self) -> Option<Bytes> {
        let frame = self.frames.pop_front()?;
        self.bytes -= frame.size();
        Some(match frame {
            Queued::Encoded { bytes, seq, .. } => {
                if let Some(seq) = seq {
                    self.delivered = seq;
                }
                bytes
            }
            Queued::Delta {
                item_id,
                offset,
                text,
            } => {
                let OutboxKind::Thread(thread_id) = self.kind else {
                    unreachable!("deltas are only pushed to thread outboxes")
                };
                encode(&ServerMsg::Delta {
                    thread_id,
                    item_id,
                    offset,
                    text,
                })
            }
        })
    }

    /// For the shell outbox: whether it overflowed since the last call (the connection then
    /// re-sends a snapshot). Resets the overflow so the outbox accepts frames again.
    pub fn take_stale(&mut self) -> bool {
        std::mem::take(&mut self.overflowed)
    }

    pub fn delivered(&self) -> Seq {
        self.delivered
    }

    pub fn len(&self) -> usize {
        self.frames.len()
    }

    pub fn is_empty(&self) -> bool {
        self.frames.is_empty()
    }

    pub fn queued_bytes(&self) -> usize {
        self.bytes
    }
}

/// Encodes an L3 message. Every `ServerMsg` is plain data, so this cannot fail.
pub fn encode(msg: &ServerMsg) -> Bytes {
    codec::encode(msg)
        .expect("ServerMsg always serializes")
        .into()
}

pub type SharedOutbox = Arc<Mutex<Outbox>>;

pub fn lock(outbox: &Mutex<Outbox>) -> MutexGuard<'_, Outbox> {
    outbox.lock().unwrap_or_else(PoisonError::into_inner)
}

/// A publisher's handle on one subscriber: its outbox plus the waker of the connection that
/// drains it. The connection holds the other reference to the outbox; once it lets go (it
/// closed or resubscribed) [`Sink::is_orphaned`] tells the publisher to forget the sink.
#[derive(Debug, Clone)]
pub struct Sink {
    pub conn_id: u64,
    pub principal: Principal,
    pub outbox: SharedOutbox,
    pub wake: Arc<Notify>,
}

impl Sink {
    pub fn push_encoded(&self, bytes: Bytes, seq: Option<Seq>, collapse: Option<Collapse>) {
        lock(&self.outbox).push_encoded(bytes, seq, collapse);
        self.wake.notify_one();
    }

    pub fn push_delta(&self, item_id: ItemId, offset: u64, text: &str) {
        lock(&self.outbox).push_delta(item_id, offset, text);
        self.wake.notify_one();
    }

    /// Tells the subscriber to start over (its publisher is going away).
    pub fn resync(&self) {
        lock(&self.outbox).resync();
        self.wake.notify_one();
    }

    pub fn is_orphaned(&self) -> bool {
        Arc::strong_count(&self.outbox) == 1
    }
}

/// The sidebar stream (`shell.subscribe`). Its gseq is assigned here, at publish time, so every
/// subscriber sees strictly increasing gseqs even though actors commit and publish
/// concurrently; clients drop changes at or below the gseq they have.
/// Whether a non-owner principal may see a thread (set by the trust track).
pub type Visibility = Arc<dyn Fn(tandem_proto::PrincipalId, ThreadId) -> bool + Send + Sync>;

#[derive(Default)]
pub struct ShellHub {
    inner: Mutex<ShellInner>,
    // ---- M5 trust
    /// Non-owner sinks get only threads this says they may see; unset, they get nothing.
    visibility: Mutex<Option<Visibility>>,
    /// How many threads have a turn in flight (running or waiting on the user), for the power
    /// assertion (SPEC §11.2) and anything else that cares whether agents are working.
    busy_count: watch::Sender<usize>,
    // ---- M5 integration (relay push)
    /// Called with every thread status the hub publishes (push triggers watch transitions).
    status_observers: Mutex<Vec<StatusObserver>>,
}

/// Sees `(thread, status)` for every published `ThreadUpsert`, in publish order per thread.
/// Must not block (it runs on the publishing actor).
pub type StatusObserver = Arc<dyn Fn(ThreadId, ThreadStatus) + Send + Sync>;

#[derive(Debug, Default)]
struct ShellInner {
    gseq: u64,
    sinks: Vec<Sink>,
    busy: HashSet<ThreadId>,
}

/// A thread whose turn is in flight.
pub fn is_busy(status: ThreadStatus) -> bool {
    matches!(
        status,
        ThreadStatus::Running | ThreadStatus::WaitingForApproval | ThreadStatus::WaitingForInput
    )
}

impl std::fmt::Debug for ShellHub {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ShellHub").finish_non_exhaustive()
    }
}

impl ShellHub {
    /// Installs the trust track's thread visibility for non-owner sinks.
    pub fn set_visibility(&self, v: Visibility) {
        *self
            .visibility
            .lock()
            .unwrap_or_else(PoisonError::into_inner) = Some(v);
    }

    /// Registers `sink` and returns the gseq its snapshot must carry. Call before reading the
    /// thread list: every change published up to the returned gseq was committed before the
    /// read starts (actors publish after commit), so the snapshot includes it, and every later
    /// change is queued behind the snapshot.
    pub fn register(&self, sink: Sink) -> u64 {
        let mut inner = self.inner.lock().unwrap_or_else(PoisonError::into_inner);
        inner.sinks.retain(|s| s.conn_id != sink.conn_id);
        inner.sinks.push(sink);
        inner.gseq
    }

    pub fn unregister(&self, conn_id: u64) {
        let mut inner = self.inner.lock().unwrap_or_else(PoisonError::into_inner);
        inner.sinks.retain(|s| s.conn_id != conn_id);
    }

    /// Adds a thread status observer (see [`StatusObserver`]).
    pub fn observe_status(&self, f: StatusObserver) {
        self.status_observers
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push(f);
    }

    /// Watches the number of threads with a turn in flight.
    pub fn busy(&self) -> watch::Receiver<usize> {
        self.busy_count.subscribe()
    }

    pub fn publish(&self, change: ShellChange) {
        if let ShellChange::ThreadUpsert { thread } = &change {
            let observers = self
                .status_observers
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .clone();
            for f in observers {
                f(thread.thread_id, thread.status);
            }
        }
        let mut inner = self.inner.lock().unwrap_or_else(PoisonError::into_inner);
        let changed = match &change {
            ShellChange::ThreadUpsert { thread } if is_busy(thread.status) => {
                inner.busy.insert(thread.thread_id)
            }
            ShellChange::ThreadUpsert { thread } => inner.busy.remove(&thread.thread_id),
            ShellChange::ThreadRemoved { thread_id } => inner.busy.remove(thread_id),
            _ => false,
        };
        if changed {
            let n = inner.busy.len();
            self.busy_count
                .send_if_modified(|v| std::mem::replace(v, n) != n);
        }
        inner.sinks.retain(|s| !s.is_orphaned());
        if inner.sinks.is_empty() {
            inner.gseq += 1;
            return;
        }
        inner.gseq += 1;
        let gseq = inner.gseq;
        let collapse = match &change {
            ShellChange::ThreadUpsert { thread } => Some(Collapse::ShellThread(thread.thread_id)),
            _ => None,
        };
        let mut shared: Option<Bytes> = None;
        let mut projected: Vec<(tandem_proto::PrincipalId, Option<Bytes>)> = Vec::new();
        for sink in &inner.sinks {
            if sink.principal.is_owner() {
                let bytes = shared.get_or_insert_with(|| {
                    encode(&ServerMsg::Shell {
                        gseq,
                        change: change.clone(),
                    })
                });
                sink.push_encoded(bytes.clone(), None, collapse);
                continue;
            }
            // M5 hook 2: per principal, encoded once per principal per change.
            let pid = sink.principal.id;
            let bytes = match projected.iter().find(|(p, _)| *p == pid) {
                Some((_, b)) => b.clone(),
                None => {
                    let vis = self
                        .visibility
                        .lock()
                        .unwrap_or_else(PoisonError::into_inner)
                        .clone();
                    let b = vis.and_then(|vis| {
                        crate::projection::project_shell(&sink.principal, &change, &|t| vis(pid, t))
                            .map(|c| encode(&ServerMsg::Shell { gseq, change: c }))
                    });
                    projected.push((pid, b.clone()));
                    b
                }
            };
            if let Some(b) = bytes {
                sink.push_encoded(b, None, collapse);
            }
        }
    }

    pub fn upsert(&self, thread: ThreadSummary) {
        self.publish(ShellChange::ThreadUpsert { thread });
    }

    pub fn subscribers(&self) -> usize {
        self.inner
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .sinks
            .len()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tandem_proto::{PrincipalId, PrincipalKind, codec};

    fn outbox(t: ThreadId, delivered: u64) -> Outbox {
        Outbox::new(OutboxKind::Thread(t), Seq(delivered), Arc::default())
    }

    fn event_bytes(t: ThreadId, seq: u64) -> Bytes {
        encode(&ServerMsg::Resync {
            thread_id: t,
            from_seq: Seq(seq),
        })
    }

    fn decode(b: Bytes) -> ServerMsg {
        codec::decode(&b).unwrap()
    }

    #[test]
    fn overflow_turns_the_backlog_into_one_resync_from_the_delivered_seq() {
        let t = ThreadId::new();
        let mut ob = outbox(t, 7);
        ob.push_encoded(event_bytes(t, 8), Some(Seq(8)), None);
        assert_eq!(decode(ob.pop().unwrap()), decode(event_bytes(t, 8)));
        assert_eq!(ob.delivered(), Seq(8));
        // Queued but never delivered: the resync must restart after 8, not after 2008.
        for i in 0..OUTBOX_MAX_FRAMES as u64 {
            assert_eq!(
                ob.push_encoded(event_bytes(t, 9 + i), Some(Seq(9 + i)), None),
                Pushed::Queued
            );
        }
        assert_eq!(
            ob.push_encoded(event_bytes(t, 5000), Some(Seq(5000)), None),
            Pushed::Resync
        );
        assert_eq!(ob.len(), 1);
        assert_eq!(
            ob.push_delta(ItemId::new(), 0, "late"),
            Pushed::Dropped,
            "nothing is queued after a resync until the subscriber resubscribes"
        );
        assert_eq!(
            decode(ob.pop().unwrap()),
            ServerMsg::Resync {
                thread_id: t,
                from_seq: Seq(8)
            }
        );
        assert!(ob.is_empty());
        assert_eq!(ob.queued_bytes(), 0);
    }

    #[test]
    fn byte_cap_applies() {
        let t = ThreadId::new();
        let mut ob = outbox(t, 0);
        let big = Bytes::from(vec![b'x'; OUTBOX_MAX_BYTES]);
        assert_eq!(ob.push_encoded(big, None, None), Pushed::Queued);
        assert_eq!(ob.push_delta(ItemId::new(), 0, "y"), Pushed::Resync);
    }

    #[test]
    fn contiguous_deltas_merge_while_queued_and_split_after_pop() {
        let t = ThreadId::new();
        let item = ItemId::new();
        let other = ItemId::new();
        let mut ob = outbox(t, 0);
        assert_eq!(ob.push_delta(item, 0, "hel"), Pushed::Queued);
        assert_eq!(ob.push_delta(item, 3, "lo"), Pushed::Merged);
        // Not contiguous: a gap must stay visible so the client repairs it.
        assert_eq!(ob.push_delta(item, 9, "!"), Pushed::Queued);
        assert_eq!(ob.push_delta(other, 0, "a"), Pushed::Queued);
        assert_eq!(ob.len(), 3);
        assert_eq!(
            decode(ob.pop().unwrap()),
            ServerMsg::Delta {
                thread_id: t,
                item_id: item,
                offset: 0,
                text: "hello".into()
            }
        );
        // The merged frame left; a new delta queues on its own.
        ob.pop();
        ob.pop();
        assert_eq!(ob.push_delta(item, 10, "?"), Pushed::Queued);
        assert_eq!(ob.queued_bytes(), 1 + DELTA_OVERHEAD);
    }

    #[test]
    fn status_frames_collapse_to_the_latest_and_move_to_the_back() {
        let t = ThreadId::new();
        let mut ob = outbox(t, 0);
        let a = Bytes::from_static(b"a");
        let b = Bytes::from_static(b"bb");
        let c = Bytes::from_static(b"ccc");
        ob.push_encoded(a, None, Some(Collapse::Presence));
        ob.push_encoded(b.clone(), None, None);
        assert_eq!(
            ob.push_encoded(c.clone(), None, Some(Collapse::Presence)),
            Pushed::Merged
        );
        assert_eq!(ob.len(), 2);
        assert_eq!(ob.queued_bytes(), 5);
        assert_eq!(ob.pop().unwrap(), b);
        assert_eq!(ob.pop().unwrap(), c);
    }

    #[test]
    fn shell_overflow_marks_stale_without_queueing() {
        let mut ob = Outbox::new(OutboxKind::Shell, Seq(0), Arc::default());
        for _ in 0..OUTBOX_MAX_FRAMES {
            ob.push_encoded(Bytes::from_static(b"s"), None, None);
        }
        assert_eq!(
            ob.push_encoded(Bytes::from_static(b"s"), None, None),
            Pushed::Resync
        );
        assert!(ob.is_empty());
        assert!(ob.take_stale());
        assert!(!ob.take_stale());
        assert_eq!(
            ob.push_encoded(Bytes::from_static(b"s"), None, None),
            Pushed::Queued
        );
    }

    #[test]
    fn shell_gseq_is_monotonic_and_sinks_are_pruned() {
        let hub = ShellHub::default();
        let principal = Principal {
            id: PrincipalId::new(),
            kind: PrincipalKind::Owner,
            name: "o".into(),
        };
        let metrics = Arc::new(HubMetrics::default());
        let outbox = Arc::new(Mutex::new(Outbox::new(
            OutboxKind::Shell,
            Seq(0),
            metrics.clone(),
        )));
        let sink = Sink {
            conn_id: 1,
            principal,
            outbox: outbox.clone(),
            wake: Arc::default(),
        };
        hub.publish(ShellChange::ThreadRemoved {
            thread_id: ThreadId::new(),
        });
        assert_eq!(hub.register(sink.clone()), 1);
        let removed = ThreadId::new();
        hub.publish(ShellChange::ThreadRemoved { thread_id: removed });
        match decode(lock(&outbox).pop().unwrap()) {
            ServerMsg::Shell { gseq, change } => {
                assert_eq!(gseq, 2);
                assert_eq!(change, ShellChange::ThreadRemoved { thread_id: removed });
            }
            other => panic!("{other:?}"),
        }
        drop(sink);
        drop(outbox);
        hub.publish(ShellChange::ThreadRemoved { thread_id: removed });
        assert_eq!(hub.subscribers(), 0);
    }

    #[test]
    fn busy_count_follows_thread_status() {
        use tandem_proto::{HarnessKind, HarnessRef, InteractionMode, RuntimeMode, Selection};
        let hub = ShellHub::default();
        let busy = hub.busy();
        let summary = |id: ThreadId, status: ThreadStatus| ThreadSummary {
            thread_id: id,
            project_id: None,
            title: "t".into(),
            status,
            selection: Selection {
                harness: HarnessRef {
                    kind: HarnessKind::Claude,
                    agent: None,
                },
                account_id: None,
                model: None,
                effort: None,
                mode: RuntimeMode::ApprovalRequired,
                interaction: InteractionMode::Default,
            },
            head_seq: Seq(1),
            created_ms: 0,
            updated_ms: 0,
            pinned_ms: None,
            archived_ms: None,
            worktree: None,
            parent_thread_id: None,
            tainted: false,
            watchers: 0,
            taint_cap: None,
            recap: None,
        };
        let (a, b) = (ThreadId::new(), ThreadId::new());
        hub.upsert(summary(a, ThreadStatus::Running));
        hub.upsert(summary(b, ThreadStatus::WaitingForApproval));
        hub.upsert(summary(a, ThreadStatus::Running));
        assert_eq!(*busy.borrow(), 2);
        hub.upsert(summary(a, ThreadStatus::Idle));
        assert_eq!(*busy.borrow(), 1);
        hub.publish(ShellChange::ThreadRemoved { thread_id: b });
        assert_eq!(*busy.borrow(), 0);
        hub.upsert(summary(a, ThreadStatus::Interrupted));
        assert_eq!(*busy.borrow(), 0);
    }
}
