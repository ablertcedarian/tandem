#!/usr/bin/env bash
# Nightly drift job (SPEC §5 "Version policy"). Against the latest Claude Code and Codex
# releases it:
#   1. installs both into a scratch directory (never touching ~/.local/bin, ~/.claude, ~/.codex),
#   2. diffs `codex app-server generate-json-schema --experimental` against the newest committed
#      bundle in crates/codex-proto/schema/ and checks the 0.171 floor,
#   3. diffs the top-level entry names of fresh scratch homes created by the latest releases
#      (and of this machine's own homes, when present) against the shadow-home classification
#      in scripts/drift/home-entries-*.txt (names only, contents never read),
#   4. with --record, re-records the replay fixtures through the drivers (needs signed-in
#      accounts; rewrites fixtures/ in this checkout) and re-runs the offline replay tests,
#   5. writes a Markdown report and, with --open-issue, opens or updates a GitHub issue.
#
# Exit status: 0 no drift, 1 drift found, 2 the job itself failed.
# CI wiring comes later; locally: scripts/nightly-drift.sh [--record] [--open-issue] [--work DIR]
set -Eeuo pipefail

usage() {
  sed -n '2,15p' "$0" | sed 's/^# \{0,1\}//'
  exit 2
}

REPO="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
RECORD=0
OPEN_ISSUE=0
WORK=""
while [ $# -gt 0 ]; do
  case "$1" in
    --record) RECORD=1 ;;
    --open-issue) OPEN_ISSUE=1 ;;
    --work) WORK="$2"; shift ;;
    -h|--help) usage ;;
    *) echo "unknown argument: $1" >&2; usage ;;
  esac
  shift
done
WORK="${WORK:-$(mktemp -d "${TMPDIR:-/tmp}/tandem-drift.XXXXXX")}"
mkdir -p "$WORK"
REPORT="$WORK/drift-report.md"
: > "$REPORT"
DRIFT=0
CODEX_FLOOR="0.171.0"

trap 'echo "drift job failed at line $LINENO" >&2; exit 2' ERR

note() { printf '%s\n' "$*" >> "$REPORT"; }
drift() { DRIFT=1; note "- **drift**: $*"; }
log() { printf '[drift] %s\n' "$*" >&2; }

# Python without the current directory on sys.path (downloaded files are untrusted data).
py() { python3 -I "$@"; }

version_ge() { # version_ge A B: A >= B
  [ "$(printf '%s\n%s\n' "$1" "$2" | sort -V | head -n1)" = "$2" ]
}

codex_target() {
  case "$(uname -s)-$(uname -m)" in
    Linux-x86_64) echo x86_64-unknown-linux-musl ;;
    Linux-aarch64|Linux-arm64) echo aarch64-unknown-linux-musl ;;
    Darwin-arm64) echo aarch64-apple-darwin ;;
    Darwin-x86_64) echo x86_64-apple-darwin ;;
    *) echo "unsupported platform $(uname -s)-$(uname -m)" >&2; return 1 ;;
  esac
}

note "# Nightly drift report ($(date -u +%Y-%m-%dT%H:%MZ))"
note ""

# --- Codex -----------------------------------------------------------------------------------
install_codex() {
  local target url dir pkg
  target="$(codex_target)"
  url="https://github.com/openai/codex/releases/latest/download/codex-package-${target}.tar.gz"
  dir="$WORK/codex"
  rm -rf "$dir" && mkdir -p "$dir"
  log "downloading $url"
  curl -fsSL --retry 3 "$url" -o "$WORK/codex-package.tar.gz"
  tar -xzf "$WORK/codex-package.tar.gz" -C "$dir"
  pkg="$(find "$dir" -maxdepth 3 -name codex-package.json | head -n1)"
  [ -n "$pkg" ] || { echo "codex-package.json missing from the release" >&2; return 1; }
  CODEX_VERSION="$(py -c 'import json,sys; print(json.load(open(sys.argv[1]))["version"])' "$pkg")"
  CODEX_BIN="$(dirname "$pkg")/$(py -c 'import json,sys; print(json.load(open(sys.argv[1]))["entrypoint"])' "$pkg")"
  [ -x "$CODEX_BIN" ] || { echo "codex entrypoint missing: $CODEX_BIN" >&2; return 1; }
}

codex_schema() {
  local out bundle committed_dir committed
  out="$WORK/codex-schema"
  rm -rf "$out" && mkdir -p "$out"
  "$CODEX_BIN" app-server generate-json-schema --experimental --out "$out" >/dev/null
  bundle="$(find "$out" -name 'codex_app_server_protocol.schemas.json' | head -n1)"
  [ -n "$bundle" ] || { echo "generate-json-schema wrote no bundle" >&2; return 1; }
  committed_dir="$(ls -d "$REPO"/crates/codex-proto/schema/v* | sort -V | tail -n1)"
  committed="$committed_dir/codex_app_server_protocol.schemas.json"
  note "## Codex"
  note ""
  note "- latest release: \`$CODEX_VERSION\`; newest committed schema: \`$(basename "$committed_dir")\`"
  if ! version_ge "$CODEX_VERSION" "$CODEX_FLOOR"; then
    drift "latest Codex $CODEX_VERSION is below the supported floor $CODEX_FLOOR"
  fi
  # Structural diff of the definitions: added, removed, changed.
  py - "$committed" "$bundle" >> "$REPORT" <<'PY' || DRIFT=1
import json, sys
old, new = (json.load(open(p)) for p in sys.argv[1:3])
def defs(b):
    d = b.get("definitions") or b.get("$defs") or {}
    return {k: json.dumps(v, sort_keys=True) for k, v in d.items()}
o, n = defs(old), defs(new)
added = sorted(set(n) - set(o))
removed = sorted(set(o) - set(n))
changed = sorted(k for k in set(o) & set(n) if o[k] != n[k])
same = json.dumps(old, sort_keys=True) == json.dumps(new, sort_keys=True)
if same:
    print("- schema: identical to the committed bundle")
    sys.exit(0)
print(f"- **drift**: schema differs: {len(added)} added, {len(removed)} removed, {len(changed)} changed definitions")
for label, names in (("added", added), ("removed", removed), ("changed", changed)):
    if names:
        shown = ", ".join(f"`{x}`" for x in names[:40])
        more = f" (+{len(names) - 40} more)" if len(names) > 40 else ""
        print(f"  - {label}: {shown}{more}")
print("  - to adopt: copy the bundle to `crates/codex-proto/schema/v<maj>_<min>/`, run "
      "`cargo run -p codex-proto --bin codex-proto-gen -- <bundle> <version> src/gen/v<maj>_<min>.rs`, "
      "register the module in `codex-proto/src/lib.rs`, re-record fixtures")
sys.exit(1)
PY
  cp "$bundle" "$WORK/codex-latest.schemas.json"
  note ""
}

# --- Claude ----------------------------------------------------------------------------------
install_claude() {
  local dir="$WORK/claude"
  rm -rf "$dir" && mkdir -p "$dir"
  CLAUDE_VERSION="$(npm view @anthropic-ai/claude-code version)"
  log "installing claude-code $CLAUDE_VERSION"
  npm install --silent --no-fund --no-audit --prefix "$dir" "@anthropic-ai/claude-code@$CLAUDE_VERSION" >/dev/null
  CLAUDE_BIN_DIR="$dir/node_modules/.bin"
  [ -x "$CLAUDE_BIN_DIR/claude" ] || { echo "claude binary missing after install" >&2; return 1; }
  note "## Claude Code"
  note ""
  note "- latest release: \`$CLAUDE_VERSION\` (\`$("$CLAUDE_BIN_DIR/claude" --version 2>/dev/null | head -n1)\`)"
  note ""
}

# --- Shadow-home entry lists -----------------------------------------------------------------
home_entries() { # home_entries NAME DIR KNOWN_FILE
  local name="$1" dir="$2" known="$3"
  note "## $name home entries (\`$dir\`)"
  note ""
  if [ ! -d "$dir" ]; then
    note "- not present on this machine; skipped"
    note ""
    return 0
  fi
  py - "$dir" "$known" >> "$REPORT" <<'PY' || DRIFT=1
import os, re, sys
home, known_file = sys.argv[1:3]
known = {l.strip() for l in open(known_file) if l.strip() and not l.startswith("#")}
def fold(n):
    return re.sub(r"(-shm|-wal|\.lock)$", "", n)
unknown = sorted(n for n in os.listdir(home) if n not in known and fold(n) not in known)
if unknown:
    print("- **drift**: unclassified entries: " + ", ".join(f"`{n}`" for n in unknown))
    print("  - classify each as shared (linked) or private in the shadow-home layout, then add it to "
          f"`scripts/drift/{os.path.basename(known_file)}`")
    sys.exit(1)
print("- all entries classified")
PY
  note ""
}

# Fresh homes created by the just-installed latest releases, so drift in what a new release
# writes is caught even on a runner with no ~/.claude or ~/.codex. Only commands that need no
# sign-in run; their output is discarded (it may name an account).
fresh_homes() {
  mkdir -p "$WORK/home-claude" "$WORK/home-codex"
  local t=""
  command -v timeout >/dev/null && t="timeout 60"
  for args in "--version" "auth status --json" "mcp list"; do
    # shellcheck disable=SC2086
    env CLAUDE_CONFIG_DIR="$WORK/home-claude" $t "$CLAUDE_BIN_DIR/claude" $args \
      >/dev/null 2>&1 </dev/null || true
  done
  for args in "--version" "login status" "mcp list" "features list"; do
    # shellcheck disable=SC2086
    env CODEX_HOME="$WORK/home-codex" $t "$CODEX_BIN" $args >/dev/null 2>&1 </dev/null || true
  done
}

# --- Fixtures --------------------------------------------------------------------------------
record_fixtures() {
  note "## Fixtures (re-recorded)"
  note ""
  export CARGO_BUILD_JOBS="${CARGO_BUILD_JOBS:-3}"
  (cd "$REPO" && TANDEM_RECORD_CODEX=1 TANDEM_CODEX_BIN="$CODEX_BIN" \
    cargo test -q -p tandemd --test codex_fixtures -- --ignored record_live_sessions) \
    > "$WORK/record-codex.log" 2>&1 || drift "Codex recording failed (see record-codex.log)"
  (cd "$REPO" && PATH="$CLAUDE_BIN_DIR:$PATH" TANDEM_RECORD_CLAUDE=1 \
    cargo test -q -p tandemd --test claude_fixtures -- --ignored record_live_sessions) \
    > "$WORK/record-claude.log" 2>&1 || drift "Claude recording failed (see record-claude.log)"
  if [ -n "${TANDEM_ACP_EXAMPLES:-}" ]; then
    (cd "$REPO" && TANDEM_RECORD_ACP=1 \
      cargo test -q -p tandemd --test acp_fixtures -- --ignored record_live_sessions) \
      > "$WORK/record-acp.log" 2>&1 || drift "ACP recording failed (see record-acp.log)"
  fi
  # The offline replay compares the normalized adapter events with the committed goldens.
  (cd "$REPO" && cargo test -q -p tandemd --test codex_fixtures --test claude_fixtures \
    --test acp_fixtures replay_recorded_sessions) > "$WORK/replay.log" 2>&1 \
    || drift "replay of the new recordings no longer matches the goldens (see replay.log)"
  local changed
  changed="$(cd "$REPO" && git status --porcelain -- fixtures | wc -l | tr -d ' ')"
  if [ "$changed" != "0" ]; then
    note "- $changed fixture file(s) changed; review with \`git diff -- fixtures\`:"
    (cd "$REPO" && git diff --stat -- fixtures | tail -n 20 | sed 's/^/    /') >> "$REPORT"
  else
    note "- recordings unchanged"
  fi
  note ""
}

open_issue() {
  command -v gh >/dev/null || { log "gh not installed; not opening an issue"; return 0; }
  local title existing
  title="Nightly harness drift"
  existing="$(cd "$REPO" && gh issue list --state open --search "\"$title\" in:title" \
    --json number -q '.[0].number' 2>/dev/null || true)"
  if [ -n "$existing" ]; then
    (cd "$REPO" && gh issue comment "$existing" --body-file "$REPORT") >/dev/null
    log "commented on issue #$existing"
  else
    (cd "$REPO" && { gh issue create --title "$title" --body-file "$REPORT" --label drift 2>/dev/null \
      || gh issue create --title "$title" --body-file "$REPORT"; }) >/dev/null
    log "opened an issue"
  fi
}

install_codex
codex_schema
install_claude
fresh_homes
home_entries "Claude (fresh, latest release)" "$WORK/home-claude" "$REPO/scripts/drift/home-entries-claude.txt"
home_entries "Codex (fresh, latest release)" "$WORK/home-codex" "$REPO/scripts/drift/home-entries-codex.txt"
# A long-used home has entries a fresh one lacks (history, sessions, caches); check it too when
# this machine has one.
home_entries "Claude (this machine)" "${CLAUDE_CONFIG_DIR:-$HOME/.claude}" "$REPO/scripts/drift/home-entries-claude.txt"
home_entries "Codex (this machine)" "${CODEX_HOME:-$HOME/.codex}" "$REPO/scripts/drift/home-entries-codex.txt"
if [ "$RECORD" = 1 ]; then
  record_fixtures
fi

note "Work directory: \`$WORK\`"
cat "$REPORT"
if [ "$DRIFT" = 1 ]; then
  [ "$OPEN_ISSUE" = 1 ] && open_issue
  exit 1
fi
exit 0
