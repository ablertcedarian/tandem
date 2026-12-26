//! A short-lived `agy acp` that answers "is this account signed in, and which models may it
//! use": `initialize`, then `session/new` in an empty directory. Antigravity has no auth-status
//! command (its CLI subcommands are `acp`, `agents`, `models`, ... and none reports the login);
//! a signed-out `agy acp` refuses `session/new` with `Authentication required` (-32000), per
//! the Antigravity ACP docs. A signed-in one answers with the account's model catalog, which
//! `model.list` offers before any thread has a session.
//!
//! `agy` saves every session as a conversation, `session/close` included (checked against agy
//! 1.5.25), so the probe deletes its own afterwards with `agy conversations clean --yes <id>`;
//! otherwise every auth check would leave an empty "(untitled)" conversation behind.
//!
//! tandemd never reads Antigravity's credentials (they live in the OS keychain).

use std::path::Path;
use std::process::Stdio;
use std::time::Duration;

use serde_json::{Value, json};
use tandem_proto::{AuthState, ModelInfo};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::process::Command;

use crate::harness::AuthStatus;
use crate::harness::acp::session::session_models;

/// What one probe learned.
#[derive(Debug, Clone, PartialEq)]
pub struct Probe {
    pub status: AuthStatus,
    /// The signed-in account's catalog (empty when signed out).
    pub models: Vec<ModelInfo>,
}

/// JSON-RPC id of `initialize`.
const INIT: u64 = 1;
/// JSON-RPC id of `session/new`.
const NEW: u64 = 2;

/// How a `session/new` error reads: signed out, or a real failure.
pub fn is_auth_error(err: &Value) -> bool {
    let code = err["code"].as_i64();
    let msg = err["message"].as_str().unwrap_or("").to_ascii_lowercase();
    code == Some(-32000)
        || msg.contains("authentication required")
        || msg.contains("not signed in")
        || msg.contains("sign in")
        || msg.contains("login required")
}

/// The probe's verdict on the `session/new` answer.
pub fn verdict(msg: &Value) -> Result<Probe, String> {
    if let Some(err) = msg.get("error") {
        if is_auth_error(err) {
            return Ok(Probe {
                status: AuthStatus {
                    state: AuthState::SignedOut,
                    identity: None,
                },
                models: Vec::new(),
            });
        }
        return Err(format!(
            "agy acp session/new failed: {}",
            err["message"].as_str().unwrap_or("unknown error")
        ));
    }
    let result = msg.get("result").unwrap_or(&Value::Null);
    if result["sessionId"].as_str().is_none() {
        return Err("agy acp session/new returned no sessionId".into());
    }
    Ok(Probe {
        // ACP carries no account identity; the Google account is not reported.
        status: AuthStatus {
            state: AuthState::SignedIn,
            identity: None,
        },
        models: session_models(result).models,
    })
}

fn line(v: Value) -> String {
    let mut s = v.to_string();
    s.push('\n');
    s
}

/// Held for a probe's whole life. The harness and the accounts service both probe, often at the
/// same moment (a client connecting), and two `agy` that refresh one expired token together
/// corrupt its file; the second to run reads the token the first refreshed.
static ONE_AT_A_TIME: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

/// Runs `<bin> <args>` in `cwd` with exactly `env` and asks it for a session. Waits for any
/// other probe in this process first; `timeout` counts from when this one starts.
pub async fn run(
    bin: &Path,
    args: &[String],
    env: &[(String, String)],
    cwd: &Path,
    timeout: Duration,
) -> Result<Probe, String> {
    let _turn = ONE_AT_A_TIME.lock().await;
    std::fs::create_dir_all(cwd).map_err(|e| format!("probe directory: {e}"))?;
    let mut cmd = Command::new(bin);
    cmd.args(args)
        .current_dir(cwd)
        .env_clear()
        .envs(env.iter().map(|(k, v)| (k, v)))
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .kill_on_drop(true);
    let mut child = cmd
        .spawn()
        .map_err(|e| format!("could not run {}: {e}", bin.display()))?;
    let mut stdin = child.stdin.take().ok_or("no stdin")?;
    let mut lines = BufReader::new(child.stdout.take().ok_or("no stdout")?).lines();
    let mut session_id: Option<String> = None;
    let exchange = async {
        let init = json!({"jsonrpc": "2.0", "id": INIT, "method": "initialize", "params": {
            "protocolVersion": 1,
            "clientInfo": {"name": "tandem", "version": env!("CARGO_PKG_VERSION")},
            // The probe serves no files or terminals.
            "clientCapabilities": {"fs": {"readTextFile": false, "writeTextFile": false},
                                   "terminal": false}}});
        stdin
            .write_all(line(init).as_bytes())
            .await
            .map_err(|e| e.to_string())?;
        while let Some(text) = lines.next_line().await.map_err(|e| e.to_string())? {
            let Ok(msg) = serde_json::from_str::<Value>(&text) else {
                continue;
            };
            // A request from the agent (none expected before a prompt): refuse it so the
            // agent never waits on us.
            if msg.get("method").is_some() {
                if let Some(id) = msg.get("id").filter(|id| !id.is_null()) {
                    let refuse = json!({"jsonrpc": "2.0", "id": id,
                        "error": {"code": -32601, "message": "not supported by the probe"}});
                    stdin
                        .write_all(line(refuse).as_bytes())
                        .await
                        .map_err(|e| e.to_string())?;
                }
                continue;
            }
            match msg.get("id").and_then(Value::as_u64) {
                Some(INIT) => {
                    if let Some(err) = msg.get("error") {
                        return Err(format!(
                            "agy acp initialize failed: {}",
                            err["message"].as_str().unwrap_or("unknown error")
                        ));
                    }
                    let new = json!({"jsonrpc": "2.0", "id": NEW, "method": "session/new",
                        "params": {"cwd": cwd, "mcpServers": []}});
                    stdin
                        .write_all(line(new).as_bytes())
                        .await
                        .map_err(|e| e.to_string())?;
                }
                Some(NEW) => {
                    session_id = msg["result"]["sessionId"].as_str().map(str::to_owned);
                    return verdict(&msg);
                }
                _ => {}
            }
        }
        Err("agy acp exited before answering".to_owned())
    };
    let result = tokio::time::timeout(timeout, exchange)
        .await
        .unwrap_or_else(|_| Err("agy acp did not answer in time".into()));
    // stdin EOF ends an ACP agent; give it a moment to write its state, then kill it.
    drop(stdin);
    if tokio::time::timeout(Duration::from_secs(3), child.wait())
        .await
        .is_err()
    {
        let _ = child.start_kill();
        let _ = child.wait().await;
    }
    if let Some(id) = session_id {
        forget(bin, env, cwd, &id).await;
    }
    result
}

/// Deletes the probe's saved conversation (best effort: a leftover is clutter, not harm).
async fn forget(bin: &Path, env: &[(String, String)], cwd: &Path, id: &str) {
    let mut cmd = Command::new(bin);
    cmd.args(["conversations", "clean", "--yes", id])
        .current_dir(cwd)
        .env_clear()
        .envs(env.iter().map(|(k, v)| (k, v)))
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .kill_on_drop(true);
    match tokio::time::timeout(Duration::from_secs(10), cmd.status()).await {
        Ok(Ok(s)) if s.success() => {}
        other => tracing::debug!(?other, "agy: could not delete the probe's conversation"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn signed_out_is_the_documented_auth_error() {
        let p = verdict(&json!({"id": 2, "error": {"code": -32000,
            "message": "Authentication required"}}))
        .unwrap();
        assert_eq!(p.status.state, AuthState::SignedOut);
        assert!(p.models.is_empty());
        let p = verdict(&json!({"id": 2, "error": {"code": -32603,
            "message": "Authentication required: run agy acp --login"}}))
        .unwrap();
        assert_eq!(p.status.state, AuthState::SignedOut);
        let e = verdict(&json!({"id": 2, "error": {"code": -32603, "message": "boom"}}));
        assert_eq!(e.unwrap_err(), "agy acp session/new failed: boom");
    }

    #[test]
    fn signed_in_reads_either_model_shape() {
        let stable = verdict(
            &json!({"id": 2, "result": {"sessionId": "s1", "configOptions": [
            {"id": "model", "category": "model", "currentValue": "neon",
             "options": [{"value": "neon", "name": "Gemini 4 Neon"},
                         {"value": "carbon", "name": "Gemini 4 Carbon"}]},
            {"id": "thinking", "category": "thought_level", "options": []}]}}),
        )
        .unwrap();
        assert_eq!(stable.status.state, AuthState::SignedIn);
        assert_eq!(stable.status.identity, None);
        let ids: Vec<_> = stable.models.iter().map(|m| m.id.as_str()).collect();
        assert_eq!(ids, ["neon", "carbon"]);
        assert_eq!(stable.models[0].label, "Gemini 4 Neon");
        let unstable = verdict(&json!({"id": 2, "result": {"sessionId": "s1", "models": {
            "currentModelId": "neon",
            "availableModels": [{"modelId": "neon", "name": "Gemini 4 Neon"}]}}}))
        .unwrap();
        assert_eq!(unstable.models[0].id, "neon");
        assert!(verdict(&json!({"id": 2, "result": {}})).is_err());
    }
}
