set -eu
TH=$1; V=$2; WANT=$3; PUB=$4; SIG=$5; Z=${6:-0}
umask 077
mkdir -p "$TH/bin"
tmp=$(mktemp -d "$TH/bin/.upload.XXXXXX")
trap 'rm -rf "$tmp"' EXIT
if [ "$Z" = 1 ]; then gzip -dc > "$tmp/tandemd"; else cat > "$tmp/tandemd"; fi
if command -v sha256sum >/dev/null 2>&1; then got=$(sha256sum < "$tmp/tandemd" | cut -d' ' -f1)
elif command -v shasum >/dev/null 2>&1; then got=$(shasum -a 256 < "$tmp/tandemd" | cut -d' ' -f1)
elif command -v openssl >/dev/null 2>&1; then got=$(openssl dgst -sha256 -r < "$tmp/tandemd" | cut -d' ' -f1)
else echo "tandem-install: no sha256 tool on this host" >&2; exit 3
fi
if [ "$got" != "$WANT" ]; then echo "tandem-install: sha256 mismatch (got $got)" >&2; exit 3; fi
if command -v minisign >/dev/null 2>&1; then
  printf '%s' "$SIG" > "$tmp/tandemd.minisig"
  minisign -V -q -P "$PUB" -m "$tmp/tandemd" -x "$tmp/tandemd.minisig" >/dev/null || { echo "tandem-install: minisign verification failed" >&2; exit 5; }
fi
chmod 700 "$tmp/tandemd"
out=$("$tmp/tandemd" --version 2>/dev/null || true)
if [ "$out" != "tandemd $V" ]; then echo "tandem-install: version check failed: $out" >&2; exit 4; fi
mkdir -p "$TH/bin/$V"
mv -f "$tmp/tandemd" "$TH/bin/$V/tandemd"
echo installed
