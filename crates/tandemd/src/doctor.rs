//! `tandemd doctor`: read-only checks of the local install (SPEC §11.4). It never repairs
//! anything; `serve` tightens permissions itself on start. Sandbox, linger and relay checks
//! join with the features they check (M1, M5).

use std::io;
use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::path::{Path, PathBuf};

use crate::transport::{TandemPaths, acquire_instance_lock};

/// Harness CLIs the M1 drivers run.
const HARNESS_BINARIES: [&str; 2] = ["claude", "codex"];

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Check {
    pub name: String,
    pub ok: bool,
    pub detail: String,
}

impl Check {
    fn new(name: impl Into<String>, ok: bool, detail: impl Into<String>) -> Self {
        Self {
            name: name.into(),
            ok,
            detail: detail.into(),
        }
    }
}

/// Runs every check. `path_var` is `$PATH` (a parameter so tests control it).
pub async fn checks(paths: &TandemPaths, path_var: Option<&str>) -> Vec<Check> {
    let mut out = Vec::new();
    for dir in [paths.root.clone(), paths.run_dir()] {
        out.push(private_dir(&dir));
    }
    let running = match acquire_instance_lock(&paths.lock()) {
        Ok(_released_on_drop) => false,
        Err(e) if e.kind() == io::ErrorKind::WouldBlock => true,
        Err(e) if e.kind() == io::ErrorKind::NotFound => false,
        Err(e) => {
            out.push(Check::new("daemon lock", false, e.to_string()));
            false
        }
    };
    let socket = tandem_wire::UnixTransport::connect(&paths.socket()).await;
    out.push(match (running, socket) {
        (true, Ok(_)) => Check::new("daemon", true, "running and accepting connections"),
        (true, Err(e)) => Check::new("daemon", false, format!("holds the lock but: {e}")),
        (false, _) => Check::new("daemon", true, "not running (started on first attach)"),
    });
    out.push(sandbox_check(
        tokio::task::spawn_blocking(|| tandem_shim::sandbox::detect(None))
            .await
            .ok(),
    ));
    let accounts = crate::accounts::AccountsConfig::from_env();
    out.extend(secret_checks(&accounts));
    for bin in HARNESS_BINARIES {
        out.push(match find_on_path(bin, path_var) {
            Some(p) => Check::new(bin, true, p.display().to_string()),
            None => Check::new(bin, false, "not found on PATH"),
        });
    }
    out
}

/// SPEC §10.6: which OS sandbox harnesses get. bubblewrap and sandbox-exec pass; landlock
/// passes but says what it cannot do; none fails (harnesses run unsandboxed).
fn sandbox_check(d: Option<tandem_shim::sandbox::Detection>) -> Check {
    use tandem_shim::sandbox::SandboxBackend;
    let Some(d) = d else {
        return Check::new("sandbox", false, "detection failed");
    };
    match d.backend {
        Some(SandboxBackend::Landlock) => Check::new(
            "sandbox",
            true,
            format!(
                "{} — degraded: the daemon socket stays connectable (the peer ancestry check \
                 downgrades harness processes) and harnesses cannot create entries directly in \
                 $HOME; install a bubblewrap that can create user namespaces for the full sandbox",
                d.summary()
            ),
        ),
        Some(_) => Check::new("sandbox", true, d.summary()),
        None => Check::new("sandbox", false, d.summary()),
    }
}

/// SPEC §10.6 secret storage: the MCP gateway's secrets and account tokens/API keys use the
/// Secret Service when a session bus and a provider answer, else 0600 files labeled plaintext;
/// harnesses get account secrets on descriptors.
fn secret_checks(accounts: &crate::accounts::AccountsConfig) -> Vec<Check> {
    // Read-only: no Secret Service round trip (that would write a probe item to the keyring).
    let env = &accounts.base_env;
    let get = |k: &str| env.iter().find(|(n, _)| n == k).map(|(_, v)| v.clone());
    let bus = get("DBUS_SESSION_BUS_ADDRESS").is_some_and(|v| !v.is_empty())
        || get("XDG_RUNTIME_DIR").is_some_and(|d| Path::new(&d).join("bus").exists());
    let secret_tool = find_on_path("secret-tool", get("PATH").as_deref()).is_some();
    let plaintext = accounts
        .state_root
        .join("mcp")
        .join(crate::mcp::secrets::PLAINTEXT_FILE);
    let mut out = Vec::new();
    out.push(if plaintext.exists() {
        Check::new(
            "mcp secrets",
            true,
            format!(
                "plaintext file (0600) at {}: plaintext at rest",
                plaintext.display()
            ),
        )
    } else if cfg!(target_os = "linux") && bus && secret_tool {
        Check::new(
            "mcp secrets",
            true,
            "Secret Service (session bus and secret-tool present; the gateway falls back to a \
             0600 plaintext file if no keyring answers)",
        )
    } else {
        Check::new(
            "mcp secrets",
            true,
            format!(
                "plaintext file (0600), plaintext at rest: {}",
                if !bus {
                    "no session bus"
                } else {
                    "secret-tool not installed"
                }
            ),
        )
    });
    let dir = accounts.secrets_dir();
    let files: Vec<_> = std::fs::read_dir(&dir)
        .map(|r| r.flatten().map(|e| e.path()).collect())
        .unwrap_or_default();
    let loose: Vec<String> = files
        .iter()
        .filter(|p| std::fs::metadata(p).is_ok_and(|m| m.permissions().mode() & 0o077 != 0))
        .map(|p| p.display().to_string())
        .collect();
    let keyring = cfg!(target_os = "linux") && bus && secret_tool;
    out.push(if !loose.is_empty() {
        Check::new(
            "account secrets",
            false,
            format!("readable by others: {}", loose.join(", ")),
        )
    } else if keyring {
        Check::new(
            "account secrets",
            true,
            format!(
                "Secret Service (session bus and secret-tool present; 0600 files if no keyring                  answers); {} 0600 file(s) in {} from before or from a fallback, which the next                  sign-in moves into the keyring",
                files.len(),
                dir.display()
            ),
        )
    } else if files.is_empty() {
        Check::new(
            "account secrets",
            true,
            "none stored; new ones go to 0600 files (plaintext at rest: no Secret Service)",
        )
    } else {
        Check::new(
            "account secrets",
            true,
            format!(
                "{} file(s) in {}, 0600, plaintext at rest ({}); harnesses get them on \
                 descriptors and the sandbox denies the files",
                files.len(),
                dir.display(),
                if !bus {
                    "no session bus"
                } else if cfg!(target_os = "linux") {
                    "secret-tool not installed"
                } else {
                    "no Secret Service on this OS"
                }
            ),
        )
    });
    out
}

fn private_dir(dir: &Path) -> Check {
    let name = dir.display().to_string();
    match std::fs::metadata(dir) {
        Ok(m) if m.permissions().mode() & 0o077 != 0 => Check::new(
            name,
            false,
            format!("mode {:o}; expected 700", m.permissions().mode() & 0o777),
        ),
        Ok(m) => Check::new(name, true, format!("private (uid {})", m.uid())),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Check::new(name, true, "not created yet"),
        Err(e) => Check::new(name, false, e.to_string()),
    }
}

fn find_on_path(bin: &str, path_var: Option<&str>) -> Option<PathBuf> {
    std::env::split_paths(path_var?)
        .map(|d| d.join(bin))
        .find(|p| {
            std::fs::metadata(p).is_ok_and(|m| m.is_file() && m.permissions().mode() & 0o111 != 0)
        })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn reports_loose_dirs_missing_binaries_and_a_stopped_daemon() {
        let home = tempfile::tempdir().unwrap();
        let paths = TandemPaths::new(home.path().join("t"));
        paths.ensure_dirs().unwrap();
        std::fs::set_permissions(paths.run_dir(), std::fs::Permissions::from_mode(0o755)).unwrap();
        let bin = home.path().join("bin");
        std::fs::create_dir(&bin).unwrap();
        let claude = bin.join("claude");
        std::fs::write(&claude, "#!/bin/sh\n").unwrap();
        std::fs::set_permissions(&claude, std::fs::Permissions::from_mode(0o755)).unwrap();

        let checks = checks(&paths, bin.to_str()).await;
        let get = |name: &str| checks.iter().find(|c| c.name == name).unwrap().clone();
        assert!(get(&paths.root.display().to_string()).ok);
        assert!(!get(&paths.run_dir().display().to_string()).ok);
        assert!(get("daemon").ok, "a stopped daemon is fine");
        assert_eq!(get("claude").detail, claude.display().to_string());
        assert!(!get("codex").ok);

        let _held = acquire_instance_lock(&paths.lock()).unwrap();
        let checks = super::checks(&paths, None).await;
        let daemon = checks.iter().find(|c| c.name == "daemon").unwrap();
        assert!(!daemon.ok, "a lock holder that does not listen is reported");
    }
}
