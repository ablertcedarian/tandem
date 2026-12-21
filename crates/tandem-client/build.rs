//! Picks the minisign public key `sign::PINNED_PUBLIC_KEY` pins (docs/DESKTOP-RELEASE.md,
//! "Which daemon key a build trusts"). First match wins:
//!
//! 1. `TANDEM_MINISIGN_PUBKEY` (release builds): source `env`.
//! 2. `~/.config/tandem/tandemd-dev.pub`, this developer's own dev key, which
//!    `apps/desktop/scripts/dev-key.sh` writes next to the secret it generates: source `local`.
//! 3. The committed `keys/tandemd-dev.pub` (the original author's dev key): source `repo`.
//!
//! The source is passed to dependents' build scripts through `links` metadata
//! (`DEP_TANDEM_DAEMON_KEY_SOURCE`), so the desktop app's build script can refuse a release
//! build that pins anything but `env` unless the developer opted in with `TANDEM_ALLOW_DEV_KEY=1`.

use std::path::{Path, PathBuf};

fn main() {
    println!("cargo:rerun-if-env-changed=TANDEM_MINISIGN_PUBKEY");
    println!("cargo:rerun-if-env-changed=HOME");
    println!("cargo:rerun-if-changed=keys/tandemd-dev.pub");

    let local =
        std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".config/tandem/tandemd-dev.pub"));
    if let Some(local) = &local {
        watch(local);
    }

    let (key, source, origin) = if let Some(k) = std::env::var("TANDEM_MINISIGN_PUBKEY")
        .ok()
        .filter(|k| !k.trim().is_empty())
    {
        (key_line(&k), "env", "TANDEM_MINISIGN_PUBKEY".to_string())
    } else if let Some(p) = local.as_deref().filter(|p| p.is_file()) {
        let text = std::fs::read_to_string(p).unwrap_or_else(|e| panic!("{}: {e}", p.display()));
        (key_line(&text), "local", p.display().to_string())
    } else {
        let text = include_str!("keys/tandemd-dev.pub");
        (
            key_line(text),
            "repo",
            "crates/tandem-client/keys/tandemd-dev.pub".to_string(),
        )
    };
    if key.is_empty()
        || !key
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"+/=".contains(&b))
    {
        panic!("{origin}: not a minisign public key (expected one base64 line)");
    }
    println!("cargo:rustc-env=TANDEM_PINNED_PUBKEY={key}");
    println!("cargo:rustc-env=TANDEM_PINNED_PUBKEY_SOURCE={source}");
    println!("cargo:source={source}");
    println!("cargo:pubkey={key}");
    println!("cargo:origin={origin}");
}

/// The key line of either a bare base64 key or a minisign `.pub` file (comment line first).
fn key_line(text: &str) -> String {
    text.lines()
        .map(str::trim)
        .rfind(|l| !l.is_empty() && !l.starts_with("untrusted comment:"))
        .unwrap_or("")
        .to_string()
}

/// Reruns when the local key appears, changes or goes away. Cargo reruns on every build when a
/// watched path is missing, so a missing file is watched through `~/.config/tandem` or, failing
/// that, `~/.config` (a directory's mtime changes when an entry is created or removed; cargo
/// scans watched directories recursively, so this never climbs to `$HOME`). The build scripts
/// create `~/.config/tandem` before their first cargo build.
fn watch(file: &Path) {
    if file.exists() {
        println!("cargo:rerun-if-changed={}", file.display());
    }
    let tandem = file.parent();
    let config = tandem.and_then(Path::parent);
    for d in [tandem, config].into_iter().flatten() {
        if d.is_dir() {
            println!("cargo:rerun-if-changed={}", d.display());
            return;
        }
    }
}
