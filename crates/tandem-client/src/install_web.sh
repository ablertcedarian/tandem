set -eu
TH=$1; V=$2; WANT=$3; Z=${4:-0}
umask 077
mkdir -p "$TH"
tmp=$(mktemp -d "$TH/.web-upload.XXXXXX")
trap 'rm -rf "$tmp"' EXIT
if [ "$Z" = 1 ]; then gzip -dc > "$tmp/web.tar"; else cat > "$tmp/web.tar"; fi
if command -v sha256sum >/dev/null 2>&1; then got=$(sha256sum < "$tmp/web.tar" | cut -d' ' -f1)
elif command -v shasum >/dev/null 2>&1; then got=$(shasum -a 256 < "$tmp/web.tar" | cut -d' ' -f1)
elif command -v openssl >/dev/null 2>&1; then got=$(openssl dgst -sha256 -r < "$tmp/web.tar" | cut -d' ' -f1)
else echo "tandem-web: no sha256 tool on this host" >&2; exit 3
fi
if [ "$got" != "$WANT" ]; then echo "tandem-web: sha256 mismatch (got $got)" >&2; exit 3; fi
mkdir "$tmp/web.new"
(cd "$tmp/web.new" && tar -xf ../web.tar) || { echo "tandem-web: unpacking failed" >&2; exit 4; }
[ -f "$tmp/web.new/index.html" ] || { echo "tandem-web: no index.html in the bundle" >&2; exit 4; }
chmod -R u+rwX,go-w "$tmp/web.new"
{ printf '%s' "$V"; echo; } > "$tmp/web.new/.tandem-web-version"
if [ -e "$TH/web" ] || [ -L "$TH/web" ]; then mv "$TH/web" "$tmp/web.old"; fi
mv "$tmp/web.new" "$TH/web"
echo installed
