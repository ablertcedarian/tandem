#!/bin/sh
# Compile-checks every macOS-only line of port detection for aarch64-apple-darwin from Linux.
#
# A full `cargo check -p tandemd --target aarch64-apple-darwin` needs a macOS C toolchain
# (ring and zstd-sys build C), so the macOS code lives in one std+libc module,
# src/pty/ports_macos.rs, which this script builds on its own in a scratch crate with the
# workspace lints that matter (unsafe_code denied, warnings as errors), unit tests included.
# ports.rs reaches it only through items that exist on every platform, so the Linux build
# type-checks those call sites.
#
# Needs: rustup target add aarch64-apple-darwin. Uses the libc already in Cargo.lock (offline).
set -eu
here=$(cd "$(dirname "$0")/.." && pwd)
root=$(cd "$here/../.." && pwd)
module="$here/src/pty/ports_macos.rs"
libc_version=$(awk '/^name = "libc"$/ { getline; gsub(/version = |"/, ""); print; exit }' "$root/Cargo.lock")
scratch="${CARGO_TARGET_DIR:-$root/target}/macos-ports-check"
mkdir -p "$scratch/src"
cat >"$scratch/Cargo.toml" <<EOF
[package]
name = "macos-ports-check"
version = "0.0.0"
edition = "2024"
publish = false

[lib]
path = "src/lib.rs"

[dependencies]
libc = "=$libc_version"

[lints.rust]
unsafe_code = "deny"
missing_debug_implementations = "warn"

[workspace]
EOF
cat >"$scratch/src/lib.rs" <<EOF
//! Scratch crate: tandemd's macOS port detection, checked alone.
#[path = "$module"]
pub mod ports_macos;

/// What ports.rs calls (scan_source over Libproc).
pub fn scan_inputs(roots: &[u32], pid: u32) -> usize {
    use ports_macos::{Libproc, ProcSource};
    let src = Libproc;
    src.descendants(roots).len() + src.environ(pid).map_or(0, |e| e.len()) + src.listeners().len()
}
EOF
cd "$scratch"
RUSTFLAGS="-D warnings" CARGO_TARGET_DIR="$scratch/target" \
    cargo check --offline --quiet --target aarch64-apple-darwin --all-targets
echo "ports_macos.rs: ok for aarch64-apple-darwin"
