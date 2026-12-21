//! Outstanding requests by id. Register the waiter *before* writing the request: a reply can
//! arrive before the write call returns (R1 §3.1).

use std::collections::HashMap;
use std::hash::Hash;

use parking_lot::Mutex;
use tokio::sync::oneshot;

#[derive(Debug)]
pub struct Pending<K, V> {
    map: Mutex<HashMap<K, oneshot::Sender<V>>>,
}

impl<K, V> Default for Pending<K, V> {
    fn default() -> Self {
        Self {
            map: Mutex::new(HashMap::new()),
        }
    }
}

impl<K: Eq + Hash, V> Pending<K, V> {
    pub fn new() -> Self {
        Self::default()
    }

    /// Registers `key`; a previous waiter under the same key is dropped (its receiver errors).
    pub fn register(&self, key: K) -> oneshot::Receiver<V> {
        let (tx, rx) = oneshot::channel();
        self.map.lock().insert(key, tx);
        rx
    }

    /// Completes the waiter for `key`. `false` when nobody waits (late or unknown reply).
    pub fn resolve(&self, key: &K, value: V) -> bool {
        match self.map.lock().remove(key) {
            Some(tx) => tx.send(value).is_ok(),
            None => false,
        }
    }

    /// Forgets `key` (timeout, cancellation).
    pub fn remove(&self, key: &K) -> bool {
        self.map.lock().remove(key).is_some()
    }

    pub fn len(&self) -> usize {
        self.map.lock().len()
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// Fails every waiter with `make()` (process exit).
    pub fn fail_all(&self, mut make: impl FnMut() -> V) {
        let drained: Vec<_> = self.map.lock().drain().collect();
        for (_, tx) in drained {
            let _ = tx.send(make());
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn resolve_before_await_and_fail_all() {
        let p: Pending<u32, &str> = Pending::new();
        let a = p.register(1);
        let b = p.register(2);
        assert!(p.resolve(&1, "one"));
        assert!(!p.resolve(&9, "nobody"));
        assert_eq!(a.await.unwrap(), "one");
        p.fail_all(|| "exited");
        assert_eq!(b.await.unwrap(), "exited");
        assert!(p.is_empty());
    }
}
