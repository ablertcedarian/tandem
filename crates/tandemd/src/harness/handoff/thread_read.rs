//! The `thread_read` tool (SPEC §5, §7, §10.5): how an agent reads thread history a handoff
//! left out. The MCP gateway (M2) lists [`tool_definition`] on its `tandem` endpoint and calls
//! [`call`] with the session's scope; this module owns the semantics so handoff references and
//! the tool cannot drift apart.
//!
//! Scope: a call may read only threads the caller's [`ThreadScope`] allows (the session's own
//! thread and threads its principal belongs to). A thread outside the scope answers exactly like
//! a missing one, so the tool does not reveal which threads exist.
//!
//! Shape follows T3 Code's `t3_thread_read` (`apps/server/src/mcp/toolkits/orchestrator/tools.ts`, MIT):
//! one item with `text_offset` / `next_text_offset` continuation, or a page of items.

use serde::Deserialize;
use serde_json::{Value, json};
use tandem_proto::{ItemId, ItemSnapshot, ThreadId};

use super::{HandoffError, HistorySource, head, historical};

pub const TOOL_NAME: &str = "thread_read";
/// Default and maximum text returned per item, in bytes.
pub const DEFAULT_MAX_BYTES: usize = 4_000;
pub const MAX_BYTES: usize = 20_000;
pub const DEFAULT_PAGE: u32 = 20;
pub const MAX_PAGE: u32 = 50;
/// An `item_id` without an ordinal is searched for among at most this many newest items.
const MAX_ID_SCAN: usize = 10_000;

/// Which threads a caller may read.
pub trait ThreadScope: Send + Sync {
    fn may_read(&self, thread: ThreadId) -> bool;
}

impl<F: Fn(ThreadId) -> bool + Send + Sync> ThreadScope for F {
    fn may_read(&self, thread: ThreadId) -> bool {
        self(thread)
    }
}

/// The MCP `tools/list` entry.
pub fn tool_definition() -> Value {
    json!({
        "name": TOOL_NAME,
        "description": "Read saved history of a tandem thread: items a portable handoff left out, \
            or the rest of a cut item. Give `ordinal` (from the handoff header) for one item, \
            continuing long text with `text_offset` = the previous `next_text_offset` until it is \
            null. Without `ordinal` or `item_id`, returns a page of items older than \
            `before_ordinal` (newest page when omitted).",
        "inputSchema": {
            "type": "object",
            "properties": {
                "thread_id": {"type": "string", "description": "The tandem thread id (this session's thread when omitted; another thread only in turns the owner started)."},
                "ordinal": {"type": "integer", "minimum": 0, "description": "One item, by ordinal."},
                "item_id": {"type": "string", "description": "One item, by id (slower than ordinal)."},
                "text_offset": {"type": "integer", "minimum": 0, "description": "Byte offset into the item's text."},
                "before_ordinal": {"type": "integer", "minimum": 0, "description": "Page: items older than this ordinal."},
                // No "maximum" on these: the handler clamps, and an agent's MCP client that
                // checks the schema itself fails the whole call over a too-large number.
                "limit": {"type": "integer", "minimum": 1, "description": format!("Most items in a page (default {DEFAULT_PAGE}, at most {MAX_PAGE}).")},
                "max_bytes_per_item": {"type": "integer", "minimum": 200, "description": format!("Most text per item (default {DEFAULT_MAX_BYTES}, at most {MAX_BYTES}).")}
            },
            "additionalProperties": false
        },
        "annotations": {"readOnlyHint": true}
    })
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ThreadReadArgs {
    pub thread_id: ThreadId,
    #[serde(default)]
    pub ordinal: Option<u64>,
    #[serde(default)]
    pub item_id: Option<ItemId>,
    #[serde(default)]
    pub text_offset: Option<u64>,
    #[serde(default)]
    pub before_ordinal: Option<u64>,
    #[serde(default)]
    pub limit: Option<u32>,
    #[serde(default)]
    pub max_bytes_per_item: Option<usize>,
}

#[derive(Debug, thiserror::Error)]
pub enum ThreadReadError {
    #[error("invalid arguments: {0}")]
    Args(String),
    /// Missing or outside the caller's scope (indistinguishable on purpose).
    #[error("thread not found")]
    ThreadNotFound,
    #[error("item not found in this thread")]
    ItemNotFound,
    #[error("text_offset {0} is inside a UTF-8 sequence or past the end")]
    BadOffset(u64),
    #[error(transparent)]
    Source(#[from] HandoffError),
}

fn kind_and_status(item: &ItemSnapshot) -> (Value, Value) {
    (
        serde_json::to_value(item.kind).unwrap_or(Value::Null),
        serde_json::to_value(item.status).unwrap_or(Value::Null),
    )
}

/// The text an agent sees for an item: the handoff rendering where there is one (command line
/// and exit code, sender notes), else the raw text.
fn display_text(item: &ItemSnapshot) -> String {
    historical(item).map_or_else(|| item.text.clone(), |m| m.text)
}

fn summary(item: &ItemSnapshot, max: usize) -> Value {
    let (kind, status) = kind_and_status(item);
    let text = display_text(item);
    let cut = head(&text, max);
    json!({
        "ordinal": item.ordinal,
        "item_id": item.item_id,
        "kind": kind,
        "status": status,
        "text": cut,
        "text_len": item.text_len,
        "cut": cut.len() < text.len() || item.text_len > item.text.len() as u64,
    })
}

async fn find_item(
    source: &dyn HistorySource,
    thread: ThreadId,
    ordinal: Option<u64>,
    id: Option<ItemId>,
) -> Result<ItemSnapshot, ThreadReadError> {
    if let Some(ord) = ordinal {
        let (page, _) = source.history(thread, ord.saturating_add(1), 1).await?;
        return page
            .into_iter()
            .find(|i| i.ordinal == ord && id.is_none_or(|id| i.item_id == id))
            .ok_or(ThreadReadError::ItemNotFound);
    }
    let Some(id) = id else {
        return Err(ThreadReadError::Args("need ordinal or item_id".into()));
    };
    let mut before = u64::MAX;
    let mut scanned = 0;
    loop {
        let (page, more) = source.history(thread, before, 200).await?;
        if let Some(found) = page.iter().find(|i| i.item_id == id) {
            return Ok(found.clone());
        }
        scanned += page.len();
        match page.first() {
            Some(first) if more && scanned < MAX_ID_SCAN => before = first.ordinal,
            _ => return Err(ThreadReadError::ItemNotFound),
        }
    }
}

/// Runs one `thread_read` call. The result is the tool's JSON content.
pub async fn call(
    source: &dyn HistorySource,
    scope: &dyn ThreadScope,
    args: Value,
) -> Result<Value, ThreadReadError> {
    let args: ThreadReadArgs =
        serde_json::from_value(args).map_err(|e| ThreadReadError::Args(e.to_string()))?;
    if !scope.may_read(args.thread_id) {
        return Err(ThreadReadError::ThreadNotFound);
    }
    let max = args
        .max_bytes_per_item
        .unwrap_or(DEFAULT_MAX_BYTES)
        .clamp(200, MAX_BYTES);

    if args.ordinal.is_some() || args.item_id.is_some() {
        let item = find_item(source, args.thread_id, args.ordinal, args.item_id).await?;
        let (kind, status) = kind_and_status(&item);
        let offset = args.text_offset.unwrap_or(0);
        // The raw body from the store, so long items continue exactly at byte offsets.
        let slice = source
            .item_text(item.item_id, offset)
            .await?
            .ok_or(ThreadReadError::ItemNotFound)?;
        if offset > slice.text_len {
            return Err(ThreadReadError::BadOffset(offset));
        }
        let mut text = head(&slice.text, max).to_owned();
        if offset == 0 {
            // First read: lead with the handoff header lines (command, exit code, sender) that
            // live in metadata rather than in the body.
            let shown = display_text(&item);
            if let Some(prefix) = shown.strip_suffix(item.text.as_str())
                && !prefix.is_empty()
            {
                text.insert_str(0, prefix);
            }
        }
        let end = offset + head(&slice.text, max).len() as u64;
        let next = (end < slice.text_len).then_some(end);
        return Ok(json!({
            "thread_id": args.thread_id,
            "ordinal": item.ordinal,
            "item_id": item.item_id,
            "kind": kind,
            "status": status,
            "text": text,
            "text_offset": offset,
            "text_len": slice.text_len,
            "next_text_offset": next,
            "complete": slice.complete,
        }));
    }

    if args.text_offset.is_some() {
        return Err(ThreadReadError::Args(
            "text_offset needs ordinal or item_id".into(),
        ));
    }
    let limit = args.limit.unwrap_or(DEFAULT_PAGE).clamp(1, MAX_PAGE);
    let before = args.before_ordinal.unwrap_or(u64::MAX);
    let (page, more) = source.history(args.thread_id, before, limit).await?;
    if page.is_empty() && before == u64::MAX && !more {
        // An empty thread and a missing one look the same from here; both are fine to say.
        return Ok(json!({"thread_id": args.thread_id, "items": [], "next_before_ordinal": null}));
    }
    let next = if more {
        page.first().map(|i| i.ordinal)
    } else {
        None
    };
    Ok(json!({
        "thread_id": args.thread_id,
        "items": page.iter().map(|i| summary(i, max)).collect::<Vec<_>>(),
        "next_before_ordinal": next,
    }))
}
