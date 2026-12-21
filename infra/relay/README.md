# tandem relay: deploy

The relay (`crates/tandem-relay`, SPEC §10.1, `docs/M5-INTERFACES.md` §3) is a **shared
service**: one relay for every daemon on a team, deployed into an **existing** GCP project of
yours (variable `project_id`, required; region `us-central1` by default). It runs as
**one** Cloud Run instance: min = max = 1, concurrency 1000, request timeout 3600 s, CPU always
allocated. Terraform here **never creates a project and never sets or changes billing**; it
adds resources to the existing project, every one named `tandem-*`, and enables the APIs they
need (never disabling them on destroy, since the project may be shared). The build only writes this
config; it never applies it. Every step below is an admin's to run.

**The relay is optional.** A daemon with `relay.url` unset never contacts it; its owner can
turn on direct connections instead (`network.direct.enabled`, LAN or Tailscale, SPEC §10.1a,
`docs/M5-INTERFACES.md` §15). What a relay adds: reaching daemons with no shared network,
browser guests on the published guest page, and phone push (APNs/FCM).

What gets created (`terraform/`):

| resource | purpose |
|---|---|
| `data.google_project` | reads the existing project (its number gives Cloud Run's URL); nothing is created |
| APIs | run, artifactregistry, secretmanager, compute, iam, storage (enabled if not already) |
| Artifact Registry `tandem-relay` (Docker) | relay images; keeps the 10 newest, deletes others after 30 days |
| service account `tandem-relay` | Cloud Run runtime identity; reads the two secrets; optional FCM role |
| secret `tandem-relay-token-hashes` | SHA-256 of each coworker's registration token (the allowlist); mounted as a file and re-read every minute |
| secret `tandem-relay-apns-key` | the APNs `.p8` key (mounted only when `apns_key_id` is set) |
| Cloud Run `tandem-relay` | the relay; public (auth is in-protocol); `/healthz` startup and liveness probes |
| optional domain mapping | `relay_domain` |
| GCS bucket `tandem-guest-web-<project_id>` | guest web builds, object versioning on, public read, `/` serves `index.html` |
| backend buckets `tandem-guest-web-app`, `tandem-guest-web-frame-host` + global LB `tandem-guest-web*` | Cloud CDN; the app gets the strict CSP, `/v/<version>/frame-host.html` its own (`apps/guest-web/deploy/headers.template.json`); managed certificate when `guest_domain` is set |

Nothing in Terraform state holds secret material: secret versions are added with `gcloud`.

## Steps

Prerequisites: `gcloud` signed in with rights to add resources in your project
(Cloud Run, Artifact Registry, Secret Manager, Compute load balancing, IAM service accounts,
Storage, Service Usage), Terraform ≥ 1.6, Docker (or Cloud Build).

1. **Configure.**
   ```sh
   cd infra/relay/terraform
   export GCP_PROJECT=<your-gcp-project>
   cp terraform.tfvars.example terraform.tfvars   # set project_id = "<your-gcp-project>"; region us-central1
   # the state bucket must exist (versioned) before init:
   #   gcloud storage buckets create "gs://tandem-relay-tfstate-$GCP_PROJECT" --project "$GCP_PROJECT" --location us-central1
   #   gcloud storage buckets update "gs://tandem-relay-tfstate-$GCP_PROJECT" --versioning
   terraform init -backend-config="bucket=tandem-relay-tfstate-$GCP_PROJECT"
   ```
2. **First apply** (APIs, registry, secrets and the service with a placeholder image):
   ```sh
   terraform plan    # check: only tandem-* resources, no project, no billing
   terraform apply
   ```
3. **Build and push the relay image** (from the repository root):
   ```sh
   REPO=$(terraform -chdir=infra/relay/terraform output -raw image_repository)
   gcloud auth configure-docker "${REPO%%/*}"
   docker build -f infra/relay/Dockerfile -t "$REPO/relay:0.0.1" .
   docker push "$REPO/relay:0.0.1"
   ```
   Then set `relay_image = "<REPO>/relay:0.0.1"` in `terraform.tfvars`.
4. **Registration tokens: one per coworker, issued by an admin.** A daemon registers with the
   relay only with a token whose hash is on the allowlist. For each coworker who wants their
   daemon reachable through the relay, an admin runs:
   ```sh
   cargo run -p tandem-relay -- token new    # line 1: the token (give it to the coworker), line 2: its hash
   ```
   and keeps the hashes, one per line with a `#` comment naming the coworker, in a file that is
   added as a new secret version:
   ```sh
   gcloud secrets versions add tandem-relay-token-hashes --project "$GCP_PROJECT" --data-file hashes.txt
   ```
   The running relay picks it up within a minute (no restart). To revoke a coworker's token,
   add a version without its hash (their daemon is refused `bad_token` at its next
   registration, at the latest within the hour). Send each token over a private channel; it is
   a credential. The coworker stores it in their daemon's secret store under the key
   `relay.registration_token` (the MCP secret RPC: `mcp.secret_set` with
   `name = "relay.registration_token"`), or runs a headless daemon with
   `TANDEM_RELAY_TOKEN=<token>` in its environment. `relay.status` reports
   `last_error = "no_registration_token"` until one of the two is set. Tokens only admit a
   daemon to the relay: what each daemon shares, and with whom, stays with its owner (pairing,
   invites; the relay sees ciphertext only).
5. **APNs (optional, needs the Apple Developer account).** Create an APNs auth key
   (Certificates, Identifiers & Profiles → Keys → Apple Push Notifications service), download
   the `.p8` once, then:
   ```sh
   gcloud secrets versions add tandem-relay-apns-key --project "$GCP_PROJECT" --data-file AuthKey_XXXXXXXXXX.p8
   ```
   and set `apns_key_id`, `apns_team_id`, `apns_topics` (the app's bundle id). Delete the local
   `.p8` copy or keep it offline.
6. **FCM (optional).** Set `fcm_project_id` (the Firebase project). Either set
   `fcm_grant_role = true` (you need IAM admin on that project) or grant
   `roles/firebasecloudmessaging.admin` to the `relay_service_account` output yourself.
7. **Second apply** (real image, push providers):
   ```sh
   terraform apply
   curl -s "$(terraform output -raw relay_url)/health"   # {"ok":true,...}; Cloud Run reserves /healthz externally
   ```
8. **Daemons.** Each coworker sets their daemon's `relay.url` to the `relay_wss` output and
   `relay.enabled = true`. The relay signs over its canonical host; the daemon refuses a
   challenge for any other host, so the URL must match.
9. **Custom relay domain (optional).** Verify the domain
   (`gcloud domains verify <domain>`), set `relay_domain`, apply, then create the DNS records
   that `gcloud beta run domain-mappings describe --domain <domain> --region <region>` lists.
   Changing the relay host changes `relay_host` for everyone: re-pair or re-issue links.
10. **Guest web.** Build with the relay origin and publish a version with the clients track's
    script (dry run first; `apps/guest-web/deploy/README.md`):
    ```sh
    cd apps/guest-web
    GUEST_RELAY_ORIGIN=$(terraform -chdir=../../infra/relay/terraform output -raw relay_wss) pnpm build
    GUEST_BUCKET=gs://$(terraform -chdir=../../infra/relay/terraform output -raw guest_bucket) \
      ./deploy/publish.sh dist/<version>           # then again with --apply
    ```
    `publish.sh` uploads `v/<version>/**` (immutable) and points the no-cache objects `j` and
    `index.html` at it, so `/` and `/j` serve the current version. With `guest_domain`, point
    its A record at the `guest_ip` output; the managed certificate turns active after DNS
    resolves (up to an hour). The app CSP is `guest_csp` with `{relay}` = the relay host.

## Operating notes

- **One instance, by design.** Splices need both sockets in one process. Every deploy
  replaces the instance: the old one gets SIGTERM, sends `goaway{draining}` to every socket and
  keeps splicing for 8 s while daemons and clients reconnect to the new one. Expect a few
  seconds of reconnect per deploy. The path past one instance is GCE with consistent hashing
  (SPEC §10.1).
- **The hourly cut.** Cloud Run ends every WebSocket at the 3600 s timeout. The relay sends
  `goaway{hourly}` at 55 min ± 60 s per socket; a daemon re-registers at once (the draining
  socket is replaced without the duplicate probe) and clients resume at L3.
- **Logs** are counts and latencies only (`TANDEM_RELAY_LOG`, default `info`, JSON on stderr).
  They never contain tokens, grants, push tokens, OAuth query strings or payloads.
- **Cost.** One always-allocated 1 vCPU / 512 MiB instance, plus the load balancer forwarding
  rules for the guest CDN and egress.
- **State.** State is local (`terraform.tfstate`, git-ignored). In the shared project, move it
  to GCS after the first apply: create a bucket named `tandem-relay-tfstate-<project_id>`, add
  a `backend "gcs"` block to `versions.tf`, then `terraform init -migrate-state`.

## Configuration reference (relay environment)

| variable | default | meaning |
|---|---|---|
| `PORT` / `TANDEM_RELAY_LISTEN` | 8080 / `0.0.0.0:$PORT` | listen address |
| `TANDEM_RELAY_PUBLIC_URL` | Host header | public URL; its canonical host is what registrations and Noise prologues bind |
| `TANDEM_RELAY_TOKEN_HASHES` | – | hex SHA-256 list (comma/space/newline) |
| `TANDEM_RELAY_TOKEN_HASHES_FILE` | – | same, from a file (re-read every `TANDEM_RELAY_TOKEN_RELOAD_MS`, 60 s) |
| `TANDEM_RELAY_MAX_CONNS` | 64 | client splices per daemon (a quarter held back for enrolled devices) |
| `TANDEM_RELAY_MAX_CONNS_PER_GRANT` | 8 | client splices per grant subject (one device, pairing link or invite) |
| `TANDEM_RELAY_DAEMON_BITS_PER_SEC` | 50000000 | per-daemon byte budget |
| `TANDEM_RELAY_TRUST_FORWARDED_FOR` | off (on in the image) | client IP = last `X-Forwarded-For` entry |
| `TANDEM_RELAY_MIN_DAEMON_VERSION` | – | refuse older daemons (`version`) |
| `TANDEM_RELAY_{REGISTER,CONNECT,OAUTH}_PER_IP_PER_MIN` | 20 / 120 / 30 | per-IP limits |
| `TANDEM_RELAY_CONNECT_PER_GRANT_PER_MIN` | 30 | per-grant limit |
| `TANDEM_RELAY_PUSH_PER_DAEMON_PER_MIN`, `..._PER_TOKEN_PER_MIN` | 60, 12 | push limits |
| `TANDEM_RELAY_APNS_KEY` or `_KEY_FILE`, `_KEY_ID`, `_TEAM_ID`, `_TOPICS` | – | APNs token auth |
| `TANDEM_RELAY_APNS_URL`, `_SANDBOX_URL` | Apple's | endpoints (tests point them at a mock) |
| `TANDEM_RELAY_FCM_PROJECT`, `_APP_IDS`, `_URL`, `_TOKEN_URL` | – / metadata server | FCM HTTP v1 |
| `TANDEM_RELAY_DRAIN_GRACE_MS` | 8000 | drain time after SIGTERM |
| `TANDEM_RELAY_SOCKET_CUT_MS` | – | close sockets at this age (what Cloud Run does at 3600 s) |
| `TANDEM_RELAY_TEST_*` | protocol constants | shrunk timers for the hourly-cycle tests (goaway, jitter, ping, dead-after, probe, stall, idle, OAuth timeout) |
