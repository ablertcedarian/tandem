#!/bin/sh
# One entry point for building tandem from source on an Apple Silicon Mac, without anyone
# else's keys: checks (and installs, unless --no-install-deps) the prerequisites, then builds
#   1. the static musl tandemd for Linux hosts (x86_64 + aarch64), signed with your dev key
#   2. the desktop sidecars (askpass, the Mac's own tandemd) and the phone web app
#   3. tandem.app (unsigned / linker ad-hoc signed; trusts only daemons signed by your dev key)
#
#   sh scripts/setup-dev.sh [options]
#
#   --no-install-deps  only check prerequisites; fail listing what is missing
#   --skip-daemons     do not rebuild the musl daemons (reuse target/dist)
#   --skip-sidecars    do not run build-sidecars.sh (nor the web app it builds)
#   --skip-web         build-sidecars.sh without the phone web app (TANDEM_SKIP_WEB=1)
#   --skip-app         stop before `pnpm tauri build`
#   --dry-run          check prerequisites, then print the build commands instead of running them
#
# Re-runnable: installed tools are detected and skipped; builds are incremental.
# Daemon signing key: your own ~/.config/tandem/tandemd-dev.key, generated on the first build
# (apps/desktop/scripts/dev-key.sh). See docs/DEVELOPMENT.md and docs/DESKTOP-RELEASE.md,
# "Which daemon key a build trusts".
set -eu
install_deps=1 skip_daemons=0 skip_sidecars=0 skip_web=0 skip_app=0 dry=0
for a in "$@"; do
  case $a in
    --no-install-deps) install_deps=0 ;;
    --skip-daemons) skip_daemons=1 ;;
    --skip-sidecars) skip_sidecars=1 ;;
    --skip-web) skip_web=1 ;;
    --skip-app) skip_app=1 ;;
    --dry-run) dry=1 ;;
    -h | --help) sed -n '2,22p' "$0" | sed 's/^# \{0,1\}//'; exit 0 ;;
    *) echo "unknown option $a (see --help)" >&2; exit 2 ;;
  esac
done
root=$(cd "$(dirname "$0")/.." && pwd)
cd "$root"

say() { printf '\033[1m==> %s\033[0m\n' "$*"; }
ok() { printf '    ok: %s\n' "$*"; }
missing=""
# lack <what> <how>: with installs on, announce one (the caller's branch does it) and succeed;
# with --no-install-deps, record it as missing and fail.
lack() {
  if [ "$install_deps" = 1 ]; then
    printf '    installing %s\n' "$1"
    return 0
  fi
  printf '    MISSING: %s (%s)\n' "$1" "$2"
  missing="$missing\n  - $1: $2"
  return 1
}
run() {
  if [ "$dry" = 1 ]; then printf '    would run: %s\n' "$*"; else "$@"; fi
}

[ "$(uname -s)" = Darwin ] || { echo "setup-dev.sh is for macOS; on Linux see docs/DEVELOPMENT.md" >&2; exit 1; }
[ "$(uname -m)" = arm64 ] || echo "warning: this script is tested on Apple Silicon; Intel Macs may need changes" >&2

say "Xcode command line tools"
if xcode-select -p >/dev/null 2>&1 && xcrun --version >/dev/null 2>&1; then
  ok "$(xcode-select -p)"
else
  if lack "Xcode command line tools" "xcode-select --install"; then
    xcode-select --install || true
    echo "Finish the installer dialog, then run this script again." >&2
    exit 1
  fi
fi

say "Homebrew (used for zig and node when they are missing)"
brew_bin=""
for b in /opt/homebrew/bin/brew /usr/local/bin/brew; do [ -x "$b" ] && { brew_bin=$b; break; }; done
command -v brew >/dev/null 2>&1 && brew_bin=$(command -v brew)
if [ -n "$brew_bin" ]; then ok "$brew_bin"; else echo "    not found (fine if zig and node 24 are already installed; https://brew.sh)"; fi

say "Rust (rustup, rust-toolchain.toml's stable toolchain and targets)"
export PATH="$HOME/.cargo/bin:$PATH"
if command -v rustup >/dev/null 2>&1; then
  ok "$(rustup --version 2>/dev/null | head -n 1)"
elif lack "rustup" "https://rustup.rs: curl --proto '=https' --tlsv1.2 -sSf https://sh.rustup.rs | sh"; then
  curl --proto '=https' --tlsv1.2 -sSf https://sh.rustup.rs | sh -s -- -y --no-modify-path --default-toolchain none
fi
if command -v rustup >/dev/null 2>&1; then
  # Inside the repo rustup installs the toolchain, components and targets rust-toolchain.toml
  # lists; the explicit adds cover older rustups and llvm-tools (cross strip in build-tandemd-musl.sh).
  if [ "$install_deps" = 1 ]; then
    rustup toolchain install >/dev/null 2>&1 || true
    rustup target add x86_64-unknown-linux-musl aarch64-unknown-linux-musl wasm32-unknown-unknown >/dev/null
    rustup component add llvm-tools >/dev/null
  fi
  have_targets=$(rustup target list --installed 2>/dev/null || true)
  for t in x86_64-unknown-linux-musl aarch64-unknown-linux-musl wasm32-unknown-unknown; do
    if echo "$have_targets" | grep -qx "$t"; then ok "target $t"; else
      printf '    MISSING: rust target %s\n' "$t"
      missing="$missing\n  - rust target $t: rustup target add $t"
    fi
  done
  ok "$(rustc --version)"
fi

say "cargo-zigbuild + zig (musl cross builds)"
if command -v cargo-zigbuild >/dev/null 2>&1; then
  ok "$(cargo-zigbuild --version 2>/dev/null | head -n 1)"
elif lack "cargo-zigbuild" "cargo install cargo-zigbuild --locked"; then
  cargo install cargo-zigbuild --locked
fi
if command -v zig >/dev/null 2>&1 || python3 -c 'import ziglang' >/dev/null 2>&1; then
  ok "zig $(zig version 2>/dev/null || echo '(python ziglang)')"
elif lack "zig" "brew install zig (or: pip3 install --user ziglang)"; then
  if [ -n "$brew_bin" ]; then "$brew_bin" install zig; else python3 -m pip install --user ziglang; fi
fi

say "wasm-bindgen CLI (version pinned by Cargo.lock)"
wb_want=$(awk '/^name = "wasm-bindgen"$/ { getline; gsub(/version = |"/, ""); print; exit }' Cargo.lock)
wb_have=$(wasm-bindgen --version 2>/dev/null | awk '{ print $2 }' || true)
if [ "$wb_have" = "$wb_want" ]; then
  ok "wasm-bindgen $wb_have"
elif lack "wasm-bindgen-cli $wb_want (have: ${wb_have:-none})" "cargo install wasm-bindgen-cli --version $wb_want --locked --force"; then
  cargo install wasm-bindgen-cli --version "$wb_want" --locked --force
fi

say "Node 24 + pnpm (corepack)"
for d in /opt/homebrew/opt/node@24/bin /usr/local/opt/node@24/bin; do
  [ -d "$d" ] && case ":$PATH:" in *":$d:"*) ;; *) PATH="$d:$PATH" ;; esac
done
export PATH
node_major=$(node --version 2>/dev/null | sed 's/^v\([0-9]*\).*/\1/' || true)
if [ "${node_major:-0}" = 24 ]; then
  ok "node $(node --version) ($(command -v node))"
elif lack "node 24 (have: ${node_major:-none})" "brew install node@24, then put $(brew --prefix 2>/dev/null || echo /opt/homebrew)/opt/node@24/bin on PATH"; then
  [ -n "$brew_bin" ] || { echo "error: install node 24 yourself (https://nodejs.org or nvm) and rerun" >&2; exit 1; }
  "$brew_bin" install node@24
  PATH="$("$brew_bin" --prefix)/opt/node@24/bin:$PATH"
  export PATH
  echo "    note: add $("$brew_bin" --prefix)/opt/node@24/bin to PATH in your shell profile"
fi
pnpm_want=$(sed -n 's/.*"packageManager": "pnpm@\([^"]*\)".*/\1/p' apps/ui/package.json)
pnpm_have=$(cd apps/ui && COREPACK_ENABLE_DOWNLOAD_PROMPT=0 pnpm --version 2>/dev/null || true)
if [ "$pnpm_have" = "$pnpm_want" ]; then
  ok "pnpm $pnpm_have"
elif lack "pnpm $pnpm_want via corepack (have: ${pnpm_have:-none})" "corepack enable && corepack prepare pnpm@$pnpm_want --activate"; then
  corepack enable
  COREPACK_ENABLE_DOWNLOAD_PROMPT=0 corepack prepare "pnpm@$pnpm_want" --activate
fi

say "JavaScript dependencies"
for app in apps/ui apps/desktop; do
  if [ "$install_deps" = 1 ]; then
    (cd "$app" && COREPACK_ENABLE_DOWNLOAD_PROMPT=0 pnpm install --frozen-lockfile)
    ok "$app"
  elif [ -d "$app/node_modules" ]; then
    ok "$app/node_modules"
  else
    lack "$app/node_modules" "(cd $app && pnpm install --frozen-lockfile)" || true
  fi
done

if [ -n "$missing" ]; then
  printf '\nMissing prerequisites:%b\nInstall them (or rerun without --no-install-deps).\n' "$missing" >&2
  exit 1
fi

# --- builds ---------------------------------------------------------------------------------
# A local release build pins your dev key; build.rs requires saying so explicitly.
export TANDEM_ALLOW_DEV_KEY=1
if [ -n "${TANDEM_MINISIGN_PUBKEY:-}" ]; then
  echo "note: TANDEM_MINISIGN_PUBKEY is set; this build pins it instead of your dev key" >&2
fi

say "1/3 musl daemons (x86_64, aarch64) -> target/dist"
if [ "$skip_daemons" = 1 ]; then
  echo "    skipped (--skip-daemons)"
else
  TANDEM_ZIGBUILD=1
  export TANDEM_ZIGBUILD
  run sh apps/desktop/scripts/build-tandemd-musl.sh x86_64-unknown-linux-musl aarch64-unknown-linux-musl
fi

say "2/3 sidecars, signed daemons and the phone web app -> apps/desktop/src-tauri/{binaries,resources}"
if [ "$skip_sidecars" = 1 ]; then
  echo "    skipped (--skip-sidecars)"
else
  if [ "$skip_web" = 1 ]; then TANDEM_SKIP_WEB=1; export TANDEM_SKIP_WEB; fi
  run sh apps/desktop/scripts/build-sidecars.sh --release
fi

app="$root/target/release/bundle/macos/tandem.app"
say "3/3 tandem.app"
if [ "$skip_app" = 1 ]; then
  echo "    skipped (--skip-app)"
  exit 0
fi
# No updater artifacts: they need the Tauri updater secret key, which only release builds have.
# beforeBuildCommand (pnpm --dir ../ui build) builds the desktop frontend.
(cd apps/desktop && run pnpm tauri build --bundles app --config '{"bundle":{"createUpdaterArtifacts":false}}')
[ "$dry" = 1 ] && exit 0
cat <<EOF

Built $app
It trusts only tandemd binaries signed by your dev key ($HOME/.config/tandem/tandemd-dev.key).
Install it:
  ditto "$app" /Applications/tandem.app && open -a /Applications/tandem.app
The app is not notarized: if macOS refuses to open it, right-click it in Finder and choose Open.
Rebuild after pulling: rerun this script (--no-install-deps only checks the tools).
The app uploads its daemon to Linux hosts when you connect; to push one by hand:
  sh scripts/deploy-daemon.sh HOST
To keep it running across host reboots: sh scripts/install-daemon-service.sh HOST
EOF
