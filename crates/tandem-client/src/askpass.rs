//! Askpass (SPEC §9). ssh runs `SSH_ASKPASS` (the `tandem-askpass` sidecar) for every prompt
//! when `SSH_ASKPASS_REQUIRE=force`; the helper forwards the prompt to this server over a unix
//! socket in a per-launch 0700 directory, authenticated with a per-launch token compared in
//! constant time, and prints whatever the user answered.
//!
//! Prompt text comes from the remote host or its ssh server and is **untrusted**: it is shown
//! verbatim as text (control and bidi characters stripped), labeled with the host alias.
//!
//! Every ssh child of a connection inherits the askpass environment, including a
//! `ProxyJump`/`ProxyCommand` ssh to a bastion, so the connection id alone does not say which
//! machine is asking. A password prompt is only bound to the registered target (and so may be
//! filled from or saved to the Keychain) when its OpenSSH wording names the target's resolved
//! `user@hostname` ([`Prompt::keychain_key`]); a prompt naming another machine is labeled with
//! that machine "via" the alias.
//!
//! Prompts end when answered, when the helper hangs up (ssh killed it, e.g. after a FIDO touch
//! notification), or when the connection's attach ends ([`AskpassServer::cancel_conn`]); each
//! of those sends [`AskpassEvent::Withdrawn`] so the UI drops the dialog.
//! Host-key confirmations ("Are you sure you want to continue connecting") are classified and
//! routed to a fingerprint-compare dialog; they can only be answered with
//! [`Answer::AcceptHostKey`] / [`Answer::Cancel`], never with typed text, and nothing here
//! ever answers on its own.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use serde::{Deserialize, Serialize};
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::net::UnixStream;
use tokio::sync::{mpsc, oneshot};

pub const ENV_SOCK: &str = "TANDEM_ASKPASS_SOCK";
pub const ENV_TOKEN: &str = "TANDEM_ASKPASS_TOKEN";
pub const ENV_CONN: &str = "TANDEM_ASKPASS_CONN";
/// Longest request line the server reads.
const MAX_LINE: usize = 16 * 1024;

/// Helper → server.
#[derive(Debug, Serialize, Deserialize)]
pub struct HelperRequest {
    pub token: String,
    pub conn: String,
    pub prompt: String,
    /// `SSH_ASKPASS_PROMPT` as ssh set it: `confirm` (yes/no), `none` (notification only; ssh
    /// kills the helper when done) or empty (text entry).
    #[serde(default)]
    pub mode: String,
}

/// The machine a connection was opened for, from `ssh -G`.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct HostIdentity {
    /// What the UI calls it (the ssh alias).
    pub label: String,
    pub user: String,
    pub hostname: String,
    pub port: u16,
    /// `HostKeyAlias`, which OpenSSH prints in prompts instead of the hostname when set.
    pub host_key_alias: Option<String>,
}

impl HostIdentity {
    /// A label with no resolved identity: nothing from it is ever bound to the Keychain.
    pub fn label_only(label: &str) -> Self {
        Self {
            label: label.to_string(),
            ..Self::default()
        }
    }

    /// Whether `user@host` (from a prompt) is this machine.
    fn is(&self, user: &str, host: &str) -> bool {
        !self.user.is_empty()
            && user == self.user
            && (host.eq_ignore_ascii_case(&self.hostname)
                || self
                    .host_key_alias
                    .as_deref()
                    .is_some_and(|a| host.eq_ignore_ascii_case(a)))
    }

    /// Keychain account for this machine's password: per user, host and port (SPEC §9).
    pub fn keychain_key(&self) -> String {
        format!("{}@{}:{}", self.user, self.hostname, self.port)
    }
}

/// The `user@host` an OpenSSH password prompt names: `user@host's password:` (password auth)
/// or the `(user@host) ` prefix OpenSSH ≥ 8.4 puts on keyboard-interactive prompts.
pub fn named_identity(text: &str) -> Option<(&str, &str)> {
    let t = text.trim();
    let who = if let Some(rest) = t.strip_prefix('(') {
        let (who, prompt) = rest.split_once(") ")?;
        if !prompt.to_ascii_lowercase().contains("password") {
            return None;
        }
        who
    } else {
        t.strip_suffix("'s password:")?
    };
    let (user, host) = who.rsplit_once('@')?;
    let ok = |s: &str| !s.is_empty() && !s.chars().any(|c| c.is_whitespace() || c == '@');
    (ok(user) && ok(host)).then_some((user, host))
}

/// What the server tells its owner.
#[derive(Debug)]
pub enum AskpassEvent {
    Prompt(Prompt),
    /// The prompt is gone (its ssh exited, or the attach ended): close its dialog.
    Withdrawn {
        id: u64,
    },
}

/// Server → helper. `answer: None` makes the helper exit non-zero (ssh treats it as cancel).
#[derive(Debug, Serialize, Deserialize)]
pub struct HelperReply {
    pub answer: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum PromptKind {
    /// First connection to an unknown host key. Compare `fingerprint` out of band.
    HostKey {
        fingerprint: Option<String>,
        key_type: Option<String>,
    },
    /// Private key passphrase.
    Passphrase,
    /// Account password (`user@host's password:`).
    Password,
    /// One-time / verification code (keyboard-interactive).
    Code,
    /// A yes/no question (`SSH_ASKPASS_PROMPT=confirm`, e.g. agent key-use confirmation).
    Confirm,
    /// A notification that takes no answer (`SSH_ASKPASS_PROMPT=none`, e.g. "Confirm user
    /// presence for key ..." while a FIDO key waits for a touch); withdrawn when ssh is done.
    Notice,
    /// Anything else ssh asks for.
    Other,
}

impl PromptKind {
    /// Passwords are the only answers "Remember in Keychain" may store (SPEC §9).
    pub fn rememberable(&self) -> bool {
        matches!(self, Self::Password)
    }
}

/// How the user answered.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Answer {
    Secret(String),
    AcceptHostKey,
    /// "Yes" to a [`PromptKind::Confirm`] question.
    Confirm,
    Cancel,
}

/// A prompt waiting for the user.
#[derive(Debug)]
pub struct Prompt {
    pub id: u64,
    /// Connection id the ssh invocation was started with.
    pub conn: String,
    /// Who is asking: the alias registered for `conn`, or `user@host (via alias)` when the
    /// prompt names another machine (a bastion).
    pub host: String,
    pub kind: PromptKind,
    /// Sanitized prompt text, to display verbatim.
    pub text: String,
    /// Set only for a password prompt that names the connection's resolved target: the
    /// Keychain account it may be filled from or saved under. `None` means never remember.
    pub keychain_key: Option<String>,
    reply: oneshot::Sender<Option<String>>,
}

#[derive(Debug, thiserror::Error, PartialEq, Eq)]
pub enum AnswerError {
    #[error("host-key prompts take only accept or cancel")]
    HostKeyNeedsConfirmation,
    #[error("accept is only valid for host-key prompts")]
    NotAHostKeyPrompt,
    #[error("this prompt takes yes or no")]
    NeedsYesOrNo,
}

impl Prompt {
    /// Answers the prompt. Host keys only take accept/cancel; other prompts only text/cancel.
    pub fn respond(self, answer: Answer) -> Result<(), Box<(Self, AnswerError)>> {
        let text = match (&self.kind, answer) {
            (_, Answer::Cancel) => None,
            // A notice has nothing to answer: dismissing it just ends the helper quietly.
            (PromptKind::Notice, _) => Some(String::new()),
            (PromptKind::HostKey { .. }, Answer::AcceptHostKey) => Some("yes".to_string()),
            (PromptKind::HostKey { .. }, _) => {
                return Err(Box::new((self, AnswerError::HostKeyNeedsConfirmation)));
            }
            (PromptKind::Confirm, Answer::Confirm) => Some("yes".to_string()),
            (PromptKind::Confirm, _) => return Err(Box::new((self, AnswerError::NeedsYesOrNo))),
            (_, Answer::AcceptHostKey) => {
                return Err(Box::new((self, AnswerError::NotAHostKeyPrompt)));
            }
            (_, Answer::Confirm) => return Err(Box::new((self, AnswerError::NeedsYesOrNo))),
            (_, Answer::Secret(s)) => Some(s),
        };
        let _ = self.reply.send(text);
        Ok(())
    }
}

/// Strips terminal control sequences, C0/C1 controls (except newline and tab) and Unicode
/// bidi/format controls from remote text, and caps its length.
pub fn sanitize(text: &str) -> String {
    let mut out = String::with_capacity(text.len().min(4096));
    let mut chars = text.chars().peekable();
    while let Some(c) = chars.next() {
        if out.len() >= 4096 {
            break;
        }
        match c {
            '\u{1b}' => {
                // CSI: ESC [ params final ; other escapes: drop ESC and the next char.
                if chars.peek() == Some(&'[') {
                    chars.next();
                    for n in chars.by_ref() {
                        if ('\u{40}'..='\u{7e}').contains(&n) {
                            break;
                        }
                    }
                } else {
                    chars.next();
                }
            }
            '\n' | '\t' => out.push(c),
            '\r' => {}
            c if c.is_control() => {}
            '\u{200b}'..='\u{200f}' | '\u{202a}'..='\u{202e}' | '\u{2066}'..='\u{2069}' => {}
            '\u{feff}' | '\u{061c}' => {}
            c => out.push(c),
        }
    }
    out.trim_end().to_string()
}

/// Classifies an ssh prompt (OpenSSH wording; see `sshconnect.c` / `sshconnect2.c`) given
/// the `SSH_ASKPASS_PROMPT` mode (`readpass.c`).
pub fn classify_with_mode(text: &str, mode: &str) -> PromptKind {
    let kind = classify(text);
    if matches!(kind, PromptKind::HostKey { .. }) {
        return kind;
    }
    match mode {
        "confirm" => PromptKind::Confirm,
        "none" => PromptKind::Notice,
        _ => kind,
    }
}

/// Classifies a text-entry ssh prompt (OpenSSH wording).
pub fn classify(text: &str) -> PromptKind {
    let lower = text.to_ascii_lowercase();
    if lower.contains("are you sure you want to continue connecting")
        || lower.contains("please type 'yes', 'no' or the fingerprint")
    {
        let fingerprint = text
            .split_whitespace()
            .find(|w| w.starts_with("SHA256:") || w.starts_with("MD5:"))
            .map(|w| w.trim_end_matches(['.', ',']).to_string());
        let key_type = text.lines().find_map(|l| {
            l.split_once(" key fingerprint is ")
                .map(|(t, _)| t.trim().to_string())
        });
        return PromptKind::HostKey {
            fingerprint,
            key_type,
        };
    }
    if lower.contains("passphrase") {
        PromptKind::Passphrase
    } else if lower.contains("password") {
        PromptKind::Password
    } else if ["verification code", "one-time", "otp", "token", "pin"]
        .iter()
        .any(|w| lower.contains(w))
    {
        PromptKind::Code
    } else {
        PromptKind::Other
    }
}

/// Constant-time token comparison.
fn token_ok(given: &str, expected: &str) -> bool {
    use subtle::ConstantTimeEq;
    given.len() == expected.len() && bool::from(given.as_bytes().ct_eq(expected.as_bytes()))
}

/// The per-launch askpass endpoint.
#[derive(Debug)]
pub struct AskpassServer {
    dir: tempfile::TempDir,
    socket: PathBuf,
    token: String,
    helper: PathBuf,
    shared: Arc<Shared>,
    task: tokio::task::JoinHandle<()>,
}

/// State the accept loop shares with the server handle.
#[derive(Debug, Default)]
struct Shared {
    conns: Mutex<HashMap<String, HostIdentity>>,
    /// Prompts waiting for the user, per connection (the connect deadline pauses meanwhile).
    waiting: Mutex<HashMap<String, usize>>,
    /// Wakes every prompt of a connection to withdraw it.
    cancel: Mutex<HashMap<String, Arc<tokio::sync::Notify>>>,
}

impl Shared {
    fn cancel_handle(&self, conn: &str) -> Arc<tokio::sync::Notify> {
        lock(&self.cancel)
            .entry(conn.to_string())
            .or_default()
            .clone()
    }
}

fn lock<T>(m: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    m.lock().unwrap_or_else(PoisonError::into_inner)
}

/// Counts a prompt as waiting while alive.
struct Waiting<'a> {
    shared: &'a Shared,
    conn: String,
}

impl<'a> Waiting<'a> {
    fn new(shared: &'a Shared, conn: &str) -> Self {
        *lock(&shared.waiting).entry(conn.to_string()).or_default() += 1;
        Self {
            shared,
            conn: conn.to_string(),
        }
    }
}

impl Drop for Waiting<'_> {
    fn drop(&mut self) {
        let mut w = lock(&self.shared.waiting);
        if let Some(n) = w.get_mut(&self.conn) {
            *n = n.saturating_sub(1);
            if *n == 0 {
                w.remove(&self.conn);
            }
        }
    }
}

impl Drop for AskpassServer {
    fn drop(&mut self) {
        self.task.abort();
    }
}

impl AskpassServer {
    /// Binds the socket in a fresh 0700 directory under the temp dir. `helper` is the path of
    /// the `tandem-askpass` binary ssh will run.
    pub fn start(
        helper: PathBuf,
    ) -> std::io::Result<(Self, mpsc::UnboundedReceiver<AskpassEvent>)> {
        Self::start_in(&std::env::temp_dir(), helper)
    }

    pub fn start_in(
        base: &Path,
        helper: PathBuf,
    ) -> std::io::Result<(Self, mpsc::UnboundedReceiver<AskpassEvent>)> {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::Builder::new()
            .prefix("tandem-askpass-")
            .permissions(std::fs::Permissions::from_mode(0o700))
            .tempdir_in(base)?;
        let socket = dir.path().join("s");
        let listener = tokio::net::UnixListener::bind(&socket)?;
        std::fs::set_permissions(&socket, std::fs::Permissions::from_mode(0o600))?;
        let token = crate::random_token()?;
        let shared: Arc<Shared> = Arc::default();
        let (tx, rx) = mpsc::unbounded_channel();
        let task = tokio::spawn(accept_loop(listener, token.clone(), shared.clone(), tx));
        Ok((
            Self {
                dir,
                socket,
                token,
                helper,
                shared,
                task,
            },
            rx,
        ))
    }

    pub fn socket(&self) -> &Path {
        &self.socket
    }

    pub fn dir(&self) -> &Path {
        self.dir.path()
    }

    /// Names the machine behind prompts from ssh invocations started with `conn`.
    pub fn register(&self, conn: &str, host: HostIdentity) {
        lock(&self.shared.conns).insert(conn.to_string(), host);
    }

    /// Prompts of `conn` currently waiting for the user.
    pub fn waiting(&self, conn: &str) -> usize {
        lock(&self.shared.waiting).get(conn).copied().unwrap_or(0)
    }

    /// Withdraws every prompt of `conn` still waiting (its helper is told "cancel"). Called
    /// when the connection's attach ends, so orphaned dialogs do not pile up.
    pub fn cancel_conn(&self, conn: &str) {
        self.shared.cancel_handle(conn).notify_waiters();
    }

    /// Environment for an ssh child started for `conn`.
    pub fn env(&self, conn: &str) -> Vec<(String, String)> {
        vec![
            ("SSH_ASKPASS".into(), self.helper.display().to_string()),
            ("SSH_ASKPASS_REQUIRE".into(), "force".into()),
            (ENV_SOCK.into(), self.socket.display().to_string()),
            (ENV_TOKEN.into(), self.token.clone()),
            (ENV_CONN.into(), conn.to_string()),
        ]
    }
}

static NEXT_PROMPT: AtomicU64 = AtomicU64::new(1);

async fn accept_loop(
    listener: tokio::net::UnixListener,
    token: String,
    shared: Arc<Shared>,
    events: mpsc::UnboundedSender<AskpassEvent>,
) {
    loop {
        let Ok((stream, _)) = listener.accept().await else {
            continue;
        };
        let token = token.clone();
        let shared = shared.clone();
        let events = events.clone();
        tokio::spawn(async move {
            if let Err(e) = serve_one(stream, &token, &shared, &events).await {
                tracing::debug!("askpass request refused: {e}");
            }
        });
    }
}

/// Labels a prompt and decides whether it is bound to the registered target.
fn bind_prompt(host: &HostIdentity, kind: &PromptKind, text: &str) -> (String, Option<String>) {
    match named_identity(text) {
        Some((user, name)) if host.is(user, name) => {
            let key = (*kind == PromptKind::Password).then(|| host.keychain_key());
            (host.label.clone(), key)
        }
        Some((user, name)) => (format!("{user}@{name} (via {})", host.label), None),
        None => (host.label.clone(), None),
    }
}

async fn serve_one(
    stream: UnixStream,
    token: &str,
    shared: &Shared,
    events: &mpsc::UnboundedSender<AskpassEvent>,
) -> std::io::Result<()> {
    let (r, mut w) = stream.into_split();
    let mut line = String::new();
    let mut reader = BufReader::new(r.take(MAX_LINE as u64));
    tokio::time::timeout(Duration::from_secs(5), reader.read_line(&mut line))
        .await
        .map_err(|_| std::io::Error::other("request timed out"))??;
    let req: HelperRequest =
        serde_json::from_str(line.trim_end()).map_err(std::io::Error::other)?;
    if !token_ok(&req.token, token) {
        let _ = w.write_all(b"{\"answer\":null}\n").await;
        return Err(std::io::Error::other("bad token"));
    }
    let host = lock(&shared.conns)
        .get(&req.conn)
        .cloned()
        .ok_or_else(|| std::io::Error::other("unknown connection"))?;
    let text = sanitize(&req.prompt);
    let kind = classify_with_mode(&text, &req.mode);
    let (label, keychain_key) = bind_prompt(&host, &kind, &text);
    let id = NEXT_PROMPT.fetch_add(1, Ordering::Relaxed);
    // Registered before the prompt is visible, so a cancel racing with it is not missed.
    let cancel = shared.cancel_handle(&req.conn);
    let cancelled = cancel.notified();
    tokio::pin!(cancelled);
    cancelled.as_mut().enable();
    let _waiting = Waiting::new(shared, &req.conn);
    let (reply, rx) = oneshot::channel();
    let prompt = Prompt {
        id,
        conn: req.conn,
        host: label,
        kind,
        text,
        keychain_key,
        reply,
    };
    if events.send(AskpassEvent::Prompt(prompt)).is_err() {
        return Ok(());
    }
    // The helper sends nothing after its request: any read result means it hung up.
    let mut raw = reader.into_inner().into_inner();
    let mut probe = [0u8; 1];
    let answer = tokio::select! {
        a = rx => a.ok().flatten(),
        _ = raw.read(&mut probe) => {
            let _ = events.send(AskpassEvent::Withdrawn { id });
            return Ok(());
        }
        () = &mut cancelled => {
            let _ = events.send(AskpassEvent::Withdrawn { id });
            None
        }
    };
    let mut out = serde_json::to_vec(&HelperReply { answer }).map_err(std::io::Error::other)?;
    out.push(b'\n');
    w.write_all(&out).await?;
    w.shutdown().await
}

/// The helper side: what `tandem-askpass` runs. Returns the answer to print, or `None` to
/// exit non-zero.
pub fn helper_main(prompt: &str) -> Result<Option<String>, String> {
    use std::io::{BufRead, Write};
    let sock = std::env::var(ENV_SOCK).map_err(|_| format!("{ENV_SOCK} not set"))?;
    let token = std::env::var(ENV_TOKEN).map_err(|_| format!("{ENV_TOKEN} not set"))?;
    let conn = std::env::var(ENV_CONN).unwrap_or_default();
    let mode = std::env::var("SSH_ASKPASS_PROMPT").unwrap_or_default();
    let mut s =
        std::os::unix::net::UnixStream::connect(&sock).map_err(|e| format!("{sock}: {e}"))?;
    // A dialog nobody answers for this long is abandoned; ssh would have given up too.
    s.set_read_timeout(Some(Duration::from_secs(30 * 60)))
        .map_err(|e| e.to_string())?;
    let mut req = serde_json::to_vec(&HelperRequest {
        token,
        conn,
        prompt: prompt.to_string(),
        mode,
    })
    .map_err(|e| e.to_string())?;
    req.push(b'\n');
    s.write_all(&req).map_err(|e| e.to_string())?;
    let mut line = String::new();
    std::io::BufReader::new(s)
        .read_line(&mut line)
        .map_err(|e| e.to_string())?;
    let reply: HelperReply = serde_json::from_str(line.trim_end()).map_err(|e| e.to_string())?;
    Ok(reply.answer)
}

#[cfg(test)]
mod tests {
    use super::*;

    const HOST_KEY: &str = "The authenticity of host '[127.0.0.1]:2222 ([127.0.0.1]:2222)' can't be established.\nED25519 key fingerprint is SHA256:Ab12+cd/EF34.\nThis key is not known by any other names.\nAre you sure you want to continue connecting (yes/no/[fingerprint])? ";

    #[test]
    fn classifies_openssh_prompts() {
        assert_eq!(
            classify(HOST_KEY),
            PromptKind::HostKey {
                fingerprint: Some("SHA256:Ab12+cd/EF34".into()),
                key_type: Some("ED25519".into()),
            }
        );
        assert_eq!(
            classify("Enter passphrase for key '/home/u/.ssh/id_ed25519': "),
            PromptKind::Passphrase
        );
        assert_eq!(classify("alice@devbox's password: "), PromptKind::Password);
        assert_eq!(classify("Verification code: "), PromptKind::Code);
        assert_eq!(classify("Duo two-factor: "), PromptKind::Other);
        assert!(PromptKind::Password.rememberable());
        assert!(!PromptKind::Passphrase.rememberable());
    }

    #[test]
    fn sanitize_strips_terminal_and_bidi_controls() {
        let evil = "pass\u{1b}[2J\u{1b}]0;title\u{7}word\u{202e}gnp.exe\r\n\u{0}ok";
        let s = sanitize(evil);
        assert!(!s.contains('\u{1b}'));
        assert!(!s.contains('\u{202e}'));
        assert!(!s.contains('\u{0}'));
        assert!(s.starts_with("pass"));
        assert!(s.ends_with("ok"));
        assert_eq!(sanitize(&"x".repeat(10_000)).len(), 4096);
    }

    #[test]
    fn host_key_prompts_refuse_typed_answers() {
        let (tx, mut rx) = oneshot::channel();
        let p = Prompt {
            id: 1,
            conn: "c".into(),
            host: "devbox".into(),
            kind: classify(HOST_KEY),
            text: HOST_KEY.into(),
            keychain_key: None,
            reply: tx,
        };
        let (p, e) = *p.respond(Answer::Secret("yes".into())).unwrap_err();
        assert_eq!(e, AnswerError::HostKeyNeedsConfirmation);
        p.respond(Answer::AcceptHostKey).unwrap();
        assert_eq!(rx.try_recv().unwrap(), Some("yes".into()));

        let (tx, _rx) = oneshot::channel();
        let p = Prompt {
            id: 2,
            conn: "c".into(),
            host: "devbox".into(),
            kind: PromptKind::Password,
            text: String::new(),
            keychain_key: None,
            reply: tx,
        };
        assert_eq!(
            p.respond(Answer::AcceptHostKey).unwrap_err().1,
            AnswerError::NotAHostKeyPrompt
        );
    }

    #[test]
    fn token_compare() {
        assert!(token_ok("abc", "abc"));
        assert!(!token_ok("abd", "abc"));
        assert!(!token_ok("ab", "abc"));
    }

    #[tokio::test]
    async fn server_answers_registered_connections_with_the_right_token() {
        use std::os::unix::fs::PermissionsExt;
        let base = tempfile::tempdir().unwrap();
        let (server, mut prompts) =
            AskpassServer::start_in(base.path(), PathBuf::from("/bin/false")).unwrap();
        let mode = std::fs::metadata(server.dir())
            .unwrap()
            .permissions()
            .mode();
        assert_eq!(mode & 0o777, 0o700);
        server.register("c1", HostIdentity::label_only("devbox"));
        let env: HashMap<_, _> = server.env("c1").into_iter().collect();
        assert_eq!(env["SSH_ASKPASS_REQUIRE"], "force");

        let ask = |token: String, conn: &str| {
            let sock = server.socket().to_path_buf();
            let conn = conn.to_string();
            tokio::task::spawn_blocking(move || {
                // SAFETY-free env: run the helper logic against explicit values.
                let mut s = std::os::unix::net::UnixStream::connect(sock).unwrap();
                use std::io::{BufRead, Write};
                let mut req = serde_json::to_vec(&HelperRequest {
                    token,
                    conn,
                    prompt: "Enter passphrase for key 'k': ".into(),
                    mode: String::new(),
                })
                .unwrap();
                req.push(b'\n');
                s.write_all(&req).unwrap();
                let mut line = String::new();
                let _ = std::io::BufReader::new(s).read_line(&mut line);
                line
            })
        };

        let good = ask(env[ENV_TOKEN].clone(), "c1");
        let p = next_prompt(&mut prompts).await;
        assert_eq!(p.host, "devbox");
        assert_eq!(p.kind, PromptKind::Passphrase);
        p.respond(Answer::Secret("hunter2".into())).unwrap();
        let line = good.await.unwrap();
        let reply: HelperReply = serde_json::from_str(line.trim()).unwrap();
        assert_eq!(reply.answer.as_deref(), Some("hunter2"));

        // Wrong token: refused without a prompt reaching the UI.
        let line = ask("0".repeat(64), "c1").await.unwrap();
        let reply: HelperReply = serde_json::from_str(line.trim()).unwrap();
        assert_eq!(reply.answer, None);
        // Unknown connection id: dropped.
        let line = ask(env[ENV_TOKEN].clone(), "nope").await.unwrap();
        assert!(line.is_empty());
        assert!(prompts.try_recv().is_err());
    }

    async fn next_prompt(rx: &mut mpsc::UnboundedReceiver<AskpassEvent>) -> Prompt {
        match tokio::time::timeout(Duration::from_secs(5), rx.recv()).await {
            Ok(Some(AskpassEvent::Prompt(p))) => p,
            other => panic!("expected a prompt, got {other:?}"),
        }
    }

    fn target() -> HostIdentity {
        HostIdentity {
            label: "devbox".into(),
            user: "alice".into(),
            hostname: "10.0.0.5".into(),
            port: 2222,
            host_key_alias: None,
        }
    }

    #[test]
    fn password_prompts_bind_to_the_keychain_only_when_they_name_the_target() {
        assert_eq!(
            named_identity("alice@10.0.0.5's password: "),
            Some(("alice", "10.0.0.5"))
        );
        assert_eq!(
            named_identity("(alice@10.0.0.5) Password: "),
            Some(("alice", "10.0.0.5"))
        );
        assert_eq!(named_identity("Password: "), None);
        assert_eq!(named_identity("(alice@h) Verification code: "), None);
        assert_eq!(named_identity("a b@h's password:"), None);

        let t = target();
        let pw = PromptKind::Password;
        // The target itself: rememberable, keyed by user, host and port.
        assert_eq!(
            bind_prompt(&t, &pw, "alice@10.0.0.5's password: "),
            ("devbox".into(), Some("alice@10.0.0.5:2222".into()))
        );
        assert_eq!(
            bind_prompt(&t, &pw, "(alice@10.0.0.5) Password: ").1,
            Some("alice@10.0.0.5:2222".into())
        );
        // A ProxyJump bastion asking through the same connection: labeled as itself, never
        // filled from or saved to the target's Keychain entry.
        assert_eq!(
            bind_prompt(&t, &pw, "alice@bastion.corp's password: "),
            ("alice@bastion.corp (via devbox)".into(), None)
        );
        assert_eq!(bind_prompt(&t, &pw, "bob@10.0.0.5's password: ").1, None);
        // Unattributable prompts are not bound either.
        assert_eq!(bind_prompt(&t, &pw, "Password: "), ("devbox".into(), None));
        // A label-only registration never binds.
        assert_eq!(
            bind_prompt(&HostIdentity::label_only("x"), &pw, "@x's password:").1,
            None
        );
        // HostKeyAlias is what OpenSSH prints when set.
        let mut aliased = target();
        aliased.host_key_alias = Some("devbox-key".into());
        assert!(
            bind_prompt(&aliased, &pw, "alice@devbox-key's password: ")
                .1
                .is_some()
        );
    }

    #[test]
    fn askpass_prompt_modes() {
        assert_eq!(
            classify_with_mode("Confirm user presence for key ED25519-SK SHA256:x", "none"),
            PromptKind::Notice
        );
        assert_eq!(
            classify_with_mode("Allow use of key id_ed25519?", "confirm"),
            PromptKind::Confirm
        );
        assert!(matches!(
            classify_with_mode(HOST_KEY, "confirm"),
            PromptKind::HostKey { .. }
        ));
        let (tx, mut rx) = oneshot::channel();
        let p = Prompt {
            id: 9,
            conn: "c".into(),
            host: "devbox".into(),
            kind: PromptKind::Confirm,
            text: String::new(),
            keychain_key: None,
            reply: tx,
        };
        let (p, e) = *p.respond(Answer::Secret("yes".into())).unwrap_err();
        assert_eq!(e, AnswerError::NeedsYesOrNo);
        p.respond(Answer::Confirm).unwrap();
        assert_eq!(rx.try_recv().unwrap(), Some("yes".into()));
    }

    /// Sends one request like the helper and keeps the socket for the caller.
    fn raw_request(
        server: &AskpassServer,
        conn: &str,
        mode: &str,
    ) -> std::os::unix::net::UnixStream {
        use std::io::Write;
        let env: HashMap<_, _> = server.env(conn).into_iter().collect();
        let mut s = std::os::unix::net::UnixStream::connect(server.socket()).unwrap();
        let mut req = serde_json::to_vec(&HelperRequest {
            token: env[ENV_TOKEN].clone(),
            conn: conn.into(),
            prompt: "Confirm user presence for key ED25519-SK SHA256:x".into(),
            mode: mode.into(),
        })
        .unwrap();
        req.push(b'\n');
        s.write_all(&req).unwrap();
        s
    }

    #[tokio::test]
    async fn prompts_are_withdrawn_when_the_helper_dies_or_the_attach_ends() {
        let base = tempfile::tempdir().unwrap();
        let (server, mut events) =
            AskpassServer::start_in(base.path(), PathBuf::from("/bin/false")).unwrap();
        server.register("c1", target());

        // ssh kills the helper after the FIDO touch: the notice goes away by itself.
        let s = raw_request(&server, "c1", "none");
        let p = next_prompt(&mut events).await;
        assert_eq!(p.kind, PromptKind::Notice);
        assert_eq!(server.waiting("c1"), 1);
        drop(s);
        match tokio::time::timeout(Duration::from_secs(5), events.recv()).await {
            Ok(Some(AskpassEvent::Withdrawn { id })) => assert_eq!(id, p.id),
            other => panic!("{other:?}"),
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
        assert_eq!(server.waiting("c1"), 0);

        // The attach ended with a dialog still up: the helper is told to cancel.
        let s = raw_request(&server, "c1", "");
        let p = next_prompt(&mut events).await;
        server.cancel_conn("c1");
        match tokio::time::timeout(Duration::from_secs(5), events.recv()).await {
            Ok(Some(AskpassEvent::Withdrawn { id })) => assert_eq!(id, p.id),
            other => panic!("{other:?}"),
        }
        let line = tokio::task::spawn_blocking(move || {
            use std::io::BufRead;
            let mut line = String::new();
            std::io::BufReader::new(s).read_line(&mut line).unwrap();
            line
        })
        .await
        .unwrap();
        let reply: HelperReply = serde_json::from_str(line.trim()).unwrap();
        assert_eq!(reply.answer, None);
        // Answering the withdrawn prompt later goes nowhere and does not panic.
        let _ = p.respond(Answer::Cancel);
    }
}
