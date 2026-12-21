//! Passive WAL checkpoints on their own thread and connection, so no commit ever waits on the
//! main-file writes and fsync a checkpoint does.
//!
//! The schedule trades WAL size against write amplification: a page dirtied by many commits is
//! copied to the main file once per checkpoint, so checkpointing rarely keeps the main-file
//! bytes close to the number of distinct pages touched. Size still wins: past
//! [`CHECKPOINT_PAGES`] frames the writer nudges a checkpoint at once, which keeps WAL lookups
//! for readers short.
//!
//! Under steady commits a PASSIVE checkpoint never finishes (frames keep arriving while it
//! copies), and an unfinished checkpoint never lets the WAL restart, so the file would grow
//! without bound. Past [`RESTART_PAGES`] an unfinished one is therefore followed at once by a
//! RESTART, which only has the frames appended since the PASSIVE pass left to copy; it still
//! holds commits off for that copy and an fsync of the main file, hence the high threshold (an
//! idle moment lets a PASSIVE checkpoint finish and the WAL restart for free). Then
//! `journal_size_limit` truncates the restarted file.

use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use crossbeam_channel::{Receiver, RecvTimeoutError};
use rusqlite::Connection;
use tokio::sync::oneshot;

use crate::{Shared, StoreError};

/// WAL frames (pages) that trigger a checkpoint right away (~1 MiB at 1 KiB pages).
pub const CHECKPOINT_PAGES: u64 = 1000;
/// A WAL that saw any commit is checkpointed at least this often. With `synchronous=NORMAL`
/// the WAL is fsynced only by a checkpoint, so this is also the window of committed (and
/// already published) events a power cut or OS crash can erase; a daemon crash loses nothing.
/// A longer interval copies hot pages less often (about 30% fewer checkpoint bytes at 120 s
/// under the recorded cadence) but widens that window; docs/perf/store-write-amp.md, change 5.
pub const CHECKPOINT_EVERY: Duration = Duration::from_secs(30);
/// WAL frames past which an unfinished PASSIVE checkpoint escalates to RESTART (~4 MiB).
pub const RESTART_PAGES: u64 = 4 * CHECKPOINT_PAGES;
/// How long a RESTART checkpoint waits for the writer and readers before giving up until the
/// next round. Commits wait at most this long behind it.
const RESTART_WAIT: Duration = Duration::from_millis(100);
const POLL: Duration = Duration::from_secs(1);

#[derive(Debug)]
pub enum Request {
    /// The WAL crossed [`CHECKPOINT_PAGES`].
    Nudge,
    Now(oneshot::Sender<Result<CheckpointResult, StoreError>>),
}

/// The row `PRAGMA wal_checkpoint(PASSIVE)` returns.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CheckpointResult {
    /// A writer or reader prevented a complete checkpoint.
    pub busy: bool,
    /// Frames in the WAL.
    pub wal_frames: u64,
    /// Frames copied back to the main file (all of them when the checkpoint completed).
    pub checkpointed: u64,
}

pub fn spawn(
    conn: Connection,
    rx: Receiver<Request>,
    shared: Arc<Shared>,
) -> std::io::Result<JoinHandle<()>> {
    std::thread::Builder::new()
        .name("tandem-store-checkpoint".into())
        .spawn(move || {
            crate::record_tid(&shared.io_tids[1]);
            if let Err(e) = conn.busy_timeout(RESTART_WAIT) {
                tracing::warn!(error = %e, "setting the checkpoint busy timeout failed");
            }
            run(&conn, &rx, &shared);
        })
}

fn run(conn: &Connection, rx: &Receiver<Request>, shared: &Shared) {
    let mut last = Instant::now();
    let mut groups_at_last = shared.groups.load(Ordering::Relaxed);
    loop {
        let forced = match rx.recv_timeout(POLL) {
            Ok(Request::Now(reply)) => Some(reply),
            Ok(Request::Nudge) => {
                shared.nudged.store(false, Ordering::Relaxed);
                None
            }
            Err(RecvTimeoutError::Timeout) => None,
            Err(RecvTimeoutError::Disconnected) => return,
        };
        let groups = shared.groups.load(Ordering::Relaxed);
        let due = shared.wal_frames.load(Ordering::Relaxed)
            >= shared.nudge_at.load(Ordering::Relaxed)
            || (groups != groups_at_last && last.elapsed() >= CHECKPOINT_EVERY);
        if forced.is_none() && !due {
            continue;
        }
        let mut result = checkpoint(conn, "PASSIVE");
        // The row counts frames as of the checkpoint's start; commits that landed while it
        // copied show only in the hook's count.
        if let Ok(r) = &result
            && shared.wal_frames.load(Ordering::Relaxed) > r.checkpointed
            && r.wal_frames >= RESTART_PAGES
        {
            // Busy (the writer or a reader held on past RESTART_WAIT) is fine: the next round
            // tries again, and the PASSIVE pass already copied most of the frames.
            match checkpoint(conn, "RESTART") {
                Ok(restarted) => result = Ok(restarted),
                Err(e) => tracing::debug!(error = %e, "wal restart checkpoint skipped"),
            }
        }
        match &result {
            Ok(r) => {
                tracing::debug!(?r, "wal checkpoint");
                // Frames already copied back do not count toward the next size trigger. When a
                // reader pins the WAL and it cannot restart, this keeps the trigger from firing
                // on every commit, each time copying one freshly dirtied page.
                shared
                    .nudge_at
                    .store(r.wal_frames + CHECKPOINT_PAGES, Ordering::Relaxed);
            }
            Err(e) => tracing::warn!(error = %e, "wal checkpoint failed"),
        }
        shared.checkpoints.fetch_add(1, Ordering::Relaxed);
        last = Instant::now();
        groups_at_last = groups;
        if let Some(reply) = forced {
            let _ = reply.send(result);
        }
    }
}

fn checkpoint(conn: &Connection, mode: &str) -> Result<CheckpointResult, StoreError> {
    Ok(
        conn.query_row(&format!("PRAGMA wal_checkpoint({mode})"), [], |r| {
            Ok(CheckpointResult {
                busy: r.get::<_, i64>(0)? != 0,
                wal_frames: r.get::<_, i64>(1)?.max(0) as u64,
                checkpointed: r.get::<_, i64>(2)?.max(0) as u64,
            })
        })?,
    )
}
