//! Re-attaching a shim-held session after a daemon restart (SPEC §4.4 Startup).
//!
//! The shim keeps the CLI running and buffers its stdout; the daemon persists, per thread, the
//! stdout offset up to which everything the output caused is committed, and re-attaches from
//! there. The offset only advances at *quiet* commits: no item is streaming (so no text lives
//! only in memory) and the driver's event queue is empty (so every event of the lines before
//! the offset has been decided). Between quiet points, the [`Ledger`] records what was already
//! committed from output after the offset: the native keys of items and requests that started,
//! and how many turn completions and notices were seen. Replaying from the offset then runs
//! through a [`ReplayFilter`] built from the ledger, which drops what is already in the store
//! and skips the part of an in-progress item's text its `item_chunks` already hold. That is
//! what lets [`tandem_store::ChunkPolicy`] count on the shim's buffer for a crash.

use std::collections::{HashMap, HashSet};

use serde::{Deserialize, Serialize};
use tandem_proto::{ItemId, RequestId};

use super::ThreadState;
use crate::harness::AdapterEvent;

/// What was committed from shim output after [`Ledger::offset`] (persisted as JSON in
/// `shim_sessions.replay`).
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct Ledger {
    pub offset: u64,
    /// Items that started after `offset`: native key, item id, whether it is finished.
    #[serde(default)]
    pub items: Vec<(String, Option<ItemId>, bool)>,
    /// Requests that opened after `offset`, plus requests still open from before it (their
    /// native keys are needed to answer them after a restart).
    #[serde(default)]
    pub requests: Vec<(String, Option<RequestId>, bool)>,
    #[serde(default)]
    pub turns_completed: u32,
    #[serde(default)]
    pub notices: u32,
}

impl Ledger {
    pub fn new(offset: u64) -> Self {
        Self {
            offset,
            ..Self::default()
        }
    }

    /// Notes an event the actor is about to decide.
    pub fn note(&mut self, ev: &AdapterEvent) -> bool {
        match ev {
            AdapterEvent::ItemStarted { key, .. } => {
                if self.items.iter().any(|(k, ..)| *k == key.0) {
                    return false;
                }
                self.items.push((key.0.clone(), None, false));
            }
            AdapterEvent::RequestOpened { key, .. } => {
                if self.requests.iter().any(|(k, ..)| *k == key.0) {
                    return false;
                }
                self.requests.push((key.0.clone(), None, false));
            }
            AdapterEvent::TurnCompleted { .. } => self.turns_completed += 1,
            AdapterEvent::Notice { .. } | AdapterEvent::Error { .. } => self.notices += 1,
            _ => return false,
        }
        true
    }

    /// After the decision: maps native keys to ids and marks what finished. Returns whether
    /// anything changed.
    pub fn settle(&mut self, state: &ThreadState) -> bool {
        let mut changed = false;
        for (key, id, done) in &mut self.items {
            if *done {
                continue;
            }
            match state
                .live_items
                .iter()
                .find(|i| i.native.as_ref().is_some_and(|n| n.0 == *key))
            {
                Some(item) if id.is_none() => {
                    *id = Some(item.item_id);
                    changed = true;
                }
                Some(_) => {}
                None => {
                    *done = true;
                    changed = true;
                }
            }
        }
        for (key, id, done) in &mut self.requests {
            if *done {
                continue;
            }
            match state.request_keys.iter().find(|(_, k)| k.0 == *key) {
                Some((rid, _)) if id.is_none() => {
                    *id = Some(*rid);
                    changed = true;
                }
                Some(_) => {}
                None => {
                    *done = true;
                    changed = true;
                }
            }
        }
        changed
    }

    /// Moves the offset forward at a quiet point: nothing after it is committed yet, except
    /// requests that are still open.
    pub fn advance(&mut self, offset: u64) -> bool {
        if offset == self.offset
            && self.items.is_empty()
            && self.turns_completed == 0
            && self.notices == 0
            && self.requests.iter().all(|(_, _, done)| !done)
        {
            return false;
        }
        self.offset = offset;
        self.items.clear();
        self.requests.retain(|(_, _, done)| !done);
        self.turns_completed = 0;
        self.notices = 0;
        true
    }

    pub fn to_json(&self) -> serde_json::Value {
        serde_json::to_value(self).unwrap_or_default()
    }

    pub fn from_json(v: &serde_json::Value) -> Self {
        serde_json::from_value(v.clone()).unwrap_or_default()
    }
}

/// Drops replayed output that the store already holds (see the module docs).
#[derive(Debug, Default)]
pub struct ReplayFilter {
    /// Items whose start is committed (live or finished).
    started: HashSet<String>,
    finished: HashSet<String>,
    /// Bytes of each in-progress item's text already in `item_chunks`.
    skip_text: HashMap<String, usize>,
    requests: HashSet<String>,
    turns_completed: u32,
    notices: u32,
    pub dropped: u64,
}

impl ReplayFilter {
    /// `persisted`: committed text length of each in-progress item, by item id.
    pub fn new(ledger: &Ledger, persisted: &HashMap<ItemId, usize>) -> Self {
        let mut f = Self {
            turns_completed: ledger.turns_completed,
            notices: ledger.notices,
            ..Self::default()
        };
        for (key, id, done) in &ledger.items {
            f.started.insert(key.clone());
            if *done {
                f.finished.insert(key.clone());
            } else if let Some(n) = id.and_then(|id| persisted.get(&id)) {
                f.skip_text.insert(key.clone(), *n);
            }
        }
        f.requests = ledger.requests.iter().map(|(k, ..)| k.clone()).collect();
        f
    }

    /// The shim resumed past the persisted offset (its buffer overflowed while no daemon was
    /// attached, and the driver reports the lost bytes): the replay does not start where the
    /// committed text and counts were measured from. Skipping persisted text by byte count would
    /// drop new output, and the counted completions and notices may have been in the lost part,
    /// so only the key-based filters (unique native keys) stay.
    pub fn after_gap(&mut self) {
        self.skip_text.clear();
        self.turns_completed = 0;
        self.notices = 0;
    }

    /// The event to decide, or `None` when the store already has it.
    pub fn apply(&mut self, ev: AdapterEvent) -> Option<AdapterEvent> {
        let keep = match &ev {
            AdapterEvent::ItemStarted { key, .. } => !self.started.contains(&key.0),
            AdapterEvent::ItemUpdated { key, .. } | AdapterEvent::ItemCompleted { key, .. } => {
                !self.finished.contains(&key.0)
            }
            AdapterEvent::TextDelta { key, text } => {
                if self.finished.contains(&key.0) {
                    false
                } else if let Some(n) = self.skip_text.get_mut(&key.0) {
                    if *n == 0 {
                        true
                    } else if text.len() <= *n {
                        *n -= text.len();
                        false
                    } else {
                        let cut = *n;
                        *n = 0;
                        if !text.is_char_boundary(cut) {
                            // Not the same output any more; keep it all rather than garble it.
                            return Some(ev);
                        }
                        self.dropped += 1;
                        return Some(AdapterEvent::TextDelta {
                            key: key.clone(),
                            text: text[cut..].to_owned(),
                        });
                    }
                } else {
                    true
                }
            }
            AdapterEvent::RequestOpened { key, .. } => !self.requests.contains(&key.0),
            AdapterEvent::TurnCompleted { .. } if self.turns_completed > 0 => {
                self.turns_completed -= 1;
                false
            }
            AdapterEvent::Notice { .. } | AdapterEvent::Error { .. } if self.notices > 0 => {
                self.notices -= 1;
                false
            }
            _ => true,
        };
        if keep {
            Some(ev)
        } else {
            self.dropped += 1;
            None
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::harness::{NativeKey, TurnOutcome};
    use tandem_proto::{ItemKind, ItemStatus, NoticeLevel};

    fn k(s: &str) -> NativeKey {
        NativeKey(s.into())
    }

    fn started(key: &str) -> AdapterEvent {
        AdapterEvent::ItemStarted {
            key: k(key),
            kind: ItemKind::AssistantMessage,
            meta: Default::default(),
            parent: None,
            raw: None,
        }
    }

    fn delta(key: &str, t: &str) -> AdapterEvent {
        AdapterEvent::TextDelta {
            key: k(key),
            text: t.into(),
        }
    }

    #[test]
    fn replay_drops_committed_output_and_skips_persisted_text() {
        let live = ItemId::new();
        let ledger = Ledger {
            offset: 10,
            items: vec![
                ("done".into(), None, true),
                ("live".into(), Some(live), false),
            ],
            requests: vec![("req".into(), Some(RequestId::new()), false)],
            turns_completed: 1,
            notices: 1,
        };
        let mut f = ReplayFilter::new(&ledger, &HashMap::from([(live, 5)]));
        let replay = vec![
            started("done"),
            delta("done", "old text"),
            AdapterEvent::ItemCompleted {
                key: k("done"),
                status: ItemStatus::Completed,
                final_text: None,
                raw: None,
            },
            AdapterEvent::TurnCompleted {
                outcome: TurnOutcome::Completed,
            },
            AdapterEvent::Notice {
                level: NoticeLevel::Info,
                message: "n".into(),
            },
            started("live"),
            delta("live", "hel"),
            delta("live", "lo wor"),
            delta("live", "ld"),
            AdapterEvent::RequestOpened {
                key: k("req"),
                kind: tandem_proto::RequestKind::Command,
                title: "t".into(),
                detail: None,
                options: vec![],
                questions: vec![],
                full_access_override: None,
                item: None,
                raw: None,
            },
            started("new"),
            AdapterEvent::TurnCompleted {
                outcome: TurnOutcome::Completed,
            },
        ];
        let out: Vec<AdapterEvent> = replay.into_iter().filter_map(|e| f.apply(e)).collect();
        assert_eq!(
            out,
            vec![
                delta("live", " wor"),
                delta("live", "ld"),
                started("new"),
                AdapterEvent::TurnCompleted {
                    outcome: TurnOutcome::Completed
                },
            ]
        );
    }

    /// The shim's buffer overflowed while no daemon was attached: the replay starts past the
    /// persisted offset, so its text is new and must not be cut by the persisted length.
    #[test]
    fn after_a_replay_gap_new_text_is_kept() {
        let live = ItemId::new();
        let ledger = Ledger {
            offset: 10,
            items: vec![
                ("done".into(), None, true),
                ("live".into(), Some(live), false),
            ],
            requests: vec![],
            turns_completed: 1,
            notices: 1,
        };
        let mut f = ReplayFilter::new(&ledger, &HashMap::from([(live, 5)]));
        f.after_gap();
        let notice = AdapterEvent::Notice {
            level: NoticeLevel::Warning,
            message: "bytes were lost".into(),
        };
        let replay = vec![
            notice.clone(),
            delta("live", "later text"),
            delta("done", "x"),
            started("live"),
            AdapterEvent::TurnCompleted {
                outcome: TurnOutcome::Completed,
            },
        ];
        let out: Vec<AdapterEvent> = replay.into_iter().filter_map(|e| f.apply(e)).collect();
        assert_eq!(
            out,
            vec![
                notice,
                delta("live", "later text"),
                AdapterEvent::TurnCompleted {
                    outcome: TurnOutcome::Completed
                },
            ]
        );
    }

    #[test]
    fn ledger_advances_only_past_finished_work() {
        let mut l = Ledger::new(0);
        assert!(l.note(&started("a")));
        assert!(!l.note(&started("a")));
        l.requests.push(("open".into(), None, false));
        l.requests.push(("gone".into(), None, true));
        assert!(l.advance(42));
        assert_eq!(l.offset, 42);
        assert!(l.items.is_empty());
        assert_eq!(l.requests, vec![("open".to_string(), None, false)]);
        assert!(!l.advance(42), "nothing new");
        let back = Ledger::from_json(&l.to_json());
        assert_eq!(back, l);
    }
}
