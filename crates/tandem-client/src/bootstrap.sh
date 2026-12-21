# tandem bootstrap probe (SPEC §9). Runs as `sh -s` on the remote, fed over ssh stdin; the app
# prepends TANDEM_HOME_OVERRIDE / WANT_VERSION / WANT_SHA assignments. Prints exactly one JSON
# line on stdout and changes nothing on the remote. POSIX sh only (dash, busybox, bash, zsh).
set -u
TH="${TANDEM_HOME_OVERRIDE:-${TANDEM_HOME:-$HOME/.tandem}}"
os=$(uname -s 2>/dev/null || echo unknown)
arch=$(uname -m 2>/dev/null || echo unknown)
libc=unknown
if [ "$os" = Linux ]; then
  l=$( (ldd --version 2>&1 || true) | head -n 2)
  case "$l" in
    *musl*) libc=musl ;;
    *GLIBC*|*glibc*|*"GNU libc"*) libc=glibc ;;
  esac
fi
sha_tool=none
if command -v sha256sum >/dev/null 2>&1; then sha_tool=sha256sum
elif command -v shasum >/dev/null 2>&1; then sha_tool=shasum
elif command -v openssl >/dev/null 2>&1; then sha_tool=openssl
fi
sha() {
  case $sha_tool in
    sha256sum) sha256sum < "$1" | cut -d' ' -f1 ;;
    shasum) shasum -a 256 < "$1" | cut -d' ' -f1 ;;
    openssl) openssl dgst -sha256 -r < "$1" | cut -d' ' -f1 ;;
    *) echo none ;;
  esac
}
js() { printf '%s' "$1" | sed 's/\\/\\\\/g; s/"/\\"/g' | tr -d '\000-\037'; }
versions=""
for f in "$TH"/bin/*/tandemd; do
  [ -x "$f" ] || continue
  v=${f%/tandemd}; v=${v##*/}
  case "$v" in *[!A-Za-z0-9.+-]*|.*) continue ;; esac
  versions="$versions${versions:+,}\"$v\""
done
running=false
[ -S "$TH/run/daemon.sock" ] && running=true
have=false
if [ -n "${WANT_VERSION:-}" ] && [ -x "$TH/bin/$WANT_VERSION/tandemd" ] && [ "$sha_tool" != none ]; then
  [ "$(sha "$TH/bin/$WANT_VERSION/tandemd")" = "${WANT_SHA:-}" ] && have=true
fi
minisign=false
command -v minisign >/dev/null 2>&1 && minisign=true
gzip=false
command -v gzip >/dev/null 2>&1 && gzip=true
# The installed phone web app's version (web.rs in the tandem-client crate writes it).
web=""
[ -f "$TH/web/.tandem-web-version" ] && web=$(sed -n 1p "$TH/web/.tandem-web-version" 2>/dev/null | tr -cd 'A-Za-z0-9.+-' | cut -c1-128)
printf '{"os":"%s","arch":"%s","libc":"%s","home":"%s","tandem_home":"%s","versions":[%s],"running":%s,"sha256_tool":"%s","have":%s,"minisign":%s,"gzip":%s,"web":"%s"}\n' \
  "$(js "$os")" "$(js "$arch")" "$libc" "$(js "$HOME")" "$(js "$TH")" "$versions" "$running" "$sha_tool" "$have" "$minisign" "$gzip" "$web"
