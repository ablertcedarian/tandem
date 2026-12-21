//! Signed-in state and identity of an account, read with the harness's own tools (SPEC §6):
//! `claude auth status --json` (no API call) and Codex `account/read` over a short-lived
//! `codex app-server`. tandemd never reads credential files itself (R2 C.5.1d).
//!
//! The identity check after every sign-in exists because harness keyring behaviour changes
//! between versions (T3 #41973): two accounts must never silently share one login.

use std::path::Path;
use std::process::Stdio;
use std::time::Duration;

use serde_json::{Value, json};
use tandem_proto::AuthState;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::process::Command;

use super::env::apply;
use crate::harness::AuthStatus;

/// What Codex reports for any API-key login: the same for every key.
pub const API_KEY_IDENTITY: &str = "API key";
/// Suffix of the identity shown when the CLI reports a login method but no account (Claude
/// API keys and headless tokens: no email, no org).
const METHOD_ONLY_SUFFIX: &str = " login";

/// Whether `identity` names a provider account (an email, an org, a workspace) rather than
/// only a login method. Method-only identities are equal for every key or token, so they say
/// nothing about two accounts sharing one login and are never compared.
pub fn is_account_identity(identity: &str) -> bool {
    identity != API_KEY_IDENTITY && !identity.ends_with(METHOD_ONLY_SUFFIX)
}

/// `claude auth status --json` output. Key names from R1 §7; values are never logged.
pub fn parse_claude_status(v: &Value) -> AuthStatus {
    let logged_in = v.get("loggedIn").and_then(Value::as_bool).unwrap_or(false);
    if !logged_in {
        return AuthStatus {
            state: AuthState::SignedOut,
            identity: None,
        };
    }
    let s = |k: &str| v.get(k).and_then(Value::as_str).filter(|s| !s.is_empty());
    let org = s("orgName").or(s("orgId"));
    let identity = match (s("email"), org) {
        (Some(e), Some(o)) => Some(format!("{e} ({o})")),
        (Some(e), None) => Some(e.to_owned()),
        (None, Some(o)) => Some(o.to_owned()),
        (None, None) => s("authMethod").map(|m| format!("{m}{METHOD_ONLY_SUFFIX}")),
    };
    AuthStatus {
        state: AuthState::SignedIn,
        identity,
    }
}

/// Codex `account/read` result: `{account: null | apiKey | chatgpt{email, planType} | ...}`.
pub fn parse_codex_account(result: &Value) -> AuthStatus {
    let account = result.get("account").unwrap_or(&Value::Null);
    if account.is_null() {
        return AuthStatus {
            state: AuthState::SignedOut,
            identity: None,
        };
    }
    let kind = account.get("type").and_then(Value::as_str).unwrap_or("");
    let s = |k: &str| {
        account
            .get(k)
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
    };
    let identity = match kind {
        "chatgpt" => match (s("email"), s("workspaceName")) {
            (Some(e), Some(w)) => Some(format!("{e} ({w})")),
            (Some(e), None) => Some(e.to_owned()),
            (None, w) => w.map(str::to_owned),
        },
        "apiKey" => Some(API_KEY_IDENTITY.into()),
        other if !other.is_empty() => Some(other.to_owned()),
        _ => None,
    };
    AuthStatus {
        state: AuthState::SignedIn,
        identity,
    }
}

/// Runs `<claude> auth status --json` with `env` (already resolved).
pub async fn claude_status(
    bin: &Path,
    env: &[(String, String)],
    timeout: Duration,
) -> Result<AuthStatus, String> {
    let mut cmd = Command::new(bin);
    cmd.args(["auth", "status", "--json"])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .kill_on_drop(true);
    apply(&mut cmd, env);
    let out = tokio::time::timeout(timeout, cmd.output())
        .await
        .map_err(|_| "claude auth status timed out".to_owned())?
        .map_err(|e| format!("could not run claude: {e}"))?;
    // Signed out exits non-zero but still prints the JSON.
    let text = String::from_utf8_lossy(&out.stdout);
    let start = text.find('{').ok_or("claude auth status printed no JSON")?;
    let v: Value = serde_json::from_str(text[start..].trim())
        .map_err(|e| format!("claude auth status JSON: {e}"))?;
    Ok(parse_claude_status(&v))
}

/// Starts `<codex> app-server`, asks `account/read`, and closes it gracefully (stdin EOF,
/// then a grace period) so a token refresh in flight is never cut off.
pub async fn codex_status(
    bin: &Path,
    env: &[(String, String)],
    timeout: Duration,
) -> Result<AuthStatus, String> {
    let mut cmd = Command::new(bin);
    cmd.arg("app-server")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .kill_on_drop(true);
    apply(&mut cmd, env);
    cmd.env("CODEX_INTERNAL_ORIGINATOR_OVERRIDE", "tandem");
    let mut child = cmd
        .spawn()
        .map_err(|e| format!("could not run codex: {e}"))?;
    let mut stdin = child.stdin.take().ok_or("no stdin")?;
    let mut lines = BufReader::new(child.stdout.take().ok_or("no stdout")?).lines();
    let exchange = async {
        let send = |v: Value| {
            let mut line = v.to_string();
            line.push('\n');
            line
        };
        let init = json!({"id": 1, "method": "initialize", "params": {
            "clientInfo": {"name": "tandem", "title": "tandem",
                           "version": env!("CARGO_PKG_VERSION")},
            "capabilities": {"experimentalApi": true}}});
        stdin
            .write_all(send(init).as_bytes())
            .await
            .map_err(|e| e.to_string())?;
        let mut sent_read = false;
        while let Some(line) = lines.next_line().await.map_err(|e| e.to_string())? {
            let Ok(msg) = serde_json::from_str::<Value>(&line) else {
                continue;
            };
            match msg.get("id").and_then(Value::as_u64) {
                Some(1) if !sent_read => {
                    // "Already initialized" is success too (R3 §1).
                    if let Some(err) = msg.get("error")
                        && !err.to_string().contains("Already initialized")
                    {
                        return Err(format!("codex initialize failed: {err}"));
                    }
                    let follow = send(json!({"method": "initialized"}))
                        + &send(json!({"id": 2, "method": "account/read", "params": {}}));
                    stdin
                        .write_all(follow.as_bytes())
                        .await
                        .map_err(|e| e.to_string())?;
                    sent_read = true;
                }
                Some(2) => {
                    if let Some(err) = msg.get("error") {
                        return Err(format!("codex account/read failed: {err}"));
                    }
                    return Ok(parse_codex_account(
                        msg.get("result").unwrap_or(&Value::Null),
                    ));
                }
                _ => {}
            }
        }
        Err("codex app-server exited before answering".to_owned())
    };
    let result = tokio::time::timeout(timeout, exchange)
        .await
        .unwrap_or_else(|_| Err("codex account/read timed out".into()));
    drop(stdin);
    if tokio::time::timeout(Duration::from_secs(5), child.wait())
        .await
        .is_err()
    {
        let _ = child.start_kill();
    }
    result
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn claude_status_shapes() {
        let out = parse_claude_status(&json!({"loggedIn": true, "authMethod": "claude.ai",
            "email": "a@example.com", "orgName": "Acme", "orgId": "o1"}));
        assert_eq!(out.state, AuthState::SignedIn);
        assert_eq!(out.identity.as_deref(), Some("a@example.com (Acme)"));
        let out = parse_claude_status(&json!({"loggedIn": true, "authMethod": "oauth_token"}));
        assert_eq!(out.identity.as_deref(), Some("oauth_token login"));
        let out = parse_claude_status(&json!({"loggedIn": false, "email": "x"}));
        assert_eq!(out.state, AuthState::SignedOut);
        assert_eq!(out.identity, None);
    }

    #[test]
    fn codex_account_shapes() {
        assert_eq!(
            parse_codex_account(&json!({"account": null})).state,
            AuthState::SignedOut
        );
        let s = parse_codex_account(&json!({"account": {"type": "chatgpt",
            "email": "b@example.com", "planType": "pro"}}));
        assert_eq!(s.state, AuthState::SignedIn);
        assert_eq!(s.identity.as_deref(), Some("b@example.com"));
        let s = parse_codex_account(&json!({"account": {"type": "apiKey"}}));
        assert_eq!(s.identity.as_deref(), Some("API key"));
    }
}
