# Guest web

The browser client for people joining someone's session by invite (SPEC §10.7,
`docs/M5-INTERFACES.md` §10): a separate Vite build of `apps/ui` with the guest feature set
(join, threads, transcript, composer, approvals, diff, notifications, palette) in the phone or
desktop shell by viewport. Owner features (accounts, MCP, settings, terminals, sharing, ssh,
desktop) are not in the bundle at all.

Transport: the relay track's WASM session (`crates/tandem-client-wasm`), loaded from
`<base>/wasm/tandem_client_wasm.js` on the same origin when the build ships it, through the same
relay-session adapter the e2e tests drive (`apps/ui/src/protocol/client.ts`
`connectRelaySession`). Keys and enrollments stay in IndexedDB on the guest's device; the invite
secret (the URL fragment) is removed from the address bar and history on load.

## Build

```sh
cd apps/ui && pnpm install                 # the guest build uses apps/ui's toolchain
cd ../guest-web
GUEST_RELAY_ORIGIN=wss://relay.example.com pnpm build      # -> dist/<version>/
pnpm typecheck
node scripts/verify-hashes.mjs dist/<version>               # re-checks every file
```

- `<version>` = `package.json` version + short git sha (or `GUEST_VERSION`). Assets use the
  base `/v/<version>/`, so a version is a directory that never changes once published.
- `dist/<version>/hashes.json`: SHA-256 and SRI (sha384) of every file, the CSP, the base. The
  entry script and stylesheet carry `integrity`. `deploy/publish.sh` appends each published
  version and the SHA-256 of its `hashes.json` to `/versions.json` (the published hash log),
  so anyone can check that what the CDN serves is what was built from a given commit.
- To ship the WASM transport, copy the relay track's `wasm-pack` output into
  `../ui/public/wasm/` before building (or `dist/<version>/wasm/` before `verify-hashes`).

## Content security

- CSP (meta and CDN header): `default-src 'none'; script-src 'self' 'wasm-unsafe-eval';
  style-src 'self'; style-src-attr 'unsafe-inline'; connect-src 'self' <relay>; frame-src
  'self'; object-src 'none'; base-uri 'none'; form-action 'none'` plus `frame-ancestors
  'none'` in the header. No third-party scripts, fonts, analytics or CDNs.
- Agent HTML renders only in sandboxed iframes without `allow-same-origin` (opaque origin):
  static previews as `srcdoc` with their own CSP, interactive content in `frame-host.html`,
  which the CDN serves with its own CSP (`deploy/headers.template.json`, `frameHost`).
- Markdown is sanitized to an allowlist (`apps/ui/src/lib/isolation/sanitize.ts`); the XSS
  corpus (`apps/ui/e2e/xss/corpus.json`) runs in vitest and Playwright.

## Deploy (not done here)

Nothing in this repository deploys. `deploy/README.md` has the bucket and CDN layout and a
Terraform sketch for the relay track's `infra/relay`; `deploy/publish.sh` uploads one version
(dry run unless `--apply`). Creating the bucket, the load balancer and the DNS record, and
running `publish.sh --apply`, are for you to run or confirm.

## Tests

`apps/ui/e2e/guest/guest.spec.ts` builds this app, serves it with the deploy headers, and
drives a real `tandemd` through the relay-session adapter at phone size; it also checks the
CSP, SRI and `hashes.json` against the files and the invite landing page.
