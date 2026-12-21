//! tandem's SQLite store (SPEC §4.1–4.2).
//!
//! One writer thread owns the only write connection and group-commits batches (≤ 64 batches or
//! 2 ms per `BEGIN IMMEDIATE`); reader threads serve snapshots, history and search; a third kind
//! of thread runs passive WAL checkpoints so commits never wait on the main-file fsync. Nothing
//! here runs on tokio worker threads: async methods hand work to those threads and await a
//! oneshot.

pub mod batch;
mod checkpoint;
pub mod codes;
pub mod migrate;
pub mod push;
pub mod query;
mod reader;
mod rows;
pub mod trust;
pub mod walstat;
mod writer;

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::thread::JoinHandle;

use rusqlite::Connection;
use serde_json::Value;
use sha2::{Digest, Sha256};
use tandem_proto::{
    BlobRef, ItemId, ItemSnapshot, OpId, PrincipalId, ProjectInfo, RunOutcome, SearchHit, Seq,
    SettingsScope, ThreadId, TokenUsage,
};
use tokio::sync::oneshot;

pub use batch::*;
pub use checkpoint::{CHECKPOINT_PAGES, CheckpointResult, RESTART_PAGES};
pub use query::*;
pub use trust::{AuditRow, DeviceRow, TrustInviteRow, TrustMemberRow, TrustOp, TrustSnapshot};

#[derive(Debug, thiserror::Error)]
pub enum StoreError {
    #[error(transparent)]
    Sqlite(#[from] rusqlite::Error),
    #[error(transparent)]
    Io(#[from] std::io::Error),
    #[error("database schema v{found} is newer than this build (v{supported})")]
    TooNew { found: u32, supported: u32 },
    #[error("event seq gap on thread {thread}: expected {expected}, got {got}")]
    SeqGap {
        thread: ThreadId,
        expected: u64,
        got: u64,
    },
    #[error("corrupt row: {0}")]
    Corrupt(String),
    #[error("store writer has shut down")]
    Closed,
    /// A batch or request that can never succeed (events without a thread, mixed threads,
    /// an offset inside a UTF-8 sequence).
    #[error("invalid: {0}")]
    Invalid(String),
    /// The batch's `(principal, op_id)` already has a receipt; nothing was written. The caller
    /// replays the stored response instead of re-running the op.
    #[error("op already applied")]
    DuplicateOp(Box<Receipt>),
    /// The group transaction holding this batch failed to commit (the error is reported in
    /// full to one batch of the group and as text to the rest, since rusqlite errors are not
    /// `Clone`).
    #[error("group commit failed: {0}")]
    GroupFailed(String),
}

#[derive(Debug, Clone)]
pub struct StoreOptions {
    /// Page cache per connection, in KiB (negative `cache_size`).
    pub cache_kib: u32,
    /// `mmap_size` in bytes; capped so RSS stays inside the §0 idle budget.
    pub mmap_bytes: u64,
    pub reader_threads: usize,
    /// Group commit bounds.
    pub max_batches_per_tx: usize,
    pub max_group_wait_us: u64,
    /// Page size of a newly created database (an existing one keeps its own). Every commit
    /// writes each page it touches whole, to the WAL and again at the next checkpoint, so for
    /// tandem's small commits the page size is the unit of write cost.
    pub page_size: u32,
}

impl Default for StoreOptions {
    fn default() -> Self {
        Self {
            cache_kib: 8 * 1024,
            mmap_bytes: 64 * 1024 * 1024,
            reader_threads: 2,
            max_batches_per_tx: 64,
            max_group_wait_us: 2_000,
            page_size: PAGE_SIZE,
        }
    }
}

/// Handle to the store; cheap to clone. Dropping the last clone drains the writer (every batch
/// already queued still commits) and joins the store's threads.
#[derive(Debug, Clone)]
pub struct Store {
    inner: Arc<Inner>,
}

#[derive(Debug)]
struct Inner {
    path: PathBuf,
    options: StoreOptions,
    writer: Option<crossbeam_channel::Sender<writer::Job>>,
    readers: Option<crossbeam_channel::Sender<reader::Job>>,
    checkpoints: Option<crossbeam_channel::Sender<checkpoint::Request>>,
    threads: Mutex<Vec<JoinHandle<()>>>,
    shared: Arc<Shared>,
}

/// Counters shared by the store's threads.
#[derive(Debug)]
struct Shared {
    groups: AtomicU64,
    batches: AtomicU64,
    checkpoints: AtomicU64,
    /// Frames in the WAL after the latest commit (from the WAL hook).
    wal_frames: AtomicU64,
    /// WAL size (frames) at which the writer asks for a checkpoint; reset by the WAL hook when
    /// the WAL restarts.
    nudge_at: AtomicU64,
    /// A size-triggered checkpoint request is already queued.
    nudged: AtomicBool,
    /// Kernel thread ids of the writer and checkpointer, for per-thread `/proc` I/O accounting.
    io_tids: [OnceLock<u32>; 2],
}

impl Default for Shared {
    fn default() -> Self {
        Self {
            groups: AtomicU64::new(0),
            batches: AtomicU64::new(0),
            checkpoints: AtomicU64::new(0),
            wal_frames: AtomicU64::new(0),
            nudge_at: AtomicU64::new(checkpoint::CHECKPOINT_PAGES),
            nudged: AtomicBool::new(false),
            io_tids: Default::default(),
        }
    }
}

/// Counters since `open`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct StoreStats {
    /// Write transactions committed (each holds one or more batches).
    pub groups: u64,
    pub batches: u64,
    pub checkpoints: u64,
    /// Frames currently in the WAL (one page each).
    pub wal_frames: u64,
}

/// Bytes the store's writing threads (writer + checkpointer) handed to the kernel, from
/// `/proc/self/task/<tid>/io`. Per thread rather than per process so other work in the same
/// process (tests, the daemon's own logging) does not pollute the number.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct IoStats {
    /// `wchar`: bytes passed to write syscalls (WAL frames, checkpointed pages).
    pub wchar: u64,
    /// `write_bytes`: bytes the kernel accounted as dirtied for storage.
    pub write_bytes: u64,
}

/// Default page size for new databases; see `docs/perf/store-write-amp.md`.
pub const PAGE_SIZE: u32 = 1024;

/// Bytes a restarted WAL file is truncated to: what a WAL of `page_size` pages reaches before it
/// escalates (frames carry a 24-byte header).
pub const fn wal_size_limit(page_size: u32) -> u64 {
    checkpoint::RESTART_PAGES * (page_size as u64 + 24)
}

/// [`wal_size_limit`] at the default [`PAGE_SIZE`]. `configure` uses the file's real page size.
pub const WAL_SIZE_LIMIT: u64 = wal_size_limit(PAGE_SIZE);

/// Applies the pragmas every writing connection needs. WAL + `synchronous=NORMAL`: a power cut
/// can lose the last few commits but never corrupts, and commits do not wait on fsync.
pub fn configure(conn: &Connection, options: &StoreOptions) -> Result<(), StoreError> {
    // Only takes effect before the database's first write: an existing file keeps its page size
    // (databases created before 1 KiB pages stay at 4 KiB unless rebuilt with VACUUM).
    conn.pragma_update(None, "page_size", options.page_size)?;
    conn.pragma_update(None, "journal_mode", "WAL")?;
    conn.pragma_update(None, "synchronous", "NORMAL")?;
    conn.pragma_update(None, "foreign_keys", "OFF")?;
    conn.pragma_update(None, "busy_timeout", 5_000)?;
    conn.pragma_update(None, "cache_size", -i64::from(options.cache_kib))?;
    conn.pragma_update(None, "mmap_size", options.mmap_bytes as i64)?;
    // Checkpoints run on a schedule from a separate connection, not inline with commits.
    conn.pragma_update(None, "wal_autocheckpoint", 0)?;
    // A restarted WAL is truncated back to this size instead of keeping its high-water mark. The
    // limit follows the file's real page size, read back after the pragma above.
    let page_size: u32 = conn.query_row("PRAGMA page_size", [], |r| r.get(0))?;
    conn.pragma_update(None, "journal_size_limit", wal_size_limit(page_size) as i64)?;
    Ok(())
}

/// Runs that started and have not ended, read from the database at `path` without opening a
/// [`Store`] (no migration, no writer): a read-only connection beside a running daemon, for
/// deploy scripts that restart it only once nothing runs (`tandemd open-runs`). A missing file
/// counts as no runs.
pub fn open_run_count(path: &Path) -> Result<u64, StoreError> {
    if !path.exists() {
        return Ok(0);
    }
    let conn = Connection::open_with_flags(path, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY)?;
    conn.pragma_update(None, "busy_timeout", 5_000)?;
    let n: i64 = conn.query_row(
        "SELECT count(*) FROM runs WHERE ended_ms IS NULL",
        [],
        |r| r.get(0),
    )?;
    Ok(n as u64)
}

impl Store {
    /// Opens (creating if needed) and migrates the database at `path`, retires process-bound
    /// effects left from a previous run, and starts the writer, readers and checkpointer.
    pub fn open(path: impl AsRef<Path>, options: StoreOptions) -> Result<Self, StoreError> {
        let path = path.as_ref().to_owned();
        let mut conn = Connection::open(&path)?;
        configure(&conn, &options)?;
        migrate::migrate(&mut conn)?;
        writer::retire_process_bound(&conn)?;
        sweep_blob_temp_files(&blob_dir(&path));

        let shared = Arc::new(Shared::default());
        let mut threads = Vec::new();

        let (ckpt_tx, ckpt_rx) = crossbeam_channel::unbounded();
        let ckpt_conn = Connection::open(&path)?;
        configure(&ckpt_conn, &options)?;
        threads.push(checkpoint::spawn(ckpt_conn, ckpt_rx, shared.clone())?);

        let (writer_tx, writer_rx) = crossbeam_channel::unbounded();
        threads.push(writer::spawn(
            conn,
            writer_rx,
            options.clone(),
            shared.clone(),
            ckpt_tx.clone(),
        )?);

        let (reader_tx, reader_rx) = crossbeam_channel::unbounded();
        for i in 0..options.reader_threads.max(1) {
            let conn = reader::connect(&path, &options)?;
            threads.push(reader::spawn(i, conn, reader_rx.clone())?);
        }

        Ok(Self {
            inner: Arc::new(Inner {
                path,
                options,
                writer: Some(writer_tx),
                readers: Some(reader_tx),
                checkpoints: Some(ckpt_tx),
                threads: Mutex::new(threads),
                shared,
            }),
        })
    }

    pub fn path(&self) -> &Path {
        &self.inner.path
    }

    /// The database's WAL file (for [`walstat`] diagnostics).
    pub fn wal_path(&self) -> PathBuf {
        let mut p = self.inner.path.as_os_str().to_owned();
        p.push("-wal");
        p.into()
    }

    pub fn options(&self) -> &StoreOptions {
        &self.inner.options
    }

    /// Queues a batch for the writer. The receiver resolves after the transaction holding it
    /// commits; only then may the actor publish the batch's events.
    pub fn commit(
        &self,
        batch: CommitBatch,
    ) -> oneshot::Receiver<Result<CommitOutcome, StoreError>> {
        let (tx, rx) = oneshot::channel();
        let job = writer::Job { batch, reply: tx };
        if let Some(writer) = &self.inner.writer
            && let Err(crossbeam_channel::SendError(job)) = writer.send(job)
        {
            // A dropped receiver just means the caller stopped waiting.
            let _ = job.reply.send(Err(StoreError::Closed));
        }
        rx
    }

    /// Runs `f` on a reader thread.
    async fn read<T, F>(&self, f: F) -> Result<T, StoreError>
    where
        T: Send + 'static,
        F: FnOnce(&Connection) -> Result<T, StoreError> + Send + 'static,
    {
        let (tx, rx) = oneshot::channel();
        let job: reader::Job = Box::new(move |conn| {
            let _ = tx.send(f(conn));
        });
        self.inner
            .readers
            .as_ref()
            .ok_or(StoreError::Closed)?
            .send(job)
            .map_err(|_| StoreError::Closed)?;
        rx.await.map_err(|_| StoreError::Closed)?
    }

    pub async fn thread_list(&self, q: ThreadListQuery) -> Result<ThreadPage, StoreError> {
        self.read(move |c| reader::thread_list(c, &q)).await
    }

    pub async fn snapshot(
        &self,
        thread_id: ThreadId,
        window: SnapshotWindow,
    ) -> Result<Option<StoredSnapshot>, StoreError> {
        self.read(move |c| reader::snapshot(c, thread_id, window))
            .await
    }

    /// Items with ordinal < `before_ordinal`, oldest first, plus whether older ones exist.
    pub async fn history(
        &self,
        thread_id: ThreadId,
        before_ordinal: u64,
        limit: u32,
    ) -> Result<(Vec<ItemSnapshot>, bool), StoreError> {
        self.read(move |c| reader::history(c, thread_id, before_ordinal, limit))
            .await
    }

    /// Events with seq > `after`, at most `limit` of them and about `max_bytes` in total.
    pub async fn events_after(
        &self,
        thread_id: ThreadId,
        after: Seq,
        limit: u32,
        max_bytes: usize,
    ) -> Result<EventsPage, StoreError> {
        self.read(move |c| reader::events_after(c, thread_id, after, limit, max_bytes))
            .await
    }

    /// Committed text from byte offset `from`, from the item row, its blob, or its chunks.
    pub async fn item_text(
        &self,
        item_id: ItemId,
        from: u64,
    ) -> Result<Option<ItemTextSlice>, StoreError> {
        self.read(move |c| reader::item_text(c, item_id, from))
            .await
    }

    /// Streaming chunks of an in-progress item, in offset order (crash recovery).
    pub async fn item_chunks(&self, item_id: ItemId) -> Result<Vec<ChunkWrite>, StoreError> {
        self.read(move |c| reader::item_chunks(c, item_id)).await
    }

    /// Items of `thread_id` that started but never got their final row: what a crash or
    /// restart interrupted. Each carries the metadata from its `item.started` event and the
    /// contiguous text its chunks hold, which is the length clients truncate to.
    pub async fn in_progress_items(
        &self,
        thread_id: ThreadId,
    ) -> Result<Vec<ItemSnapshot>, StoreError> {
        self.read(move |c| reader::in_progress_items(c, thread_id))
            .await
    }

    pub async fn settings(
        &self,
        scope: SettingsScope,
    ) -> Result<BTreeMap<String, Value>, StoreError> {
        self.read(move |c| reader::settings(c, &scope)).await
    }

    /// Projects not deleted, oldest first.
    pub async fn projects(&self) -> Result<Vec<ProjectInfo>, StoreError> {
        self.read(reader::projects).await
    }

    /// The stored receipt for a re-sent op, if it was applied in the last 24 h.
    pub async fn receipt(
        &self,
        principal_id: PrincipalId,
        op_id: OpId,
    ) -> Result<Option<Receipt>, StoreError> {
        self.read(move |c| reader::receipt(c, principal_id, op_id))
            .await
    }

    /// Every stored account (SPEC §6), oldest first.
    pub async fn accounts(&self) -> Result<Vec<AccountRow>, StoreError> {
        self.read(reader::accounts).await
    }

    /// The thread's native session ids, one per harness/account.
    pub async fn native_sessions(
        &self,
        thread_id: ThreadId,
    ) -> Result<Vec<NativeSessionRow>, StoreError> {
        self.read(move |c| reader::native_sessions(c, thread_id))
            .await
    }

    /// The thread's finished items below `before`, oldest first (`thread.fork`).
    pub async fn fork_items(
        &self,
        thread_id: ThreadId,
        before: u64,
    ) -> Result<Vec<StoredItem>, StoreError> {
        self.read(move |c| reader::fork_items(c, thread_id, before))
            .await
    }

    /// One finished item of the thread (`None`: not there, or still streaming).
    pub async fn item(
        &self,
        thread_id: ThreadId,
        item_id: ItemId,
    ) -> Result<Option<StoredItem>, StoreError> {
        self.read(move |c| reader::item(c, thread_id, item_id))
            .await
    }

    /// The thread's runs, oldest first, with where each ended natively (`thread.fork`).
    pub async fn run_natives(&self, thread_id: ThreadId) -> Result<Vec<RunNativeRow>, StoreError> {
        self.read(move |c| reader::run_natives(c, thread_id)).await
    }

    /// The portable handoff the thread's next fresh session gets (a switch left it pending).
    pub async fn handoff(&self, thread_id: ThreadId) -> Result<Option<String>, StoreError> {
        self.read(move |c| reader::handoff(c, thread_id)).await
    }

    /// Every shim-held session record (re-attached at daemon startup, SPEC §4.4).
    pub async fn shims(&self) -> Result<Vec<ShimRow>, StoreError> {
        self.read(reader::shims).await
    }

    /// The thread's shim record, if its session runs under a shim.
    pub async fn shim(&self, thread_id: ThreadId) -> Result<Option<ShimRow>, StoreError> {
        self.read(move |c| reader::shim(c, thread_id)).await
    }

    /// Pending effects whose `available_ms` has passed, oldest first.
    pub async fn ready_effects(
        &self,
        now_ms: u64,
        limit: u32,
    ) -> Result<Vec<EffectRow>, StoreError> {
        self.read(move |c| reader::ready_effects(c, now_ms, limit))
            .await
    }

    /// Usage from the thread's newest run that reported any (context % after a reload).
    pub async fn last_run_usage(
        &self,
        thread_id: ThreadId,
    ) -> Result<Option<TokenUsage>, StoreError> {
        self.read(move |c| reader::last_run_usage(c, thread_id))
            .await
    }

    /// How the thread's newest run ended (`reader::last_run_outcome`).
    pub async fn last_run_outcome(
        &self,
        thread_id: ThreadId,
    ) -> Result<Option<RunOutcome>, StoreError> {
        self.read(move |c| reader::last_run_outcome(c, thread_id))
            .await
    }

    /// The thread's newest items with a pull request link: `(text, meta)`.
    pub async fn pr_mentions(
        &self,
        thread_id: ThreadId,
        limit: u32,
    ) -> Result<Vec<(String, String)>, StoreError> {
        self.read(move |c| reader::pr_mentions(c, thread_id, limit))
            .await
    }

    /// Palette search: titles, then message text (`reader::search`).
    pub async fn search(&self, query: String, limit: u32) -> Result<Vec<SearchHit>, StoreError> {
        self.read(move |c| reader::search(c, &query, limit)).await
    }

    /// Whether a blob with this SHA-256 is stored, and its raw size.
    pub async fn blob_size(&self, hash: [u8; 32]) -> Result<Option<u64>, StoreError> {
        self.read(move |c| reader::blob_size(c, &hash)).await
    }

    /// Hashes and compresses on the blocking pool, then commits the blob on its own. Blobs of
    /// [`FILE_BLOB_MIN`] bytes or more go to a file in the blob directory first (written and
    /// fsynced on the blocking pool), and the commit records only that: the single writer
    /// thread never spends a large blob's write on one transaction, which every other commit
    /// (approvals included) would wait behind.
    pub async fn blob_put(&self, raw: Vec<u8>) -> Result<BlobRef, StoreError> {
        let dir = blob_dir(&self.inner.path);
        let blob = tokio::task::spawn_blocking(move || {
            let mut blob = prepare_blob(&raw)?;
            if raw.len() >= FILE_BLOB_MIN {
                write_blob_file(&dir, &blob)?;
                blob.zstd = Vec::new();
                blob.in_file = true;
            }
            Ok::<_, StoreError>(blob)
        })
        .await
        .map_err(|e| StoreError::Io(std::io::Error::other(e)))??;
        let blob_ref = BlobRef {
            sha256: hex(&blob.hash),
            size: blob.raw_len,
        };
        self.commit(CommitBatch {
            blobs: vec![blob],
            ..CommitBatch::default()
        })
        .await
        .map_err(|_| StoreError::Closed)??;
        Ok(blob_ref)
    }

    /// Raw bytes for a SHA-256 hash.
    pub async fn blob_get(&self, hash: [u8; 32]) -> Result<Option<Vec<u8>>, StoreError> {
        self.read(move |c| reader::blob_get(c, &hash)).await
    }

    /// Runs a passive checkpoint now (normally the checkpointer decides when). Used by benches
    /// to settle the WAL before reading [`Store::io_stats`].
    pub async fn checkpoint(&self) -> Result<CheckpointResult, StoreError> {
        let (tx, rx) = oneshot::channel();
        self.inner
            .checkpoints
            .as_ref()
            .ok_or(StoreError::Closed)?
            .send(checkpoint::Request::Now(tx))
            .map_err(|_| StoreError::Closed)?;
        rx.await.map_err(|_| StoreError::Closed)?
    }

    pub fn stats(&self) -> StoreStats {
        let s = &self.inner.shared;
        StoreStats {
            groups: s.groups.load(Ordering::Relaxed),
            batches: s.batches.load(Ordering::Relaxed),
            checkpoints: s.checkpoints.load(Ordering::Relaxed),
            wal_frames: s.wal_frames.load(Ordering::Relaxed),
        }
    }

    /// Kernel I/O counters of the writer and checkpointer threads; `None` off Linux.
    pub fn io_stats(&self) -> Option<IoStats> {
        let mut total = IoStats::default();
        for tid in &self.inner.shared.io_tids {
            let io = std::fs::read_to_string(format!("/proc/self/task/{}/io", tid.get()?)).ok()?;
            for line in io.lines() {
                let (key, value) = line.split_once(':')?;
                let value: u64 = value.trim().parse().ok()?;
                match key {
                    "wchar" => total.wchar += value,
                    "write_bytes" => total.write_bytes += value,
                    _ => {}
                }
            }
        }
        Some(total)
    }
}

impl Drop for Inner {
    fn drop(&mut self) {
        // Closing the channels lets each thread finish its queue and exit.
        self.writer.take();
        self.readers.take();
        self.checkpoints.take();
        let threads = self.threads.get_mut().unwrap_or_else(|e| e.into_inner());
        for handle in threads.drain(..) {
            if handle.join().is_err() {
                tracing::error!("store thread panicked");
            }
        }
    }
}

/// Records the calling thread's kernel tid for [`Store::io_stats`].
fn record_tid(slot: &OnceLock<u32>) {
    let tid = std::fs::read_link("/proc/thread-self")
        .ok()
        .and_then(|p| p.file_name()?.to_str()?.parse().ok());
    if let Some(tid) = tid {
        let _ = slot.set(tid);
    }
}

/// When an actor should flush an in-progress item's pending text to `item_chunks`.
///
/// Every commit rewrites at least one page in the WAL (and again in the main file at the next
/// checkpoint), plus page 1 when the file grows, whatever the chunk size. With 1 KiB pages the
/// SPEC §4.2 cadence alone (a flush every 1 s / 250 ms) costs 3.2 / 5.9 bytes written per byte
/// at 4 KB/s and 15 at 400 B/s (`tests/stream_bytes.rs`), so the cadence is a floor and size is
/// the trigger, with `max_age` bounding how much text a crash can lose (the harness shim's
/// replay buffer covers part of that window). 8 KiB / 10 s keeps a 4 KB/s stream at 2.6 KB per
/// KB and a 400 B/s one at 3.2 (`chunk_policy_sweep`; docs/perf/store-write-amp.md).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ChunkPolicy {
    /// Never flush more often than this (SPEC: 1 s with viewers, 250 ms without).
    pub min_interval: std::time::Duration,
    /// Flush once this much text is pending and `min_interval` has passed.
    pub min_bytes: usize,
    /// Flush whatever is pending once the last flush is this old.
    pub max_age: std::time::Duration,
}

impl Default for ChunkPolicy {
    fn default() -> Self {
        Self {
            min_interval: std::time::Duration::from_secs(1),
            min_bytes: 8 * 1024,
            max_age: std::time::Duration::from_secs(30),
        }
    }
}

impl ChunkPolicy {
    /// Whether `pending` bytes, last flushed `since` ago, should be written now. Block
    /// boundaries are deliberately not a trigger: they arrive every few hundred bytes.
    pub fn due(&self, pending: usize, since: std::time::Duration) -> bool {
        pending > 0
            && ((since >= self.min_interval && pending >= self.min_bytes) || since >= self.max_age)
    }
}

/// Bodies above this size go to `blobs` (zstd) instead of `items.text`: compressing them roughly
/// halves the bytes the final write and its checkpoint cost.
pub const INLINE_TEXT_MAX: usize = 16 * 1024;

/// Builds the final row for a completed item, moving a large body into a blob. CPU-bound
/// (hashing, zstd): call it on a blocking thread, never on the writer.
pub fn finalize_item(
    thread_id: ThreadId,
    mut item: ItemSnapshot,
    last_seq: Seq,
) -> Result<(ItemRow, Option<PreparedBlob>), StoreError> {
    item.text_len = item.text.len() as u64;
    if item.text.len() <= INLINE_TEXT_MAX {
        let row = ItemRow {
            thread_id,
            item,
            last_seq,
            body_blob: None,
        };
        return Ok((row, None));
    }
    let blob = prepare_blob(item.text.as_bytes())?;
    item.text = String::new();
    let row = ItemRow {
        thread_id,
        item,
        last_seq,
        body_blob: Some(blob.hash),
    };
    Ok((row, Some(blob)))
}

/// Hash and compress a body for `CommitBatch::blobs`. CPU-bound: call it on a blocking thread,
/// never on the writer.
pub fn prepare_blob(raw: &[u8]) -> Result<PreparedBlob, StoreError> {
    let hash: [u8; 32] = Sha256::digest(raw).into();
    let zstd = zstd::bulk::compress(raw, 3)?;
    Ok(PreparedBlob {
        hash,
        zstd,
        raw_len: raw.len() as u64,
        in_file: false,
    })
}

/// Blobs this large or larger are stored as files ([`Store::blob_put`]).
pub const FILE_BLOB_MIN: usize = 1 << 20;

/// The directory of file-backed blobs: `<database file name>.blobs` next to the database.
pub fn blob_dir(db: &Path) -> PathBuf {
    let mut name = db.file_name().unwrap_or_default().to_owned();
    name.push(".blobs");
    db.with_file_name(name)
}

/// Where a file-backed blob lives: its zstd frame, named by the SHA-256 of the raw bytes.
pub fn blob_file(dir: &Path, hash: &[u8; 32]) -> PathBuf {
    dir.join(format!("{}.zst", hex(hash)))
}

/// Writes a blob's zstd frame durably: a temp file of its own, fsync, rename into place, fsync
/// of the directory. Blobs are content-addressed, so a file that already exists for the hash
/// is the same frame and is kept.
fn write_blob_file(dir: &Path, blob: &PreparedBlob) -> Result<(), StoreError> {
    use std::io::Write;
    use std::sync::atomic::{AtomicU64, Ordering};
    static TMP_SEQ: AtomicU64 = AtomicU64::new(0);
    std::fs::create_dir_all(dir)?;
    let path = blob_file(dir, &blob.hash);
    if path.exists() {
        return Ok(());
    }
    // Unique per put: concurrent puts of one blob must not share (and truncate) a temp file.
    let tmp = dir.join(format!(
        ".{}.{}.{}.tmp",
        hex(&blob.hash[..8]),
        std::process::id(),
        TMP_SEQ.fetch_add(1, Ordering::Relaxed)
    ));
    let written = (|| {
        let mut f = std::fs::File::create(&tmp)?;
        f.write_all(&blob.zstd)?;
        f.sync_all()?;
        drop(f);
        // Atomic; replacing a file a concurrent put just placed swaps in identical bytes,
        // and a reader holding the old file still reads a whole frame.
        std::fs::rename(&tmp, &path)
    })();
    let _ = std::fs::remove_file(&tmp);
    written?;
    std::fs::File::open(dir)?.sync_all()?;
    Ok(())
}

/// Removes temp files a crashed [`write_blob_file`] left behind. Only this store's own process
/// writes the directory, so at open every temp file is stale.
fn sweep_blob_temp_files(dir: &Path) {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    for e in entries.flatten() {
        let name = e.file_name();
        let name = name.to_string_lossy();
        if name.starts_with('.') && name.ends_with(".tmp") {
            let _ = std::fs::remove_file(e.path());
        }
    }
}

/// Inverse of [`prepare_blob`]'s compression; `raw_len` bounds the allocation.
pub fn unpack_blob(zstd: &[u8], raw_len: u64) -> Result<Vec<u8>, StoreError> {
    Ok(zstd::bulk::decompress(zstd, raw_len as usize)?)
}

pub fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tables(conn: &Connection) -> Vec<(String, String)> {
        let mut stmt = conn
            .prepare("SELECT name, sql FROM sqlite_schema WHERE type = 'table' ORDER BY name")
            .unwrap();
        stmt.query_map([], |r| Ok((r.get(0)?, r.get(1)?)))
            .unwrap()
            .map(Result::unwrap)
            .collect()
    }

    #[test]
    fn open_creates_every_table_strict_and_is_idempotent() {
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("tandem.db");
        drop(Store::open(&db, StoreOptions::default()).unwrap());
        drop(Store::open(&db, StoreOptions::default()).unwrap());

        let conn = Connection::open(&db).unwrap();
        assert_eq!(
            migrate::schema_version(&conn).unwrap(),
            migrate::MIGRATIONS.len() as u32
        );
        let names: Vec<_> = tables(&conn).iter().map(|(n, _)| n.clone()).collect();
        for want in [
            "events",
            "threads",
            "runs",
            "items",
            "item_chunks",
            "blobs",
            "receipts",
            "outbox",
            "members",
            "invites",
            "accounts",
            "settings",
            "projects",
            "principals",
        ] {
            assert!(
                names.iter().any(|n| n == want),
                "missing table {want}: {names:?}"
            );
        }
        for (name, sql) in tables(&conn) {
            assert!(sql.contains("STRICT"), "{name} is not STRICT");
        }
        let mode: String = conn
            .query_row("PRAGMA journal_mode", [], |r| r.get(0))
            .unwrap();
        assert_eq!(mode, "wal");
    }

    #[test]
    fn strict_tables_reject_wrong_types() {
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("t.db");
        drop(Store::open(&db, StoreOptions::default()).unwrap());
        let conn = Connection::open(&db).unwrap();
        let err = conn.execute(
            "INSERT INTO blobs(hash, zstd, raw_len) VALUES (x'00', x'00', 'not a number')",
            [],
        );
        assert!(err.is_err());
    }

    #[test]
    fn refuses_a_newer_schema() {
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("t.db");
        let conn = Connection::open(&db).unwrap();
        conn.pragma_update(None, "user_version", 999).unwrap();
        drop(conn);
        assert!(matches!(
            Store::open(&db, StoreOptions::default()),
            Err(StoreError::TooNew { found: 999, .. })
        ));
    }

    #[test]
    fn chunk_policy_waits_for_size_or_age() {
        use std::time::Duration;
        let p = ChunkPolicy::default();
        let s = Duration::from_secs;
        assert!(!p.due(0, s(60)), "nothing pending");
        assert!(!p.due(100, s(2)), "small and fresh");
        assert!(
            !p.due(64 * 1024, Duration::from_millis(500)),
            "inside min_interval"
        );
        assert!(
            !p.due(8 * 1024 - 1, s(29)),
            "below min_bytes and younger than max_age"
        );
        assert!(p.due(8 * 1024, s(1)));
        assert!(p.due(1, s(30)), "max_age flushes any remainder");
    }

    #[test]
    fn blobs_are_content_addressed() {
        let raw = b"abc".repeat(1000);
        let b = prepare_blob(&raw).unwrap();
        assert_eq!(b.raw_len, 3000);
        assert!(b.zstd.len() < 100);
        assert_eq!(unpack_blob(&b.zstd, b.raw_len).unwrap(), raw);
        assert_eq!(
            hex(&prepare_blob(b"abc").unwrap().hash),
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );
    }
}
