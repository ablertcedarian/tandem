#!/bin/sh
# Builds the phone web app the desktop app installs on remote daemons (crates/tandem-client
# src/web.rs; served by crates/tandemd/src/direct/web.rs):
#   src-tauri/resources/web/tandem-web.tar       apps/ui browser build with the WASM transport,
#                                                text and wasm files with precompressed .gz twins
#   src-tauri/resources/web/tandem-web.version   content hash of what is in the tar
#
#   sh apps/desktop/scripts/build-web.sh
#
# Never fails the desktop build: when the web build cannot run (no wasm-bindgen, no node
# modules), it says so and leaves resources/web without a tar (or with the last good one), and
# the app then installs no web app (it logs that on connect). TANDEM_SKIP_WEB=1 skips it.
set -u
here=$(cd "$(dirname "$0")/.." && pwd)
root=$(cd "$here/../.." && pwd)
ui="$root/apps/ui"
res="$here/src-tauri/resources/web"
mkdir -p "$res"
if [ "${TANDEM_SKIP_WEB:-}" = 1 ]; then
  echo "build-web: skipped (TANDEM_SKIP_WEB=1)"
  exit 0
fi
warn() {
  echo "build-web: $* - the app will not install the phone web app" >&2
  [ -f "$res/tandem-web.tar" ] && echo "build-web: keeping the previous $res/tandem-web.tar" >&2
  exit 0
}
vite="$ui/node_modules/.bin/vite"
[ -x "$vite" ] || warn "no $vite (install apps/ui's node modules)"
stage=$(mktemp -d)
trap 'rm -rf "$stage"' EXIT
# build-wasm writes apps/ui/public/wasm; put it back as it was so the desktop's own frontend
# build does not carry the transport it never uses.
had_wasm=no
[ -d "$ui/public/wasm" ] && had_wasm=yes
trap 'rm -rf "$stage"; [ "$had_wasm" = yes ] || rm -rf "$ui/public/wasm"' EXIT
(cd "$ui" && node scripts/build-wasm.mjs) || warn "the WASM transport did not build"
(cd "$ui" && "$vite" build --outDir "$stage/dist" --emptyOutDir) || warn "vite build failed"
dist="$stage/dist"
[ -f "$dist/index.html" ] || warn "no index.html in the build"
[ -f "$dist/wasm/tandem_client_wasm_bg.wasm" ] || warn "no WASM transport in the build"
# Source maps stay out: they double the upload and the phone does not need them.
find "$dist" -type f -name '*.map' -exec rm -f {} +
# Same set as apps/ui/scripts/install-web.sh. -n: no name or time in the header, so the same
# input gives the same bytes and the same version.
find "$dist" -type f \( -name '*.js' -o -name '*.css' -o -name '*.wasm' -o -name '*.html' -o -name '*.json' -o -name '*.svg' -o -name '*.webmanifest' \) -size +1k -exec gzip -9 -k -n {} +
if command -v sha256sum >/dev/null 2>&1; then sum() { sha256sum; }; else sum() { shasum -a 256; }; fi
version=$(cd "$dist" && find . -type f | LC_ALL=C sort | while IFS= read -r f; do
  printf '%s %s\n' "$(sum < "$f" | cut -d' ' -f1)" "$f"
done | sum | cut -c1-64)
# Owned by root in the archive: the builder's user name does not ship (GNU and BSD tar differ).
if tar --version 2>/dev/null | grep -q GNU; then own="--owner=root:0 --group=root:0"; else own="--uid 0 --gid 0 --uname root --gname root"; fi
# ustar: no pax/xattr headers (GNU tar on the remote would warn about macOS ones).
# shellcheck disable=SC2086
COPYFILE_DISABLE=1 tar --format ustar $own -cf "$stage/tandem-web.tar" -C "$dist" . || warn "tar failed"
mv -f "$stage/tandem-web.tar" "$res/tandem-web.tar"
printf '%s\n' "$version" > "$res/tandem-web.version"
echo "build-web: $res/tandem-web.tar ($(wc -c < "$res/tandem-web.tar" | tr -d ' ') bytes, version $version)"
