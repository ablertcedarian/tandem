//! Per-axis turn caps (SPEC §10.3, `docs/M5-INTERFACES.md` §6): how a capped turn's tool
//! requests are decided, shared by the three drivers and the MCP gateway so the axes mean the
//! same everywhere.
//!
//! A capped turn (`TurnSpec.turn_cap` is `Some`: a non-owner started it, or the thread is
//! tainted) runs the harness at a native mode low enough that every exec, network or write
//! request reaches tandem ([`native_mode`]), and tandem answers each one by [`decide`]:
//! `Allow` answers it at once, `Ask` shows it to the session's approvers as usual, `Deny`
//! declines it at once with an audit row. Unknown requests count as `exec`.

use std::path::{Component, Path, PathBuf};

use tandem_proto::{CapLevel, RuntimeMode, TurnCap};

/// What a tool request does, for the cap.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Axis {
    /// Shell commands and anything that runs code (also every request tandem cannot classify).
    Exec,
    /// Web fetch/search, MCP servers that reach out.
    Network,
    /// A file write outside the session worktree.
    WritesOutside,
    /// A file write inside the worktree (governed by the cap's mode: auto-accepted from
    /// `auto-accept-edits` up).
    WritesInside,
    /// Reading files, asking the user, planning: not capped beyond the session's own rules.
    Free,
}

impl Axis {
    pub fn label(self) -> &'static str {
        match self {
            Self::Exec => "exec",
            Self::Network => "network",
            Self::WritesOutside => "writes outside the worktree",
            Self::WritesInside => "edits",
            Self::Free => "free",
        }
    }
}

/// Start of the thread notice a driver emits when the cap refuses a request; the actor turns
/// it into an audit row too.
pub const DENIED_NOTICE: &str = "Refused by this session's cap: ";

/// The notice for a refused request.
pub fn denied_notice(axis: Axis, tool: &str) -> String {
    let tool: String = tool.chars().filter(|c| !c.is_control()).take(80).collect();
    format!("{DENIED_NOTICE}{tool} ({})", axis.label())
}

/// The highest level the cap's mode allows for exec/network/outside writes: only full access
/// runs them unasked; any lower mode at most asks.
fn mode_ceiling(mode: RuntimeMode) -> CapLevel {
    if mode >= RuntimeMode::FullAccess {
        CapLevel::Allow
    } else {
        CapLevel::Ask
    }
}

/// How tandem answers a request on `axis` under `cap` with the turn's effective `mode`
/// (`cap.effective_mode(session mode)`).
pub fn decide(cap: &TurnCap, mode: RuntimeMode, axis: Axis) -> CapLevel {
    let mode = cap.effective_mode(mode);
    match axis {
        Axis::Exec => cap.exec.min(mode_ceiling(mode)),
        Axis::Network => cap.network.min(mode_ceiling(mode)),
        Axis::WritesOutside => cap.writes_outside_worktree.min(mode_ceiling(mode)),
        Axis::WritesInside => {
            if mode >= RuntimeMode::AutoAcceptEdits {
                CapLevel::Allow
            } else {
                CapLevel::Ask
            }
        }
        Axis::Free => CapLevel::Ask,
    }
}

/// The native mode a capped turn runs the harness at: supervised, so every exec, network and
/// write request comes to tandem and [`decide`] applies the axes (a harness's own
/// "accept edits" or "full access" would let some through unseen).
pub fn native_mode(cap: Option<&TurnCap>, effective: RuntimeMode) -> RuntimeMode {
    match cap {
        Some(_) => RuntimeMode::ApprovalRequired,
        None => effective,
    }
}

/// Whether `path` (absolute, or relative to `cwd`) stays inside `worktree` after resolving
/// `.`/`..` and, where the path exists, symlinks. A path that does not exist yet is resolved
/// through its nearest existing ancestor, so `worktree/link-to-home/new.txt` is outside.
pub fn inside(worktree: &Path, cwd: &Path, path: &Path) -> bool {
    let abs = if path.is_absolute() {
        path.to_path_buf()
    } else {
        cwd.join(path)
    };
    let Some(norm) = normalize(&abs) else {
        return false;
    };
    let root = std::fs::canonicalize(worktree).unwrap_or_else(|_| worktree.to_path_buf());
    resolve_existing(&norm).starts_with(&root)
}

fn normalize(p: &Path) -> Option<PathBuf> {
    let mut out = PathBuf::new();
    for c in p.components() {
        match c {
            Component::ParentDir => {
                if !out.pop() {
                    return None;
                }
            }
            Component::CurDir => {}
            other => out.push(other.as_os_str()),
        }
    }
    Some(out)
}

/// Canonicalizes the longest existing prefix of `p` and appends the rest.
fn resolve_existing(p: &Path) -> PathBuf {
    let mut existing = p.to_path_buf();
    let mut rest = Vec::new();
    loop {
        if let Ok(c) = std::fs::canonicalize(&existing) {
            let mut out = c;
            for r in rest.iter().rev() {
                out.push(r);
            }
            return out;
        }
        match (
            existing.file_name().map(|f| f.to_owned()),
            existing.parent(),
        ) {
            (Some(name), Some(parent)) => {
                rest.push(name);
                existing = parent.to_path_buf();
            }
            _ => return p.to_path_buf(),
        }
    }
}

/// A Claude tool name (and its input) → axis. `worktree`/`cwd` decide edits inside vs outside.
pub fn claude_axis(
    tool: &str,
    input: &serde_json::Value,
    worktree: Option<&Path>,
    cwd: &Path,
) -> Axis {
    match tool {
        "Read" | "Glob" | "Grep" | "LS" | "AskUserQuestion" | "ExitPlanMode" | "TodoWrite"
        | "Task" | "Agent" => Axis::Free,
        "WebFetch" | "WebSearch" => Axis::Network,
        "Edit" | "MultiEdit" | "Write" | "NotebookEdit" => {
            let path = ["file_path", "notebook_path", "path"]
                .iter()
                .find_map(|k| input.get(*k).and_then(|v| v.as_str()));
            write_axis(path.map(Path::new), worktree, cwd)
        }
        t if t.starts_with("mcp__tandem__") => Axis::Free,
        t if t.starts_with("mcp__") => Axis::Network,
        // Bash, BashOutput, KillShell and anything new.
        _ => Axis::Exec,
    }
}

/// A write to `path` → inside or outside the worktree (unknown path or worktree: outside).
/// Writes to harness, git or editor configuration inside the worktree count as outside
/// ([`CONFIG_NAMES`]): they can grant permissions or run code on a later turn.
pub fn write_axis(path: Option<&Path>, worktree: Option<&Path>, cwd: &Path) -> Axis {
    match (path, worktree) {
        (Some(p), Some(w)) if inside(w, cwd, p) && !touches_config(w, cwd, p) => Axis::WritesInside,
        _ => Axis::WritesOutside,
    }
}

/// Path components that make a write inside the worktree count as outside: `.claude/`
/// (settings with allow rules and hooks), `.codex/`, `.mcp.json`, `.git/` (hooks, `config`
/// with `core.hooksPath`/`core.fsmonitor`), `.envrc` (direnv) and `.vscode/` (tasks).
pub const CONFIG_NAMES: &[&str] = &[
    ".claude",
    ".codex",
    ".mcp.json",
    ".git",
    ".envrc",
    ".vscode",
];

/// Whether `path` (relative to `cwd`) names a [`CONFIG_NAMES`] entry below `worktree`.
fn touches_config(worktree: &Path, cwd: &Path, path: &Path) -> bool {
    let abs = normalize(&cwd.join(path)).unwrap_or_else(|| cwd.join(path));
    let rel = abs.strip_prefix(worktree).unwrap_or(&abs);
    rel.components().any(|c| match c {
        Component::Normal(n) => n
            .to_str()
            .is_none_or(|n| CONFIG_NAMES.iter().any(|c| c.eq_ignore_ascii_case(n))),
        _ => false,
    })
}

/// Claude tools whose requests the cap governs (exec, network, writes): a capped turn puts an
/// ask rule for each in Claude's flag settings layer so the user's allow rules cannot run
/// them before `can_use_tool` (where [`decide`] answers) is asked.
pub const CLAUDE_CAPPED_TOOLS: &[&str] = &[
    "Bash",
    "WebFetch",
    "WebSearch",
    "Edit",
    "MultiEdit",
    "Write",
    "NotebookEdit",
    // Skills and slash commands run whatever their definitions say ([`claude_axis`]: Exec).
    "Skill",
    "SlashCommand",
];

/// The `apply_flag_settings` body for a capped turn (`capped`) or for removing it again.
/// Verified on claude 2.1 (`get_settings` after each): the flag layer merges top-level keys,
/// `permissions.ask` is replaced, not appended, and `null` deletes a key so the user's own
/// `disableAllHooks` shows through again. Ask beats allow in Claude's rule order
/// (deny → ask → allow), whatever layer the allow rule comes from.
///
/// `mcp_servers` are the native MCP servers the session loaded (Claude's `system/init`;
/// present when the account opted out of `--strict-mcp-config` or managed MCP keeps them):
/// one server-wide `mcp__<name>` ask rule each, so an owner allow rule such as
/// `mcp__github__*` cannot run them in a capped turn without `can_use_tool` (where they are
/// the network axis). tandem's own gateway server (`tandem`) is capped in the gateway.
pub fn claude_flag_settings(capped: bool, mcp_servers: &[String]) -> serde_json::Value {
    if capped {
        let mut ask: Vec<String> = CLAUDE_CAPPED_TOOLS
            .iter()
            .map(|t| (*t).to_owned())
            .collect();
        ask.extend(
            mcp_servers
                .iter()
                .filter(|s| s.as_str() != "tandem")
                .map(|s| format!("mcp__{s}")),
        );
        serde_json::json!({
            "permissions": {"ask": ask},
            "disableAllHooks": true,
        })
    } else {
        serde_json::json!({"permissions": null, "disableAllHooks": null})
    }
}

/// An ACP `toolCall.kind` → axis (`read`, `edit`, `delete`, `move`, `search`, `execute`,
/// `think`, `fetch`, `switch_mode`, `other`). Edits are judged by their `locations`.
pub fn acp_axis(kind: Option<&str>, paths: &[&Path], worktree: Option<&Path>, cwd: &Path) -> Axis {
    match kind {
        Some("read" | "search" | "think" | "switch_mode") => Axis::Free,
        Some("fetch") => Axis::Network,
        Some("edit" | "delete" | "move") => {
            if paths.is_empty() {
                Axis::WritesOutside
            } else if paths
                .iter()
                .all(|p| write_axis(Some(p), worktree, cwd) == Axis::WritesInside)
            {
                Axis::WritesInside
            } else {
                Axis::WritesOutside
            }
        }
        _ => Axis::Exec,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    const DEFAULT: TurnCap = TurnCap::NON_OWNER_DEFAULT;

    #[test]
    fn non_owner_default_asks_for_every_axis_and_accepts_edits_inside() {
        for mode in RuntimeMode::ALL {
            assert_eq!(decide(&DEFAULT, mode, Axis::Exec), CapLevel::Ask);
            assert_eq!(decide(&DEFAULT, mode, Axis::Network), CapLevel::Ask);
            assert_eq!(decide(&DEFAULT, mode, Axis::WritesOutside), CapLevel::Ask);
        }
        assert_eq!(
            decide(&DEFAULT, RuntimeMode::FullAccess, Axis::WritesInside),
            CapLevel::Allow
        );
        assert_eq!(
            decide(&DEFAULT, RuntimeMode::ApprovalRequired, Axis::WritesInside),
            CapLevel::Ask,
            "the session mode still bounds the cap"
        );
    }

    #[test]
    fn deny_and_allow_axes() {
        let cap = TurnCap {
            mode: RuntimeMode::FullAccess,
            exec: CapLevel::Deny,
            network: CapLevel::Allow,
            writes_outside_worktree: CapLevel::Ask,
        };
        assert_eq!(
            decide(&cap, RuntimeMode::FullAccess, Axis::Exec),
            CapLevel::Deny
        );
        assert_eq!(
            decide(&cap, RuntimeMode::FullAccess, Axis::Network),
            CapLevel::Allow
        );
        assert_eq!(
            decide(&cap, RuntimeMode::AutoAcceptEdits, Axis::Network),
            CapLevel::Ask,
            "allow on an axis never exceeds the session mode"
        );
        assert_eq!(
            native_mode(Some(&cap), RuntimeMode::FullAccess),
            RuntimeMode::ApprovalRequired
        );
        assert_eq!(
            native_mode(None, RuntimeMode::FullAccess),
            RuntimeMode::FullAccess
        );
    }

    #[test]
    fn config_writes_inside_the_worktree_count_as_outside() {
        let w = Path::new("/w");
        for p in [
            ".claude/settings.local.json",
            "/w/.git/hooks/pre-commit",
            "sub/.git/config",
            ".mcp.json",
            ".CLAUDE/x",
            ".vscode/tasks.json",
            ".envrc",
        ] {
            assert_eq!(
                write_axis(Some(Path::new(p)), Some(w), w),
                Axis::WritesOutside,
                "{p}"
            );
        }
        assert_eq!(
            write_axis(Some(Path::new("src/claude.rs")), Some(w), w),
            Axis::WritesInside
        );
        // A worktree that itself sits below a dot directory is judged by the part below it.
        let w = Path::new("/home/u/.codex/wt");
        assert_eq!(
            write_axis(Some(Path::new("a.rs")), Some(w), w),
            Axis::WritesInside
        );
    }

    #[test]
    fn capped_claude_rules_ask_for_every_governed_tool_and_clear_again() {
        let on = claude_flag_settings(true, &["github".into(), "tandem".into()]);
        assert_eq!(on["disableAllHooks"], true);
        let ask = on["permissions"]["ask"].as_array().unwrap();
        assert!(ask.contains(&json!("mcp__github")), "{on}");
        assert!(!ask.contains(&json!("mcp__tandem")), "{on}");
        for t in ["Bash", "WebFetch", "WebSearch", "Edit", "Write", "Skill"] {
            assert!(
                on["permissions"]["ask"]
                    .as_array()
                    .unwrap()
                    .contains(&json!(t))
            );
        }
        let off = claude_flag_settings(false, &[]);
        assert!(off["permissions"].is_null() && off["disableAllHooks"].is_null());
    }

    #[test]
    fn inside_resolves_dots_and_symlinks() {
        let dir = tempfile::tempdir().unwrap();
        let wt = dir.path().join("wt");
        std::fs::create_dir_all(wt.join("src")).unwrap();
        let outside = dir.path().join("home");
        std::fs::create_dir_all(&outside).unwrap();
        std::os::unix::fs::symlink(&outside, wt.join("escape")).unwrap();
        assert!(inside(&wt, &wt, Path::new("src/a.rs")));
        assert!(
            inside(&wt, &wt, Path::new("src/new/b.rs")),
            "new files resolve via parents"
        );
        assert!(!inside(&wt, &wt, Path::new("../home/x")));
        assert!(
            !inside(&wt, &wt, Path::new("escape/x")),
            "symlink out of the worktree"
        );
        assert!(!inside(&wt, &wt, Path::new("/etc/passwd")));
        assert!(!inside(&wt, &wt, Path::new("../../../../../../..")));
    }

    #[test]
    fn tools_map_to_axes() {
        let dir = tempfile::tempdir().unwrap();
        let wt = dir.path();
        let a = |t: &str, i| claude_axis(t, &i, Some(wt), wt);
        assert_eq!(a("Bash", json!({"command": "ls"})), Axis::Exec);
        assert_eq!(
            a("SomethingNew", json!({})),
            Axis::Exec,
            "unknown counts as exec"
        );
        assert_eq!(a("WebFetch", json!({})), Axis::Network);
        assert_eq!(a("mcp__linear__create", json!({})), Axis::Network);
        assert_eq!(a("mcp__tandem__thread_read", json!({})), Axis::Free);
        assert_eq!(
            a("Edit", json!({"file_path": wt.join("x").to_str()})),
            Axis::WritesInside
        );
        assert_eq!(
            a("Write", json!({"file_path": "/tmp/elsewhere"})),
            Axis::WritesOutside
        );
        assert_eq!(a("Read", json!({"file_path": "/etc/passwd"})), Axis::Free);
        assert_eq!(acp_axis(Some("execute"), &[], Some(wt), wt), Axis::Exec);
        assert_eq!(acp_axis(None, &[], Some(wt), wt), Axis::Exec);
        assert_eq!(acp_axis(Some("fetch"), &[], Some(wt), wt), Axis::Network);
        assert_eq!(
            acp_axis(Some("edit"), &[], Some(wt), wt),
            Axis::WritesOutside
        );
    }
}
