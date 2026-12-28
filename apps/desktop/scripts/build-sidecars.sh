#!/bin/sh
# Builds what the desktop bundle carries besides the app itself (SPEC §11.5):
#   src-tauri/binaries/tandem-askpass-<host triple>   ssh askpass helper (sidecar)
#   src-tauri/binaries/tandemd-<host triple>          local daemon (sidecar; the LaunchAgent runs it)
#   src-tauri/resources/daemons/tandemd-<target>[.minisig]  signed daemons the app uploads over ssh
#   src-tauri/resources/web/tandem-web.tar[.version]  phone web app it installs there (build-web.sh)
#
#   sh apps/desktop/scripts/build-sidecars.sh [--release]
#
# Linux musl daemons come from build-tandemd-musl.sh (run it on Linux, or with
# TANDEM_ZIGBUILD=1 on the Mac) and are picked up from target/dist when present.
set -eu
here=$(cd "$(dirname "$0")/.." && pwd)
root=$(cd "$here/../.." && pwd)
tandem_root=$root
cd "$root"
. "$here/scripts/dev-key.sh"
profile=debug
flag=""
if [ "${1:-}" = "--release" ]; then profile=release; flag=--release; fi
host=$(rustc -vV | sed -n 's/^host: //p')
version=$(sed -n 's/^version = "\(.*\)"/\1/p' Cargo.toml | head -n 1)
tandem_key_dir_prepare
cargo build $flag -p tandem-client --bin tandem-askpass --bin tandem-sign
tandem_signing_key "target/$profile/tandem-sign" $flag
cargo build $flag -p tandemd --bin tandemd
bin="$here/src-tauri/binaries"
res="$here/src-tauri/resources/daemons"
mkdir -p "$bin" "$res"
if [ "$(uname -s)" = Darwin ] && [ "$profile" = release ]; then
  # The debug map names every object file by its path on this machine; it does not ship.
  # Stripping breaks the linker's ad-hoc signature, which Apple Silicon requires.
  for b in tandem-askpass tandemd; do
    strip -S "target/$profile/$b"
    codesign --force --sign - "target/$profile/$b"
  done
fi
cp "target/$profile/tandem-askpass" "$bin/tandem-askpass-$host"
cp "target/$profile/tandemd" "$bin/tandemd-$host"
case "$host" in
  *-apple-darwin)
    # The Mac's own daemon is also what a remote Mac gets.
    cp "target/$profile/tandemd" "$res/tandemd-$host"
    # Apple-sign first (codesign rewrites the file), then minisign the signed bytes.
    if [ -n "${APPLE_SIGNING_IDENTITY:-}" ]; then
      codesign --force --options runtime --timestamp --sign "$APPLE_SIGNING_IDENTITY" "$res/tandemd-$host"
    fi
    "target/$profile/tandem-sign" sign "$key" "$res/tandemd-$host" "$version" "$host"
    ;;
esac
pinned_pub=$(mktemp)
trap 'rm -f "$pinned_pub"' EXIT
"target/$profile/tandem-sign" pinned | cut -d' ' -f1 >"$pinned_pub"
for f in target/dist/tandemd-*-linux-musl; do
  [ -f "$f" ] || continue
  # A daemon signed with another key would be bundled and then refused at connect time.
  "target/$profile/tandem-sign" verify "$pinned_pub" "$f" >/dev/null ||
    echo "warning: $f is not signed with the key this build pins; rebuild it with build-tandemd-musl.sh" >&2
  cp "$f" "$f.minisig" "$res/"
done
sh "$here/scripts/build-web.sh"
ls -l "$bin" "$res" "$here/src-tauri/resources/web"
