//! How a session's gateway endpoints reach each harness (SPEC §5, §7; R2 D.4). Tokens travel in
//! 0600 files or over the harness's own stdin protocol, never on argv.
//!
//! - **Claude**: a 0600 `--mcp-config` file of `{"type":"http", url, headers.Authorization}`
//!   entries, with `--strict-mcp-config` unless managed MCP config exists (then the org's
//!   policy wins and tandem's tools are unavailable for that account). An `Authorization`
//!   header keeps Claude from starting its own OAuth for the server.
//! - **Codex**: per-thread `config` over JSON-RPC (`thread/start`), one `mcp_servers.<name>`
//!   value per endpoint with an `http_headers.Authorization` (one app-server serves many
//!   threads, so the token cannot go in its env), and `mcp_servers.<native>.enabled = false`
//!   for native servers the gateway replaces under another name. Reference: T3
//!   `apps/server/src/orchestration-v2/Adapters/CodexAdapterV2.ts` (`codexThreadRuntimeParams`,
//!   `codexUserMcpServers`).

use std::io::{self, Write};
use std::path::Path;

use serde_json::{Map, Value, json};

use super::normalize_name;
use crate::harness::McpEndpoint;

/// Codex calls tools with this timeout; long tools (builds, deploys) must not be cut at the
/// default 60 s.
pub const CODEX_TOOL_TIMEOUT_SEC: u64 = 3900;

/// Where Claude looks for managed (org/machine) MCP config.
pub fn claude_managed_mcp_paths() -> &'static [&'static str] {
    if cfg!(target_os = "macos") {
        &["/Library/Application Support/ClaudeCode/managed-mcp.json"]
    } else {
        &["/etc/claude-code/managed-mcp.json"]
    }
}

/// Whether to pass `--strict-mcp-config`: yes unless managed MCP config exists.
pub fn claude_strict(managed_paths: &[&str]) -> bool {
    !managed_paths.iter().any(|p| Path::new(p).exists())
}

fn bearer(ep: &McpEndpoint) -> io::Result<String> {
    let token = std::fs::read_to_string(&ep.token_file)?;
    Ok(format!("Bearer {}", token.trim()))
}

/// The `--mcp-config` document for Claude.
pub fn claude_config(endpoints: &[McpEndpoint]) -> io::Result<Value> {
    let mut servers = Map::new();
    for ep in endpoints {
        servers.insert(
            ep.name.clone(),
            json!({"type": "http", "url": ep.url, "headers": {"Authorization": bearer(ep)?}}),
        );
    }
    Ok(json!({"mcpServers": servers}))
}

/// Writes [`claude_config`] to `path` as a new 0600 file (replacing an old one).
pub fn write_claude_config(path: &Path, endpoints: &[McpEndpoint]) -> io::Result<()> {
    use std::os::unix::fs::OpenOptionsExt;
    let body = serde_json::to_vec(&claude_config(endpoints)?).map_err(io::Error::other)?;
    if let Some(dir) = path.parent() {
        super::private_dir(dir)?;
    }
    let _ = std::fs::remove_file(path);
    let mut f = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(path)?;
    f.write_all(&body)?;
    f.sync_all()
}

/// Names of the MCP servers in a Codex `config.toml` (the account's generated one, or
/// `~/.codex/config.toml`).
pub fn codex_native_servers(config_toml: &str) -> Vec<String> {
    toml::from_str::<toml::Table>(config_toml)
        .ok()
        .and_then(|t| t.get("mcp_servers").and_then(|v| v.as_table()).cloned())
        .map(|t| t.keys().cloned().collect())
        .unwrap_or_default()
}

/// Per-thread Codex config entries (dotted keys, as `thread/start` `config` takes them).
pub fn codex_thread_config(
    endpoints: &[McpEndpoint],
    native_servers: &[String],
) -> io::Result<Map<String, Value>> {
    let mut out = Map::new();
    for ep in endpoints {
        out.insert(
            format!("mcp_servers.{}", ep.name),
            json!({
                "url": ep.url,
                "http_headers": {"Authorization": bearer(ep)?},
                "tool_timeout_sec": CODEX_TOOL_TIMEOUT_SEC,
            }),
        );
    }
    for native in native_servers {
        // Codex splits override keys on dots: such a name cannot be addressed.
        if native.contains('.') || endpoints.iter().any(|e| &e.name == native) {
            continue;
        }
        if endpoints.iter().any(|e| e.name == normalize_name(native)) {
            out.insert(format!("mcp_servers.{native}.enabled"), Value::Bool(false));
        }
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;

    fn eps(dir: &Path) -> Vec<McpEndpoint> {
        let tf = dir.join("token");
        std::fs::write(&tf, "tdm_s_abc\n").unwrap();
        ["linear", "my-srv", "tandem"]
            .iter()
            .map(|n| McpEndpoint {
                name: (*n).into(),
                url: format!("http://127.0.0.1:9/mcp/{n}"),
                token_file: tf.clone(),
            })
            .collect()
    }

    #[test]
    fn claude_file_is_private_and_header_authenticated() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("s/mcp.json");
        write_claude_config(&p, &eps(dir.path())).unwrap();
        write_claude_config(&p, &eps(dir.path())).unwrap();
        assert_eq!(
            std::fs::metadata(&p).unwrap().permissions().mode() & 0o777,
            0o600
        );
        let v: Value = serde_json::from_slice(&std::fs::read(&p).unwrap()).unwrap();
        assert_eq!(v["mcpServers"]["linear"]["type"], "http");
        assert_eq!(
            v["mcpServers"]["linear"]["headers"]["Authorization"],
            "Bearer tdm_s_abc"
        );
        assert!(claude_strict(&["/nonexistent/managed-mcp.json"]));
        let managed = dir.path().join("managed-mcp.json");
        std::fs::write(&managed, "{}").unwrap();
        assert!(!claude_strict(&[managed.to_str().unwrap()]));
    }

    #[test]
    fn codex_replaces_native_servers() {
        let dir = tempfile::tempdir().unwrap();
        let natives = codex_native_servers(
            "[mcp_servers.linear]\ncommand = \"x\"\n[mcp_servers.My-Srv]\nurl = \"u\"\n\
             [mcp_servers.other]\ncommand = \"o\"\n",
        );
        assert_eq!(natives, ["My-Srv", "linear", "other"]);
        let c = codex_thread_config(&eps(dir.path()), &natives).unwrap();
        assert_eq!(
            c["mcp_servers.linear"]["url"],
            "http://127.0.0.1:9/mcp/linear"
        );
        assert_eq!(
            c["mcp_servers.linear"]["http_headers"]["Authorization"],
            "Bearer tdm_s_abc"
        );
        // Same name: replaced by the whole-value override. Other name: disabled.
        assert!(!c.contains_key("mcp_servers.linear.enabled"));
        assert_eq!(c["mcp_servers.My-Srv.enabled"], false);
        // Not covered by the gateway: left alone.
        assert!(!c.contains_key("mcp_servers.other.enabled"));
        assert!(c.contains_key("mcp_servers.tandem"));
    }
}
