# Guest web deploy layout (config only; nothing here is applied)

One GCS bucket, served through an external HTTPS load balancer with Cloud CDN, two backend
buckets on the same bucket so the frame host gets its own headers:

```
gs://<bucket>/
  v/<version>/index.html, assets/*, frame-host.html, wasm/*, hashes.json   immutable
  j, index.html            copies of the current v/<version>/index.html     no-cache
  versions.json            [{version, hashes_sha256, published}]            no-cache
```

| path | backend | headers (`headers.template.json`) |
|---|---|---|
| `/v/*/frame-host.html` | `frame-host` | `common` + `frameHost` (its own CSP: inline scripts, no network, `frame-ancestors 'self'`) |
| everything else | `app` | `common` + `app` (`{{CSP}}` = `hashes.json` `csp`, plus `frame-ancestors 'none'`) |

Cache: `v/**` `public, max-age=31536000, immutable`; `j`, `index.html`, `versions.json`
`no-cache` (set per object by `publish.sh`).

## Terraform

`infra/relay/terraform/guest_web.tf` holds this layout for real (bucket
`tandem-guest-web-<project_id>` in the existing GCP project you deploy the relay into,
backend buckets `tandem-guest-web-app` and `tandem-guest-web-frame-host`, LB
`tandem-guest-web*`); it creates no project and sets no billing. Nothing is applied by the
build (`infra/relay/README.md`).

The relay origin in the CSP (`connect-src`) comes from `GUEST_RELAY_ORIGIN` at build time; the
invite links the daemon prints use `https://<guest host>/j#…` (M5-INTERFACES §10).

## Publishing a version (you run this)

```sh
cd apps/guest-web
GUEST_RELAY_ORIGIN=wss://<relay host> pnpm build
GCP_PROJECT=<your-gcp-project> ./deploy/publish.sh dist/<version>           # dry run: prints the commands
GCP_PROJECT=<your-gcp-project> ./deploy/publish.sh dist/<version> --apply   # uploads
node scripts/verify-hashes.mjs https://<guest host>/v/<version>/        # checks the served copy
```
