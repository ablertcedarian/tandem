//! Claude Code shadow homes (SPEC §6, R2 Part C). Account 0 runs with `CLAUDE_CONFIG_DIR`
//! unset (never set to `~/.claude`: T3 #29674 switches to a hashed Keychain item). Every other
//! account gets a `CLAUDE_CONFIG_DIR` at a stable literal path that is **default-private**:
//! only the account-free entries below are linked to the shared `~/.claude`, so a new entry in
//! a future Claude release is private by default (the reverse of T3's Codex layout, which broke
//! in T3 #5817 / #8578).
//!
//! Private, never linked or read: `.claude.json` (account and usage caches, T3 #39770),
//! `.credentials.json` / the Keychain item, policy files, caches and `sessions/`.

use std::io;
use std::path::Path;

use super::links::{Report, check_layout, ensure_dir_link, ensure_file_link, mkdir_private};
use crate::harness::AccountHome;

/// Shared by directory link: account-free state (R2 A.5).
pub const SHARED_DIRS: &[&str] = &[
    "projects",
    "file-history",
    "session-env",
    "todos",
    "tasks",
    "plans",
    "agent-memory",
    "skills",
    "agents",
    "commands",
    "output-styles",
    "plugins",
];

/// Shared by file link. Claude refuses to *write* settings through a symlink (R2 C.4), so
/// tandem applies user-settings writes to the shared file itself.
pub const SHARED_FILES: &[&str] = &["settings.json", "CLAUDE.md", "keybindings.json"];

/// Whether `name` (a top-level entry of a shadow home) is one materialization manages; the
/// watcher ignores everything else.
pub fn managed(name: &str) -> bool {
    SHARED_DIRS.contains(&name) || SHARED_FILES.contains(&name)
}

/// Creates or repairs the shadow home at `shadow` against the shared home `shared`. Cheap
/// (about 15 `lstat`s when nothing changed), so it runs before every spawn.
pub fn materialize(shared: &Path, shadow: &Path) -> io::Result<Report> {
    check_layout(shared, shadow)?;
    mkdir_private(shared)?;
    mkdir_private(shadow)?;
    let mut report = Report::default();
    for name in SHARED_DIRS {
        ensure_dir_link(shared, shadow, name, &mut report)?;
    }
    for name in SHARED_FILES {
        ensure_file_link(shared, shadow, name, &mut report)?;
    }
    Ok(report)
}

/// Environment for a Claude process of this account: the literal shadow path (macOS names the
/// Keychain item after its hash, so it must never be canonicalized or re-spelled).
pub fn env(home: &AccountHome) -> Vec<(String, String)> {
    match home {
        AccountHome::Default => Vec::new(),
        AccountHome::Shadow(p) => {
            vec![("CLAUDE_CONFIG_DIR".into(), p.to_string_lossy().into_owned())]
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    #[test]
    fn materializes_default_private_layout_against_a_fake_home() {
        let dir = tempfile::tempdir().unwrap();
        let shared = dir.path().join("fake-home/.claude");
        let shadow = dir.path().join("state/claude/acct");
        fs::create_dir_all(shared.join("skills/hello")).unwrap();
        fs::write(shared.join("skills/hello/SKILL.md"), "hi").unwrap();
        fs::write(shared.join("settings.json"), "{}").unwrap();
        // Private files of the default account must never show up in the shadow.
        fs::write(shared.join(".credentials.json"), "{}").unwrap();
        fs::write(shared.join("policy-limits.json"), "{}").unwrap();
        fs::create_dir_all(shared.join("sessions")).unwrap();

        let report = materialize(&shared, &shadow).unwrap();
        assert_eq!(report.conflicts().count(), 0);
        for name in SHARED_DIRS {
            assert_eq!(fs::read_link(shadow.join(name)).unwrap(), shared.join(name));
        }
        assert_eq!(
            fs::read_link(shadow.join("settings.json")).unwrap(),
            shared.join("settings.json")
        );
        assert!(fs::symlink_metadata(shadow.join("CLAUDE.md")).is_err());
        assert_eq!(
            fs::read_to_string(shadow.join("skills/hello/SKILL.md")).unwrap(),
            "hi"
        );
        for private in [
            ".credentials.json",
            ".claude.json",
            "policy-limits.json",
            "sessions",
        ] {
            assert!(
                fs::symlink_metadata(shadow.join(private)).is_err(),
                "{private} leaked into the shadow"
            );
        }
        use std::os::unix::fs::PermissionsExt;
        assert_eq!(
            fs::metadata(&shadow).unwrap().permissions().mode() & 0o777,
            0o700
        );
        // Second pass is a no-op.
        assert!(!materialize(&shared, &shadow).unwrap().changed());
    }

    #[test]
    fn env_uses_the_literal_path_and_nothing_for_account_zero() {
        assert!(env(&AccountHome::Default).is_empty());
        let p = std::path::PathBuf::from("/s/./claude/a");
        assert_eq!(
            env(&AccountHome::Shadow(p)),
            vec![("CLAUDE_CONFIG_DIR".to_owned(), "/s/./claude/a".to_owned())]
        );
    }
}
