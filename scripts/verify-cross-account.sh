#!/usr/bin/env bash
# Live checks for SPEC §15 that need a second signed-in subscription (docs/ACCOUNTS.md).
#
#   scripts/verify-cross-account.sh [--claude <account id>] [--codex <account id>] [checks...]
#
# Account A is the default login (no env overrides); account B is a tandem account added and
# signed in with `tandem account add` + `tandem account login`. Its shadow home is
# $TANDEM_ACCOUNTS_ROOT/<harness>/<id> (default root: ~/.local/state/tandem on Linux,
# ~/Library/Application Support/tandem on macOS).
#
# Checks (all by default; name some to run only those):
#   claude-identity  A and B are different Claude logins (prints same/different, never emails)
#   claude-resume    a Claude session started on A continues on B with --resume; reports the
#                    re-read cost (cache creation vs cache read tokens, USD)
#   claude-plugins   PLUGIN=<name@marketplace>: install through B, check the shared plugins/
#                    link survived and A sees the plugin
#   keychain         macOS: B's credentials sit in "Claude Code-credentials-<sha256(path)[:8]>"
#   codex-identity   A and B are different Codex logins
#   codex-resume     a Codex thread started on A resumed on B: does the server reject the
#                    reasoning items with invalid_encrypted_content?
#   codex-files      B keeps auth.json as a 0600 file (file credential store), not the keyring
#   codex-sqlite     two Codex processes (A and B) run turns at once on one shared
#                    CODEX_SQLITE_HOME: no "database is locked"/corruption, both threads listed
#                    (gates CodexOptions::shared_sqlite)
#   codex-mcp-store  MCP_SERVER=<name of an OAuth MCP server in ~/.codex/config.toml>: `codex mcp
#                    login` through B writes its token to a 0600 file in B's home, not the keyring
#   claude-strict-plugins  with --strict-mcp-config and an empty --mcp-config, does Claude still
#                    start MCP servers from enabled plugins? (reports which; the gateway relies on
#                    "dropped")
#   no-harness-oauth Claude pointed at a loopback MCP endpoint that answers 403 (what the gateway
#                    sends for a bad token) never fetches OAuth metadata or registers a client
#
# Each turn is one tiny prompt. Output never includes tokens, keys or email addresses.
set -uo pipefail

claude_id=""
codex_id=""
checks=()
while [ $# -gt 0 ]; do
  case "$1" in
    --claude) claude_id="$2"; shift 2 ;;
    --codex) codex_id="$2"; shift 2 ;;
    -h|--help) sed -n '2,34p' "$0"; exit 0 ;;
    *) checks+=("$1"); shift ;;
  esac
done
if [ ${#checks[@]} -eq 0 ]; then
  checks=(claude-identity claude-resume claude-plugins keychain codex-identity codex-resume codex-files
    codex-sqlite codex-mcp-store claude-strict-plugins no-harness-oauth)
fi

if [ -n "${TANDEM_ACCOUNTS_ROOT:-}" ]; then
  root="$TANDEM_ACCOUNTS_ROOT"
elif [ "$(uname)" = Darwin ]; then
  root="$HOME/Library/Application Support/tandem"
else
  root="${XDG_STATE_HOME:-$HOME/.local/state}/tandem"
fi
claude_bin="${TANDEM_CLAUDE_BIN:-claude}"
codex_bin="${TANDEM_CODEX_BIN:-codex}"
claude_b="${claude_id:+$root/claude/$claude_id}"
codex_b="${codex_id:+$root/codex/$codex_id}"

work="$(mktemp -d "${TMPDIR:-/tmp}/tandem-xacct.XXXXXX")"
trap 'rm -rf "$work"' EXIT
pass=0 fail=0 skip=0
ok() { echo "PASS  $1: $2"; pass=$((pass + 1)); }
bad() { echo "FAIL  $1: $2"; fail=$((fail + 1)); }
skp() { echo "SKIP  $1: $2"; skip=$((skip + 1)); }

# Reads one JSON value from stdin: py 'expr over d'.
py() { python3 -c "import json,sys
try: d=json.load(sys.stdin)
except Exception: d={}
v=$1
print('' if v is None else v)"; }

# Clean environment for a child: the tandem allowlist, never inherited agent variables.
clean() { env -u CLAUDE_CONFIG_DIR -u CODEX_HOME -u ANTHROPIC_API_KEY -u CLAUDE_CODE_OAUTH_TOKEN \
  -u OPENAI_API_KEY -u CLAUDECODE -u CLAUDE_CODE_ENTRYPOINT "$@"; }
on_a_claude() { clean "$claude_bin" "$@"; }
on_b_claude() { clean CLAUDE_CONFIG_DIR="$claude_b" "$claude_bin" "$@"; }
on_a_codex() { clean "$codex_bin" "$@"; }
on_b_codex() { clean CODEX_HOME="$codex_b" "$codex_bin" "$@"; }

need_claude() {
  if [ -z "$claude_b" ] || [ ! -d "$claude_b" ]; then
    skp "$1" "pass --claude <account id> of a signed-in Claude account"; return 1
  fi
}
need_codex() {
  if [ -z "$codex_b" ] || [ ! -d "$codex_b" ]; then
    skp "$1" "pass --codex <account id> of a signed-in Codex account"; return 1
  fi
}

# Identity fingerprint: a hash of the login identity, so it can be compared without showing it.
fingerprint() { python3 -c "import hashlib,json,sys
d=json.load(sys.stdin)
key='|'.join(str(d.get(k) or '') for k in ('email','orgId','orgName'))
print(hashlib.sha256(key.encode()).hexdigest()[:12] if d.get('loggedIn') else '')"; }

check_claude_identity() {
  need_claude claude-identity || return
  local a b
  a="$(on_a_claude auth status --json 2>/dev/null | fingerprint 2>/dev/null)"
  b="$(on_b_claude auth status --json 2>/dev/null | fingerprint 2>/dev/null)"
  if [ -z "$a" ] || [ -z "$b" ]; then bad claude-identity "A or B is not signed in"
  elif [ "$a" = "$b" ]; then bad claude-identity "A and B are the same login"
  else ok claude-identity "different logins"; fi
}

usage_line() { py "'cost=%s usd input=%s cache_create=%s cache_read=%s' % (d.get('total_cost_usd'), d.get('usage',{}).get('input_tokens'), d.get('usage',{}).get('cache_creation_input_tokens'), d.get('usage',{}).get('cache_read_input_tokens'))"; }

check_claude_resume() {
  need_claude claude-resume || return
  mkdir -p "$work/claude" && cd "$work/claude" || return
  local first second sid err
  first="$(on_a_claude -p "Remember the word pelican. Reply with just: ok" --output-format json \
    --max-turns 1 2>"$work/claude-a.err")"
  sid="$(printf '%s' "$first" | py "d.get('session_id')")"
  if [ -z "$sid" ]; then bad claude-resume "turn on A failed: $(tail -n1 "$work/claude-a.err")"; cd - >/dev/null; return; fi
  echo "      A first turn:  $(printf '%s' "$first" | usage_line)"
  second="$(on_b_claude -p "What word did I ask you to remember? One word." --resume "$sid" \
    --output-format json --max-turns 1 2>"$work/claude-b.err")"
  err="$(printf '%s' "$second" | py "d.get('is_error')")"
  if [ -z "$second" ] || [ "$err" = True ]; then
    bad claude-resume "resume on B failed: $(tail -n1 "$work/claude-b.err" | cut -c1-200)"
  else
    echo "      B resumed turn: $(printf '%s' "$second" | usage_line)"
    if printf '%s' "$second" | py "d.get('result','')" | grep -qi pelican; then
      ok claude-resume "B continued A's session (cache_create above = re-read cost)"
    else
      bad claude-resume "B answered without A's context"
    fi
  fi
  cd - >/dev/null || true
}

check_claude_plugins() {
  need_claude claude-plugins || return
  if [ -z "${PLUGIN:-}" ]; then skp claude-plugins "set PLUGIN=<name@marketplace> to install one"; return; fi
  if ! on_b_claude plugin install "$PLUGIN" >"$work/plugin.out" 2>&1; then
    bad claude-plugins "install through B failed: $(tail -n1 "$work/plugin.out" | cut -c1-200)"; return
  fi
  local shared
  shared="$(readlink "$claude_b/plugins")"
  if [ ! -L "$claude_b/plugins" ]; then bad claude-plugins "B's plugins/ is no longer a link"
  elif on_a_claude plugin list 2>/dev/null | grep -q "${PLUGIN%@*}"; then
    ok claude-plugins "installed into $shared, visible on A"
  else bad claude-plugins "A does not list ${PLUGIN%@*}"; fi
}

check_keychain() {
  if [ "$(uname)" != Darwin ]; then skp keychain "macOS only"; return; fi
  need_claude keychain || return
  local h
  h="$(printf '%s' "$claude_b" | shasum -a 256 | cut -c1-8)"
  if security find-generic-password -s "Claude Code-credentials-$h" >/dev/null 2>&1; then
    ok keychain "found \"Claude Code-credentials-$h\" for $claude_b"
  else
    bad keychain "no \"Claude Code-credentials-$h\"; the path may have been canonicalized"
  fi
}

codex_fingerprint() { python3 -c "import hashlib,json,sys
for line in sys.stdin:
    try: m=json.loads(line)
    except Exception: continue
    if m.get('id')==2:
        a=(m.get('result') or {}).get('account')
        if not a: print(''); break
        key='%s|%s' % (a.get('type'), a.get('email') or '')
        print(hashlib.sha256(key.encode()).hexdigest()[:12]); break"; }

# timeout(1) is not on stock macOS.
tmo() { if command -v timeout >/dev/null; then timeout "$@"; else perl -e 'alarm shift; exec @ARGV' "$@"; fi; }

# codex_account [home]: identity fingerprint from `codex app-server` account/read.
codex_account() {
  local home=()
  [ -n "${1:-}" ] && home=(CODEX_HOME="$1")
  { printf '%s\n' '{"jsonrpc":"2.0","id":1,"method":"initialize","params":{"clientInfo":{"name":"tandem","version":"0"},"capabilities":{"experimentalApi":true}}}' \
      '{"jsonrpc":"2.0","method":"initialized"}' \
      '{"jsonrpc":"2.0","id":2,"method":"account/read","params":{}}'; sleep 5; } \
    | tmo 30 env -u CODEX_HOME -u OPENAI_API_KEY ${home[@]+"${home[@]}"} "$codex_bin" app-server 2>/dev/null \
    | codex_fingerprint
}

check_codex_identity() {
  need_codex codex-identity || return
  local a b
  a="$(codex_account)"
  b="$(codex_account "$codex_b")"
  if [ -z "$a" ] || [ -z "$b" ]; then bad codex-identity "A or B is not signed in"
  elif [ "$a" = "$b" ]; then bad codex-identity "A and B are the same login"
  else ok codex-identity "different logins"; fi
}

check_codex_resume() {
  need_codex codex-resume || return
  mkdir -p "$work/codex" && cd "$work/codex" || return
  local tid
  on_a_codex exec --json --skip-git-repo-check "Remember the word pelican. Reply with just: ok" \
    >"$work/codex-a.jsonl" 2>"$work/codex-a.err"
  tid="$(python3 -c "import json,sys
for l in open(sys.argv[1]):
    try: m=json.loads(l)
    except Exception: continue
    if m.get('type')=='thread.started': print(m.get('thread_id')); break" "$work/codex-a.jsonl")"
  if [ -z "$tid" ]; then bad codex-resume "turn on A failed: $(tail -n1 "$work/codex-a.err" | cut -c1-200)"; cd - >/dev/null; return; fi
  on_b_codex exec resume --json --skip-git-repo-check "$tid" "What word did I ask you to remember? One word." \
    >"$work/codex-b.jsonl" 2>"$work/codex-b.err"
  if grep -q invalid_encrypted_content "$work/codex-b.jsonl" "$work/codex-b.err"; then
    bad codex-resume "B rejected A's reasoning items (invalid_encrypted_content): use the portable handoff"
  elif grep -qi pelican "$work/codex-b.jsonl"; then
    ok codex-resume "B resumed A's thread with its context"
  else
    bad codex-resume "B did not continue: $(tail -n1 "$work/codex-b.err" | cut -c1-200)"
  fi
  cd - >/dev/null || true
}

check_codex_files() {
  need_codex codex-files || return
  local f="$codex_b/auth.json" mode
  if [ ! -f "$f" ]; then bad codex-files "no auth.json in B's home (keyring in use?)"; return; fi
  mode="$(stat -c %a "$f" 2>/dev/null || stat -f %Lp "$f")"
  if [ "$mode" = 600 ] && grep -q 'cli_auth_credentials_store = "file"' "$codex_b/config.toml"; then
    ok codex-files "auth.json is a 0600 file; config forces the file stores"
  else bad codex-files "auth.json mode $mode or config.toml lacks the forced stores"; fi
}

check_codex_sqlite() {
  need_codex codex-sqlite || return
  mkdir -p "$work/sqlite" "$work/codex-sql" && cd "$work/codex-sql" || return
  local i
  for i in 1 2 3; do
    clean CODEX_SQLITE_HOME="$work/sqlite" "$codex_bin" exec --json --skip-git-repo-check \
      "Reply with just: a$i" >"$work/sql-a$i.jsonl" 2>"$work/sql-a$i.err" &
    clean CODEX_HOME="$codex_b" CODEX_SQLITE_HOME="$work/sqlite" "$codex_bin" exec --json \
      --skip-git-repo-check "Reply with just: b$i" >"$work/sql-b$i.jsonl" 2>"$work/sql-b$i.err" &
  done
  wait
  cd - >/dev/null || true
  if grep -qiE "database is locked|malformed|SQLITE_BUSY|disk image" "$work"/sql-*.err "$work"/sql-*.jsonl; then
    bad codex-sqlite "concurrent writers hit a SQLite error: keep shared_sqlite off"; return
  fi
  local started
  started="$(cat "$work"/sql-*.jsonl | grep -c '"thread.started"')"
  if [ "$started" -eq 6 ]; then
    ok codex-sqlite "6 concurrent turns from two homes on one SQLite home, no errors"
  else
    bad codex-sqlite "only $started of 6 turns started: $(tail -qn1 "$work"/sql-*.err | head -n1 | cut -c1-200)"
  fi
}

check_codex_mcp_store() {
  need_codex codex-mcp-store || return
  if [ -z "${MCP_SERVER:-}" ]; then skp codex-mcp-store "set MCP_SERVER=<OAuth MCP server name>"; return; fi
  if ! grep -q 'mcp_oauth_credentials_store = "file"' "$codex_b/config.toml"; then
    bad codex-mcp-store "B's config.toml does not force the file store"; return
  fi
  touch "$work/mcp-stamp"
  echo "      complete the browser sign-in for $MCP_SERVER (account B)..."
  if ! on_b_codex mcp login "$MCP_SERVER" >"$work/mcp-login.out" 2>&1; then
    bad codex-mcp-store "codex mcp login failed: $(tail -n1 "$work/mcp-login.out" | cut -c1-200)"; return
  fi
  local f mode
  f="$(find "$codex_b" -maxdepth 1 -type f -newer "$work/mcp-stamp" ! -name config.toml ! -name '*.sqlite*' | head -n1)"
  if [ -z "$f" ]; then bad codex-mcp-store "no new credentials file in B's home (keyring used?)"; return; fi
  mode="$(stat -c %a "$f" 2>/dev/null || stat -f %Lp "$f")"
  if [ "$mode" = 600 ]; then ok codex-mcp-store "token stored in $(basename "$f") (0600) in B's home"
  else bad codex-mcp-store "$(basename "$f") has mode $mode"; fi
}

# The MCP servers a Claude session reports in its stream-json init message.
claude_init_servers() { python3 -c "import json,sys
for l in sys.stdin:
    try: m=json.loads(l)
    except Exception: continue
    if m.get('type')=='system' and m.get('subtype')=='init':
        print(' '.join('%s:%s' % (s.get('name'), s.get('status')) for s in m.get('mcp_servers', []))); break"; }

check_claude_strict_plugins() {
  mkdir -p "$work/strict" && cd "$work/strict" || return
  local all strict
  all="$(on_a_claude -p "Reply with just: ok" --output-format stream-json --verbose --max-turns 1 2>/dev/null | claude_init_servers)"
  strict="$(on_a_claude -p "Reply with just: ok" --output-format stream-json --verbose --max-turns 1 \
    --strict-mcp-config --mcp-config '{"mcpServers":{}}' 2>/dev/null | claude_init_servers)"
  cd - >/dev/null || true
  echo "      without strict: ${all:-none}"
  echo "      with strict:    ${strict:-none}"
  if [ -z "$all" ]; then skp claude-strict-plugins "no MCP servers (enable a plugin with one) to compare"
  elif [ -z "$strict" ]; then ok claude-strict-plugins "--strict-mcp-config dropped every server, plugins included"
  else bad claude-strict-plugins "plugin servers survive --strict-mcp-config: the gateway must not re-add them"; fi
}

check_no_harness_oauth() {
  local port_file="$work/oauth-port" log="$work/oauth.log"
  python3 -c "import http.server,sys
class H(http.server.BaseHTTPRequestHandler):
    def log_message(self, *a): pass
    def _any(self):
        open(sys.argv[2],'a').write(self.command+' '+self.path+'\\n')
        self.send_response(403); self.send_header('Content-Length','0'); self.end_headers()
    do_GET = do_POST = do_DELETE = _any
s=http.server.HTTPServer(('127.0.0.1',0),H)
open(sys.argv[1],'w').write(str(s.server_port)); s.serve_forever()" "$port_file" "$log" &
  local srv=$!
  for _ in 1 2 3 4 5 6 7 8 9 10; do [ -s "$port_file" ] && break; sleep 0.2; done
  local cfg
  cfg="{\"mcpServers\":{\"gw\":{\"type\":\"http\",\"url\":\"http://127.0.0.1:$(cat "$port_file")/mcp/gw\",\"headers\":{\"Authorization\":\"Bearer bad\"}}}}"
  mkdir -p "$work/oauth" && cd "$work/oauth" || return
  on_a_claude -p "Reply with just: ok" --output-format json --max-turns 1 --strict-mcp-config \
    --mcp-config "$cfg" >/dev/null 2>&1
  cd - >/dev/null || true
  kill "$srv" 2>/dev/null
  if [ ! -s "$log" ]; then skp no-harness-oauth "Claude never contacted the endpoint"; return; fi
  if grep -qE "well-known/oauth|/register|/authorize|/token" "$log"; then
    bad no-harness-oauth "Claude started OAuth against a 403: $(grep -E 'well-known|register|authorize|token' "$log" | head -n1)"
  else ok no-harness-oauth "$(wc -l <"$log" | tr -d ' ') requests, none for OAuth metadata or registration"; fi
}

for c in "${checks[@]}"; do
  case "$c" in
    claude-identity) check_claude_identity ;;
    claude-resume) check_claude_resume ;;
    claude-plugins) check_claude_plugins ;;
    keychain) check_keychain ;;
    codex-identity) check_codex_identity ;;
    codex-resume) check_codex_resume ;;
    codex-files) check_codex_files ;;
    codex-sqlite) check_codex_sqlite ;;
    codex-mcp-store) check_codex_mcp_store ;;
    claude-strict-plugins) check_claude_strict_plugins ;;
    no-harness-oauth) check_no_harness_oauth ;;
    *) echo "unknown check $c" >&2; exit 2 ;;
  esac
done
echo "passed $pass, failed $fail, skipped $skip"
[ "$fail" -eq 0 ]
