//! ACP `terminal/*` client methods on top of daemon PTYs (R3 §ACP, SPEC §5): an ACP agent's
//! commands run in real daemon terminals, so every viewer of the thread can attach to the same
//! PTY (`pty.list` / `pty.attach`) while the agent reads its output here.
//!
//! The M1 ACP driver advertises `clientCapabilities.terminal = true` and forwards the five
//! methods to [`AcpTerminals::handle`] (one per session). Shapes follow the ACP v1 schema
//! (`terminal/create {sessionId, command, args?, env?: [{name, value}], cwd?, outputByteLimit?}`
//! → `{terminalId}`; `terminal/output` → `{output, truncated, exitStatus?}`;
//! `terminal/wait_for_exit` → `{exitCode, signal}`; `terminal/kill` and `terminal/release` →
//! `{}`), as T3's client implements them (`~/ref/t3code/packages/effect-acp/src/rpc.ts:10-29`).
//!
//! Output is the program's text with escape sequences removed and carriage returns applied the
//! way a terminal would (a progress bar's redraws collapse to its last state), kept to
//! `outputByteLimit` by dropping whole characters from the front.

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::{Arc, Mutex, PoisonError};

use serde::Deserialize;
use serde_json::{Value, json};
use tandem_proto::{PtyId, ThreadId};
use tokio::sync::watch;

use super::{PtyExit, PtyService, PtySpec};

/// Default output cap when the agent sets none (Zed uses 1 MiB-scale limits too).
pub const DEFAULT_OUTPUT_LIMIT: usize = 1024 * 1024;
const COLS: u16 = 120;
const ROWS: u16 = 40;

/// A JSON-RPC error for the ACP driver to return as-is.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("{message}")]
pub struct AcpError {
    pub code: i64,
    pub message: String,
}

impl AcpError {
    fn invalid(m: impl Into<String>) -> Self {
        Self {
            code: -32602,
            message: m.into(),
        }
    }
    fn internal(m: impl Into<String>) -> Self {
        Self {
            code: -32603,
            message: m.into(),
        }
    }
    fn method(m: &str) -> Self {
        Self {
            code: -32601,
            message: format!("unknown method {m}"),
        }
    }
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct EnvVar {
    name: String,
    value: String,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct CreateParams {
    command: String,
    #[serde(default)]
    args: Vec<String>,
    #[serde(default)]
    env: Vec<EnvVar>,
    #[serde(default)]
    cwd: Option<String>,
    #[serde(default)]
    output_byte_limit: Option<u64>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct TerminalParams {
    terminal_id: String,
}

/// Plain-text rendering of terminal output (see the module docs).
#[derive(Debug, Default)]
pub struct TextCapture {
    text: String,
    /// Where the current line starts in `text` (a bare CR rewinds here).
    line_start: usize,
    /// Bytes after a CR that is not yet known to be part of CRLF.
    pending_cr: bool,
    esc: Esc,
    /// An incomplete UTF-8 sequence carried to the next chunk.
    partial: Vec<u8>,
    limit: usize,
    truncated: bool,
}

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
enum Esc {
    #[default]
    None,
    /// After ESC.
    Start,
    /// CSI: until a final byte 0x40..=0x7e.
    Csi,
    /// OSC / DCS / APC / PM / SOS: until BEL or ESC \.
    Str,
    /// ESC seen inside a string sequence.
    StrEscape,
    /// ESC + intermediate bytes (charset selection etc.): one more byte.
    Intermediate,
}

impl TextCapture {
    pub fn new(limit: usize) -> Self {
        Self {
            limit,
            ..Self::default()
        }
    }

    pub fn text(&self) -> &str {
        &self.text
    }

    pub fn truncated(&self) -> bool {
        self.truncated
    }

    pub fn push(&mut self, bytes: &[u8]) {
        let mut buf = std::mem::take(&mut self.partial);
        buf.extend_from_slice(bytes);
        let (valid, rest) = match std::str::from_utf8(&buf) {
            Ok(s) => (s.to_owned(), Vec::new()),
            Err(e) => {
                let ok = e.valid_up_to();
                let tail = &buf[ok..];
                // A truncated sequence at the end waits for more bytes; anything else is junk.
                if e.error_len().is_none() {
                    (
                        String::from_utf8_lossy(&buf[..ok]).into_owned(),
                        tail.to_vec(),
                    )
                } else {
                    (String::from_utf8_lossy(&buf).into_owned(), Vec::new())
                }
            }
        };
        self.partial = rest;
        for c in valid.chars() {
            self.char(c);
        }
        self.enforce_limit();
    }

    fn char(&mut self, c: char) {
        match self.esc {
            Esc::Start => {
                self.esc = match c {
                    '[' => Esc::Csi,
                    ']' | 'P' | '_' | '^' | 'X' => Esc::Str,
                    ' '..='/' => Esc::Intermediate,
                    _ => Esc::None,
                };
                return;
            }
            Esc::Csi => {
                if ('\u{40}'..='\u{7e}').contains(&c) {
                    self.esc = Esc::None;
                }
                return;
            }
            Esc::Str => {
                match c {
                    '\x07' => self.esc = Esc::None,
                    '\x1b' => self.esc = Esc::StrEscape,
                    _ => {}
                }
                return;
            }
            Esc::StrEscape => {
                self.esc = if c == '\\' { Esc::None } else { Esc::Str };
                return;
            }
            Esc::Intermediate => {
                self.esc = Esc::None;
                return;
            }
            Esc::None => {}
        }
        if self.pending_cr {
            self.pending_cr = false;
            if c != '\n' {
                // A bare CR: the line is redrawn from its start.
                self.text.truncate(self.line_start);
            }
        }
        match c {
            '\x1b' => self.esc = Esc::Start,
            '\r' => self.pending_cr = true,
            '\n' => {
                self.text.push('\n');
                self.line_start = self.text.len();
            }
            '\x08' => {
                if self.text.len() > self.line_start {
                    self.text.pop();
                }
            }
            '\t' => self.text.push('\t'),
            c if c.is_control() => {}
            c => self.text.push(c),
        }
    }

    fn enforce_limit(&mut self) {
        if self.text.len() <= self.limit {
            return;
        }
        let mut cut = self.text.len() - self.limit;
        while !self.text.is_char_boundary(cut) {
            cut += 1;
        }
        self.text.drain(..cut);
        self.line_start = self.line_start.saturating_sub(cut);
        self.truncated = true;
    }
}

#[derive(Debug)]
struct Terminal {
    pty_id: PtyId,
    capture: Arc<Mutex<TextCapture>>,
    /// Set once the output stream ended (the process exited and its output drained) and the
    /// exit status, when known, is in `exit`.
    drained: watch::Receiver<bool>,
    /// The exit, recorded here as soon as it is known: the PTY itself may leave the manager
    /// (closed by `terminal/kill`, or dropped by exited-PTY retention) while the agent still
    /// asks about the terminal.
    exit: Arc<Mutex<Option<PtyExit>>>,
}

/// One ACP session's terminals.
pub struct AcpTerminals {
    pty: Arc<dyn PtyService>,
    thread_id: Option<ThreadId>,
    default_cwd: PathBuf,
    terminals: Mutex<HashMap<String, Arc<Terminal>>>,
    /// The agent's OS sandbox: every command runs wrapped in it (SPEC §10.6).
    sandbox: Option<Arc<crate::sandbox::TerminalSandbox>>,
}

impl std::fmt::Debug for AcpTerminals {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("AcpTerminals")
            .field("thread_id", &self.thread_id)
            .finish_non_exhaustive()
    }
}

fn lock<T>(m: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    m.lock().unwrap_or_else(PoisonError::into_inner)
}

/// POSIX signal names for ACP's `signal` string.
pub fn signal_name(sig: i32) -> String {
    let name = match sig {
        1 => "SIGHUP",
        2 => "SIGINT",
        3 => "SIGQUIT",
        4 => "SIGILL",
        6 => "SIGABRT",
        8 => "SIGFPE",
        9 => "SIGKILL",
        11 => "SIGSEGV",
        13 => "SIGPIPE",
        14 => "SIGALRM",
        15 => "SIGTERM",
        _ => return format!("SIG{sig}"),
    };
    name.to_owned()
}

fn exit_json(e: PtyExit) -> Value {
    match e {
        PtyExit::Code(c) => json!({"exitCode": c, "signal": null}),
        PtyExit::Signal(s) => json!({"exitCode": null, "signal": signal_name(s)}),
    }
}

impl AcpTerminals {
    /// `default_cwd` is the session's working directory (thread worktree or project).
    pub fn new(
        pty: Arc<dyn PtyService>,
        thread_id: Option<ThreadId>,
        default_cwd: PathBuf,
    ) -> Self {
        Self {
            pty,
            thread_id,
            default_cwd,
            terminals: Mutex::default(),
            sandbox: None,
        }
    }

    /// Runs every command inside `sandbox` (the agent session's own spec).
    pub fn with_sandbox(mut self, sandbox: Option<Arc<crate::sandbox::TerminalSandbox>>) -> Self {
        self.sandbox = sandbox;
        self
    }

    /// Handles one client-side ACP method; `Ok` is the JSON-RPC result.
    pub async fn handle(&self, method: &str, params: Value) -> Result<Value, AcpError> {
        match method {
            "terminal/create" => self.create(params).await,
            "terminal/output" => self.output(params),
            "terminal/wait_for_exit" => self.wait_for_exit(params).await,
            "terminal/kill" => self.kill(params).await,
            "terminal/release" => self.release(params).await,
            m => Err(AcpError::method(m)),
        }
    }

    /// The PTY behind an ACP terminal id (the UI attaches to it).
    pub fn pty_id(&self, terminal_id: &str) -> Option<PtyId> {
        lock(&self.terminals).get(terminal_id).map(|t| t.pty_id)
    }

    fn get(&self, params: Value) -> Result<(String, Arc<Terminal>), AcpError> {
        let p: TerminalParams =
            serde_json::from_value(params).map_err(|e| AcpError::invalid(e.to_string()))?;
        let t = lock(&self.terminals)
            .get(&p.terminal_id)
            .cloned()
            .ok_or_else(|| AcpError::invalid(format!("unknown terminal {}", p.terminal_id)))?;
        Ok((p.terminal_id, t))
    }

    async fn create(&self, params: Value) -> Result<Value, AcpError> {
        let p: CreateParams =
            serde_json::from_value(params).map_err(|e| AcpError::invalid(e.to_string()))?;
        if p.command.is_empty() {
            return Err(AcpError::invalid("command is empty"));
        }
        let cwd = match p.cwd {
            Some(c) => {
                let c = PathBuf::from(c);
                if !c.is_absolute() {
                    return Err(AcpError::invalid("cwd must be an absolute path"));
                }
                c
            }
            None => self.default_cwd.clone(),
        };
        let limit = p.output_byte_limit.map_or(DEFAULT_OUTPUT_LIMIT, |l| {
            usize::try_from(l).unwrap_or(usize::MAX)
        });
        let mut command = vec![p.command];
        command.extend(p.args);
        // The agent is confined; a command it has the daemon run must be too, or reading
        // `~/.tandem` through `terminal/output` would undo the agent's sandbox.
        if let Some(sb) = &self.sandbox {
            command = sb.wrap(command);
        }
        // SPEC §10.6: the terminal is an agent process; a marker in its environment finds its
        // pid for the spawn registry (the PTY manager does not report it).
        let marker = format!("TANDEM_SPAWN={}", tandem_proto::OpId::new());
        let mut env: Vec<(String, String)> = p.env.into_iter().map(|e| (e.name, e.value)).collect();
        env.push((
            "TANDEM_SPAWN".into(),
            marker["TANDEM_SPAWN=".len()..].to_owned(),
        ));
        let gate = crate::sandbox::spawning();
        let handle = self
            .pty
            .open(PtySpec {
                thread_id: self.thread_id,
                cwd,
                cols: COLS,
                rows: ROWS,
                command: Some(command),
                env,
                agent: true,
            })
            .await
            .map_err(|e| AcpError::internal(e.to_string()))?;
        let pid = crate::sandbox::child_with_env(&marker);
        if pid.is_none() && cfg!(target_os = "linux") {
            tracing::warn!(
                "could not find an ACP terminal's pid; it is not a registered agent tree"
            );
        }
        crate::sandbox::register(
            pid.unwrap_or(0),
            crate::sandbox::SpawnKind::AgentTerminal,
            self.thread_id,
            None,
        );
        drop(gate);
        let capture = Arc::new(Mutex::new(TextCapture::new(limit)));
        let exit = Arc::new(Mutex::new(None));
        let (done_tx, drained) = watch::channel(false);
        let sink = capture.clone();
        let mut output = handle.output;
        // Subscribed now, while the PTY is surely still in the manager.
        let pty = self.pty.clone();
        let id = handle.id;
        let waiter = tokio::spawn(async move { pty.wait(id).await.ok() });
        let slot = exit.clone();
        tokio::spawn(async move {
            while let Some(chunk) = output.recv().await {
                lock(&sink).push(&chunk);
            }
            if let Ok(Some(e)) = waiter.await {
                lock(&slot).get_or_insert(e);
            }
            let _ = done_tx.send(true);
        });
        let terminal_id = handle.id.to_string();
        lock(&self.terminals).insert(
            terminal_id.clone(),
            Arc::new(Terminal {
                pty_id: handle.id,
                capture,
                drained,
                exit,
            }),
        );
        Ok(json!({ "terminalId": terminal_id }))
    }

    fn output(&self, params: Value) -> Result<Value, AcpError> {
        let (_, t) = self.get(params)?;
        // Report the exit only with the complete output.
        let exit = if *t.drained.borrow() {
            *lock(&t.exit)
        } else {
            None
        };
        let cap = lock(&t.capture);
        let mut out = json!({ "output": cap.text(), "truncated": cap.truncated() });
        if let Some(e) = exit {
            out["exitStatus"] = exit_json(e);
        }
        Ok(out)
    }

    async fn wait_for_exit(&self, params: Value) -> Result<Value, AcpError> {
        let (_, t) = self.get(params)?;
        let mut drained = t.drained.clone();
        let _ = drained.wait_for(|d| *d).await;
        let exit = (*lock(&t.exit))
            .ok_or_else(|| AcpError::internal("the terminal's exit status was lost"))?;
        Ok(exit_json(exit))
    }

    async fn kill(&self, params: Value) -> Result<Value, AcpError> {
        let (_, t) = self.get(params)?;
        // Kill keeps the terminal (and its output) until release; the PTY itself is closed.
        if lock(&t.exit).is_none() {
            match self.pty.close(t.pty_id).await {
                Ok(e) => {
                    lock(&t.exit).get_or_insert(e);
                }
                // Already gone: it exited, and the output task records how.
                Err(super::PtyError::NotFound) => {}
                Err(e) => return Err(AcpError::internal(e.to_string())),
            }
        }
        Ok(json!({}))
    }

    async fn release(&self, params: Value) -> Result<Value, AcpError> {
        let (id, t) = self.get(params)?;
        lock(&self.terminals).remove(&id);
        // Closing an exited PTY just drops it; a running one is killed first.
        match self.pty.close(t.pty_id).await {
            Ok(_) | Err(super::PtyError::NotFound) => Ok(json!({})),
            Err(e) => Err(AcpError::internal(e.to_string())),
        }
    }

    /// Kills and forgets every terminal (session end).
    pub async fn release_all(&self) {
        let all: Vec<_> = lock(&self.terminals).drain().map(|(_, t)| t).collect();
        for t in all {
            let _ = self.pty.close(t.pty_id).await;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn cap(chunks: &[&[u8]], limit: usize) -> TextCapture {
        let mut c = TextCapture::new(limit);
        for ch in chunks {
            c.push(ch);
        }
        c
    }

    #[test]
    fn strips_escapes_and_normalizes_line_endings() {
        let c = cap(
            &[b"\x1b[1;32mok\x1b[0m test a\r\n\x1b]0;title\x07next\x1b(B line\r\n"],
            1000,
        );
        assert_eq!(c.text(), "ok test a\nnext line\n");
    }

    #[test]
    fn carriage_return_redraws_the_line() {
        let c = cap(
            &[b"progress 10%\rprogress 50%\r", b"\nprogress 100%\r\ndone"],
            1000,
        );
        assert_eq!(c.text(), "progress 50%\nprogress 100%\ndone");
    }

    #[test]
    fn sequences_and_utf8_split_across_chunks() {
        let s = "héllo";
        let b = s.as_bytes();
        let c = cap(
            &[
                b"\x1b[3",
                b"1mred",
                &b[..2],
                &b[2..],
                b"\x1b]2;t",
                b"\x1b\\!",
            ],
            1000,
        );
        assert_eq!(c.text(), "redhéllo!");
    }

    #[test]
    fn limit_keeps_the_tail_on_a_char_boundary() {
        let c = cap(&["ααααα".as_bytes(), b"xyz"], 6);
        assert!(c.truncated());
        assert!(c.text().len() <= 6);
        assert!(c.text().ends_with("xyz"));
        assert_eq!(c.text(), "αxyz");
        assert!(!cap(&[b"short"], 6).truncated());
    }

    #[test]
    fn signal_names() {
        assert_eq!(signal_name(15), "SIGTERM");
        assert_eq!(signal_name(64), "SIG64");
    }
}
