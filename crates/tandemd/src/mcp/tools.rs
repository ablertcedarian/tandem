//! tandem's own tools, served at `/mcp/tandem` (SPEC §7): `thread_read`, `thread_list`,
//! `thread_send`, `request_secret`, `delegate_task`, `task_status`, `task_cancel`, and the worktree/diff tools `git_diff`,
//! `git_checkpoints`, `worktree_info`. `html_render` arrives with M6.
//!
//! `delegate_task` (SPEC §7, M6) runs a prompt on another harness/model as a child thread of
//! the caller's thread; `task_status`/`task_cancel` take the `task_id` it returns.
//!
//! The daemon implements [`TandemBackend`]; the gateway only knows the session's binding.
//! Reference: T3 serves its own tools the same way (`apps/server/src/mcp/McpHttpServer.ts`,
//! per-session bearer in `packages/provider-core/src/server/mcpSession.ts`).

use futures::future::BoxFuture;
use serde_json::{Value, json};
use tandem_proto::{AccountId, DiffLineKind, DiffTarget, Effort, ItemId, RunId, ThreadId};

use super::jsonrpc::{tool_error, tool_text};
use super::policy::{self, Decision, Initiator};
use super::secrets::SecretStore;

/// What tandem's tools need from the daemon.
pub trait TandemBackend: Send + Sync {
    /// One `thread_read` call ([`crate::harness::handoff::thread_read::call`]): `args` always
    /// name a `thread_id`; the caller may read `own` and, when `any_thread`, any other thread.
    fn thread_read(
        &self,
        own: ThreadId,
        any_thread: bool,
        args: Value,
    ) -> BoxFuture<'static, Result<Value, String>>;
    /// Asks the thread's approvers through tandem's approval broker; `false` when declined,
    /// withdrawn, or when no turn is running to attach the request to. `owner_only` requests
    /// (secret release) can be answered by the owner alone.
    fn approve(
        &self,
        thread_id: ThreadId,
        title: String,
        detail: Option<String>,
        owner_only: bool,
    ) -> BoxFuture<'static, bool>;
    fn task_status(
        &self,
        thread_id: ThreadId,
        item_id: ItemId,
    ) -> BoxFuture<'static, Result<Value, String>>;
    fn task_cancel(
        &self,
        thread_id: ThreadId,
        item_id: ItemId,
        initiator: Initiator,
    ) -> BoxFuture<'static, Result<(), String>>;
    /// The thread's worktree, checkpoints or a diff (`git.diff`), for the worktree/diff tools.
    fn git_read(
        &self,
        thread_id: ThreadId,
        what: GitRead,
    ) -> BoxFuture<'static, Result<Value, String>>;
    /// Starts a delegated task (already approved): a child thread of `parent` running the
    /// prompt. Returns at least `task_id` (the child thread id).
    fn delegate(
        &self,
        parent: ThreadId,
        req: DelegateRequest,
        initiator: Initiator,
    ) -> BoxFuture<'static, Result<Value, String>>;
    /// A delegated task's progress, or its result once done (`done: true`). With `wait`, blocks
    /// until it is done or `wait` elapses.
    fn delegated_status(
        &self,
        parent: ThreadId,
        task: ThreadId,
        wait: Option<std::time::Duration>,
    ) -> BoxFuture<'static, Result<Value, String>>;
    /// The owner's threads (newest first), filtered by words of the title.
    fn thread_list(
        &self,
        own: ThreadId,
        query: Option<String>,
        limit: usize,
    ) -> BoxFuture<'static, Result<Value, String>> {
        let _ = (own, query, limit);
        Box::pin(async { Err("thread messaging is not available here".to_owned()) })
    }
    /// Posts a message into another thread as a turn; with `wait`, blocks until that thread
    /// answers (or `wait` elapses) and returns the answer.
    fn thread_send(
        &self,
        from: ThreadId,
        to: ThreadId,
        message: String,
        wait: Option<std::time::Duration>,
        initiator: Initiator,
    ) -> BoxFuture<'static, Result<Value, String>> {
        let _ = (from, to, message, wait, initiator);
        Box::pin(async { Err("thread messaging is not available here".to_owned()) })
    }
    /// Stops a delegated task's running turn.
    fn delegated_cancel(
        &self,
        parent: ThreadId,
        task: ThreadId,
    ) -> BoxFuture<'static, Result<(), String>>;
}

/// Which harness a delegated task runs on.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DelegateHarness {
    Claude,
    Codex,
    /// Gemini through an ACP agent (Antigravity `agy acp` or `gemini --acp`).
    Gemini,
    /// Any other ACP agent, by its id.
    Acp(String),
}

impl DelegateHarness {
    pub fn parse(s: &str) -> Option<Self> {
        let s = s.trim().to_ascii_lowercase();
        Some(match s.as_str() {
            "claude" | "claude-code" | "claude_code" => Self::Claude,
            "codex" => Self::Codex,
            "gemini" | "antigravity" | "agy" => Self::Gemini,
            _ => {
                let id = s.strip_prefix("acp:").unwrap_or(&s);
                if id.is_empty()
                    || id.len() > 64
                    || !id
                        .chars()
                        .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.'))
                {
                    return None;
                }
                Self::Acp(id.to_owned())
            }
        })
    }

    pub fn label(&self) -> &str {
        match self {
            Self::Claude => "Claude",
            Self::Codex => "Codex",
            Self::Gemini => "Gemini",
            Self::Acp(id) => id,
        }
    }
}

/// Where a delegated task works.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DelegateWorkspace {
    /// The parent's checkout, supervised: edits and commands need the user's approval in the
    /// child thread (the default).
    SharedReadOnly,
    /// A fresh worktree branched from the parent's, at the parent's permission mode.
    OwnWorktree,
}

/// A validated `delegate_task` call.
#[derive(Debug, Clone, PartialEq)]
pub struct DelegateRequest {
    pub prompt: String,
    pub harness: DelegateHarness,
    pub model: Option<String>,
    pub effort: Option<Effort>,
    pub account: Option<AccountId>,
    pub workspace: DelegateWorkspace,
    pub title: Option<String>,
}

/// Longest prompt a delegated task takes.
pub const MAX_DELEGATE_PROMPT: usize = 100_000;
/// Default and longest `wait` for `delegate_task`/`task_status`.
pub const DEFAULT_WAIT_SECS: u64 = 600;
pub const MAX_WAIT_SECS: u64 = 3_600;

impl DelegateRequest {
    pub fn parse(args: &Value) -> Result<Self, String> {
        let prompt = arg(args, "prompt").map(str::trim).unwrap_or("");
        if prompt.is_empty() {
            return Err("`prompt` is required".into());
        }
        if prompt.len() > MAX_DELEGATE_PROMPT {
            return Err(format!(
                "`prompt` is longer than {MAX_DELEGATE_PROMPT} bytes"
            ));
        }
        let harness = arg(args, "harness")
            .and_then(DelegateHarness::parse)
            .ok_or("`harness` is claude, codex or gemini (or another ACP agent's id)")?;
        let model = arg(args, "model")
            .map(str::trim)
            .filter(|m| !m.is_empty())
            .map(|m| {
                if m.len() > 128 || m.contains(char::is_whitespace) {
                    Err("`model` is a model id like `gpt-5.5` or `claude-opus-5-5`")
                } else {
                    Ok(m.to_owned())
                }
            })
            .transpose()?;
        let effort = match args.get("effort").filter(|v| !v.is_null()) {
            None => None,
            Some(v) => Some(
                serde_json::from_value::<Effort>(v.clone())
                    .map_err(|_| "`effort` is minimal, low, medium, high, xhigh or max")?,
            ),
        };
        let account = match arg(args, "account") {
            None => None,
            Some(a) => Some(
                a.parse::<AccountId>()
                    .map_err(|_| "`account` is a tandem account id")?,
            ),
        };
        let workspace = match arg(args, "workspace").unwrap_or("shared") {
            "shared" | "shared_read_only" | "read_only" => DelegateWorkspace::SharedReadOnly,
            "worktree" | "own" | "own_worktree" => DelegateWorkspace::OwnWorktree,
            _ => return Err("`workspace` is `shared` (default) or `worktree`".into()),
        };
        let title = arg(args, "title")
            .map(|t| t.trim().replace(['\n', '\r'], " "))
            .filter(|t| !t.is_empty())
            .map(|t| t.chars().take(80).collect());
        Ok(Self {
            prompt: prompt.to_owned(),
            harness,
            model,
            effort,
            account,
            workspace,
            title,
        })
    }

    /// The approval prompt's title.
    pub fn approval_title(&self) -> String {
        let model = self
            .model
            .as_deref()
            .map(|m| format!(" ({m})"))
            .unwrap_or_default();
        let place = match self.workspace {
            DelegateWorkspace::SharedReadOnly => "in this checkout, supervised",
            DelegateWorkspace::OwnWorktree => "in its own worktree",
        };
        format!(
            "Let the agent delegate a task to {}{model} {place}?",
            self.harness.label()
        )
    }
}

/// `wait` from tool arguments: `true` is the default wait, a number is seconds.
fn wait_arg(args: &Value) -> Option<std::time::Duration> {
    let secs = match args.get("wait") {
        Some(Value::Bool(true)) => args
            .get("timeout_seconds")
            .and_then(Value::as_u64)
            .unwrap_or(DEFAULT_WAIT_SECS),
        Some(Value::Number(n)) => n.as_u64()?,
        _ => return None,
    };
    Some(std::time::Duration::from_secs(secs.clamp(1, MAX_WAIT_SECS)))
}

/// Shortens a longer `wait` in a tool call's arguments to `max`.
pub fn shorten_wait(args: &mut Value, max: std::time::Duration) {
    if wait_arg(args).is_some_and(|w| w > max) {
        args["wait"] = json!(true);
        args["timeout_seconds"] = json!(max.as_secs());
    }
}

/// What a worktree/diff tool reads.
#[derive(Debug, Clone, PartialEq)]
pub enum GitRead {
    Diff(DiffTarget),
    Checkpoints,
    Worktree,
}

/// Longest diff text a tool returns.
const MAX_DIFF_BYTES: usize = 100_000;

/// A `git.diff` result as unified-diff text an agent reads, cut at `max` bytes.
pub fn render_diff(diff: &tandem_proto::Diff, max: usize) -> String {
    let mut out = String::new();
    let mut cut = diff.truncated;
    'files: for f in &diff.files {
        let old = f.old_path.as_deref().unwrap_or(&f.path);
        let mut part = format!(
            "diff --git a/{old} b/{}\n# {:?} +{} -{}\n",
            f.path, f.status, f.additions, f.deletions
        );
        if f.binary {
            part.push_str("Binary file\n");
        }
        for h in &f.hunks {
            part.push_str(&format!(
                "@@ -{},{} +{},{} @@ {}\n",
                h.old_start, h.old_lines, h.new_start, h.new_lines, h.header
            ));
            for l in &h.lines {
                let sign = match l.kind {
                    DiffLineKind::Context => ' ',
                    DiffLineKind::Add => '+',
                    DiffLineKind::Remove => '-',
                };
                part.push(sign);
                part.push_str(l.text.trim_end_matches('\n'));
                part.push('\n');
            }
        }
        if out.len() + part.len() > max {
            cut = true;
            break 'files;
        }
        out.push_str(&part);
    }
    if out.is_empty() && !cut {
        out.push_str("No changes.\n");
    }
    if cut {
        out.push_str("[diff truncated]\n");
    }
    out
}

/// Secret names agents may ask for: not the gateway's own namespaces or account keys.
pub fn requestable_secret(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= 128
        && !name.starts_with("mcp/")
        && !name.starts_with("oauth")
        && !name.starts_with("account/")
        && name != "tandem-probe"
        && name
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '-' | '.' | '/'))
}

/// The `tools/list` result.
pub fn list() -> Value {
    json!({"tools": [
        crate::harness::handoff::thread_read::tool_definition(),
        {
            "name": "request_secret",
            "description": "Get a secret the user stored in tandem for agents to use (an API key, \
                a password). The value is returned to you; never print it or write it to a file.",
            "inputSchema": {"type": "object", "required": ["name", "reason"], "properties": {
                "name": {"type": "string", "description": "The secret's name in tandem."},
                "reason": {"type": "string", "description": "Why you need it; shown in the transcript."}
            }}
        },
        {
            "name": "delegate_task",
            "description": "Hand a self-contained task to another coding agent (Claude Code, \
                Codex or Gemini) running as a subagent in a child tandem thread the user can \
                open. The subagent sees only `prompt`, so include everything it needs. By \
                default it works in this checkout and must ask the user before editing files or \
                running commands; `workspace: \"worktree\"` gives it its own git worktree \
                branched from this one. Returns a `task_id`; pass `wait: true` to block until it \
                finishes and get its final answer, or poll `task_status`. The user approves \
                each delegation.",
            "inputSchema": {"type": "object", "required": ["prompt", "harness"], "properties": {
                "prompt": {"type": "string", "description": "The full task for the subagent."},
                "harness": {"type": "string", "enum": ["claude", "codex", "gemini"],
                    "description": "Which agent runs it (another ACP agent's id also works)."},
                "model": {"type": "string", "description": "Model id; the harness default when \
                    omitted."},
                "effort": {"type": "string",
                    "enum": ["minimal", "low", "medium", "high", "xhigh", "max"]},
                "account": {"type": "string", "description": "tandem account id to run on; the \
                    harness's default account when omitted."},
                "workspace": {"type": "string", "enum": ["shared", "worktree"],
                    "description": "`shared` (default): this checkout, edits need approval. \
                    `worktree`: its own worktree at this thread's permission mode."},
                "title": {"type": "string", "description": "Short label for the transcript."},
                "wait": {"type": "boolean", "description": "Block until the task finishes."},
                "timeout_seconds": {"type": "integer", "description": "With `wait`: give up \
                    waiting after this long (default 600, max 3600; less for agents whose tool \
                    calls end sooner) and return `done: false`; the task keeps running."}
            }}
        },
        {
            "name": "task_status",
            "description": "Status of background work this thread started: a delegated task \
                (`task_id` from delegate_task; includes its final answer once done) or a \
                transcript item (`item_id`). `wait: true` blocks until a delegated task is done.",
            "inputSchema": {"type": "object", "properties": {
                "task_id": {"type": "string"},
                "item_id": {"type": "string"},
                "wait": {"type": "boolean"},
                "timeout_seconds": {"type": "integer"}
            }},
            "annotations": {"readOnlyHint": true}
        },
        {
            "name": "task_cancel",
            "description": "Stop background work this thread started: a delegated task \
                (`task_id`) or a transcript item (`item_id`).",
            "inputSchema": {"type": "object", "properties": {
                "task_id": {"type": "string"},
                "item_id": {"type": "string"}
            }}
        },
        {
            "name": "thread_list",
            "description": "List the user's other tandem threads (sessions), newest first: \
                thread_id, title, status, agent and project. Use it to find a thread to message \
                with `thread_send` or read with `thread_read`.",
            "inputSchema": {"type": "object", "properties": {
                "query": {"type": "string", "description": "Only threads whose title has all \
                    these words."},
                "limit": {"type": "integer", "minimum": 1,
                    "description": "Most threads (default 30, at most 100)."}
            }},
            "annotations": {"readOnlyHint": true}
        },
        {
            "name": "thread_send",
            "description": "Send a message to another of the user's tandem threads (another \
                agent session, found with `thread_list`). It arrives there as a new turn, \
                marked as coming from this thread, and queues if that thread is busy. With \
                `wait: true` this call blocks until that thread has answered and returns its \
                reply; otherwise it returns once delivered (read the answer later with \
                `thread_read`, or the other agent may reply with `thread_send`). The other \
                thread sees only `message`, so include the context it needs. Don't message \
                back a thread that is waiting on you: your answer already goes back to it.",
            "inputSchema": {"type": "object", "required": ["thread_id", "message"], "properties": {
                "thread_id": {"type": "string", "description": "The thread to message."},
                "message": {"type": "string"},
                "wait": {"type": "boolean", "description": "Block until it replies."},
                "timeout_seconds": {"type": "integer", "description": "With `wait`: give up \
                    waiting after this long (default 600, max 3600; less for agents whose tool \
                    calls end sooner) and return `done: false`; the thread keeps working."}
            }}
        },
        {
            "name": "git_diff",
            "description": "This thread's changes as a unified diff: `uncommitted` (work tree vs \
                HEAD, the default), `branch` (the thread's branch vs its base) or `turn` (what \
                one turn changed, by run id).",
            "inputSchema": {"type": "object", "properties": {
                "target": {"type": "string", "enum": ["uncommitted", "branch", "turn"]},
                "base": {"type": "string", "description": "Base branch for `branch`."},
                "run_id": {"type": "string", "description": "The turn's run id for `turn`."}
            }},
            "annotations": {"readOnlyHint": true}
        },
        {
            "name": "git_checkpoints",
            "description": "This thread's checkpoints: the work tree captured before and after \
                each turn, which the user can restore.",
            "inputSchema": {"type": "object", "properties": {}},
            "annotations": {"readOnlyHint": true}
        },
        {
            "name": "worktree_info",
            "description": "Where this thread works: its git worktree (path, branch, base) or \
                project directory.",
            "inputSchema": {"type": "object", "properties": {}},
            "annotations": {"readOnlyHint": true}
        }
    ]})
}

fn arg<'a>(args: &'a Value, k: &str) -> Option<&'a str> {
    args.get(k).and_then(Value::as_str)
}

/// Runs one tool. Every outcome is a tool result; refusals are `isError` results.
pub async fn call(
    backend: &dyn TandemBackend,
    secrets: &SecretStore,
    thread_id: ThreadId,
    initiator: &Initiator,
    name: &str,
    args: &Value,
) -> Value {
    let ask = |title: String, detail: Option<String>, owner_only: bool| {
        backend.approve(thread_id, title, detail, owner_only)
    };
    match policy::tandem_call(initiator, name) {
        Decision::Deny(why) => return tool_error(why),
        Decision::Allow | Decision::Ask(_) => {}
    }
    match name {
        "thread_read" => {
            let mut args = match args {
                Value::Object(_) => args.clone(),
                Value::Null => json!({}),
                _ => return tool_error("arguments must be an object"),
            };
            let target = match arg(&args, "thread_id") {
                None => thread_id,
                Some(s) => match s.parse::<ThreadId>() {
                    // M5: a capped (non-owner or tainted) turn reads only its own thread.
                    Ok(t) if t == thread_id || initiator.unconfined() => t,
                    Ok(_) => {
                        return tool_error(
                            "turns started by other people can only read their own thread",
                        );
                    }
                    Err(_) => return tool_error("thread_id is not a tandem thread id"),
                },
            };
            args["thread_id"] = json!(target);
            match backend
                .thread_read(thread_id, initiator.unconfined(), args)
                .await
            {
                Ok(v) => tool_text(serde_json::to_string_pretty(&v).unwrap_or_default()),
                Err(e) => tool_error(e),
            }
        }
        "request_secret" => {
            let Some(secret) = arg(args, "name").filter(|n| requestable_secret(n)) else {
                return tool_error("`name` must be a tandem secret name like `github/token`");
            };
            match secrets.get_async(secret).await {
                // Adding a key to tandem is the approval; policy already refused turns the
                // owner did not start.
                Ok(Some(value)) => tool_text(value),
                Ok(None) => tool_error(format!(
                    "no secret named `{secret}` is stored in tandem; ask the user to add it \
                     (Settings → MCP servers → Tokens and secrets) and try again"
                )),
                Err(_) => tool_error("tandem's secret store is unavailable"),
            }
        }
        "delegate_task" => {
            let req = match DelegateRequest::parse(args) {
                Ok(r) => r,
                Err(e) => return tool_error(e),
            };
            let detail: String = req.prompt.chars().take(500).collect();
            // Full access delegates without a prompt (policy); below that the prompt names the
            // agent, model and workspace.
            if matches!(policy::tandem_call(initiator, name), Decision::Ask(_))
                && !ask(req.approval_title(), Some(detail), false).await
            {
                return tool_error("the user declined the delegation");
            }
            let started = match backend.delegate(thread_id, req, initiator.clone()).await {
                Ok(v) => v,
                Err(e) => return tool_error(e),
            };
            let Some(wait) = wait_arg(args) else {
                return tool_text(serde_json::to_string_pretty(&started).unwrap_or_default());
            };
            let Some(task) = started["task_id"]
                .as_str()
                .and_then(|t| t.parse::<ThreadId>().ok())
            else {
                return tool_text(started.to_string());
            };
            match backend.delegated_status(thread_id, task, Some(wait)).await {
                Ok(v) => tool_text(serde_json::to_string_pretty(&v).unwrap_or_default()),
                Err(e) => tool_error(e),
            }
        }
        "task_status" | "task_cancel" if args.get("task_id").is_some() => {
            let Some(task) = arg(args, "task_id").and_then(|s| s.parse::<ThreadId>().ok()) else {
                return tool_error("task_id must be the id delegate_task returned");
            };
            if name == "task_status" {
                return match backend
                    .delegated_status(thread_id, task, wait_arg(args))
                    .await
                {
                    Ok(v) => tool_text(serde_json::to_string_pretty(&v).unwrap_or_default()),
                    Err(e) => tool_error(e),
                };
            }
            if let Decision::Ask(title) = policy::tandem_call(initiator, name)
                && !ask(title, None, false).await
            {
                return tool_error("the user declined");
            }
            match backend.delegated_cancel(thread_id, task).await {
                Ok(()) => tool_text("stop requested"),
                Err(e) => tool_error(e),
            }
        }
        "task_status" | "task_cancel" => {
            let Some(item_id) = arg(args, "item_id").and_then(|s| s.parse::<ItemId>().ok()) else {
                return tool_error("pass the task_id delegate_task returned, or a tandem item_id");
            };
            if name == "task_status" {
                return match backend.task_status(thread_id, item_id).await {
                    Ok(v) => tool_text(v.to_string()),
                    Err(e) => tool_error(e),
                };
            }
            if let Decision::Ask(title) = policy::tandem_call(initiator, name)
                && !ask(title, None, false).await
            {
                return tool_error("the user declined");
            }
            match backend
                .task_cancel(thread_id, item_id, initiator.clone())
                .await
            {
                Ok(()) => tool_text("stop requested"),
                Err(e) => tool_error(e),
            }
        }
        "thread_list" => {
            let limit = args
                .get("limit")
                .and_then(Value::as_u64)
                .map_or(30, |l| l.clamp(1, 100) as usize);
            let query = arg(args, "query").map(str::to_owned);
            match backend.thread_list(thread_id, query, limit).await {
                Ok(v) => tool_text(serde_json::to_string_pretty(&v).unwrap_or_default()),
                Err(e) => tool_error(e),
            }
        }
        "thread_send" => {
            let Some(to) = arg(args, "thread_id").and_then(|s| s.parse::<ThreadId>().ok()) else {
                return tool_error("thread_id must be a tandem thread id (see thread_list)");
            };
            let Some(message) = arg(args, "message") else {
                return tool_error("`message` is required");
            };
            match backend
                .thread_send(
                    thread_id,
                    to,
                    message.to_owned(),
                    wait_arg(args),
                    initiator.clone(),
                )
                .await
            {
                Ok(v) => tool_text(serde_json::to_string_pretty(&v).unwrap_or_default()),
                Err(e) => tool_error(e),
            }
        }
        "git_diff" | "git_checkpoints" | "worktree_info" => {
            let what = match name {
                "git_checkpoints" => GitRead::Checkpoints,
                "worktree_info" => GitRead::Worktree,
                _ => match arg(args, "target").unwrap_or("uncommitted") {
                    "uncommitted" => GitRead::Diff(DiffTarget::Uncommitted),
                    "branch" => GitRead::Diff(DiffTarget::Branch {
                        base: arg(args, "base").map(str::to_owned),
                    }),
                    "turn" => match arg(args, "run_id").and_then(|r| r.parse::<RunId>().ok()) {
                        Some(run_id) => GitRead::Diff(DiffTarget::Turn { run_id }),
                        None => return tool_error("`turn` needs the turn's run_id"),
                    },
                    _ => return tool_error("target is uncommitted, branch or turn"),
                },
            };
            let diff = matches!(what, GitRead::Diff(_));
            match backend.git_read(thread_id, what).await {
                Ok(v) if diff => match serde_json::from_value::<tandem_proto::Diff>(v) {
                    Ok(d) => tool_text(render_diff(&d, MAX_DIFF_BYTES)),
                    Err(e) => tool_error(e.to_string()),
                },
                Ok(v) => tool_text(serde_json::to_string_pretty(&v).unwrap_or_default()),
                Err(e) => tool_error(e),
            }
        }
        other => tool_error(format!("tandem has no tool `{other}`")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Mutex;
    use tandem_proto::RuntimeMode;

    /// Agents overshoot caps ("limit": 200), and an MCP client that checks arguments against
    /// the schema (agy) then fails the call before it reaches the handler, which would have
    /// clamped: "invalid arguments: - at '/limit': maximum: got 200, want 100".
    #[test]
    fn no_tool_schema_caps_a_number_the_handler_clamps() {
        fn has_maximum(v: &Value) -> bool {
            match v {
                Value::Object(o) => o.contains_key("maximum") || o.values().any(has_maximum),
                Value::Array(a) => a.iter().any(has_maximum),
                _ => false,
            }
        }
        let mut tools = list()["tools"].as_array().cloned().unwrap_or_default();
        tools.extend(crate::mcp::search::definitions(&[]));
        tools.push(crate::harness::handoff::thread_read::tool_definition());
        assert!(tools.len() > 3);
        for t in &tools {
            assert!(!has_maximum(&t["inputSchema"]), "{}", t["name"]);
        }
    }

    #[derive(Default)]
    struct Fake {
        approve: bool,
        asked: Mutex<Vec<String>>,
        cancelled: Mutex<Vec<ItemId>>,
        delegated: Mutex<Vec<DelegateRequest>>,
        waits: Mutex<Vec<(ThreadId, Option<std::time::Duration>)>>,
        stopped: Mutex<Vec<ThreadId>>,
        task: ThreadId,
    }

    impl TandemBackend for Fake {
        fn thread_read(
            &self,
            own: ThreadId,
            any: bool,
            args: Value,
        ) -> BoxFuture<'static, Result<Value, String>> {
            Box::pin(async move { Ok(json!({"own": own, "any": any, "args": args})) })
        }
        fn approve(
            &self,
            _: ThreadId,
            title: String,
            _: Option<String>,
            _: bool,
        ) -> BoxFuture<'static, bool> {
            self.asked.lock().unwrap().push(title);
            let a = self.approve;
            Box::pin(async move { a })
        }
        fn task_status(&self, _: ThreadId, i: ItemId) -> BoxFuture<'static, Result<Value, String>> {
            Box::pin(async move { Ok(json!({"item_id": i, "status": "in_progress"})) })
        }
        fn task_cancel(
            &self,
            _: ThreadId,
            i: ItemId,
            _: Initiator,
        ) -> BoxFuture<'static, Result<(), String>> {
            self.cancelled.lock().unwrap().push(i);
            Box::pin(async { Ok(()) })
        }
        fn delegate(
            &self,
            _: ThreadId,
            req: DelegateRequest,
            _: Initiator,
        ) -> BoxFuture<'static, Result<Value, String>> {
            self.delegated.lock().unwrap().push(req);
            let t = self.task;
            Box::pin(async move { Ok(json!({"task_id": t, "status": "running", "done": false})) })
        }
        fn delegated_status(
            &self,
            _: ThreadId,
            task: ThreadId,
            wait: Option<std::time::Duration>,
        ) -> BoxFuture<'static, Result<Value, String>> {
            self.waits.lock().unwrap().push((task, wait));
            let known = task == self.task;
            Box::pin(async move {
                if known {
                    Ok(json!({"task_id": task, "status": "completed", "done": true,
                              "result": "42"}))
                } else {
                    Err("that task_id is not a task this thread delegated".into())
                }
            })
        }
        fn delegated_cancel(
            &self,
            _: ThreadId,
            task: ThreadId,
        ) -> BoxFuture<'static, Result<(), String>> {
            self.stopped.lock().unwrap().push(task);
            Box::pin(async { Ok(()) })
        }
        fn git_read(
            &self,
            _: ThreadId,
            what: GitRead,
        ) -> BoxFuture<'static, Result<Value, String>> {
            Box::pin(async move {
                Ok(match what {
                    GitRead::Diff(target) => serde_json::to_value(tandem_proto::Diff {
                        target,
                        files: vec![tandem_proto::FileDiff {
                            path: "src/a.rs".into(),
                            old_path: None,
                            status: tandem_proto::FileStatus::Modified,
                            additions: 1,
                            deletions: 1,
                            binary: false,
                            hunks: vec![tandem_proto::Hunk {
                                old_start: 1,
                                old_lines: 1,
                                new_start: 1,
                                new_lines: 1,
                                header: String::new(),
                                lines: vec![
                                    tandem_proto::DiffLine {
                                        kind: DiffLineKind::Remove,
                                        text: "old".into(),
                                    },
                                    tandem_proto::DiffLine {
                                        kind: DiffLineKind::Add,
                                        text: "new".into(),
                                    },
                                ],
                            }],
                        }],
                        truncated: false,
                    })
                    .unwrap(),
                    GitRead::Checkpoints => json!([{"ordinal": 1}]),
                    GitRead::Worktree => json!({"worktree": null}),
                })
            })
        }
    }

    fn text(v: &Value) -> &str {
        v["content"][0]["text"].as_str().unwrap()
    }

    #[tokio::test]
    async fn tools_follow_policy() {
        let dir = tempfile::tempdir().unwrap();
        let secrets = SecretStore::open(&super::super::secrets::Backend::File, dir.path(), &[]);
        secrets.set("github/token", "s3cret").unwrap();
        let t = ThreadId::new();
        let other = ThreadId::new();
        let owner = Initiator::owner(RuntimeMode::FullAccess);
        let member = Initiator {
            owner: false,
            principal: None,
            cap: RuntimeMode::ApprovalRequired,
            turn_cap: None,
        };
        let no = Fake::default();
        let yes = Fake {
            approve: true,
            ..Fake::default()
        };

        let r = call(&no, &secrets, t, &member, "thread_read", &json!({})).await;
        assert!(text(&r).contains(&t.to_string()));
        // Paging arguments reach the shared implementation; the scope follows the initiator.
        let r = call(
            &no,
            &secrets,
            t,
            &member,
            "thread_read",
            &json!({"before_ordinal": 40, "limit": 5}),
        )
        .await;
        let v: Value = serde_json::from_str(text(&r)).unwrap();
        assert_eq!(v["args"]["before_ordinal"], 40);
        assert_eq!(v["args"]["thread_id"], json!(t));
        assert_eq!(v["any"], false);
        let def = &list()["tools"][0];
        assert_eq!(def["name"], "thread_read");
        assert!(def["inputSchema"]["properties"]["text_offset"].is_object());
        let r = call(
            &no,
            &secrets,
            t,
            &member,
            "thread_read",
            &json!({"thread_id": other.to_string()}),
        )
        .await;
        assert_eq!(r["isError"], true);
        let r = call(
            &no,
            &secrets,
            t,
            &owner,
            "thread_read",
            &json!({"thread_id": other.to_string()}),
        )
        .await;
        assert!(text(&r).contains(&other.to_string()));

        let args = json!({"name": "github/token", "reason": "push"});
        let r = call(&no, &secrets, t, &owner, "request_secret", &args).await;
        assert_eq!(text(&r), "s3cret", "a stored key needs no approval");
        let r = call(&yes, &secrets, t, &member, "request_secret", &args).await;
        assert_eq!(r["isError"], true, "members never get secrets");
        let tainted = Initiator {
            turn_cap: Some(tandem_proto::TurnCap::NON_OWNER_DEFAULT),
            ..owner.clone()
        };
        let r = call(&yes, &secrets, t, &tainted, "request_secret", &args).await;
        assert_eq!(r["isError"], true, "nor do threads others wrote in");
        for name in [
            "oauth/global/linear",
            "mcp/global/x/client_secret",
            "account/key",
        ] {
            secrets.set(name, "hidden").unwrap();
            let args = json!({ "name": name });
            let r = call(&yes, &secrets, t, &owner, "request_secret", &args).await;
            assert_eq!(r["isError"], true, "{name} is off limits");
            assert!(!text(&r).contains("hidden"));
        }
        let r = call(
            &yes,
            &secrets,
            t,
            &owner,
            "request_secret",
            &json!({"name": "missing"}),
        )
        .await;
        assert!(text(&r).contains("no secret named"));
        assert!(yes.asked.lock().unwrap().is_empty(), "never prompts");

        let item = ItemId::new();
        let r = call(
            &no,
            &secrets,
            t,
            &owner,
            "task_status",
            &json!({"item_id": item.to_string()}),
        )
        .await;
        assert!(text(&r).contains("in_progress"));
        let r = call(
            &no,
            &secrets,
            t,
            &member,
            "task_cancel",
            &json!({"item_id": item.to_string()}),
        )
        .await;
        assert_eq!(r["isError"], true, "capped member needs approval");
        let r = call(
            &no,
            &secrets,
            t,
            &owner,
            "task_cancel",
            &json!({"item_id": item.to_string()}),
        )
        .await;
        assert_eq!(text(&r), "stop requested");
        assert_eq!(*no.cancelled.lock().unwrap(), [item]);

        // Review B12: worktree/diff tools.
        let names: Vec<String> = list()["tools"]
            .as_array()
            .unwrap()
            .iter()
            .map(|t| t["name"].as_str().unwrap().to_owned())
            .collect();
        for n in ["git_diff", "git_checkpoints", "worktree_info"] {
            assert!(names.contains(&n.to_owned()), "{names:?}");
        }
        let r = call(&no, &secrets, t, &member, "git_diff", &json!({})).await;
        assert!(text(&r).contains("diff --git a/src/a.rs b/src/a.rs"), "{r}");
        assert!(text(&r).contains("-old\n+new"), "{r}");
        let r = call(
            &no,
            &secrets,
            t,
            &member,
            "git_diff",
            &json!({"target": "turn"}),
        )
        .await;
        assert_eq!(r["isError"], true, "turn needs a run id");
        let r = call(&no, &secrets, t, &member, "git_checkpoints", &json!({})).await;
        assert!(text(&r).contains("ordinal"));
    }

    #[test]
    fn delegate_requests_parse() {
        let r = DelegateRequest::parse(&json!({
            "prompt": "  review src/a.rs ", "harness": "Codex", "model": "gpt-5.5",
            "effort": "high", "workspace": "worktree", "title": "Review\nit"
        }))
        .unwrap();
        assert_eq!(r.prompt, "review src/a.rs");
        assert_eq!(r.harness, DelegateHarness::Codex);
        assert_eq!(r.model.as_deref(), Some("gpt-5.5"));
        assert_eq!(r.effort, Some(Effort::High));
        assert_eq!(r.workspace, DelegateWorkspace::OwnWorktree);
        assert_eq!(r.title.as_deref(), Some("Review it"));
        assert!(
            r.approval_title()
                .contains("Codex (gpt-5.5) in its own worktree")
        );

        let d = DelegateRequest::parse(&json!({"prompt": "x", "harness": "gemini"})).unwrap();
        assert_eq!(d.harness, DelegateHarness::Gemini);
        assert_eq!(
            d.workspace,
            DelegateWorkspace::SharedReadOnly,
            "read-only by default"
        );
        assert_eq!(
            DelegateHarness::parse("acp:goose"),
            Some(DelegateHarness::Acp("goose".into()))
        );
        for bad in [
            json!({"harness": "codex"}),
            json!({"prompt": "  ", "harness": "codex"}),
            json!({"prompt": "x"}),
            json!({"prompt": "x", "harness": "rm -rf"}),
            json!({"prompt": "x", "harness": "codex", "effort": "huge"}),
            json!({"prompt": "x", "harness": "codex", "model": "a b"}),
            json!({"prompt": "x", "harness": "codex", "account": "nope"}),
            json!({"prompt": "x", "harness": "codex", "workspace": "elsewhere"}),
            json!({"prompt": "x".repeat(MAX_DELEGATE_PROMPT + 1), "harness": "codex"}),
        ] {
            assert!(DelegateRequest::parse(&bad).is_err(), "{bad}");
        }
        assert_eq!(wait_arg(&json!({})), None);
        assert_eq!(
            wait_arg(&json!({"wait": true})),
            Some(std::time::Duration::from_secs(DEFAULT_WAIT_SECS))
        );
        assert_eq!(
            wait_arg(&json!({"wait": true, "timeout_seconds": 99_999})),
            Some(std::time::Duration::from_secs(MAX_WAIT_SECS))
        );
    }

    #[test]
    fn long_waits_are_shortened_and_others_left_alone() {
        let max = std::time::Duration::from_secs(150);
        for mut long in [
            json!({"wait": true}),
            json!({"wait": true, "timeout_seconds": 600}),
            json!({"wait": 600}),
        ] {
            shorten_wait(&mut long, max);
            assert_eq!(wait_arg(&long), Some(max), "{long}");
        }
        for args in [
            json!({}),
            json!({"wait": false, "timeout_seconds": 600}),
            json!({"wait": true, "timeout_seconds": 20}),
            json!({"wait": 20}),
        ] {
            let mut same = args.clone();
            shorten_wait(&mut same, max);
            assert_eq!(same, args);
        }
    }

    #[tokio::test]
    async fn delegate_task_asks_and_follows_policy() {
        let dir = tempfile::tempdir().unwrap();
        let secrets = SecretStore::open(&super::super::secrets::Backend::File, dir.path(), &[]);
        let t = ThreadId::new();
        let owner = Initiator::owner(RuntimeMode::ApprovalRequired);
        let member = Initiator {
            owner: false,
            principal: None,
            cap: RuntimeMode::FullAccess,
            turn_cap: None,
        };
        let args = json!({"prompt": "count the files", "harness": "codex"});

        // The owner's full-access turn delegates without a prompt.
        let full = Fake::default();
        let r = call(
            &full,
            &secrets,
            t,
            &Initiator::owner(RuntimeMode::FullAccess),
            "delegate_task",
            &args,
        )
        .await;
        assert_ne!(r["isError"], true, "{r}");
        assert!(full.asked.lock().unwrap().is_empty());
        assert_eq!(full.delegated.lock().unwrap().len(), 1);
        let def = list()["tools"]
            .as_array()
            .unwrap()
            .iter()
            .find(|d| d["name"] == "delegate_task")
            .cloned()
            .unwrap();
        assert_eq!(def["inputSchema"]["required"], json!(["prompt", "harness"]));

        // Declined: nothing starts.
        let no = Fake::default();
        let r = call(&no, &secrets, t, &owner, "delegate_task", &args).await;
        assert_eq!(r["isError"], true);
        assert_eq!(no.asked.lock().unwrap().len(), 1);
        assert!(no.delegated.lock().unwrap().is_empty());

        // Members never delegate, and are not even asked.
        let yes = Fake {
            approve: true,
            ..Fake::default()
        };
        let r = call(&yes, &secrets, t, &member, "delegate_task", &args).await;
        assert_eq!(r["isError"], true);
        assert!(yes.asked.lock().unwrap().is_empty());

        // Bad arguments are refused before the prompt.
        let r = call(
            &yes,
            &secrets,
            t,
            &owner,
            "delegate_task",
            &json!({"prompt": "x"}),
        )
        .await;
        assert_eq!(r["isError"], true);
        assert!(yes.asked.lock().unwrap().is_empty());

        // Approved: starts and returns the task id without waiting.
        let r = call(&yes, &secrets, t, &owner, "delegate_task", &args).await;
        let v: Value = serde_json::from_str(text(&r)).unwrap();
        assert_eq!(v["task_id"], json!(yes.task));
        assert_eq!(
            yes.delegated.lock().unwrap()[0].harness,
            DelegateHarness::Codex
        );
        assert!(yes.asked.lock().unwrap()[0].contains("Codex"));
        assert!(yes.waits.lock().unwrap().is_empty());

        // `wait: true` blocks on the result.
        let mut wait = args.clone();
        wait["wait"] = json!(true);
        wait["timeout_seconds"] = json!(5);
        let r = call(&yes, &secrets, t, &owner, "delegate_task", &wait).await;
        let v: Value = serde_json::from_str(text(&r)).unwrap();
        assert_eq!(v["result"], "42");
        assert_eq!(
            yes.waits.lock().unwrap()[0],
            (yes.task, Some(std::time::Duration::from_secs(5)))
        );

        // task_status / task_cancel by task_id.
        let r = call(
            &yes,
            &secrets,
            t,
            &member,
            "task_status",
            &json!({"task_id": yes.task.to_string()}),
        )
        .await;
        assert!(text(&r).contains("\"done\": true"), "{r}");
        let r = call(
            &yes,
            &secrets,
            t,
            &owner,
            "task_status",
            &json!({"task_id": ThreadId::new().to_string()}),
        )
        .await;
        assert_eq!(r["isError"], true);
        let r = call(
            &yes,
            &secrets,
            t,
            &owner,
            "task_status",
            &json!({"task_id": "x"}),
        )
        .await;
        assert_eq!(r["isError"], true);
        let r = call(
            &yes,
            &secrets,
            t,
            &owner,
            "task_cancel",
            &json!({"task_id": yes.task.to_string()}),
        )
        .await;
        assert_eq!(text(&r), "stop requested");
        assert_eq!(*yes.stopped.lock().unwrap(), [yes.task]);
        let r = call(&yes, &secrets, t, &owner, "task_status", &json!({})).await;
        assert_eq!(r["isError"], true);
    }

    #[test]
    fn diffs_render_within_the_cap() {
        let file = |p: &str| tandem_proto::FileDiff {
            path: p.into(),
            old_path: None,
            status: tandem_proto::FileStatus::Added,
            additions: 1,
            deletions: 0,
            binary: false,
            hunks: vec![tandem_proto::Hunk {
                old_start: 0,
                old_lines: 0,
                new_start: 1,
                new_lines: 1,
                header: String::new(),
                lines: vec![tandem_proto::DiffLine {
                    kind: DiffLineKind::Add,
                    text: "x".repeat(100),
                }],
            }],
        };
        let d = tandem_proto::Diff {
            target: DiffTarget::Uncommitted,
            files: (0..10).map(|i| file(&format!("f{i}"))).collect(),
            truncated: false,
        };
        let out = render_diff(&d, 500);
        assert!(
            out.len() < 600 && out.ends_with("[diff truncated]\n"),
            "{out}"
        );
        let empty = tandem_proto::Diff {
            target: DiffTarget::Uncommitted,
            files: vec![],
            truncated: false,
        };
        assert_eq!(render_diff(&empty, 500), "No changes.\n");
    }
}
