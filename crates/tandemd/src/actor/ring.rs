//! The live ring: recently published durable frames, kept so a subscriber resuming from a recent
//! seq (a phone waking up, a reconnect storm) is served from memory instead of the store. It is
//! byte-capped, larger while a run streams (SPEC §4.1: ≤ 256 KB idle, ≤ 4 MB streaming), and
//! only ever holds a contiguous seq range ending at the thread's head.

use std::collections::VecDeque;

use bytes::Bytes;
use tandem_proto::Seq;

#[derive(Debug)]
pub struct LiveRing {
    frames: VecDeque<(Seq, Bytes)>,
    bytes: usize,
    cap: usize,
}

impl LiveRing {
    pub fn new(cap: usize) -> Self {
        Self {
            frames: VecDeque::new(),
            bytes: 0,
            cap,
        }
    }

    /// Appends the frame for `seq`. A frame that does not continue the ring (the actor reloaded
    /// or skipped) restarts it, so the ring never has holes.
    pub fn push(&mut self, seq: Seq, frame: Bytes) {
        if self
            .frames
            .back()
            .is_some_and(|(last, _)| last.next() != seq)
        {
            self.clear();
        }
        self.bytes += frame.len();
        self.frames.push_back((seq, frame));
        self.trim();
    }

    pub fn set_cap(&mut self, cap: usize) {
        self.cap = cap;
        self.trim();
    }

    fn trim(&mut self) {
        while self.bytes > self.cap {
            let Some((_, f)) = self.frames.pop_front() else {
                break;
            };
            self.bytes -= f.len();
        }
    }

    pub fn clear(&mut self) {
        self.frames.clear();
        self.bytes = 0;
    }

    /// Frames with seq > `after`, if the ring holds all of them (`head` is the thread's head;
    /// an empty answer for `after == head` is complete too).
    pub fn after(&self, after: Seq, head: Seq) -> Option<Vec<(Seq, Bytes)>> {
        if after >= head {
            return Some(Vec::new());
        }
        let (first, _) = self.frames.front()?;
        let (last, _) = self.frames.back()?;
        if first.0 > after.0 + 1 || *last != head {
            return None;
        }
        Some(
            self.frames
                .iter()
                .filter(|(s, _)| *s > after)
                .cloned()
                .collect(),
        )
    }

    pub fn bytes(&self) -> usize {
        self.bytes
    }

    pub fn len(&self) -> usize {
        self.frames.len()
    }

    pub fn is_empty(&self) -> bool {
        self.frames.is_empty()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn frame(n: usize) -> Bytes {
        Bytes::from(vec![0u8; n])
    }

    #[test]
    fn serves_only_complete_ranges() {
        let mut r = LiveRing::new(1000);
        for s in 5..=9 {
            r.push(Seq(s), frame(10));
        }
        let got = r.after(Seq(6), Seq(9)).unwrap();
        assert_eq!(got.iter().map(|(s, _)| s.0).collect::<Vec<_>>(), [7, 8, 9]);
        assert_eq!(r.after(Seq(4), Seq(9)).unwrap().len(), 5);
        assert!(r.after(Seq(3), Seq(9)).is_none(), "seq 4 was never held");
        assert!(
            r.after(Seq(6), Seq(10)).is_none(),
            "head moved past the ring"
        );
        assert_eq!(r.after(Seq(9), Seq(9)), Some(vec![]));
    }

    #[test]
    fn byte_cap_drops_the_oldest_and_shrinks_when_idle() {
        let mut r = LiveRing::new(100);
        for s in 1..=20 {
            r.push(Seq(s), frame(10));
        }
        assert_eq!(r.len(), 10);
        assert_eq!(r.bytes(), 100);
        assert!(r.after(Seq(10), Seq(20)).is_some());
        assert!(r.after(Seq(9), Seq(20)).is_none());
        r.set_cap(30);
        assert_eq!(r.len(), 3);
        assert!(r.after(Seq(17), Seq(20)).is_some());
    }

    #[test]
    fn a_hole_restarts_the_ring() {
        let mut r = LiveRing::new(1000);
        r.push(Seq(1), frame(1));
        r.push(Seq(2), frame(1));
        r.push(Seq(5), frame(1));
        assert_eq!(r.len(), 1);
        assert!(r.after(Seq(1), Seq(5)).is_none());
        assert_eq!(r.after(Seq(4), Seq(5)).unwrap().len(), 1);
    }
}
