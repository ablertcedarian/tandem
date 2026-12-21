#!/bin/sh
# Installs the phone web app (this package's `vite build` output, with the WASM transport) into
# a daemon's home, which serves it while direct connections are on (`network.web.*`,
# crates/tandemd/src/direct/web.rs). Text and wasm files get precompressed `.gz` twins.
#
#   sh apps/ui/scripts/install-web.sh <ssh host>     # into <host>:~/.tandem/web
#   sh apps/ui/scripts/install-web.sh --local         # into ${TANDEM_HOME:-~/.tandem}/web
set -eu
here=$(cd "$(dirname "$0")/.." && pwd)
dist="$here/dist"
[ -f "$dist/index.html" ] || { echo "install-web: build first (vite build in apps/ui)" >&2; exit 1; }
[ -f "$dist/wasm/tandem_client_wasm_bg.wasm" ] || { echo "install-web: no WASM transport in dist (node scripts/build-wasm.mjs, then vite build)" >&2; exit 1; }
stage=$(mktemp -d)
trap 'rm -rf "$stage"' EXIT
cp -R "$dist/." "$stage/"
find "$stage" -type f \( -name '*.js' -o -name '*.css' -o -name '*.wasm' -o -name '*.html' -o -name '*.json' -o -name '*.svg' -o -name '*.webmanifest' \) -size +1k -exec gzip -9 -k -n {} \;
if [ "${1:-}" = "--local" ]; then
  dest="${TANDEM_HOME:-$HOME/.tandem}/web/"
  mkdir -p "$dest"
  rsync -a --delete "$stage/" "$dest"
else
  host=${1:?usage: install-web.sh <ssh host> | --local}
  rsync -a --delete "$stage/" "$host:.tandem/web/"
fi
echo "install-web: installed $(find "$stage" -type f | wc -l | tr -d ' ') files"
