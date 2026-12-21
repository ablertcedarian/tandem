#!/bin/sh
# Builds the static musl tandemd the desktop app uploads to Linux machines (SPEC §9) and signs
# it. Run on Linux (or on the Mac with cargo-zigbuild: TANDEM_ZIGBUILD=1).
#
#   sh apps/desktop/scripts/build-tandemd-musl.sh [target ...]
#
# Targets default to x86_64-unknown-linux-musl. Output: target/dist/tandemd-<target> and
# tandemd-<target>.minisig. Signing key: $TANDEM_SIGNING_KEY (default: the dev key at
# ~/.config/tandem/tandemd-dev.key, generated on first use: dev-key.sh). See
# docs/DESKTOP-RELEASE.md for the release key.
set -eu
scripts=$(cd "$(dirname "$0")" && pwd)
root=$(cd "$scripts/../../.." && pwd)
tandem_root=$root
cd "$root"
. "$scripts/dev-key.sh"
targets=${*:-x86_64-unknown-linux-musl}
version=$(sed -n 's/^version = "\(.*\)"/\1/p' Cargo.toml | head -n 1)
mkdir -p target/dist
tandem_key_dir_prepare
cargo build --release -p tandem-client --bin tandem-sign
tandem_signing_key target/release/tandem-sign --release
# Off Linux the host strip cannot read ELF (Apple's only warns and exits 0), so cross builds
# strip with the toolchain's LLVM objcopy, which needs rustup's llvm-tools component.
host=$(rustc -vV | sed -n 's/^host: //p')
rust_objcopy="$(rustc --print sysroot)/lib/rustlib/$host/bin/rust-objcopy"
if [ "$(uname -s)" != Linux ]; then rustup component add llvm-tools >/dev/null 2>&1 || true; fi
for t in $targets; do
  rustup target add "$t" >/dev/null 2>&1 || true
  if [ "${TANDEM_ZIGBUILD:-0}" = 1 ]; then
    cargo zigbuild --release -p tandemd --bin tandemd --target "$t"
  else
    # rusqlite (bundled) and zstd compile C: point cc at the musl wrapper (apt: musl-tools).
    cc_var="CC_$(echo "$t" | tr '-' '_')"
    export "$cc_var=${MUSL_CC:-musl-gcc}"
    cargo build --release -p tandemd --bin tandemd --target "$t"
  fi
  out="target/dist/tandemd-$t"
  cp "target/$t/release/tandemd" "$out"
  # The workspace keeps line tables in release builds; the uploaded binary does not need them.
  if [ "$(uname -s)" = Linux ]; then
    "${STRIP:-strip}" "$out" 2>/dev/null || llvm-strip "$out" 2>/dev/null || echo "warning: could not strip $out" >&2
  else
    "$rust_objcopy" --strip-all "$out" 2>/dev/null || llvm-strip "$out" 2>/dev/null || echo "warning: could not strip $out" >&2
  fi
  file "$out" 2>/dev/null | grep -q "statically linked\|static-pie" || { echo "warning: $out is not static" >&2; }
  # A cross build (the Mac) cannot run it; install.sh checks `--version` on the target host.
  if [ "$(uname -s)" = Linux ] && [ "$(uname -m)" = "${t%%-*}" ]; then
    "$out" --version | grep -qx "tandemd $version" || { echo "error: $out --version is not 'tandemd $version'" >&2; exit 1; }
  fi
  target/release/tandem-sign sign "$key" "$out" "$version" "$t"
done
ls -l target/dist
