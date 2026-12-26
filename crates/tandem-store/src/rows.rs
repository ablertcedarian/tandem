//! Conversions between rows and proto types: 16-byte ids, integer codes and the JSON `meta`
//! columns that hold fields no query filters on.

use rusqlite::Row;
use rusqlite::types::ValueRef;
use serde::{Deserialize, Serialize};
use tandem_proto::*;

use crate::StoreError;
use crate::codes::Code;

/// `threads.meta`.
#[derive(Debug, Serialize, Deserialize)]
pub struct ThreadMeta {
    pub selection: Selection,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub worktree: Option<WorktreeInfo>,
    /// The cap a tainted thread keeps (M5 trust).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub taint_cap: Option<TurnCap>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub recap: Option<ThreadRecap>,
}

/// `items.meta`. The author's full attribution lives here; the `author` column keeps only the
/// principal id for filtering.
#[derive(Debug, Serialize, Deserialize)]
pub struct ItemMetaRow {
    pub meta: ItemMeta,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub author: Option<Author>,
}

/// `runs.meta`.
#[derive(Debug, Serialize)]
pub struct RunMeta<'a> {
    pub effective_mode: RuntimeMode,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub outcome: Option<&'a RunOutcome>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub usage: Option<&'a TokenUsage>,
}

/// `accounts.meta`.
#[derive(Debug, Serialize, Deserialize)]
pub struct AccountMeta {
    pub auth: AuthState,
}

pub fn json<T: Serialize>(v: &T) -> Result<Vec<u8>, StoreError> {
    serde_json::to_vec(v).map_err(|e| StoreError::Invalid(format!("unencodable meta: {e}")))
}

pub fn from_json<T: for<'de> Deserialize<'de>>(bytes: &[u8]) -> Result<T, StoreError> {
    serde_json::from_slice(bytes).map_err(|e| StoreError::Corrupt(format!("meta json: {e}")))
}

pub fn ms(v: u64) -> i64 {
    v as i64
}

pub fn opt_ms(v: Option<u64>) -> Option<i64> {
    v.map(ms)
}

/// Reads a 16-byte id column through `parse` (an id type's `from_bytes`).
pub fn id_col<T>(
    row: &Row<'_>,
    idx: usize,
    parse: fn([u8; 16]) -> Result<T, IdError>,
) -> Result<T, StoreError> {
    opt_id_col(row, idx, parse)?.ok_or_else(|| StoreError::Corrupt(format!("null id in col {idx}")))
}

pub fn opt_id_col<T>(
    row: &Row<'_>,
    idx: usize,
    parse: fn([u8; 16]) -> Result<T, IdError>,
) -> Result<Option<T>, StoreError> {
    match row.get_ref(idx)? {
        ValueRef::Null => Ok(None),
        ValueRef::Blob(b) => {
            let bytes: [u8; 16] = b
                .try_into()
                .map_err(|_| StoreError::Corrupt(format!("id of {} bytes", b.len())))?;
            parse(bytes)
                .map(Some)
                .map_err(|e| StoreError::Corrupt(e.to_string()))
        }
        _ => Err(StoreError::Corrupt(format!("id col {idx} is not a blob"))),
    }
}

pub fn code_col<T: Code>(row: &Row<'_>, idx: usize) -> Result<T, StoreError> {
    let c: i64 = row.get(idx)?;
    T::from_code(c).ok_or_else(|| {
        StoreError::Corrupt(format!("unknown {} code {c}", std::any::type_name::<T>()))
    })
}

pub fn u64_col(row: &Row<'_>, idx: usize) -> Result<u64, StoreError> {
    Ok(row.get::<_, i64>(idx)? as u64)
}

pub fn opt_u64_col(row: &Row<'_>, idx: usize) -> Result<Option<u64>, StoreError> {
    Ok(row.get::<_, Option<i64>>(idx)?.map(|v| v as u64))
}

/// Columns: thread_id, project_id, title, head_seq, status, created_ms, updated_ms, pinned_ms,
/// archived_ms, parent_thread_id, tainted, meta.
///
/// The head comes from the log (one seek in `sqlite_autoindex_events_1`), not from
/// `threads.head_seq`: keeping that column current would rewrite the thread's row page on every
/// commit, about one page in six of what a streaming turn writes (docs/perf/store-write-amp.md).
/// The column is only written when the summary itself changes and may lag.
macro_rules! thread_cols {
    () => {
        "thread_id, project_id, title, \
         (SELECT coalesce(max(e.seq), 0) FROM events e WHERE e.thread_id = threads.thread_id), \
         status, created_ms, updated_ms, pinned_ms, archived_ms, parent_thread_id, tainted, meta"
    };
}
pub(crate) use thread_cols;

pub fn thread_summary(row: &Row<'_>) -> Result<ThreadSummary, StoreError> {
    let meta: ThreadMeta = from_json(&row.get::<_, Vec<u8>>(11)?)?;
    Ok(ThreadSummary {
        thread_id: id_col(row, 0, ThreadId::from_bytes)?,
        project_id: opt_id_col(row, 1, ProjectId::from_bytes)?,
        title: row.get(2)?,
        head_seq: Seq(u64_col(row, 3)?),
        status: code_col(row, 4)?,
        selection: meta.selection,
        created_ms: u64_col(row, 5)?,
        updated_ms: u64_col(row, 6)?,
        pinned_ms: opt_u64_col(row, 7)?,
        archived_ms: opt_u64_col(row, 8)?,
        worktree: meta.worktree,
        parent_thread_id: opt_id_col(row, 9, ThreadId::from_bytes)?,
        tainted: row.get::<_, i64>(10)? != 0,
        watchers: 0,
        taint_cap: meta.taint_cap,
        recap: meta.recap,
    })
}

/// Columns: item_id, run_id, ordinal, kind, status, text, text_len, body_blob, meta.
macro_rules! item_cols {
    () => {
        "item_id, run_id, ordinal, kind, status, text, text_len, body_blob, meta"
    };
}
pub(crate) use item_cols;

/// An item row plus the blob holding its body, when the body is not inline.
pub fn item_snapshot(row: &Row<'_>) -> Result<(ItemSnapshot, Option<Vec<u8>>), StoreError> {
    let meta: ItemMetaRow = from_json(&row.get::<_, Vec<u8>>(8)?)?;
    let item = ItemSnapshot {
        item_id: id_col(row, 0, ItemId::from_bytes)?,
        run_id: opt_id_col(row, 1, RunId::from_bytes)?,
        ordinal: u64_col(row, 2)?,
        kind: code_col(row, 3)?,
        status: code_col(row, 4)?,
        author: meta.author,
        meta: meta.meta,
        text: row.get::<_, Option<String>>(5)?.unwrap_or_default(),
        text_len: u64_col(row, 6)?,
    };
    Ok((item, row.get(7)?))
}
