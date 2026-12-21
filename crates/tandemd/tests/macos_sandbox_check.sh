#!/bin/sh
# SPEC §10.6 on macOS, in two parts.
#
# 1. From Linux (or a Mac): compile-checks the macOS-only spawn-registry code
#    (src/sandbox/proc_macos.rs) for aarch64-apple-darwin in a scratch crate, as
#    macos_ports_check.sh does for port detection, and clippy-checks tandem-shim (sandbox-exec
#    backend) for the same target. Needs: rustup target add aarch64-apple-darwin.
# 2. On a Mac only (`--run`): the registry unit test natively, tandem-shim's sandbox tests
#    (the real shim runs its child under sandbox-exec: denied tree unreadable, carve-out
#    writable), then the exact profile the shim builds on a probe: denied file unreadable,
#    carve-out writable, denied unix socket refuses connections, and a sandbox-exec nested
#    inside it (what Claude Code's and Codex's own Seatbelt sandboxes do) still starts and
#    applies its own profile. Prints PASS or the first FAIL.
set -eu
here=$(cd "$(dirname "$0")/.." && pwd)
root=$(cd "$here/../.." && pwd)
module="$here/src/sandbox/proc_macos.rs"
libc_version=$(awk '/^name = "libc"$/ { getline; gsub(/version = |"/, ""); print; exit }' "$root/Cargo.lock")
scratch="${CARGO_TARGET_DIR:-$root/target}/macos-sandbox-check"
mkdir -p "$scratch/src"
cat >"$scratch/Cargo.toml" <<TOML
[package]
name = "macos-sandbox-check"
version = "0.0.0"
edition = "2024"
publish = false

[lib]
path = "src/lib.rs"

[dependencies]
libc = "=$libc_version"

[lints.rust]
missing_debug_implementations = "warn"

[workspace]
TOML
cat >"$scratch/src/lib.rs" <<RS
//! Scratch crate: tandemd's macOS spawn-registry facts, checked alone.
#[path = "$module"]
pub mod proc_macos;
RS
target=aarch64-apple-darwin
if [ "$(uname -s)" = Darwin ]; then target=$(rustc -vV | awk '/^host:/ { print $2 }'); fi
(cd "$scratch" && RUSTFLAGS="-D warnings" CARGO_TARGET_DIR="$scratch/target" \
    cargo check --offline --quiet --target "$target" --all-targets)
echo "proc_macos.rs: ok for $target"
(cd "$root" && CARGO_TARGET_DIR="$root/target/macos-check" \
    cargo clippy --quiet -p tandem-shim --target "$target" --all-targets -- -D warnings)
echo "tandem-shim: clippy ok for $target"

[ "${1:-}" = "--run" ] || exit 0
[ "$(uname -s)" = Darwin ] || { echo "--run needs macOS" >&2; exit 2; }

(cd "$scratch" && CARGO_TARGET_DIR="$scratch/target" cargo test --offline --quiet)
(cd "$root" && cargo build --quiet -p tandem-shim && cargo test --quiet -p tandem-shim --test sandbox)
shim="$root/target/debug/tandem-shim"
work=$(mktemp -d)
trap 'kill $(cat "$work/sock.pid" 2>/dev/null) 2>/dev/null; rm -rf "$work"' EXIT
work=$(cd "$work" && pwd -P) # /var -> /private/var: Seatbelt matches real paths
mkdir -p "$work/home/.tandem/worktrees/w" "$work/run"
echo SECRET >"$work/home/.tandem/secret"
python3 -c 'import socket,sys,os; s=socket.socket(socket.AF_UNIX); s.bind(sys.argv[1]); s.listen(1); open(sys.argv[2],"w").write(str(os.getpid())); s.accept()' \
    "$work/home/daemon.sock" "$work/sock.pid" &
sleep 1
cat >"$work/spec.json" <<JSON
{"backend":"sandbox_exec","deny":["$work/home/.tandem"],"deny_connect":["$work/home/daemon.sock"],
 "writable":["$work/home/.tandem/worktrees/w"],"required":true,"readable":[],"read_only":[]}
JSON
cat >"$work/probe.sh" <<SH
cat "$work/home/.tandem/secret" 2>/dev/null && echo "FAIL: read a denied file" && exit 1
echo ok >"$work/home/.tandem/worktrees/w/x" || { echo "FAIL: carve-out not writable"; exit 1; }
python3 -c 'import socket,sys; s=socket.socket(socket.AF_UNIX); s.connect(sys.argv[1])' "$work/home/daemon.sock" 2>/dev/null \
    && echo "FAIL: connected to a denied socket" && exit 1
/usr/bin/sandbox-exec -p '(version 1)(allow default)(deny file-read* (literal "/etc/hosts"))' /bin/cat /etc/hosts >/dev/null 2>&1 \
    && echo "FAIL: nested profile not applied" && exit 1
/usr/bin/sandbox-exec -p '(version 1)(allow default)' /usr/bin/true \
    || { echo "FAIL: a nested sandbox-exec cannot start (harness sandboxes would break)"; exit 1; }
# Ways for launchd or another app to run a command outside the sandbox (SPEC §10.6).
/bin/launchctl list >/dev/null 2>&1 && echo "FAIL: launchctl runs inside the sandbox" && exit 1
/usr/bin/open -g -a TextEdit >/dev/null 2>&1 && echo "FAIL: open runs inside the sandbox" && exit 1
/usr/bin/osascript -e 'tell application "Finder" to get name' >/dev/null 2>&1 \
    && echo "FAIL: Apple Events reach another app" && exit 1
# Known limitation (docs/SANDBOX.md): Seatbelt cannot scope Keychain items, so Claude logins
# kept there stay readable. Reported, not failed; -w is not passed, nothing is printed.
/usr/bin/security find-generic-password -s "Claude Code-credentials" >/dev/null 2>&1 \
    && echo "NOTE: a Claude Code Keychain login is readable inside the sandbox (known limitation)"
echo PASS
SH
# The exact profile the shim applies (`tandem-shim __sandbox-plan` prints the wrapped argv:
# sandbox-exec, -p, <profile>, program…), run on the probe.
profile=$("$shim" __sandbox-plan "$work/spec.json" | sed -n '3,/^__END_PROFILE__$/p' | sed '$d')
/usr/bin/sandbox-exec -p "$profile" /bin/sh "$work/probe.sh"
