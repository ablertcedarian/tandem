#!/usr/bin/env bash
# Publishes one guest-web build to the versioned bucket (SPEC 10.7). NOT run by CI or agents:
# the user runs it after `pnpm build` once the bucket exists (infra/relay, deploy/README.md).
#
#   GCP_PROJECT=<your-gcp-project> ./deploy/publish.sh dist/<version>            # dry run
#   GCP_PROJECT=<your-gcp-project> ./deploy/publish.sh dist/<version> --apply    # upload
#
# The bucket is gs://tandem-guest-web-$GCP_PROJECT (infra/relay/terraform/guest_web.tf); set
# GUEST_BUCKET=gs://<bucket> instead to publish elsewhere.
#
# 1. Refuses if v/<version>/ already exists (versions are immutable).
# 2. Verifies every file against hashes.json before uploading anything.
# 3. Uploads v/<version>/** with an immutable cache policy.
# 4. Points /j and /index.html at the new index.html (no-cache), and appends the version and
#    the SHA-256 of its hashes.json to /versions.json (the published hash log).
set -euo pipefail

dir="${1:?usage: publish.sh dist/<version> [--apply]}"
apply="${2:-}"
if [ -z "${GUEST_BUCKET:-}" ]; then
  project="${GCP_PROJECT:?set GCP_PROJECT=<your-gcp-project> (or GUEST_BUCKET=gs://<bucket>)}"
  GUEST_BUCKET="gs://tandem-guest-web-$project"
fi
bucket="$GUEST_BUCKET"
here="$(cd "$(dirname "$0")" && pwd)"
[ -f "$dir/hashes.json" ] || { echo "no $dir/hashes.json: build first" >&2; exit 1; }
version="$(node -e 'process.stdout.write(require(process.argv[1]).version)' "$(cd "$dir" && pwd)/hashes.json")"

node "$here/../scripts/verify-hashes.mjs" "$dir"

run() {
  if [ "$apply" = "--apply" ]; then "$@"; else printf 'DRY RUN:'; printf ' %q' "$@"; printf '\n'; fi
}

if gcloud storage ls "$bucket/v/$version/" >/dev/null 2>&1; then
  echo "$bucket/v/$version/ already exists; versions are immutable (bump the version)" >&2
  exit 1
fi

immutable="public, max-age=31536000, immutable"
run gcloud storage cp --recursive --cache-control="$immutable" "$dir/*" "$bucket/v/$version/"
run gcloud storage cp --cache-control="no-cache, max-age=0" --content-type="text/html; charset=utf-8" "$dir/index.html" "$bucket/j"
run gcloud storage cp --cache-control="no-cache, max-age=0" --content-type="text/html; charset=utf-8" "$dir/index.html" "$bucket/index.html"

log="$(mktemp)"
gcloud storage cat "$bucket/versions.json" >"$log" 2>/dev/null || echo '[]' >"$log"
node -e '
  const fs = require("fs"), crypto = require("crypto");
  const [log, hashes, version] = process.argv.slice(1);
  const list = JSON.parse(fs.readFileSync(log, "utf8"));
  list.push({ version, hashes_sha256: crypto.createHash("sha256").update(fs.readFileSync(hashes)).digest("hex"), published: new Date().toISOString() });
  fs.writeFileSync(log, JSON.stringify(list, null, 1) + "\n");
' "$log" "$dir/hashes.json" "$version"
run gcloud storage cp --cache-control="no-cache, max-age=0" --content-type="application/json" "$log" "$bucket/versions.json"
echo "version $version $( [ "$apply" = "--apply" ] && echo published || echo 'checked (dry run)' )"
