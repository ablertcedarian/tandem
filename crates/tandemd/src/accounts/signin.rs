//! Login processes the daemon runs for an account (SPEC §6 "sign-in from any device", R2
//! D.5): `claude auth login` with the account's `CLAUDE_CONFIG_DIR`, `codex login
//! --device-auth` with its `CODEX_HOME`, or `agy acp --login` (Antigravity's Google sign-in
//! for the Gemini harness: a URL, then the code the browser shows, pasted back). The URL and code are scraped from the CLI's output
//! and shown on whichever client asked; for Claude's paste-code flow the code a client sends
//! back is written to the process's stdin. The CLIs create and store the credentials
//! themselves; tandemd never sees tokens.

use std::collections::VecDeque;
use std::path::Path;
use std::process::Stdio;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use tokio::io::{AsyncBufReadExt, AsyncRead, AsyncWriteExt, BufReader};
use tokio::process::{Child, ChildStdin, Command};
use tokio::sync::{mpsc, oneshot};

use super::env::apply;

/// Output lines kept for error messages.
const TAIL_LINES: usize = 8;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LoginKind {
    /// `claude auth login`: prints a URL, then reads the code from stdin.
    Claude { console: bool },
    /// `codex login --device-auth`: prints a URL and a one-time code, then polls.
    CodexDevice,
    /// `agy acp --login`: prints a Google authorization URL, reads the code from stdin,
    /// stores the credentials in the OS keychain and exits (Antigravity ACP docs: "sign in
    /// with Google in the terminal by pasting a code, then exit"; works over ssh).
    Antigravity,
}

/// Why a login ended without success.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RunEnd {
    Expired,
    Cancelled,
    Failed(String),
}

/// What a client needs to finish the login.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Prompt {
    pub url: Option<String>,
    pub user_code: Option<String>,
    pub expires_in: Option<Duration>,
    pub paste_back: bool,
}

/// A running login CLI.
#[derive(Debug)]
pub struct LoginProcess {
    child: Child,
    stdin: Option<ChildStdin>,
    tail: Arc<Mutex<VecDeque<String>>>,
    pumps: Vec<tokio::task::JoinHandle<()>>,
}

/// Removes ANSI escape sequences (CSI and OSC) the CLIs print around URLs and codes.
pub fn strip_ansi(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut chars = s.chars().peekable();
    while let Some(c) = chars.next() {
        if c != '\u{1b}' {
            out.push(c);
            continue;
        }
        match chars.next() {
            Some('[') => {
                for c in chars.by_ref() {
                    if ('\u{40}'..='\u{7e}').contains(&c) {
                        break;
                    }
                }
            }
            Some(']') => {
                while let Some(c) = chars.next() {
                    if c == '\u{7}' {
                        break;
                    }
                    if c == '\u{1b}' && chars.peek() == Some(&'\\') {
                        chars.next();
                        break;
                    }
                }
            }
            _ => {}
        }
    }
    out
}

/// The first `https://` URL on a line.
pub fn find_url(line: &str) -> Option<String> {
    let start = line.find("https://")?;
    let url: String = line[start..]
        .chars()
        .take_while(|c| !c.is_whitespace() && !matches!(c, '"' | '\'' | '<' | '>'))
        .collect();
    let url = url.trim_end_matches(['.', ',', ')', ']']);
    (url.len() > "https://".len()).then(|| url.to_owned())
}

/// A device code like `ABCD-1234` (two or more groups of 4+ uppercase letters or digits).
pub fn find_device_code(line: &str) -> Option<String> {
    line.split_whitespace().find_map(|tok| {
        let tok = tok.trim_matches(|c: char| !c.is_ascii_alphanumeric() && c != '-');
        let groups: Vec<_> = tok.split('-').collect();
        (groups.len() >= 2
            && groups.iter().all(|g| {
                g.len() >= 4
                    && g.chars()
                        .all(|c| c.is_ascii_uppercase() || c.is_ascii_digit())
            }))
        .then(|| tok.to_owned())
    })
}

/// "expires in 15 minutes".
pub fn find_expiry(line: &str) -> Option<Duration> {
    let lower = line.to_ascii_lowercase();
    let rest = &lower[lower.find("expires in ")? + "expires in ".len()..];
    let mut words = rest.split_whitespace();
    let n: u64 = words.next()?.parse().ok()?;
    let unit = words.next()?;
    let secs = if unit.starts_with("min") {
        n * 60
    } else if unit.starts_with("sec") {
        n
    } else if unit.starts_with("hour") {
        n * 3600
    } else {
        return None;
    };
    Some(Duration::from_secs(secs))
}

fn pump<R: AsyncRead + Unpin + Send + 'static>(
    reader: R,
    lines: mpsc::UnboundedSender<String>,
    tail: Arc<Mutex<VecDeque<String>>>,
) -> tokio::task::JoinHandle<()> {
    tokio::spawn(async move {
        let mut r = BufReader::new(reader).lines();
        while let Ok(Some(line)) = r.next_line().await {
            let line = strip_ansi(&line);
            {
                let mut t = tail.lock().unwrap_or_else(PoisonError::into_inner);
                if t.len() == TAIL_LINES {
                    t.pop_front();
                }
                t.push_back(line.clone());
            }
            let _ = lines.send(line);
        }
    })
}

impl LoginProcess {
    /// Spawns the CLI and waits up to `wait` for its URL (and, for device auth, its code).
    pub async fn start(
        kind: LoginKind,
        bin: &Path,
        env: &[(String, String)],
        wait: Duration,
    ) -> Result<(Prompt, Self), String> {
        let mut cmd = Command::new(bin);
        match kind {
            LoginKind::Claude { console } => {
                cmd.args(["auth", "login"]);
                cmd.arg(if console { "--console" } else { "--claudeai" });
            }
            LoginKind::CodexDevice => {
                cmd.args(["login", "--device-auth"]);
            }
            LoginKind::Antigravity => {
                cmd.args(["acp", "--login"]);
            }
        }
        cmd.stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true);
        apply(&mut cmd, env);
        // No browser on a headless daemon; the client opens the URL.
        cmd.env("BROWSER", "true");
        let mut child = cmd
            .spawn()
            .map_err(|e| format!("could not start {}: {e}", bin.display()))?;
        let tail = Arc::new(Mutex::new(VecDeque::new()));
        let (tx, mut rx) = mpsc::unbounded_channel();
        let mut pumps = Vec::new();
        if let Some(out) = child.stdout.take() {
            pumps.push(pump(out, tx.clone(), tail.clone()));
        }
        if let Some(err) = child.stderr.take() {
            pumps.push(pump(err, tx, tail.clone()));
        }
        let mut proc = Self {
            stdin: child.stdin.take(),
            child,
            tail,
            pumps,
        };
        let mut prompt = Prompt {
            paste_back: matches!(kind, LoginKind::Claude { .. } | LoginKind::Antigravity),
            ..Prompt::default()
        };
        let complete = |p: &Prompt| match kind {
            LoginKind::Claude { .. } | LoginKind::Antigravity => p.url.is_some(),
            LoginKind::CodexDevice => p.url.is_some() && p.user_code.is_some(),
        };
        let scan = async {
            while let Some(line) = rx.recv().await {
                if prompt.url.is_none() {
                    prompt.url = find_url(&line);
                }
                if kind == LoginKind::CodexDevice && prompt.user_code.is_none() {
                    prompt.user_code = find_device_code(&line);
                }
                if prompt.expires_in.is_none() {
                    prompt.expires_in = find_expiry(&line);
                }
                if complete(&prompt) {
                    // The expiry may follow on the next line; take it if it is already there.
                    while let Ok(line) = rx.try_recv() {
                        prompt.expires_in = prompt.expires_in.or_else(|| find_expiry(&line));
                    }
                    return true;
                }
            }
            false
        };
        let found = tokio::time::timeout(wait, scan).await.unwrap_or(false);
        if !found {
            let tail = proc.tail_text();
            proc.cancel().await;
            return Err(if tail.is_empty() {
                "the login command printed no sign-in URL".into()
            } else {
                format!("the login command printed no sign-in URL: {tail}")
            });
        }
        // Keep draining so the CLI never blocks on a full pipe.
        tokio::spawn(async move { while rx.recv().await.is_some() {} });
        Ok((prompt, proc))
    }

    /// Drives the login to its end: pasted codes from `codes` go to stdin, `cancel` or the
    /// deadline stop it gracefully, and the exit status decides the result.
    pub async fn run(
        mut self,
        mut codes: mpsc::Receiver<String>,
        mut cancel: oneshot::Receiver<()>,
        ttl: Duration,
    ) -> Result<(), RunEnd> {
        enum Step {
            Exited,
            Code(Option<String>),
            Cancel,
            Expire,
        }
        let deadline = tokio::time::Instant::now() + ttl;
        let mut codes_open = true;
        loop {
            let step = tokio::select! {
                _ = self.child.wait() => Step::Exited,
                code = codes.recv(), if codes_open => Step::Code(code),
                _ = &mut cancel => Step::Cancel,
                _ = tokio::time::sleep_until(deadline) => Step::Expire,
            };
            match step {
                Step::Exited => return self.wait().await.map_err(RunEnd::Failed),
                Step::Code(Some(code)) => {
                    if let Err(e) = self.send_code(&code).await {
                        self.cancel().await;
                        return Err(RunEnd::Failed(format!("could not pass the code on: {e}")));
                    }
                }
                Step::Code(None) => codes_open = false,
                Step::Cancel => {
                    self.cancel().await;
                    return Err(RunEnd::Cancelled);
                }
                Step::Expire => {
                    self.cancel().await;
                    return Err(RunEnd::Expired);
                }
            }
        }
    }

    /// Writes the pasted code to the CLI's stdin.
    pub async fn send_code(&mut self, code: &str) -> std::io::Result<()> {
        let stdin = self
            .stdin
            .as_mut()
            .ok_or_else(|| std::io::Error::other("login stdin is closed"))?;
        let code = code.trim();
        stdin.write_all(code.as_bytes()).await?;
        stdin.write_all(b"\n").await?;
        stdin.flush().await
    }

    /// Waits for the CLI to exit; `Err` carries its last output lines.
    pub async fn wait(&mut self) -> Result<(), String> {
        let status = self.child.wait().await.map_err(|e| e.to_string())?;
        // Let the readers catch the last lines (the error usually comes right before exit).
        for p in self.pumps.drain(..) {
            let _ = tokio::time::timeout(Duration::from_secs(1), p).await;
        }
        if status.success() {
            Ok(())
        } else {
            let tail = self.tail_text();
            Err(format!(
                "login failed ({status}){}",
                if tail.is_empty() {
                    String::new()
                } else {
                    format!(": {tail}")
                }
            ))
        }
    }

    /// Graceful stop: stdin EOF, then SIGTERM, then SIGKILL. A login may be writing
    /// credentials; it gets time to finish (R2 C.5.1b).
    pub async fn cancel(&mut self) {
        self.stdin = None;
        if tokio::time::timeout(Duration::from_secs(2), self.child.wait())
            .await
            .is_ok()
        {
            return;
        }
        if let Some(pid) = self.child.id() {
            let _ = Command::new("kill")
                .args(["-TERM", &pid.to_string()])
                .status()
                .await;
        }
        if tokio::time::timeout(Duration::from_secs(5), self.child.wait())
            .await
            .is_err()
        {
            let _ = self.child.start_kill();
            let _ = self.child.wait().await;
        }
    }

    fn tail_text(&self) -> String {
        let t = self.tail.lock().unwrap_or_else(PoisonError::into_inner);
        t.iter()
            .rev()
            .find(|l| !l.trim().is_empty() && !l.contains("Paste code here"))
            .map(|l| l.trim().chars().take(200).collect())
            .unwrap_or_default()
    }
}

/// `codex login --with-api-key` with the key on stdin.
pub async fn codex_api_key_login(
    bin: &Path,
    env: &[(String, String)],
    key: &str,
    timeout: Duration,
) -> Result<(), String> {
    let mut cmd = Command::new(bin);
    cmd.args(["login", "--with-api-key"])
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    apply(&mut cmd, env);
    let mut child = cmd
        .spawn()
        .map_err(|e| format!("could not run codex: {e}"))?;
    if let Some(mut stdin) = child.stdin.take() {
        stdin
            .write_all(format!("{}\n", key.trim()).as_bytes())
            .await
            .map_err(|e| e.to_string())?;
    }
    let out = tokio::time::timeout(timeout, child.wait_with_output())
        .await
        .map_err(|_| "codex login timed out".to_owned())?
        .map_err(|e| e.to_string())?;
    if out.status.success() {
        Ok(())
    } else {
        let err = strip_ansi(&String::from_utf8_lossy(&out.stderr));
        Err(format!(
            "codex login failed: {}",
            err.lines().last().unwrap_or("").trim()
        ))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// `agy acp --login` against a scripted `agy`: the URL is scraped, the pasted code reaches
    /// its stdin, and its exit status decides the result.
    #[tokio::test]
    async fn antigravity_login_pastes_the_code_back() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let bin = dir.path().join("agy");
        let got = dir.path().join("code");
        std::fs::write(
            &bin,
            format!(
                "#!/bin/sh\n\
                 [ \"$1 $2\" = 'acp --login' ] || exit 2\n\
                 echo 'Open this URL to sign in with Google:'\n\
                 echo '  https://accounts.google.com/o/oauth2/auth?client_id=x&scope=y'\n\
                 printf 'Paste code here: '\n\
                 read -r code\n\
                 echo \"$code\" > '{}'\n\
                 [ \"$code\" = '4/abc' ]\n",
                got.display()
            ),
        )
        .unwrap();
        std::fs::set_permissions(&bin, std::fs::Permissions::from_mode(0o755)).unwrap();
        let env = vec![("PATH".to_owned(), "/usr/bin:/bin".to_owned())];
        let (prompt, proc) =
            LoginProcess::start(LoginKind::Antigravity, &bin, &env, Duration::from_secs(10))
                .await
                .unwrap();
        assert_eq!(
            prompt.url.as_deref(),
            Some("https://accounts.google.com/o/oauth2/auth?client_id=x&scope=y")
        );
        assert!(prompt.paste_back);
        assert_eq!(prompt.user_code, None);
        let (codes, codes_rx) = mpsc::channel(1);
        let (_cancel, cancel_rx) = oneshot::channel();
        codes.send(" 4/abc \n".into()).await.unwrap();
        proc.run(codes_rx, cancel_rx, Duration::from_secs(10))
            .await
            .unwrap();
        assert_eq!(std::fs::read_to_string(&got).unwrap().trim(), "4/abc");
    }

    #[test]
    fn scrapes_real_cli_output_shapes() {
        // Shapes recorded from claude 2.1.332 and codex 0.166 against throwaway homes (the
        // device code below is made up).
        assert_eq!(
            find_url("https://claude.ai/oauth/authorize?z-xpNKW5H"),
            Some("https://claude.ai/oauth/authorize?z-xpNKW5H".into())
        );
        let codex = "   \u{1b}[94mhttps://auth.openai.com/codex/device\u{1b}[0m";
        assert_eq!(
            find_url(&strip_ansi(codex)),
            Some("https://auth.openai.com/codex/device".into())
        );
        assert_eq!(
            find_device_code(&strip_ansi("   \u{1b}[94mQ7RT-9KXM2\u{1b}[0m")),
            Some("Q7RT-9KXM2".into())
        );
        assert_eq!(find_device_code("Welcome to Codex [v0.166.0]"), None);
        assert_eq!(find_device_code("sign-in with ChatGPT"), None);
        assert_eq!(
            find_expiry(&strip_ansi(
                "2. Enter this one-time code \u{1b}[90m(expires in 15 minutes)\u{1b}[0m"
            )),
            Some(Duration::from_secs(900))
        );
        assert_eq!(
            strip_ansi("a\u{1b}]8;;https://x\u{7}link\u{1b}]8;;\u{1b}\\b"),
            "alinkb"
        );
    }
}
