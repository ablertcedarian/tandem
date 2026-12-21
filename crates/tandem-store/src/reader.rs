//! Reader pool: dedicated OS threads, each with its own read-only WAL connection, pulling jobs
//! from one shared queue. WAL readers see the last committed state without blocking the
//! writer, and keeping them off tokio workers means a slow history page never stalls the
//! runtime.

use std::collections::BTreeMap;
use std::io::Read;
use std::path::Path;
use std::thread::JoinHandle;

use crossbeam_channel::Receiver;
use rusqlite::{Connection, OpenFlags, OptionalExtension, params};
use serde_json::Value;
use tandem_proto::*;

use crate::codes::Code;
use crate::codes::{effect_status, receipt_status};
use crate::rows::{
    AccountMeta, from_json, id_col, item_cols, item_snapshot, ms, opt_id_col, opt_u64_col,
    thread_cols, thread_summary, u64_col,
};
use crate::writer::scope_key;
use crate::{
    AccountRow, ChunkWrite, EffectRow, EventsPage, ItemTextSlice, NativeSessionRow, Receipt,
    ShimRow, SnapshotWindow, StoreError, StoreOptions, StoredSnapshot, ThreadListQuery, ThreadPage,
    unpack_blob,
};

pub type Job = Box<dyn FnOnce(&Connection) + Send>;

/// How much of a blob-backed body a snapshot or history page carries inline; the rest is
/// fetched with `item.text`.
pub const BLOB_PREVIEW_BYTES: usize = 4 * 1024;
const DEFAULT_PAGE: u32 = 100;
const MAX_PAGE: u32 = 500;

/// Every reader query, so the plan tests check exactly the SQL that runs.
pub mod sql {
    use super::{item_cols, thread_cols};

    // Thread lists break ties on updated_ms by ascending rowid: the order the indexes already
    // hold entries in, so the hot lists need no sort step. Both list indexes are keyed on
    // `(archived_ms IS NOT NULL)`, so the live and the archived group are each in updated_ms
    // order; lists that include archived threads merge the two (MERGE (UNION ALL)), so they
    // never scan and sort, and compute the head only for the rows they return.
    macro_rules! thread_list {
        ($filter:literal, $archived:literal) => {
            concat!(
                "SELECT ",
                thread_cols!(),
                ", rowid FROM threads WHERE ",
                $filter,
                " AND (archived_ms IS NOT NULL) = ",
                $archived,
                " AND deleted_ms IS NULL AND (updated_ms < ?2 OR (updated_ms = ?2 AND rowid > ?3))"
            )
        };
        ($filter:literal) => {
            concat!(
                thread_list!($filter, "0"),
                " ORDER BY updated_ms DESC, rowid ASC LIMIT ?4"
            )
        };
    }
    macro_rules! thread_list_all {
        ($filter:literal) => {
            concat!(
                thread_list!($filter, "0"),
                " UNION ALL ",
                thread_list!($filter, "1"),
                " ORDER BY 7 DESC, 13 ASC LIMIT ?4"
            )
        };
    }
    pub const THREADS_OF_PROJECT: &str = thread_list!("project_id = ?1");
    pub const THREADS_OF_PROJECT_ALL: &str = thread_list_all!("project_id = ?1");
    pub const THREADS_RECENT: &str = thread_list!("?1 IS NULL");
    pub const THREADS_RECENT_ALL: &str = thread_list_all!("?1 IS NULL");
    pub const THREAD: &str = concat!(
        "SELECT ",
        thread_cols!(),
        " FROM threads WHERE thread_id = ?1 AND deleted_ms IS NULL"
    );
    pub const ITEMS_BEFORE: &str = concat!(
        "SELECT ",
        item_cols!(),
        " FROM items WHERE thread_id = ?1 AND ordinal < ?2 ORDER BY ordinal DESC LIMIT ?3"
    );
    pub const BLOB: &str = "SELECT zstd, raw_len, in_file FROM blobs WHERE hash = ?1";
    pub const EVENTS_AFTER: &str =
        "SELECT payload FROM events WHERE thread_id = ?1 AND seq > ?2 ORDER BY seq LIMIT ?3";
    pub const ITEM_BODY: &str = "SELECT status, text, body_blob FROM items WHERE item_id = ?1";
    pub const ITEM_CHUNKS: &str =
        "SELECT byte_offset, text FROM item_chunks WHERE item_id = ?1 ORDER BY byte_offset";
    /// `kind = 40` (item.started) is spelled out so the planner can use the partial index.
    pub const IN_PROGRESS: &str = "SELECT e.payload FROM events e WHERE e.thread_id = ?1 \
         AND e.kind = 40 AND NOT EXISTS (SELECT 1 FROM items i WHERE i.item_id = e.item_id) \
         AND NOT EXISTS (SELECT 1 FROM rewound_items r WHERE r.item_id = e.item_id) \
         ORDER BY e.seq";
    pub const SETTINGS: &str = "SELECT key, value FROM settings WHERE scope = ?1 AND scope_id = ?2";
    /// Cold (project pickers, thread creation): projects are few, a scan is fine.
    pub const PROJECTS: &str = "SELECT project_id, name, path, created_ms FROM projects \
         WHERE deleted_ms IS NULL ORDER BY created_ms, rowid";
    pub const RECEIPT: &str = "SELECT thread_id, result_seq, status, response, at_ms \
         FROM receipts WHERE principal_id = ?1 AND op_id = ?2";
    /// Newest finished runs first; the usage indicator takes the first that reported usage.
    pub const FORK_ITEMS: &str = concat!(
        "SELECT ",
        item_cols!(),
        " FROM items WHERE thread_id = ?1 AND ordinal < ?2 ORDER BY ordinal"
    );
    pub const RUN_NATIVES: &str = "SELECT run_id, ordinal, status, native_session, native_turn, \
         turn_log FROM runs WHERE thread_id = ?1 ORDER BY ordinal";
    pub const ITEM: &str = concat!(
        "SELECT ",
        item_cols!(),
        " FROM items WHERE item_id = ?1 AND thread_id = ?2"
    );
    pub const LAST_RUNS: &str = "SELECT meta FROM runs WHERE thread_id = ?1 \
         ORDER BY ordinal DESC LIMIT 8";
    /// Palette search over titles, newest first; `?1` is a LIKE pattern. Walks the two
    /// `threads_recent` groups in updated_ms order and merges them, so it stops after `?2`
    /// matches and never sorts; the head is computed for matches only.
    pub const SEARCH_TITLES: &str = concat!(
        "SELECT ",
        thread_cols!(),
        ", rowid FROM threads WHERE (archived_ms IS NOT NULL) = 0 AND deleted_ms IS NULL \
         AND title LIKE ?1 ESCAPE '\\' UNION ALL SELECT ",
        thread_cols!(),
        ", rowid FROM threads WHERE (archived_ms IS NOT NULL) = 1 AND deleted_ms IS NULL \
         AND title LIKE ?1 ESCAPE '\\' ORDER BY 7 DESC, 13 ASC LIMIT ?2"
    );
    /// Palette search over message text, newest first. Bounded by `LIMIT`, not indexed: a
    /// full-text index is a later migration (it needs write-path triggers).
    pub const SEARCH_ITEMS: &str = "SELECT i.thread_id, i.item_id, i.text, t.title \
         FROM items i JOIN threads t ON t.thread_id = i.thread_id \
         WHERE t.deleted_ms IS NULL AND i.kind IN (1, 2, 4, 11) AND i.text LIKE ?1 ESCAPE '\\' \
         ORDER BY i.rowid DESC LIMIT ?2";
    /// One thread's items that mention a pull request link, newest first (by its
    /// `(thread_id, ordinal)` index; the PR panel, not hot).
    pub const PR_MENTIONS: &str = "SELECT text, meta FROM items \
         WHERE thread_id = ?1 AND text LIKE '%/pull/%' ORDER BY ordinal DESC LIMIT ?2";
    /// Not hot: read once at startup by the account manager.
    pub const ACCOUNTS: &str = "SELECT account_id, harness, agent, label, kind, is_default, home, \
         identity, created_ms, meta FROM accounts ORDER BY created_ms, account_id";
    /// Read once per actor load (by primary-key prefix).
    pub const NATIVE_SESSIONS: &str = "SELECT harness, agent, account_id, native_session_id, \
         updated_ms, fork_at FROM native_sessions WHERE thread_id = ?1";
    /// Read once per actor load (by primary key).
    pub const HANDOFF: &str = "SELECT handoff_from FROM thread_handoffs WHERE thread_id = ?1";
    /// Read once at daemon startup.
    pub const SHIMS: &str = "SELECT thread_id, harness, agent, account_id, socket, shim_pid, \
         child_pid, native_session_id, stdout_offset, replay, driver, updated_ms \
         FROM shim_sessions";
    pub const SHIM: &str = "SELECT thread_id, harness, agent, account_id, socket, shim_pid, \
         child_pid, native_session_id, stdout_offset, replay, driver, updated_ms \
         FROM shim_sessions WHERE thread_id = ?1";
    pub const READY_EFFECTS: &str = "SELECT effect_id, thread_id, kind, process_bound, \
         available_ms, payload FROM outbox WHERE status = ?1 AND available_ms <= ?2 \
         ORDER BY available_ms LIMIT ?3";
}

pub fn connect(path: &Path, options: &StoreOptions) -> Result<Connection, StoreError> {
    let conn = Connection::open_with_flags(
        path,
        OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
    )?;
    conn.pragma_update(None, "busy_timeout", 5_000)?;
    conn.pragma_update(None, "cache_size", -i64::from(options.cache_kib))?;
    conn.pragma_update(None, "mmap_size", options.mmap_bytes as i64)?;
    conn.set_prepared_statement_cache_capacity(64);
    Ok(conn)
}

pub fn spawn(index: usize, conn: Connection, rx: Receiver<Job>) -> std::io::Result<JoinHandle<()>> {
    std::thread::Builder::new()
        .name(format!("tandem-store-reader-{index}"))
        .spawn(move || {
            while let Ok(job) = rx.recv() {
                job(&conn);
            }
        })
}

pub fn thread_list(c: &Connection, q: &ThreadListQuery) -> Result<ThreadPage, StoreError> {
    let limit = match q.limit {
        0 => DEFAULT_PAGE,
        n => n.min(MAX_PAGE),
    };
    let (after_ms, after_rowid) = match &q.cursor {
        None => (i64::MAX, i64::MIN),
        Some(c) => parse_cursor(c)?,
    };
    let sql = match (q.project_id.is_some(), q.include_archived) {
        (true, false) => sql::THREADS_OF_PROJECT,
        (true, true) => sql::THREADS_OF_PROJECT_ALL,
        (false, false) => sql::THREADS_RECENT,
        (false, true) => sql::THREADS_RECENT_ALL,
    };
    let mut stmt = c.prepare_cached(sql)?;
    let mut rows = stmt.query(params![
        q.project_id.map(|p| p.to_bytes()),
        after_ms,
        after_rowid,
        i64::from(limit) + 1,
    ])?;
    let mut threads = Vec::new();
    let mut last = None;
    let mut more = false;
    while let Some(row) = rows.next()? {
        if threads.len() == limit as usize {
            more = true;
            break;
        }
        let t = thread_summary(row)?;
        last = Some((t.updated_ms, row.get::<_, i64>(12)?));
        threads.push(t);
    }
    let next_cursor = match (more, last) {
        (true, Some((updated, rowid))) => Some(format!("{updated}:{rowid}")),
        _ => None,
    };
    Ok(ThreadPage {
        threads,
        next_cursor,
    })
}

fn parse_cursor(s: &str) -> Result<(i64, i64), StoreError> {
    let bad = || StoreError::Invalid(format!("bad thread list cursor {s:?}"));
    let (a, b) = s.split_once(':').ok_or_else(bad)?;
    Ok((a.parse().map_err(|_| bad())?, b.parse().map_err(|_| bad())?))
}

pub fn snapshot(
    c: &Connection,
    thread_id: ThreadId,
    window: SnapshotWindow,
) -> Result<Option<StoredSnapshot>, StoreError> {
    let thread = c
        .prepare_cached(sql::THREAD)?
        .query_row([thread_id.to_bytes()], |row| Ok(thread_summary(row)))
        .optional()?
        .transpose()?;
    let Some(thread) = thread else {
        return Ok(None);
    };
    let (items, has_more_before) = items_before(
        c,
        thread_id,
        u64::MAX,
        window.max_items.max(1),
        window.max_bytes,
    )?;
    Ok(Some(StoredSnapshot {
        head_seq: thread.head_seq,
        thread,
        items,
        has_more_before,
    }))
}

pub fn history(
    c: &Connection,
    thread_id: ThreadId,
    before_ordinal: u64,
    limit: u32,
) -> Result<(Vec<ItemSnapshot>, bool), StoreError> {
    let limit = match limit {
        0 => DEFAULT_PAGE,
        n => n.min(MAX_PAGE),
    };
    items_before(c, thread_id, before_ordinal, limit, u64::MAX)
}

/// The newest items below `before`, oldest first, bounded by count and by text bytes (always at
/// least one item, so a single huge item still pages).
fn items_before(
    c: &Connection,
    thread_id: ThreadId,
    before: u64,
    max_items: u32,
    max_bytes: u64,
) -> Result<(Vec<ItemSnapshot>, bool), StoreError> {
    let mut stmt = c.prepare_cached(sql::ITEMS_BEFORE)?;
    let mut rows = stmt.query(params![
        thread_id.to_bytes(),
        before.min(i64::MAX as u64) as i64,
        i64::from(max_items) + 1,
    ])?;
    let mut items = Vec::new();
    let mut bytes = 0u64;
    let mut more = false;
    while let Some(row) = rows.next()? {
        if items.len() == max_items as usize || (!items.is_empty() && bytes >= max_bytes) {
            more = true;
            break;
        }
        let (mut item, blob) = item_snapshot(row)?;
        if let Some(hash) = blob {
            item.text = blob_preview(c, &hash)?;
        }
        bytes += item.text.len() as u64;
        items.push(item);
    }
    items.reverse();
    Ok((items, more))
}

/// The first [`BLOB_PREVIEW_BYTES`] of a blob, cut back to a char boundary. Streams the zstd
/// frame so a multi-megabyte body is not inflated just to show its head.
fn blob_preview(c: &Connection, hash: &[u8]) -> Result<String, StoreError> {
    let Some((zstd, _)) = blob_row(c, hash)? else {
        return Err(StoreError::Corrupt(format!(
            "item body blob {} is missing",
            crate::hex(hash)
        )));
    };
    let mut head = Vec::with_capacity(BLOB_PREVIEW_BYTES);
    zstd::stream::read::Decoder::new(zstd.as_slice())?
        .take(BLOB_PREVIEW_BYTES as u64)
        .read_to_end(&mut head)?;
    Ok(match String::from_utf8(head) {
        Ok(s) => s,
        Err(e) => {
            let valid = e.utf8_error().valid_up_to();
            let mut bytes = e.into_bytes();
            bytes.truncate(valid);
            String::from_utf8(bytes).unwrap_or_default()
        }
    })
}

/// A blob's zstd frame and raw length; a file-backed blob is read from the blob directory next
/// to the database ([`crate::blob_dir`]).
fn blob_row(c: &Connection, hash: &[u8]) -> Result<Option<(Vec<u8>, u64)>, StoreError> {
    let row = c
        .prepare_cached(sql::BLOB)?
        .query_row([hash], |r| {
            Ok((
                r.get::<_, Vec<u8>>(0)?,
                r.get::<_, i64>(1)? as u64,
                r.get::<_, bool>(2)?,
            ))
        })
        .optional()?;
    let Some((zstd, raw_len, in_file)) = row else {
        return Ok(None);
    };
    if !in_file {
        return Ok(Some((zstd, raw_len)));
    }
    let hash: [u8; 32] = hash
        .try_into()
        .map_err(|_| StoreError::Corrupt("blob hash is not 32 bytes".into()))?;
    let db = c
        .path()
        .filter(|p| !p.is_empty())
        .ok_or_else(|| StoreError::Corrupt("file-backed blob in an unnamed database".into()))?;
    let path = crate::blob_file(&crate::blob_dir(Path::new(db)), &hash);
    match std::fs::read(&path) {
        Ok(zstd) => Ok(Some((zstd, raw_len))),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Err(StoreError::Corrupt(format!(
            "blob file {} is missing",
            path.display()
        ))),
        Err(e) => Err(e.into()),
    }
}

pub fn blob_size(c: &Connection, hash: &[u8; 32]) -> Result<Option<u64>, StoreError> {
    Ok(
        c.prepare_cached("SELECT raw_len FROM blobs WHERE hash = ?1")?
            .query_row([hash.as_slice()], |r| r.get::<_, i64>(0))
            .optional()?
            .map(|n| n as u64),
    )
}

pub fn blob_get(c: &Connection, hash: &[u8; 32]) -> Result<Option<Vec<u8>>, StoreError> {
    blob_row(c, hash)?
        .map(|(zstd, raw_len)| unpack_blob(&zstd, raw_len))
        .transpose()
}

pub fn events_after(
    c: &Connection,
    thread_id: ThreadId,
    after: Seq,
    limit: u32,
    max_bytes: usize,
) -> Result<EventsPage, StoreError> {
    let limit = limit.max(1);
    let mut stmt = c.prepare_cached(sql::EVENTS_AFTER)?;
    let mut rows = stmt.query(params![
        thread_id.to_bytes(),
        ms(after.0),
        i64::from(limit) + 1
    ])?;
    let mut events = Vec::new();
    let mut bytes = 0usize;
    let mut more = false;
    while let Some(row) = rows.next()? {
        if events.len() == limit as usize || (!events.is_empty() && bytes >= max_bytes) {
            more = true;
            break;
        }
        let payload = row.get_ref(0)?.as_blob().map_err(rusqlite::Error::from)?;
        bytes += payload.len();
        events.push(
            codec::decode::<EventEnvelope>(payload)
                .map_err(|e| StoreError::Corrupt(format!("event payload: {e}")))?,
        );
    }
    Ok(EventsPage { events, more })
}

pub fn item_text(
    c: &Connection,
    item_id: ItemId,
    from: u64,
) -> Result<Option<ItemTextSlice>, StoreError> {
    let row = c
        .prepare_cached(sql::ITEM_BODY)?
        .query_row([item_id.to_bytes()], |r| {
            Ok((
                r.get::<_, i64>(0)?,
                r.get::<_, Option<String>>(1)?,
                r.get::<_, Option<Vec<u8>>>(2)?,
            ))
        })
        .optional()?;
    let (text, complete) = match row {
        Some((status, text, blob)) => {
            let text = match blob {
                Some(hash) => {
                    let (zstd, raw_len) = blob_row(c, &hash)?.ok_or_else(|| {
                        StoreError::Corrupt(format!("item {item_id} body blob is missing"))
                    })?;
                    String::from_utf8(unpack_blob(&zstd, raw_len)?)
                        .map_err(|_| StoreError::Corrupt(format!("item {item_id} body utf-8")))?
                }
                None => text.unwrap_or_default(),
            };
            let in_progress = status == crate::codes::Code::code(ItemStatus::InProgress);
            (text, !in_progress)
        }
        None => {
            let chunks = item_chunks(c, item_id)?;
            if chunks.is_empty() {
                return Ok(None);
            }
            (contiguous(&chunks), false)
        }
    };
    let text_len = text.len() as u64;
    let from = from.min(text_len) as usize;
    if !text.is_char_boundary(from) {
        return Err(StoreError::Invalid(format!(
            "offset {from} of item {item_id} is inside a UTF-8 sequence"
        )));
    }
    Ok(Some(ItemTextSlice {
        text: text[from..].to_owned(),
        text_len,
        complete,
    }))
}

pub fn item_chunks(c: &Connection, item_id: ItemId) -> Result<Vec<ChunkWrite>, StoreError> {
    let mut stmt = c.prepare_cached(sql::ITEM_CHUNKS)?;
    let rows = stmt.query_map([item_id.to_bytes()], |r| {
        Ok(ChunkWrite {
            item_id,
            offset: r.get::<_, i64>(0)? as u64,
            text: r.get(1)?,
        })
    })?;
    Ok(rows.collect::<Result<_, _>>()?)
}

/// The text chunks hold without a hole, starting at offset 0. Overlaps (a chunk re-flushed with
/// a different boundary) contribute only their new tail; a gap ends the text, since bytes after
/// it were never durable in order.
fn contiguous(chunks: &[ChunkWrite]) -> String {
    let mut text = String::new();
    for chunk in chunks {
        let len = text.len() as u64;
        let end = chunk.offset + chunk.text.len() as u64;
        if chunk.offset > len {
            break;
        }
        if end <= len {
            continue;
        }
        let skip = (len - chunk.offset) as usize;
        match chunk.text.get(skip..) {
            Some(tail) => text.push_str(tail),
            None => break,
        }
    }
    text
}

pub fn in_progress_items(
    c: &Connection,
    thread_id: ThreadId,
) -> Result<Vec<ItemSnapshot>, StoreError> {
    let mut stmt = c.prepare_cached(sql::IN_PROGRESS)?;
    let payloads: Vec<Vec<u8>> = stmt
        .query_map([thread_id.to_bytes()], |r| r.get(0))?
        .collect::<Result<_, _>>()?;
    let mut items = Vec::with_capacity(payloads.len());
    for payload in payloads {
        let env: EventEnvelope = codec::decode(&payload)
            .map_err(|e| StoreError::Corrupt(format!("event payload: {e}")))?;
        let Event::ItemStarted {
            item_id,
            run_id,
            ordinal,
            kind,
            meta,
        } = env.event
        else {
            return Err(StoreError::Corrupt(format!(
                "kind 40 event is {}",
                env.event.type_name()
            )));
        };
        let text = contiguous(&item_chunks(c, item_id)?);
        items.push(ItemSnapshot {
            item_id,
            run_id,
            ordinal,
            kind,
            status: ItemStatus::InProgress,
            author: env.author,
            meta,
            text_len: text.len() as u64,
            text,
        });
    }
    Ok(items)
}

pub fn settings(
    c: &Connection,
    scope: &SettingsScope,
) -> Result<BTreeMap<String, Value>, StoreError> {
    let (scope, scope_id) = scope_key(scope);
    let mut stmt = c.prepare_cached(sql::SETTINGS)?;
    let mut rows = stmt.query(params![scope, scope_id])?;
    let mut out = BTreeMap::new();
    while let Some(row) = rows.next()? {
        let key: String = row.get(0)?;
        let value = serde_json::from_str(row.get_ref(1)?.as_str().map_err(rusqlite::Error::from)?)
            .map_err(|e| StoreError::Corrupt(format!("setting {key}: {e}")))?;
        out.insert(key, value);
    }
    Ok(out)
}

/// Every project not deleted, oldest first.
pub fn projects(c: &Connection) -> Result<Vec<ProjectInfo>, StoreError> {
    let mut stmt = c.prepare_cached(sql::PROJECTS)?;
    let mut rows = stmt.query([])?;
    let mut out = Vec::new();
    while let Some(row) = rows.next()? {
        out.push(ProjectInfo {
            project_id: id_col(row, 0, ProjectId::from_bytes)?,
            name: row.get(1)?,
            path: row.get(2)?,
            created_ms: u64_col(row, 3)?,
        });
    }
    Ok(out)
}

/// Shared with the writer, which checks for a receipt inside the transaction that would add
/// one.
pub fn receipt(
    c: &Connection,
    principal_id: PrincipalId,
    op_id: OpId,
) -> Result<Option<Receipt>, StoreError> {
    let mut stmt = c.prepare_cached(sql::RECEIPT)?;
    let mut rows = stmt.query(params![principal_id.to_bytes(), op_id.to_bytes()])?;
    let Some(row) = rows.next()? else {
        return Ok(None);
    };
    Ok(Some(Receipt {
        principal_id,
        op_id,
        thread_id: opt_id_col(row, 0, ThreadId::from_bytes)?,
        result_seq: opt_u64_col(row, 1)?.map(Seq),
        ok: row.get::<_, i64>(2)? == receipt_status::OK,
        response: row.get::<_, Option<Vec<u8>>>(3)?.unwrap_or_default(),
        at_ms: u64_col(row, 4)?,
    }))
}

/// Every stored account, oldest first.
pub fn accounts(c: &Connection) -> Result<Vec<AccountRow>, StoreError> {
    let mut stmt = c.prepare_cached(sql::ACCOUNTS)?;
    let mut rows = stmt.query([])?;
    let mut out = Vec::new();
    while let Some(row) = rows.next()? {
        let harness_code: i64 = row.get(1)?;
        let kind_code: i64 = row.get(4)?;
        let meta: AccountMeta = from_json(&row.get::<_, Vec<u8>>(9)?)?;
        out.push(AccountRow {
            info: AccountInfo {
                account_id: id_col(row, 0, AccountId::from_bytes)?,
                harness: HarnessRef {
                    kind: HarnessKind::from_code(harness_code).ok_or_else(|| {
                        StoreError::Corrupt(format!("account harness code {harness_code}"))
                    })?,
                    agent: row.get(2)?,
                },
                label: row.get(3)?,
                kind: AccountKind::from_code(kind_code)
                    .ok_or_else(|| StoreError::Corrupt(format!("account kind code {kind_code}")))?,
                auth: meta.auth,
                identity: row.get(7)?,
                is_default: row.get(5)?,
            },
            home: row.get(6)?,
            created_ms: u64_col(row, 8)?,
        });
    }
    Ok(out)
}

pub fn ready_effects(
    c: &Connection,
    now_ms: u64,
    limit: u32,
) -> Result<Vec<EffectRow>, StoreError> {
    let mut stmt = c.prepare_cached(sql::READY_EFFECTS)?;
    let mut rows = stmt.query(params![
        effect_status::PENDING,
        ms(now_ms),
        i64::from(limit.max(1))
    ])?;
    let mut out = Vec::new();
    while let Some(row) = rows.next()? {
        let effect_id: Vec<u8> = row.get(0)?;
        out.push(EffectRow {
            effect_id: effect_id
                .try_into()
                .map_err(|_| StoreError::Corrupt("effect id length".into()))?,
            thread_id: id_col(row, 1, ThreadId::from_bytes)?,
            kind: row.get(2)?,
            process_bound: row.get(3)?,
            available_ms: u64_col(row, 4)?,
            payload: row.get(5)?,
        });
    }
    Ok(out)
}

fn harness_ref(code: i64, agent: String) -> Result<HarnessRef, StoreError> {
    Ok(HarnessRef {
        kind: HarnessKind::from_code(code)
            .ok_or_else(|| StoreError::Corrupt(format!("harness code {code}")))?,
        agent: (!agent.is_empty()).then_some(agent),
    })
}

/// The thread's native session ids, one per harness/account.
pub fn native_sessions(
    c: &Connection,
    thread_id: ThreadId,
) -> Result<Vec<NativeSessionRow>, StoreError> {
    let mut stmt = c.prepare_cached(sql::NATIVE_SESSIONS)?;
    let mut rows = stmt.query([thread_id.to_bytes()])?;
    let mut out = Vec::new();
    while let Some(row) = rows.next()? {
        out.push(NativeSessionRow {
            thread_id,
            harness: harness_ref(row.get(0)?, row.get(1)?)?,
            account_id: id_col(row, 2, AccountId::from_bytes)?,
            native_session_id: row.get(3)?,
            updated_ms: u64_col(row, 4)?,
            fork_at: row.get(5)?,
        });
    }
    Ok(out)
}

/// The thread's finished items below `before`, oldest first, with full rows (a body in a blob
/// stays there: `thread.fork` points its copy at the same blob).
pub fn fork_items(
    c: &Connection,
    thread_id: ThreadId,
    before: u64,
) -> Result<Vec<crate::StoredItem>, StoreError> {
    let mut stmt = c.prepare_cached(sql::FORK_ITEMS)?;
    let mut rows = stmt.query(params![
        thread_id.to_bytes(),
        before.min(i64::MAX as u64) as i64
    ])?;
    let mut out = Vec::new();
    while let Some(row) = rows.next()? {
        let (item, blob) = item_snapshot(row)?;
        if item.status == ItemStatus::InProgress {
            continue;
        }
        let body_blob = match blob {
            Some(b) => Some(<[u8; 32]>::try_from(b.as_slice()).map_err(|_| {
                StoreError::Corrupt(format!("item {} has a malformed blob hash", item.item_id))
            })?),
            None => None,
        };
        out.push(crate::StoredItem { item, body_blob });
    }
    Ok(out)
}

/// One finished item of the thread, with its full row (`thread.rewind`).
pub fn item(
    c: &Connection,
    thread_id: ThreadId,
    item_id: ItemId,
) -> Result<Option<crate::StoredItem>, StoreError> {
    let mut stmt = c.prepare_cached(sql::ITEM)?;
    let mut rows = stmt.query(params![item_id.to_bytes(), thread_id.to_bytes()])?;
    let Some(row) = rows.next()? else {
        return Ok(None);
    };
    let (item, blob) = item_snapshot(row)?;
    if item.status == ItemStatus::InProgress {
        return Ok(None);
    }
    let body_blob = match blob {
        Some(b) => Some(<[u8; 32]>::try_from(b.as_slice()).map_err(|_| {
            StoreError::Corrupt(format!("item {} has a malformed blob hash", item.item_id))
        })?),
        None => None,
    };
    Ok(Some(crate::StoredItem { item, body_blob }))
}

/// The thread's runs, oldest first, with where each ended in its harness conversation.
pub fn run_natives(
    c: &Connection,
    thread_id: ThreadId,
) -> Result<Vec<crate::RunNativeRow>, StoreError> {
    let mut stmt = c.prepare_cached(sql::RUN_NATIVES)?;
    let mut rows = stmt.query([thread_id.to_bytes()])?;
    let mut out = Vec::new();
    while let Some(row) = rows.next()? {
        out.push(crate::RunNativeRow {
            run_id: id_col(row, 0, RunId::from_bytes)?,
            ordinal: u64_col(row, 1)?,
            running: row.get::<_, i64>(2)? == crate::codes::run_status::RUNNING,
            native_session: row.get(3)?,
            native_turn: row.get(4)?,
            turn_log: match row.get::<_, Option<String>>(5)? {
                Some(s) => Some(
                    serde_json::from_str(&s)
                        .map_err(|e| StoreError::Corrupt(format!("run turn log json: {e}")))?,
                ),
                None => None,
            },
        });
    }
    Ok(out)
}

/// The portable handoff the thread's next fresh session gets, if a switch left one pending.
pub fn handoff(c: &Connection, thread_id: ThreadId) -> Result<Option<String>, StoreError> {
    Ok(c.prepare_cached(sql::HANDOFF)?
        .query_row([thread_id.to_bytes()], |r| r.get(0))
        .optional()?)
}

fn shim_row(row: &rusqlite::Row<'_>) -> Result<ShimRow, StoreError> {
    Ok(ShimRow {
        thread_id: id_col(row, 0, ThreadId::from_bytes)?,
        harness: harness_ref(row.get(1)?, row.get(2)?)?,
        account_id: id_col(row, 3, AccountId::from_bytes)?,
        socket: row.get(4)?,
        shim_pid: u32::try_from(row.get::<_, i64>(5)?).unwrap_or(0),
        child_pid: u32::try_from(row.get::<_, i64>(6)?).unwrap_or(0),
        native_session_id: row.get(7)?,
        stdout_offset: u64_col(row, 8)?,
        replay: crate::rows::from_json(&row.get::<_, Vec<u8>>(9)?)?,
        driver: crate::rows::from_json(&row.get::<_, Vec<u8>>(10)?)?,
        updated_ms: u64_col(row, 11)?,
    })
}

/// Every shim-held session record (daemon startup).
pub fn shims(c: &Connection) -> Result<Vec<ShimRow>, StoreError> {
    let mut stmt = c.prepare_cached(sql::SHIMS)?;
    let mut rows = stmt.query([])?;
    let mut out = Vec::new();
    while let Some(row) = rows.next()? {
        out.push(shim_row(row)?);
    }
    Ok(out)
}

/// The thread's shim record, if its session runs under a shim.
pub fn shim(c: &Connection, thread_id: ThreadId) -> Result<Option<ShimRow>, StoreError> {
    let mut stmt = c.prepare_cached(sql::SHIM)?;
    let mut rows = stmt.query([thread_id.to_bytes()])?;
    match rows.next()? {
        Some(row) => Ok(Some(shim_row(row)?)),
        None => Ok(None),
    }
}

/// Latest token usage recorded on one of the thread's newest runs.
pub fn last_run_usage(
    c: &Connection,
    thread_id: ThreadId,
) -> Result<Option<TokenUsage>, StoreError> {
    #[derive(serde::Deserialize)]
    struct Meta {
        #[serde(default)]
        usage: Option<TokenUsage>,
    }
    let mut stmt = c.prepare_cached(sql::LAST_RUNS)?;
    let mut rows = stmt.query(params![thread_id.to_bytes()])?;
    while let Some(row) = rows.next()? {
        let meta: Meta = crate::rows::from_json(&row.get::<_, Vec<u8>>(0)?)?;
        if meta.usage.is_some() {
            return Ok(meta.usage);
        }
    }
    Ok(None)
}

/// How the thread's newest run ended (`None`: no run yet, or it is still running).
pub fn last_run_outcome(
    c: &Connection,
    thread_id: ThreadId,
) -> Result<Option<RunOutcome>, StoreError> {
    #[derive(serde::Deserialize)]
    struct Meta {
        #[serde(default)]
        outcome: Option<RunOutcome>,
    }
    let mut stmt = c.prepare_cached(sql::LAST_RUNS)?;
    let mut rows = stmt.query(params![thread_id.to_bytes()])?;
    match rows.next()? {
        Some(row) => Ok(crate::rows::from_json::<Meta>(&row.get::<_, Vec<u8>>(0)?)?.outcome),
        None => Ok(None),
    }
}

/// Escapes `%`, `_` and `\` for a `LIKE ... ESCAPE '\'` pattern and wraps it in wildcards.
pub fn like_pattern(query: &str) -> String {
    let mut p = String::with_capacity(query.len() + 2);
    p.push('%');
    for c in query.chars() {
        if matches!(c, '%' | '_' | '\\') {
            p.push('\\');
        }
        p.push(c);
    }
    p.push('%');
    p
}

/// About 120 bytes of `text` around the first case-insensitive match of `query`, on char
/// boundaries, with an ellipsis where it was cut.
pub fn snippet(text: &str, query: &str) -> String {
    const SPAN: usize = 120;
    let lower = text.to_lowercase();
    let at = if lower.len() == text.len() {
        lower.find(&query.to_lowercase()).unwrap_or(0)
    } else {
        0 // lowercasing changed byte lengths; positions would not line up
    };
    let mut start = at.saturating_sub(SPAN / 3);
    while !text.is_char_boundary(start) {
        start -= 1;
    }
    let mut end = (start + SPAN).min(text.len());
    while !text.is_char_boundary(end) {
        end -= 1;
    }
    let mut out = String::new();
    if start > 0 {
        out.push('…');
    }
    out.push_str(&text[start..end].replace(['\n', '\r'], " "));
    if end < text.len() {
        out.push('…');
    }
    out
}

/// Thread titles first, then message text, `limit` hits in all (SPEC §14 palette).
pub fn search(c: &Connection, query: &str, limit: u32) -> Result<Vec<SearchHit>, StoreError> {
    let query = query.trim();
    if query.is_empty() {
        return Ok(Vec::new());
    }
    let pattern = like_pattern(query);
    let limit = limit.clamp(1, MAX_PAGE);
    let mut hits = Vec::new();
    let mut stmt = c.prepare_cached(sql::SEARCH_TITLES)?;
    let mut rows = stmt.query(params![pattern, limit])?;
    while let Some(row) = rows.next()? {
        let t = thread_summary(row)?;
        hits.push(SearchHit {
            thread_id: t.thread_id,
            item_id: None,
            snippet: t.title.clone(),
            title: t.title,
        });
    }
    let left = limit as usize - hits.len().min(limit as usize);
    if left > 0 {
        let mut stmt = c.prepare_cached(sql::SEARCH_ITEMS)?;
        let mut rows = stmt.query(params![pattern, left as u32])?;
        while let Some(row) = rows.next()? {
            let text: String = row.get(2)?;
            hits.push(SearchHit {
                thread_id: id_col(row, 0, ThreadId::from_bytes)?,
                item_id: Some(id_col(row, 1, ItemId::from_bytes)?),
                title: row.get(3)?,
                snippet: snippet(&text, query),
            });
        }
    }
    Ok(hits)
}

/// `(text, meta)` of the thread's newest items whose text has a `/pull/` link.
pub fn pr_mentions(
    c: &Connection,
    thread_id: ThreadId,
    limit: u32,
) -> Result<Vec<(String, String)>, StoreError> {
    let mut stmt = c.prepare_cached(sql::PR_MENTIONS)?;
    let mut rows = stmt.query(params![thread_id.to_bytes(), limit])?;
    let mut out = Vec::new();
    while let Some(row) = rows.next()? {
        let text: Option<String> = row.get(0)?;
        let meta: Vec<u8> = row.get(1)?;
        out.push((
            text.unwrap_or_default(),
            String::from_utf8_lossy(&meta).into_owned(),
        ));
    }
    Ok(out)
}

#[cfg(test)]
mod plan_tests {
    use super::sql;
    use crate::writer::{DELETE_CHUNKS, HEAD_SEQ};
    use crate::{Store, StoreOptions};
    use rusqlite::Connection;

    fn plan(conn: &Connection, sql: &str) -> Vec<String> {
        let mut stmt = conn.prepare(&format!("EXPLAIN QUERY PLAN {sql}")).unwrap();
        let nulls = vec![rusqlite::types::Null; stmt.parameter_count()];
        stmt.query_map(rusqlite::params_from_iter(nulls), |r| r.get::<_, String>(3))
            .unwrap()
            .map(Result::unwrap)
            .collect()
    }

    /// Every hot query must reach its rows through an index: no full scans and no sort steps,
    /// whatever the table size. A plan regression (a dropped index, a reworded WHERE) fails here
    /// instead of showing up as a slow thread switch.
    #[test]
    fn hot_queries_search_an_index() {
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("t.db");
        drop(Store::open(&db, StoreOptions::default()).unwrap());
        let conn = Connection::open(&db).unwrap();
        let hot = [
            (
                "thread list (project)",
                sql::THREADS_OF_PROJECT,
                "threads_list (project_id=? AND <expr>=? AND updated_ms<?)",
            ),
            (
                "thread list (all)",
                sql::THREADS_RECENT,
                "threads_recent (<expr>=? AND updated_ms<?)",
            ),
            (
                "thread list (all, with archived)",
                sql::THREADS_RECENT_ALL,
                "threads_recent (<expr>=? AND updated_ms<?)",
            ),
            (
                "thread list (project, with archived)",
                sql::THREADS_OF_PROJECT_ALL,
                "threads_list (project_id=? AND <expr>=? AND updated_ms<?)",
            ),
            (
                "title search",
                sql::SEARCH_TITLES,
                "threads_recent (<expr>=?)",
            ),
            (
                "thread",
                sql::THREAD,
                "sqlite_autoindex_threads_1 (thread_id=?)",
            ),
            (
                "snapshot/history items",
                sql::ITEMS_BEFORE,
                "sqlite_autoindex_items_2 (thread_id=? AND ordinal<?)",
            ),
            (
                "events after",
                sql::EVENTS_AFTER,
                "sqlite_autoindex_events_1 (thread_id=? AND seq>?)",
            ),
            (
                "item text",
                sql::ITEM_BODY,
                "sqlite_autoindex_items_1 (item_id=?)",
            ),
            ("item chunks", sql::ITEM_CHUNKS, "PRIMARY KEY"),
            ("in-progress items", sql::IN_PROGRESS, "events_item_started"),
            ("settings", sql::SETTINGS, "PRIMARY KEY"),
            ("receipt", sql::RECEIPT, "PRIMARY KEY"),
            ("ready effects", sql::READY_EFFECTS, "outbox_ready"),
            (
                "last runs",
                sql::LAST_RUNS,
                "sqlite_autoindex_runs_2 (thread_id=?)",
            ),
            ("blob", sql::BLOB, "sqlite_autoindex_blobs_1 (hash=?)"),
            (
                "head seq",
                HEAD_SEQ,
                "sqlite_autoindex_events_1 (thread_id=?)",
            ),
            ("delete chunks", DELETE_CHUNKS, "PRIMARY KEY"),
            // Read on every actor load (session durability, migrations 0004 and 0006).
            ("native sessions", sql::NATIVE_SESSIONS, "PRIMARY KEY"),
            ("pending handoff", sql::HANDOFF, "PRIMARY KEY"),
            (
                "shim record",
                sql::SHIM,
                "sqlite_autoindex_shim_sessions_1 (thread_id=?)",
            ),
        ];
        for (name, sql, index) in hot {
            let plan = plan(&conn, sql);
            let text = plan.join(" | ");
            assert!(
                plan.iter()
                    .any(|l| l.starts_with("SEARCH") && l.contains("USING") && l.contains(index)),
                "{name}: expected SEARCH ... USING {index}, got: {text}"
            );
            assert!(
                !plan.iter().any(|l| l.starts_with("SCAN")),
                "{name}: full scan in plan: {text}"
            );
            assert!(
                !text.contains("TEMP B-TREE"),
                "{name}: sort step in plan: {text}"
            );
        }
    }
}

/// Thread-list and title-search cost at 5k threads x 200 events, before (0003 indexes and the
/// old SQL) and after (0005): `cargo test --release -p tandem-store --lib list_cost --
/// --ignored --nocapture`. Numbers in docs/perf/integration-perf.md.
#[cfg(test)]
mod list_cost {
    use super::sql;
    use crate::migrate::MIGRATIONS;
    use rusqlite::{Connection, params};
    use std::time::Instant;

    const OLD_RECENT_ALL: &str = concat!(
        "SELECT ",
        super::thread_cols!(),
        ", rowid FROM threads WHERE ?1 IS NULL AND deleted_ms IS NULL AND (updated_ms < ?2 OR \
         (updated_ms = ?2 AND rowid > ?3)) ORDER BY updated_ms DESC, rowid ASC LIMIT ?4"
    );
    const OLD_PROJECT_ALL: &str = concat!(
        "SELECT ",
        super::thread_cols!(),
        ", rowid FROM threads WHERE project_id = ?1 AND deleted_ms IS NULL AND (updated_ms < ?2 \
         OR (updated_ms = ?2 AND rowid > ?3)) ORDER BY updated_ms DESC, rowid ASC LIMIT ?4"
    );
    const OLD_SEARCH: &str = concat!(
        "SELECT ",
        super::thread_cols!(),
        " FROM threads WHERE deleted_ms IS NULL AND title LIKE ?1 ESCAPE '\\' \
         ORDER BY updated_ms DESC LIMIT ?2"
    );

    fn build(path: &std::path::Path, migrations: usize, threads: u32, events: u32) -> Connection {
        let mut c = Connection::open(path).unwrap();
        c.pragma_update(None, "page_size", 1024).unwrap();
        c.pragma_update(None, "journal_mode", "WAL").unwrap();
        for m in &MIGRATIONS[..migrations] {
            c.execute_batch(m).unwrap();
        }
        let tx = c.transaction().unwrap();
        {
            let mut t = tx
                .prepare(
                    "INSERT INTO threads(thread_id, project_id, title, head_seq, status, harness, \
                     created_ms, updated_ms, archived_ms, meta) VALUES (?1, ?2, ?3, 0, 0, 0, ?4, ?4, ?5, x'7b7d')",
                )
                .unwrap();
            let mut e = tx
                .prepare(
                    "INSERT INTO events(thread_id, seq, kind, at_ms, payload) VALUES (?1, ?2, 1, 0, zeroblob(120))",
                )
                .unwrap();
            for i in 0..threads {
                let id = (u128::from(i) + 1).to_be_bytes();
                let project = (u128::from(i % 50) + 1_000_000).to_be_bytes();
                // Every fifth thread archived; updated times interleave the two groups.
                let archived = (i % 5 == 0).then_some(i64::from(i) * 7 + 3);
                t.execute(params![
                    &id[..],
                    &project[..],
                    format!("thread {i}"),
                    i64::from(i) * 10,
                    archived
                ])
                .unwrap();
                for s in 1..=events {
                    e.execute(params![&id[..], s]).unwrap();
                }
            }
        }
        tx.commit().unwrap();
        c.execute_batch("ANALYZE").unwrap();
        c
    }

    fn time(c: &Connection, sql: &str, params: &[&dyn rusqlite::ToSql]) -> (f64, usize) {
        let mut stmt = c.prepare(sql).unwrap();
        let mut v = Vec::new();
        let mut n = 0;
        for _ in 0..40 {
            let t = Instant::now();
            let mut rows = stmt.query(params).unwrap();
            n = 0;
            while let Some(r) = rows.next().unwrap() {
                let _: i64 = r.get(3).unwrap();
                n += 1;
            }
            v.push(t.elapsed().as_secs_f64() * 1e3);
        }
        v.sort_by(f64::total_cmp);
        (v[20], n)
    }

    #[test]
    #[ignore]
    fn list_cost_at_5k_threads() {
        let dir = tempfile::tempdir().unwrap();
        let old = build(&dir.path().join("old.db"), 3, 5_000, 200);
        let new = build(&dir.path().join("new.db"), MIGRATIONS.len(), 5_000, 200);
        let project = (1_000_000u128 + 7).to_be_bytes();
        let p = &project[..];
        let cases: [(&str, &str, &str, Vec<&dyn rusqlite::ToSql>); 5] = [
            (
                "recent, with archived (first page)",
                OLD_RECENT_ALL,
                sql::THREADS_RECENT_ALL,
                vec![&rusqlite::types::Null, &i64::MAX, &i64::MIN, &101i64],
            ),
            (
                "project, with archived (first page)",
                OLD_PROJECT_ALL,
                sql::THREADS_OF_PROJECT_ALL,
                vec![&p, &i64::MAX, &i64::MIN, &101i64],
            ),
            (
                "title search, many matches",
                OLD_SEARCH,
                sql::SEARCH_TITLES,
                vec![&"%thread 1%", &20i64],
            ),
            (
                "title search, one match",
                OLD_SEARCH,
                sql::SEARCH_TITLES,
                vec![&"%thread 4321%", &20i64],
            ),
            (
                "title search, no match",
                OLD_SEARCH,
                sql::SEARCH_TITLES,
                vec![&"%nothing%", &20i64],
            ),
        ];
        for (name, before, after, params) in cases {
            let (b, nb) = time(&old, before, &params);
            let (a, na) = time(&new, after, &params);
            assert_eq!(nb, na, "{name}: same rows");
            eprintln!("{name}: {nb} rows, before p50 {b:.3} ms, after p50 {a:.3} ms");
        }
        // Same order as before, including ties and the archived group.
        let collect = |c: &Connection, sql: &str| -> Vec<Vec<u8>> {
            let mut stmt = c.prepare(sql).unwrap();
            stmt.query_map(
                params![rusqlite::types::Null, i64::MAX, i64::MIN, 6_000],
                |r| r.get(0),
            )
            .unwrap()
            .map(Result::unwrap)
            .collect()
        };
        assert_eq!(
            collect(&old, OLD_RECENT_ALL),
            collect(&new, sql::THREADS_RECENT_ALL)
        );
    }
}
