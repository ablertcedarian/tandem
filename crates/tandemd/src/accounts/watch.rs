//! Watches materialized shadow homes (inotify on Linux, FSEvents on macOS via `notify`) and
//! repairs them when an entry tandem manages is replaced, typically by a temp+rename write
//! (T3 #26811). Events are debounced per home; the repair itself is the same
//! materialization that runs before every spawn.

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use notify::{EventKind, RecommendedWatcher, RecursiveMode, Watcher};
use tokio::sync::mpsc;

/// Quiet period before a burst of events triggers one repair.
pub const DEBOUNCE: Duration = Duration::from_millis(200);

/// Calls `repair(home)` after changes to managed entries of a watched home.
pub struct HomeWatcher {
    watcher: Mutex<RecommendedWatcher>,
    homes: Arc<Mutex<HashSet<PathBuf>>>,
}

impl std::fmt::Debug for HomeWatcher {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("HomeWatcher")
            .field("homes", &self.homes)
            .finish_non_exhaustive()
    }
}

impl HomeWatcher {
    /// `managed(home, name)` says whether a top-level entry matters; `repair` runs on a
    /// blocking thread.
    pub fn new(
        managed: impl Fn(&Path, &str) -> bool + Send + Sync + 'static,
        repair: impl Fn(&Path) + Send + Sync + 'static,
    ) -> notify::Result<Self> {
        let (tx, mut rx) = mpsc::unbounded_channel::<PathBuf>();
        let homes: Arc<Mutex<HashSet<PathBuf>>> = Arc::default();
        let watched = homes.clone();
        let watcher = notify::recommended_watcher(move |res: notify::Result<notify::Event>| {
            let Ok(ev) = res else { return };
            if matches!(ev.kind, EventKind::Access(_)) {
                return;
            }
            let homes = watched.lock().unwrap_or_else(PoisonError::into_inner);
            for p in &ev.paths {
                let (Some(parent), Some(name)) = (p.parent(), p.file_name()) else {
                    continue;
                };
                if homes.contains(parent) && managed(parent, &name.to_string_lossy()) {
                    let _ = tx.send(parent.to_path_buf());
                }
            }
        })?;
        let repair = Arc::new(repair);
        tokio::spawn(async move {
            let mut pending: HashMap<PathBuf, tokio::time::Instant> = HashMap::new();
            loop {
                let next = pending.values().min().copied();
                tokio::select! {
                    msg = rx.recv() => match msg {
                        Some(home) => {
                            pending.insert(home, tokio::time::Instant::now() + DEBOUNCE);
                        }
                        None => break,
                    },
                    _ = async {
                        match next {
                            Some(at) => tokio::time::sleep_until(at).await,
                            None => std::future::pending().await,
                        }
                    } => {
                        let now = tokio::time::Instant::now();
                        let due: Vec<_> = pending
                            .iter()
                            .filter(|(_, at)| **at <= now)
                            .map(|(h, _)| h.clone())
                            .collect();
                        for home in due {
                            pending.remove(&home);
                            let repair = repair.clone();
                            let _ = tokio::task::spawn_blocking(move || repair(&home)).await;
                        }
                    }
                }
            }
        });
        Ok(Self {
            watcher: Mutex::new(watcher),
            homes,
        })
    }

    /// Starts watching `home` (idempotent).
    ///
    /// The homes lock is never held across a watcher call: the watcher's event thread takes
    /// it in the callback, and `watch`/`unwatch` wait for that thread.
    pub fn watch(&self, home: &Path) -> notify::Result<()> {
        if !self
            .homes
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .insert(home.to_path_buf())
        {
            return Ok(());
        }
        let res = self
            .watcher
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .watch(home, RecursiveMode::NonRecursive);
        if res.is_err() {
            self.homes
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .remove(home);
        }
        res
    }

    pub fn unwatch(&self, home: &Path) {
        let removed = self
            .homes
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .remove(home);
        if removed {
            let _ = self
                .watcher
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .unwatch(home);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::accounts::claude_home;
    use std::fs;

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn temp_rename_over_a_link_is_repaired() {
        let dir = tempfile::tempdir().unwrap();
        let shared = dir.path().join("home/.claude");
        let shadow = dir.path().join("state/claude/a");
        fs::create_dir_all(&shared).unwrap();
        fs::write(shared.join("settings.json"), "{\"v\":1}").unwrap();
        claude_home::materialize(&shared, &shadow).unwrap();

        let (done_tx, mut done_rx) = mpsc::unbounded_channel();
        let shared2 = shared.clone();
        let w = HomeWatcher::new(
            |_, name| claude_home::managed(name),
            move |home| {
                let r = claude_home::materialize(&shared2, home).unwrap();
                let _ = done_tx.send(r);
            },
        )
        .unwrap();
        w.watch(&shadow).unwrap();
        w.watch(&shadow).unwrap();

        // An editor writes a temp file and renames it over the link.
        let tmp = shadow.join("settings.json.tmp");
        fs::write(&tmp, "{\"v\":2}").unwrap();
        fs::rename(&tmp, shadow.join("settings.json")).unwrap();

        let report = tokio::time::timeout(Duration::from_secs(10), async {
            loop {
                let r = done_rx.recv().await.unwrap();
                if r.changed() {
                    return r;
                }
            }
        })
        .await
        .expect("watcher repaired the home");
        assert!(!report.repairs.is_empty());
        assert!(
            fs::symlink_metadata(shadow.join("settings.json"))
                .unwrap()
                .file_type()
                .is_symlink()
        );
        // The edit was not lost: the newer private file became the shared copy.
        assert_eq!(
            fs::read_to_string(shared.join("settings.json")).unwrap(),
            "{\"v\":2}"
        );
        w.unwatch(&shadow);
    }
}
