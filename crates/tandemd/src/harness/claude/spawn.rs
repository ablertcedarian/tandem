//! How a Claude session process is launched (SPEC §5, R1 §2, R2 C.5.6): exact argv, an
//! allowlisted environment, and the MCP config as a 0600 file.

use std::ffi::OsString;
use std::path::{Path, PathBuf};

use tandem_proto::{Effort, InteractionMode, RuntimeMode, ThreadId};

use crate::harness::{AccountHome, SessionSpec};

/// Inherited variables passed through to the CLI. Everything else is dropped: the daemon may
/// itself run inside a Claude Code terminal or a provider sandbox whose variables would make
/// the child join the parent session or bill a different account (R2 A, T3
/// `Drivers/ClaudeHome.ts:50-64`).
pub const ENV_ALLOWLIST: &[&str] = &[
    "HOME",
    "USER",
    "LOGNAME",
    "PATH",
    "SHELL",
    "TERM",
    "COLORTERM",
    "LANG",
    "LANGUAGE",
    "TZ",
    "TMPDIR",
    "XDG_CONFIG_HOME",
    "XDG_DATA_HOME",
    "XDG_CACHE_HOME",
    "XDG_STATE_HOME",
    "XDG_RUNTIME_DIR",
    // Secret Service / keychain access and git over ssh.
    "DBUS_SESSION_BUS_ADDRESS",
    "SSH_AUTH_SOCK",
    // Corporate proxies and CAs.
    "HTTP_PROXY",
    "HTTPS_PROXY",
    "NO_PROXY",
    "http_proxy",
    "https_proxy",
    "no_proxy",
    "NODE_EXTRA_CA_CERTS",
    "SSL_CERT_FILE",
    "SSL_CERT_DIR",
];

/// Inherited `LC_*` locale variables also pass.
fn allowed(name: &str) -> bool {
    ENV_ALLOWLIST.contains(&name) || name.starts_with("LC_")
}

/// Never inherited, even if an allowlist edit lets them through, and never accepted from the
/// account quirk table unless the account is configured for it (R2 C.5.6; SPEC §5). Prefix
/// entries end in `*`.
pub const ENV_STRIP: &[&str] = &[
    "CLAUDE_CODE_OAUTH_*",
    "CLAUDE_CODE_API_KEY_*",
    "ANTHROPIC_API_KEY",
    "ANTHROPIC_AUTH_TOKEN",
    "ANTHROPIC_PROFILE",
    "ANTHROPIC_CONFIG_DIR",
    "CLAUDE_SECURESTORAGE_CONFIG_DIR",
    "CLAUDECODE",
    "CLAUDE_CODE_SESSION_ID",
    "CLAUDE_CODE_HOST_SESSION_ID",
    "CLAUDE_CODE_CHILD_SESSION",
    "CLAUDE_CODE_SESSION_ATTENDED",
    "CLAUDE_CODE_MESSAGING_SOCKET",
    "CLAUDE_CODE_MESSAGING_TOKEN",
    "CLAUDE_CODE_EXECPATH",
    "CLAUDE_CODE_DESKTOP_APP_VERSION",
    "CLAUDE_CODE_SDK_HAS_HOST_AUTH_REFRESH",
    "CLAUDE_CODE_SDK_HAS_OAUTH_REFRESH",
    "CLAUDE_EFFORT",
    "CLAUDE_PID",
    "CLAUDE_AGENT_SDK_VERSION",
    "NODE_OPTIONS",
    "DEBUG",
];

pub fn stripped(name: &str) -> bool {
    let upper = name.to_ascii_uppercase();
    ENV_STRIP.iter().any(|p| match p.strip_suffix('*') {
        Some(prefix) => upper.starts_with(prefix),
        None => upper == *p,
    }) || (upper.starts_with("CLAUDE_CODE_")
        && (upper.contains("SESSION")
            || upper.contains("MESSAGING")
            || upper.contains("HOST_AUTH")))
}

/// Set on every launch (SPEC §5). `sdk-ts` keeps auto mode on the free server-side check
/// (T3 issue #34562: another entrypoint switched it to a billed local classifier); A/B before
/// changing it.
pub const ENV_FIXED: &[(&str, &str)] = &[
    ("CLAUDE_CODE_ENTRYPOINT", "sdk-ts"),
    ("CLAUDE_CODE_SDK_READS_SESSION_STATE", "1"),
    ("CLAUDE_CODE_STARTUP_FAILURE_RESULTS", "1"),
    ("BUN_ENABLE_CRASH_REPORTING", "0"),
];

/// Managed MCP config forbids `--strict-mcp-config` (R2 A; T3 `ClaudeHome.ts:93-105`). The
/// paths and the check are M2's ([`crate::mcp::deliver`]), the one MCP delivery module.
pub fn managed_mcp_present() -> bool {
    use crate::mcp::deliver::{claude_managed_mcp_paths, claude_strict};
    !claude_strict(claude_managed_mcp_paths())
}

/// Claude permission mode for a tandem mode.
pub fn permission_mode(mode: RuntimeMode, interaction: InteractionMode) -> &'static str {
    if interaction == InteractionMode::Plan {
        return "plan";
    }
    match mode {
        RuntimeMode::ApprovalRequired => "default",
        RuntimeMode::AutoAcceptEdits => "acceptEdits",
        RuntimeMode::Auto => "auto",
        RuntimeMode::FullAccess => "bypassPermissions",
    }
}

/// The tandem mode a Claude permission mode corresponds to (for mode changes the CLI makes on
/// its own, e.g. leaving plan mode). `dontAsk` only runs pre-approved tools, so it ranks as
/// approval-required.
pub fn from_permission_mode(mode: &str) -> Option<(RuntimeMode, InteractionMode)> {
    Some(match mode {
        "default" | "manual" | "dontAsk" => {
            (RuntimeMode::ApprovalRequired, InteractionMode::Default)
        }
        "acceptEdits" => (RuntimeMode::AutoAcceptEdits, InteractionMode::Default),
        "auto" => (RuntimeMode::Auto, InteractionMode::Default),
        "bypassPermissions" => (RuntimeMode::FullAccess, InteractionMode::Default),
        "plan" => (RuntimeMode::ApprovalRequired, InteractionMode::Plan),
        _ => return None,
    })
}

pub fn effort_flag(e: Effort) -> &'static str {
    match e {
        // Claude has no "minimal"; low is the nearest supported level.
        Effort::Minimal | Effort::Low => "low",
        Effort::Medium => "medium",
        Effort::High => "high",
        Effort::Xhigh => "xhigh",
        Effort::Max => "max",
    }
}

/// A tandem id as a Claude session id: UUIDv7 bytes in the hyphenated form Claude expects
/// (R1 §2.2). Fresh sessions use a newly minted id, never the thread's: shadow homes share
/// `projects/`, so a second fresh session on the same thread (after a revert to the start, an
/// account or harness switch, or a daemon restart) would get `Session ID … is already in use`.
pub fn session_id_for(thread: ThreadId) -> String {
    let b = thread.to_bytes();
    let hex: String = b.iter().map(|x| format!("{x:02x}")).collect();
    format!(
        "{}-{}-{}-{}-{}",
        &hex[0..8],
        &hex[8..12],
        &hex[12..16],
        &hex[16..20],
        &hex[20..32]
    )
}

/// Everything needed to start one session process.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LaunchPlan {
    pub program: PathBuf,
    pub args: Vec<String>,
    pub env: Vec<(OsString, OsString)>,
    pub cwd: PathBuf,
    /// Native session id (minted or resumed).
    pub session_id: String,
    /// The 0600 MCP config this plan references; the caller writes it with [`write_mcp_config`]
    /// and deletes it when the session ends.
    pub mcp_file: Option<PathBuf>,
    /// `--strict-mcp-config` was left out because managed MCP config exists: tandem's gateway
    /// tools are unavailable for this account.
    pub managed_mcp: bool,
}

/// Inputs to [`plan`] that come from the host rather than the session.
#[derive(Debug, Clone)]
pub struct HostFacts {
    pub inherited_env: Vec<(OsString, OsString)>,
    pub managed_mcp: bool,
    pub is_root: bool,
    /// Directory for per-session 0600 files.
    pub run_dir: PathBuf,
    /// `--strict-mcp-config` (the default). Accounts that opt out of the gateway keep native
    /// Claude MCP (SPEC §7).
    pub strict_mcp: bool,
}

pub fn plan(binary: &Path, spec: &SessionSpec, host: &HostFacts) -> LaunchPlan {
    // A fork (a rolled-back conversation) continues under a fresh id; the source transcript
    // stays as it was. A fresh session also takes a newly minted id (see [`session_id_for`]);
    // the actor learns it from `SessionStarted`.
    let fork = spec.resume.as_ref().zip(spec.fork_at.as_ref());
    let (session_id, resume) = match (&spec.resume, fork) {
        (Some(id), None) => (id.clone(), true),
        _ => (session_id_for(ThreadId::new()), false),
    };
    let mut args: Vec<String> = [
        "-p",
        "--output-format",
        "stream-json",
        "--input-format",
        "stream-json",
        "--verbose",
        "--include-partial-messages",
        "--permission-prompt-tool",
        "stdio",
        "--permission-mode",
        permission_mode(spec.mode, spec.interaction),
        "--setting-sources",
        "user,project,local",
    ]
    .map(String::from)
    .to_vec();
    // Lets a later set_permission_mode switch to full access; it grants nothing by itself.
    // Claude refuses it as root (R1 §2.2), so leave it out there.
    if !host.is_root {
        args.push("--allow-dangerously-skip-permissions".into());
    }
    if let Some((source, at)) = fork {
        // Verified on claude 2.1 (stream-json): `--resume S --resume-session-at <assistant uuid>
        // --fork-session` keeps the transcript up to and including that message; with
        // `--session-id` the fork takes that id.
        args.extend([
            "--resume".into(),
            source.clone(),
            "--resume-session-at".into(),
            at.clone(),
            "--fork-session".into(),
            "--session-id".into(),
            session_id.clone(),
        ]);
    } else if resume {
        args.extend(["--resume".into(), session_id.clone()]);
    } else {
        args.extend(["--session-id".into(), session_id.clone()]);
    }
    if let Some(model) = &spec.model {
        args.extend(["--model".into(), model.clone()]);
    }
    if let Some(effort) = spec.effort {
        args.extend(["--effort".into(), effort_flag(effort).into()]);
    }
    let mcp_file = (!spec.mcp.is_empty()).then(|| mcp_config_path(&host.run_dir, spec.thread_id));
    if let Some(file) = &mcp_file {
        args.extend(["--mcp-config".into(), file.display().to_string()]);
    }
    let managed = host.managed_mcp;
    if host.strict_mcp && !managed {
        args.push("--strict-mcp-config".into());
    }

    let mut env: Vec<(OsString, OsString)> = host
        .inherited_env
        .iter()
        .filter(|(k, _)| k.to_str().is_some_and(|k| allowed(k) && !stripped(k)))
        .cloned()
        .collect();
    let mut set = |k: &str, v: OsString| {
        env.retain(|(ek, _)| ek != k);
        env.push((k.into(), v));
    };
    for (k, v) in ENV_FIXED {
        set(k, (*v).into());
    }
    if let AccountHome::Shadow(dir) = &spec.account.home {
        // CLAUDE_CONFIG_DIR, never HOME: changing HOME hides macOS Keychain items (R1 §2.3).
        set("CLAUDE_CONFIG_DIR", dir.clone().into_os_string());
    }
    // The account's quirk-table entries are deliberate configuration, so they may set
    // variables the inherited env may not (e.g. a headless token account).
    // Secret references (`TANDEM_SECRET_*`) stay references here; the spawner resolves them
    // ([`crate::accounts::env::resolve_refs_os`]) so no secret sits in a plan.
    for (k, v) in &spec.account.env {
        set(k, v.into());
    }
    // Port detection (SPEC §8) maps a listening process to its thread by this variable.
    set(
        crate::pty::manager::ENV_THREAD_ID,
        spec.thread_id.to_string().into(),
    );
    LaunchPlan {
        program: binary.to_path_buf(),
        args,
        env,
        cwd: spec.cwd.clone(),
        session_id,
        mcp_file,
        managed_mcp: managed,
    }
}

/// Where a thread's 0600 MCP config lives (deterministic, so a re-attached session can
/// still delete it when it ends).
pub fn mcp_config_path(run_dir: &Path, thread: ThreadId) -> PathBuf {
    run_dir.join(format!("claude-mcp-{thread}.json"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::harness::McpEndpoint;
    use crate::harness::{AccountEnv, SandboxProfile};
    use serde_json::{Value, json};
    use tandem_proto::AccountId;

    fn spec() -> SessionSpec {
        SessionSpec {
            thread_id: ThreadId::from_parts(1_700_000_000_000, [42; 10]),
            account: AccountEnv {
                account_id: AccountId::from_parts(1, [1; 10]),
                home: AccountHome::Default,
                env: vec![],
            },
            cwd: "/work/repo".into(),
            model: Some("haiku".into()),
            effort: Some(Effort::Minimal),
            mode: RuntimeMode::AutoAcceptEdits,
            interaction: InteractionMode::Default,
            mcp: vec![],
            sandbox: SandboxProfile::default(),
            resume: None,
            fork_at: None,
        }
    }

    fn host(env: &[(&str, &str)]) -> HostFacts {
        HostFacts {
            inherited_env: env
                .iter()
                .map(|(k, v)| ((*k).into(), (*v).into()))
                .collect(),
            managed_mcp: false,
            is_root: false,
            run_dir: "/run/t".into(),
            strict_mcp: true,
        }
    }

    #[test]
    fn exact_argv_for_a_new_session() {
        let p = plan(Path::new("claude"), &spec(), &host(&[]));
        let sid = p.session_id.clone();
        assert_eq!(sid.len(), 36);
        assert_eq!(&sid[14..15], "7", "UUIDv7 version nibble");
        assert_eq!(
            p.args,
            [
                "-p",
                "--output-format",
                "stream-json",
                "--input-format",
                "stream-json",
                "--verbose",
                "--include-partial-messages",
                "--permission-prompt-tool",
                "stdio",
                "--permission-mode",
                "acceptEdits",
                "--setting-sources",
                "user,project,local",
                "--allow-dangerously-skip-permissions",
                "--session-id",
                sid.as_str(),
                "--model",
                "haiku",
                "--effort",
                "low",
                "--strict-mcp-config",
            ]
        );
        assert_eq!(p.session_id, sid);
        assert_eq!(p.cwd, PathBuf::from("/work/repo"));
    }

    #[test]
    fn every_fresh_session_on_a_thread_gets_its_own_id() {
        // A revert to checkpoint 0, an account switch or Claude -> Codex -> Claude all open a
        // second fresh session on the same thread; Claude refuses a `--session-id` whose
        // transcript already exists in the shared `projects/` dir ("already in use").
        let s = spec();
        let first = plan(Path::new("claude"), &s, &host(&[]));
        let second = plan(Path::new("claude"), &s, &host(&[]));
        assert_ne!(first.session_id, second.session_id);
        assert_ne!(first.session_id, session_id_for(s.thread_id));
        for p in [&first, &second] {
            let i = p.args.iter().position(|a| a == "--session-id").unwrap();
            assert_eq!(p.args[i + 1], p.session_id);
            assert!(!p.args.contains(&"--resume".to_string()));
        }
    }

    #[test]
    fn a_fork_resumes_the_source_cut_at_the_turn_under_a_new_id() {
        let mut s = spec();
        s.resume = Some("src-session".into());
        s.fork_at = Some("assistant-uuid".into());
        let p = plan(Path::new("claude"), &s, &host(&[]));
        let joined = p.args.join(" ");
        assert!(joined.contains(&format!(
            "--resume src-session --resume-session-at assistant-uuid --fork-session --session-id {}",
            p.session_id
        )));
        assert_ne!(p.session_id, "src-session");
        assert_ne!(p.session_id, session_id_for(s.thread_id));
        // Without a source session there is nothing to fork.
        s.resume = None;
        let p = plan(Path::new("claude"), &s, &host(&[]));
        assert!(!p.args.join(" ").contains("--fork-session"));
    }

    #[test]
    fn resume_mcp_file_managed_and_root() {
        let mut s = spec();
        s.resume = Some("abc".into());
        s.interaction = InteractionMode::Plan;
        s.mcp = vec![McpEndpoint {
            name: "linear".into(),
            url: "http://127.0.0.1:1/mcp/linear".into(),
            token_file: "/t".into(),
        }];
        let mut h = host(&[]);
        h.managed_mcp = true;
        h.is_root = true;
        let p = plan(Path::new("claude"), &s, &h);
        let joined = p.args.join(" ");
        assert!(joined.contains("--resume abc"));
        assert!(!joined.contains("--session-id"));
        assert!(joined.contains("--permission-mode plan"));
        let file = format!("/run/t/claude-mcp-{}.json", s.thread_id);
        assert!(joined.contains(&format!("--mcp-config {file}")));
        assert!(!joined.contains("--strict-mcp-config"));
        assert!(!joined.contains("--allow-dangerously-skip-permissions"));
        assert!(p.managed_mcp);
        // Never inline JSON on argv.
        assert!(!p.args.iter().any(|a| a.contains('{')));
    }

    #[test]
    fn environment_is_allowlisted_and_scrubbed() {
        let mut s = spec();
        s.account.home = AccountHome::Shadow("/state/claude/a1".into());
        s.account.env = vec![("ENABLE_CLAUDEAI_MCP_SERVERS".into(), "false".into())];
        let p = plan(
            Path::new("claude"),
            &s,
            &host(&[
                ("HOME", "/home/u"),
                ("PATH", "/usr/bin"),
                ("LC_ALL", "C.UTF-8"),
                ("CLAUDECODE", "1"),
                ("CLAUDE_CODE_SESSION_ID", "parent"),
                ("CLAUDE_CODE_OAUTH_TOKEN", "secret"),
                ("CLAUDE_CODE_OAUTH_TOKEN_FILE_DESCRIPTOR", "3"),
                ("ANTHROPIC_API_KEY", "secret"),
                ("ANTHROPIC_BASE_URL", "http://proxy"),
                ("CLAUDE_CODE_ENTRYPOINT", "cli"),
                ("NODE_OPTIONS", "--inspect"),
                ("RANDOM_VAR", "x"),
            ]),
        );
        let env: Vec<(String, String)> = p
            .env
            .iter()
            .map(|(k, v)| (k.to_string_lossy().into(), v.to_string_lossy().into()))
            .collect();
        let get = |k: &str| env.iter().find(|(ek, _)| ek == k).map(|(_, v)| v.as_str());
        assert_eq!(get("HOME"), Some("/home/u"));
        assert_eq!(get("PATH"), Some("/usr/bin"));
        assert_eq!(get("LC_ALL"), Some("C.UTF-8"));
        assert_eq!(get("CLAUDE_CODE_ENTRYPOINT"), Some("sdk-ts"));
        assert_eq!(get("CLAUDE_CODE_SDK_READS_SESSION_STATE"), Some("1"));
        assert_eq!(get("CLAUDE_CODE_STARTUP_FAILURE_RESULTS"), Some("1"));
        assert_eq!(get("CLAUDE_CONFIG_DIR"), Some("/state/claude/a1"));
        assert_eq!(get("ENABLE_CLAUDEAI_MCP_SERVERS"), Some("false"));
        for gone in [
            "CLAUDECODE",
            "CLAUDE_CODE_SESSION_ID",
            "CLAUDE_CODE_OAUTH_TOKEN",
            "CLAUDE_CODE_OAUTH_TOKEN_FILE_DESCRIPTOR",
            "ANTHROPIC_API_KEY",
            "ANTHROPIC_BASE_URL",
            "NODE_OPTIONS",
            "RANDOM_VAR",
        ] {
            assert_eq!(get(gone), None, "{gone} leaked");
        }
        assert_eq!(
            env.iter()
                .filter(|(k, _)| k == "CLAUDE_CODE_ENTRYPOINT")
                .count(),
            1
        );
    }

    #[test]
    fn strip_list_matches_prefixes_and_session_vars() {
        assert!(stripped("CLAUDE_CODE_OAUTH_TOKEN"));
        assert!(stripped("CLAUDE_CODE_OAUTH_REFRESH_TOKEN"));
        assert!(stripped("CLAUDE_CODE_FOO_SESSION_BAR"));
        assert!(stripped("ANTHROPIC_AUTH_TOKEN"));
        assert!(!stripped("HOME"));
        assert!(!allowed("ANTHROPIC_BASE_URL"));
    }

    #[test]
    fn mode_mapping_round_trips() {
        for m in RuntimeMode::ALL {
            let s = permission_mode(m, InteractionMode::Default);
            assert_eq!(from_permission_mode(s), Some((m, InteractionMode::Default)));
        }
        assert_eq!(
            permission_mode(RuntimeMode::FullAccess, InteractionMode::Plan),
            "plan"
        );
        assert_eq!(from_permission_mode("weird"), None);
    }

    #[test]
    fn mcp_config_file_is_0600_with_bearer_from_token_file() {
        // The one MCP writer (M2's `mcp::deliver`) produces the file this driver points at.
        use crate::mcp::deliver::write_claude_config;
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let token = dir.path().join("tok");
        std::fs::write(&token, "abc123\n").unwrap();
        let path = dir.path().join("run/mcp.json");
        write_claude_config(
            &path,
            &[McpEndpoint {
                name: "linear".into(),
                url: "http://127.0.0.1:9/mcp/linear".into(),
                token_file: token,
            }],
        )
        .unwrap();
        let mode = std::fs::metadata(&path).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600);
        let v: Value = serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
        assert_eq!(
            v,
            json!({"mcpServers": {"linear": {"type": "http", "url": "http://127.0.0.1:9/mcp/linear",
                "headers": {"Authorization": "Bearer abc123"}}}})
        );
    }
}
