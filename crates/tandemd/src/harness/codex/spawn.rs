//! How a Codex app-server is launched and how tandem's selection maps onto Codex params
//! (SPEC §5, R3 §1.2, §2.3, §2.11).

use std::ffi::OsString;
use std::path::{Path, PathBuf};

use serde_json::{Map, Value, json};
use tandem_proto::{Effort, InteractionMode, RuntimeMode, ThreadId};

use crate::harness::claude::spawn::ENV_ALLOWLIST;
use crate::harness::{AccountHome, McpEndpoint};

/// Never inherited: the daemon may run inside a Codex session or with a provider key that
/// would bill a different account than the one selected (R2 C.5.6). Accounts that use an API
/// key set it through the quirk table instead.
pub const ENV_STRIP_PREFIXES: &[&str] = &["CODEX_", "OPENAI_"];

fn inherited(name: &str) -> bool {
    (ENV_ALLOWLIST.contains(&name) || name.starts_with("LC_"))
        && !ENV_STRIP_PREFIXES
            .iter()
            .any(|p| name.to_ascii_uppercase().starts_with(p))
}

/// Exact argv and environment for one account's app-server.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LaunchPlan {
    pub program: PathBuf,
    pub args: Vec<String>,
    pub env: Vec<(OsString, OsString)>,
}

/// `codex app-server` for an account. `-c thread_unload_delay_secs=0` makes
/// `thread/unsubscribe` stop a thread's stdio MCP servers promptly (T3
/// `codexLaunchArgs.ts:19-27`). Nothing secret ever goes on argv (SPEC §5).
pub fn plan(
    binary: &Path,
    home: &AccountHome,
    quirk_env: &[(String, String)],
    inherited_env: &[(OsString, OsString)],
    extra_args: &[String],
) -> LaunchPlan {
    let mut args = vec![
        "app-server".to_string(),
        "-c".into(),
        "thread_unload_delay_secs=0".into(),
    ];
    args.extend(extra_args.iter().cloned());
    let mut env: Vec<(OsString, OsString)> = inherited_env
        .iter()
        .filter(|(k, _)| k.to_str().is_some_and(inherited))
        .cloned()
        .collect();
    let mut set = |k: &str, v: OsString| {
        env.retain(|(ek, _)| ek != k);
        env.push((k.into(), v));
    };
    if let AccountHome::Shadow(dir) = home {
        // Codex rejects a literal `~` (T3 `CodexProvider.ts:631-641`); the path is absolute.
        set("CODEX_HOME", dir.clone().into_os_string());
    }
    for (k, v) in quirk_env {
        set(k, v.into());
    }
    LaunchPlan {
        program: binary.to_path_buf(),
        args,
        env,
    }
}

/// Approval policy, sandbox and reviewer for a mode (T3 `CodexAdapterV2.ts:868-913`). Full
/// access uses a granular policy that still lets MCP elicitations through, never `never`,
/// which silently rejects browser and app prompts before the client sees them (R3 §5 #5).
#[derive(Debug, Clone, PartialEq)]
pub struct Policy {
    pub approval: Value,
    /// `turn/start.sandboxPolicy`.
    pub sandbox_policy: Value,
    /// `thread/start.sandbox`.
    pub sandbox_mode: &'static str,
    pub reviewer: &'static str,
}

pub fn policy(mode: RuntimeMode) -> Policy {
    match mode {
        RuntimeMode::ApprovalRequired => Policy {
            approval: json!("untrusted"),
            sandbox_policy: json!({"type": "readOnly"}),
            sandbox_mode: "read-only",
            reviewer: "user",
        },
        RuntimeMode::AutoAcceptEdits => Policy {
            approval: json!("on-request"),
            sandbox_policy: json!({"type": "workspaceWrite"}),
            sandbox_mode: "workspace-write",
            reviewer: "user",
        },
        RuntimeMode::Auto => Policy {
            approval: json!("on-request"),
            sandbox_policy: json!({"type": "workspaceWrite"}),
            sandbox_mode: "workspace-write",
            reviewer: "auto_review",
        },
        RuntimeMode::FullAccess => Policy {
            approval: json!({"granular": {
                "mcp_elicitations": true,
                "rules": false,
                "sandbox_approval": false,
                "request_permissions": false,
                "skill_approval": false
            }}),
            sandbox_policy: json!({"type": "dangerFullAccess"}),
            sandbox_mode: "danger-full-access",
            reviewer: "user",
        },
    }
}

/// tandem effort → Codex `ReasoningEffort`, limited to what the model supports (empty =
/// unknown, pass through). `max` falls back to `xhigh` where unsupported.
pub fn effort(e: Effort, supported: &[String]) -> String {
    let want = match e {
        Effort::Minimal => "minimal",
        Effort::Low => "low",
        Effort::Medium => "medium",
        Effort::High => "high",
        Effort::Xhigh => "xhigh",
        Effort::Max => "max",
    };
    if supported.is_empty() || supported.iter().any(|s| s == want) {
        return want.to_string();
    }
    let ladder = ["minimal", "low", "medium", "high", "xhigh", "max"];
    let pos = ladder.iter().position(|l| *l == want).unwrap_or(2);
    // Nearest supported at or below, else the lowest supported.
    ladder[..=pos]
        .iter()
        .rev()
        .find(|l| supported.iter().any(|s| s == *l))
        .map(|s| (*s).to_string())
        .unwrap_or_else(|| supported[0].clone())
}

pub fn effort_from_codex(s: &str) -> Option<Effort> {
    Some(match s {
        "minimal" | "none" => Effort::Minimal,
        "low" => Effort::Low,
        "medium" => Effort::Medium,
        "high" => Effort::High,
        "xhigh" => Effort::Xhigh,
        "max" | "ultra" => Effort::Max,
        _ => return None,
    })
}

/// `turn/start.collaborationMode` for plan mode (experimental; T3 `CodexAdapterV2.ts:1051`).
pub fn collaboration_mode(interaction: InteractionMode, model: &str, effort: &str) -> Value {
    let mode = match interaction {
        InteractionMode::Plan => "plan",
        InteractionMode::Default => "default",
    };
    json!({"mode": mode, "settings": {"model": model, "reasoning_effort": effort}})
}

/// Codex splits override keys on every `.`, so a server name must avoid it; SPEC §7
/// normalizes names to `[a-z0-9_-]` (R3 §5 #12).
pub fn mcp_name(name: &str) -> String {
    let n: String = name
        .chars()
        .map(|c| {
            let c = c.to_ascii_lowercase();
            if c.is_ascii_alphanumeric() || c == '_' || c == '-' {
                c
            } else {
                '_'
            }
        })
        .collect();
    if n.is_empty() { "mcp".into() } else { n }
}

/// Grace before optional MCP servers are given up on; Codex's 1 s default starves cold
/// npx/uvx servers (R3 §2.11).
pub const MCP_STARTUP_GRACE_MS: u64 = 10_000;

/// Per-thread `config` overrides for `thread/start|resume|fork` (R3 §2.11). The MCP part is
/// M2's single writer ([`crate::mcp::deliver::codex_thread_config`]): one dotted key per gateway
/// endpoint (never a whole `mcp_servers` table, so the user's own servers survive) with the
/// bearer token in a header, and `enabled = false` for `native_servers` (from the account's
/// `config.toml`) the gateway replaces. The token travels over the app-server's stdin, never
/// argv. Commands the agent runs get `TANDEM_THREAD_ID` (port detection, SPEC §8).
pub fn thread_config(
    thread: ThreadId,
    endpoints: &[McpEndpoint],
    native_servers: &[String],
) -> std::io::Result<Value> {
    let mut cfg = Map::new();
    cfg.insert(
        "mcp_optional_startup_grace_ms".into(),
        json!(MCP_STARTUP_GRACE_MS),
    );
    cfg.insert(
        format!(
            "shell_environment_policy.set.{}",
            crate::pty::manager::ENV_THREAD_ID
        ),
        json!(thread.to_string()),
    );
    // Codex splits override keys on `.`: names are normalized before they become keys.
    let endpoints: Vec<McpEndpoint> = endpoints
        .iter()
        .map(|ep| McpEndpoint {
            name: mcp_name(&ep.name),
            ..ep.clone()
        })
        .collect();
    cfg.extend(crate::mcp::deliver::codex_thread_config(
        &endpoints,
        native_servers,
    )?);
    Ok(Value::Object(cfg))
}

/// Names of the MCP servers in the account's own `config.toml` (its shadow home, or the user's
/// `CODEX_HOME` / `~/.codex` for account 0), for [`thread_config`].
pub fn native_mcp_servers(home: &AccountHome) -> Vec<String> {
    let dir = match home {
        AccountHome::Shadow(dir) => Some(dir.clone()),
        AccountHome::Default => std::env::var_os("CODEX_HOME")
            .map(PathBuf::from)
            .or_else(|| std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".codex"))),
    };
    dir.and_then(|d| std::fs::read_to_string(d.join("config.toml")).ok())
        .map(|t| crate::mcp::deliver::codex_native_servers(&t))
        .unwrap_or_default()
}

/// The image extensions sent as `localImage` inputs; other attachments are named in the text.
pub fn is_image(path: &Path) -> bool {
    path.extension().and_then(|e| e.to_str()).is_some_and(|e| {
        matches!(
            e.to_ascii_lowercase().as_str(),
            "png" | "jpg" | "jpeg" | "gif" | "webp" | "bmp"
        )
    })
}

/// `turn/start.input` / `turn/steer.input` for a prompt.
pub fn user_input(text: &str, attachments: &[PathBuf]) -> Value {
    let mut text = text.to_string();
    let mut items = Vec::new();
    let others: Vec<&PathBuf> = attachments.iter().filter(|p| !is_image(p)).collect();
    if !others.is_empty() {
        text.push_str("\n\nAttached files:");
        for p in others {
            text.push_str(&format!("\n- {}", p.display()));
        }
    }
    items.push(json!({"type": "text", "text": text}));
    for p in attachments.iter().filter(|p| is_image(p)) {
        items.push(json!({"type": "localImage", "path": p.display().to_string()}));
    }
    Value::Array(items)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn env_is_allowlisted_and_home_is_set() {
        let inherited: Vec<(OsString, OsString)> = [
            ("HOME", "/home/u"),
            ("PATH", "/bin"),
            ("CODEX_HOME", "/elsewhere"),
            ("CODEX_SANDBOX", "seatbelt"),
            ("OPENAI_API_KEY", "sk-x"),
            ("AWS_SECRET_ACCESS_KEY", "x"),
            ("LC_ALL", "C"),
        ]
        .iter()
        .map(|(k, v)| (OsString::from(k), OsString::from(v)))
        .collect();
        let p = plan(
            Path::new("/opt/codex"),
            &AccountHome::Shadow("/state/codex/a1".into()),
            &[],
            &inherited,
            &[],
        );
        let keys: Vec<String> = p
            .env
            .iter()
            .map(|(k, _)| k.to_string_lossy().into_owned())
            .collect();
        assert_eq!(keys, ["HOME", "PATH", "LC_ALL", "CODEX_HOME"]);
        assert_eq!(p.env[3].1, OsString::from("/state/codex/a1"));
        assert_eq!(p.args, ["app-server", "-c", "thread_unload_delay_secs=0"]);
        let p = plan(
            Path::new("codex"),
            &AccountHome::Default,
            &[("OPENAI_API_KEY".into(), "from-quirk".into())],
            &inherited,
            &[],
        );
        assert!(
            p.env
                .iter()
                .any(|(k, v)| k == "OPENAI_API_KEY" && v == "from-quirk")
        );
        assert!(!p.env.iter().any(|(k, _)| k == "CODEX_HOME"));
    }

    /// R3 §5 #5: full access is granular with elicitations on, never `never`.
    #[test]
    fn full_access_is_granular_never_never() {
        for m in RuntimeMode::ALL {
            assert_ne!(policy(m).approval, json!("never"), "{m:?}");
        }
        let full = policy(RuntimeMode::FullAccess);
        assert_eq!(full.approval["granular"]["mcp_elicitations"], json!(true));
        assert_eq!(full.sandbox_policy, json!({"type": "dangerFullAccess"}));
        assert_eq!(policy(RuntimeMode::Auto).reviewer, "auto_review");
        assert_eq!(
            policy(RuntimeMode::ApprovalRequired).sandbox_mode,
            "read-only"
        );
    }

    #[test]
    fn efforts_clamp_to_the_model() {
        let s: Vec<String> = ["low", "medium", "high", "xhigh"]
            .map(String::from)
            .to_vec();
        assert_eq!(effort(Effort::Max, &s), "xhigh");
        assert_eq!(effort(Effort::Minimal, &s), "low");
        assert_eq!(effort(Effort::High, &s), "high");
        assert_eq!(effort(Effort::Max, &[]), "max");
        assert_eq!(effort_from_codex("ultra"), Some(Effort::Max));
    }

    /// R3 §5 #12: names with `.` cannot be addressed; grace ≥ 10 s.
    #[test]
    fn mcp_config_is_per_server_with_header_and_grace() {
        let dir = tempfile::tempdir().unwrap();
        let tok = dir.path().join("t");
        std::fs::write(&tok, "secret-token\n").unwrap();
        let eps = vec![McpEndpoint {
            name: "My.Server".into(),
            url: "http://127.0.0.1:9/mcp/my".into(),
            token_file: tok,
        }];
        let cfg = thread_config(
            ThreadId::from_parts(1, [0; 10]),
            &eps,
            &["My.Server".into()],
        )
        .unwrap();
        assert!(cfg["mcp_optional_startup_grace_ms"].as_u64().unwrap() >= 10_000);
        let server = &cfg["mcp_servers.my_server"];
        assert_eq!(server["url"], json!("http://127.0.0.1:9/mcp/my"));
        assert_eq!(
            server["http_headers"]["Authorization"],
            json!("Bearer secret-token")
        );
        assert!(cfg.get("mcp_servers").is_none(), "never a whole table");
        // A native server the gateway replaces under its normalized name is turned off; a
        // dotted native name cannot be addressed and is left alone.
        assert!(cfg.get("mcp_servers.My.Server.enabled").is_none());
        assert_eq!(
            cfg["shell_environment_policy.set.TANDEM_THREAD_ID"],
            json!(ThreadId::from_parts(1, [0; 10]).to_string())
        );
        assert_eq!(mcp_name("linear"), "linear");
    }

    #[test]
    fn inputs_split_images_from_files() {
        let v = user_input(
            "look",
            &[PathBuf::from("/a/shot.PNG"), PathBuf::from("/a/notes.txt")],
        );
        assert_eq!(v[0]["type"], json!("text"));
        assert!(v[0]["text"].as_str().unwrap().contains("/a/notes.txt"));
        assert_eq!(v[1], json!({"type": "localImage", "path": "/a/shot.PNG"}));
    }
}
