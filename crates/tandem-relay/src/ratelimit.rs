//! Token buckets: keyed request limits (per IP, per grant, per daemon, per device token) and the
//! per-daemon byte budget (50 Mbit/s, SPEC §10.1 / `M5-INTERFACES.md` §3.3).

use std::collections::HashMap;
use std::hash::Hash;
use std::time::{Duration, Instant};

use parking_lot::Mutex;

#[derive(Debug, Clone, Copy)]
struct Bucket {
    tokens: f64,
    last: Instant,
}

/// One bucket per key; `per_min` tokens per minute, burst `per_min`. Idle full buckets are
/// pruned so the map stays bounded by recent activity.
#[derive(Debug)]
pub struct KeyedLimiter<K> {
    per_min: u32,
    buckets: Mutex<HashMap<K, Bucket>>,
}

const PRUNE_AT: usize = 4096;

impl<K: Hash + Eq + Clone> KeyedLimiter<K> {
    pub fn new(per_min: u32) -> Self {
        Self {
            per_min,
            buckets: Mutex::new(HashMap::new()),
        }
    }

    /// Takes one token for `key`; `false` when the key is over its limit.
    pub fn allow(&self, key: &K) -> bool {
        self.allow_at(key, Instant::now())
    }

    pub fn allow_at(&self, key: &K, now: Instant) -> bool {
        if self.per_min == 0 {
            return false;
        }
        let cap = f64::from(self.per_min);
        let rate = cap / 60.0;
        let mut map = self.buckets.lock();
        if map.len() >= PRUNE_AT {
            map.retain(|_, b| {
                b.tokens + now.saturating_duration_since(b.last).as_secs_f64() * rate < cap
            });
        }
        let b = map.entry(key.clone()).or_insert(Bucket {
            tokens: cap,
            last: now,
        });
        let elapsed = now.saturating_duration_since(b.last).as_secs_f64();
        b.tokens = (b.tokens + elapsed * rate).min(cap);
        b.last = now;
        if b.tokens >= 1.0 {
            b.tokens -= 1.0;
            true
        } else {
            false
        }
    }
}

/// A byte budget shared by every splice of one daemon. Consumers take bytes and sleep for the
/// deficit, so the budget slows the *client-facing* side (which the per-conn credit then
/// propagates to the daemon); the daemon socket itself is never paused.
#[derive(Debug)]
pub struct ByteBucket {
    bytes_per_sec: f64,
    burst: f64,
    state: Mutex<Bucket>,
}

impl ByteBucket {
    pub fn new(bits_per_sec: u64) -> Self {
        let bytes_per_sec = (bits_per_sec as f64 / 8.0).max(1.0);
        // One second of burst, at least two full splice frames.
        let burst = bytes_per_sec.max(2.0 * tandem_proto::relay::MAX_DATA as f64);
        Self {
            bytes_per_sec,
            burst,
            state: Mutex::new(Bucket {
                tokens: burst,
                last: Instant::now(),
            }),
        }
    }

    /// How long the caller must wait after taking `n` bytes (zero when within budget).
    pub fn take(&self, n: usize) -> Duration {
        let now = Instant::now();
        let mut b = self.state.lock();
        let elapsed = now.saturating_duration_since(b.last).as_secs_f64();
        b.tokens = (b.tokens + elapsed * self.bytes_per_sec).min(self.burst);
        b.last = now;
        b.tokens -= n as f64;
        if b.tokens >= 0.0 {
            Duration::ZERO
        } else {
            Duration::from_secs_f64(-b.tokens / self.bytes_per_sec)
        }
    }

    pub async fn consume(&self, n: usize) {
        let wait = self.take(n);
        if !wait.is_zero() {
            tokio::time::sleep(wait).await;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn keyed_limits_refill() {
        let l = KeyedLimiter::new(2);
        let t0 = Instant::now();
        assert!(l.allow_at(&"a", t0));
        assert!(l.allow_at(&"a", t0));
        assert!(!l.allow_at(&"a", t0));
        assert!(l.allow_at(&"b", t0), "keys are independent");
        // 2 per minute = one token every 30 s.
        assert!(l.allow_at(&"a", t0 + Duration::from_secs(31)));
        assert!(!l.allow_at(&"a", t0 + Duration::from_secs(32)));
        assert!(!KeyedLimiter::new(0).allow(&1));
    }

    #[test]
    fn byte_bucket_charges_the_deficit() {
        // 8 Mbit/s = 1 MB/s, burst 1 MB.
        let b = ByteBucket::new(8_000_000);
        assert_eq!(b.take(1_000_000), Duration::ZERO);
        let wait = b.take(500_000);
        assert!(
            wait >= Duration::from_millis(450) && wait <= Duration::from_millis(510),
            "{wait:?}"
        );
    }
}
