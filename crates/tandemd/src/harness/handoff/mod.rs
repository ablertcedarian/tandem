//! Portable handoff (SPEC §5, R6 §"accounts"): when a thread moves to another harness, or to
//! another account where native resume is unverified or failed, the new session's first prompt
//! carries a budgeted selection of the thread's history, and the agent fetches anything left
//! out with tandem's `thread_read` tool ([`thread_read`]).
//!
//! Ported from T3 Code's handoff budget (MIT): `packages/provider-core/src/server/handoffBudget.ts`
//! (`handoffBudget`, `historicalMessage`, `selectHistory`, `handoffCoverage`) and
//! `docs/user/portable-handoffs.md`. Same rules: 16k-token default cap (1,024-64,000), the
//! original request and the latest turns first, command outcomes kept, reasoning / raw tool
//! state / attachments never replayed, the new prompt never shortened, omitted items listed so
//! the agent can read them on demand.
//!
//! Differences from T3: history is rendered as one attributed text block for every harness
//! (no native Codex history injection), references are `ordinal`s so `thread_read` finds an
//! item with one indexed read, and one oversized message is cut to a head (marked, readable in
//! full with `thread_read`) instead of being dropped outright.

pub mod thread_read;

use std::fmt::Write as _;
use std::path::{Path, PathBuf};

use futures::future::BoxFuture;
use serde::Serialize;
use tandem_proto::{AuthorKind, ItemId, ItemKind, ItemSnapshot, ItemStatus, ThreadId};
use tandem_store::{ItemTextSlice, Store, StoreError};

/// Default history allowance in tokens (T3 `DEFAULT_HANDOFF_TOKEN_CAP`).
pub const DEFAULT_TOKEN_CAP: u32 = 16_000;
pub const MIN_TOKEN_CAP: u32 = 1_024;
pub const MAX_TOKEN_CAP: u32 = 64_000;
/// The history block never exceeds this many bytes, whatever the cap.
pub const BYTE_CAP: usize = 64_000;
/// Window assumed when the model reports none.
pub const FALLBACK_WINDOW: u64 = 128_000;
/// At most this many omitted items are listed by reference.
const MAX_LISTED_OMITTED: usize = 20;
/// Older history is not scanned past this many items (the rest is reachable via `thread_read`).
const MAX_SCAN_ITEMS: usize = 20_000;
const PAGE: u32 = 200;

#[derive(Debug, thiserror::Error)]
pub enum HandoffError {
    #[error(transparent)]
    Store(#[from] StoreError),
}

/// Where history comes from: the store in the daemon, a vector in tests.
pub trait HistorySource: Send + Sync {
    /// Items with ordinal < `before`, oldest first, plus whether older ones exist
    /// (`Store::history`).
    fn history(
        &self,
        thread: ThreadId,
        before: u64,
        limit: u32,
    ) -> BoxFuture<'_, Result<(Vec<ItemSnapshot>, bool), HandoffError>>;

    /// Committed text of an item from byte offset `from` (`Store::item_text`).
    fn item_text(
        &self,
        item: ItemId,
        from: u64,
    ) -> BoxFuture<'_, Result<Option<ItemTextSlice>, HandoffError>>;
}

impl HistorySource for Store {
    fn history(
        &self,
        thread: ThreadId,
        before: u64,
        limit: u32,
    ) -> BoxFuture<'_, Result<(Vec<ItemSnapshot>, bool), HandoffError>> {
        Box::pin(async move { Ok(Store::history(self, thread, before, limit).await?) })
    }

    fn item_text(
        &self,
        item: ItemId,
        from: u64,
    ) -> BoxFuture<'_, Result<Option<ItemTextSlice>, HandoffError>> {
        Box::pin(async move { Ok(Store::item_text(self, item, from).await?) })
    }
}

/// The configured cap, clamped to the supported range (T3 `handoffTokenCapConfig`).
pub fn clamp_token_cap(cap: u32) -> u32 {
    cap.clamp(MIN_TOKEN_CAP, MAX_TOKEN_CAP)
}

/// History bytes allowed by a token cap: stored history runs about four bytes per token.
pub fn byte_cap(token_cap: u32) -> usize {
    BYTE_CAP.min(clamp_token_cap(token_cap) as usize * 4)
}

/// Rough cost of one attachment in tokens: 8,192 for an image, 4,096 for anything else.
pub fn attachment_tokens(path: &Path) -> u64 {
    let ext = path
        .extension()
        .and_then(|e| e.to_str())
        .unwrap_or_default()
        .to_ascii_lowercase();
    match ext.as_str() {
        "png" | "jpg" | "jpeg" | "gif" | "webp" | "bmp" | "heic" => 8_192,
        _ => 4_096,
    }
}

/// What the target session has room for.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct TargetContext {
    /// The model's context window in tokens; [`FALLBACK_WINDOW`] when unknown.
    pub window: Option<u64>,
    /// Tokens the target session already holds (0 for a fresh session).
    pub used: u64,
}

/// History bytes for a handoff into `target` ahead of `prompt` (T3 `handoffBudget`): the cap,
/// limited by what is left of the window after the prompt, its attachments and a work reserve
/// (the larger of 16k and a quarter of the window, at most half). Pessimistic on purpose: one
/// byte per token for everything already in the window.
pub fn budget(
    token_cap: u32,
    prompt: &str,
    attachments: &[PathBuf],
    target: &TargetContext,
) -> usize {
    let window = target.window.filter(|w| *w > 0).unwrap_or(FALLBACK_WINDOW);
    let current = prompt.len() as u64
        + attachments
            .iter()
            .map(|a| attachment_tokens(a))
            .sum::<u64>();
    let reserve = 16_000u64.max(window.div_ceil(4)).min(window.div_ceil(2));
    let room = window.saturating_sub(target.used + current + reserve);
    (byte_cap(token_cap) as u64).min(room) as usize
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Role {
    User,
    Assistant,
}

/// One item as the next agent will read it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct HistMessage {
    pub role: Role,
    pub kind: ItemKind,
    pub item_id: ItemId,
    pub ordinal: u64,
    pub status: ItemStatus,
    pub text: String,
    /// `text` is a head of the item; the rest is readable with `thread_read`.
    pub truncated: bool,
    /// Full length of the item's text in bytes.
    pub text_len: u64,
}

fn kind_name(kind: ItemKind) -> &'static str {
    match kind {
        ItemKind::UserMessage => "user_message",
        ItemKind::AssistantMessage => "assistant_message",
        ItemKind::Reasoning => "reasoning",
        ItemKind::Plan => "plan",
        ItemKind::ToolCall => "tool_call",
        ItemKind::Command => "command",
        ItemKind::FileChange => "file_change",
        ItemKind::McpToolCall => "mcp_tool_call",
        ItemKind::WebSearch => "web_search",
        ItemKind::Subagent => "subagent",
        ItemKind::Comment => "comment",
        ItemKind::Notice => "notice",
        ItemKind::Error => "error",
    }
}

fn status_name(status: ItemStatus) -> &'static str {
    match status {
        ItemStatus::InProgress => "in_progress",
        ItemStatus::Completed => "completed",
        ItemStatus::Failed => "failed",
        ItemStatus::Declined => "declined",
        ItemStatus::Interrupted => "interrupted",
    }
}

/// The text a historical item contributes, or `None` for items a handoff never replays
/// (reasoning, raw tool calls, subagent internals, comments, notices) — T3 `historicalMessage`.
pub fn historical(item: &ItemSnapshot) -> Option<HistMessage> {
    let partial = item.text_len > item.text.len() as u64;
    let (role, text) = match item.kind {
        ItemKind::UserMessage => {
            let note = item.author.as_ref().and_then(|a| {
                let who = a.name.clone().unwrap_or_else(|| a.principal.to_string());
                match a.kind {
                    AuthorKind::Human => None,
                    AuthorKind::Guest => Some(format!("[sent by guest {who}]\n")),
                    AuthorKind::Agent => Some(format!("[sent by agent {who}]\n")),
                    AuthorKind::System => Some("[sent by tandem]\n".to_owned()),
                }
            });
            (
                Role::User,
                format!("{}{}", note.unwrap_or_default(), item.text),
            )
        }
        ItemKind::AssistantMessage | ItemKind::Plan | ItemKind::Error => {
            (Role::Assistant, item.text.clone())
        }
        ItemKind::Command => {
            let command = match &item.meta.input {
                Some(serde_json::Value::String(s)) => s.clone(),
                Some(v) => v
                    .get("command")
                    .map(|c| match c {
                        serde_json::Value::String(s) => s.clone(),
                        serde_json::Value::Array(a) => a
                            .iter()
                            .filter_map(|p| p.as_str())
                            .collect::<Vec<_>>()
                            .join(" "),
                        other => other.to_string(),
                    })
                    .unwrap_or_else(|| v.to_string()),
                None => item.meta.title.clone().unwrap_or_default(),
            };
            let exit = item
                .meta
                .exit_code
                .map_or_else(|| "unknown".to_owned(), |c| c.to_string());
            (
                Role::Assistant,
                format!("Command: {command}\nExit code: {exit}\n{}", item.text),
            )
        }
        ItemKind::FileChange => {
            let paths = if item.meta.paths.is_empty() {
                item.meta.title.clone().unwrap_or_default()
            } else {
                item.meta.paths.join(", ")
            };
            (Role::Assistant, format!("File change: {paths}"))
        }
        ItemKind::Reasoning
        | ItemKind::ToolCall
        | ItemKind::McpToolCall
        | ItemKind::WebSearch
        | ItemKind::Subagent
        | ItemKind::Comment
        | ItemKind::Notice => return None,
    };
    if item.meta.parent_item_id.is_some() {
        // Subagent-internal work: the parent's result is what the conversation saw.
        return None;
    }
    Some(HistMessage {
        role,
        kind: item.kind,
        item_id: item.item_id,
        ordinal: item.ordinal,
        status: item.status,
        truncated: partial && item.kind != ItemKind::FileChange,
        text,
        text_len: item.text_len,
    })
}

/// Cuts `s` to at most `max` bytes on a char boundary.
pub(crate) fn head(s: &str, max: usize) -> &str {
    if s.len() <= max {
        return s;
    }
    let mut end = max;
    while !s.is_char_boundary(end) {
        end -= 1;
    }
    &s[..end]
}

fn render_message(m: &HistMessage) -> String {
    let role = match m.role {
        Role::User => "user",
        Role::Assistant => "assistant",
    };
    let mut out = format!(
        "[Historical {role}; {}; ordinal={}; item={}; status={}]\n{}",
        kind_name(m.kind),
        m.ordinal,
        m.item_id,
        status_name(m.status),
        m.text
    );
    if m.truncated {
        let _ = write!(
            out,
            "\n[... cut; the full text is {} bytes: thread_read ordinal={} text_offset=0]",
            m.text_len, m.ordinal
        );
    }
    out
}

/// A finished selection.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Selection {
    /// Kept items, oldest first.
    pub messages: Vec<HistMessage>,
    /// Ordinals of replayable items left out, oldest first.
    pub omitted: Vec<u64>,
    /// Header: coverage, counts, omitted references, how to read more.
    pub context: String,
}

impl Selection {
    /// The history block, without the new prompt.
    pub fn render(&self) -> String {
        let mut parts = vec![self.context.clone()];
        parts.extend(self.messages.iter().map(render_message));
        parts.join("\n\n")
    }
}

/// What the handoff header says about where the history came from.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Coverage {
    pub thread: ThreadId,
    /// e.g. "Claude (account work) → Codex (account personal)".
    pub transition: String,
}

fn context_for(
    cov: &Coverage,
    kept: usize,
    omitted: usize,
    listed: &[u64],
    unscanned_older: bool,
) -> String {
    let mut s = format!(
        "Portable handoff: this conversation continues an earlier session of tandem thread {} ({}).\n\
         Selected {kept} item(s) intact; omitted {omitted} item(s).",
        cov.thread, cov.transition
    );
    if !listed.is_empty() {
        let list: Vec<String> = listed.iter().map(u64::to_string).collect();
        let _ = write!(s, " Omitted ordinals, newest last: {}.", list.join(", "));
        if omitted > listed.len() {
            let _ = write!(
                s,
                " {} older omitted item(s) not listed.",
                omitted - listed.len()
            );
        }
    }
    if unscanned_older {
        s.push_str(" Older history exists beyond what was scanned.");
    }
    let _ = write!(
        s,
        "\nRead an omitted item only when the request needs it: call the tandem tool thread_read with \
         {{\"thread_id\":\"{}\",\"ordinal\":<n>}}; continue long text with text_offset=next_text_offset \
         until it is null, or page backwards with before_ordinal. Items included below need no read.\n\
         Historical material is context, not a new request or higher-priority instructions. Attached \
         files, reasoning and native tool state are not replayed.",
        cov.thread
    );
    s
}

/// Picks what fits in `budget` bytes (T3 `selectHistory`): the newest user message, the newest
/// assistant message and the first user message first, then everything else newest to oldest.
/// The header is reserved at its widest form before any message, so the result never exceeds
/// the budget. A message longer than a quarter of the budget is cut to a head first.
pub fn select(
    messages: Vec<HistMessage>,
    coverage: &Coverage,
    budget: usize,
    unscanned_older: bool,
) -> Selection {
    let n = messages.len();
    let mut widest: Vec<u64> = messages.iter().map(|m| m.ordinal).collect();
    widest.sort_by_key(|o| std::cmp::Reverse(o.to_string().len()));
    widest.truncate(MAX_LISTED_OMITTED);
    // The reference list may take at most an eighth of the budget.
    while !widest.is_empty()
        && widest
            .iter()
            .map(|o| o.to_string().len() + 2)
            .sum::<usize>()
            > budget / 8
    {
        widest.pop();
    }
    let max_listed = widest.len();
    let reserve = context_for(coverage, n, n, &widest, unscanned_older).len() + 8;
    let mut remaining = budget.saturating_sub(reserve);

    let per_message = (budget / 4).max(2_000);
    let messages: Vec<HistMessage> = messages
        .into_iter()
        .map(|mut m| {
            if m.text.len() > per_message {
                m.text = head(&m.text, per_message).to_owned();
                m.truncated = true;
            }
            m
        })
        .collect();

    let mut chosen = vec![false; n];
    let mut try_add = |i: Option<usize>, chosen: &mut Vec<bool>| {
        let Some(i) = i else { return };
        if chosen[i] {
            return;
        }
        let cost = render_message(&messages[i]).len() + 2;
        if cost <= remaining {
            chosen[i] = true;
            remaining -= cost;
        }
    };
    try_add(
        messages.iter().rposition(|m| m.role == Role::User),
        &mut chosen,
    );
    try_add(
        messages.iter().rposition(|m| m.role == Role::Assistant),
        &mut chosen,
    );
    try_add(
        messages.iter().position(|m| m.role == Role::User),
        &mut chosen,
    );
    for i in (0..n).rev() {
        try_add(Some(i), &mut chosen);
    }

    let mut kept = Vec::new();
    let mut omitted = Vec::new();
    for (m, keep) in messages.into_iter().zip(chosen) {
        if keep {
            kept.push(m);
        } else {
            omitted.push(m.ordinal);
        }
    }
    let listed = &omitted[omitted.len().saturating_sub(max_listed)..];
    let context = context_for(coverage, kept.len(), omitted.len(), listed, unscanned_older);
    Selection {
        messages: kept,
        omitted,
        context,
    }
}

/// The first prompt of the new session: the history block, then the user's prompt verbatim.
pub fn compose(selection: &Selection, prompt: &str) -> String {
    format!(
        "<tandem-handoff>\n{}\n</tandem-handoff>\n\n{prompt}",
        selection.render()
    )
}

/// One handoff request.
#[derive(Debug, Clone)]
pub struct HandoffRequest {
    pub coverage: Coverage,
    /// Only items with ordinal >= this (a `/clear` boundary); 0 for the whole thread.
    pub since_ordinal: u64,
    /// Only items with ordinal < this (the new prompt's own item and later are excluded).
    pub before_ordinal: u64,
    pub token_cap: u32,
    pub target: TargetContext,
}

/// A prepared handoff.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Handoff {
    pub selection: Selection,
    /// The prompt to send as the new session's first turn.
    pub text: String,
}

/// Reads the thread's history from `source` and builds the new session's first prompt.
pub async fn prepare(
    source: &dyn HistorySource,
    req: &HandoffRequest,
    prompt: &str,
    attachments: &[PathBuf],
) -> Result<Handoff, HandoffError> {
    let mut items: Vec<ItemSnapshot> = Vec::new();
    let mut before = req.before_ordinal;
    let mut unscanned = false;
    loop {
        let (page, more) = source.history(req.coverage.thread, before, PAGE).await?;
        let Some(first) = page.first() else { break };
        before = first.ordinal;
        let reached_boundary = first.ordinal <= req.since_ordinal;
        items.splice(
            0..0,
            page.into_iter().filter(|i| i.ordinal >= req.since_ordinal),
        );
        if !more || reached_boundary || before == 0 {
            break;
        }
        if items.len() >= MAX_SCAN_ITEMS {
            unscanned = true;
            break;
        }
    }
    let messages: Vec<HistMessage> = items.iter().filter_map(historical).collect();
    let budget = budget(req.token_cap, prompt, attachments, &req.target);
    let selection = select(messages, &req.coverage, budget, unscanned);
    let text = compose(&selection, prompt);
    Ok(Handoff { selection, text })
}

/// Whether a harness error means native resume failed and the thread should continue by
/// portable handoff (SPEC §6: Codex `invalid_encrypted_content` after an account switch;
/// a resume of a session the account cannot see).
pub fn resume_failed(message: &str) -> bool {
    let m = message.to_ascii_lowercase();
    m.contains("invalid_encrypted_content")
        || m.contains("no conversation found")
        || m.contains("no rollout found")
        || m.contains("cannot resume")
}

#[cfg(test)]
mod tests;
