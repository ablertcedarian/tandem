//! Per-principal projection for non-owners (SPEC §10.5), applied in the hub before compression
//! and encryption. Owner: M5 trust track (`docs/M5-INTERFACES.md` §7).
//!
//! Hook points (owners keep the encode-once fast path):
//! - `actor::task` — `subscribe` (snapshot / replayed frames), the commit fan-out of events,
//!   and `flush_deltas`: every sink whose `principal` is not an owner gets [`project`] (deltas:
//!   a shared [`DeltaProjector`]) instead of the shared bytes; one projection per message for
//!   all non-owner sinks (the redaction does not depend on which non-owner it is).
//! - `hub::ShellHub::publish` — [`project_shell`] per sink (thread visibility differs per
//!   principal).
//! - `conn::reply_for` — RPC replies to non-owners go through [`project_reply`].
//!
//! **Best effort, stated as such.** Redaction is pattern-based: secret-shaped values (API key
//! prefixes, JWTs, PEM blocks, `KEY=value` env lines, `password: ...`-style pairs, values the
//! owner stored in the secret store through `mcp.secret_set`), MCP configs, account ids and
//! absolute paths outside the session worktree. Text redaction is **length-preserving** (every
//! redacted byte becomes ASCII `*`), so `offset`/`text_len` reconciliation and `item.text`
//! repair keep working. A secret the patterns miss reaches non-owners; the share dialog says so.

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::Arc;

use serde_json::Value;
use tandem_proto::{ItemId, Principal, PrincipalId, PrincipalKind, RpcOk, ServerMsg, ShellChange};

/// Values the owner stored as secrets (`mcp.secret_set`), redacted wherever they appear. Its
/// `Debug` never prints them.
#[derive(Clone, Default)]
pub struct KnownSecrets(pub Arc<Vec<String>>);

impl std::fmt::Debug for KnownSecrets {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "KnownSecrets({} values)", self.0.len())
    }
}

impl PartialEq for KnownSecrets {
    fn eq(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.0, &other.0) || self.0 == other.0
    }
}
impl Eq for KnownSecrets {}

/// What a projection may reveal for one thread.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ProjectionScope {
    /// The session worktree (or project root); absolute paths outside it are redacted.
    pub worktree: Option<PathBuf>,
    /// The owner's home, for `~` paths (redacted unless they resolve inside the worktree).
    pub home: Option<PathBuf>,
    // ---- M5 trust
    pub known: KnownSecrets,
}

impl ProjectionScope {
    /// The scope of daemon-wide streams (the shell): no worktree, every path is outside.
    pub fn daemon() -> Self {
        Self::default()
    }
}

/// The result of projecting one message for one principal.
#[derive(Debug, Clone, PartialEq)]
pub enum Projected {
    /// Send the shared bytes unchanged (owners; messages with nothing to redact).
    Same,
    /// Send this instead (re-encoded once per distinct principal).
    Replaced(Box<ServerMsg>),
    /// Not for this principal (owner-only shell changes, other sessions, PTY without grant).
    Drop,
}

/// Longest tail of a delta a projection may hold back while a secret-shaped value is open.
pub const DELTA_HOLDBACK: usize = 512;

// ---- text redaction

/// Secret prefixes: (prefix, minimum characters after it, allowed characters after it). Only
/// the first `min` characters are checked, so a token that matched once still matches when it
/// grows (deltas): the decision for bytes already sent never flips back.
/// A secret prefix, the shortest body after it, and the body's character class.
type Prefix = (&'static str, usize, fn(u8) -> bool);

const PREFIXES: &[Prefix] = &[
    ("sk-ant-", 16, key_char),
    ("sk-proj-", 16, key_char),
    ("sk-", 20, key_char),
    ("sk_live_", 16, key_char),
    ("rk_live_", 16, key_char),
    ("ghp_", 20, key_char),
    ("gho_", 20, key_char),
    ("ghu_", 20, key_char),
    ("ghs_", 20, key_char),
    ("ghr_", 20, key_char),
    ("github_pat_", 20, key_char),
    ("glpat-", 16, key_char),
    ("xoxb-", 10, key_char),
    ("xoxp-", 10, key_char),
    ("xoxa-", 10, key_char),
    ("xoxs-", 10, key_char),
    ("AKIA", 16, upper_alnum),
    ("ASIA", 16, upper_alnum),
    ("AIza", 30, key_char),
    ("ya29.", 20, key_char),
    ("npm_", 20, key_char),
    ("hf_", 20, key_char),
    // JWTs (base64url of `{"`); the dots are key characters here.
    ("eyJ", 17, jwt_char),
];

/// Whether some [`PREFIXES`] entry starts with `b`: skips [`prefix_secret`]'s loop over every
/// prefix for most bytes of a frame.
fn may_start_prefix(b: u8) -> bool {
    matches!(
        b,
        b's' | b'r' | b'g' | b'x' | b'A' | b'y' | b'n' | b'h' | b'e'
    )
}

fn key_char(b: u8) -> bool {
    b.is_ascii_alphanumeric() || b == b'-' || b == b'_'
}
fn upper_alnum(b: u8) -> bool {
    b.is_ascii_uppercase() || b.is_ascii_digit()
}
fn jwt_char(b: u8) -> bool {
    key_char(b) || b == b'.'
}

/// Characters that end a token (and may start one).
fn delim(b: u8) -> bool {
    b.is_ascii_whitespace()
        || matches!(
            b,
            b'"' | b'\''
                | b'`'
                | b'('
                | b')'
                | b'['
                | b']'
                | b'{'
                | b'}'
                | b'<'
                | b'>'
                | b','
                | b';'
        )
}

/// Paths outside the worktree that say nothing about the owner (system locations).
const PUBLIC_PATHS: &[&str] = &[
    "/usr/",
    "/bin/",
    "/sbin/",
    "/lib/",
    "/lib64/",
    "/dev/null",
    "/dev/stdin",
    "/dev/stdout",
    "/dev/stderr",
    "/proc/self",
    "/opt/homebrew/",
];

/// Key names whose value is a secret (`password: x`, `"api_key": "x"`, `TOKEN=x`).
fn secret_key_name(name: &str) -> bool {
    let n = name.to_ascii_lowercase();
    [
        "secret",
        "token",
        "password",
        "passwd",
        "api_key",
        "apikey",
        "api-key",
        "private_key",
        "privatekey",
        "access_key",
        "credential",
        "authorization",
        "cookie",
        "session_key",
    ]
    .iter()
    .any(|k| n.contains(k))
}

/// Byte ranges to blank, collected by the passes below.
struct Marks(Vec<(usize, usize)>);

impl Marks {
    fn add(&mut self, from: usize, to: usize) {
        if to > from {
            self.0.push((from, to));
        }
    }
}

/// Whether `text` holds a secret-shaped value (the projection's detector, also used for
/// [`keep_out_of_compression`]). Paths and env lines are not secrets for this purpose.
pub fn contains_secret(text: &str, known: &KnownSecrets) -> bool {
    detect(text, known, false)
}

/// [`contains_secret`] over JSON text (`json`): a known value is also looked for in its
/// JSON-escaped spelling, and a token right after an escape (`\n`, `\t`, ...) counts as
/// starting a word. Never finds less than [`contains_secret`] on the unescaped strings; may
/// find more (which only costs compression).
fn detect(text: &str, known: &KnownSecrets, json: bool) -> bool {
    let b = text.as_bytes();
    if text.contains("-----BEGIN ") {
        return true;
    }
    let escaped = |k: &str| {
        let e = serde_json::to_string(k).unwrap_or_default();
        e.get(1..e.len().saturating_sub(1)).unwrap_or("").to_owned()
    };
    if known.0.iter().any(|k| {
        k.len() >= 8 && (text.contains(k.as_str()) || (json && text.contains(escaped(k).as_str())))
    }) {
        return true;
    }
    let mut i = 0;
    while i < b.len() {
        let starts_word =
            i == 0 || !b[i - 1].is_ascii_alphanumeric() || (json && i >= 2 && b[i - 2] == b'\\');
        if starts_word && may_start_prefix(b[i]) && prefix_secret(b, i, b.len()).is_some() {
            return true;
        }
        i += 1;
    }
    false
}

/// A secret starting at `i` (bounded by `end`): returns where its token ends.
fn prefix_secret(b: &[u8], i: usize, end: usize) -> Option<usize> {
    for (p, min, ok) in PREFIXES {
        let p = p.as_bytes();
        if b.len() >= i + p.len() && &b[i..i + p.len()] == p {
            let body = i + p.len();
            if end >= body + min && b[body..body + min].iter().all(|c| ok(*c)) {
                let mut j = body + min;
                while j < end && !delim(b[j]) {
                    j += 1;
                }
                return Some(j);
            }
        }
    }
    None
}

/// Redacts `text` for a non-owner. Returns the redacted text (same byte length, redacted bytes
/// become `*`) and how many leading bytes are final: all of it when `complete`, otherwise up to
/// the start of an open trailing token of at most [`DELTA_HOLDBACK`] bytes (it may still turn
/// into a secret or a path outside the worktree once more text arrives).
pub fn redact_text(text: &str, scope: &ProjectionScope, complete: bool) -> (String, usize) {
    let marks = marks_of(text, scope);
    (
        apply_marks(text, marks),
        safe_end(text.as_bytes(), complete),
    )
}

/// Every redaction span of `text`.
fn marks_of(text: &str, scope: &ProjectionScope) -> Marks {
    let mut marks = Marks(Vec::new());
    pem_blocks(text, &mut marks);
    mcp_configs(text, &mut marks);
    lines(text, &mut marks);
    tokens(text, scope, &mut marks);
    for k in scope.known.0.iter().filter(|k| k.len() >= 8) {
        for (at, _) in text.match_indices(k.as_str()) {
            marks.add(at, at + k.len());
        }
    }
    marks
}

/// `text` with the marked bytes replaced by `*` (widened to whole characters).
fn apply_marks(text: &str, marks: Marks) -> String {
    if marks.0.is_empty() {
        return text.to_owned();
    }
    let b = text.as_bytes();
    let mut out = b.to_vec();
    for (from, to) in marks.0 {
        // Widen to char boundaries so the result stays UTF-8.
        let mut f = from.min(b.len());
        while f > 0 && !text.is_char_boundary(f) {
            f -= 1;
        }
        let mut t = to.min(b.len());
        while t < b.len() && !text.is_char_boundary(t) {
            t += 1;
        }
        out[f..t].fill(b'*');
    }
    // Only whole characters were replaced by ASCII, so this cannot fail.
    String::from_utf8(out).unwrap_or_else(|e| "*".repeat(e.into_bytes().len()))
}

/// How many leading bytes of `b` are final (see [`redact_text`]).
fn safe_end(b: &[u8], complete: bool) -> usize {
    if complete || b.is_empty() || delim(b[b.len() - 1]) {
        b.len()
    } else {
        let start = b.iter().rposition(|c| delim(*c)).map_or(0, |p| p + 1);
        if b.len() - start <= DELTA_HOLDBACK {
            start
        } else {
            b.len()
        }
    }
}

fn pem_blocks(text: &str, marks: &mut Marks) {
    let mut from = 0;
    while let Some(at) = text[from..].find("-----BEGIN ") {
        let start = from + at;
        let end = match text[start..].find("-----END ") {
            Some(e) => {
                let e = start + e + "-----END ".len();
                match text[e..].find("-----") {
                    Some(close) => e + close + 5,
                    None => text.len(),
                }
            }
            None => text.len(),
        };
        marks.add(start, end);
        from = end;
        if from >= text.len() {
            break;
        }
    }
}

fn mcp_configs(text: &str, marks: &mut Marks) {
    for marker in ["mcpServers", "mcp_servers"] {
        if let Some(at) = text.find(marker) {
            marks.add(at, text.len());
        }
    }
}

/// `KEY=value` env lines (env dumps, `.env` files), `Authorization: Bearer x`, and
/// `name: value` / `name = value` pairs whose name says secret.
fn lines(text: &str, marks: &mut Marks) {
    let mut offset = 0;
    for line in text.split_inclusive('\n') {
        let body = line.trim_end_matches(['\n', '\r']);
        let lead = body.len() - body.trim_start().len();
        let mut rest = &body[lead..];
        let mut at = offset + lead;
        if let Some(r) = rest.strip_prefix("export ") {
            at += 7;
            rest = r.trim_start();
            at += r.len() - rest.len();
        }
        // ENV_VAR=value: uppercase name of 2+ characters.
        let name_len = rest
            .bytes()
            .take_while(|c| c.is_ascii_uppercase() || c.is_ascii_digit() || *c == b'_')
            .count();
        if name_len >= 2
            && rest.as_bytes()[0].is_ascii_uppercase()
            && rest.as_bytes().get(name_len) == Some(&b'=')
        {
            marks.add(at + name_len + 1, offset + body.len());
        }
        for scheme in ["Bearer ", "Basic ", "bearer ", "token "] {
            let mut from = 0;
            while let Some(p) = body[from..].find(scheme) {
                let v = from + p + scheme.len();
                let end = body[v..]
                    .bytes()
                    .position(|c| c.is_ascii_whitespace() || c == b'"' || c == b'\'')
                    .map_or(body.len(), |e| v + e);
                // `token ` also starts prose ("the token is"): only a credential-length
                // value counts there.
                let min = if scheme == "token " { 16 } else { 1 };
                if end >= v + min {
                    marks.add(offset + v, offset + end);
                }
                from = end.max(v);
                if from >= body.len() {
                    break;
                }
            }
        }
        secret_pairs(body, offset, marks);
        offset += line.len();
    }
}

/// `"password": "x"`, `api_key = x`, `token: x` inside one line.
fn secret_pairs(line: &str, offset: usize, marks: &mut Marks) {
    let b = line.as_bytes();
    let mut i = 0;
    while i < b.len() {
        if b[i] != b':' && b[i] != b'=' {
            i += 1;
            continue;
        }
        // The name before the separator (skipping a closing quote and spaces).
        let mut e = i;
        while e > 0 && b[e - 1] == b' ' {
            e -= 1;
        }
        if e > 0 && (b[e - 1] == b'"' || b[e - 1] == b'\'') {
            e -= 1;
        }
        let mut s = e;
        while s > 0 && (b[s - 1].is_ascii_alphanumeric() || b[s - 1] == b'_' || b[s - 1] == b'-') {
            s -= 1;
        }
        if s < e && secret_key_name(&line[s..e]) {
            // The value after the separator.
            let mut v = i + 1;
            while v < b.len() && b[v] == b' ' {
                v += 1;
            }
            let quoted = v < b.len() && (b[v] == b'"' || b[v] == b'\'');
            if quoted {
                v += 1;
            }
            let mut end = v;
            while end < b.len() {
                let c = b[end];
                if (quoted && (c == b'"' || c == b'\''))
                    || (!quoted && (c.is_ascii_whitespace() || c == b',' || c == b'}'))
                {
                    break;
                }
                end += 1;
            }
            // `token: 12` (a count) and `"token": null` are not secrets worth hiding, but
            // numbers and literals are cheap to blank too; keep it simple and blank any value.
            marks.add(offset + v, offset + end);
            i = end.max(i + 1);
            continue;
        }
        i += 1;
    }
}

fn tokens(text: &str, scope: &ProjectionScope, marks: &mut Marks) {
    let b = text.as_bytes();
    let mut i = 0;
    while i < b.len() {
        if delim(b[i]) {
            i += 1;
            continue;
        }
        let start = i;
        while i < b.len() && !delim(b[i]) {
            i += 1;
        }
        let end = i;
        // Secret prefixes at a word start inside the token.
        let mut j = start;
        while j < end {
            if (j == start || !b[j - 1].is_ascii_alphanumeric())
                && let Some(stop) = prefix_secret(b, j, end)
            {
                marks.add(j, stop);
                j = stop;
                continue;
            }
            j += 1;
        }
        // Absolute paths: the token itself, or a value after `=`/`:` (`--dir=/home/x`).
        let tok = &text[start..end];
        let mut cut = None;
        if is_path_start(tok) {
            cut = Some(0);
        } else if !tok.contains("://") {
            for (k, c) in tok.char_indices() {
                if (c == '=' || c == ':') && is_path_start(&tok[k + 1..]) {
                    cut = Some(k + 1);
                    break;
                }
            }
        }
        if let Some(c) = cut
            && !path_visible(&tok[c..], scope)
        {
            marks.add(start + c, end);
        }
    }
}

fn is_path_start(s: &str) -> bool {
    let b = s.as_bytes();
    match b {
        [b'/', c, ..] => c.is_ascii_alphanumeric() || matches!(c, b'.' | b'_' | b'~' | b'-'),
        [b'~', b'/', ..] => true,
        [d, b':', b'\\', ..] => d.is_ascii_alphabetic(),
        _ => s.starts_with("file:///"),
    }
}

/// Whether a path token may be shown: inside the worktree, or a public system location.
fn path_visible(path: &str, scope: &ProjectionScope) -> bool {
    let path = path.strip_prefix("file://").unwrap_or(path);
    let expanded;
    let path = match (path.strip_prefix("~/"), &scope.home) {
        (Some(rest), Some(home)) => {
            expanded = format!("{}/{rest}", home.display());
            expanded.as_str()
        }
        (Some(_), None) => return false,
        (None, _) => path,
    };
    let trimmed = path.trim_end_matches(['.', ':', '!', '?']);
    if let Some(w) = &scope.worktree {
        let w = w.to_string_lossy();
        let w = w.trim_end_matches('/');
        if !w.is_empty()
            && (trimmed == w || trimmed.starts_with(&format!("{w}/")))
            && !trimmed.contains("/../")
            && !trimmed.ends_with("/..")
        {
            return true;
        }
    }
    PUBLIC_PATHS.iter().any(|p| trimmed.starts_with(p))
}

// ---- structured redaction

/// Object keys whose value never reaches a non-owner (account ids, env maps, MCP configs).
fn drop_key(k: &str) -> bool {
    matches!(
        k,
        "account_id" | "identity" | "env" | "headers" | "mcp_servers" | "mcpServers"
    )
}

/// Keys that are file paths as a whole (not prose): one path token even with spaces.
fn path_key(k: &str) -> bool {
    matches!(
        k,
        "path" | "cwd" | "directory" | "file" | "file_path" | "root"
    )
}

/// Redacts every string in `v` in place; returns whether anything changed.
fn redact_value(v: &mut Value, scope: &ProjectionScope, key: Option<&str>) -> bool {
    match v {
        Value::String(s) => {
            let whole_path = key.is_some_and(path_key) || (is_path_start(s) && !s.contains('\n'));
            let r = if key.is_some_and(secret_key_name) && !s.is_empty() {
                "*".repeat(s.len())
            } else if whole_path && !path_visible(s, scope) {
                // A path with spaces is still one path.
                let (r, _) = redact_text(s, scope, true);
                if is_path_start(s) {
                    "*".repeat(s.len())
                } else {
                    r
                }
            } else {
                redact_text(s, scope, true).0
            };
            if r != *s {
                *s = r;
                true
            } else {
                false
            }
        }
        Value::Array(a) => {
            let mut changed = false;
            for x in a {
                changed |= redact_value(x, scope, key);
            }
            changed
        }
        Value::Object(m) => {
            let mut changed = false;
            for (k, x) in m.iter_mut() {
                if drop_key(k) && !x.is_null() {
                    *x = match x {
                        // Optional ids and maps become null/empty; required ones are caught by
                        // the round trip below (the message is then dropped: fail closed).
                        Value::Object(_) => Value::Object(Default::default()),
                        _ => Value::Null,
                    };
                    changed = true;
                    continue;
                }
                changed |= redact_value(x, scope, Some(k.as_str()));
            }
            changed
        }
        _ => false,
    }
}

/// Redacts a serializable value; `None` when it does not round-trip (fail closed).
fn redact_typed<T: serde::Serialize + serde::de::DeserializeOwned>(
    value: &T,
    scope: &ProjectionScope,
) -> Option<Option<T>> {
    let mut v = serde_json::to_value(value).ok()?;
    if !redact_value(&mut v, scope, None) {
        return Some(None);
    }
    serde_json::from_value(v).ok().map(Some)
}

fn non_owner_reader(principal: &Principal) -> bool {
    matches!(principal.kind, PrincipalKind::Member | PrincipalKind::Guest)
}

/// Projects a stream message for `principal`: owners get [`Projected::Same`]; members and
/// guests a redacted copy (or `Same` when nothing needed redacting); everyone else nothing.
/// Thread visibility is the caller's business (sinks exist only for permitted threads; the
/// shell goes through [`project_shell`]).
pub fn project(principal: &Principal, scope: &ProjectionScope, msg: &ServerMsg) -> Projected {
    if principal.is_owner() {
        return Projected::Same;
    }
    if !non_owner_reader(principal) {
        return match msg {
            ServerMsg::Goaway(_) | ServerMsg::Enrolled(_) | ServerMsg::Welcome(_) => {
                Projected::Same
            }
            _ => Projected::Drop,
        };
    }
    match msg {
        ServerMsg::Welcome(_)
        | ServerMsg::Goaway(_)
        | ServerMsg::Ok { .. }
        | ServerMsg::Err { .. }
        | ServerMsg::Resync { .. }
        | ServerMsg::Presence { .. }
        | ServerMsg::Enrolled(_) => Projected::Same,
        // Knocks are for owners.
        ServerMsg::Knock(_) => Projected::Drop,
        ServerMsg::Shell { gseq, change } => match project_shell(principal, change, &|_| true) {
            None => Projected::Drop,
            Some(c) if c == *change => Projected::Same,
            Some(c) => Projected::Replaced(Box::new(ServerMsg::Shell {
                gseq: *gseq,
                change: c,
            })),
        },
        msg => match redact_typed(msg, scope) {
            Some(None) => Projected::Same,
            Some(Some(m)) => Projected::Replaced(Box::new(m)),
            None => Projected::Drop,
        },
    }
}

/// The shell stream for a non-owner: only threads `visible` says it belongs to, no owner-only
/// changes (accounts, usage, sign-ins, MCP, forwards, pairing, devices, relay), no projects
/// beyond the names of the ones holding visible threads (paths blanked). `None` = drop.
pub fn project_shell(
    principal: &Principal,
    change: &ShellChange,
    visible: &dyn Fn(tandem_proto::ThreadId) -> bool,
) -> Option<ShellChange> {
    if principal.is_owner() {
        return Some(change.clone());
    }
    if !non_owner_reader(principal) {
        return None;
    }
    let scope = ProjectionScope::daemon();
    let thread = |t: &tandem_proto::ThreadSummary| -> Option<tandem_proto::ThreadSummary> {
        if !visible(t.thread_id) {
            return None;
        }
        match redact_typed(t, &scope) {
            Some(None) => Some(t.clone()),
            Some(Some(t)) => Some(t),
            None => None,
        }
    };
    match change {
        ShellChange::Snapshot { threads, projects } => {
            let threads: Vec<_> = threads.iter().filter_map(thread).collect();
            let projects = projects
                .iter()
                .filter(|p| threads.iter().any(|t| t.project_id == Some(p.project_id)))
                .map(|p| tandem_proto::ProjectInfo {
                    path: String::new(),
                    ..p.clone()
                })
                .collect();
            Some(ShellChange::Snapshot { threads, projects })
        }
        ShellChange::ThreadUpsert { thread: t } => {
            thread(t).map(|t| ShellChange::ThreadUpsert { thread: t })
        }
        ShellChange::ThreadRemoved { thread_id } if visible(*thread_id) => Some(change.clone()),
        _ => None,
    }
}

/// Projects live text for a non-owner without state: the fragment redacted on its own. The
/// stream hook uses a [`DeltaProjector`] instead, which sees the whole item and holds back an
/// open trailing token, so a secret split across deltas is caught.
pub fn project_delta(
    principal: &Principal,
    scope: &ProjectionScope,
    item_id: ItemId,
    offset: u64,
    text: &str,
) -> Option<(u64, String)> {
    let _ = item_id;
    if principal.is_owner() {
        return Some((offset, text.to_owned()));
    }
    non_owner_reader(principal).then(|| (offset, redact_text(text, scope, true).0))
}

/// Live text for every non-owner sink of one thread: per item, a mirror of its live text and
/// how far the redacted text has gone out. Each call redacts a window around what is new and
/// emits what became final since the last call, so a value split across deltas is judged as a
/// whole. Offsets match the owner's (redaction is length-preserving); what is held back goes
/// out with a later delta or, at the item's end, with [`DeltaProjector::finish`] (just before
/// its `item.completed`).
///
/// The window starts at the line holding the first unreleased byte (at most [`WINDOW`] back,
/// then at a token boundary), so each delta costs its own length plus one line, not the whole
/// item (a 1 MB item in 4 KB deltas was 4 s of actor time when every delta re-redacted it all).
/// What spans further back is carried as state: an open PEM block, an MCP config marker (the
/// rest of the item stays redacted), a known secret straddling the window start, and a value
/// that runs to the end of a line longer than the window.
#[derive(Debug, Default)]
pub struct DeltaProjector {
    items: HashMap<ItemId, LiveItem>,
}

/// The end of the first `-----END ...-----` in `text` (just past its closing dashes).
fn pem_end(text: &str) -> Option<usize> {
    let x = text.find("-----END ")? + "-----END ".len();
    text[x..].find("-----").map(|c| x + c + 5)
}

/// How far back a delta's re-redaction looks on one long line.
const WINDOW: usize = 16 * 1024;

#[derive(Debug, Default)]
struct LiveItem {
    text: String,
    /// Bytes released so far.
    sent: usize,
    /// The last PEM block that began: where, and where it closed once its `-----END ...-----`
    /// arrived (state is judged against the window start, not against what arrived).
    pem: Option<(usize, Option<usize>)>,
    /// Where an MCP config marker was seen: everything after it is redacted.
    mcp_at: Option<usize>,
    /// The last released byte was redacted.
    masked_tail: bool,
}

impl LiveItem {
    /// Brings the mirror to `full`, the item's live text (deltas append to it).
    fn sync(&mut self, full: &str) {
        let n = self.text.len();
        let tail = n.saturating_sub(64);
        let appended = full.len() >= n
            && full.is_char_boundary(n)
            && self.text.is_char_boundary(tail)
            && full.as_bytes()[tail..n] == self.text.as_bytes()[tail..];
        if appended {
            self.text.push_str(&full[n..]);
        } else {
            // Not an append (rewritten text): start over from what was released.
            self.text.clear();
            self.text.push_str(full);
            self.pem = None;
            self.mcp_at = None;
            self.masked_tail = false;
        }
    }
}

impl DeltaProjector {
    /// The newly final redacted slice of `full` (the item's live text so far), if any.
    pub fn next(
        &mut self,
        scope: &ProjectionScope,
        item_id: ItemId,
        full: &str,
    ) -> Option<(u64, String)> {
        let e = self.items.entry(item_id).or_default();
        e.sync(full);
        Self::emit(e, scope, false)
    }

    /// Applies a delta to the mirror when the item already left the live set (its last delta
    /// and its completion arrived in one step).
    pub fn append(
        &mut self,
        scope: &ProjectionScope,
        item_id: ItemId,
        offset: u64,
        text: &str,
    ) -> Option<(u64, String)> {
        let offset = offset as usize;
        // Its first text may arrive in the same step as its end.
        let e = if offset == 0 {
            self.items.entry(item_id).or_default()
        } else {
            self.items.get_mut(&item_id)?
        };
        if offset > e.text.len() || !e.text.is_char_boundary(offset) {
            return None;
        }
        e.text.truncate(offset);
        e.text.push_str(text);
        Self::emit(e, scope, false)
    }

    /// The item ended: the rest of its text, redacted as complete, and the item forgotten.
    pub fn finish(&mut self, scope: &ProjectionScope, item_id: ItemId) -> Option<(u64, String)> {
        let mut e = self.items.remove(&item_id)?;
        Self::emit(&mut e, scope, true)
    }

    fn emit(e: &mut LiveItem, scope: &ProjectionScope, complete: bool) -> Option<(u64, String)> {
        let text = e.text.as_str();
        let b = text.as_bytes();
        let sent = e.sent;
        if sent >= b.len() || !text.is_char_boundary(sent) {
            return None;
        }
        // The window: from the start of the line holding `sent`, or (a line longer than
        // WINDOW) from the first token boundary at most WINDOW back.
        let line_start = b[..sent]
            .iter()
            .rposition(|c| *c == b'\n')
            .map_or(0, |p| p + 1);
        let floor = sent.saturating_sub(WINDOW);
        let (w, mid_line) = if line_start >= floor {
            (line_start, false)
        } else {
            let mut w = b[floor..sent]
                .iter()
                .position(|c| delim(*c))
                .map_or(floor, |p| floor + p + 1);
            while w < sent && !text.is_char_boundary(w) {
                w += 1;
            }
            (w, true)
        };
        let win = &text[w..];
        let mut marks = marks_of(win, scope);
        // State from before the window.
        if let Some((begin, close)) = e.pem
            && begin < w
        {
            let end = match close {
                Some(c) => c.saturating_sub(w),
                None => pem_end(win).unwrap_or(win.len()),
            };
            marks.add(0, end);
        }
        if e.mcp_at.is_some_and(|m| m < w) {
            marks.add(0, win.len());
        }
        let longest = scope
            .known
            .0
            .iter()
            .filter(|k| k.len() >= 8)
            .map(String::len)
            .max()
            .unwrap_or(0);
        if longest > 0 && w > 0 {
            let mut from = w.saturating_sub(longest);
            while !text.is_char_boundary(from) {
                from -= 1;
            }
            let near = &text[from..(w + longest).min(b.len())];
            for k in scope.known.0.iter().filter(|k| k.len() >= 8) {
                for (at, _) in near.match_indices(k.as_str()) {
                    let (s0, s1) = (from + at, from + at + k.len());
                    if s0 < w && s1 > w {
                        marks.add(0, s1 - w);
                    }
                }
            }
        }
        if mid_line && e.masked_tail {
            let rel = sent - w;
            let eol = win[rel..].find('\n').map_or(win.len(), |p| rel + p);
            marks.add(rel, eol);
        }
        // State for the next window.
        if e.mcp_at.is_none() {
            e.mcp_at = ["mcpServers", "mcp_servers"]
                .iter()
                .filter_map(|m| win.find(m))
                .min()
                .map(|at| w + at);
        }
        // The last block that began in the window, or the open one from before it.
        if let Some(bg) = win.rfind("-----BEGIN ") {
            let close = pem_end(&win[bg..]).map(|c| w + bg + c);
            e.pem = Some((w + bg, close));
        } else if let Some((begin, None)) = e.pem {
            e.pem = Some((begin, pem_end(win).map(|c| w + c)));
        }
        let redacted = apply_marks(win, marks);
        let safe = w + safe_end(win.as_bytes(), complete);
        if safe <= sent
            || !redacted.is_char_boundary(sent - w)
            || !redacted.is_char_boundary(safe - w)
        {
            return None;
        }
        let r = redacted.as_bytes();
        e.masked_tail = r[safe - w - 1] == b'*' && b[safe - 1] != b'*';
        e.sent = safe;
        Some((sent as u64, redacted[sent - w..safe - w].to_owned()))
    }

    /// The redacted live text a new non-owner subscriber starts from (snapshot or replay): up
    /// to what the projector already released, so later deltas continue it exactly.
    pub fn released(&self, scope: &ProjectionScope, item_id: ItemId, full: &str) -> String {
        let sent = self.items.get(&item_id).map_or(0, |e| e.sent);
        let (redacted, safe) = redact_text(full, scope, false);
        let mut upto = sent.min(safe).min(redacted.len());
        while upto > 0 && !redacted.is_char_boundary(upto) {
            upto -= 1;
        }
        redacted[..upto].to_owned()
    }

    /// Drops items that are no longer live.
    pub fn retain(&mut self, live: impl Fn(&ItemId) -> bool) {
        self.items.retain(|k, _| live(k));
    }
}

/// Projects an RPC result for `principal`. Owners get it unchanged. Members and guests get the
/// results of the calls `authorize` lets them make, redacted; anything else is `None` (answered
/// `Forbidden`: fail closed). Pending principals only get enrollment answers.
pub fn project_reply(
    principal: &Principal,
    scope: &ProjectionScope,
    result: RpcOk,
) -> Option<RpcOk> {
    if principal.is_owner() {
        return Some(result);
    }
    if principal.kind == PrincipalKind::Pending {
        return matches!(result, RpcOk::Enroll { .. } | RpcOk::Ack { .. }).then_some(result);
    }
    if !non_owner_reader(principal) {
        return None;
    }
    let result = match result {
        RpcOk::Members { members, share } => RpcOk::Members {
            members: members
                .into_iter()
                .map(|m| {
                    if m.principal.id == principal.id {
                        m
                    } else {
                        tandem_proto::MemberInfo {
                            cap: None,
                            quota: None,
                            usage: None,
                            ..m
                        }
                    }
                })
                .collect(),
            share,
        },
        RpcOk::Projects { projects } => RpcOk::Projects {
            projects: projects
                .into_iter()
                .map(|p| tandem_proto::ProjectInfo {
                    path: String::new(),
                    ..p
                })
                .collect(),
        },
        // Already projected from the whole text by the dispatcher (a slice redacted on its own
        // could miss a secret cut at the slice start).
        r @ RpcOk::ItemText { .. } => return Some(r),
        r @ (RpcOk::Ack { .. }
        | RpcOk::Enroll { .. }
        | RpcOk::RelayGrant { .. }
        | RpcOk::Subscribed { .. }
        | RpcOk::TurnAccepted { .. }
        | RpcOk::Blob { .. }) => return Some(r),
        r @ (RpcOk::Thread { .. }
        | RpcOk::ThreadPage { .. }
        | RpcOk::SearchResults { .. }
        | RpcOk::History { .. }
        | RpcOk::Commands { .. }
        | RpcOk::Checkpoints { .. }
        | RpcOk::Diff { .. }
        | RpcOk::Pty { .. }
        | RpcOk::Ptys { .. }) => r,
        _ => return None,
    };
    match redact_typed(&result, scope) {
        Some(None) => Some(result),
        Some(Some(r)) => Some(r),
        None => None,
    }
}

/// Whether a daemon → client frame must stay out of the connection's zstd context (M5 §1.1,
/// compression side channel): `true` when the secret detector ([`contains_secret`]) finds a
/// secret-shaped value in `msg`. The wire track sends such frames without `COMPRESSED` and
/// without feeding them to the streaming context, for every recipient including owners, so
/// guest-chosen text sharing a context with them cannot be used as a length oracle. Only text
/// messages can carry agent or user text; control replies and PTY frames are not checked here.
///
/// Also knows the owner's stored secret values: [`set_known_secrets`] keeps a process-wide
/// snapshot (the trust directory updates it on every `mcp.secret_set`), so the wire track can
/// call this without the directory.
pub fn keep_out_of_compression(msg: &ServerMsg) -> bool {
    let known = KNOWN.read().clone().unwrap_or_default();
    keep_out_of_compression_with(msg, &known)
}

static KNOWN: parking_lot::RwLock<Option<KnownSecrets>> = parking_lot::RwLock::new(None);

/// Adds to the process-wide snapshot of the owner's secret values [`keep_out_of_compression`]
/// checks. Values are only added during a daemon's life, so a process hosting several daemons
/// (tests) checks the union: it errs toward keeping more out of compression.
pub fn set_known_secrets(known: &KnownSecrets) {
    let mut k = KNOWN.write();
    let mut v: Vec<String> = k.as_ref().map(|k| k.0.as_ref().clone()).unwrap_or_default();
    for s in known.0.iter() {
        if !v.contains(s) {
            v.push(s.clone());
        }
    }
    *k = Some(KnownSecrets(Arc::new(v)));
}

/// [`keep_out_of_compression`] that also knows the owner's stored secret values.
pub fn keep_out_of_compression_with(msg: &ServerMsg, known: &KnownSecrets) -> bool {
    match msg {
        ServerMsg::Delta { text, .. } => contains_secret(text, known),
        ServerMsg::Event(_)
        | ServerMsg::Snapshot { .. }
        | ServerMsg::Ok { .. }
        | ServerMsg::Shell { .. } => serde_json::to_string(msg)
            .map(|s| contains_secret(&s, known))
            .unwrap_or(true),
        _ => false,
    }
}

/// [`keep_out_of_compression`] on an encoded frame (`codec` tag + JSON) without decoding it:
/// the detector runs over the JSON text itself ([`detect`] with its escape rules), so a shared
/// outbox frame costs one scan instead of a decode, a re-serialization and a scan per
/// subscriber. It flags at least every frame the decoded check flags (the JSON of `Event`,
/// `Snapshot`, `Ok` and `Shell` is exactly what that check scans; a `Delta`'s text appears
/// escaped); it may flag a few more (a token-shaped string in a frame the decoded check would
/// skip), which only sends them uncompressed. Anything not plainly JSON is kept out.
pub fn keep_out_of_compression_encoded(bytes: &[u8]) -> bool {
    let known = KNOWN.read().clone().unwrap_or_default();
    keep_out_of_compression_encoded_with(bytes, &known)
}

/// [`keep_out_of_compression_encoded`] with the owner's stored secret values.
pub fn keep_out_of_compression_encoded_with(bytes: &[u8], known: &KnownSecrets) -> bool {
    match bytes.split_first() {
        Some((0, body)) => std::str::from_utf8(body).map_or(true, |t| detect(t, known, true)),
        _ => true,
    }
}

/// The id of the principal a projection is computed for, for per-principal caches.
pub fn cache_key(principal: &Principal) -> Option<PrincipalId> {
    (!principal.is_owner()).then_some(principal.id)
}

#[cfg(test)]
mod tests {
    use super::*;
    use tandem_proto::*;

    fn scope() -> ProjectionScope {
        ProjectionScope {
            worktree: Some("/home/user/work/repo".into()),
            home: Some("/home/user".into()),
            known: KnownSecrets(Arc::new(vec!["hunter2-the-secret".into()])),
        }
    }

    fn guest() -> Principal {
        Principal {
            id: PrincipalId::new(),
            kind: PrincipalKind::Guest,
            name: "g".into(),
        }
    }

    fn red(s: &str) -> String {
        let (r, safe) = redact_text(s, &scope(), true);
        assert_eq!(r.len(), s.len(), "length-preserving: {s:?}");
        assert_eq!(safe, s.len());
        r
    }

    #[test]
    fn secret_shapes_are_redacted_length_preserving() {
        let key = "sk-ant-api03-AAAAAAAAAAAAAAAAAAAAAAAAAAAA";
        assert_eq!(
            red(&format!("key {key} end")),
            format!("key {} end", "*".repeat(key.len()))
        );
        assert!(!red("ghp_0123456789abcdefghijABCDEFGHIJ").contains("ghp_0"));
        assert_eq!(red("AKIAABCDEFGHIJKLMNOP"), "*".repeat(20));
        let jwt = "eyJhbGciOiJIUzI1NiJ9.eyJzdWIiOiIxIn0.sig";
        assert_eq!(red(jwt), "*".repeat(jwt.len()));
        assert_eq!(
            red("use sk-learn here"),
            "use sk-learn here",
            "too short for a key"
        );
        let pem =
            "a\n-----BEGIN OPENSSH PRIVATE KEY-----\nabc\n-----END OPENSSH PRIVATE KEY-----\nb";
        let r = red(pem);
        assert!(r.starts_with("a\n*") && r.ends_with("*\nb"), "{r}");
        assert!(!r.contains("abc"));
        assert_eq!(
            red("x hunter2-the-secret y"),
            format!("x {} y", "*".repeat(18))
        );
    }

    #[test]
    fn env_dumps_and_secret_pairs() {
        let env = "HOME=/home/user\nANTHROPIC_API_KEY=abc123\nexport GH_TOKEN=xyz\nnot an env";
        let r = red(env);
        assert!(!r.contains("abc123") && !r.contains("xyz"), "{r}");
        assert!(r.contains("ANTHROPIC_API_KEY=") && r.ends_with("not an env"));
        assert!(!red(r#"{"password": "letmein", "user": "ana"}"#).contains("letmein"));
        assert!(red(r#"{"password": "letmein", "user": "ana"}"#).contains("ana"));
        assert!(!red("Authorization: Bearer abc.def.ghi").contains("abc.def"));
        assert!(!red("db_password = s3cret!").contains("s3cret"));
        assert_eq!(
            red("the token is here"),
            "the token is here",
            "prose is not a header"
        );
        assert!(!red("Authorization: token 0123456789abcdef0123").contains("0123456789"));
    }

    #[test]
    fn finish_releases_the_held_back_tail_redacted() {
        let s = scope();
        let item = ItemId::new();
        let mut p = DeltaProjector::default();
        let first = p
            .next(&s, item, "a key sk-ant-api03-AAAA")
            .map(|x| x.1)
            .unwrap_or_default();
        assert!(!first.contains("sk-ant"), "{first}");
        // The last delta and the completion land in one step: the item already left the live set.
        let more = p
            .append(&s, item, 23, "AAAAAAAAAAAAAAAA tail")
            .map(|x| x.1)
            .unwrap_or_default();
        let (off, rest) = p.finish(&s, item).unwrap();
        let all = format!("{first}{more}{rest}");
        assert_eq!(off as usize, first.len() + more.len());
        assert!(all.ends_with(" tail") && !all.contains("AAAA"), "{all}");
        assert!(p.finish(&s, item).is_none(), "forgotten");
    }

    #[test]
    fn paths_outside_the_worktree_and_mcp_configs() {
        assert_eq!(
            red("edit /home/user/work/repo/src/a.rs"),
            "edit /home/user/work/repo/src/a.rs"
        );
        assert_eq!(
            red("cat /home/user/.ssh/id_ed25519"),
            format!("cat {}", "*".repeat(26))
        );
        assert_eq!(red("see ~/notes.txt"), format!("see {}", "*".repeat(11)));
        assert_eq!(red("/usr/bin/env python"), "/usr/bin/env python");
        assert!(!red("--config=/etc/secret.conf").contains("/etc"));
        assert_eq!(
            red("/home/user/work/repo/../x"),
            "*".repeat(25),
            "no .. escape"
        );
        assert_eq!(red("// a comment"), "// a comment");
        assert_eq!(red("https://example.com/x/y"), "https://example.com/x/y");
        let mcp = r#"{"mcpServers": {"linear": {"command": "npx"}}}"#;
        assert!(red(mcp).starts_with("{\"***"));
    }

    #[test]
    fn deltas_hold_back_open_tokens_and_catch_split_secrets() {
        let s = scope();
        let item = ItemId::new();
        let mut p = DeltaProjector::default();
        let mut out = String::new();
        let mut full = String::new();
        for part in [
            "key: none, here sk-an",
            "t-api03-BBBBBBBBBBBBBBBBBBBBBB",
            " done ",
            "/home/us",
            "er/.aws/x tail",
        ] {
            full.push_str(part);
            if let Some((off, text)) = p.next(&s, item, &full) {
                assert_eq!(off as usize, out.len(), "offsets continue");
                out.push_str(&text);
            }
        }
        let (whole, _) = redact_text(&full, &s, true);
        assert!(whole.starts_with(&out), "{out:?} vs {whole:?}");
        assert!(!out.contains("BBBB") && !out.contains("t-api"), "{out}");
        assert!(!out.contains(".aws"), "{out}");
        assert!(out.ends_with(' '), "the open `tail` is held back: {out:?}");
        assert_eq!(p.released(&s, item, &full), out);
    }

    #[test]
    fn non_owners_get_redacted_events_and_no_owner_only_shell_changes() {
        let g = guest();
        let owner = Principal {
            id: PrincipalId::new(),
            kind: PrincipalKind::Owner,
            name: "o".into(),
        };
        let t = ThreadId::new();
        let msg = ServerMsg::Delta {
            thread_id: t,
            item_id: ItemId::new(),
            offset: 0,
            text: "token ghp_0123456789abcdefghijABCDEFGHIJ".into(),
        };
        assert_eq!(project(&owner, &scope(), &msg), Projected::Same);
        match project(&g, &scope(), &msg) {
            Projected::Replaced(m) => match *m {
                ServerMsg::Delta { text, .. } => assert!(!text.contains("ghp_")),
                other => panic!("{other:?}"),
            },
            other => panic!("{other:?}"),
        }
        let plain = ServerMsg::Delta {
            thread_id: t,
            item_id: ItemId::new(),
            offset: 0,
            text: "hello".into(),
        };
        assert_eq!(project(&g, &scope(), &plain), Projected::Same);
        let relay = ServerMsg::Shell {
            gseq: 1,
            change: ShellChange::DeviceRemoved {
                device_id: DeviceId::new(),
            },
        };
        assert_eq!(project(&g, &scope(), &relay), Projected::Drop);
        let pending = Principal {
            kind: PrincipalKind::Pending,
            ..g.clone()
        };
        assert_eq!(project(&pending, &scope(), &plain), Projected::Drop);
        let agent = Principal {
            kind: PrincipalKind::Agent,
            ..g.clone()
        };
        assert_eq!(
            project_reply(&agent, &scope(), RpcOk::Ack { seq: None }),
            None
        );
        assert!(keep_out_of_compression(&msg));
        assert!(!keep_out_of_compression(&plain));
        // A value the owner stored with mcp.secret_set, which no pattern matches.
        let stored = ServerMsg::Delta {
            thread_id: t,
            item_id: ItemId::new(),
            offset: 0,
            text: "the db pass is plain-words-only-7781".into(),
        };
        assert!(!keep_out_of_compression(&stored));
        set_known_secrets(&KnownSecrets(Arc::new(vec![
            "plain-words-only-7781".into(),
        ])));
        assert!(keep_out_of_compression(&stored));
    }

    #[test]
    fn replies_fail_closed_for_owner_only_results() {
        let g = guest();
        let s = scope();
        assert!(project_reply(&g, &s, RpcOk::Accounts { accounts: vec![] }).is_none());
        assert!(project_reply(&g, &s, RpcOk::Devices { devices: vec![] }).is_none());
        assert!(project_reply(&g, &s, RpcOk::Ack { seq: None }).is_some());
        let pending = Principal {
            kind: PrincipalKind::Pending,
            ..g
        };
        assert!(
            project_reply(
                &pending,
                &s,
                RpcOk::Enroll {
                    state: EnrollState::AwaitingOwner
                }
            )
            .is_some()
        );
        assert!(project_reply(&pending, &s, RpcOk::Commands { commands: vec![] }).is_none());
    }

    /// The windowed projector releases exactly what redacting the whole item would, whatever
    /// the delta sizes, including values that span lines and deltas (PEM blocks, MCP configs,
    /// known secrets, env lines) and lines longer than the window.
    #[test]
    fn windowed_deltas_match_whole_item_redaction() {
        let s = scope();
        let pem = "-----BEGIN OPENSSH PRIVATE KEY-----\nb3BlbnNzaC1rZXktdjEAAAAA\nAAAA\n-----END OPENSSH PRIVATE KEY-----";
        let long: String = "word ".repeat(5000);
        let mut text = String::new();
        for i in 0..40 {
            text.push_str(&format!("line {i} ok /home/user/work/repo/src/{i}.rs\n"));
            if i == 5 {
                text.push_str("ANTHROPIC_API_KEY=abc def ghi\n");
            }
            if i == 9 {
                text.push_str(pem);
                text.push('\n');
            }
            if i == 15 {
                text.push_str("see hunter2-the-secret and sk-ant-api03-CCCCCCCCCCCCCCCCCCCC end\n");
            }
            if i == 20 {
                text.push_str(&long);
                text.push_str("ghp_0123456789abcdefghijABCDEF ");
                text.push_str(&long);
                text.push('\n');
            }
            if i == 30 {
                text.push_str("X_TOKEN=");
                text.push_str(&long);
                text.push('\n');
            }
        }
        let tail =
            format!("{text}{{\"mcpServers\": {{\"x\": {{\"env\": {{\"K\": \"v\"}}}}}}}}\nafter");
        // Without the long lines, delta by delta; with them, in bigger deltas (each delta on a
        // long line rescans up to WINDOW bytes, slow in a debug build).
        let short: String = text
            .lines()
            .filter(|l| l.len() < 1000)
            .map(|l| format!("{l}\n"))
            .collect();
        let cases = [
            (short, &[1usize, 7, 64][..]),
            (text.clone(), &[333, 4096, 70_000][..]),
            (tail, &[333, 4096][..]),
        ];
        for (body, sizes) in cases {
            let whole = redact_text(&body, &s, true).0;
            for &size in sizes {
                let mut p = DeltaProjector::default();
                let item = ItemId::new();
                let mut full = String::new();
                let mut out = String::new();
                let mut i = 0;
                while i < body.len() {
                    let mut j = (i + size).min(body.len());
                    while !body.is_char_boundary(j) {
                        j += 1;
                    }
                    full.push_str(&body[i..j]);
                    i = j;
                    if let Some((off, x)) = p.next(&s, item, &full) {
                        assert_eq!(off as usize, out.len());
                        out.push_str(&x);
                    }
                }
                if let Some((off, x)) = p.finish(&s, item) {
                    assert_eq!(off as usize, out.len());
                    out.push_str(&x);
                }
                assert_eq!(out.len(), whole.len(), "size {size}");
                for secret in [
                    "abc def",
                    "b3BlbnNzaC1r",
                    "hunter2",
                    "CCCCCCCC",
                    "ghp_0123",
                    "\"K\"",
                ] {
                    assert!(!out.contains(secret), "size {size}: {secret} leaked");
                }
                if size <= 4096 && out != whole {
                    let at = out
                        .bytes()
                        .zip(whole.bytes())
                        .position(|(a, b)| a != b)
                        .unwrap();
                    let lo = at.saturating_sub(60);
                    panic!(
                        "size {size}: differs at {at}:\n windowed {:?}\n whole    {:?}\n source   {:?}",
                        &out[lo..(at + 60).min(out.len())],
                        &whole[lo..(at + 60).min(whole.len())],
                        &body[lo..(at + 60).min(body.len())]
                    );
                }
            }
        }
    }

    /// A large item streamed to a guest (1 MB of command-output-like text in 4 KB deltas):
    /// per-delta projection time on the actor task. `cargo test -p tandemd --release --lib
    /// projection::tests::bench_large_item_deltas -- --ignored --nocapture`.
    #[test]
    #[ignore = "timing; run by hand"]
    fn bench_large_item_deltas() {
        let s = scope();
        let line = "drwxr-xr-x  2 user user 4096 Nov  1 12:00 src/some/file_name.rs ok\n";
        let mut text = String::new();
        while text.len() < 1 << 20 {
            text.push_str(line);
        }
        for (name, body) in [
            ("lines", text.clone()),
            ("one line", text.replace('\n', " ")),
        ] {
            let mut times = Vec::new();
            let mut p = DeltaProjector::default();
            let item = ItemId::new();
            let mut full = String::new();
            let mut out = 0usize;
            let t0 = std::time::Instant::now();
            for chunk in body.as_bytes().chunks(4096) {
                full.push_str(std::str::from_utf8(chunk).unwrap());
                let t = std::time::Instant::now();
                if let Some((_, x)) = p.next(&s, item, &full) {
                    out += x.len();
                }
                times.push(t.elapsed().as_secs_f64() * 1e3);
            }
            if let Some((_, x)) = p.finish(&s, item) {
                out += x.len();
            }
            let total = t0.elapsed().as_secs_f64() * 1e3;
            times.sort_by(f64::total_cmp);
            let q = |f: f64| times[((times.len() - 1) as f64 * f) as usize];
            assert_eq!(out, body.len());
            println!(
                "{name}: {} deltas, per delta p50 {:.3} ms p95 {:.3} ms max {:.3} ms, total {:.1} ms",
                times.len(),
                q(0.5),
                q(0.95),
                q(1.0),
                total
            );
        }
    }

    #[test]
    fn the_encoded_check_flags_whatever_the_decoded_check_flags() {
        let known = KnownSecrets(Arc::new(vec![
            "pa\"ss\\word-123".into(),
            "hunter2-the-secret".into(),
        ]));
        let t = ThreadId::new();
        let key = "sk-ant-api03-AAAAAAAAAAAAAAAAAAAAAAAAAAAA";
        let msgs = [
            ServerMsg::Delta {
                thread_id: t,
                item_id: ItemId::new(),
                offset: 0,
                text: format!("line\n{key} end"),
            },
            ServerMsg::Delta {
                thread_id: t,
                item_id: ItemId::new(),
                offset: 0,
                text: "x\tpa\"ss\\word-123".into(),
            },
            ServerMsg::Delta {
                thread_id: t,
                item_id: ItemId::new(),
                offset: 0,
                text: "hunter2-the-secret".into(),
            },
            ServerMsg::Delta {
                thread_id: t,
                item_id: ItemId::new(),
                offset: 0,
                text: "-----BEGIN KEY".into(),
            },
            ServerMsg::Delta {
                thread_id: t,
                item_id: ItemId::new(),
                offset: 0,
                text: "nothing to see\n".into(),
            },
        ];
        for m in &msgs {
            let bytes = tandem_proto::codec::encode(m).unwrap();
            let decoded = keep_out_of_compression_with(m, &known);
            let encoded = keep_out_of_compression_encoded_with(&bytes, &known);
            assert!(encoded || !decoded, "missed by the encoded check: {m:?}");
        }
        let plain = tandem_proto::codec::encode(&msgs[4]).unwrap();
        assert!(
            !keep_out_of_compression_encoded_with(&plain, &known),
            "plain text compresses"
        );
        assert!(
            keep_out_of_compression_encoded_with(&[1, b'x'], &known),
            "not JSON: kept out"
        );
    }

    #[test]
    fn the_first_byte_filter_knows_every_prefix() {
        for (p, _, _) in PREFIXES {
            assert!(may_start_prefix(p.as_bytes()[0]), "{p}");
        }
    }
}
